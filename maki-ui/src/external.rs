mod browser;
mod commands;
mod handoff;
pub(crate) use handoff::ConversationExcerpt;
mod reload;
mod review;
pub use self::reload::{Reopen, session_owner};
mod tools;

use self::handoff::ModelHandoff;
use self::review::{Discard, Review, ReviewMode};
use self::tools::ToolRow;
use maki_agent::agent::load_instructions;
use maki_agent::permissions::PermissionManager;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::agent::model_slots::build_slot;
use crate::components::model_picker::{ModelPicker, ModelPickerAction, PickerMemory};
use arc_swap::ArcSwapOption;
use color_eyre::eyre::{bail, eyre};
use color_eyre::{Report, Result};
use crossterm::event::{Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::FutureExt;
use futures::future::join_all;
use maki_agent::external::{
    CODE, Choice, Choices, Descriptor, Event, Fork, Open, Operation, Outcome, Progress,
    ProjectTools, READ, RESEARCH, Session, SessionError, SessionInfo, Status, Turn, Usage,
    sha256_hex,
};
use maki_agent::tools::ToolFilter;
use maki_agent::{
    AgentConfig, CancelToken, Envelope, McpCommand, McpConfigErrors, McpHandle, McpSession,
    McpSnapshotReader, ModelSlot, UiWaker, mcp,
};
use maki_config::{ModelPolicy, ToolKey, UiConfig};
use maki_lua::session_snapshot::STATUS_IDLE;
use maki_lua::{
    EventHandle, InputMode, PackPlan, PluginHost, PluginReach, SessionEndReason, UiAction, UiReply,
};

pub(crate) use self::commands::Command;
use maki_providers::model::EXTERNAL_PREFIX;
use maki_providers::model_registry;
use maki_providers::models_cache::ModelList;
use maki_providers::provider::startup_model_specs;
use maki_providers::{ContentBlock, Message, Model, Role, Timeouts};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::input_history::InputHistory;
use maki_storage::model::{read_expanded_providers, read_recents};
use maki_storage::sessions::{
    EXTERNAL_TOOL_LIMIT as TOOL_LIMIT, ExternalIdentity, ExternalMeta, ExternalStatus,
    NATIVE_AGENT, StoredMode,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::widgets::{Paragraph, Wrap};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::{OnceCell, oneshot};
use tokio::task::unconstrained;
use tracing::warn;

use crate::app::session_state::rules_to_stored;
use crate::app::shell::{ShellEvents, parse_shell_prefix};
use crate::app::{App, AppServices, Backend, EXIT_WORD, Mode, SessionState};
use crate::backend::Tui;
use crate::components::btw_modal::BtwEvent;
use crate::components::command::{COMPACT_COMMAND, USAGE_COMMAND};
use crate::components::input::{COMMAND_PREFIX, InputAction, InputBox, Placeholder, sent_text};
use crate::components::keybindings::key;
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::mcp_picker::McpPicker;
use crate::components::scrollbar::ScrollOwner;
use crate::components::status_bar::UsageStats;
use crate::components::{
    Action, DisplayMessage, DisplayRole, ExitRequest, Overlay, Status as UiStatus,
};
use crate::event_loop::{
    ACTION_UNAVAILABLE, MODEL_BUSY_ERR, PendingFocus, SessionRuntime, SessionStatus, Ui, UiDriver,
    UiState, Wake, Workspace, drive, persist_pick,
};
use crate::input::InputReader;
use crate::present::{Caret, present};
use crate::repaint::Cadence;
use crate::text_buffer::{Writers, sanitize};
use crate::{AppSession, OpenSession};

const EDIT_HINT: &str = "Ready   Tab for Build · private copy";
const PLAN_HINT: &str = "Ready   Private copy · Tab for Plan";
const TOOL_LABEL_LIMIT: usize = 256;
const ALLOWANCE_UNAVAILABLE: &str = "Allowance unavailable";
const COMPACT_UNAVAILABLE: &str = "Compaction unavailable for this session";
const RETRYING: &str = "Retrying API request, attempt";
const COMPACTING: &str = "Compacting context   Esc cancel";
const COMPACTED: &str = "Context compacted";
pub const CONFIG_FALLBACK_WARNING: &str = "config reload failed, using previous config";
const MODEL_UNAVAILABLE: &str = "External model unavailable or blocked by policy";
const MODEL_CANCELLED: &str = "External model selection cancelled";
const CONTROL_BUSY: &str = "Wait for the current command or press Esc to cancel";
const PREVIEW_LIMIT: usize = 65536;
const QUEUE_LIMIT: usize = 16;
pub(crate) const RELOAD_DRAFTS: &str = "Finish queued prompts and clear drafts before reloading";
const TRUST_CHANGED: &str = "Project trust changed. Review the project and restart Maki.";
const SHUTDOWN_FAILED: &str = "CLI shutdown unconfirmed. Restart Maki before changing directory.";
const DISCONNECTED: &str = "Disconnected. Choose a model with /model.";

pub(crate) const HISTORY_ONLY: &str = "Start a fresh session with /model.";
const RETRY_RESUME: &str = "Use /reload to retry or /model to start fresh.";
const HISTORY_REVIEW: &str = "/review to inspect changes";
const RECONNECT_DETAIL_LIMIT: usize = 160;
const CANCELLED_RESUME: &str = "Send a message to reconnect.";
const CANCELLED_NO_RESUME: &str = "Cancelled. No saved CLI session. Use /model to start a new one.";
const RECOVERED: &str = "Reconnected. Last turn interrupted. Check changes before continuing.";
const UNSENT: &str = "Prompt not sent. Review the draft before sending.";
const UNSENT_CONTEXT: &str = "Prompt not sent. Check the draft and reattach any missing context.";

pub enum Handoff {
    Native {
        tabs: Box<Tabs>,
        native: Option<Box<OpenSession>>,
    },
    Reload {
        tabs: Reopen,
        pack: Option<PackPlan>,
    },
}

pub enum Selection {
    Start {
        tab: Box<OpenSession>,
        name: String,
        profile: Option<String>,
        picked: Option<InitialModel>,
        initial: Option<String>,
    },
    Reload(Reopen),
}

pub struct InitialModel {
    pub spec: String,
    driver: Option<Box<UiDriver>>,
}

impl InitialModel {
    /// The folder trust card takes over the TTY and may reload UI settings.
    pub fn release_terminal(&mut self) {
        self.driver = None;
    }
}

pub struct Project<'a> {
    pub services: &'a AppServices,
    pub agents: Vec<Descriptor>,
    pub permissions: Arc<PermissionManager>,
    pub config: &'a AgentConfig,
    pub max_log_bytes: u64,
    pub timeouts: Timeouts,
    pub policy: &'a ModelPolicy,
}

fn clean_error(message: &str) -> &str {
    let message = message.strip_prefix("runtime error: ").unwrap_or(message);
    message.strip_prefix("Internal error: ").unwrap_or(message)
}

fn can_resume(meta: &ExternalMeta, agent: &Descriptor) -> bool {
    matches!(
        meta.status,
        ExternalStatus::Completed
            | ExternalStatus::Cancelled
            | ExternalStatus::Failed
            | ExternalStatus::Limited
            | ExternalStatus::Refused
    ) || (meta.status == ExternalStatus::Interrupted && agent.resume_interrupted)
}

/// Nothing was sent, so there is no remote conversation to resume.
fn unused(session: &AppSession, meta: &ExternalMeta) -> bool {
    session.messages().is_empty()
        && meta.status == ExternalStatus::Idle
        && meta.artifacts.is_empty()
}

fn queue_opening_prompt(draft: &mut InputBox, prompts: &mut Vec<String>, aside: bool) -> String {
    let text = sent_text(draft.buffer.value());
    if aside
        || text == EXIT_WORD
        || text.starts_with(COMMAND_PREFIX)
        || parse_shell_prefix(text).is_some()
    {
        return "Press Enter again when the tab is ready".into();
    }
    if prompts.len() == QUEUE_LIMIT {
        return "Queue full. Finish this draft when the tab is ready.".into();
    }
    prompts.push(text.to_owned());
    draft.discard();
    format!("{} queued", prompts.len())
}

fn shutdown_unconfirmed(error: &Report) -> bool {
    matches!(
        error.downcast_ref::<SessionError>(),
        Some(SessionError::ShutdownUnconfirmed)
    )
}

enum Launch {
    Print {
        reviewer: Option<String>,
    },
    Interactive(Option<String>),
    Fork {
        request: Fork,
        original: SessionInfo,
    },
}

struct Connection {
    session: Session,
    closed: oneshot::Receiver<()>,
}

impl Connection {
    fn thinking(&self) -> Option<Choice> {
        self.session.info().choices.remove("thinking")
    }

    async fn shutdown(self) -> Result<()> {
        self.session.close();
        self.closed
            .await
            .map_err(|_| SessionError::ShutdownUnconfirmed)?;
        Ok(())
    }

    fn answer_aside(self, app: &mut App, question: &str) {
        let tx = app.btw_sender(question);
        let text = App::side_question_text(question);
        tokio::spawn(async move {
            let answer: Result<String> = async {
                let turn = self.session.side_question(text)?;
                tokio::select! {
                    _ = tx.closed() => {
                        turn.cancel.cancel();
                        bail!("Side question cancelled");
                    }
                    result = turn.result => completed(result??),
                }
            }
            .await;
            let event = match self.shutdown().await.and(answer) {
                Ok(text) => {
                    let _ = tx.send(BtwEvent::TextDelta(visible(&text))).await;
                    BtwEvent::Done
                }
                Err(err) => BtwEvent::Error(visible(&err.to_string())),
            };
            let _ = tx.send(event).await;
        });
    }

    async fn reconnect(self, meta: &ExternalMeta) -> Result<Option<Self>> {
        let mut info = self.session.info();
        info.choices.remove("fast");
        if info.remote_id != meta.remote_id
            || info.choices.get("model").map(|choice| &choice.current)
                != meta.identity.model.as_ref()
            || info.choices.len() != meta.identity.options.len()
            || info
                .choices
                .iter()
                .any(|(id, choice)| meta.identity.options.get(id) != Some(&choice.current))
        {
            warn!("CLI session identity or options changed during reconnect");
            self.shutdown().await?;
            return Ok(None);
        }
        Ok(Some(self))
    }
}

enum ConnectionState {
    Blank(Option<Choice>),
    Connected(Connection),
    History(String),
    Retry(String),
}

impl ConnectionState {
    fn unavailable(&self) -> &str {
        match self {
            Self::History(message) | Self::Retry(message) if !message.is_empty() => message,
            _ => HISTORY_ONLY,
        }
    }

    fn connected(&self) -> Option<&Connection> {
        match self {
            Self::Connected(connection) => Some(connection),
            _ => None,
        }
    }

    fn take(&mut self) -> Option<Connection> {
        match mem::replace(self, Self::History(String::new())) {
            Self::Connected(connection) => Some(connection),
            _ => None,
        }
    }
}

struct ConfigChange {
    id: &'static str,
    value: String,
    confirmation: oneshot::Receiver<Result<(), SessionError>>,
    reply: Option<oneshot::Sender<UiReply>>,
}

/// Keep the previous turn and attachments until the CLI accepts the prompt.
#[derive(Default)]
struct PendingPrompt {
    handoff: Option<ConversationExcerpt>,
    shell: Vec<Message>,
    status: ExternalStatus,
    digest: Option<String>,
    usage: Option<Usage>,
    tools: Vec<String>,
}

impl PendingPrompt {
    fn restore_turn(self, session: &mut AppSession) {
        if let Some(meta) = &mut session.meta.external {
            meta.status = self.status;
            meta.prompt_digest = self.digest;
            meta.last_usage = self.usage;
            meta.last_tools = self.tools;
        }
    }
}

pub(crate) struct Cli {
    pending: Option<PendingPrompt>,
    change: Option<ConfigChange>,
    agent: Option<Descriptor>,
    mcp: Option<McpSession>,
    mcp_signatures: Option<String>,
    review: Review,
    alternate: Option<AlternateMode>,
    discard: Option<Discard>,
    connection: ConnectionState,
    turn: Option<Turn>,
    preview_bytes: usize,
    tools: Vec<ToolRow>,
    notice: String,
    allowance: Option<String>,
    name: String,
}

impl Cli {
    fn partner(&self) -> Option<MakiId> {
        self.alternate.as_ref()?.session
    }

    fn needs_approval(&self) -> bool {
        self.discard.is_some() || self.review.awaiting_approval()
    }

    fn model_alias(&self) -> Option<&str> {
        self.agent.as_ref()?.model_alias.as_deref()
    }

    fn tool_source(&self) -> &str {
        self.model_alias().unwrap_or(&self.name)
    }
}

impl SessionState {
    fn cli_identity(&self) -> Option<&ExternalIdentity> {
        self.session
            .meta
            .external
            .as_ref()
            .map(|meta| &meta.identity)
    }

    pub(crate) fn cli_history(&self, limit: usize) -> InputHistory {
        let mut history = InputHistory::in_memory(limit);
        let prompts = self
            .session
            .messages()
            .iter()
            .filter(|message| message.role == Role::User)
            .filter_map(Message::first_text_content)
            .rev()
            .take(limit)
            .collect::<Vec<_>>();
        for text in prompts.into_iter().rev() {
            let text = sanitize(text);
            if !sent_text(&text).starts_with(COMMAND_PREFIX) {
                history.push(text);
            }
        }
        history
    }

    fn as_cli(&self) -> Option<&Cli> {
        match &self.backend {
            Backend::Cli(cli) => Some(cli),
            Backend::Native(_) => None,
        }
    }

    fn cli(&self) -> &Cli {
        self.as_cli()
            .unwrap_or_else(|| unreachable!("external tab"))
    }

    fn cli_mut(&mut self) -> &mut Cli {
        let Backend::Cli(cli) = &mut self.backend else {
            unreachable!("external tab")
        };
        cli
    }
}

struct AlternateMode {
    profile: &'static str,
    session: Option<MakiId>,
    seen: usize,
}

impl AlternateMode {
    fn available(
        local: &OpenSession,
        agent: &Descriptor,
        permissions: &PermissionManager,
        connection: &ConnectionState,
    ) -> Option<Self> {
        if !agent.selectable
            || matches!(
                connection,
                ConnectionState::History(_) | ConnectionState::Retry(_)
            )
        {
            return None;
        }
        let profile = match local
            .session
            .meta
            .external
            .as_ref()?
            .identity
            .profile
            .as_str()
        {
            READ => CODE,
            CODE => READ,
            _ => return None,
        };
        agent.allows_profile(permissions, profile).then_some(Self {
            profile,
            session: None,
            seen: 0,
        })
    }
}

fn same_registration(a: &Descriptor, b: &Descriptor) -> bool {
    a.generation == b.generation && a.plugin == b.plugin && a.name == b.name
}

fn remember_choices(meta: &mut ExternalMeta, mut choices: Choices) {
    // Speed is a live request preference. Never restore premium usage on reopen.
    choices.remove("fast");
    meta.model_display = choices
        .get_mut("model")
        .and_then(|choice| choice.label.take());
    let identity = &mut meta.identity;
    identity.options = choices.into_iter().map(|(id, c)| (id, c.current)).collect();
    identity.model = identity.options.get("model").cloned();
}

fn fresh_meta(agent: &Descriptor, profile: &str, cwd: &str, info: SessionInfo) -> ExternalMeta {
    let mut meta = ExternalMeta {
        identity: ExternalIdentity {
            agent: agent.name.clone(),
            plugin: agent.plugin.clone(),
            profile: profile.into(),
            ..Default::default()
        },
        project: cwd.into(),
        remote_id: info.remote_id,
        status: ExternalStatus::Idle,
        ..Default::default()
    };
    remember_choices(&mut meta, info.choices);
    meta
}

fn usage_summary(usage: &Usage) -> Option<String> {
    let mut fields = Vec::new();
    if let Some(total) = usage.total_tokens {
        fields.push(format!("{total} tokens"));
    }
    if let Some(input) = usage.input_tokens {
        fields.push(format!("{input} in"));
    }
    if let Some(output) = usage.output_tokens {
        fields.push(format!("{output} out"));
    }
    if let Some(read) = usage.cached_read_tokens {
        fields.push(format!("cache read {read}"));
    }
    if let Some(write) = usage.cached_write_tokens {
        fields.push(format!("cache write {write}"));
    }
    if let (Some(used), Some(size)) = (usage.used, usage.size) {
        fields.push(format!("context {used}/{size}"));
    }
    (!fields.is_empty()).then(|| fields.join("  "))
}

fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn completed(outcome: Outcome) -> Result<String> {
    if outcome.status != Status::Completed {
        let status = outcome.status.as_str();
        if let Some(reason) = outcome.error.as_deref().filter(|s| !s.is_empty()) {
            bail!("CLI turn {status}: {}", visible(clean_error(reason)));
        }
        bail!("CLI turn {status}");
    }
    Ok(outcome.text)
}

fn transcript(tab: &OpenSession) -> String {
    tab.session
        .messages()
        .iter()
        .filter_map(|m| {
            let label = if m.role == Role::User { "You" } else { "Maki" };
            Some(format!("{label}  {}\n\n", visible(m.first_text_content()?)))
        })
        .collect()
}

pub fn history(tab: &OpenSession) -> Result<()> {
    let meta = tab
        .session
        .meta
        .external
        .as_ref()
        .ok_or_else(|| eyre!("Missing external session metadata"))?;
    println!(
        "{}  {}  {}",
        visible(&meta.identity.agent),
        meta.identity.profile,
        visible(meta.status.as_str())
    );
    for tool in &meta.last_tools {
        println!("{}", visible(tool));
    }
    if let Some(summary) = meta.last_usage.as_ref().and_then(usage_summary) {
        println!("Last turn   {summary}");
    }
    for id in &meta.artifacts {
        println!("Changes {}", visible(id));
    }
    println!(
        "{}History only. Start a fresh session with -m to send a prompt.",
        transcript(tab)
    );
    Ok(())
}

pub enum PrintRequest<'a> {
    Prompt(String),
    Check(&'a str),
    Review {
        level: &'a str,
        expected: Value,
        prompt: String,
    },
}

async fn verify_reviewer(tab: &App, name: &str, level: &str) -> Result<Value> {
    let session = tab.live()?;
    let before = session.info();
    let installation = before
        .review_installation
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            eyre!("The plugin cannot verify the reviewer installation. Upgrade the ACP plugin")
        })?;
    let tools = &before.review_tools;
    if tools.is_empty()
        || tools
            .iter()
            .any(|t| !matches!(t.as_str(), "read" | "glob" | "grep" | "index" | "list"))
    {
        bail!(
            "This plugin did not confirm a restricted reviewer tool list. Upgrade the ACP plugin"
        );
    }
    let choice = before
        .choices
        .get("thinking")
        .ok_or_else(|| eyre!("No verified thinking levels"))?;
    if choice.current != level {
        if !choice.values.iter().any(|v| v == level) {
            let levels = if choice.values.is_empty() {
                choice.current.clone()
            } else {
                choice.values.join(", ")
            };
            bail!("Unsupported thinking level {level}. Available levels are {levels}");
        }
        session.configure("thinking", level).await?;
    }
    let after = session.info();
    let model = after
        .choices
        .get("model")
        .ok_or_else(|| eyre!("No verified reviewer model"))?;
    if before.choices.get("model") != Some(model)
        || after.review_tools != *tools
        || after.review_installation != before.review_installation
        || after
            .choices
            .get("thinking")
            .is_none_or(|v| v.current != level)
    {
        bail!("Reviewer model, tools or thinking changed");
    }
    Ok(json!({
        "type": "reviewer", "requested": tab.state.cli().model_alias().unwrap_or(name), "model": model.current, "thinking": level,
        "supported": choice.values, "tools": tools, "profile": READ,
        "cwd": tab.state.session.cwd, "installation": installation,
    }))
}

impl Project<'_> {
    async fn open(
        &self,
        mut local: OpenSession,
        name: &str,
        profile: &str,
        stop: CancelToken,
        launch: Launch,
    ) -> Result<App> {
        let interactive = !matches!(launch, Launch::Print { .. });

        let (fork, original, thinking, reviewer) = match launch {
            Launch::Fork { request, original } => (Some(request), Some(original), None, None),
            Launch::Interactive(thinking) => (None, None, thinking, None),
            Launch::Print { reviewer } => (None, None, None, reviewer),
        };
        let agent = self.agents.iter().find(|a| a.name == name).ok_or_else(|| {
            eyre!("CLI model {name:?} unavailable. Check the plugin and its run permission")
        })?;
        if !agent.supports_profile(profile) {
            let mode = if profile == CODE { "Build" } else { "Plan" };
            bail!("This model does not support {mode}. Choose another model.");
        }
        if self.policy.is_restrictive() {
            bail!("The CLI cannot confirm its model under this model policy");
        }
        let mut notice = String::new();
        let saved = local.session.meta.external.as_ref();
        if let Some(meta) = saved
            && (meta.identity.agent != agent.name
                || meta.identity.plugin != agent.plugin
                || meta.identity.profile != profile
                || meta.project != local.session.cwd
                || meta.status == ExternalStatus::Imported)
        {
            bail!("This history cannot be attached to the selected model");
        }
        let mut thinking = thinking;
        if interactive
            && let Some(meta) = saved
            && unused(&local.session, meta)
        {
            thinking = meta.identity.options.get("thinking").cloned().or(thinking);
            local.session.meta.external = None;
        }
        let saved = local.session.meta.external.as_ref();
        let permissions = Arc::new(self.permissions.fork());
        App::restore_permissions(&permissions, &local.session.meta);
        let history = |reason: &str| {
            let action = if profile == CODE && saved.is_some_and(|meta| !meta.artifacts.is_empty())
            {
                HISTORY_REVIEW
            } else if saved.is_some_and(|meta| meta.remote_id.is_some() && can_resume(meta, agent))
            {
                RETRY_RESUME
            } else {
                HISTORY_ONLY
            };
            ConnectionState::Retry(format!("{reason}. {action}"))
        };
        let connect = async {
            if !permissions.project_still_trusted(Path::new(&local.session.cwd)) {
                bail!(TRUST_CHANGED);
            }
            agent
                .check_access(&permissions, profile)
                .map_err(|reason| eyre!(reason))?;
            let resume_id = match saved {
                Some(meta) if !can_resume(meta, agent) => {
                    return Ok(history("Last turn did not finish"));
                }
                Some(meta) if meta.remote_id.as_deref().is_none_or(str::is_empty) => {
                    return Ok(history("No saved CLI session"));
                }
                Some(_) if !interactive => {
                    return Ok(history("Resume requires an interactive session"));
                }
                Some(meta) => meta.remote_id.clone(),
                None => None,
            };
            let interrupted = saved.filter(|meta| {
                agent.resume_interrupted
                    && matches!(
                        meta.status,
                        ExternalStatus::Interrupted
                            | ExternalStatus::Cancelled
                            | ExternalStatus::Failed
                    )
            });
            let interrupted_prompt = interrupted
                .and_then(|_| local.session.messages().last())
                .filter(|message| message.role == Role::User)
                .and_then(Message::user_text)
                .map(str::to_owned);
            let (session, closed) = self
                .services
                .lua_event_handle
                .open_external(Open {
                    stop,
                    interactive,
                    reviewer,
                    tool_output_lines: self.services.ui_config.tool_output_lines,
                    tool_filter: ToolFilter::configured(self.config),
                    resume_id,
                    interrupted_prompt,
                    interrupted_digest: interrupted.and_then(|m| m.prompt_digest.clone()),
                    fork,
                    agent: agent.clone(),
                    session: local.session.id,
                    profile: profile.into(),
                    cwd: PathBuf::from(&local.session.cwd),
                    permissions: Arc::clone(&permissions),
                    instructions: load_instructions(&local.session.cwd, &self.config.instructions),
                })
                .await?;
            Ok(ConnectionState::Connected(Connection { session, closed }))
        };
        let connection = match connect.await {
            Ok(ConnectionState::Connected(connection)) => match saved {
                Some(meta) => match connection.reconnect(meta).await? {
                    Some(connection) => {
                        notice = if matches!(
                            meta.status,
                            ExternalStatus::Interrupted | ExternalStatus::Cancelled
                        ) {
                            RECOVERED.into()
                        } else if profile == CODE && !agent.project_tools {
                            "Reconnected to private copy".into()
                        } else {
                            "Reconnected".into()
                        };
                        ConnectionState::Connected(connection)
                    }
                    None => history("Session or model settings changed"),
                },
                None if let Some(mut parent) = original => {
                    let mut child = connection.session.info();
                    parent.choices.remove("fast");
                    child.choices.remove("fast");
                    if child.remote_id.as_deref().is_none_or(str::is_empty)
                        || child.remote_id == parent.remote_id
                        || child.choices != parent.choices
                    {
                        connection.shutdown().await?;
                        bail!("The CLI did not confirm an independent fork with the same settings");
                    }
                    notice = format!("Forked, {} to switch back", key::SESSIONS.label);
                    ConnectionState::Connected(connection)
                }
                None => {
                    if let Some(level) = thinking
                        && connection
                            .thinking()
                            .is_none_or(|choice| choice.current != level)
                        && let Err(err) = connection.session.configure("thinking", &level).await
                    {
                        connection.shutdown().await?;
                        bail!(
                            "Could not set thinking to {level}: {err}. Choose a level with /thinking"
                        );
                    }
                    ConnectionState::Connected(connection)
                }
            },
            Ok(state) => state,
            Err(err) if shutdown_unconfirmed(&err) => return Err(err),
            Err(err) if saved.is_some() => {
                warn!(agent = %agent.name, %err, "CLI reconnect failed");
                let error = err.to_string();
                let detail = error.lines().next().unwrap_or_default();
                let detail = clean_error(detail);
                let reason: String = detail
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(RECONNECT_DETAIL_LIMIT)
                    .collect();
                history(if reason.is_empty() {
                    "Could not reconnect"
                } else {
                    reason.trim_end_matches('.')
                })
            }
            Err(err) => return Err(err),
        };
        let unsent = saved.is_some()
            && connection
                .connected()
                .is_some_and(|c| c.session.info().unsent);
        if saved.is_none()
            && let ConnectionState::Connected(active) = &connection
        {
            if let Some(spec) = agent.model_spec(self.policy) {
                local.session.set_model(spec);
            }
            local.session.meta.mode = Some(if profile == CODE {
                StoredMode::Build
            } else {
                StoredMode::Plan
            });
            local.session.meta.external = Some(fresh_meta(
                agent,
                profile,
                &local.session.cwd,
                active.session.info(),
            ));
        }
        let mut app = App::for_cli(
            local,
            self.services,
            permissions,
            Some(agent.clone()),
            connection,
            notice,
        );
        if unsent {
            app.restore_unsent()?;
        }
        Ok(app)
    }

    pub async fn print(
        &self,
        local: OpenSession,
        name: &str,
        request: PrintRequest<'_>,
        stop: CancelToken,
    ) -> Result<()> {
        let launch = Launch::Print {
            reviewer: match &request {
                PrintRequest::Prompt(_) => None,
                PrintRequest::Check(level) | PrintRequest::Review { level, .. } => {
                    Some((*level).to_owned())
                }
            },
        };
        let mut tab = self.open(local, name, READ, stop.clone(), launch).await?;
        let result = async {
            if stop.is_cancelled() {
                bail!("external startup interrupted");
            }
            let prompt = match request {
                PrintRequest::Prompt(prompt) => prompt,
                PrintRequest::Check(level) => return Ok(verify_reviewer(&tab, name, level).await?.to_string()),
                PrintRequest::Review { level, expected, prompt } => {
                    let metadata = verify_reviewer(&tab, name, level).await?;
                    if metadata != expected {
                        bail!("Reviewer installation, checkout or settings changed. Repeat --reviewer check");
                    }
                    eprintln!("{metadata}");
                    prompt
                }
            };
            if stop.is_cancelled() {
                bail!("external startup interrupted");
            }
            tab.send(prompt)?;
            loop {
                tokio::select! {
                    _ = stop.cancelled() => {
                        tab.stop();
                        bail!("CLI turn interrupted")
                    }
                    result = tab.next() => if let Some(outcome) = result? {
                        return completed(outcome);
                    }
                }
            }
        }
        .await;
        if let Ok(answer) = &result {
            println!("{}", visible(answer));
        }
        let closed = tab.close().await;
        result?;
        closed
    }

    fn blank_tab(&self, open: OpenSession, agent: &Descriptor, thinking: Option<Choice>) -> App {
        App::for_cli(
            open,
            self.services,
            Arc::new(self.permissions.fork()),
            Some(agent.clone()),
            ConnectionState::Blank(thinking),
            "New session".into(),
        )
    }

    async fn open_interactive(
        &self,
        local: OpenSession,
        name: &str,
        profile: &str,
        launch: Launch,
        ui: &mut Startup<'_>,
    ) -> Result<Option<App>> {
        let Startup {
            terminal,
            input,
            stop,
        } = ui;
        let (cancel, startup) = stop.child();
        let selected = self.agents.iter().find(|agent| agent.name == name);
        let model = selected
            .and_then(|agent| agent.model_alias.as_deref())
            .unwrap_or(name);
        let mut heading = format!("Opening {model}…   Esc cancel");
        if profile == CODE
            && let Some(agent) = selected
        {
            heading.push('\n');
            heading.push_str(&agent.display_name);
        }
        let aside = matches!(&launch, Launch::Fork { request, .. } if request.side_question);
        let mut opening = Box::pin(self.open(local, name, profile, startup, launch));
        let mut draft = InputBox::new(Default::default(), self.services.ui_config.max_input_lines);
        let mut prompts = Vec::new();
        let mut hint = String::new();
        let heading = Paragraph::new(heading).wrap(Wrap { trim: false });
        let mut first = loop {
            terminal.draw(|frame| {
                let area = frame.area();
                let [status, editor, footer] = Layout::vertical([
                    Constraint::Min(1),
                    Constraint::Length(draft.height(area.width)),
                    Constraint::Length(1),
                ])
                .areas(area);
                frame.render_widget(&heading, status);
                frame.render_widget(Paragraph::new(hint.as_str()), footer);
                if let Some(cursor) = draft.view(
                    frame,
                    editor,
                    Placeholder::Blank,
                    Style::default().fg(Color::Cyan),
                    None,
                ) {
                    frame.set_cursor_position(cursor);
                }
            })?;
            tokio::select! {
                result = &mut opening => break result?,
                event = input.next() => {
                    match event {
                        Some(Input::Paste(text)) => {
                            draft.handle_paste(&text);
                            continue;
                        }
                        Some(Input::Key(key)) if key.kind != KeyEventKind::Release => match key.code {
                            KeyCode::Esc => {}
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {}
                            _ => {
                                if matches!(draft.handle_key(key, InputMode::Insert), InputAction::Submit)
                                    && !draft.is_empty()
                                {
                                    hint = queue_opening_prompt(&mut draft, &mut prompts, aside);
                                }
                                continue;
                            }
                        },
                        Some(_) => continue,
                        None => {}
                    }
                    cancel.cancel();
                    match opening.await {
                        Ok(tab) => tab.close().await?,
                        Err(err) if shutdown_unconfirmed(&err) => return Err(err),
                        Err(_) => {}
                    }
                    return Ok(None);
                }
            }
        };
        first.finish_opening(draft, prompts);
        Ok(Some(first))
    }

    pub async fn interactive(
        &mut self,
        host: &mut PluginHost,
        mut selection: Selection,
        warnings: Vec<String>,
        stop: CancelToken,
        exit_on_done: bool,
    ) -> Result<Option<Handoff>> {
        let waker = host.ui_waker();
        let actions = host
            .ui_action_rx()
            .ok_or_else(|| eyre!("Plugin UI already in use"))?;
        let driver = match &mut selection {
            Selection::Start {
                picked: Some(pick), ..
            } => pick.driver.take(),
            _ => None,
        };
        let mut driver = match driver {
            Some(driver) => driver,
            None => Box::new(UiDriver::new(self.max_log_bytes, &self.services.ui_config).await?),
        };
        let UiDriver {
            terminal,
            input,
            state,
            ..
        } = driver.as_mut();
        let mut native = None;
        let mut tabs = Tabs {
            exit_after_cli: exit_on_done,
            ..Tabs::default()
        };
        let result = async {
            let mut ui = Startup {
                terminal,
                input,
                stop: &stop,
            };
            let initial = match selection {
                Selection::Start {
                    tab,
                    name,
                    profile,
                    picked,
                    initial,
                } => {
                    let profile = profile
                        .as_deref()
                        .or_else(|| {
                            self.agents
                                .iter()
                                .find(|a| a.name == name)?
                                .default_profile(&self.permissions)
                        })
                        .unwrap_or(READ);
                    let Some(first) = self
                        .open_interactive(*tab, &name, profile, Launch::Interactive(None), &mut ui)
                        .await?
                    else {
                        return Ok(false);
                    };
                    if picked.is_some() {
                        let spec = &first.state.session.model;
                        persist_pick(&self.services.storage, spec, spec);
                    }
                    tabs.push_external(first);
                    initial
                }
                Selection::Reload(saved) => {
                    saved.restore(&mut tabs, self, &stop, ui.terminal).await?;
                    None
                }
            };
            for warning in state.theme_warnings.drain(..).chain(warnings) {
                tabs.startup_warning(warning);
            }
            if stop.is_cancelled() {
                return Ok(false);
            }
            if let Some(text) = initial.filter(|s| !s.trim().is_empty()) {
                tabs.focused_app().send(text)?;
            }
            let mut workspace = Direct {
                project: self,
                ui,
                state,
                tabs: &mut tabs,
                actions,
                waker,
                native: &mut native,
            };
            workspace.next_focus();
            drive(&mut workspace).await?;
            Ok(tabs.present() && !tabs.focused())
        }
        .await;
        if matches!(result, Ok(true)) {
            tabs.driver = Some(driver);
            return Ok(Some(Handoff::Native {
                tabs: Box::new(tabs),
                native: native.map(Box::new),
            }));
        }
        state.clear_program_status();
        let writes = state.finish_writes().await;
        if let Some(open) = tabs.current_session()
            && let Err(error) = open.claim.mark_latest(&open.session.cwd)
        {
            warn!(%error, "could not record the focused external session");
        }
        let next = tabs.focus.and_then(|i| {
            let pack = match mem::take(&mut tabs.entries[i].app_mut().exit_request) {
                ExitRequest::Reload => None,
                ExitRequest::Pack(plan) => Some(plan),
                _ => return None,
            };
            Some(Handoff::Reload {
                tabs: Reopen::capture(&mut tabs),
                pack,
            })
        });
        let sessions: Vec<_> = tabs.entries.iter().map(Runtime::id).collect();
        let closed = tabs.shutdown().await.and(writes);
        if let Some((Some(handle), _)) = tabs.mcp.take() {
            handle.shutdown().await;
        }
        actions.close();
        let reason = if next.is_some() && closed.is_ok() {
            SessionEndReason::Reload
        } else {
            SessionEndReason::Shutdown
        };
        self.services
            .lua_event_handle
            .end_sessions(sessions, reason)
            .await;
        closed?;
        result.map(|_| next)
    }
}

struct Direct<'a, 'p> {
    project: &'a mut Project<'p>,
    ui: Startup<'a>,
    state: &'a mut UiState,
    tabs: &'a mut Tabs,
    actions: &'a mut UnboundedReceiver<UiAction>,
    waker: UiWaker,
    native: &'a mut Option<OpenSession>,
}

impl Workspace for Direct<'_, '_> {
    fn update_catalog(&mut self, agents: Vec<Descriptor>) {
        self.project.agents = agents;
        for tab in self.tabs.external_tabs() {
            if tab.model_picker.is_open() {
                tab.model_picker.update_catalog(
                    &self.project.agents,
                    self.project.policy,
                    &self.project.permissions,
                );
            }
        }
    }

    fn ui(&mut self) -> Ui<'_> {
        Ui {
            services: self.project.services,
            config: self.project.config,
            tabs: self.tabs,
            state: self.state,
            input: self.ui.input,
            terminal: self.ui.terminal,
        }
    }

    fn backend_action(&mut self, _index: usize, action: Action) {
        let overrides = match action {
            Action::RefreshCatalogs => {
                self.state
                    .refresh_catalogs(&self.project.services.lua_event_handle);
                return;
            }
            Action::AssignTier(spec, tier) => model_registry::set(spec, tier),
            Action::UnassignTier(spec, tier) => model_registry::unset(&spec, tier),
            Action::RefreshProvider { .. } | Action::RefreshModels => return,
            _ => unreachable!("handled by tab_action"),
        };
        model_registry::persist_overrides(&self.project.services.storage, &overrides);
    }

    async fn command(&mut self, command: &mut Command) -> Result<()> {
        let project = &*self.project;
        if self.tabs.run_local(command).await? {
            return Ok(());
        }
        command.resolve_alias(|spec| Descriptor::resolve_alias(&project.agents, spec));
        if let Command::Model { spec, reply } = command
            && !spec.starts_with(EXTERNAL_PREFIX)
        {
            let (_, mode) = self.tabs.idle_session()?;
            if !startup_model_specs(&project.services.storage, project.policy).contains(spec) {
                bail!(SessionError::Unlisted(spec.to_owned()));
            }
            let slot = build_slot(project.policy, spec, project.timeouts)
                .await
                .map_err(|err| eyre!(err))?;
            persist_pick(&project.services.storage, spec, &slot.model.spec());
            self.tabs.prepared = Some(PreparedModel {
                slot,
                mode,
                handoff: self.tabs.model_handoff(reply.is_none()),
                reply: reply.take(),
            });
            self.tabs.focus_native();
            return Ok(());
        }
        self.tabs
            .command(
                project,
                &project.permissions.cwd().to_string_lossy(),
                command,
                &mut self.ui,
                |spec| persist_pick(&project.services.storage, spec, spec),
            )
            .await
    }

    async fn wake(&mut self) -> Wake {
        tokio::select! {
            biased;
            _ = self.ui.stop.cancelled() => Wake::Input(None),
            wake = Wake::next(self.ui.input, self.actions, &self.waker) => wake,
            event = self.state.activity(self.tabs) => event,
        }
    }

    async fn open_external(&mut self, open: OpenSession) -> Result<()> {
        self.tabs.open_saved(open, self.project, &mut self.ui).await
    }

    fn open_native(&mut self, focus: PendingFocus, open: OpenSession) -> bool {
        self.tabs.focus_native();
        *self.native = Some(open);
        let _ = focus.reply_tx.send(Ok(json!(true)));
        false
    }

    fn backend_wake(&mut self, event: Wake) -> Result<bool> {
        match event {
            Wake::Input(None) => return Ok(false),
            Wake::Action(action) => self.tabs.direct_action(action, self.project),
            _ => bail!("Received native event before native startup"),
        }
        Ok(true)
    }
}

pub(crate) struct Startup<'a> {
    pub terminal: &'a mut Tui,
    pub input: &'a mut InputReader,
    pub stop: &'a CancelToken,
}

struct AgentChoice {
    label: String,
    command: Command,
}

impl PickerItem for AgentChoice {
    fn label(&self) -> &str {
        &self.label
    }
}

fn agent_picker(names: Vec<AgentChoice>) -> ListPicker<AgentChoice> {
    let mut picker = ListPicker::new(ScrollOwner::Tabs);
    picker.open(names, "Agent or open tab");
    picker
}

pub(crate) struct PreparedModel {
    pub slot: Arc<ModelSlot>,
    pub mode: Mode,
    pub handoff: ModelHandoff,
    pub reply: Option<oneshot::Sender<UiReply>>,
}

pub(crate) struct ExternalRuntime {
    pub(crate) app: App,
    pub(crate) restores: UnboundedReceiver<Envelope>,
    pub(crate) shell: ShellEvents,
}

pub(crate) enum Runtime {
    Native(Box<SessionRuntime>),
    External(Box<ExternalRuntime>),
}

impl Runtime {
    fn external(mut app: App) -> Self {
        let (tx, restores) = unbounded_channel();
        app.connect_tool_restores(tx);
        Self::External(Box::new(ExternalRuntime {
            app,
            restores,
            shell: ShellEvents::default(),
        }))
    }

    pub(crate) fn app(&self) -> &App {
        match self {
            Self::Native(rt) => &rt.app,
            Self::External(rt) => &rt.app,
        }
    }

    pub(crate) fn app_mut(&mut self) -> &mut App {
        match self {
            Self::Native(rt) => &mut rt.app,
            Self::External(rt) => &mut rt.app,
        }
    }

    pub(crate) fn id(&self) -> MakiId {
        self.app().state.session.id
    }

    fn as_external(&self) -> Option<&App> {
        match self {
            Self::External(rt) => Some(&rt.app),
            Self::Native(_) => None,
        }
    }

    fn as_external_mut(&mut self) -> Option<&mut App> {
        match self {
            Self::External(rt) => Some(&mut rt.app),
            Self::Native(_) => None,
        }
    }
}

impl Tabs {
    fn push_external(&mut self, tab: App) {
        self.entries.push(Runtime::external(tab));
        self.focus_tab(self.entries.len() - 1);
    }

    pub(crate) fn startup_warning(&mut self, warning: String) {
        if warning.starts_with(CONFIG_FALLBACK_WARNING) {
            for tab in self.external_tabs_mut() {
                if let ConnectionState::Retry(reason) = &mut tab.state.cli_mut().connection
                    && reason == MODEL_UNAVAILABLE
                {
                    *reason = format!(
                        "Fix the configuration and run /reload. {}",
                        visible(&warning)
                    );
                }
            }
        }
        self.focused_app().queue_flash(warning);
    }

    fn external_tabs(&self) -> impl Iterator<Item = &App> {
        self.entries.iter().filter_map(Runtime::as_external)
    }

    fn external_tabs_mut(&mut self) -> impl Iterator<Item = &mut App> {
        self.entries.iter_mut().filter_map(Runtime::as_external_mut)
    }

    pub(crate) fn live_position(&self, id: MakiId) -> Option<usize> {
        self.entries.iter().position(|tab| tab.id() == id)
    }

    /// Entries share display order. Removing a tab of either kind can shift
    /// both the focused external session and the native return target.
    pub(crate) fn remove_tab(&mut self, index: usize) -> Runtime {
        let removed = self.entries.remove(index);
        if let Some(focus) = &mut self.focus
            && *focus > index
        {
            *focus -= 1;
        }
        if self.last_native > index {
            self.last_native -= 1;
        } else if self.last_native == index && matches!(removed, Runtime::Native(_)) {
            self.last_native = self
                .entries
                .iter()
                .rposition(|tab| matches!(tab, Runtime::Native(_)))
                .unwrap_or(0);
        }
        removed
    }
}

#[derive(Default)]
pub struct Tabs {
    pub(crate) mcp: OnceCell<(Option<McpHandle>, McpConfigErrors)>,
    pub(crate) driver: Option<Box<UiDriver>>,
    pub(crate) entries: Vec<Runtime>,
    pub(crate) last_native: usize,
    pub(crate) prepared: Option<PreparedModel>,
    pub(crate) exit_after_cli: bool,
    shutdown_failed: bool,
    pub(crate) focus: Option<usize>,
    previous: Option<MakiId>,
    command: Option<Command>,
    picker: Option<ListPicker<AgentChoice>>,
}

fn model_picker(
    agents: &[Descriptor],
    policy: &ModelPolicy,
    permissions: &PermissionManager,
    storage: &StateDir,
    current: &str,
    specs: Vec<String>,
) -> ModelPicker {
    let expanded = if specs.is_empty() {
        agents
            .iter()
            .filter_map(|a| a.model_alias.as_deref()?.split_once('/'))
            .map(|(slug, _)| slug.to_owned())
            .collect()
    } else {
        read_expanded_providers(storage)
    };
    let recent = read_recents(storage)
        .into_iter()
        .filter(|spec| spec.starts_with(EXTERNAL_PREFIX) || specs.contains(spec))
        .collect();
    let memory = PickerMemory::new(recent, expanded);
    memory.set_external(agents, policy, permissions);
    let list = ModelList {
        specs,
        providers: Default::default(),
        loading: false,
    };
    let mut picker =
        ModelPicker::new(Arc::new(ArcSwapOption::from_pointee(list))).sharing(Arc::new(memory));
    picker.open(current);
    picker
}

fn picker_caret(position: Position) -> Caret {
    Caret {
        position,
        shown: false,
        style: None,
    }
}

pub async fn choose_initial_model(
    host: &EventHandle,
    agents: &[Descriptor],
    policy: &ModelPolicy,
    permissions: &PermissionManager,
    storage: &StateDir,
    max_log_bytes: u64,
    ui: &UiConfig,
) -> Result<Option<InitialModel>> {
    let mut driver = Box::new(UiDriver::new(max_log_bytes, ui).await?);
    let mut picker = model_picker(agents, policy, permissions, storage, "", Vec::new());
    loop {
        present(&mut driver.terminal, |frame| {
            let _ = picker.refresh();
            picker.view(frame, frame.area()).1.map(picker_caret)
        })?;
        let event = tokio::select! {
            catalogs = driver.state.refreshed_catalogs() => {
                let warnings = catalogs.map(|(agents, warnings)| {
                    picker.update_catalog(&agents, policy, permissions);
                    warnings
                });
                picker.finish_refresh(warnings.as_deref());
                continue;
            }
            event = driver.input.next() => event,
        };
        let Some(event) = event else {
            return Ok(None);
        };
        match event {
            Input::Key(key)
                if key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                return Ok(None);
            }
            Input::Key(key) if key.kind != KeyEventKind::Release => match picker.handle_key(key) {
                ModelPickerAction::Refresh => {
                    driver.state.refresh_catalogs(host);
                }
                ModelPickerAction::Select(spec) => {
                    return Ok(spec.starts_with(EXTERNAL_PREFIX).then_some(InitialModel {
                        spec,
                        driver: Some(driver),
                    }));
                }
                ModelPickerAction::Close | ModelPickerAction::Login(_) => return Ok(None),
                ModelPickerAction::AssignTier(spec, tier) => {
                    model_registry::persist_overrides(storage, &model_registry::set(spec, tier));
                    let _ = picker.refresh();
                }
                ModelPickerAction::UnassignTier(spec, tier) => {
                    model_registry::persist_overrides(storage, &model_registry::unset(&spec, tier));
                    let _ = picker.refresh();
                }
                _ => {}
            },
            Input::Paste(text) => picker.handle_paste(&text),
            _ => {}
        }
    }
}

impl Tabs {
    pub fn project_permissions(&self) -> Option<Arc<PermissionManager>> {
        self.external_tabs().next().map(|tab| {
            let permissions = tab.permissions.fork();
            permissions.set_session_yolo(None);
            Arc::new(permissions)
        })
    }

    pub fn prepared_model(&self) -> Option<&Model> {
        self.prepared.as_ref().map(|pick| &pick.slot.model)
    }

    pub(crate) fn idle_session(&self) -> Result<(MakiId, Mode)> {
        let tab = self.idle_tab()?;
        Ok((tab.state.session.id, tab.state.mode))
    }

    fn focused_index(&self) -> Result<usize> {
        self.focus.ok_or_else(|| eyre!("No external session"))
    }

    fn idle_tab(&self) -> Result<&App> {
        let tab = self.entries[self.focused_index()?].app();
        if tab.cli_working() || tab.state.cli().discard.is_some() || !tab.queue.is_empty() {
            bail!(MODEL_BUSY_ERR);
        }
        Ok(tab)
    }

    pub(crate) fn show_picker(&mut self, mut picker: ModelPicker) -> Result<()> {
        picker.open(&self.idle_tab()?.state.session.model);
        self.focused_app().model_picker = picker;
        Ok(())
    }

    pub(crate) fn current_session(&self) -> Option<&SessionState> {
        self.focus.map(|i| &self.entries[i].app().state)
    }

    pub(crate) fn current_id(&self) -> Option<MakiId> {
        self.current_session().map(|local| local.session.id)
    }

    pub(crate) fn position(&self, id: MakiId) -> Option<usize> {
        self.live_position(id)
            .filter(|&i| matches!(self.entries[i], Runtime::External(_)))
    }

    pub(crate) fn focus_tab(&mut self, index: usize) {
        if self.focus != Some(index) {
            self.previous = self
                .current_id()
                .or_else(|| self.last_native_tab().map(SessionRuntime::id));
        }
        self.set_focus(Some(index));
    }

    pub(crate) fn focus_native(&mut self) {
        self.set_focus(None);
    }

    fn overlay_open(&mut self) -> bool {
        self.picking_tab()
            || self.focus.is_some_and(|i| {
                let app = self.entries[i].app_mut();
                let _ = app.float_mgr.drain_commands();
                app.any_overlay_open()
            })
    }

    fn set_focus(&mut self, next: Option<usize>) {
        self.picker = None;
        if self.focus == next {
            return;
        }
        if let Some(index) = self.focus {
            let app = self.entries[index].app_mut();
            app.hide_confirmations();
            app.abandon_typeahead();
            if let Some(command) = self.requested() {
                let _ = self.finish_command(command, Err(eyre!("External session lost focus")));
            }
        }

        self.focus = next;
    }

    pub(crate) fn cadence(&self) -> Cadence {
        self.entries
            .get(self.current_index())
            .map_or(Cadence::IDLE, |entry| entry.app().cadence())
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame<'_>) -> Option<Caret> {
        for tab in self.external_tabs_mut() {
            tab.hide_confirmations();
        }
        if let Some(picker) = &mut self.picker {
            return picker.view(frame, frame.area()).1.map(picker_caret);
        }
        let i = self.current_index();
        self.entries.get_mut(i)?.app_mut().paint(frame)
    }

    fn model_state(&self) -> Option<Value> {
        self.entries.get(self.focus?)?.app().cli_model_state()
    }

    pub(crate) fn focused(&self) -> bool {
        self.focus.is_some() || self.picker.is_some()
    }

    pub(crate) fn current_index(&self) -> usize {
        self.focus.unwrap_or(self.last_native)
    }

    pub(crate) fn focused_app(&mut self) -> &mut App {
        let index = self.current_index();
        self.entries[index].app_mut()
    }

    pub(crate) fn picking_tab(&self) -> bool {
        self.picker.is_some()
    }

    pub(crate) fn picker_input(&mut self, event: Input) -> Option<Input> {
        let Some(picker) = &mut self.picker else {
            return Some(event);
        };
        match event {
            Input::Key(key) if key.kind != KeyEventKind::Release => match picker.handle_key(key) {
                PickerAction::Select(choice) => {
                    self.command = Some(choice.command);
                    self.picker = None;
                }
                PickerAction::Close => self.picker = None,
                _ => {}
            },
            Input::Paste(text) => picker.handle_paste(&text),
            _ => {}
        }
        None
    }

    #[cfg(test)]
    fn input(&mut self, event: Input) -> bool {
        let Some(event) = self.picker_input(event) else {
            return false;
        };
        let Some(index) = self.focus else {
            return false;
        };
        let actions = self.entries[index].app_mut().input_event(event, || None).0;
        for action in actions {
            assert!(self.tab_action(index, action).is_none());
        }
        self.entries[index].app().exit_request != ExitRequest::None
    }

    pub(crate) fn tab_action(&mut self, index: usize, action: Action) -> Option<Action> {
        let app = self.entries[index].app_mut();
        match action {
            Action::ManualExit | Action::RemoveSavedPermission(_) => {
                self.handle_exit(index, action)
            }
            Action::External(Command::Cycle(backwards)) if app.is_cli() => {
                let count = self.entries.len();
                let next = if backwards {
                    index + count - 1
                } else {
                    index + 1
                };
                self.focus_index(next % count);
            }
            Action::External(command) => self.request(command),
            Action::RefreshCatalogs
            | Action::RefreshModels
            | Action::RefreshProvider { .. }
            | Action::AssignTier(..)
            | Action::UnassignTier(..) => return Some(action),
            _ if !app.is_cli() => return Some(action),
            Action::ToggleMcp(server, enabled) => {
                if let Some(handle) = &app.state.cli().mcp
                    && app.check_trust().is_ok()
                {
                    handle.send(McpCommand::Toggle { server, enabled });
                }
            }
            Action::Btw(question) => {
                let source = app.state.session.id;
                self.request(Command::Fork {
                    source,
                    question: Some(question),
                });
            }
            Action::RefreshUsage => app.show_usage(),
            Action::ChangeModel(spec) => self.request(Command::model(spec)),
            _ => app.flash(ACTION_UNAVAILABLE.into()),
        }
        None
    }

    pub(crate) fn should_exit(&self, progress: Result<bool>) -> Result<bool> {
        Ok(self.exit_after_cli
            && progress?
            && self
                .external_tabs()
                .all(|tab| tab.state.cli().turn.is_none()))
    }

    pub(crate) fn active_count(&self) -> usize {
        self.external_tabs()
            .filter(|tab| tab.status() != STATUS_IDLE)
            .count()
    }

    pub(crate) fn present(&self) -> bool {
        self.external_tabs().next().is_some()
    }

    pub(crate) fn request(&mut self, command: Command) {
        self.command = Some(command);
    }

    pub(crate) fn finish_command(&mut self, command: Command, result: Result<()>) -> Result<()> {
        if result.as_ref().is_err_and(shutdown_unconfirmed) {
            self.shutdown_failed = true;
        }
        let (field, expected, reply) = match command {
            Command::Model {
                spec,
                reply: Some(reply),
            } => ("spec", spec, reply),
            Command::Configure {
                id,
                value,
                reply: Some(reply),
            } => {
                if result.is_ok()
                    && let Some(index) = self.focus
                    && let Some(change) = &mut self.entries[index].app_mut().state.cli_mut().change
                {
                    change.reply = Some(reply);
                    return Ok(());
                }
                (id, value, reply)
            }
            _ => return result,
        };
        let _ = reply.send(result.map_err(|err| err.to_string()).and_then(|()| {
            self.model_state()
                .filter(|state| match field {
                    "spec" => self
                        .current_session()
                        .is_some_and(|state| state.session.model == expected),
                    _ => state[field] == expected,
                })
                .ok_or_else(|| MODEL_CANCELLED.to_owned())
        }));
        Ok(())
    }

    pub(crate) fn command_pending(&self) -> bool {
        self.command.is_some()
    }

    pub(crate) fn requested(&mut self) -> Option<Command> {
        self.command.take()
    }

    fn blank(&self, project: &Project<'_>, cwd: &str) -> Result<App> {
        let source = self.idle_tab()?;
        let agent = source.check_trust()?;
        let spec = &source.state.session.model;
        if source.is_cli_history()
            || !agent.matches_model(project.policy, spec)
            || !project.agents.iter().any(|a| same_registration(a, agent))
        {
            bail!("Choose a model with /model to start a new session");
        }
        let mut local = OpenSession::fresh(spec, cwd, &project.services.storage);
        local.session.meta.mode = source.state.session.meta.mode;
        local.session.meta.yolo = source.permissions.persisted_yolo();
        local.session.meta.external = Some(fresh_meta(
            agent,
            source.profile(),
            cwd,
            SessionInfo::default(),
        ));
        let mut tab = project.blank_tab(local, agent, source.cli_thinking_choice());
        if source.state.session.cwd == cwd {
            tab.input_box
                .set_history(source.input_box.history().clone());
        }
        Ok(tab)
    }

    async fn enter_directory(&mut self, project: &Project<'_>, path: &Path) -> Result<()> {
        if !project.permissions.project_config().still_trusted(path) {
            bail!("Start Maki in the new project to use a CLI model there");
        }
        let cwd = path
            .to_str()
            .ok_or_else(|| eyre!("The CLI requires a UTF-8 path"))?;
        let mut next = self.blank(project, cwd)?;
        self.disconnect().await?;
        next.change_directory(path)?;
        self.push_external(next);
        Ok(())
    }

    async fn open_for_input(
        &mut self,
        index: usize,
        submit: bool,
        project: &Project<'_>,
        cwd: &str,
        ui: &mut Startup<'_>,
    ) -> Result<()> {
        let tab = self.entries[index].app();
        if self.shutdown_failed {
            bail!("CLI shutdown unconfirmed. Restart Maki before opening a session.");
        }
        let agent = tab.check_trust()?;
        if (submit && sent_text(tab.input_box.buffer.value()).is_empty())
            || !tab.needs_open()
            || tab.state.session.cwd != cwd
            || !project.agents.iter().any(|a| {
                same_registration(a, agent)
                    && a.matches_model(project.policy, &tab.state.session.model)
            })
        {
            bail!(MODEL_UNAVAILABLE);
        }
        let mut local = tab.open_session();
        if !tab.has_remote_session() {
            if !local.session.messages().is_empty() {
                bail!(HISTORY_ONLY);
            }
            local.session.meta.external = None;
        }
        let name = tab.state.cli().name.clone();
        let profile = tab.profile().to_owned();
        let thinking = tab.cli_thinking_value().map(str::to_owned);
        let cli = self.entries[index].app_mut().state.cli_mut();
        if cli.connection.connected().is_some()
            && let Some(connection) = cli.connection.take()
        {
            let choice = connection.thinking();
            if let Err(err) = connection.shutdown().await {
                self.shutdown_failed = true;
                return Err(err);
            }
            cli.connection = ConnectionState::Blank(choice);
        }
        let Some(started) = project
            .open_interactive(local, &name, &profile, Launch::Interactive(thinking), ui)
            .await?
        else {
            return Ok(());
        };
        self.entries[index].app_mut().activate(started, submit)
    }

    fn open_agents(&mut self, agents: &[Descriptor]) {
        let mut names = agents
            .iter()
            .flat_map(|agent| {
                agent.profiles.iter().map(|profile| AgentChoice {
                    label: format!("{} {profile}", agent.name),
                    command: Command::Open {
                        name: agent.name.clone(),
                        profile: profile.clone(),
                    },
                })
            })
            .collect::<Vec<_>>();
        names.push(AgentChoice {
            label: NATIVE_AGENT.into(),
            command: Command::Native,
        });
        names.extend(
            self.external_tabs()
                .enumerate()
                .map(|(i, tab)| AgentChoice {
                    label: format!("{}  ({})", i + 1, tab.state.cli().name),
                    command: Command::Focus(tab.state.session.id),
                }),
        );
        self.picker = Some(agent_picker(names));
    }

    async fn switch_mode(
        &mut self,
        project: &Project<'_>,
        cwd: &str,
        id: MakiId,
        ui: &mut Startup<'_>,
    ) -> Result<()> {
        let source = self.idle_tab()?;
        let agent = source.check_trust()?;
        if source.state.session.id != id
            || source.state.session.cwd != cwd
            || !project
                .agents
                .iter()
                .any(|current| same_registration(current, agent))
        {
            bail!("The session changed. Choose the model again.");
        }
        let alternate = source
            .state
            .cli()
            .alternate
            .as_ref()
            .ok_or_else(|| eyre!("Mode unavailable"))?;
        let profile = alternate.profile;
        agent
            .check_access(&project.permissions, profile)
            .map_err(|reason| eyre!(reason))?;
        let name = agent.name.clone();
        let index = self.position(id).ok_or_else(|| eyre!(HISTORY_ONLY))?;
        if let Some(partner) = alternate.session.and_then(|id| self.position(id)) {
            let target = self.entries[partner].app();
            if target.state.cli().partner() == Some(id)
                && target.profile() == profile
                && target.state.session.cwd == cwd
                && target.check_trust()? == agent
                && !target.is_cli_history()
            {
                self.link_modes(index, partner)?;
                self.focus_tab(partner);
                return Ok(());
            }
        }
        let thinking = source.cli_thinking_choice().map(|choice| choice.current);
        if self
            .open_selected(project, cwd, &name, profile, thinking, ui)
            .await?
            && let Some(partner) = self.focus
        {
            self.link_modes(index, partner)?;
        }
        Ok(())
    }

    pub(crate) async fn command(
        &mut self,
        project: &Project<'_>,
        cwd: &str,
        command: &Command,
        ui: &mut Startup<'_>,
        remember: impl FnOnce(&str),
    ) -> Result<()> {
        match command {
            Command::New => self.push_external(self.blank(project, cwd)?),
            Command::Mcp(source) => {
                let tab = self.idle_tab()?;
                tab.check_trust()?;
                if tab.state.session.id != *source
                    || tab.state.session.cwd != cwd
                    || !tab.live()?.info().can_mcp
                {
                    bail!(MODEL_UNAVAILABLE);
                }
                let (handle, errors) = self
                    .mcp
                    .get_or_init(|| {
                        mcp::start(Path::new(cwd), project.permissions.project_config().clone())
                    })
                    .await;
                let picker = McpPicker::new(
                    handle
                        .as_ref()
                        .map_or_else(McpSnapshotReader::empty, McpHandle::reader),
                    errors.clone(),
                );
                let session = handle.clone().map(|h| McpSession::new(h, &[]));
                let app = self.focused_app();
                app.state.cli_mut().mcp = session;
                app.mcp_picker = picker;
                app.mcp_picker.open();
            }
            Command::Fork { source, question } => {
                self.fork_cli(project, cwd, *source, question.as_deref(), ui)
                    .await?;
            }
            Command::ChangeDirectory(path) => return self.enter_directory(project, path).await,
            Command::FirstPrompt { session, version } => {
                let index = self.first_prompt_index(*session, *version)?;
                return self.open_for_input(index, true, project, cwd, ui).await;
            }
            Command::Reconnect(session) => {
                let index = self.focused_index()?;
                let tab = self.entries[index].app();
                if tab.state.session.id == *session && tab.can_reconnect() {
                    return self.open_for_input(index, false, project, cwd, ui).await;
                }
            }
            Command::Models => {
                let current = &self.idle_tab()?.state.session.model;
                let specs = startup_model_specs(&project.services.storage, project.policy);
                self.focused_app().model_picker = model_picker(
                    &project.agents,
                    project.policy,
                    &project.permissions,
                    &project.services.storage,
                    current,
                    specs,
                );
            }
            Command::Configure { id, value, .. } => {
                let index = self.focused_index()?;
                self.entries[index].app_mut().begin_configure(id, value)?;
            }
            Command::Agents => self.open_agents(&project.agents),
            Command::Reviews => self.open_reviews()?,
            Command::Discard(revision) => self.review_tab()?.request_discard(revision)?,
            Command::Review {
                revision,
                paths,
                mode,
            } => {
                let tab = self.review_tab()?;
                if tab.state.session.cwd != cwd {
                    bail!("Return to the tab's original directory before reviewing changes");
                }
                tab.review(revision, paths, mode)?;
                tab.state.cli_mut().notice.clear();
            }
            Command::SwitchMode(id) => return self.switch_mode(project, cwd, *id, ui).await,
            Command::Open { name, profile } => {
                self.open_selected(project, cwd, name, profile, None, ui)
                    .await?;
            }
            Command::Model { spec, reply } => {
                let planning = if self.focus.is_some() {
                    self.idle_tab()?.state.mode == Mode::Plan
                } else {
                    self.last_native_tab()
                        .is_some_and(|tab| tab.mode() == Mode::Plan)
                };
                let agent = project
                    .agents
                    .iter()
                    .find(|agent| agent.matches_model(project.policy, spec))
                    .ok_or_else(|| eyre!(MODEL_UNAVAILABLE))?;
                let profile = if planning {
                    READ
                } else {
                    agent.default_profile(&project.permissions).unwrap_or(READ)
                };
                let handoff = self.model_handoff(reply.is_none());
                if self
                    .open_selected(project, cwd, &agent.name, profile, None, ui)
                    .await?
                {
                    handoff.apply(self.focused_app());
                    remember(spec);
                } else if reply.is_some() {
                    bail!(MODEL_CANCELLED);
                }
            }
            _ => bail!("Unexpected external session command"),
        }
        Ok(())
    }

    async fn open_selected(
        &mut self,
        project: &Project<'_>,
        cwd: &str,
        name: &str,
        profile: &str,
        thinking: Option<String>,
        ui: &mut Startup<'_>,
    ) -> Result<bool> {
        let Some(tab) = project
            .open_interactive(
                OpenSession::fresh("", cwd, &project.services.storage),
                name,
                profile,
                Launch::Interactive(thinking),
                ui,
            )
            .await?
        else {
            return Ok(false);
        };
        self.push_external(tab);
        Ok(true)
    }

    pub(crate) fn notice(&mut self, message: String) {
        if let Some(index) = self.focus {
            self.entries[index].app_mut().state.cli_mut().notice = message;
        }
    }

    async fn close_focused(&mut self) -> Result<()> {
        let index = self.focused_index()?;
        self.close_at(index).await
    }

    async fn close_at(&mut self, index: usize) -> Result<()> {
        let focused = self.focus == Some(index);
        if focused {
            self.focus_native();
        }
        let Runtime::External(closing) = self.remove_tab(index) else {
            unreachable!("closing an external tab")
        };
        let closing = closing.app;
        if let Some(partner) = closing.state.cli().partner()
            && let Some(other) = self.position(partner)
            && let Some(mode) = &mut self.entries[other].app_mut().state.cli_mut().alternate
            && mode.session == Some(closing.state.session.id)
        {
            mode.pair(None);
            self.entries[other]
                .app_mut()
                .state
                .handoff
                .take_if(|context| context.is_mode_handoff());
        }
        if focused && !self.entries.is_empty() {
            let next = self
                .previous
                .take()
                .and_then(|id| self.live_position(id))
                .unwrap_or_else(|| index.min(self.entries.len() - 1));
            self.focus_index(next);
        }
        closing
            .lua_event_handle
            .end_session(closing.state.session.id, SessionEndReason::Delete);
        if let Err(err) = closing.close().await {
            self.shutdown_failed = true;
            return Err(err);
        }
        Ok(())
    }

    pub(crate) async fn disconnect(&mut self) -> Result<()> {
        if self.shutdown_failed {
            bail!(SHUTDOWN_FAILED);
        }
        if self
            .external_tabs()
            .any(|tab| tab.cli_working() || tab.state.cli().discard.is_some())
        {
            bail!("Finish or cancel external work before changing directory");
        }
        for tab in self.entries.iter_mut().filter_map(Runtime::as_external_mut) {
            if tab.is_cli_history() {
                continue;
            }
            tab.state.cli_mut().alternate = None;
            tab.state.cli_mut().notice = tab.state.session.cwd.clone();
            if let Some(connection) = tab.state.cli_mut().connection.take()
                && connection.shutdown().await.is_err()
            {
                self.shutdown_failed = true;
                bail!(SHUTDOWN_FAILED);
            }
        }
        Ok(())
    }

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.focus = None;
        for tab in self.external_tabs() {
            tab.stop();
        }
        let mut result = if self.shutdown_failed {
            Err(SessionError::ShutdownUnconfirmed.into())
        } else {
            Ok(())
        };
        self.last_native = self.entries[..self.last_native]
            .iter()
            .filter(|rt| matches!(rt, Runtime::Native(_)))
            .count();
        let closing = self
            .entries
            .extract_if(.., |rt| matches!(rt, Runtime::External(_)))
            .filter_map(|rt| match rt {
                Runtime::External(tab) => Some(tab.app.close()),
                Runtime::Native(_) => None,
            });
        for closed in join_all(closing).await {
            result = result.and(closed);
        }
        result
    }
}

impl App {
    fn has_remote_session(&self) -> bool {
        self.state
            .session
            .meta
            .external
            .as_ref()
            .is_some_and(|meta| meta.remote_id.is_some())
    }

    pub(crate) fn can_reconnect(&self) -> bool {
        self.state.as_cli().is_some_and(|cli| {
            cli.connection
                .connected()
                .is_some_and(|c| c.session.is_closed())
                && !self.cli_working()
                && self
                    .state
                    .session
                    .meta
                    .external
                    .as_ref()
                    .zip(cli.agent.as_ref())
                    .is_some_and(|(meta, agent)| {
                        unused(&self.state.session, meta)
                            || meta.remote_id.is_some() && can_resume(meta, agent)
                    })
        })
    }

    fn needs_open(&self) -> bool {
        matches!(self.state.cli().connection, ConnectionState::Blank(_)) || self.can_reconnect()
    }

    fn activate(&mut self, mut started: App, submit: bool) -> Result<()> {
        if started.is_cli_history() {
            mem::swap(
                &mut self.state.cli_mut().connection,
                &mut started.state.cli_mut().connection,
            );
            self.state.cli_mut().notice.clear();
            self.append_opening_draft(started.input_box.buffer.value());
            return Ok(());
        }
        started.state.handoff = self.state.handoff.take();
        if started.live()?.info().can_mcp {
            started.state.cli_mut().mcp = self.state.cli_mut().mcp.take();
        }
        if let Some(mode) = &mut started.state.cli_mut().alternate {
            mode.pair(self.state.cli().partner());
        }
        self.command_palette = started.command_palette;
        let pending = self.state.cli_mut().pending.take();
        self.state = started.state;
        self.permissions = started.permissions;
        if self.live()?.info().unsent {
            self.chats[0].messages_panel.discard_unsent_prompt();
            let text = started.input_box.buffer.value();
            self.recover_queue(Some((text.to_owned(), Self::recovered_writers(text))));
            if let Some(mut pending) = pending {
                self.attach_again(&mut pending);
                pending.restore_turn(self.state.session_mut());
                self.state.cli_mut().notice = UNSENT.into();
                if !self.state.session.messages().is_empty() {
                    self.save()?;
                }
            }
            return Ok(());
        }
        let draft = &started.input_box.buffer;
        let result = if submit {
            self.submit_cli_input(None)
        } else {
            Ok(())
        };
        for (text, writers) in started.queue.take_pending() {
            if result.is_ok() && self.input_box.is_empty() {
                self.input_box.remember(text.clone());
                self.queue.push(text, writers);
            } else {
                self.append_opening_draft(&text);
            }
        }
        if self.input_box.is_empty() {
            self.input_box.handle_paste(draft.value());
            self.input_box.buffer.set_cursor(draft.y(), draft.x());
        } else {
            self.append_opening_draft(draft.value());
        }
        result
    }

    pub(crate) async fn next_progress(&mut self) -> Result<bool> {
        match self.next().await {
            Ok(None) => Ok(false),
            Ok(Some(outcome)) => completed(outcome).map(|_| true),
            Err(err) => {
                self.state.cli_mut().notice = visible(&err.to_string());
                bail!("{}", self.state.cli().notice);
            }
        }
    }

    fn open_session(&self) -> OpenSession {
        OpenSession {
            session: (*self.state.session).clone(),
            claim: self.state.claim.clone(),
        }
    }

    fn profile(&self) -> &str {
        self.state.cli_identity().map_or(READ, |id| &id.profile)
    }

    pub(crate) fn is_cli_history(&self) -> bool {
        self.state.as_cli().is_some_and(|cli| {
            matches!(
                cli.connection,
                ConnectionState::History(_) | ConnectionState::Retry(_)
            )
        })
    }

    pub(crate) fn is_cli(&self) -> bool {
        self.state.as_cli().is_some()
    }

    fn history_tab(
        open: OpenSession,
        services: &AppServices,
        permissions: &PermissionManager,
        review: Option<Descriptor>,
    ) -> Self {
        let notice = if review.is_some() {
            HISTORY_REVIEW
        } else {
            HISTORY_ONLY
        };
        Self::for_cli(
            open,
            services,
            Arc::new(permissions.fork()),
            review,
            ConnectionState::History(notice.into()),
            String::new(),
        )
    }

    fn for_cli(
        local: OpenSession,
        services: &AppServices,
        permissions: Arc<PermissionManager>,
        agent: Option<Descriptor>,
        connection: ConnectionState,
        notice: String,
    ) -> Self {
        let mode = if local.session.meta.mode == Some(StoredMode::Build) {
            Mode::Build
        } else {
            Mode::Plan
        };
        let name = local
            .session
            .meta
            .external
            .as_ref()
            .map(|meta| visible(&meta.identity.agent))
            .unwrap_or_default();
        let cli = Cli {
            pending: None,
            change: None,
            mcp: None,
            mcp_signatures: None,
            alternate: agent.as_ref().and_then(|agent| {
                AlternateMode::available(&local, agent, &permissions, &connection)
            }),
            discard: None,
            review: Review::default(),
            agent,
            connection,
            turn: None,
            preview_bytes: 0,
            tools: Vec::new(),
            notice,
            allowance: None,
            name,
        };
        let mut app = Self::new(
            SessionState::for_cli(local, cli, mode),
            Arc::default(),
            Arc::default(),
            McpSnapshotReader::empty(),
            McpConfigErrors::new(PathBuf::new()),
            services,
            permissions,
        );
        let messages = &mut app.chats[0].messages_panel;
        messages.use_cli_tips();
        let history = app.state.session.messages();
        let last_user = history.iter().rposition(|m| m.role == Role::User);
        let mut tools = Vec::new();
        for (index, message) in history.iter().enumerate() {
            if let Some(text) = message.first_text_content() {
                let role = if message.role == Role::User {
                    DisplayRole::User
                } else {
                    DisplayRole::Assistant
                };
                messages.push(DisplayMessage::new(role, visible(text)));
            }
            if message.role == Role::User {
                let source = app.state.cli().tool_source();
                tools = if let Some(output) = app
                    .state
                    .session
                    .tool_outputs()
                    .get(&tools::tool_key(index))
                {
                    ToolRow::restore(messages, source, index, output.as_text().lines())
                } else if last_user == Some(index)
                    && let Some(meta) = &app.state.session.meta.external
                {
                    ToolRow::restore(
                        messages,
                        source,
                        index,
                        meta.last_tools.iter().map(String::as_str),
                    )
                } else {
                    Vec::new()
                };
            }
        }
        app.state.cli_mut().tools = tools;
        app.state.fast = app.cli_fast().unwrap_or(false);
        app.state.workflow =
            app.state.session.meta.workflow && app.live().is_ok_and(|s| s.info().can_workflow);
        app
    }

    pub(crate) fn cli_can_switch(&self) -> bool {
        self.state.cli().alternate.is_some()
    }

    pub(crate) fn supports_shell(&self) -> bool {
        !self.is_cli()
            || (self.profile() == CODE
                && self
                    .state
                    .cli()
                    .agent
                    .as_ref()
                    .is_some_and(|agent| agent.project_tools)
                && self.live().is_ok_and(|session| !session.is_closed()))
    }

    pub(crate) fn cli_needs_approval(&self) -> bool {
        self.state.as_cli().is_some_and(Cli::needs_approval)
    }

    pub(crate) fn cli_review_open(&self) -> bool {
        self.state
            .as_cli()
            .is_some_and(|cli| cli.needs_approval() || !cli.review.text.is_empty())
    }

    pub(crate) fn scroll_cli_review(&mut self, delta: i32) -> bool {
        if !self.cli_review_open() || self.any_overlay_open() {
            return false;
        }
        let review = &mut self.state.cli_mut().review;
        review.scroll = i32::from(review.scroll)
            .saturating_sub(delta)
            .clamp(0, i32::from(u16::MAX)) as u16;
        true
    }

    pub(crate) fn cli_review_key(&mut self, key: KeyEvent) -> bool {
        let quit = key::QUIT.matches(key);
        if self.any_overlay_open() && !quit {
            return false;
        }
        if quit && self.state.cli().review.busy() {
            self.state.cli_mut().review.decide(false);
            return true;
        }
        if self.confirm_key(key) || self.state.cli_mut().review.handle_key(key) {
            return true;
        }
        if self.state.cli().review.preparing() && key.code == KeyCode::Enter {
            self.flash("Finishing preview. Press Enter again when ready.".into());
            return true;
        }
        if quit && self.cli_review_open() {
            self.state.cli_mut().review.decide(false);
            return true;
        }
        false
    }

    pub(crate) fn cancel_cli(&mut self) {
        self.shell.cancel_all();
        if self.state.cli().change.is_some() {
            self.flash("Wait for the CLI to confirm the settings change.".into());
        } else if let Some(turn) = &self.state.cli().turn {
            turn.cancel.cancel();
        } else if self.shell.active_ids().is_empty() && self.pending_handoff().is_some() {
            self.clear_handoff();
        }
    }

    pub(crate) fn cli_chat_key(&mut self, key: KeyEvent) -> Option<Vec<Action>> {
        let command = match key.code {
            KeyCode::Enter
                if key.kind == KeyEventKind::Press
                    && key.modifiers.is_empty()
                    && self.input_box.is_empty() =>
            {
                self.state.cli_mut().review.offer.take()?
            }
            KeyCode::Esc
                if self.input_box.is_empty()
                    && self.state.cli_mut().review.offer.take().is_some() =>
            {
                self.state.cli_mut().notice = "Use /review to return to the changes".into();
                return Some(Vec::new());
            }
            KeyCode::Tab if self.is_bash_input() => return None,
            KeyCode::Tab if !self.confirming() && self.cli_can_switch() => {
                if self.cli_working() || !self.queue.is_empty() {
                    self.flash("Finish or cancel the current work before switching modes".into());
                    return Some(Vec::new());
                }
                Command::SwitchMode(self.state.session.id)
            }
            KeyCode::Tab | KeyCode::BackTab => Command::Cycle(key.code == KeyCode::BackTab),
            _ => return None,
        };
        Some(vec![Action::External(command)])
    }

    fn confirming(&self) -> bool {
        self.permission_prompt.is_open() || self.state.cli().discard.is_some()
    }

    fn confirm_key(&mut self, key: KeyEvent) -> bool {
        if let Some(discard) = self.state.cli_mut().discard.take() {
            if let Some(id) = discard.confirm(key) {
                if let Some(meta) = &mut self.state.session_mut().meta.external {
                    meta.artifacts.retain(|candidate| candidate != &id);
                }
                self.state.cli_mut().review.text.clear();
                self.state.cli_mut().notice = match self.state.claim.persist(&self.state.session) {
                    Ok(_) => "Dismissed. Backups retained.".into(),
                    Err(e) => e.to_string(),
                };
            } else {
                self.state.cli_mut().notice.clear();
            }
        } else {
            return false;
        }
        true
    }

    pub(crate) fn cli_working(&self) -> bool {
        self.state.as_cli().is_some_and(|cli| {
            cli.change.is_some()
                || cli.turn.is_some()
                || cli.review.busy()
                || !self.shell.active_ids().is_empty()
        })
    }

    fn status(&self) -> &'static str {
        SessionStatus::of(self).as_str()
    }

    pub(crate) fn check_trust(&self) -> Result<&Descriptor> {
        let agent = self
            .state
            .cli()
            .agent
            .as_ref()
            .ok_or_else(|| eyre!(HISTORY_ONLY))?;
        if let Some(identity) = self.state.cli_identity()
            && let Err(reason) = agent.check_access(&self.permissions, &identity.profile)
        {
            self.stop();
            bail!(reason);
        }
        if !self
            .permissions
            .project_still_trusted(Path::new(&self.state.session.cwd))
        {
            self.stop();
            bail!(TRUST_CHANGED);
        }
        Ok(agent)
    }

    fn live(&self) -> Result<&Session> {
        let connection = &self.state.cli().connection;
        connection
            .connected()
            .map(|c| &c.session)
            .ok_or_else(|| eyre!("{}", connection.unavailable()))
    }

    fn begin_configure(&mut self, id: &'static str, value: &str) -> Result<()> {
        if self.cli_working() {
            bail!("Wait for the current turn before changing options");
        }
        if id == "thinking"
            && let ConnectionState::Blank(Some(choice)) = &mut self.state.cli_mut().connection
        {
            if !choice.values.iter().any(|level| level == value) {
                bail!("Thinking level unavailable for this model");
            }
            value.clone_into(&mut choice.current);
            return Ok(());
        }

        let session = self.live()?;
        let info = session.info();
        let choice = info
            .choices
            .get(id)
            .ok_or_else(|| eyre!("{id} unavailable"))?;
        if choice.values.is_empty() {
            bail!("{id} is read-only for this model");
        }
        self.check_trust()?;
        let confirmation = session.request_config(id, value)?;
        self.state.cli_mut().notice.clear();
        self.state.cli_mut().change = Some(ConfigChange {
            id,
            value: value.to_owned(),
            confirmation,
            reply: None,
        });
        Ok(())
    }

    fn finish_configure(&mut self, id: &str, value: &str) -> Result<()> {
        self.state.fast = self.cli_fast().unwrap_or(false);
        if id == "model" && self.pending_handoff().is_some() {
            self.clear_handoff();
        }
        self.save()?;
        if id == "fast" {
            self.flash_fast();
        } else {
            self.state.cli_mut().notice = format!("{id}  {value}");
        }
        Ok(())
    }

    fn stop(&self) {
        if let ConnectionState::Connected(connection) = &self.state.cli().connection {
            connection.session.close();
        }
    }

    pub(crate) fn save_cli_permissions(&mut self) -> Result<()> {
        if self.sync_cli_permissions() && !self.state.session.messages().is_empty() {
            self.state.claim.persist(&self.state.session)?;
        }
        Ok(())
    }

    fn sync_cli_permissions(&mut self) -> bool {
        let workflow = if self.live().is_ok_and(|session| session.info().can_workflow) {
            self.state.workflow
        } else {
            self.state.session.meta.workflow
        };
        let yolo = self.permissions.persisted_yolo();
        let rules = rules_to_stored(&self.permissions.session_rules_snapshot());
        let meta = &self.state.session.meta;
        if meta.yolo == yolo && meta.session_rules == rules && meta.workflow == workflow {
            return false;
        }
        let meta = &mut self.state.session_mut().meta;
        meta.workflow = workflow;
        meta.yolo = yolo;
        meta.session_rules = rules;
        true
    }

    fn save(&mut self) -> Result<()> {
        self.sync_cli_permissions();
        if let Some(connection) = self.state.cli().connection.connected() {
            let choices = connection.session.info().choices;
            if let Some(meta) = &mut self.state.session_mut().meta.external {
                remember_choices(meta, choices);
            }
        }
        self.state.claim.persist(&self.state.session)?;
        Ok(())
    }

    fn usage(&self) -> Option<&Usage> {
        self.state
            .session
            .meta
            .external
            .as_ref()?
            .last_usage
            .as_ref()
    }

    pub(crate) fn usage_stats(&self) -> UsageStats {
        let context = self.usage().and_then(|usage| {
            let used = u32::try_from(usage.used?).ok()?;
            let size = u32::try_from(usage.size?).ok()?;
            Some((used, size))
        });
        let (context_size, context_window) = context.unwrap_or_default();
        UsageStats {
            context_size,
            context_window,
            ..Default::default()
        }
    }

    pub(crate) fn render_cli_usage(&mut self, frame: &mut Frame, area: Rect) -> Rect {
        let summary = self.cli_context();
        let model = self.cli_label();
        let allowance = self
            .state
            .cli()
            .allowance
            .as_deref()
            .unwrap_or(ALLOWANCE_UNAVAILABLE);
        self.usage_modal
            .view_cli(frame, area, &model, &summary, allowance)
    }

    fn show_usage(&mut self) {
        if self.cli_working() {
            return;
        }
        if self.check_trust().is_ok()
            && let Ok(session) = self.live()
            && let Ok(query) = session.usage()
        {
            self.state.cli_mut().turn = Some(query);
            self.status = UiStatus::Streaming;
            self.state.cli_mut().allowance = Some("Checking allowance".into());
        } else {
            self.state.cli_mut().allowance = None;
        }
    }

    fn compact(&mut self, instructions: String) -> Result<()> {
        self.check_trust()?;
        if self.cli_working() || !self.queue.is_empty() {
            bail!("Finish the current turn or review before compacting");
        }
        if !self
            .state
            .session
            .messages()
            .iter()
            .any(|m| m.role == Role::Assistant)
        {
            bail!("Wait for a complete reply before compacting");
        }
        self.state.cli_mut().turn = Some(self.live()?.compact(instructions)?);
        self.status = UiStatus::Streaming;
        self.state.cli_mut().notice = COMPACTING.into();
        Ok(())
    }

    fn set_cli_window(&mut self, gauge: Option<(u64, u64)>) {
        if let Some(meta) = &mut self.state.session_mut().meta.external {
            let usage = meta.last_usage.get_or_insert_default();
            (usage.used, usage.size) = gauge.unzip();
        }
    }

    fn finish_compact(&mut self, result: Option<Outcome>, cancelled: bool) -> Result<()> {
        self.state.cli_mut().notice = match result {
            Some(outcome) if outcome.status == Status::Completed && !cancelled => {
                let gauge = outcome.usage.and_then(|usage| usage.used.zip(usage.size));
                let before = self.usage().and_then(|usage| usage.used);
                self.set_cli_window(gauge);
                self.state.cli_mut().mcp_signatures = None;
                self.save()?;
                match (before, gauge) {
                    (Some(old), Some((new, _))) => format!("{COMPACTED}   {old} → {new} tokens"),
                    (_, None) => format!("{COMPACTED}   Waiting for the next context count"),
                    _ => COMPACTED.into(),
                }
            }
            Some(outcome) if outcome.status == Status::Refused => COMPACT_UNAVAILABLE.into(),
            Some(outcome) if cancelled || outcome.status == Status::Cancelled => {
                "Compaction cancelled".into()
            }
            _ => "Compaction could not be confirmed".into(),
        };
        Ok(())
    }

    fn submit_cli_input(&mut self, caller: Option<&PluginReach>) -> Result<()> {
        self.check_writers()?;
        let mut writers = self.input_box.buffer.writers().clone();
        if let Some(caller) = caller {
            writers.add(caller);
        }
        self.send_as(sent_text(self.input_box.buffer.value()).to_owned(), writers)?;
        self.input_box.submit();
        Ok(())
    }

    fn send(&mut self, text: String) -> Result<()> {
        self.send_as(text, Writers::default())
    }

    fn send_as(&mut self, text: String, writers: Writers) -> Result<()> {
        if let Some(first) = text.split_whitespace().next()
            && let Some(control) = [USAGE_COMMAND, COMPACT_COMMAND]
                .into_iter()
                .find(|cmd| first.eq_ignore_ascii_case(cmd))
        {
            bail!("Run {control} from the external tab");
        }
        let session = self.live()?;
        self.check_trust()?;
        if session.is_closed() {
            if self.state.cli().notice == CANCELLED_NO_RESUME {
                bail!(CANCELLED_NO_RESUME);
            }
            bail!(DISCONNECTED);
        }
        let cli = self.state.cli_mut();
        if cli.change.is_some() {
            bail!("Wait for the model settings to be confirmed");
        }
        if cli.review.busy() {
            bail!("Finish the review first");
        }
        if cli
            .turn
            .as_ref()
            .is_some_and(|turn| turn.operation != Operation::Prompt)
        {
            bail!(CONTROL_BUSY);
        }
        if cli.turn.is_some() {
            if self.queue.len() >= QUEUE_LIMIT {
                bail!("external input queue is full");
            }
            self.queue.push(text, writers);
            return Ok(());
        }
        let prompt = match self.pending_handoff() {
            Some(context) => format!("{context}\n\nCurrent request\n{text}"),
            None => text.clone(),
        };
        let tools = ProjectTools {
            workflow: self.state.workflow,
            mcp: self.state.cli().mcp.clone(),
        };
        let (prompt, signatures) = tools.prompt(
            self.shell.cli_prompt(prompt),
            self.state.cli().mcp_signatures.as_deref(),
        );
        let mut pending = self.save_prompt(
            &text,
            (prompt != text).then(|| sha256_hex(prompt.as_bytes())),
        )?;
        let turn = match self.live()?.prompt_with_tools(prompt, tools) {
            Ok(turn) => turn,
            Err(error) => {
                self.retract_prompt(pending)?;
                return Err(error.into());
            }
        };
        let cli = self.state.cli_mut();
        cli.review.text.clear();
        cli.review.offer = None;
        cli.tools.clear();
        self.chats[0].messages_panel.enable_auto_scroll();
        self.chats[0]
            .messages_panel
            .push(DisplayMessage::new(DisplayRole::User, visible(&text)));
        pending.handoff = self.state.handoff.take();
        pending.shell = self.shell.drain_results();
        self.state.cli_mut().pending = Some(pending);
        self.state.cli_mut().mcp_signatures = signatures;
        self.state.cli_mut().turn = Some(turn);
        self.notifications.on_queue_item_consumed();
        self.state.cli_mut().allowance = None;
        self.status = UiStatus::Streaming;
        self.state.cli_mut().notice.clear();
        Ok(())
    }

    fn retract_prompt(&mut self, pending: PendingPrompt) -> Result<()> {
        self.state.cli_mut().mcp_signatures = None;
        let session = Arc::make_mut(&mut self.state.session);
        pending.restore_turn(session);
        session.retract_external_prompt(&self.state.claim)?;
        Ok(())
    }

    fn restore_unsent(&mut self) -> Result<()> {
        let messages = self.state.session.messages();
        let Some((last, previous)) = messages.split_last() else {
            return Ok(());
        };
        if !self.state.cli().tools.is_empty() || last.role != Role::User {
            return Ok(());
        }
        let Some(text) = last.user_text().map(str::to_owned) else {
            return Ok(());
        };
        let status = match previous.last() {
            None => ExternalStatus::Idle,
            Some(message) if message.role == Role::Assistant => ExternalStatus::Completed,
            _ => ExternalStatus::Cancelled,
        };
        let pending = self.state.cli_mut().pending.take();
        let notice = if pending.is_none()
            && self
                .state
                .session
                .meta
                .external
                .as_ref()
                .is_some_and(|meta| meta.prompt_digest.is_some())
        {
            UNSENT_CONTEXT
        } else {
            UNSENT
        };
        let mut pending = pending.unwrap_or(PendingPrompt {
            status,
            ..Default::default()
        });
        self.chats[0].messages_panel.discard_unsent_prompt();
        let writers = Self::recovered_writers(&text);
        self.recover_queue(Some((text, writers)));
        self.attach_again(&mut pending);
        self.state.cli_mut().notice = notice.into();
        self.retract_prompt(pending)
    }

    fn attach_again(&mut self, pending: &mut PendingPrompt) {
        self.state.handoff = pending.handoff.take();
        for result in pending.shell.drain(..) {
            self.shell.push_result(result);
        }
    }

    fn finish_opening(&mut self, mut draft: InputBox, prompts: Vec<String>) {
        // A recovered draft was never visible in the opening editor.
        if !self.input_box.is_empty() || self.is_cli_history() {
            for text in prompts {
                self.append_opening_draft(&text);
            }
            self.append_opening_draft(draft.buffer.value());
            return;
        }
        for text in prompts {
            self.input_box.remember(text.clone());
            self.queue.push(text, Writers::default());
        }
        let (y, x) = (draft.buffer.y(), draft.buffer.x());
        self.input_box
            .swap_draft(draft.swap_draft(Default::default()));
        self.input_box.buffer.set_cursor(y, x);
    }

    fn append_opening_draft(&mut self, draft: &str) {
        if draft.is_empty() {
            return;
        }
        self.input_box.buffer.move_to_end();
        if !self.input_box.is_empty() {
            self.input_box.handle_paste("\n");
        }
        self.input_box.handle_paste(draft);
    }

    fn save_prompt(&mut self, text: &str, digest: Option<String>) -> Result<PendingPrompt> {
        if self
            .state
            .session
            .messages()
            .last()
            .is_some_and(|msg| msg.role == Role::User)
        {
            self.save_tool_rows();
        }
        let session = self.state.session_mut();
        let previous = session.messages().len();
        let title = session.title.clone();
        let meta = session
            .meta
            .external
            .as_mut()
            .ok_or_else(|| eyre!(DISCONNECTED))?;
        let prior = PendingPrompt {
            status: mem::replace(&mut meta.status, ExternalStatus::Interrupted),
            digest: mem::replace(&mut meta.prompt_digest, digest),
            usage: meta.last_usage.take(),
            tools: mem::take(&mut meta.last_tools),
            ..Default::default()
        };
        session.push_message(Message::user(text.to_owned()));
        session.update_title_if_default(None);
        if let Err(error) = self.save() {
            let session = self.state.session_mut();
            session.truncate_messages(previous);
            session.set_title(title);
            prior.restore_turn(session);
            return Err(error);
        }
        Ok(prior)
    }

    fn progress(&mut self, event: Event) {
        self.permission_prompt.discard_expired();
        if self.answer_tx.as_ref().is_some_and(|tx| tx.is_closed()) {
            self.answer_tx = None;
            if self.permission_prompt.external_request().is_none() {
                self.permission_prompt.close();
            }
        }
        if matches!(
            event,
            Event::Progress(
                Progress::Text { .. } | Progress::Tool { .. } | Progress::Retry { attempt: 0, .. }
            )
        ) && self.state.cli().notice.starts_with(RETRYING)
        {
            self.state.cli_mut().notice.clear();
        }
        match event {
            Event::Progress(Progress::Retry {
                attempt,
                max_retries,
            }) if (1..=max_retries).contains(&attempt) => {
                self.state.cli_mut().notice = format!("{RETRYING} {attempt} of {max_retries}");
            }
            Event::ProjectTool(event) => self.project_tool(*event),
            Event::ToolPermission {
                id,
                tool,
                scopes,
                reason,
                reply,
            } if self.profile() == CODE
                && !reply.is_closed()
                && !self.permission_prompt.is_open() =>
            {
                self.answer_tx = Some(reply);
                self.ask_tool_permission(id, tool, scopes, None, reason);
            }
            Event::Permission {
                tool_id,
                action,
                target,
                reply,
            } if !reply.is_closed()
                && !self.permission_prompt.is_open()
                && (self.profile() == CODE || action == RESEARCH) =>
            {
                if let Ok(tool) = ToolKey::parse(&action) {
                    self.open_prompt(|app| {
                        app.permission_prompt
                            .push_external(tool_id, tool, None, &action, &target, reply);
                    });
                }
            }
            Event::Progress(Progress::Text { delta }) => {
                let remaining = PREVIEW_LIMIT.saturating_sub(self.state.cli().preview_bytes);
                let text = visible(&delta[..delta.floor_char_boundary(remaining)]);
                self.state.cli_mut().preview_bytes += text.len();
                self.chats[0].messages_panel.text_delta(&text);
            }
            Event::Progress(Progress::Tool {
                id,
                key,
                title,
                state,
                locations,
            }) => {
                if matches!(state.as_str(), "completed" | "failed")
                    && self.permission_prompt.is_asking(&id)
                {
                    self.permission_prompt.close();
                }
                self.report_tool(id, key, &title, &state, locations);
            }
            Event::Progress(Progress::Usage { usage }) => {
                if let Some(meta) = &mut self.state.session_mut().meta.external {
                    meta.last_usage.get_or_insert_default().update(&usage);
                }
            }
            Event::Progress(Progress::Compaction { active }) => {
                self.state.cli_mut().mcp_signatures = None;
                if active {
                    self.set_cli_window(None);
                    self.state.cli_mut().notice = COMPACTING.into();
                } else if self.state.cli().notice == COMPACTING {
                    self.state.cli_mut().notice.clear();
                }
            }
            _ => {}
        }
    }

    fn send_next(&mut self) -> Result<()> {
        if let Some(next) = self.queue.take_next()
            && let Err(err) = self.send_queued(&next)
        {
            self.recover_queue(Some(next));
            return Err(err);
        }
        Ok(())
    }

    async fn next(&mut self) -> Result<Option<Outcome>> {
        if let Some(change) = &mut self.state.cli_mut().change {
            let result = (&mut change.confirmation)
                .await
                .unwrap_or(Err(SessionError::Disconnected));
            let Some(change) = self.state.cli_mut().change.take() else {
                return Ok(None);
            };
            let result = result
                .map_err(|error| eyre!("{}", clean_error(&error.to_string())))
                .and_then(|()| self.finish_configure(change.id, &change.value));
            if let Err(error) = &result {
                self.state.cli_mut().notice = visible(&error.to_string());
            }
            if let Some(reply) = change.reply {
                let _ = reply.send(result.map_err(|e| e.to_string()).and_then(|()| {
                    self.cli_model_state()
                        .filter(|state| state[change.id] == change.value)
                        .ok_or_else(|| MODEL_CANCELLED.to_owned())
                }));
            } else {
                result?;
            }
            return Ok(None);
        }
        let Some(turn) = self.state.cli_mut().turn.as_mut() else {
            if !self.queue.is_empty() {
                self.send_next()?;
                return Ok(None);
            }
            let cli = self.state.cli_mut();
            if !cli.review.busy()
                && let Some(connection) = cli.connection.connected()
                && !connection.session.is_closed()
            {
                connection.session.closed().await;
            } else if let Some(notice) = cli.review.next(&mut self.chats[0].messages_panel).await {
                cli.notice = notice;
            }
            return Ok(None);
        };
        let result = tokio::select! {
            biased;
            answer = &mut turn.result => answer,
            Some(event) = turn.events.recv() => {
                if turn.operation == Operation::Prompt { self.progress(event); }
                return Ok(None);
            }
        };
        self.status = UiStatus::Idle;
        let stopped = matches!(result, Ok(Err(SessionError::Cancelled)));
        if turn.operation == Operation::Compact && !stopped {
            let cancelled = turn.cancel.is_cancelled();
            self.state.cli_mut().turn = None;
            self.finish_compact(result.ok().and_then(Result::ok), cancelled)?;
            return Ok(None);
        }
        if turn.operation == Operation::Usage && !stopped {
            self.state.cli_mut().turn = None;
            let summary = match &result {
                Ok(Ok(outcome))
                    if outcome.status == Status::Completed
                        && !outcome.text.is_empty()
                        && outcome.text.len() <= TOOL_LABEL_LIMIT =>
                {
                    &outcome.text
                }
                _ => ALLOWANCE_UNAVAILABLE,
            };
            self.state.cli_mut().allowance = Some(visible(summary));
            return Ok(None);
        }
        let cancelled = turn.cancel.is_cancelled();
        let prompt = turn.operation == Operation::Prompt;
        if let Some(mut settled) = self.state.cli_mut().turn.take() {
            settled.events.close();
            // The event loop may drop this future on any yield. Once we take
            // the result, finish the turn even if the coop budget runs out.
            while let Some(event) = unconstrained(settled.events.recv())
                .now_or_never()
                .flatten()
            {
                self.progress(event);
            }
        }
        self.permission_prompt.close();
        self.answer_tx = None;
        for row in &mut self.state.cli_mut().tools {
            row.finish(&mut self.chats[0].messages_panel);
        }
        self.state.cli_mut().preview_bytes = 0;
        if prompt {
            self.save_tool_rows();
        }
        let outcome = match result {
            Ok(Ok(outcome)) => outcome,
            other => {
                self.notifications.cli_done(None);
                self.chats[0].messages_panel.finish_external_text("");
                self.stop();
                if stopped {
                    if let Some(meta) = self.state.session_mut().meta.external.as_mut() {
                        meta.status = ExternalStatus::Cancelled;
                    }
                    self.recover_queue(None);
                    self.save()?;
                    if self.has_remote_session() {
                        self.state.cli_mut().notice = CANCELLED_RESUME.into();
                    } else {
                        self.state.cli_mut().notice = CANCELLED_NO_RESUME.into();
                    }
                    return Ok(None);
                }
                self.state.cli_mut().notice = match other {
                    Ok(Err(err)) => clean_error(&err.to_string())
                        .lines()
                        .next()
                        .unwrap_or(DISCONNECTED)
                        .to_owned(),
                    _ => DISCONNECTED.into(),
                };
                let cli = self.state.cli();
                warn!(agent = %cli.name, status = "interrupted", error = %cli.notice, "CLI turn interrupted");
                self.recover_queue(None);
                self.save()?;
                bail!("{}", self.state.cli().notice);
            }
        };
        if prompt && outcome.unsent && outcome.status == Status::Cancelled {
            self.chats[0].messages_panel.finish_external_text("");
            self.restore_unsent()?;
            return Ok(Some(outcome));
        }
        self.state.cli_mut().pending = None;
        if !cancelled
            && matches!(
                outcome.status,
                Status::Failed | Status::Limited | Status::Refused
            )
        {
            warn!(agent = %self.state.cli().name, status = outcome.status.as_str(),
                error = outcome.error.as_deref(), "CLI turn failed");
        }
        let advance = outcome.status == Status::Completed && !cancelled;
        if self.state.fast && self.cli_fast() == Some(false) {
            self.state.fast = false;
            self.flash_fast();
        }
        let preview = self.record_outcome(&outcome, advance);
        if let Err(err) = self.save() {
            self.stop();
            self.recover_queue(None);
            return Err(err);
        }
        if advance {
            self.notifications
                .cli_done(self.state.session.messages().last());
        } else if outcome.status != Status::Cancelled && !cancelled {
            self.notifications.cli_done(None);
        }
        if advance {
            if let Some(id) = preview
                && let Err(err) = self.review(id, &[], &ReviewMode::Inline)
            {
                self.state
                    .cli_mut()
                    .notice
                    .push_str(&format!("   Preview unavailable: {err}"));
            }
            self.send_next()?;
        } else {
            self.state.cli_mut().mcp_signatures = None;
            self.recover_queue(None);
        }
        Ok(Some(outcome))
    }

    fn record_outcome<'a>(&mut self, outcome: &'a Outcome, advance: bool) -> Option<&'a str> {
        if outcome.status == Status::Completed {
            let text = visible(&outcome.text);
            self.chats[0].messages_panel.finish_external_text(&text);
            self.state.session_mut().push_message(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text }],
                ..Default::default()
            });
        } else {
            self.chats[0].messages_panel.finish_external_text("");
        }
        let notice = &mut self.state.cli_mut().notice;
        *notice = format!("{:?}", outcome.status);
        if let Some(error) = &outcome.error {
            notice.push(' ');
            notice.push_str(&visible(error));
        }
        if let Some(tokens) = outcome.usage.as_ref().and_then(|u| u.total_tokens) {
            notice.push_str(&format!("  {tokens} tokens"));
        }
        if let Some(summary) = &outcome.checks
            && summary.len() <= TOOL_LABEL_LIMIT
        {
            notice.push_str("  ");
            notice.push_str(&visible(summary));
        }
        let mut preview = None;
        let Backend::Cli(cli) = &mut self.state.backend else {
            return None;
        };
        let meta = Arc::make_mut(&mut self.state.session)
            .meta
            .external
            .as_mut()?;
        meta.status = ExternalStatus::from(&outcome.status);
        if !matches!(
            meta.status,
            ExternalStatus::Cancelled | ExternalStatus::Failed
        ) {
            meta.prompt_digest = None;
        }
        if meta.identity.profile == CODE
            && let Some(id) = &outcome.artifact
            && !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_alphanumeric())
            && !meta.artifacts.contains(id)
        {
            meta.artifacts.push(id.clone());
            if advance
                && self.queue.is_empty()
                && cli.agent.as_ref().is_some_and(|agent| agent.inline_review)
            {
                preview = Some(id.as_str());
            } else {
                cli.notice.push_str(&format!("  Changes   /review {id}"));
            }
        }
        if let Some(usage) = &outcome.usage {
            meta.last_usage.get_or_insert_default().update(usage);
        }
        let start = cli.tools.len().saturating_sub(TOOL_LIMIT);
        meta.last_tools = cli.tools[start..]
            .iter()
            .map(|row| row.label.clone())
            .collect();
        preview
    }

    async fn close(mut self) -> Result<()> {
        self.stop();
        self.state.cli_mut().review.shutdown().await;
        if let Some(connection) = self.state.cli_mut().connection.take() {
            connection.shutdown().await?;
        }
        Ok(())
    }
}

impl App {
    fn cli_fast(&self) -> Option<bool> {
        self.live().ok()?.info().fast()
    }

    fn cli_thinking_choice(&self) -> Option<Choice> {
        match &self.state.cli().connection {
            ConnectionState::Blank(choice) => choice.clone(),
            ConnectionState::Connected(c) if !c.session.is_closed() => c
                .thinking()
                .filter(|choice| choice.values.contains(&choice.current)),
            _ => None,
        }
    }

    fn cli_thinking_value(&self) -> Option<&str> {
        match &self.state.cli().connection {
            ConnectionState::Blank(choice) => choice.as_ref().map(|c| c.current.as_str()),
            _ => self
                .state
                .cli_identity()?
                .options
                .get("thinking")
                .map(String::as_str),
        }
    }

    pub(crate) fn cli_model_state(&self) -> Option<Value> {
        let identity = self.state.cli_identity()?;
        let alias = self.state.cli().model_alias();
        let (provider, id) = alias
            .and_then(|s| s.split_once('/'))
            .unwrap_or((&identity.plugin, &identity.agent));
        let options: Vec<_> = self
            .cli_thinking_choice()
            .into_iter()
            .flat_map(|choice| choice.values)
            .map(|name| json!({"name": name, "sends": name}))
            .collect();
        Some(json!({
            "spec": alias.unwrap_or(&self.state.session.model),
            "provider": provider,
            "id": id,
            "external": true,
            "thinking": self.cli_thinking_value(),
            "thinking_shown": self.cli_thinking_value(),
            "resolved_model": identity.model,
            "context_window": self.usage().and_then(|usage| usage.size),
            "profile": identity.profile,
            "thinking_options": options,
            "supports_thinking": !options.is_empty(),
            "supports_fast": self.cli_fast().is_some(),
            "fast": self.state.fast,
        }))
    }

    pub(crate) fn input_notice(&self) -> Option<String> {
        let Some(cli) = self.state.as_cli() else {
            return self.state.handoff.as_ref().map(ConversationExcerpt::hint);
        };
        let history = self.is_cli_history();
        let reviewing = cli.review.busy();
        let activity = if cli.review.preparing() {
            "Checking changes   Esc cancel"
        } else if reviewing {
            if cli.review.awaiting_approval() {
                "Review command"
            } else {
                "Review in progress"
            }
        } else if cli.review.offer.is_some() && self.input_box.is_empty() {
            if history {
                "History   Enter to review and apply · Esc later"
            } else {
                "Ready   Enter to review and apply · Esc later"
            }
        } else if cli.notice == CANCELLED_RESUME && self.needs_open() {
            "Cancelled"
        } else if history {
            "History only"
        } else if self.can_reconnect() {
            "Disconnected   Send a message to reconnect"
        } else if self.live().is_ok_and(Session::is_closed) {
            "Disconnected"
        } else if !self.shell.active_ids().is_empty() {
            "Running shell command   Esc cancel"
        } else if cli.change.is_some() {
            "Waiting for model settings"
        } else if cli.turn.is_some() {
            "Working"
        } else if self.shell.has_pending() {
            "Ready   Shell output attached"
        } else if self.queue.is_empty() {
            let project = cli.agent.as_ref().is_some_and(|agent| agent.project_tools);
            match cli.alternate.as_ref().map(|mode| mode.profile) {
                Some(CODE) if project => "Ready   Tab for Build",
                Some(READ) if project => "Ready   Tab for Plan",
                Some(CODE) => EDIT_HINT,
                Some(READ) => PLAN_HINT,
                _ if self.profile() == READ => "Ready   Read only",
                _ => "Ready",
            }
        } else {
            "Ready"
        };
        let mut notice = activity.to_owned();
        if let Some(handoff) = &self.state.handoff {
            notice.push_str("   ");
            notice.push_str(&handoff.hint());
        }
        if !self.queue.is_empty() {
            notice.push_str(&format!("   {} queued", self.queue.len()));
        }
        if !reviewing && !cli.notice.is_empty() {
            notice.push_str("   ");
            notice.push_str(&visible(&cli.notice));
        } else if !reviewing && history {
            notice.push_str("   ");
            notice.push_str(cli.connection.unavailable());
        } else if !reviewing
            && self.profile() == CODE
            && let Some(meta) = &self.state.session.meta.external
            && meta.status == ExternalStatus::Idle
        {
            let options = &meta.identity.options;
            if cli
                .agent
                .as_ref()
                .is_some_and(|agent| agent.sandbox_checks && !agent.project_tools)
            {
                let approval = if self.permissions.is_yolo() {
                    ""
                } else {
                    " with approval"
                };
                if options.contains_key("commands") {
                    notice.push_str(&format!("   Offline commands{approval} · disposable copy"));
                } else if let Some(checks) = options.get("checks") {
                    notice.push_str(&format!(
                        "   Offline checks{approval} · {}",
                        visible(checks)
                    ));
                } else {
                    notice.push_str("   File tools only · sandbox checks unavailable");
                }
            }
            if let Some(workspace) = options.get("workspace") {
                notice.push_str("   ");
                notice.push_str(&visible(workspace));
            }
        }
        if !reviewing
            && !self.has_remote_session()
            && !self.can_reconnect()
            && let Ok(session) = self.live()
            && session.is_closed()
        {
            if cli.notice != CANCELLED_NO_RESUME {
                notice.push_str("   ");
                notice.push_str(HISTORY_ONLY);
            }
            if let Some(hint) = session.info().resume_hint {
                notice.push(' ');
                notice.push_str(&visible(&hint));
            }
        }
        Some(notice)
    }

    pub(crate) fn cli_label(&self) -> String {
        let alias = self.state.cli().model_alias();
        let resolved = self
            .state
            .session
            .meta
            .external
            .as_ref()
            .and_then(|meta| {
                meta.model_display
                    .as_deref()
                    .or(meta.identity.model.as_deref())
            })
            .filter(|s| !s.is_empty());
        match (alias, resolved) {
            (Some(alias), Some(id)) if alias.split_once('/').is_none_or(|(_, name)| name != id) => {
                format!("{alias} · {}", visible(id))
            }
            (Some(alias), _) => alias.to_owned(),
            (_, Some(id)) => visible(id),
            _ => self.state.session.model.clone(),
        }
    }

    pub(crate) fn cli_thinking_label(&self) -> Option<String> {
        self.cli_thinking_value().map(visible)
    }

    pub(crate) fn render_cli(
        &mut self,
        frame: &mut Frame<'_>,
        chat: Rect,
        ready: bool,
    ) -> Option<Rect> {
        let cli = self.state.cli_mut();
        if let Some(discard) = &mut cli.discard {
            discard.view(frame, chat, ready);
        } else if !cli.review.text.is_empty() {
            cli.review.view(frame, chat, ready);
        } else {
            return Some(chat);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ALLOWANCE_UNAVAILABLE, AgentChoice, App, AppServices, COMPACT_UNAVAILABLE, COMPACTING,
        CONTROL_BUSY, Command, ConnectionState, DISCONNECTED, EDIT_HINT, Launch, Project, Reopen,
        TOOL_LIMIT, Tabs, Usage, agent_picker, model_picker, usage_summary,
    };
    use crate::app::shell::ShellEvent;
    use crate::components::input::InputBox;
    use crate::components::permissions_picker::{PermissionEntry, RuleLayer};
    use crate::components::status_bar::StatusBar;
    use crate::components::{Action, DisplayRole, ExitRequest, ToolStatus};
    use crate::{AppSession, OpenSession};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use futures::FutureExt;
    use maki_agent::CancelToken;
    use maki_agent::command::{CommandScope, CustomCommand};
    use maki_agent::external::{Event as AgentEvent, Progress, Session, SessionError};
    use maki_agent::permissions::PermissionManager;
    use maki_agent::tools::ToolRegistry;
    use maki_config::project::{self, TrustMode};
    use maki_config::{Effect, ModelPolicy, PermissionRule, PluginsConfig, ToolKey, UiConfig};
    use maki_lua::{ModelRequest, PluginHost, UiAction};
    use maki_providers::Message;
    use maki_providers::test_support::isolated_home;
    use maki_storage::id::MakiId;
    use maki_storage::sessions::{ExternalMeta, ExternalStatus};
    use maki_storage::{StateDir, paths};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::fs;
    use std::mem;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    const ECHO: &str = r#"
maki.agent.register({
  selectable = true, name = "echo", display_name = "Echo", profiles = {"read"},
  open = function()
    return {
      options = { model = { current = "a", values = {"a", "b", "fail", "wrong", "moved"} } },
      configure = function(self, id, value)
        if value == "fail" then return nil, "rejected" end
        if value == "wrong" then return self.options end
        if value == "moved" then self.remote_id = "another" end
        self.options.model.current = value
        self.options.thinking = { current = "low", values = {"low"} }
        return self.options
      end,
      prompt = function(_, _, text)
        if text == "unsent" then return {status="cancelled", unsent=true, text=""} end
        if text == "disconnect" then return nil, "connection lost" end
        if text == "cancelled" then return { status = "cancelled", text = "" } end
        if text == "failed" then return { status = "failed", error = "bad\27 reply", text = "" } end
        return { status = "completed", text = text }
      end,
      close = function() return true end,
      cancel = function() return true end,
    }
  end,
})
"#;

    pub(super) fn paste_and_enter(tabs: &mut Tabs, text: &str) -> bool {
        tabs.input(Event::Paste(text.into()));
        tabs.input(Event::Key(KeyCode::Enter.into()))
    }

    fn editable_echo() -> String {
        ECHO.replace(
            r#"profiles = {"read"}"#,
            r#"profiles = {"read", "code"}, review = function() end"#,
        )
    }

    pub(super) async fn code_tabs() -> (PluginHost, TempDir, Tabs) {
        fixture_tabs(&editable_echo(), &["code"]).await
    }

    pub(super) async fn direct_tabs() -> (PluginHost, TempDir, Tabs) {
        let source = editable_echo().replace("review =", "project_tools = true, review =");
        fixture_tabs(&source, &["read", "code"]).await
    }

    #[test_case("! printf visible", true; "output_on_next_prompt_only")]
    #[test_case("!! printf private", false; "local_output_only")]
    #[tokio::test]
    async fn shell_results_belong_to_one_project_tab(line: &str, visible: bool) {
        const OUTPUT: &str = "command result";
        const PROMPT: &str = "what happened?";
        let (_host, _dir, mut tabs) = direct_tabs().await;
        let build = tabs.entries[1].app_mut();
        build.input_event(Event::Paste(line.into()), || None);
        assert!(build.is_bash_input());
        let (actions, _) = build.input_event(Event::Key(KeyCode::Enter.into()), || None);
        let [
            Action::ShellCommand {
                id,
                command,
                visible: share,
            },
        ] = actions.as_slice()
        else {
            panic!("expected a local shell command");
        };
        assert_eq!(*share, visible);
        assert!(build.cli_working());
        assert!(build.state.cli().turn.is_none());
        build.handle_shell_event(ShellEvent::Done {
            id: id.clone(),
            command: command.clone(),
            output: OUTPUT.into(),
            is_error: false,
            visible,
        });
        assert!(!build.cli_working());
        let plan = tabs.entries[0].app_mut();
        assert!(!plan.supports_shell());
        plan.send(PROMPT.into()).unwrap();
        assert_eq!(plan.next().await.unwrap().unwrap().text, PROMPT);
        let build = tabs.entries[1].app_mut();
        build.send(PROMPT.into()).unwrap();
        let answer = build.next().await.unwrap().unwrap().text;
        assert_eq!(answer.contains(OUTPUT), visible);
        assert_eq!(answer.contains(command), visible);
        assert!(answer.ends_with(PROMPT));
        assert_eq!(build.state.session.messages()[0].user_text(), Some(PROMPT));
        build.send(PROMPT.into()).unwrap();
        assert_eq!(build.next().await.unwrap().unwrap().text, PROMPT);
        tabs.shutdown().await.unwrap();
    }

    pub(super) async fn echo_tabs() -> (PluginHost, TempDir, Tabs) {
        fixture_tabs(ECHO, &["read"]).await
    }

    async fn fixture_tabs(source: &str, modes: &[&str]) -> (PluginHost, TempDir, Tabs) {
        let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
        fixture_tabs_with(host, source, modes, &UiConfig::default()).await
    }

    async fn fixture_tabs_with(
        host: PluginHost,
        source: &str,
        modes: &[&str],
        ui: &UiConfig,
    ) -> (PluginHost, TempDir, Tabs) {
        let dir = TempDir::new().unwrap();
        let cwd = dir.path();
        let storage = StateDir::from_path(cwd.to_owned());
        host.load_source("fixture", source).unwrap();
        let handle = host.event_handle();
        let project = Project {
            services: &AppServices::from_host(
                &host,
                &storage,
                ui,
                100,
                vec![CustomCommand {
                    name: "expand".into(),
                    description: "Expand the prompt".into(),
                    scope: CommandScope::User,
                    content: "$ARGUMENTS".into(),
                    accepts_args: true,
                    argument_hint: None,
                }],
            ),
            agents: handle.external_agents().await.unwrap(),
            permissions: Arc::new(PermissionManager::new(
                Default::default(),
                cwd.to_owned(),
                project::resolve_noninteractive(cwd, TrustMode::Session).project_config,
                host.plugin_rules(),
            )),
            config: &Default::default(),
            max_log_bytes: 0,
            timeouts: Default::default(),
            policy: &ModelPolicy::default(),
        };
        let mut tabs = Tabs::default();
        for profile in modes {
            let local = OpenSession::fresh("", cwd.to_str().unwrap(), &storage);
            let tab = project
                .open(
                    local,
                    "echo",
                    profile,
                    CancelToken::none(),
                    super::Launch::Interactive(None),
                )
                .await
                .unwrap();
            tabs.push_external(tab);
        }
        (host, dir, tabs)
    }

    impl App {
        pub(super) fn test_meta(&mut self) -> &mut ExternalMeta {
            self.state.session_mut().meta.external.as_mut().unwrap()
        }
    }

    fn draw_tabs(tabs: &mut Tabs, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                tabs.draw(frame);
            })
            .unwrap();
        terminal
    }

    #[tokio::test]
    async fn failed_activation_replaces_the_cancel_notice_without_sending() {
        const DRAFT: &str = "unsent";
        const REASON: &str = "Saved session changed";
        let (host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.focused_app();
        tab.stop();
        tab.input_box.handle_paste(DRAFT);
        tab.state.cli_mut().notice = "Send a message to reconnect".into();
        let history = App::for_cli(
            tab.open_session(),
            &AppServices::from_host(&host, &tab.storage, &UiConfig::default(), 100, Vec::new()),
            tab.permissions.clone(),
            tab.state.cli().agent.clone(),
            ConnectionState::Retry(REASON.into()),
            String::new(),
        );
        tab.activate(history, true).unwrap();
        assert!(tab.input_notice().unwrap().ends_with(REASON));
        assert_eq!(tab.input_box.buffer.value(), DRAFT);
        assert!(tab.state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "send_first_prompt")]
    #[test_case(false; "reconnect_keeps_unsent_draft")]
    #[tokio::test]
    async fn activating_build_preserves_its_plan_partner(submit: bool) {
        const DRAFT: &str = "first";
        let (host, _dir, mut tabs) = fixture_tabs(&editable_echo(), &["read", "code"]).await;
        let plan = tabs.entries[0].id();
        let tab = tabs.focused_app();
        let blank = App::for_cli(
            tab.open_session(),
            &AppServices::from_host(&host, &tab.storage, &UiConfig::default(), 100, Vec::new()),
            tab.permissions.clone(),
            tab.state.cli().agent.clone(),
            ConnectionState::Blank(None),
            String::new(),
        );
        let started = mem::replace(tab, blank);
        tabs.link_modes(0, 1).unwrap();
        let build = tabs.focused_app();
        build.input_box.handle_paste(DRAFT);
        build.activate(started, submit).unwrap();
        assert_eq!(build.state.cli().partner(), Some(plan));
        assert!(build.pending_handoff().is_none());
        if submit {
            build.next().await.unwrap().unwrap();
        } else {
            assert!(build.state.cli().turn.is_none());
            assert_eq!(build.input_box.buffer.value(), DRAFT);
            assert_eq!(build.input_box.buffer.cursor_byte(), DRAFT.len());
        }
        tabs.shutdown().await.unwrap();
    }

    #[test_case("send"; "only_the_next_prompt_receives_the_context")]
    #[test_case("clear"; "clear_skips_the_exchange")]
    #[test_case("model"; "resolved_model_must_match")]
    #[test_case("cancelled"; "skip_cancelled_turn_and_quote_last_reply")]
    #[test_case("close"; "no_context_from_closed_sessions")]
    #[tokio::test]
    async fn mode_handoff(action: &str) {
        const DRAFT: &str = "unfinished draft";
        const NEXT: &str = "implement";
        const REQUEST: &str = "plan this";
        let source = editable_echo();
        let (_host, _dir, mut tabs) = fixture_tabs(&source, &["read", "code"]).await;
        let plan = tabs.entries[0].app_mut();
        plan.send(REQUEST.into()).unwrap();
        plan.next().await.unwrap().unwrap();
        if action == "model" {
            plan.begin_configure("model", "b").unwrap();
            plan.next().await.unwrap();
        } else if action == "cancelled" {
            plan.send(action.into()).unwrap();
            plan.next().await.unwrap().unwrap();
        }
        plan.input_box.handle_paste(DRAFT);
        tabs.link_modes(0, 1).unwrap();
        assert_eq!(tabs.entries[0].app().input_box.buffer.value(), DRAFT);
        if action == "close" {
            tabs.close_at(0).await.unwrap();
        }
        if matches!(action, "clear" | "send") {
            assert!(!paste_and_enter(&mut tabs, "/handoff"));
            let preview = tabs.entries[1].app().pending_handoff().unwrap();
            assert!(tabs.entries[1].app().alert_modal.is_open());
            assert!(preview.contains(REQUEST));
            assert!(!preview.contains(DRAFT));
            tabs.input(Event::Key(KeyCode::Esc.into()));
            if action == "clear" {
                assert!(!paste_and_enter(&mut tabs, "/handoff clear"));
                tabs.link_modes(0, 1).unwrap();
            }
        }
        let tab = tabs.focused_app();
        tab.send(NEXT.into()).unwrap();
        let sent = tab.next().await.unwrap().unwrap().text;
        assert_eq!(
            sent.contains(REQUEST),
            matches!(action, "send" | "cancelled")
        );
        assert!(!sent.contains("cancelled"));
        assert!(sent.ends_with(NEXT));
        assert_eq!(
            tab.state.session.messages()[0].first_text_content(),
            Some(NEXT)
        );
        if action == "send" {
            tabs.link_modes(0, 1).unwrap();
            assert!(tabs.entries[1].app().pending_handoff().is_none());
            tabs.link_modes(1, 0).unwrap();
            assert!(
                tabs.entries[0]
                    .app()
                    .pending_handoff()
                    .unwrap()
                    .contains(NEXT)
            );
        }
        tabs.shutdown().await.unwrap();
    }

    #[test_case(MouseEventKind::ScrollUp, 0; "wheel_up_clamps_at_top")]
    #[test_case(MouseEventKind::ScrollDown, 7; "wheel_down_uses_config")]
    #[test_case(MouseEventKind::Moved, 2; "pointer_motion_is_ignored")]
    #[tokio::test]
    async fn wheel_targets_visible_review(kind: MouseEventKind, expected: u16) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        tab.ui_config.mouse_scroll_lines = 5;
        tab.state.cli_mut().review.text = "review".into();
        tab.state.cli_mut().review.scroll = 2;
        let event = Event::Mouse(MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        tabs.input(event.clone());
        let review = &mut tabs.focused_app().state.cli_mut().review;
        assert_eq!(review.scroll, expected);
        review.text.clear();
        draw_tabs(&mut tabs, 80, 20);
        tabs.entries[0].app_mut().chats[0]
            .messages_panel
            .enable_auto_scroll();
        tabs.input(event);
        assert_eq!(
            tabs.entries[0].app_mut().chats[0]
                .messages_panel
                .auto_scroll(),
            kind == MouseEventKind::Moved
        );
        tabs.shutdown().await.unwrap();
    }

    #[test_case(None, None; "selection")]
    #[test_case(Some(true), None; "unsupported_fast_override")]
    #[test_case(None, Some(Some(4096)); "unsupported_context_cap")]
    #[test_case(None, Some(None); "unsupported_context_reset")]
    #[tokio::test]
    async fn model_replies_stay_with_the_request(
        fast: Option<bool>,
        context_window: Option<Option<u32>>,
    ) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let (reply_tx, state) = oneshot::channel();
        assert!(
            tabs.route_action(UiAction::Model {
                req: ModelRequest::Get,
                reply_tx
            })
            .is_none()
        );
        let state = state.await.unwrap().unwrap();
        assert_eq!(state["resolved_model"], "a");
        let (reply_tx, reply) = oneshot::channel();
        let req = ModelRequest::Set {
            spec: Some(state["spec"].as_str().unwrap().into()),
            thinking: None,
            fast,
            context_window,
        };
        assert!(
            tabs.route_action(UiAction::Model { req, reply_tx })
                .is_none()
        );
        if fast.is_some() || context_window.is_some() {
            assert!(!tabs.command_pending());
            assert!(reply.await.unwrap().is_err());
        } else {
            let command = tabs.requested().unwrap();
            let (reply_tx, other) = oneshot::channel();
            assert!(
                tabs.route_action(UiAction::Model {
                    req: ModelRequest::Get,
                    reply_tx
                })
                .is_none()
            );
            assert_eq!(other.await.unwrap().unwrap(), state);
            tabs.finish_command(command, Ok(())).unwrap();
            assert_eq!(reply.await.unwrap().unwrap(), state);
        }
        tabs.shutdown().await.unwrap();
    }

    #[test_case("low", true; "advertised")]
    #[test_case("high", false; "unavailable")]
    #[tokio::test]
    async fn thinking_requires_a_live_choice(level: &str, available: bool) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        assert_eq!(tabs.model_state().unwrap()["supports_thinking"], false);
        let tab = tabs.entries[0].app_mut();
        tab.begin_configure("model", "b").unwrap();
        tab.next().await.unwrap();
        let state = tabs.model_state().unwrap();
        assert_eq!(state["thinking_options"][0]["name"], "low");
        let (reply_tx, reply) = oneshot::channel();
        let req = ModelRequest::Set {
            spec: None,
            thinking: Some(level.into()),
            fast: None,
            context_window: None,
        };
        assert!(
            tabs.route_action(UiAction::Model { req, reply_tx })
                .is_none()
        );
        assert_eq!(tabs.command_pending(), available);
        if let Some(command) = tabs.requested() {
            tabs.finish_command(command, Ok(())).unwrap();
        }
        assert_eq!(reply.await.unwrap().ok(), available.then_some(state));
        tabs.shutdown().await.unwrap();
    }

    #[test_case("completed", "a"; "same_option_keeps_a_completed_turn_resumable")]
    #[test_case("completed", "b"; "new_option_keeps_a_completed_turn_resumable")]
    #[test_case("cancelled", "b"; "a_setting_cannot_complete_a_cancelled_turn")]
    #[tokio::test]
    async fn changing_options_preserves_the_saved_turn(status: &str, model: &str) {
        let (_host, dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        tab.send(status.into()).unwrap();
        tab.next().await.unwrap().unwrap();
        tab.begin_configure("model", model).unwrap();
        tab.next().await.unwrap();
        let storage = StateDir::from_path(dir.path().to_owned());
        let saved = AppSession::load_claimed(&tab.state.claim, &storage).unwrap();
        let meta = saved.meta.external.unwrap();
        assert_eq!(meta.identity.model.as_deref(), Some(model));
        assert_eq!(meta.status.as_str(), status);
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn configuration_requires_matching_session_and_confirmed_choice() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let state = tabs.model_state().unwrap();
        assert_eq!(state["spec"], "@fixture/echo");
        assert_eq!(state["profile"], "read");
        let session = tabs.entries[0].app().live().unwrap();
        for value in ["unsupported", "fail", "wrong"] {
            assert!(session.configure("model", value).await.is_err());
            assert_eq!(session.info().choices["model"].current, "a");
        }
        session.configure("model", "b").await.unwrap();
        assert_eq!(session.info().choices["thinking"].values, ["low"]);
        assert!(session.configure("model", "moved").await.is_err());
        assert_eq!(session.info().choices["model"].current, "b");
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn lost_configuration_reply_disconnects_before_the_next_prompt() {
        const ERROR: &str = "timed out";
        let source = ECHO.replace("nil, \"rejected\"", &format!("nil, \"{ERROR}\", true"));
        let (_host, _dir, mut tabs) = fixture_tabs(&source, &["read"]).await;
        let tab = tabs.focused_app();
        tab.begin_configure("model", "fail").unwrap();
        assert_eq!(tab.next().await.unwrap_err().to_string(), ERROR);
        assert!(tab.live().unwrap().is_closed());
        assert_eq!(tab.state.cli().notice, ERROR);
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "confirmed shutdown permits history")]
    #[test_case(false; "unconfirmed shutdown aborts reconnect")]
    #[tokio::test]
    async fn changed_remote_settings_require_shutdown(confirmed: bool) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        let mut connection = tab.state.cli_mut().connection.take().unwrap();
        let meta = tab.test_meta();
        meta.remote_id = Some("different".into());
        if !confirmed {
            connection.closed = oneshot::channel().1;
        }
        let result = connection.reconnect(meta).await;
        if confirmed {
            assert!(result.unwrap().is_none());
        } else {
            assert!(result.is_err());
        }
    }

    #[test_case("draft" ; "unsent draft")]
    #[test_case("turn" ; "active turn")]
    #[test_case("review" ; "pending artifact")]
    #[test_case("focus" ; "focused tab")]
    #[tokio::test]
    async fn delete_keeps_protected_tab(reason: &str) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let id = tabs.current_id().unwrap();
        if reason != "focus" {
            tabs.focus_native();
        }
        let tab = tabs.entries[0].app_mut();
        match reason {
            "draft" => {
                tab.input_box.handle_paste("unsent");
            }
            "turn" => tab.send("hello".into()).unwrap(),
            "review" => tab.test_meta().artifacts.push("pending".into()),
            _ => {}
        }
        assert!(tabs.release_for_delete(id).await.is_err());
        assert_eq!(tabs.position(id), Some(0));
        assert!(!tabs.entries[0].app().live().unwrap().is_closed());
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "lua_model_switch")]
    #[test_case(false; "picker")]
    #[tokio::test]
    async fn failed_setup_blocks_directory_changes(lua: bool) {
        let mut tabs = Tabs::default();
        let (sender, reply) = oneshot::channel();
        let command = Command::Model {
            spec: "@plugin/agent".into(),
            reply: lua.then_some(sender),
        };
        let result = tabs.finish_command(command, Err(SessionError::ShutdownUnconfirmed.into()));
        assert_eq!(result.is_ok(), lua);
        if lua {
            assert!(reply.await.unwrap().is_err());
        }
        assert!(tabs.disconnect().await.is_err());
        assert!(tabs.disconnect().await.is_err());
        assert!(tabs.shutdown().await.is_err());
    }

    #[test_case(true; "last tab closed")]
    #[test_case(false; "tab still open")]
    #[tokio::test]
    async fn unconfirmed_shutdown_blocks_repeated_directory_changes(close: bool) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let (sender, closed) = oneshot::channel();
        let ConnectionState::Connected(connection) =
            &mut tabs.entries[0].app_mut().state.cli_mut().connection
        else {
            panic!("expected connection")
        };
        connection.closed = closed;
        drop(sender);
        if close {
            assert!(tabs.close_focused().await.is_err());
            assert!(!tabs.present());
        }
        assert!(tabs.disconnect().await.is_err());
        assert!(tabs.disconnect().await.is_err());
        assert!(tabs.shutdown().await.is_err());
        assert!(!tabs.present());
    }

    #[tokio::test]
    async fn streamed_context_survives_completion_until_the_next_prompt() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        tab.send("first".into()).unwrap();
        tab.progress(AgentEvent::Progress(Progress::Usage {
            usage: Usage {
                used: Some(98),
                size: Some(100),
                cached_read_tokens: Some(23),
                ..Default::default()
            },
        }));
        tab.progress(AgentEvent::Progress(Progress::Compaction { active: true }));
        assert_eq!(tab.state.cli().notice, COMPACTING);
        assert_eq!(tab.usage().unwrap().used, None);
        assert_eq!(tab.usage().unwrap().size, None);
        assert_eq!(tab.usage().unwrap().cached_read_tokens, Some(23));
        tab.progress(AgentEvent::Progress(Progress::Usage {
            usage: Usage {
                used: Some(12),
                size: Some(100),
                ..Default::default()
            },
        }));
        tab.progress(AgentEvent::Progress(Progress::Compaction { active: false }));
        assert!(tab.state.cli().notice.is_empty() && tab.state.cli().tools.is_empty());
        tab.next().await.unwrap().unwrap();
        let stats = tab.usage_stats();
        assert_eq!((stats.context_size, stats.context_window), (12, 100));
        assert!(tab.cli_context().contains("context 12/100"));
        assert_eq!(tabs.model_state().unwrap()["context_window"], 100);
        let tab = tabs.entries[0].app_mut();
        tab.send("second".into()).unwrap();
        assert!(tab.usage().is_none());
        tab.next().await.unwrap().unwrap();
        assert!(tabs.model_state().unwrap()["context_window"].is_null());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn context_reports_cache_and_window_locally_without_adding_them_to_the_total() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        tab.send("first".into()).unwrap();
        for usage in [
            Usage {
                cached_read_tokens: Some(5),
                cached_write_tokens: Some(0),
                ..Usage::default()
            },
            Usage {
                total_tokens: Some(15),
                used: Some(10),
                size: Some(100),
                ..Usage::default()
            },
        ] {
            tab.progress(AgentEvent::Progress(Progress::Usage { usage }));
        }
        tab.next().await.unwrap().unwrap();
        assert!(!paste_and_enter(&mut tabs, "/context"));
        let tab = tabs.entries[0].app();
        assert_eq!(
            tab.state.cli().notice,
            "15 tokens  cache read 5  cache write 0  context 10/100"
        );
        assert_eq!(tab.state.session.messages().len(), 2);
        assert!(tab.state.cli().turn.is_none());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn missing_usage_callback_never_sends_a_prompt() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        assert!(tab.send(" /usage\n".into()).is_err());
        tab.show_usage();
        assert!(tab.next().await.unwrap().is_none());
        assert_eq!(
            tab.state.cli().allowance.as_deref(),
            Some(ALLOWANCE_UNAVAILABLE)
        );
        assert!(tab.state.session.messages().is_empty());
        assert!(!tab.live().unwrap().is_closed());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unsupported_compaction_does_not_send_instructions_as_a_prompt() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        tab.send("first".into()).unwrap();
        tab.next().await.unwrap().unwrap();
        assert!(tab.send(" /COMPACT keep tests".into()).is_err());
        tab.compact("keep tests".into()).unwrap();
        assert!(tab.next().await.unwrap().is_none());
        assert_eq!(tab.state.cli().notice, COMPACT_UNAVAILABLE);
        assert_eq!(tab.state.session.messages().len(), 2);
        assert!(!tab.live().unwrap().is_closed());
        tabs.shutdown().await.unwrap();
    }

    #[test_case("focus on tests", "Context compacted   77 → 12 tokens", Some(12); "confirmed")]
    #[test_case("", "Context compacted   Waiting for the next context count", None; "missing_new_window")]
    #[test_case("unavailable", COMPACT_UNAVAILABLE, Some(77); "revoked")]
    #[tokio::test]
    async fn compact_keeps_history_and_latest_turn_counters(
        instructions: &str,
        notice: &str,
        used: Option<u64>,
    ) {
        let source = ECHO.replace(
            "prompt = function(_, _, text)",
            r#"compact = function(_, focus)
                if focus == "unavailable" then return {status="refused",text=""} end
                assert(focus == "focus on tests" or focus == "")
                local usage = focus ~= "" and {used=12, size=100, total_tokens=0} or nil
                return {status="completed", text="private summary", usage=usage, artifact="unexpected"}
            end,
            prompt = function(_, _, text)"#,
        );
        let (_host, _dir, mut tabs) = fixture_tabs(&source, &["read"]).await;
        let tab = tabs.entries[0].app_mut();
        assert!(tab.compact(String::new()).is_err());
        tab.send("first".into()).unwrap();
        assert!(tab.compact(String::new()).is_err());
        tab.progress(AgentEvent::Progress(Progress::Usage {
            usage: Usage {
                used: Some(77),
                size: Some(100),
                total_tokens: Some(99),
                cached_read_tokens: Some(58),
                ..Usage::default()
            },
        }));
        tab.next().await.unwrap().unwrap();
        let command = format!("/compact {instructions}");
        assert!(tab.send(command.clone()).is_err());
        assert!(!paste_and_enter(&mut tabs, command.trim_end()));
        let tab = tabs.entries[0].app_mut();
        assert_eq!(
            tab.send("blocked".into()).unwrap_err().to_string(),
            CONTROL_BUSY
        );
        assert!(tab.next().await.unwrap().is_none());
        assert_eq!(tab.state.cli().notice, notice);
        assert_eq!(tab.state.session.messages().len(), 2);
        let usage = tab.usage().unwrap();
        assert_eq!(usage.used, used);
        assert_eq!(usage.size, used.map(|_| 100));
        assert_eq!(usage.total_tokens, Some(99));
        assert_eq!(usage.cached_read_tokens, Some(58));
        assert!(tab.test_meta().artifacts.is_empty());
        tab.send("second".into()).unwrap();
        assert_eq!(tab.next().await.unwrap().unwrap().text, "second");
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "compact")]
    #[test_case(false; "usage")]
    #[tokio::test]
    async fn cancelled_control_does_not_replace_a_session_without_resume(compact: bool) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.focused_app();
        tab.send("first".into()).unwrap();
        tab.next().await.unwrap().unwrap();
        let (session, mut driver, _closed) = Session::channel(tab.state.session.id);
        let turn = if compact {
            session.compact(String::new())
        } else {
            session.usage()
        }
        .unwrap();
        tab.state.cli_mut().turn = Some(turn);
        driver
            .prompts
            .try_recv()
            .unwrap()
            .result
            .send(Err(SessionError::Cancelled))
            .unwrap();
        tab.next().await.unwrap();
        assert!(!tab.needs_open());
        assert!(tab.pending_handoff().is_none());
        assert_eq!(tab.state.session.messages().len(), 2);
        let id = tab.state.session.id;
        assert!(!paste_and_enter(&mut tabs, "unsent"));
        let tab = tabs.focused_app();
        assert_eq!(tab.state.session.id, id);
        assert_eq!(tab.input_box.buffer.value(), "unsent");
        assert!(tab.state.cli().turn.is_none());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn pending_commands_do_not_follow_focus() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        tabs.request(Command::Discard("revision".into()));
        tabs.focus_native();
        tabs.focus_tab(0);
        assert!(tabs.requested().is_none());
        tabs.shutdown().await.unwrap();
    }

    #[test_case(false; "return_to_the_session_that_opened_history")]
    #[test_case(true; "return_target_deleted_while_history_is_open")]
    #[tokio::test]
    async fn closing_history_tracks_sessions_across_deletions(delete_previous: bool) {
        let (host, dir, mut tabs) = echo_tabs().await;
        let storage = StateDir::from_path(dir.path().to_owned());
        let permissions = tabs.entries[0].app().permissions.clone();
        let open = |tabs: &mut Tabs| {
            let session = OpenSession::fresh("", dir.path().to_str().unwrap(), &storage);
            let id = session.session.id;
            tabs.push_external(App::history_tab(
                session,
                &AppServices::from_host(&host, &storage, &UiConfig::default(), 100, Vec::new()),
                &permissions,
                None,
            ));
            id
        };
        let origin = open(&mut tabs);
        let neighbor = open(&mut tabs);
        assert!(tabs.focus_live(origin));
        open(&mut tabs);
        tabs.close_at(0).await.unwrap();
        if delete_previous {
            tabs.close_at(0).await.unwrap();
        }
        tabs.close_focused().await.unwrap();
        assert_eq!(
            tabs.current_id(),
            Some(if delete_previous { neighbor } else { origin })
        );
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn closed_picker_target_cannot_change_focus() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let selection = Command::Focus(tabs.current_id().unwrap());
        tabs.close_focused().await.unwrap();
        assert!(tabs.run_local(&selection).await.is_err());
        assert_eq!(tabs.current_id(), None);
    }

    #[test_case(true; "editing_available")]
    #[test_case(false; "read_only_agent")]
    #[tokio::test]
    async fn read_tab_advertises_the_available_edit_shortcut(editable: bool) {
        let source = if editable {
            editable_echo()
        } else {
            ECHO.to_owned()
        };
        let (_host, _dir, mut tabs) = fixture_tabs(&source, &["read"]).await;
        tabs.entries[0].app_mut().state.cli_mut().notice = "Completed".into();
        let terminal = draw_tabs(&mut tabs, 80, 20);
        assert_eq!(terminal.backend().to_string().contains(EDIT_HINT), editable);
        tabs.input(Event::Key(KeyCode::Tab.into()));
        assert_eq!(
            matches!(tabs.requested(), Some(Command::SwitchMode(_))),
            editable
        );
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "access_revoked")]
    #[test_case(false; "connection_lost")]
    #[tokio::test]
    async fn closed_tab_preserves_the_draft_and_reports_the_cause(revoked: bool) {
        const DRAFT: &str = "unsent draft";
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        tab.test_meta().status = ExternalStatus::Completed;
        tab.permissions.toggle_yolo();
        let cause = if revoked {
            tab.permissions.add_session_rule(PermissionRule {
                tool: ToolKey::native("read"),
                effect: Effect::Deny,
                scope: None,
            });
            tab.permissions.check_external_workspace(false).unwrap_err()
        } else {
            DISCONNECTED
        };
        tab.stop();
        paste_and_enter(&mut tabs, DRAFT);
        let tab = tabs.entries[0].app();
        assert_eq!(tab.status_bar.flash_text(), Some(cause));
        assert_eq!(tab.input_box.buffer.value(), DRAFT);
        assert!(tab.state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[test_case(false; "queue_ready_messages")]
    #[test_case(true; "preserve_recovered_draft")]
    #[tokio::test]
    async fn typing_while_opening_keeps_order_and_cursor(recovered: bool) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.focused_app();
        if recovered {
            tab.input_box.handle_paste("recovered");
        }
        let mut draft = InputBox::new(Default::default(), 5);
        let mut prompts = Vec::new();
        for text in ["first", "second"] {
            draft.handle_paste(text);
            super::queue_opening_prompt(&mut draft, &mut prompts, false);
        }
        draft.handle_paste("one\ntwothree");
        draft.buffer.set_cursor(1, 3);
        tab.finish_opening(draft, prompts);
        if recovered {
            assert!(tab.queue.is_empty());
            assert_eq!(
                tab.input_box.buffer.value(),
                "recovered\nfirst\nsecond\none\ntwothree"
            );
        } else {
            tab.input_box.handle_paste(" ");
            assert_eq!(tab.input_box.buffer.value(), "one\ntwo three");
            assert!(tab.next().await.unwrap().is_none());
            for text in ["first", "second"] {
                assert_eq!(tab.next().await.unwrap().unwrap().text, text);
            }
            assert!(tab.input_box.history_up());
            assert_eq!(tab.input_box.buffer.value(), "second");
        }
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn closed_tab_without_messages_opens_again_on_the_first_prompt() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        tabs.entries[0].app().stop();
        paste_and_enter(&mut tabs, "first");
        assert!(matches!(
            tabs.requested(),
            Some(Command::FirstPrompt { .. })
        ));
        tabs.shutdown().await.unwrap();
    }

    async fn reopened_tabs(
        source: &str,
        profile: &str,
        prompt: &str,
    ) -> (PluginHost, TempDir, Tabs) {
        let (host, _dir, mut tabs) = fixture_tabs(source, &[profile]).await;
        let tab = tabs.focused_app();
        tab.send(prompt.into()).unwrap();
        assert_eq!(tab.next().await.is_err(), prompt == "disconnect");
        let restored = reopen_echo(&host, tab, profile).await;
        tabs.shutdown().await.unwrap();
        tabs.push_external(restored);
        (host, _dir, tabs)
    }

    async fn reopen_echo(host: &PluginHost, tab: &mut App, profile: &str) -> App {
        tab.test_meta().remote_id = Some("saved".into());
        let saved = tab.open_session();
        let connection = tab.state.cli_mut().connection.take().unwrap();
        connection.shutdown().await.unwrap();
        let project = Project {
            services: &AppServices::from_host(
                host,
                &tab.storage,
                &UiConfig::default(),
                100,
                Vec::new(),
            ),
            agents: host.event_handle().external_agents().await.unwrap(),
            permissions: tab.permissions.clone(),
            config: &Default::default(),
            max_log_bytes: 0,
            timeouts: Default::default(),
            policy: &ModelPolicy::default(),
        };
        project
            .open(
                saved,
                "echo",
                profile,
                CancelToken::none(),
                Launch::Interactive(None),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn cancelled_before_dispatch_restores_prompt_before_queue_and_draft() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.focused_app();
        tab.send("first".into()).unwrap();
        tab.next().await.unwrap();
        let prior = tab.test_meta().clone();
        tab.send("unsent".into()).unwrap();
        tab.send("queued".into()).unwrap();
        tab.input_box.set_input("draft");
        tab.next().await.unwrap();
        assert_eq!(tab.input_box.buffer.value(), "unsent\nqueued\ndraft");
        assert_eq!(tab.state.session.messages().len(), 2);
        assert_eq!(tab.chats[0].messages_panel.last_message_text(), "first");
        assert_eq!(tab.state.cli().notice, super::UNSENT);
        let saved = AppSession::load_claimed(&tab.state.claim, &tab.storage).unwrap();
        assert_eq!(saved.messages().len(), 2);
        assert_eq!(saved.meta.external.as_ref(), Some(&prior));
        assert!(AppSession::archive_windows(saved.id, &tab.storage).is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unsent_prompt_restores_shell_output_and_mode_context_once() {
        const OUTPUT: &str = "shell result";
        const CONTEXT: &str = "earlier exchange";
        let source = editable_echo().replace(r#"text == "unsent""#, r#"text:match("unsent$")"#);
        let (_host, _dir, mut tabs) = fixture_tabs(&source, &["read", "code"]).await;
        let plan = tabs.entries[0].app_mut();
        plan.send(CONTEXT.into()).unwrap();
        plan.next().await.unwrap();
        tabs.link_modes(0, 1).unwrap();
        let tab = tabs.focused_app();
        tab.shell.push_result(Message::user(OUTPUT.into()));
        tab.send("unsent".into()).unwrap();
        tab.next().await.unwrap();
        assert_eq!(tab.input_box.buffer.value(), "unsent");
        assert!(!AppSession::exists(tab.state.session.id, &tab.storage));
        assert!(tab.pending_handoff().unwrap().contains(CONTEXT));
        assert!(tab.shell.has_pending());
        tab.send("retry".into()).unwrap();
        let prompt = tab.next().await.unwrap().unwrap().text;
        assert!(prompt.contains(CONTEXT) && prompt.contains(OUTPUT));
        assert!(prompt.ends_with("retry"));
        assert!(tab.pending_handoff().is_none() && !tab.shell.has_pending());
        assert_eq!(tab.state.session.title, "retry");
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reopening_after_a_retracted_first_prompt_accepts_a_new_prompt() {
        let (_host, _dir, mut tabs) = reopened_tabs(&editable_echo(), "code", "unsent").await;
        let tab = tabs.focused_app();
        assert_eq!(tab.test_meta().status, super::ExternalStatus::Idle);
        assert!(tab.state.session.messages().is_empty());
        tab.send("replacement".into()).unwrap();
        assert_eq!(tab.next().await.unwrap().unwrap().text, "replacement");
        assert_eq!(tab.state.session.title, "replacement");
        tabs.shutdown().await.unwrap();
    }

    #[test_case(Progress::Text { delta: "done".into() }; "text")]
    #[test_case(Progress::Retry { attempt: 0, max_retries: 0 }; "buffered_reply")]
    #[tokio::test]
    async fn retry_notice_lasts_until_the_reply_continues(progress: Progress) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.focused_app();
        tab.send("done".into()).unwrap();
        tab.progress(AgentEvent::Progress(Progress::Retry {
            attempt: 3,
            max_retries: 10,
        }));
        assert!(tab.input_notice().unwrap().contains("attempt 3 of 10"));
        tab.progress(AgentEvent::Progress(progress));
        assert!(!tab.input_notice().unwrap().contains(super::RETRYING));
        tab.next().await.unwrap();
        tabs.shutdown().await.unwrap();
    }

    #[test_case("/fast"; "fast")]
    #[test_case("/thinking"; "thinking")]
    #[test_case("/compact"; "compact")]
    #[tokio::test]
    async fn disconnected_options_explain_how_to_continue(command: &str) {
        let thinking =
            r#"maki.api.register_command({ name = "/thinking", handler = function() end })"#;
        let (_host, _dir, mut tabs) = fixture_tabs(&format!("{ECHO}\n{thinking}"), &["read"]).await;
        let tab = tabs.focused_app();
        tab.send("disconnect".into()).unwrap();
        assert!(tab.next().await.is_err());
        paste_and_enter(&mut tabs, command);
        assert_eq!(
            tabs.focused_app().status_bar.flash_text(),
            Some(DISCONNECTED)
        );
        tabs.shutdown().await.unwrap();
    }

    fn unsent_echo() -> String {
        let source = editable_echo()
            .replace("maki.agent.register({", "local spec = {")
            .replace("})\n", "}\n")
            .replace("open = function()", "open = function(_, opts)")
            .replace("options = { model", "remote_id = opts.resume_id, unsent = opts.interrupted_prompt ~= nil, options = { model");
        format!(
            "{source}\nspec.resume_build = spec.open\nspec.resume_interrupted = true\nmaki.agent.register(spec)"
        )
    }

    #[tokio::test]
    async fn reconnect_restores_the_prior_turn_and_unsent_context_in_the_same_tab() {
        let source =
            unsent_echo().replace(r#"text == "disconnect""#, r#"text:match("disconnect$")"#);
        let (host, _dir, mut tabs) = fixture_tabs(&source, &["code"]).await;
        let tab = tabs.focused_app();
        tab.send("first".into()).unwrap();
        tab.next().await.unwrap();
        tab.test_meta().last_usage = Some(Usage {
            used: Some(125),
            ..Default::default()
        });
        tab.test_meta().last_tools.push("read".into());
        tab.shell
            .push_result(Message::user("attached output".into()));
        tab.send("disconnect".into()).unwrap();
        assert!(tab.next().await.is_err());
        let started = reopen_echo(&host, tab, "code").await;
        tab.activate(started, true).unwrap();
        assert_eq!(tab.input_box.buffer.value(), "disconnect");
        assert!(tab.shell.has_pending());
        let saved = AppSession::load_claimed(&tab.state.claim, &tab.storage).unwrap();
        let meta = saved.meta.external.unwrap();
        assert_eq!(meta.last_tools, ["read"]);
        assert_eq!(meta.last_usage.unwrap().used, Some(125));
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reconnect_moves_verified_missing_prompt_to_editor() {
        let (_host, _dir, mut tabs) = reopened_tabs(&unsent_echo(), "code", "disconnect").await;
        let tab = tabs.focused_app();
        assert!(tab.state.session.messages().is_empty());
        assert!(!tab.chats[0].messages_panel.has_user_message());
        tab.append_opening_draft("typed while reconnecting");
        assert_eq!(
            tab.input_box.buffer.value(),
            "disconnect\ntyped while reconnecting"
        );
        assert!(tab.state.cli().turn.is_none());
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "verified_recovery")]
    #[test_case(false; "completed_only")]
    #[tokio::test]
    async fn interrupted_resume_requires_opt_in_and_never_resends(enabled: bool) {
        let source = editable_echo()
            .replace("maki.agent.register({", "local spec = {")
            .replace("})\n", "}\n");
        let source = format!("{source}\nspec.resume_build = spec.open\nspec.resume_interrupted = {enabled}\nmaki.agent.register(spec)")
            .replace("open = function()", "open = function(_, opts) assert(opts.interrupted_prompt == (opts.resume_id and 'disconnect' or nil))")
            .replace("options = { model", "remote_id = opts.resume_id, options = { model");
        let (_host, _dir, mut tabs) = reopened_tabs(&source, "code", "disconnect").await;
        let tab = tabs.focused_app();
        assert_eq!(tab.is_cli_history(), !enabled);
        assert!(tab.state.cli().turn.is_none());
        assert_eq!(tab.test_meta().status, super::ExternalStatus::Interrupted);
        assert_eq!(tab.state.session.messages().len(), 1);
        if enabled {
            assert_eq!(tab.state.cli().notice, super::RECOVERED);
            tab.send("followup".into()).unwrap();
            assert_eq!(tab.next().await.unwrap().unwrap().text, "followup");
            assert_eq!(tab.test_meta().status, super::ExternalStatus::Completed);
        }
        tabs.shutdown().await.unwrap();
    }

    #[test_case("read", "resume", "first"; "plan")]
    #[test_case("code", "resume_build", "first"; "build")]
    #[test_case("code", "resume_build", "cancelled"; "cancelled_build")]
    #[tokio::test]
    async fn failed_reconnect_keeps_the_reason_and_draft(
        profile: &str,
        callback: &str,
        prompt: &str,
    ) {
        const DRAFT: &str = "continue";
        const REASON: &str = "Saved session changed";
        let source = editable_echo().replace(
            "open = function()",
            &format!(
                r#"{callback} = function() return nil, "{REASON}\27\nprivate details" end,
                open = function()"#
            ),
        );
        let (_host, _dir, mut tabs) = reopened_tabs(&source, profile, prompt).await;
        let original = tabs.current_id();
        let count = tabs.focused_app().state.session.messages().len();
        assert!(tabs.focused_app().is_cli_history());
        tabs.notice("Another notice".into());
        assert!(!paste_and_enter(&mut tabs, DRAFT));
        assert!(tabs.requested().is_none());
        assert_eq!(tabs.current_id(), original);
        let tab = tabs.focused_app();
        let message = format!("{REASON}. {}", super::RETRY_RESUME);
        assert_eq!(tab.status_bar.flash_text(), Some(message.as_str()));
        assert_eq!(tab.input_box.buffer.value(), DRAFT);
        assert_eq!(tab.state.session.messages().len(), count);
        tabs.shutdown().await.unwrap();
    }

    #[test_case(None, "Build"; "private_edits")]
    #[test_case(Some("write"), "Plan only"; "edits_denied")]
    #[test_case(Some("read"), "Blocked"; "reads_denied")]
    #[tokio::test]
    async fn picker_honors_workspace_permissions(denied: Option<&str>, mode: &str) {
        let source = ECHO.replace(
            r#"profiles = {"read"}"#,
            r#"profiles = {"read", "code"}, model_alias = "local-cli/fast", review = function() end"#,
        );
        let (host, dir, mut tabs) = fixture_tabs(&source, &["read"]).await;
        let permissions = tabs.entries[0].app().permissions.clone();
        if let Some(tool) = denied {
            permissions.add_session_rule(PermissionRule {
                tool: ToolKey::native(tool),
                effect: Effect::Deny,
                scope: None,
            });
        }
        tabs.focused_app().model_picker = model_picker(
            &host.event_handle().external_agents().await.unwrap(),
            &ModelPolicy::default(),
            &permissions,
            &StateDir::from_path(dir.path().to_owned()),
            "",
            Vec::new(),
        );
        let terminal = draw_tabs(&mut tabs, 120, 20);
        let screen = terminal.backend().to_string();
        assert!(screen.contains(&format!("{mode} · CLI")), "{screen}");
        tabs.shutdown().await.unwrap();
    }

    #[test_case("/help", "Keybindings"; "help")]
    #[test_case("/theme", "Themes"; "theme")]
    #[tokio::test]
    async fn view_commands_keep_input_out_of_the_conversation(command: &str, title: &str) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        paste_and_enter(&mut tabs, command);
        let terminal = draw_tabs(&mut tabs, 100, 28);
        let screen = terminal.backend().to_string();
        assert!(screen.contains(title));
        tabs.input(Event::Paste("zenburn".into()));
        tabs.input(Event::Key(KeyCode::Esc.into()));
        assert!(!tabs.overlay_open());
        let tab = tabs.entries[0].app();
        assert!(tab.input_box.is_empty());
        assert!(tab.state.cli().turn.is_none());
        assert!(tab.state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn help_shortcut_preserves_the_draft() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let help = Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        tabs.input(Event::Paste("draft".into()));
        tabs.input(help.clone());
        assert!(tabs.overlay_open());
        tabs.input(help);
        assert!(!tabs.overlay_open());
        assert_eq!(tabs.entries[0].app().input_box.buffer.value(), "draft");
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "draft_keeps_the_saved_permission_intact")]
    #[test_case(false; "saved_permission_removal_reloads_the_configuration")]
    #[tokio::test]
    async fn permission_removal_checks_other_tabs_before_writing(draft: bool) {
        const RULE: &str = "git *";
        let _home = isolated_home();
        let config = paths::config_dir().unwrap();
        fs::create_dir_all(&config).unwrap();
        let file = config.join("permissions.toml");
        fs::write(&file, format!("[bash]\nallow = [\"{RULE}\"]\n")).unwrap();

        let (_host, _dir, mut tabs) = fixture_tabs(ECHO, &["read", "read"]).await;
        tabs.focus_tab(1);
        if draft {
            tabs.input(Event::Paste("keep this draft".into()));
        }
        tabs.focus_tab(0);
        let rule = PermissionRule {
            tool: ToolKey::parse("bash").unwrap(),
            scope: Some(RULE.into()),
            effect: Effect::Allow,
        };
        for tab in &tabs.entries {
            tab.app().permissions.load_session_rules(vec![rule.clone()]);
        }
        let entry = PermissionEntry::new(rule, RuleLayer::Global);
        assert!(
            tabs.tab_action(0, Action::RemoveSavedPermission(Box::new(entry)))
                .is_none()
        );
        assert_eq!(fs::read_to_string(file).unwrap().contains(RULE), draft);
        for tab in &tabs.entries {
            assert_eq!(
                tab.app().permissions.session_rules_snapshot().is_empty(),
                !draft
            );
        }
        assert_eq!(
            tabs.focused_app().exit_request == ExitRequest::Reload,
            !draft
        );
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true, false; "blank_tab")]
    #[test_case(false, false; "plugin_unavailable")]
    #[test_case(true, true; "cancelled_without_resume")]
    #[tokio::test]
    async fn reload_keeps_another_tabs_draft_without_submitting_it(
        available: bool,
        cancelled: bool,
    ) {
        const DRAFT: &str = "unfinished\nsecond line";
        let (host, _dir, mut tabs) = fixture_tabs(ECHO, &["read", "read"]).await;
        if cancelled {
            let tab = tabs.focused_app();
            tab.send("first".into()).unwrap();
            tab.next().await.unwrap().unwrap();
            tab.test_meta().status = super::ExternalStatus::Cancelled;
            tab.state
                .cli_mut()
                .connection
                .take()
                .unwrap()
                .shutdown()
                .await
                .unwrap();
        }
        tabs.input(Event::Paste(DRAFT.into()));
        let tab = tabs.focused_app();
        tab.shell.push_result(Message::user("attached".into()));
        let project = Project {
            services: &AppServices::from_host(
                &host,
                &tab.storage,
                &UiConfig::default(),
                100,
                Vec::new(),
            ),
            agents: if available {
                host.event_handle().external_agents().await.unwrap()
            } else {
                Vec::new()
            },
            permissions: tab.permissions.clone(),
            config: &Default::default(),
            max_log_bytes: 0,
            timeouts: Default::default(),
            policy: &ModelPolicy::default(),
        };
        tabs.focus_tab(0);
        assert!(paste_and_enter(&mut tabs, "/reload"));
        let saved = Reopen::capture(&mut tabs);
        tabs.shutdown().await.unwrap();
        let mut restored = Tabs::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        saved
            .restore(&mut restored, &project, &CancelToken::none(), &mut terminal)
            .await
            .unwrap();
        assert!(restored.focused_app().input_box.is_empty());
        restored.focus_tab(1);
        let tab = restored.focused_app();
        assert_eq!(tab.input_box.buffer.value(), DRAFT);
        assert!(tab.shell.has_pending());
        assert_eq!(tab.input_box.buffer.cursor_byte(), DRAFT.len());
        assert_eq!(tab.is_cli_history(), !available || cancelled);
        assert_eq!(tab.needs_open(), available && !cancelled);
        assert!(tab.pending_handoff().is_none());
        assert_eq!(tab.state.session.messages().is_empty(), !cancelled);
        assert!(tab.state.cli().turn.is_none());
        restored.shutdown().await.unwrap();
    }

    #[test_case(true; "toggle_before_first_prompt")]
    #[test_case(false; "toggle_on_a_saved_session")]
    #[tokio::test]
    async fn yolo_is_saved_only_for_the_focused_session(before: bool) {
        let (_host, _dir, mut tabs) = fixture_tabs(ECHO, &["read", "read"]).await;
        tabs.focus_tab(0);
        if before {
            paste_and_enter(&mut tabs, "/yolo");
        }
        paste_and_enter(&mut tabs, "first");
        tabs.entries[0].app_mut().next().await.unwrap().unwrap();
        if !before {
            paste_and_enter(&mut tabs, "/yolo");
        }
        let saved_yolo = |tabs: &Tabs| {
            let app = tabs.entries[0].app();
            AppSession::load_claimed(&app.state.claim, &app.storage)
                .unwrap()
                .meta
                .yolo
        };
        assert_eq!(saved_yolo(&tabs), Some(true));
        tabs.focus_tab(1);
        assert!(!tabs.entries[1].app().permissions.is_yolo());
        assert_eq!(tabs.project_permissions().unwrap().persisted_yolo(), None);
        tabs.focus_tab(0);
        assert!(tabs.entries[0].app().permissions.is_yolo());
        paste_and_enter(&mut tabs, "/yolo");
        assert_eq!(saved_yolo(&tabs), Some(false));
        tabs.disconnect().await.unwrap();
        paste_and_enter(&mut tabs, "/yolo");
        assert!(!tabs.entries[0].app().permissions.is_yolo());
        assert_eq!(saved_yolo(&tabs), Some(false));
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn exit_on_done_waits_for_the_queue_across_native_handoff() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        tabs.exit_after_cli = true;
        for text in ["first", "second"] {
            paste_and_enter(&mut tabs, text);
        }
        tabs.focus_native();
        for last in [false, true] {
            let progress = tabs.entries[0].app_mut().next_progress().await;
            assert_eq!(tabs.should_exit(progress).unwrap(), last);
        }
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn exit_requests_application_quit_without_sending_a_prompt() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        tabs.entries[0].app_mut().background_elsewhere = 1;
        for confirmed in [false, true] {
            assert_eq!(paste_and_enter(&mut tabs, "/exit"), confirmed);
        }
        let tab = tabs.entries[0].app();
        assert!(tab.input_box.is_empty());
        assert!(tab.state.cli().turn.is_none());
        assert!(tab.state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[test_case("/exi", "/exit"; "exit_requires_confirmation")]
    #[test_case("/exit extra", "/exit extra"; "exit_rejects_arguments")]
    #[test_case("/usa", "/usage"; "allowance_requires_confirmation")]
    #[test_case("/clo", "/close"; "close_requires_confirmation")]
    #[test_case("/agent /close", "/agent /close"; "nested_close")]
    #[test_case("/agent /send", "/agent /send"; "nested_submit")]
    #[test_case("/agent /new", "/agent /new"; "nested_new")]
    #[test_case("/compact", "/compact"; "no_session_context")]
    #[test_case("/compa", "/compact"; "compact_requires_confirmation")]
    #[test_case("/context 2000", "/context 2000"; "no_window_override")]
    #[test_case("/review item path", "/review item path"; "coding_command_in_read_tab")]
    #[test_case("/usage extra", "/usage extra"; "invalid_args")]
    #[tokio::test]
    async fn command_stays_in_editor(input: &str, expected: &str) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        assert!(!paste_and_enter(&mut tabs, input));
        assert!(tabs.requested().is_none());
        let tab = tabs.entries[0].app();
        assert_eq!(tab.input_box.buffer.value(), expected);
        assert!(tab.state.cli().turn.is_none());
        assert!(tab.state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn queue_selection_does_not_follow_the_next_turn() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        for text in ["first", "second", "third", "/queue"] {
            paste_and_enter(&mut tabs, text);
        }
        let tab = tabs.entries[0].app_mut();
        assert_eq!(tab.queue.focus(), Some(0));
        assert_eq!(tab.next().await.unwrap().unwrap().text, "first");
        assert_eq!(tab.queue.focus(), None);
        tabs.input(Event::Key(KeyCode::Enter.into()));
        let tab = tabs.entries[0].app_mut();
        for text in ["second", "third"] {
            assert_eq!(tab.next().await.unwrap().unwrap().text, text);
        }
        tabs.shutdown().await.unwrap();
    }

    #[test_case(32, "external_editor_narrow"; "narrow")]
    #[test_case(80, "external_editor_standard"; "standard")]
    #[tokio::test]
    async fn editor_keeps_turns_separate(width: u16, snapshot: &str) {
        const LAST: &str = "second";
        let (_host, _dir, mut tabs) = echo_tabs().await;
        for text in ["first", LAST] {
            paste_and_enter(&mut tabs, text);
        }
        assert!(tabs.disconnect().await.is_err());
        for text in ["first", LAST] {
            let answer = tabs.entries[0].app_mut().next().await.unwrap().unwrap();
            assert_eq!(answer.text, text);
        }
        tabs.input(Event::Key(KeyCode::Up.into()));
        assert_eq!(tabs.entries[0].app().input_box.buffer.value(), LAST);
        tabs.input(Event::Key(KeyCode::Down.into()));
        tabs.input(Event::Paste(
            "compare the two replies\nand explain the difference".into(),
        ));
        tabs.entries[0].app_mut().status_bar =
            StatusBar::fixed("/project".into(), UiConfig::default().flash_duration());
        let terminal = draw_tabs(&mut tabs, width, 16);
        insta::assert_snapshot!(snapshot, terminal.backend());
        tabs.shutdown().await.unwrap();
    }

    #[test_case("failed"; "worker_failed")]
    #[test_case("cancelled"; "worker_cancelled")]
    #[test_case("completed"; "escape_with_reply_already_available")]
    #[tokio::test]
    async fn interrupted_turn_returns_queue_to_editor(first: &str) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        for text in [first, "second", "third"] {
            paste_and_enter(&mut tabs, text);
        }
        tabs.input(Event::Paste("draft".into()));
        if first == "completed" {
            let turn = tabs.entries[0]
                .app_mut()
                .state
                .cli_mut()
                .turn
                .as_mut()
                .unwrap();
            let reply = (&mut turn.result).await.unwrap();
            let (sender, receiver) = oneshot::channel();
            turn.result = receiver;
            sender.send(reply).unwrap();
            tabs.input(Event::Key(KeyCode::Esc.into()));
        }
        let tab = tabs.entries[0].app_mut();
        let result = tab.next_progress().await;
        if first == "completed" {
            assert!(result.unwrap());
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.to_lowercase().contains(first), "{error}");
            assert!(!error.contains('\x1b'));
        }
        assert!(tab.state.cli().turn.is_none());
        assert!(tab.queue.is_empty());
        assert_eq!(tab.input_box.buffer.value(), "second\nthird\ndraft");
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "first_prompt")]
    #[test_case(false; "follow_up")]
    #[tokio::test]
    async fn failed_prompt_save_keeps_the_draft_and_previous_turn(first: bool) {
        const DRAFT: &str = "do not send";
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.focused_app();
        if !first {
            tab.send("first".into()).unwrap();
            tab.report_tool(
                "read".into(),
                MakiId::generate(),
                "Read file",
                "completed",
                None,
            );
            tab.progress(AgentEvent::Progress(Progress::Usage {
                usage: Usage {
                    total_tokens: Some(42),
                    ..Default::default()
                },
            }));
            tab.next().await.unwrap().unwrap();
        }
        tab.input_box.handle_paste(DRAFT);
        let project = mem::take(&mut tab.test_meta().project);
        let title = tab.state.session.title.clone();
        let last = tab.test_meta().clone();
        let tools = tab.state.cli().tools.len();
        assert!(tab.submit_cli_input(None).is_err());
        assert_eq!(tab.input_box.buffer.value(), DRAFT);
        assert_eq!(tab.state.session.title, title);
        assert_eq!(tab.test_meta(), &last);
        assert_eq!(tab.state.cli().tools.len(), tools);
        assert!(tab.state.cli().turn.is_none());
        tab.test_meta().project = project;
        tab.submit_cli_input(None).unwrap();
        assert_eq!(tab.next().await.unwrap().unwrap().text, DRAFT);
        assert_eq!(
            tab.state.session.messages().len(),
            if first { 2 } else { 4 }
        );
        tabs.shutdown().await.unwrap();
    }

    #[test_case("first", 2; "save_failure")]
    #[test_case("disconnect", 1; "lost_reply")]
    #[tokio::test]
    async fn failed_settlement_restores_queued_input_before_draft(first: &str, messages: usize) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        paste_and_enter(&mut tabs, first);
        let tab = tabs.entries[0].app_mut();
        // A lost reply can close the session before a second Enter reaches it.
        for text in ["second", "third"] {
            tab.queue.push(text.into(), Default::default());
        }
        tab.input_box.handle_paste("draft");
        if first != "disconnect" {
            tab.test_meta().project.clear();
        }
        assert!(tab.next_progress().await.is_err());
        assert!(tab.live().unwrap().is_closed());
        assert!(tab.queue.is_empty());
        assert_eq!(tab.state.session.messages().len(), messages);
        if first == "disconnect" {
            assert_eq!(tab.test_meta().status, super::ExternalStatus::Interrupted);
        }
        assert_eq!(tab.input_box.buffer.value(), "second\nthird\ndraft");
        for key in [KeyCode::Left, KeyCode::Backspace, KeyCode::Enter] {
            tabs.input(Event::Key(key.into()));
        }
        assert_eq!(
            tabs.entries[0].app().input_box.buffer.value(),
            "second\nthird\ndrat"
        );
        tabs.shutdown().await.unwrap();
    }

    #[test_case("beforeafter", "before", "after"; "matching_preview")]
    #[test_case("corrected", "partial", "corrected"; "changed_answer")]
    #[test_case("disconnect", "partial", ""; "interrupted_preview")]
    #[tokio::test]
    async fn tools_keep_arrival_order_without_duplicating_streamed_text(
        answer: &str,
        preview: &str,
        tail: &str,
    ) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        tab.send(answer.into()).unwrap();
        tab.progress(AgentEvent::Progress(Progress::Text {
            delta: preview.into(),
        }));
        tab.report_tool("z".into(), MakiId::generate(), "opening", "pending", None);
        tab.report_tool(
            "a".into(),
            MakiId::generate(),
            "second",
            "in_progress",
            None,
        );
        tab.report_tool("z".into(), MakiId::generate(), "first", "completed", None);
        tab.report_tool("z".into(), MakiId::generate(), "late", "pending", None);
        let saved = AppSession::load_claimed(&tab.state.claim, &tab.storage).unwrap();
        let meta = saved.meta.external.unwrap();
        assert_eq!(meta.status, super::ExternalStatus::Interrupted);
        assert_eq!(meta.last_tools, ["first  completed"]);
        tab.progress(AgentEvent::Progress(Progress::Text {
            delta: "ignored".into(),
        }));
        let result = tab.next().await;
        assert_eq!(result.is_err(), tail.is_empty());
        let messages = &tab.chats[0].messages_panel;
        let matching = answer.starts_with(preview);
        let first = 1 + usize::from(matching);
        assert_eq!(
            messages.message_count(),
            first + 2 + usize::from(!tail.is_empty())
        );
        if matching {
            assert_eq!(messages.message_at(1).unwrap().text, preview);
        }
        for (index, label, status) in [
            (first, "first  completed", ToolStatus::Success),
            (first + 1, "second  unconfirmed", ToolStatus::Unconfirmed),
        ] {
            let msg = messages.message_at(index).unwrap();
            assert!(matches!(&msg.role, DisplayRole::Tool(tool) if tool.status == status));
            assert_eq!(msg.text, label);
            assert!(msg.tool_output.is_none());
        }
        if !tail.is_empty() {
            assert_eq!(messages.last_message_text(), tail);
            assert_eq!(tab.state.session.messages().len(), 2);
            tab.send("next".into()).unwrap();
            tab.report_tool("z".into(), MakiId::generate(), "next", "failed", None);
            assert_eq!(
                tab.chats[0].messages_panel.message_at(first).unwrap().text,
                "first  completed"
            );
            assert_eq!(
                tab.chats[0].messages_panel.last_message_text(),
                "next  failed"
            );
            tab.next().await.unwrap();
        }
        tabs.shutdown().await.unwrap();
    }

    async fn project_tabs() -> (PluginHost, TempDir, Tabs) {
        const PLUGIN: &str = r#"
maki.agent.register({
  name = "echo", display_name = "Echo", profiles = {"code"},
  project_tools = true, review = function() end,
  open = function(ctx)
    return {
      prompt = function(_, turn, path)
        local function run(id, name, args)
          local call = {kind="tool", id=id, title="remote", state="in_progress"}
          assert(turn:emit(call))
          local result, err = turn:project_tool(id, name, args)
          call.state = "completed"
          assert(turn:emit(call))
          return result, err
        end
        assert(not pcall(turn.emit, turn, {kind="tool", id="bad", title="read", state="in_progress", locations={true}}))
        assert(not turn:project_tool("bad", "read", {path="visible.txt"}))
        if path == "auto" then
          assert(turn:emit({kind="compaction", active=false}))
          path = "2"
        end
        if tonumber(path) then
          local reads = 0
          local args = {path=ctx.cwd .. "/src/visible.txt", limit=1}
          for i = 1, tonumber(path) do
            local result, err = run(tostring(i), "read", args)
            assert(result, tostring(i) .. ": " .. tostring(err))
            if result:find("local guidance", 1, true) then reads += 1 end
          end
          assert(not run("1", "read", args))
          return {status="completed", text=tostring(reads)}
        elseif path == "parallel" then
          local function bash(id)
            return function()
              return assert(run(id, "bash", {command="printf " .. id}))
            end
          end
          local replies = maki.async.gather({bash("first"), bash("second")})
          for _, reply in replies do assert(reply.ok, reply.err) end
        else
          run("same", "read", {path=ctx.cwd .. "/" .. path, limit=1})
        end
        return { status = "completed", text = "done" }
      end,
      compact = function() return {status="completed", text=""} end,
      close = function() return true end,
      cancel = function() return true end,
    }
  end,
})
"#;
        let mut host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
        host.load_builtins(&PluginsConfig::from_plugins(Default::default()))
            .unwrap();
        let mut ui = UiConfig::default();
        ui.tool_output_lines.read = 1;
        fixture_tabs_with(host, PLUGIN, &["code"], &ui).await
    }

    #[tokio::test]
    async fn long_project_turn_shows_every_call_and_attaches_instructions_once() {
        const CALLS: usize = 300;
        let (_host, dir, mut tabs) = project_tabs().await;
        let src = dir.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("AGENTS.md"), "local guidance").unwrap();
        fs::write(src.join("visible.txt"), "hello").unwrap();
        let tab = tabs.focused_app();
        tab.send(CALLS.to_string()).unwrap();
        // An external editor can leave a whole turn waiting for one poll.
        let turn = tab.state.cli_mut().turn.as_mut().unwrap();
        let (tx, rx) = oneshot::channel();
        let result = mem::replace(&mut turn.result, rx);
        tx.send(
            timeout(Duration::from_secs(30), result)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(tab.next().now_or_never().unwrap().unwrap().is_some());
        let chat = &tab.chats[0];
        assert_eq!(chat.message_count(), CALLS + 2);
        for i in 1..=CALLS {
            let row = chat.message_at(i).unwrap();
            assert!(row.tool_output.is_some(), "missing result for call {i}");
        }
        assert_eq!(chat.messages_panel.last_message_text(), "1");
        assert_eq!(tab.test_meta().last_tools.len(), TOOL_LIMIT);
        for (command, expected) in [("2", "0"), ("auto", "1"), ("2", "0"), ("manual", "1")] {
            let prompt = if command == "manual" {
                tab.compact(String::new()).unwrap();
                while tab.state.cli().turn.is_some() {
                    tab.next().await.unwrap();
                }
                "2"
            } else {
                command
            };
            tab.send(prompt.to_owned()).unwrap();
            while tab.next().await.unwrap().is_none() {}
            assert_eq!(tab.chats[0].messages_panel.last_message_text(), expected);
        }
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true, ToolStatus::Success, "read  completed"; "rendered")]
    #[test_case(false, ToolStatus::Error, "read  failed"; "missing_file")]
    #[tokio::test]
    async fn project_tool_saves_headers_without_results(
        exists: bool,
        status: ToolStatus,
        label: &str,
    ) {
        const FILE: &str = "visible.txt";
        const CONTENT: &str = "only in the live result";
        let (_host, dir, mut tabs) = project_tabs().await;
        if exists {
            fs::write(dir.path().join(FILE), CONTENT).unwrap();
        }
        let tab = tabs.focused_app();
        for index in [1, 4] {
            tab.send(FILE.into()).unwrap();
            while tab.next().await.unwrap().is_none() {}
            let chat = &tab.chats[0];
            assert_eq!(chat.message_count(), index + 2);
            let row = chat.message_at(index).unwrap();
            assert!(
                matches!(&row.role, DisplayRole::Tool(tool) if tool.status == status && tool.name.as_ref() == "read"),
                "{row:?}"
            );
            assert!(row.tool_raw_input.is_some() && row.tool_output.is_some());
            if exists {
                assert!(
                    row.render_snapshot
                        .as_ref()
                        .unwrap()
                        .text()
                        .contains(CONTENT)
                );
            }
            assert_eq!(tab.test_meta().last_tools, [label]);
        }
        assert_eq!(tab.state.session.messages().len(), 4);
        let saved = AppSession::load_claimed(&tab.state.claim, &tab.storage).unwrap();
        for index in [0, 2] {
            let header = saved.tool_outputs()[&super::tools::tool_key(index)].as_text();
            assert!(
                header.contains(FILE) && !header.contains(CONTENT),
                "{header}"
            );
        }
        tabs.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[test_case('s', 1; "session_rule_covers_waiting_call")]
    #[test_case('y', 2; "once_needs_two_answers")]
    #[test_case('a', 1; "unsaved_project_rule_warns_and_covers_waiting_call")]
    #[tokio::test]
    async fn parallel_project_tools_share_permission_prompts(answer: char, expected: usize) {
        const LIMIT: Duration = Duration::from_secs(10);
        const PROJECT_PERMISSIONS: &str = ".maki/permissions.toml";
        let (_host, dir, mut tabs) = project_tabs().await;
        if answer == 'a' {
            fs::create_dir_all(dir.path().join(PROJECT_PERMISSIONS)).unwrap();
        }
        tabs.focused_app().send("parallel".into()).unwrap();
        let mut prompts = 0;
        timeout(LIMIT, async {
            while tabs.focused_app().next().await.unwrap().is_none() {
                let tab = tabs.focused_app();
                if tab.permission_prompt.tool().is_none()
                    || (prompts == 0 && tab.chats[0].running_calls().len() < 2)
                {
                    continue;
                }
                prompts += 1;
                tabs.input(Event::Key(KeyCode::Char(answer).into()));
                if answer != 'y' {
                    tabs.input(Event::Key(KeyCode::Enter.into()));
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(prompts, expected);
        let tab = tabs.focused_app();
        assert_eq!(tab.test_meta().last_tools, ["bash  completed"; 2]);
        if answer == 'a' {
            let chat = &tab.chats[0];
            assert!((0..chat.message_count()).any(|index| {
                let message = chat.message_at(index).unwrap();
                matches!(message.role, DisplayRole::Notice)
                    && message.text.contains(PROJECT_PERMISSIONS)
            }));
        }
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reported_locations_stay_in_the_live_tool_row() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        let locations = [
            "src/lib.rs:7",
            "/private",
            "src/../other",
            "x\ny",
            "src/main.rs:4",
        ];
        tab.report_tool(
            "z".into(),
            MakiId::generate(),
            "opening",
            "pending",
            Some(locations.map(String::from).to_vec()),
        );
        tab.report_tool("z".into(), MakiId::generate(), "read", "completed", None);
        assert_eq!(
            tab.chats[0].messages_panel.last_message_text(),
            "read  completed\nsrc/lib.rs:7\nsrc/main.rs:4"
        );
        assert_eq!(tab.state.cli().tools[0].label, "read  completed");
        assert!(tab.state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[test_case(false; "direct")]
    #[test_case(true; "mixed")]
    #[tokio::test]
    async fn ctrl_c_clears_the_draft_then_cancels_the_turn(native: bool) {
        let source = ECHO.replace(
            "prompt = function(_, _, text)",
            r#"prompt = function(_, turn, text)
                assert(turn:emit({kind="text", delta="working"}))"#,
        );
        let (_host, _dir, mut tabs) = fixture_tabs(&source, &["read"]).await;
        let tab = tabs.focused_app();
        tab.send("working".into()).unwrap();
        let turn = tab.state.cli_mut().turn.as_mut().unwrap();
        turn.events.recv().await.unwrap();
        let cancel = turn.cancel.clone();
        tabs.input(Event::Paste("draft".into()));
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!tabs.input(ctrl_c.clone()));
        assert!(tabs.focused_app().input_box.is_empty());
        assert!(!cancel.is_cancelled());
        assert!(!tabs.input(ctrl_c.clone()));
        assert!(cancel.is_cancelled());
        while tabs.entries[0].app().state.cli().turn.is_some() {
            tabs.entries[0].app_mut().next().await.unwrap();
        }
        tabs.entries[0].app_mut().background_elsewhere = usize::from(native);
        if native {
            assert!(!tabs.input(ctrl_c.clone()));
        }
        assert!(tabs.input(ctrl_c));
        tabs.shutdown().await.unwrap();
    }

    #[test_case(0; "empty list")]
    #[test_case(TOOL_LIMIT; "full list")]
    #[tokio::test]
    async fn background_permission_expires_when_its_tool_finishes(count: usize) {
        const TOOL: &str = "edit";
        let (_host, _dir, mut tabs) = code_tabs().await;
        tabs.focus_native();
        let tab = tabs.entries[0].app_mut();
        for id in 0..count {
            tab.report_tool(id.to_string(), MakiId::generate(), TOOL, "completed", None);
        }
        let (reply, mut decision) = oneshot::channel();
        tab.progress(AgentEvent::Permission {
            tool_id: TOOL.into(),
            action: TOOL.into(),
            target: "file".into(),
            reply,
        });
        assert!(tab.permission_prompt.is_asking(TOOL));
        assert_eq!(
            decision.try_recv().unwrap_err(),
            oneshot::error::TryRecvError::Empty
        );
        tab.progress(AgentEvent::Progress(Progress::Tool {
            id: TOOL.into(),
            key: MakiId::generate(),
            title: TOOL.into(),
            locations: None,
            state: "completed".into(),
        }));
        assert!(!tab.permission_prompt.is_asking(TOOL));
        assert!(decision.await.is_err());
        tabs.shutdown().await.unwrap();
    }

    #[test_case(None, None => None; "missing_usage")]
    #[test_case(Some(0), None => Some("0 tokens".into()); "reported_zero")]
    #[test_case(Some(7), Some(15) => Some("7 tokens  context 15/100".into()); "context_is_not_a_charge")]
    fn usage_fields(total_tokens: Option<u64>, used: Option<u64>) -> Option<String> {
        usage_summary(&Usage {
            total_tokens,
            used,
            size: Some(100),
            ..Usage::default()
        })
    }

    #[test_case(32, "agent_picker_narrow"; "narrow")]
    #[test_case(80, "agent_picker_standard"; "standard")]
    fn choose_open_tab(width: u16, snapshot: &str) {
        let id = MakiId::generate();
        let mut tabs = Tabs {
            picker: Some(agent_picker(vec![
                AgentChoice {
                    label: "fixture read".into(),
                    command: Command::Open {
                        name: "fixture".into(),
                        profile: "read".into(),
                    },
                },
                AgentChoice {
                    label: "1  (fixture)".into(),
                    command: Command::Focus(id),
                },
            ])),
            ..Tabs::default()
        };
        tabs.input(Event::Key(KeyEvent::from(KeyCode::Down)));
        let terminal = draw_tabs(&mut tabs, width, 10);
        insta::assert_snapshot!(snapshot, terminal.backend());
        tabs.input(Event::Key(KeyEvent::from(KeyCode::Enter)));
        assert!(matches!(tabs.requested(),Some(Command::Focus(selected)) if selected==id));
    }
}
