use std::path::PathBuf;

use color_eyre::Result;
use color_eyre::eyre::{bail, eyre};
use maki_agent::external::Fork;
use maki_lua::UiReply;
use maki_providers::model::EXTERNAL_PREFIX;
use maki_storage::id::MakiId;
use maki_storage::sessions::{ExternalStatus, NATIVE_AGENT};
use shell_words::split;
use tokio::sync::oneshot;

use super::{
    App, CODE, DISCONNECTED, HISTORY_ONLY, Launch, MODEL_UNAVAILABLE, Project, READ, ReviewMode,
    SessionState, Startup, Tabs, same_registration,
};
use crate::OpenSession;
use crate::app::FORK_TITLE_PREFIX;
use crate::components::Action;
use crate::components::command::{
    AGENT_COMMAND, BuiltinCommand, COMPACT_COMMAND, CONTEXT_COMMAND, CliCommands, MODEL_COMMAND,
    NEW_COMMAND, ParsedCommand, PluginAccess,
};

const AGENT_USAGE: &str = "Use /agent <name> [read|code]";
const REVIEW_FIRST: &str = "Choose changes with /review first";
const CLOSE: &str = "/close";
const TOOLS: &str = "/tools";
const REVIEW: &str = "/review";
const CLI_COMMANDS: &[BuiltinCommand] = &[
    command(CLOSE, "Close this tab", 0),
    command(TOOLS, "Jump to the latest turn’s tools", 0),
    command(
        REVIEW,
        "Browse revisions or review selected files",
        usize::MAX,
    ),
    command("/apply", "Review and apply proposed changes", usize::MAX),
    command("/discard", "Dismiss a revision", 1),
];

const fn command(name: &'static str, description: &'static str, max_args: usize) -> BuiltinCommand {
    BuiltinCommand {
        name,
        description,
        max_args,
        bang: false,
        plugin_access: PluginAccess::UserOnly,
    }
}

pub enum Command {
    New,
    Mcp(MakiId),
    Fork {
        source: MakiId,
        question: Option<String>,
    },
    ChangeDirectory(PathBuf),
    Reconnect(MakiId),
    FirstPrompt {
        session: MakiId,
        version: u64,
    },
    SwitchMode(MakiId),
    Cycle(bool),
    Close,
    Agents,
    Native,
    Focus(MakiId),
    Number(usize),
    Open {
        name: String,
        profile: String,
    },
    Models,
    Model {
        spec: String,
        reply: Option<oneshot::Sender<UiReply>>,
    },
    Configure {
        id: &'static str,
        value: String,
        reply: Option<oneshot::Sender<UiReply>>,
    },
    Reviews,
    Review {
        revision: String,
        paths: Vec<String>,
        mode: ReviewMode,
    },
    Discard(String),
}

impl Command {
    pub(crate) fn agent(args: &str) -> Result<Self> {
        let words = split(args)?;
        match words.as_slice() {
            [] => Ok(Self::Agents),
            [arg] if arg == NATIVE_AGENT => Ok(Self::Native),
            [arg] if arg.starts_with(EXTERNAL_PREFIX) => Ok(Self::model(arg.clone())),
            [arg] if let Ok(number) = arg.parse() => Ok(Self::Number(number)),
            [name, ..] if name.starts_with('/') => bail!(AGENT_USAGE),
            [name] => Ok(Self::Open {
                name: name.clone(),
                profile: READ.into(),
            }),
            [name, profile] if matches!(profile.as_str(), READ | CODE) => Ok(Self::Open {
                name: name.clone(),
                profile: profile.clone(),
            }),
            _ => bail!(AGENT_USAGE),
        }
    }

    pub(crate) fn model(spec: String) -> Self {
        Self::Model { spec, reply: None }
    }

    pub(crate) fn resolve_alias(&mut self, resolve: impl FnOnce(&str) -> Option<String>) {
        if let Self::Model { spec, .. } = self
            && !spec.starts_with(EXTERNAL_PREFIX)
            && let Some(selector) = resolve(spec)
        {
            *spec = selector;
        }
    }
}

impl Tabs {
    pub(super) async fn fork_cli(
        &mut self,
        project: &Project<'_>,
        cwd: &str,
        id: MakiId,
        question: Option<&str>,
        ui: &mut Startup<'_>,
    ) -> Result<()> {
        let source = self.idle_tab()?;
        let parent = &source.state.session;
        let agent = source.check_trust()?;
        if id != parent.id
            || parent.cwd != cwd
            || !project.agents.iter().any(|a| same_registration(a, agent))
        {
            bail!(MODEL_UNAVAILABLE);
        }
        let original = source.live()?.info();
        if !original.can_fork || original.remote_id.as_deref().is_none_or(str::is_empty) {
            bail!("This CLI session cannot fork its conversation");
        }
        if !parent
            .meta
            .external
            .as_ref()
            .is_some_and(|meta| meta.status == ExternalStatus::Completed)
        {
            let command = if question.is_some() { "/btw" } else { "/fork" };
            bail!("Wait for a complete reply to a new message before using {command}");
        }
        let mut local = OpenSession::fresh(&parent.model, cwd, &project.services.storage);
        if question.is_none() {
            local.session.replace_messages(parent.messages().to_vec());
            local
                .session
                .set_title(format!("{FORK_TITLE_PREFIX}{}", parent.title));
            local.session.meta.yolo = source.permissions.persisted_yolo();
            local.session.meta.workflow = source.state.workflow;
        }
        let launch = Launch::Fork {
            request: Fork {
                source: id,
                side_question: question.is_some(),
            },
            original,
        };
        if let Some(mut tab) = project
            .open_interactive(local, &agent.name, source.profile(), launch, ui)
            .await?
        {
            if let Some(question) = question {
                let fork = tab
                    .state
                    .cli_mut()
                    .connection
                    .take()
                    .ok_or_else(|| eyre!(DISCONNECTED))?;
                let source = self.focused_app();
                source.input_box.handle_paste(tab.input_box.buffer.value());
                fork.answer_aside(source, question);
            } else {
                if let Some(meta) = &mut tab.state.session_mut().meta.external {
                    meta.status = ExternalStatus::Completed;
                }
                if let Err(error) = tab.save() {
                    tab.close().await?;
                    return Err(error);
                }
                self.push_external(tab);
            }
        }
        Ok(())
    }
}

impl SessionState {
    pub(crate) fn cli_commands(&self) -> Option<CliCommands> {
        let cli = self.as_cli()?;
        let info = cli
            .connection
            .connected()
            .map(|c| c.session.info())
            .unwrap_or_default();
        Some(CliCommands {
            extra: CLI_COMMANDS,
            review: cli.agent.as_ref().is_some_and(|agent| {
                self.session.meta.external.as_ref().is_some_and(|meta| {
                    meta.identity.profile == CODE
                        && (!agent.project_tools || !meta.artifacts.is_empty())
                })
            }),
            fork: info.can_fork,
            fast: info.fast().is_some(),
            workflow: info.can_workflow,
            mcp: info.can_mcp,
        })
    }
}

impl App {
    pub(crate) fn cli_command(&mut self, cmd: &ParsedCommand) -> Result<Option<Vec<Action>>> {
        if !self.is_cli() {
            return Ok(None);
        }
        let external = |command| Ok(Some(vec![Action::External(command)]));
        let name = cmd.name.as_str();
        let args = &cmd.args;
        if matches!(
            name,
            "/thinking" | "/fast" | "/fork" | "/btw" | COMPACT_COMMAND
        ) {
            if self.can_reconnect() {
                bail!("Send a message to reconnect before using {name}");
            }
            if self.live().is_ok_and(|session| session.is_closed()) {
                bail!(DISCONNECTED);
            }
            if self.is_cli_history() {
                bail!(HISTORY_ONLY);
            }
        }
        if let Some(reason) = self.command_palette.cli_unavailable(name) {
            if args.is_empty() {
                self.flash(reason.into());
                return Ok(Some(vec![]));
            }
            bail!(reason);
        }
        match name {
            "/mcp" => return external(Command::Mcp(self.state.session.id)),
            "/fast" => {
                return external(Command::Configure {
                    id: "fast",
                    value: if self.state.fast { "off" } else { "on" }.into(),
                    reply: None,
                });
            }
            TOOLS => self.show_tools(),
            COMPACT_COMMAND => self.compact(args.clone())?,
            CONTEXT_COMMAND if args.is_empty() => self.state.cli_mut().notice = self.cli_context(),
            CONTEXT_COMMAND => bail!("The CLI manages its context window"),
            "/yolo" if self.is_cli_history() => bail!(HISTORY_ONLY),
            "/fork" => {
                return external(Command::Fork {
                    source: self.state.session.id,
                    question: None,
                });
            }
            NEW_COMMAND => return external(Command::New),
            CLOSE => return external(Command::Close),
            AGENT_COMMAND => return external(Command::agent(args)?),
            MODEL_COMMAND if !args.is_empty() && !args.contains('/') => {
                return external(Command::Configure {
                    id: "model",
                    value: args.clone(),
                    reply: None,
                });
            }
            REVIEW | "/apply" | "/discard" => return external(self.review_command(name, args)?),
            _ => return Ok(None),
        }
        Ok(Some(Vec::new()))
    }

    pub(crate) fn cli_context(&self) -> String {
        self.usage()
            .and_then(super::usage_summary)
            .unwrap_or_else(|| "No usage reported".into())
    }

    fn review_command(&mut self, name: &str, args: &str) -> Result<Command> {
        Ok(match name {
            "/apply" if args.is_empty() => self
                .state
                .cli_mut()
                .review
                .offer
                .take()
                .ok_or_else(|| eyre!(REVIEW_FIRST))?,
            "/discard" if args.is_empty() => {
                let Some(Command::Review { revision, .. }) = &self.state.cli().review.offer else {
                    bail!(REVIEW_FIRST);
                };
                Command::Discard(revision.clone())
            }
            "/discard" => Command::Discard(args.to_owned()),
            REVIEW if args.is_empty() => Command::Reviews,
            _ => {
                let mut words = split(args)?.into_iter();
                let revision = words
                    .next()
                    .ok_or_else(|| eyre!("Select a revision with {name} ID"))?;
                Command::Review {
                    revision,
                    paths: words.collect(),
                    mode: if name == "/apply" {
                        ReviewMode::Apply
                    } else {
                        ReviewMode::Inspect
                    },
                }
            }
        })
    }
}
