use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};
use maki_agent::McpPromptRef;
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{BuiltinAction, PackCommand, PackPreparation, PluginReach};
use maki_storage::input_history::InputHistory;
use maki_storage::paths;
use maki_storage::sessions::NATIVE_AGENT;

use super::{
    AGENT_BUSY_MSG, App, BTW_USAGE_MSG, COMMAND_DEPTH_MSG, EXIT_COMMAND, FAST_OFF_MSG, FAST_ON_MSG,
    FAST_PENDING_MSG, MAIN_CHAT, MAX_COMMAND_DEPTH, QueuedMessage, UNKNOWN_COMMAND_PREFIX,
    WORKFLOW_OFF_MSG, WORKFLOW_ON_MSG, YOLO_OFF_MSG, YOLO_ON_MSG,
};
use crate::components::command::{
    AGENT_COMMAND, COMPACT_COMMAND, CONTEXT_COMMAND, HANDOFF_COMMAND, HELP_COMMAND, MODEL_COMMAND,
    NEW_COMMAND, ParsedCommand, THEME_COMMAND, USAGE_COMMAND, USER_ONLY_SUFFIX,
};
use crate::components::permissions_picker::{PermissionEntry, PermissionsPickerAction, RuleLayer};
use crate::components::{Action, ExitRequest, Status};
use crate::external::{Command as ExternalCommand, HISTORY_ONLY};
use maki_config::{PermissionRule, PermissionTarget, RuleOrigin};

const PERMISSION_RULE_GONE_MSG: &str = "Permission rule not found";

impl App {
    pub(crate) fn flash_fast(&mut self) {
        let message = if self.state.pending_fast {
            FAST_PENDING_MSG
        } else if self.state.fast {
            FAST_ON_MSG
        } else {
            FAST_OFF_MSG
        };
        self.flash(message.into());
    }

    pub(super) fn resolve_command(
        &self,
        name: &str,
        caller: &PluginReach,
    ) -> Result<String, String> {
        let resolved = self.command_palette.resolve_for_plugin(name, caller)?;
        if !self.is_cli() {
            return Ok(resolved);
        }
        if matches!(
            resolved.as_str(),
            EXIT_COMMAND
                | USAGE_COMMAND
                | COMPACT_COMMAND
                | NEW_COMMAND
                | MODEL_COMMAND
                | "/fork"
                | "/btw"
                | "/mcp"
                | "/workflow"
                | "/fast"
        ) {
            return Err(format!("{resolved}{USER_ONLY_SUFFIX}"));
        }
        if self
            .command_palette
            .find_custom_command(&resolved)
            .is_some()
        {
            self.check_cli_plugin_prompt()?;
        }
        Ok(resolved)
    }

    /// Entry point for `maki.api.run_command`: splits a command line into the
    /// name and args the input bar would hand over, leading slash optional.
    /// `Err` means nothing ran at all, so the Lua caller can say why.
    pub(crate) fn run_cmdline(
        &mut self,
        cmdline: &str,
        depth: u8,
        caller: &PluginReach,
    ) -> Result<Vec<Action>, String> {
        if depth > MAX_COMMAND_DEPTH {
            return Err(COMMAND_DEPTH_MSG.to_string());
        }
        let trimmed = cmdline.trim();
        let (name, args) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let resolved =
            self.resolve_command(&format!("/{}", name.trim_start_matches('/')), caller)?;
        let cmd = ParsedCommand {
            name: resolved,
            args: args.trim().to_string(),
            bang: false,
        };
        self.dispatch_command(cmd, Some((depth, caller)))
    }

    pub(super) fn dispatch_command(
        &mut self,
        cmd: ParsedCommand,
        lua: Option<(u8, &PluginReach)>,
    ) -> Result<Vec<Action>, String> {
        if cmd.name == HANDOFF_COMMAND {
            self.handoff(&cmd.args).map_err(|error| error.to_string())?;
            self.clear_command();
            return Ok(Vec::new());
        }
        if cmd.name.starts_with("/project:") || cmd.name.starts_with("/user:") {
            let Some(template) = self.command_palette.find_custom_command(&cmd.name) else {
                return Err(format!("{UNKNOWN_COMMAND_PREFIX} {}", cmd.name));
            };
            let text = template.render(&cmd.args);
            if self.is_cli() {
                if let Some((_, caller)) = lua {
                    return self.prompt_cli(text, caller).map(|_| Vec::new());
                }
                let writers = self.input_box.buffer.writers().clone();
                self.clear_command();
                return self
                    .send_cli_custom(text, writers)
                    .map_err(|error| error.to_string());
            }
            if lua.is_none() {
                self.clear_command();
            }
            return Ok(self.submit_or_queue(QueuedMessage {
                text,
                images: Vec::new(),
            }));
        }
        let actions = self.cli_command(&cmd).map_err(|error| error.to_string())?;
        if lua.is_none() {
            self.clear_command();
        }
        Ok(actions.unwrap_or_else(|| self.execute_command(cmd, lua.map_or(0, |(depth, _)| depth))))
    }

    fn clear_command(&mut self) {
        // Clear first, or the command becomes the subagent chat's draft.
        self.input_box.discard();
        self.set_active_chat(MAIN_CHAT);
    }

    /// {depth} is the `maki.api.run_command` hop count, forwarded to a Lua
    /// handler so an alias cycle keeps counting. 0 when the user typed it.
    pub(super) fn execute_command(&mut self, cmd: ParsedCommand, depth: u8) -> Vec<Action> {
        match cmd.name.as_str() {
            COMPACT_COMMAND => {
                let instructions = (!cmd.args.is_empty()).then_some(cmd.args);
                if self.status == Status::Streaming {
                    self.queue_compact(instructions);
                    return vec![];
                }
                self.mark_compacting();
                vec![Action::Compact(instructions)]
            }
            HELP_COMMAND => self.run_builtin(BuiltinAction::Help),
            USAGE_COMMAND => {
                self.toggle_prompt(self.usage_modal.is_open(), |app| app.usage_modal.toggle());
                if self.usage_modal.is_open() {
                    vec![Action::RefreshUsage]
                } else {
                    vec![]
                }
            }
            "/btw" => {
                let question = cmd.args.trim().to_string();
                if question.is_empty() {
                    self.flash(BTW_USAGE_MSG.into());
                    vec![]
                } else {
                    vec![Action::Btw(question)]
                }
            }
            NEW_COMMAND => self.start_new_session(cmd.bang),
            "/fork" => self.fork_session(),
            "/queue" => {
                self.queue.set_focus();
                vec![]
            }
            AGENT_COMMAND if cmd.args.trim() == NATIVE_AGENT => vec![],
            AGENT_COMMAND => match ExternalCommand::agent(&cmd.args) {
                Ok(command) => vec![Action::External(command)],
                Err(error) => {
                    self.flash(error.to_string());
                    Vec::new()
                }
            },
            MODEL_COMMAND if cmd.args.trim().contains('/') => {
                vec![Action::ChangeModel(cmd.args.trim().into())]
            }
            MODEL_COMMAND => self.run_builtin(BuiltinAction::ModelPicker),
            THEME_COMMAND => {
                self.theme_picker.open();
                vec![]
            }
            "/mcp" => {
                self.mcp_picker.open();
                vec![]
            }
            "/login" => {
                self.login_picker.open(self.storage.clone());
                vec![]
            }
            "/cd" => self.cmd_cd(&cmd.args),
            "/yolo" => {
                let enabled = self.permissions.toggle_yolo();
                self.checkpoint_now();
                let msg = if enabled { YOLO_ON_MSG } else { YOLO_OFF_MSG };
                self.flash(msg.into());
                vec![]
            }
            "/permissions" => self.open_permissions(),
            "/fast" => {
                match self.set_fast(!self.state.fast_intent()) {
                    Ok(()) => self.flash_fast(),
                    Err(msg) => self.flash(msg),
                }
                vec![]
            }
            CONTEXT_COMMAND => self.cmd_context(&cmd.args),
            "/workflow" => {
                self.state.workflow = !self.state.workflow;
                self.flash(
                    if self.state.workflow {
                        WORKFLOW_ON_MSG
                    } else {
                        WORKFLOW_OFF_MSG
                    }
                    .into(),
                );
                vec![]
            }
            EXIT_COMMAND => self.quit(),
            "/reload" => self.reload(cmd.bang),
            // Typing `/trust` is the consent, exactly like `maki trust add
            // --yes`, so there is no second question to ask here.
            "/trust" => self.trust_folder(),
            name @ ("/packupdate" | "/packdel") => {
                match PackCommand::parse(name, &cmd.args, cmd.bang) {
                    Ok(command) => vec![Action::PreparePack(command)],
                    Err(message) => {
                        self.flash(message);
                        vec![]
                    }
                }
            }
            name if let Some(prompt) = self.command_palette.find_mcp_prompt(name) => {
                match prompt.resolve(&cmd.args) {
                    Ok(prompt) => self.execute_mcp_prompt(cmd, prompt),
                    Err(usage) => {
                        self.flash(usage);
                        vec![]
                    }
                }
            }
            name if let Some(lua) = self.command_palette.find_lua_command(name) => {
                self.lua_event_handle.run_command(
                    Arc::clone(&lua.plugin),
                    Arc::clone(&lua.name),
                    cmd.args,
                    depth,
                );
                vec![]
            }
            _ => vec![],
        }
    }

    pub(crate) fn handle_pack_preparation(&mut self, preparation: PackPreparation) -> Vec<Action> {
        match preparation {
            PackPreparation::Complete(report) => {
                self.flash(report.message());
                Vec::new()
            }
            PackPreparation::Ready(plan) => self.quit_with(ExitRequest::Pack(plan)),
            PackPreparation::Review { prompt, plan } => {
                self.open_prompt(|app| app.pack_review.open(prompt, plan));
                Vec::new()
            }
        }
    }

    fn execute_mcp_prompt(&mut self, cmd: ParsedCommand, prompt: McpPromptRef) -> Vec<Action> {
        let display_text = if cmd.args.trim().is_empty() {
            cmd.name
        } else {
            format!("{} {}", cmd.name, cmd.args)
        };
        let mut input = self.build_agent_input(&QueuedMessage {
            text: display_text.clone(),
            images: Vec::new(),
        });
        input.prompt = Some(Box::new(prompt));

        if self.status == Status::Streaming {
            self.flash(AGENT_BUSY_MSG.into());
            vec![]
        } else {
            self.start_run(input, display_text)
        }
    }

    fn cmd_cd(&mut self, args: &str) -> Vec<Action> {
        let path = if args.is_empty() {
            paths::home().unwrap_or_default()
        } else {
            match args.strip_prefix('~') {
                Some(rest) => {
                    let home = paths::home().unwrap_or_default();
                    if rest.is_empty() {
                        home
                    } else {
                        home.join(rest.trim_start_matches('/'))
                    }
                }
                None => PathBuf::from(args),
            }
        };
        match path.canonicalize() {
            Ok(target) if target.is_dir() => {
                if env::current_dir().ok().as_ref() != Some(&target) {
                    return vec![Action::ChangeDirectory(target)];
                }
            }
            Ok(_) => self.flash(format!("cd: not a directory: {}", path.display())),
            Err(err) => self.flash(format!("cd: {err}")),
        }
        vec![]
    }

    pub(crate) fn change_directory(&mut self, path: &Path) -> Result<()> {
        self.save_input_history();
        env::set_current_dir(path).wrap_err_with(|| format!("cd {}", path.display()))?;
        let current = env::current_dir();
        if self.is_cli()
            && (current.as_deref().ok() != Some(path)
                || !self.permissions.project_config().still_trusted(path))
        {
            env::set_current_dir(&*self.permissions.cwd())
                .context("cd: restore previous directory")?;
            bail!("The target directory changed. Select it again.");
        }
        let path = current.context("cd: resolve new directory")?;
        self.state.handoff = None;
        if !self.is_cli() {
            let max_entries = self.input_box.history().max_entries();
            self.input_box
                .set_history(InputHistory::load(&self.storage, &path, max_entries));
            self.state
                .session_mut()
                .set_cwd(path.to_string_lossy().into_owned());
        }
        if let Some(cell) = &self.usage_cwd {
            cell.store(Arc::new(path.to_string_lossy().into_owned()));
        }
        self.permissions.set_cwd(path.clone());
        self.fire_session_event(HostEvent::SessionCwdChanged {
            cwd: &path.to_string_lossy(),
        });
        self.status_bar.refresh_cwd();
        self.flash(format!("cd {}", path.display()));
        Ok(())
    }

    fn open_permissions(&mut self) -> Vec<Action> {
        let (entries, error) = self.permission_entries();
        let project_read_only = !self.permissions.project_config().is_trusted();
        self.permissions_picker.open(
            entries,
            error,
            self.background_everywhere(),
            self.runs_turn(),
            project_read_only,
        );
        vec![]
    }

    pub(super) fn handle_permissions_action(
        &mut self,
        action: PermissionsPickerAction,
    ) -> Vec<Action> {
        match action {
            PermissionsPickerAction::Delete(_) if self.is_cli_history() => {
                self.flash(HISTORY_ONLY.into());
                vec![]
            }
            PermissionsPickerAction::Delete(entry) if entry.layer == RuleLayer::Session => {
                if self.permissions.remove_session_rule(&entry.rule) {
                    self.checkpoint_now();
                    self.refresh_permissions_picker();
                } else {
                    self.flash(PERMISSION_RULE_GONE_MSG.into());
                }
                vec![]
            }
            PermissionsPickerAction::Delete(entry) => {
                vec![Action::RemoveSavedPermission(Box::new(entry))]
            }
            PermissionsPickerAction::Consumed | PermissionsPickerAction::Close => vec![],
        }
    }

    pub(crate) fn remove_saved_permission(
        &mut self,
        entry: PermissionEntry,
    ) -> Option<PermissionRule> {
        let target = match entry.layer {
            RuleLayer::Global => PermissionTarget::Global,
            RuleLayer::Project => {
                PermissionTarget::Project(self.permissions.project_config().clone())
            }
            RuleLayer::Session => return None,
        };
        let rule = entry.rule;
        match maki_config::remove_permission_rule(
            &rule.tool,
            rule.scope.as_deref(),
            rule.effect,
            &target,
        ) {
            Ok(true) => {
                self.request_exit(ExitRequest::Reload);
                return Some(rule);
            }
            Ok(false) => self.flash(PERMISSION_RULE_GONE_MSG.into()),
            Err(e) => self.flash(e),
        }
        None
    }

    fn permission_entries(&self) -> (Vec<PermissionEntry>, Option<String>) {
        let mut entries: Vec<PermissionEntry> = self
            .permissions
            .session_rules_snapshot()
            .into_iter()
            .map(|rule| PermissionEntry::new(rule, RuleLayer::Session))
            .collect();
        let error = match maki_config::config_rule_views(self.permissions.project_config()) {
            Ok(views) => {
                entries.extend(views.into_iter().map(|view| {
                    let layer = match view.origin {
                        RuleOrigin::Global => RuleLayer::Global,
                        RuleOrigin::Project => RuleLayer::Project,
                    };
                    PermissionEntry::new(view.rule, layer)
                }));
                None
            }
            Err(e) => Some(e),
        };
        (entries, error)
    }

    fn refresh_permissions_picker(&mut self) {
        let (entries, _) = self.permission_entries();
        self.permissions_picker.replace(entries);
    }

    /// `/context` shows the window this chat is using. `/context 50000` caps
    /// this session, and `/context default` (also `auto`, `off`, or `0`) lifts
    /// that cap. `/context model 256000` writes the row for the focused
    /// provider and model, and `/context model default` removes it.
    fn cmd_context(&mut self, args: &str) -> Vec<Action> {
        let arg = match *args.split_whitespace().collect::<Vec<_>>() {
            [] => {
                self.flash(self.context_status());
                return vec![];
            }
            ["model", arg] => return self.cmd_context_model(arg),
            [arg] if arg != "model" => arg,
            _ => {
                self.flash(CONTEXT_USAGE.to_string());
                return vec![];
            }
        };
        let Some(cap) = context_count(arg) else {
            self.flash(format!("context: {CONTEXT_USAGE}, got {arg:?}"));
            return vec![];
        };
        let catalog = self.state.catalog_context_window();
        self.state.set_context_window(cap);
        self.flash(match cap {
            Some(n) if n < catalog => format!("context window: {n} tokens for this session"),
            Some(n) => format!(
                "context window: capped at {n}, the model's own {catalog} is no larger, so it applies"
            ),
            None => format!("context window restored to {catalog}"),
        });
        vec![Action::ReapplyModel]
    }

    fn cmd_context_model(&mut self, arg: &str) -> Vec<Action> {
        let Some(window) = context_count(arg) else {
            self.flash(format!("context: {CONTEXT_USAGE}, got {arg:?}"));
            return vec![];
        };
        let spec = &self.state.session.model;
        if let Some(pinned) = maki_config::model_entry(spec).and_then(|entry| entry.context_window)
        {
            self.flash(format!(
                "context window: init.lua pins {spec} at {pinned}, which beats this"
            ));
            return vec![];
        }
        if let Err(error) = maki_config::providers::set_model_context_window(spec, window) {
            self.flash(format!("context: {error}"));
            return vec![];
        }
        self.flash(match window {
            Some(n) => format!("context window: {n} tokens for {spec}"),
            None => format!("context window for {spec} follows discovery again"),
        });
        vec![Action::RebuildModel]
    }

    fn context_status(&self) -> String {
        let Some(model) = self.state.native_model() else {
            return self.cli_context();
        };
        let effective = model.context_window;
        let spec = &self.state.session.model;
        let catalog = self.state.catalog_context_window();
        match self.state.context_window {
            Some(_cap) if effective < catalog => {
                format!("context window: {effective} tokens for this session ({spec} is {catalog})")
            }
            Some(cap) => format!(
                "context window: {catalog} tokens ({spec}; capped at {cap}, which does not lower it)"
            ),
            None => format!("context window: {effective} tokens ({spec})"),
        }
    }
}

const CONTEXT_USAGE: &str =
    "expected a token count, default, or model and a token count or default";

/// `None` lifts. `Err` is a word this command does not take.
fn context_count(arg: &str) -> Option<Option<u32>> {
    match arg {
        "default" | "auto" | "off" | "0" => Some(None),
        other => other.parse::<u32>().ok().filter(|n| *n > 0).map(Some),
    }
}
