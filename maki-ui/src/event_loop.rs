//! Every session owns an `App` and
//! keeps draining agent events while backgrounded; only the focused session
//! renders and receives input. `SpawnCtx` carries the shared resources needed
//! to spawn session runtimes at any point.
//!
//! The loop is async and selects over every event source at once (terminal
//! input through [`InputReader`], plugin actions, agent events, timers), so
//! it wakes the moment any of them has something and never blocks a worker:
//! it runs under `block_on` on the main thread.

use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::future::{pending, ready};
use std::mem;
use std::path::Path;
use std::sync::{Arc, Once, Weak};
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};
use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use futures::future::{LocalBoxFuture, select_all};
use futures::stream::{FuturesUnordered, StreamExt};
use maki_agent::agent::SessionExport;
use maki_agent::command::CustomCommand;
use maki_agent::external::Descriptor;
use maki_agent::permissions::PermissionManager;
use maki_agent::session::Resumed;
use maki_agent::{
    AgentConfig, AgentEvent, CancelToken, CompactTrigger, Envelope, HostPrompt, McpCommand,
    McpConfigErrors, McpHandle, SessionMailbox, Transcript, UiWaker, mcp,
};
use maki_config::project::{TrustState, project_root};
use maki_config::{ModelPolicy, ProjectConfig, SessionDefaults, UiConfig};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::session_snapshot::{
    MODE_BUILD, MODE_PLAN, STATUS_IDLE, STATUS_NEEDS_INPUT, STATUS_WORKING, SessionQueueSnapshot,
    SessionSnapshot,
};
use maki_lua::{
    EventHandle, HintReader, InputMode, InputRequest, InputRulesReader, Key, KeymapReader,
    LuaCommandReader, ModelRequest, PackCommand, PackPreparation, PlanRequest, SessionEndReason,
    SessionRequest, TaskRequest, UiAction, UiReply, WinEvent, fetch_provider_usage,
};
use maki_providers::Timeouts;
use maki_providers::model::EXTERNAL_PREFIX;
use maki_providers::model_registry;
use maki_providers::models_cache::{ModelList, fetch_all_models_cached};
use maki_providers::provider::{Provider, from_model};
use maki_providers::{Message, Model, ModelTier};
use maki_storage::StateDir;
use maki_storage::blocking;
use maki_storage::id::{MakiId, MakiIdParseError, SessionRef};
use maki_storage::model::{persist_model, push_recent, read_expanded_providers, read_recents};
use maki_storage::sessions::{SESSIONS_DIR, SessionClaim, normalize_title};
use ratatui::layout::Rect;
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, oneshot};
use tokio::task::coop::unconstrained;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
use tracing::{debug, info, warn};

use crate::agent::UsageSite;
use crate::agent::model_slots::{Built, Landed};
use crate::agent::{
    AgentDeps, AgentHandles, ModelSlot, ModelSlots, Respawn,
    shared_queue::{Compaction, QueueItem, QueuedInput},
};
use crate::app::mode::Mode;
use crate::app::shell::{ShellEvent, ShellEvents, spawn_shell};
use crate::app::tasks::TaskWatch;
use crate::app::{
    App, AppServices, Attention, Msg, Notification, QueuedMessage, SessionState, SubmitOutcome,
    session_has_content, turn_response,
};
use crate::appearance::{self, Background};
use crate::backend::Tui;
use crate::color_compat;
use crate::components::input::Submission;
use crate::components::keybindings::key;
use crate::components::model_picker::{ModelPicker, PickerMemory};
use crate::components::usage_modal::{ProviderQuota, UsageFetchState};
use crate::components::{Action, ExitRequest};
use crate::decor_worker;
use crate::external::{
    Command as ExternalCommand, Project as ExternalProject, RELOAD_DRAFTS, Reopen, Runtime,
    Startup, Tabs,
};
use crate::input::InputReader;
use crate::present::{Caret, present};
use crate::repaint::{Cadence, Dirty, FRAME_BUDGET, IDLE_POLL};
use crate::{AppSession, BrowserSession, OpenSession};
use ratatui::Frame;

use crate::storage_writer::StorageWriter;
use crate::terminal::{self, BlockedKind, ProgramState, ProgramStatusReporter, cursor_style};
use crate::terminal_image;

static HIGHLIGHT_WARMUP: Once = Once::new();
static UPDATE_CHECK: Once = Once::new();

/// Max events handled per frame so a flood cannot starve rendering.
const DRAIN_BUDGET: usize = 256;
const AGENT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const STORAGE_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const DELETE_FOCUSED_ERR: &str = "cannot delete the focused session";
const NOT_LIVE_ERR: &str = "session not live";
pub(crate) const MODEL_PENDING_ERR: &str = "Another selection is pending";
pub(crate) const MODEL_BUSY_ERR: &str = "Wait for the current turn before changing models";
pub(crate) const ACTION_UNAVAILABLE: &str = "Action unavailable for this model";
const EXTERNAL_INHERIT_ERR: &str = "Cannot inherit an external model for a native session";
const PACK_PREPARING: &str = "Checking packages...";
const PACK_BUSY_ERR: &str = "a package command is already running";
const UNKNOWN_MODE_ERR: &str = "unknown mode; expected \"build\" or \"plan\"";
const PACK_PANIC_ERR: &str = "the package command stopped unexpectedly";
const FORKED_MSG: &str = "Forked, {key} to switch back";
const SUSPEND_UNAVAILABLE_MSG: &str = "Ctrl+Z needs a job control shell";
const CWD_GONE_FLASH: &str = "current directory no longer exists. /cd to move elsewhere";
/// A `/reload` cannot ask the terminal: its input reader owns the tty.
const RESTART_FOR_BACKGROUND: &str =
    "ui.theme: restart Maki to detect the terminal background, using dark until then";

/// Tabs carry their in-memory sessions so `/reload` reopens them without a
/// disk round-trip; `session_has_content` tells which ones were saved.
pub(crate) struct ShutdownReport {
    pub resume_id: Option<MakiId>,
    pub reopen: Reopen,
    pub exit: ExitRequest,
    pub tabs: Vec<OpenSession>,
    pub focused: usize,
    /// Sessions whose transcript never reached disk. The caller prints them
    /// after dropping the terminal guard, so the line is not lost with the
    /// alternate screen.
    pub unsaved: Vec<MakiId>,
    /// A result that settled but no run drained yet lives only in its
    /// session's mailbox. `/reload` carries these over so the next generation
    /// finds it there instead of reporting the work lost.
    pub mailboxes: Vec<SessionMailbox>,
}

pub struct EventLoopParams {
    pub external: Tabs,
    pub reopen: Reopen,
    pub allow_external: bool,
    pub model: Model,
    pub needs_login: bool,
    pub commands: Vec<CustomCommand>,
    pub sessions: Vec<OpenSession>,
    pub focused: usize,
    pub startup_warnings: Vec<String>,
    pub startup_notice: Option<String>,
    /// Shown in a popup that stays up until dismissed, not a flash.
    pub startup_alert: Option<String>,
    pub storage: StateDir,
    pub config: AgentConfig,
    pub ui_config: UiConfig,
    /// What the config asks a new session to run with.
    pub session_defaults: SessionDefaults,
    pub input_history_size: usize,
    /// Caps stderr.log, where the TUI sends fd 2.
    pub max_log_bytes: u64,
    pub permissions: Arc<PermissionManager>,
    pub timeouts: Timeouts,
    pub exit_on_done: bool,
    /// How long `exit_on_done` waits for background work, `None` for not at all.
    pub background_wait: Option<Duration>,
    pub lua_command_reader: LuaCommandReader,
    pub keymap_reader: KeymapReader,
    pub hint_reader: HintReader,
    pub input_rules_reader: InputRulesReader,
    pub ui_action_rx: UnboundedReceiver<UiAction>,
    pub ui_waker: UiWaker,
    pub lua_event_handle: EventHandle,
    pub model_policy: Arc<ModelPolicy>,
    pub project_config: ProjectConfig,
    /// What `/trust` would grant and what the `[restricted]` indicator reports.
    pub trust: TrustState,
    /// The mailboxes the generation before handed over, held until this one
    /// registered its own.
    pub handed_over: Vec<SessionMailbox>,
    pub host_prompt: HostPrompt,
}

/// A waiting session carries what it waits on, so the two cannot disagree,
/// and a status diff also sees one prompt follow another with no gap between
/// them.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum SessionStatus {
    Working,
    NeedsInput(Attention),
    Idle,
}

enum PendingCompletion {
    WaitingForQueueDrain(Notification),
    Due(Notification),
}

#[derive(Default)]
pub(crate) struct RunNotificationState {
    response_candidate: Option<String>,
    pending_completion: Option<PendingCompletion>,
    last_attention: Option<Attention>,
    outcome: Option<ProgramState>,
}

impl RunNotificationState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn on_queue_item_consumed(&mut self) {
        self.response_candidate = None;
        self.pending_completion = None;
        self.outcome = None;
    }

    fn on_turn_complete(&mut self, message: &Message) {
        self.response_candidate = turn_response(message);
    }

    fn on_done(&mut self, event: &AgentEvent) {
        let notification = match event {
            AgentEvent::Done { .. } => self.completion(true),
            AgentEvent::Error { .. } => self.completion(false),
            _ => return,
        };
        self.pending_completion = Some(PendingCompletion::WaitingForQueueDrain(notification));
    }

    fn completion(&mut self, success: bool) -> Notification {
        let response = self.response_candidate.take();
        if success {
            self.outcome = Some(ProgramState::Done);
            Notification::TurnComplete { response }
        } else {
            self.outcome = Some(ProgramState::Error);
            Notification::error_completion()
        }
    }

    pub(crate) fn cli_done(&mut self, message: Option<&Message>) {
        self.response_candidate = message.and_then(turn_response);
        self.pending_completion = Some(PendingCompletion::Due(self.completion(message.is_some())));
    }

    fn on_drain(&mut self) {
        self.pending_completion = match self.pending_completion.take() {
            Some(PendingCompletion::WaitingForQueueDrain(notification)) => {
                Some(PendingCompletion::Due(notification))
            }
            pending => pending,
        };
    }

    fn on_manual_exit(&mut self) {
        self.pending_completion = None;
    }

    /// True between `Done`/`Error` and the run's `QueueDrained`. An exit must
    /// not fire in that window: a queued follow-up may still start a new run.
    fn waiting_for_drain(&self) -> bool {
        matches!(
            self.pending_completion,
            Some(PendingCompletion::WaitingForQueueDrain(_))
        )
    }

    fn reconcile(&mut self, status: &SessionStatus) -> Option<Notification> {
        let settled = *status == SessionStatus::Idle;
        let attention = status.attention();
        let prompt = if attention == self.last_attention.as_ref() {
            None
        } else {
            self.last_attention = attention.cloned();
            attention.cloned().map(Notification::Attention)
        };

        // A turn can end while work goes on, and queued input or a background
        // task may wake the agent again. So the completion waits until the
        // session waits on the user (see `App::is_working`), and new work
        // drops it.
        let completion = match self.pending_completion.take() {
            Some(PendingCompletion::Due(notification)) if settled => Some(notification),
            pending => {
                self.pending_completion = pending;
                None
            }
        };
        prompt.or(completion)
    }
}

impl SessionStatus {
    /// Background work keeps the session working, like the status bar, so a
    /// picker never flashes finished while a result is still to come.
    pub(crate) fn of(app: &App) -> Self {
        match app.attention() {
            Some(attention) => Self::NeedsInput(attention),
            None if app.is_working() => Self::Working,
            None => Self::Idle,
        }
    }

    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Working => STATUS_WORKING,
            Self::NeedsInput(_) => STATUS_NEEDS_INPUT,
            Self::Idle => STATUS_IDLE,
        }
    }

    fn attention(&self) -> Option<&Attention> {
        match self {
            Self::NeedsInput(attention) => Some(attention),
            Self::Working | Self::Idle => None,
        }
    }
}

/// A selection can land between a keystroke and the next checkpoint. Check
/// the live editor too, including attachments that aren't part of the log.
fn reusable_native_tab(app: &App, mode: Mode) -> bool {
    app.is_blank_in(mode)
        && app.state.handoff.is_none()
        && app.picking.is_none()
        && app.input_box.is_empty()
        && !app.shell.has_pending()
        && SessionStatus::of(app) == SessionStatus::Idle
        && app.permissions.persisted_yolo().is_none()
        && app.permissions.session_rules_snapshot().is_empty()
}

/// An external tab has no native defaults. In particular, a hidden native
/// tab's permission grants must never become the new session's grants.
fn native_from_external(
    transcript: Transcript,
    cwd: &str,
    storage: &StateDir,
) -> Result<OpenSession, String> {
    let spec = transcript
        .model
        .as_deref()
        .filter(|model| !model.trim().is_empty())
        .ok_or(EXTERNAL_INHERIT_ERR)?;
    let OpenSession { session, claim } = OpenSession::fresh(spec, cwd, storage);
    let session = transcript
        .into_session(session)
        .map_err(|e| e.to_string())?;
    let session = session.into_native().map_err(|e| e.to_string())?;
    Ok(OpenSession { session, claim })
}

/// One entry of `maki.session.live()`.
fn live_entry(app: &App, focused: bool) -> serde_json::Value {
    let session = &app.state.session;
    let status = SessionStatus::of(app);
    json!({
        "id": session.id,
        "title": session.title,
        "status": status.as_str(),
        "attention": status.attention().map(Attention::message),
        "resumable": session_has_content(session),
        "updated_at": session.updated_at,
        "focused": focused,
    })
}

fn prepend_preamble(preamble: &mut Vec<Message>, mut leading: Vec<Message>) {
    leading.append(preamble);
    *preamble = leading;
}

fn is_current_top_level(current_run_id: u64, envelope: &Envelope) -> bool {
    envelope.run_id == current_run_id && envelope.subagent.is_none()
}

fn select_notification(
    selected: Option<Notification>,
    candidate: Option<Notification>,
) -> Option<Notification> {
    match (selected, candidate) {
        (Some(current), Some(candidate)) if candidate.is_urgent() && !current.is_urgent() => {
            Some(candidate)
        }
        (selected @ Some(_), _) => selected,
        (None, candidate) => candidate,
    }
}

/// The OSC 7501 kinds stop at permission, question and auth, so the plan
/// menu passes as a question and the package review as a permission.
fn blocked_kind(attention: &Attention) -> BlockedKind {
    match attention {
        Attention::Permission { .. } | Attention::PackReview => BlockedKind::Permission,
        Attention::Question | Attention::PlanReady => BlockedKind::Question,
        Attention::Authentication => BlockedKind::Auth,
    }
}

fn program_state_rank(state: ProgramState) -> u8 {
    match state {
        ProgramState::Idle => 0,
        ProgramState::Done => 1,
        ProgramState::Error => 2,
        ProgramState::Working => 3,
        ProgramState::Blocked(_) => 4,
    }
}

fn select_program_status<T>(
    candidates: impl Iterator<Item = (ProgramState, bool, T)>,
) -> Option<(ProgramState, T)> {
    candidates
        .max_by_key(|&(state, focused, _)| (program_state_rank(state), focused))
        .map(|(state, _, payload)| (state, payload))
}

/// Maki never turns focus reporting on under Windows, so anything that looks
/// like a focus record there is a guess rather than a report.
const TRUSTS_FOCUS_EVENTS: bool = !cfg!(windows);

/// How long input keeps an unproven terminal counting as watched. Short on
/// purpose: suppressing wrongly hides a finished turn, notifying wrongly only
/// costs a bell.
const INPUT_IMPLIES_WATCHING: Duration = Duration::from_secs(30);

/// Whether the user is watching this terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Focus {
    /// No focus report has arrived yet. Terminals that never send one (GNU
    /// screen, tmux without `focus-events on`) stay here for good, and one
    /// never arrives while the user simply keeps the window focused, so
    /// recent input is the only evidence available.
    Unproven {
        last_input: Option<Instant>,
    },
    Focused,
    Unfocused,
}

impl Default for Focus {
    fn default() -> Self {
        Self::Unproven { last_input: None }
    }
}

impl Focus {
    /// A prompt parks the agent on the user, so it rings even while they
    /// watch. A finished turn they can already see is just noise.
    fn allows(self, notification: &Notification) -> bool {
        notification.is_urgent() || !self.is_watched()
    }

    fn is_watched(self) -> bool {
        match self {
            Self::Focused => true,
            Self::Unfocused => false,
            Self::Unproven { last_input } => {
                last_input.is_some_and(|at| at.elapsed() < INPUT_IMPLIES_WATCHING)
            }
        }
    }

    fn report(&mut self, reported: Self) {
        if TRUSTS_FOCUS_EVENTS {
            *self = reported;
        }
    }

    /// Typing proves the user was here just now. It never latches: without a
    /// report to clear it, a terminal that cannot send `FocusLost` would go
    /// quiet for good, so the evidence expires on its own.
    fn note_input(&mut self) {
        match self {
            Self::Unfocused => *self = Self::Focused,
            Self::Unproven { last_input } => *last_input = Some(Instant::now()),
            Self::Focused => {}
        }
    }

    /// An editor, a shell or a suspend eats the focus reports we would have
    /// seen, so assume the user may have walked away.
    fn on_resume(&mut self) {
        match self {
            Self::Focused => *self = Self::Unfocused,
            Self::Unproven { last_input } => *last_input = None,
            Self::Unfocused => {}
        }
    }
}

fn list_sessions(storage: StateDir, reply_tx: oneshot::Sender<UiReply>) {
    spawn_blocking(move || {
        let cwd = std::env::current_dir().unwrap_or_default();
        let reply = AppSession::list(&cwd.to_string_lossy(), &storage)
            .map_err(|e| e.to_string())
            .and_then(|list| serde_json::to_value(list).map_err(|e| e.to_string()));
        let _ = reply_tx.send(reply);
    });
}

fn parse_session_id(id: &str) -> Result<MakiId, String> {
    id.parse().map_err(|e: MakiIdParseError| e.to_string())
}

fn parse_mode(mode: &str) -> Result<Mode, String> {
    match mode {
        MODE_BUILD => Ok(Mode::Build),
        MODE_PLAN => Ok(Mode::Plan),
        other => Err(format!("{UNKNOWN_MODE_ERR}, got {other:?}")),
    }
}

pub(crate) struct SessionRuntime {
    pub(crate) app: App,
    handles: AgentHandles,
    shell: ShellEvents,
    last_tasks: TaskWatch,
    /// This session's model and provider, one cell per runtime and never
    /// shared. The agent loop reads it at the start of every turn, and a
    /// background tab must not get dragged onto the model another tab just
    /// picked. Only `apply_model` writes it, on the UI thread, as [`Self::base`]
    /// under the session's context window cap.
    slot: Arc<ArcSwap<ModelSlot>>,
    /// The shared per-spec slot this tab runs on, before its cap.
    base: Arc<ModelSlot>,
}

impl App {
    fn handle_input_request(&mut self, req: InputRequest, area: Rect) -> (UiReply, Vec<Action>) {
        let reply = match req {
            InputRequest::Read => Ok(self.input_snapshot()),
            InputRequest::Edit(edit) => self.apply_input_edit(edit, area),
            InputRequest::Decorate(req) => self.decorate_input(req),
            InputRequest::Submit(req) => {
                let version = req.version;
                return match self.submit_input(req, area) {
                    Ok(actions) => (Ok(json!(true)), actions),
                    Err(err) => {
                        info!(version, error = %err, "input_submit refused");
                        (Err(err), Vec::new())
                    }
                };
            }
        };
        (reply, Vec::new())
    }

    pub(crate) fn paint(&mut self, frame: &mut Frame<'_>) -> Option<Caret> {
        let position = self.view(frame);
        color_compat::downgrade_if_needed(frame.buffer_mut());
        position.map(|position| Caret {
            position,
            shown: self.shows_terminal_cursor(),
            style: self.cursor_style().map(cursor_style),
        })
    }
}

impl Runtime {
    fn snapshot(&self, focused: bool) -> SessionSnapshot {
        let app = self.app();
        let state = &app.state;
        let mut snapshot = SessionSnapshot::stored(&state.session);
        snapshot.focused = focused;
        snapshot.status = SessionStatus::of(app).as_str();
        let count = match self {
            Self::External(_) => app.queue.len(),
            Self::Native(rt) => {
                snapshot.mode = if state.mode == Mode::Plan {
                    MODE_PLAN
                } else {
                    MODE_BUILD
                };
                snapshot.thinking = Some(state.thinking.to_string());
                snapshot.fast = Some(state.fast);
                snapshot.usage = state.token_usage;
                snapshot.context_size = state.context_size;
                snapshot.context_window = Some(rt.slot.load().model.context_window);
                snapshot.cost = state.cost;
                app.queue.text_messages().len()
            }
        };
        snapshot.queue = Some(SessionQueueSnapshot { count });
        snapshot
    }
}

impl SessionRuntime {
    /// The only writer of a runtime's model, so the cell the agent reads, the
    /// app that draws and persists it and the per provider usage panel all move
    /// together. Spread over callers, one of them always forgets a piece.
    fn apply_model(&mut self, slot: Arc<ModelSlot>) {
        self.app.state.update_model(&slot.model);
        self.app.usage_slot = Arc::default();
        self.slot
            .store(capped_slot(&slot, self.app.state.context_window));
        self.base = slot;
    }

    /// `maki.model.set`'s answer, with whatever model the session is on by now.
    fn apply_settings(
        &mut self,
        thinking: Option<String>,
        fast: Option<bool>,
        context_window: Option<Option<u32>>,
    ) -> UiReply {
        if let Some(thinking) = thinking {
            self.app.set_thinking(&thinking)?;
        }
        if let Some(fast) = fast {
            self.app.set_fast(fast)?;
        }
        if let Some(window) = context_window {
            self.app.state.set_context_window(window);
            self.apply_model(Arc::clone(&self.base));
        }
        Ok(self.app.model_state())
    }

    pub(crate) fn mode(&self) -> Mode {
        self.app.state.mode
    }

    /// Pushes a compaction to the queue, so a mid-run request lands at the
    /// run's next boundary instead of racing its history.
    fn queue_compact(&mut self, trigger: CompactTrigger) {
        self.reset_run_notifications();
        self.handles.queue.push(QueueItem::Compact(Compaction {
            run_id: self.app.run_id,
            trigger,
            workflow: self.app.state.workflow,
        }));
    }

    pub(crate) fn id(&self) -> MakiId {
        self.app.state.session.id
    }

    /// New work cancels an `exit_on_done` exit still waiting on its drain.
    fn reset_run_notifications(&mut self) {
        if self.app.notifications.waiting_for_drain() {
            self.app.clear_exit_request();
        }
        self.app.notifications.reset();
    }
}

/// Everything needed to bring up a new session runtime after startup.
struct SpawnCtx {
    config: AgentConfig,
    services: AppServices,
    session_defaults: SessionDefaults,
    /// Prototype only: every runtime forks its own manager so session rules
    /// stay per-session. `App::new` then restates the fork from the session's
    /// meta, so a toggle the prototype never heard about still holds.
    permissions: Arc<PermissionManager>,
    timeouts: Timeouts,
    mcp_handle: Option<McpHandle>,
    mcp_config_errors: McpConfigErrors,
    available_models: Arc<ArcSwapOption<ModelList>>,
    picker_memory: Arc<PickerMemory>,
    model_policy: Arc<ModelPolicy>,
    trust: TrustState,
    host_prompt: Arc<HostPrompt>,
}

pub(crate) fn persist_pick(dir: &StateDir, spec: &str, picked: &str) {
    persist_model(dir, picked);
    push_recent(dir, spec);
}

impl SpawnCtx {
    /// Remember explicit picks only. Opening a session must not change the startup model.
    fn remember_pick(&self, spec: String, picked: String) {
        self.picker_memory.record_recent(&spec, &self.model_policy);
        self.services
            .storage_writer
            .persist(move |dir| persist_pick(dir, &spec, &picked));
    }

    fn in_launch_project(&self, cwd: &Path) -> bool {
        cwd.canonicalize().is_ok_and(|path| {
            path == cwd && project_root(&path) == self.permissions.project_config().config_root()
        })
    }

    fn cli_project(&self, agents: Vec<Descriptor>) -> ExternalProject<'_> {
        ExternalProject {
            services: &self.services,
            permissions: Arc::clone(&self.permissions),
            config: &self.config,
            agents,
            policy: &self.model_policy,
            timeouts: self.timeouts,
            max_log_bytes: 0,
        }
    }

    fn spawn_runtime(&self, open: OpenSession, slot: Arc<ModelSlot>) -> SessionRuntime {
        let session = &open.session;
        let resumed = !session.messages().is_empty();
        let permissions = Arc::new(self.permissions.fork());
        let cell = Arc::new(ArcSwap::from(capped_slot(
            &slot,
            session.meta.context_window,
        )));
        let handles = AgentHandles::spawn(
            &cell,
            Resumed {
                id: SessionRef::from(session.id),
                history: session.messages().to_vec(),
                context_size: session.meta.context_size,
                frame: session.frame().cloned(),
                // The tab owns the session and persists it through
                // `StorageWriter`, so the agent only gets the transcript and
                // the frame it was sent under.
                session: None,
            },
            self.config.clone(),
            self.services.ui_config.tool_output_lines,
            &permissions,
            self.services.lua_event_handle.clone(),
            AgentDeps {
                mcp_handle: self.mcp_handle.clone(),
                mcp_config_errors: self.mcp_config_errors.clone(),
                timeouts: self.timeouts,
                model_policy: Arc::clone(&self.model_policy),
                host_prompt: Arc::clone(&self.host_prompt),
                usage: Some(UsageSite {
                    sessions_dir: self.services.storage.path().join(SESSIONS_DIR),
                    cwd: Arc::new(ArcSwap::from_pointee(session.cwd.clone())),
                }),
            },
        );
        let mut app = App::new(
            SessionState::from_session(
                open,
                &slot.model,
                &self.services.storage,
                self.session_defaults,
            ),
            Arc::clone(&self.available_models),
            Arc::clone(&self.picker_memory),
            handles.mcp_reader(),
            handles.deps.mcp_config_errors.clone(),
            &self.services,
            permissions,
        );
        app.trust = self.trust.clone();
        handles.apply_to_app(&mut app);
        if resumed {
            app.restore_resumed_session();
        }
        SessionRuntime {
            app,
            handles,
            shell: ShellEvents::default(),
            last_tasks: TaskWatch::default(),
            slot: cell,
            base: slot,
        }
    }
}

/// A tab's own slot: the shared one under its session's context window cap.
fn capped_slot(base: &Arc<ModelSlot>, cap: Option<u32>) -> Arc<ModelSlot> {
    base.model.capped_context(cap).map_or_else(
        || Arc::clone(base),
        |model| {
            Arc::new(ModelSlot {
                model,
                provider: Arc::clone(&base.provider),
            })
        },
    )
}

/// The live provider for `slug` if any tab still serves it, else a fresh one.
/// A plugin polling a slug needs the live instance whatever tab it is in:
/// after a failover the original slug may only be served by a background
/// session. Fresh providers keep headless and no-session answers consistent.
/// Shared by the `/usage` quota fetch and the Lua `fetch_provider_usage` reply.
async fn resolve_provider_for_slug(
    live: &[(Arc<str>, Arc<dyn Provider>)],
    slug: &str,
) -> Result<Arc<dyn Provider>, String> {
    if let Some((_, provider)) = live.iter().find(|(s, _)| &**s == slug) {
        return Ok(Arc::clone(provider));
    }
    let lookup = slug.to_owned();
    blocking(move || maki_providers::provider::provider_for_slug(&lookup, Timeouts::default()))
        .await
        .map(Arc::from)
        .map_err(|e| e.user_message())
}

fn live_providers<'a>(
    slots: impl Iterator<Item = &'a ArcSwap<ModelSlot>>,
) -> Vec<(Arc<str>, Arc<dyn Provider>)> {
    slots
        .map(|slot| {
            let slot = slot.load();
            (Arc::clone(&slot.model.provider), Arc::clone(&slot.provider))
        })
        .collect()
}

async fn provider_usage_reply(slots: Vec<Arc<ArcSwap<ModelSlot>>>, slug: String) -> UiReply {
    let live = live_providers(slots.iter().map(|slot| &**slot));
    let provider = resolve_provider_for_slug(&live, &slug).await?;
    fetch_provider_usage(provider.as_ref(), &slug).await
}

/// One provider's quota for the `/usage` modal, resolving the provider through
/// [`resolve_provider_for_slug`].
async fn provider_quota_for_slug(
    live: &[(Arc<str>, Arc<dyn Provider>)],
    slug: &str,
) -> UsageFetchState {
    let provider = match resolve_provider_for_slug(live, slug).await {
        Ok(provider) => provider,
        Err(message) => return UsageFetchState::Error(message),
    };
    match provider.fetch_usage().await {
        Ok(Some(usage)) => UsageFetchState::Ready(usage),
        Ok(None) => UsageFetchState::Unsupported,
        Err(e) => UsageFetchState::Error(e.user_message()),
    }
}

impl Runtime {
    fn as_native(&self) -> Option<&SessionRuntime> {
        match self {
            Self::Native(rt) => Some(rt),
            Self::External(_) => None,
        }
    }

    fn as_native_mut(&mut self) -> Option<&mut SessionRuntime> {
        match self {
            Self::Native(rt) => Some(rt),
            Self::External(_) => None,
        }
    }

    fn native(&self) -> &SessionRuntime {
        self.as_native().expect("native tab index")
    }

    fn native_mut(&mut self) -> &mut SessionRuntime {
        self.as_native_mut().expect("native tab index")
    }
}

impl Tabs {
    fn native_tab(&self) -> &SessionRuntime {
        self.entries[self.last_native].native()
    }

    pub(crate) fn last_native_tab(&self) -> Option<&SessionRuntime> {
        self.entries.get(self.last_native)?.as_native()
    }

    fn native_tabs(&self) -> impl Iterator<Item = &SessionRuntime> {
        self.entries.iter().filter_map(Runtime::as_native)
    }

    fn native_tabs_mut(&mut self) -> impl Iterator<Item = &mut SessionRuntime> {
        self.entries.iter_mut().filter_map(Runtime::as_native_mut)
    }

    fn abandon_native_typeahead(&mut self) {
        if let Some(rt) = self
            .entries
            .get_mut(self.last_native)
            .and_then(Runtime::as_native_mut)
        {
            rt.app.abandon_typeahead();
        }
    }

    pub(crate) fn focus_index(&mut self, index: usize) {
        match self.entries[index] {
            Runtime::External(_) => {
                self.abandon_native_typeahead();
                self.focus_tab(index);
            }
            Runtime::Native(_) => self.select_native(index),
        }
    }

    pub(crate) fn focus_live(&mut self, id: MakiId) -> bool {
        let Some(index) = self.live_position(id) else {
            return false;
        };
        self.focus_index(index);
        if self.entries[index].app().can_reconnect() && !self.command_pending() {
            self.request(ExternalCommand::Reconnect(id));
        }
        true
    }

    pub(crate) fn plugin_unloaded(&mut self, plugin: &str) {
        for entry in &mut self.entries {
            let app = entry.app_mut();
            app.clear_plugin_marks(plugin);
            if app.is_cli() {
                app.input_box.revoke_writer(plugin);
                app.queue.revoke_writer(plugin);
            }
        }
    }

    pub(crate) fn handle_input_request(
        &mut self,
        req: InputRequest,
        area: Rect,
    ) -> (UiReply, Vec<Action>) {
        let blocked = matches!(req, InputRequest::Edit(_) | InputRequest::Submit(_))
            && self.focused()
            && self.focused_input().is_none();
        let area = if blocked { Rect::default() } else { area };
        self.focused_app().handle_input_request(req, area)
    }

    pub(crate) fn handle_exit(&mut self, index: usize, action: Action) {
        let removing = matches!(action, Action::RemoveSavedPermission(_));
        let blocked = self.blocks_reload(removing);
        let app = self.entries[index].app_mut();
        if blocked
            && (removing || matches!(app.exit_request, ExitRequest::Reload | ExitRequest::Pack(_)))
        {
            app.clear_exit_request();
            app.flash(RELOAD_DRAFTS.into());
            return;
        }
        if let Action::RemoveSavedPermission(entry) = action {
            let Some(rule) = app.remove_saved_permission(*entry) else {
                return;
            };
            // An "always" answer stores a session copy too. A reload would
            // hand that copy straight back to every tab that kept it.
            for tab in &mut self.entries {
                let app = tab.app_mut();
                if app.permissions.remove_session_rule(&rule) {
                    app.checkpoint_now();
                }
            }
        }
        self.entries[index].app_mut().notifications.on_manual_exit();
    }

    fn tick_apps(&mut self) -> Dirty {
        let focused = self.current_index();
        let running = self
            .native_tabs()
            .map(|rt| {
                if self.focus.is_some() {
                    usize::from(rt.app.is_working() || !rt.app.shell.active_ids().is_empty())
                } else {
                    rt.app.running_background_tasks().count()
                }
            })
            .sum::<usize>()
            + self.active_count();
        let mut dirty = Dirty::NO;
        for (i, tab) in self.entries.iter_mut().enumerate() {
            let app = tab.app_mut();
            app.background_elsewhere =
                running.saturating_sub(app.running_background_tasks().count());
            if i == focused {
                dirty |= app.tick();
            } else {
                app.tick_background();
            }
        }
        dirty
    }

    fn current_session_id(&self) -> MakiId {
        self.entries[self.current_index()].id()
    }

    fn native_position(&self, id: MakiId) -> Option<usize> {
        self.live_position(id)
            .filter(|&i| matches!(self.entries[i], Runtime::Native(_)))
    }

    /// No session means the focused tab. A session that is open in no tab
    /// has none, and the request should not land on some other tab instead.
    fn tab_of(&self, session: Option<MakiId>) -> Option<usize> {
        match session {
            None => (!self.focused()).then_some(self.last_native),
            Some(id) => self.native_position(id),
        }
    }

    /// A plugin holding the id of a tab that has since closed gets
    /// `session not live` back, so it knows to stop.
    fn resolve_session_index(&self, id: Option<&str>) -> Result<usize, String> {
        let session = id.map(parse_session_id).transpose()?;
        self.tab_of(session).ok_or_else(|| NOT_LIVE_ERR.into())
    }

    /// Reads a session no tab has open off the loop, without claiming it, so
    /// one another maki holds still answers.
    fn answer_from_disk<T: Send + 'static>(
        storage: &StateDir,
        id: MakiId,
        reply_tx: oneshot::Sender<Result<T, String>>,
        answer: impl FnOnce(AppSession) -> Result<T, String> + Send + 'static,
    ) {
        let storage = storage.clone();
        spawn_blocking(move || {
            let reply = AppSession::read_only(id, &storage)
                .map_err(|e| e.to_string())
                .and_then(answer);
            let _ = reply_tx.send(reply);
        });
    }

    fn export(
        &self,
        id: MakiId,
        storage: &StateDir,
        reply_tx: oneshot::Sender<Result<SessionExport, String>>,
    ) {
        if let Some(index) = self.live_position(id) {
            let _ = reply_tx.send(Ok(self.entries[index].app().export()));
        } else {
            Self::answer_from_disk(storage, id, reply_tx, |session| {
                Ok(SessionExport::stored(session))
            });
        }
    }

    fn read(&self, id: MakiId, storage: &StateDir, reply_tx: oneshot::Sender<UiReply>) {
        if let Some(index) = self.live_position(id) {
            let snapshot = self.entries[index].snapshot(index == self.current_index());
            let _ = reply_tx.send(Ok(json!(snapshot)));
        } else {
            Self::answer_from_disk(storage, id, reply_tx, |session| {
                serde_json::to_value(SessionSnapshot::stored(&session)).map_err(|e| e.to_string())
            });
        }
    }

    fn set_title(
        &mut self,
        id: MakiId,
        title: String,
        storage: &StateDir,
        writes: &TaskTracker,
        reply_tx: oneshot::Sender<UiReply>,
    ) {
        if let Some(index) = self.live_position(id) {
            let app = self.entries[index].app_mut();
            app.state.session_mut().set_title(title);
            let result = if app.is_cli() {
                app.state.claim.persist(&app.state.session)
            } else {
                Ok(())
            };
            let _ = reply_tx.send(result.map(|()| json!(true)).map_err(|e| e.to_string()));
            return;
        }
        let storage = storage.clone();
        writes.spawn_blocking(move || {
            let reply = AppSession::claim_and_load(id, &storage)
                .and_then(|(mut session, claim)| {
                    session.set_title(title);
                    claim.persist(&session)
                })
                .map(|()| json!(true))
                .map_err(|e| e.to_string());
            let _ = reply_tx.send(reply);
        });
    }

    fn live_entries(&self) -> impl Iterator<Item = serde_json::Value> {
        let current = self.current_index();
        self.entries
            .iter()
            .enumerate()
            .map(move |(i, rt)| live_entry(rt.app(), i == current))
    }

    fn can_remove_native(&self, index: usize) -> bool {
        index != self.last_native || self.current_id().is_some()
    }

    fn remove_runtime(&mut self, index: usize) -> SessionRuntime {
        debug_assert!(self.can_remove_native(index));
        let Runtime::Native(rt) = self.remove_tab(index) else {
            unreachable!("removing native session")
        };
        *rt
    }

    /// When switching between native sessions, keys held behind a key
    /// handler were typed at the keyboard, so they follow it to the new tab
    /// rather than replay into the one left behind. They keep waiting there:
    /// the handler that switched is usually not done, and its `KeybindDone`
    /// goes to the focused tab.
    fn select_native(&mut self, idx: usize) {
        self.focus_native();
        if idx == self.last_native {
            return;
        }
        let left = mem::replace(&mut self.last_native, idx);
        if let Ok([Runtime::Native(from), Runtime::Native(to)]) =
            self.entries.get_disjoint_mut([left, idx])
        {
            from.app.hand_typeahead_to(&mut to.app);
        }
    }

    fn push_runtime(&mut self, rt: SessionRuntime) -> usize {
        if self.last_native_tab().is_none() {
            self.last_native = self.entries.len();
        }
        self.entries.push(Runtime::Native(Box::new(rt)));
        self.entries.len() - 1
    }
}

pub(crate) struct EventLoop<'t> {
    terminal: &'t mut Tui,
    tabs: Tabs,
    state: UiState,
    ctx: SpawnCtx,
    slots: ModelSlots,
    input: InputReader,
    warn_rx: UnboundedReceiver<String>,
    warn_tx: UnboundedSender<String>,
    models_fetched: Arc<Notify>,
    ui_action_rx: UnboundedReceiver<UiAction>,
    ui_waker: UiWaker,
    /// Picks and sessions waiting for a slot [`ModelSlots`] is building.
    waiting: SlotWaiters,
    _model_fetch_task: AbortOnDropHandle<()>,
    allow_external: bool,
}

pub(crate) struct UiDriver {
    pub terminal: Tui,
    pub input: InputReader,
    pub state: UiState,
    pub guard: terminal::TerminalGuard,
}

impl UiDriver {
    pub(crate) async fn new(max_log_bytes: u64, ui: &UiConfig) -> Result<Self> {
        let (guard, terminal) = terminal::TerminalGuard::init(max_log_bytes)?;
        crate::color_compat::init();
        appearance::init(ui.theme.as_ref());
        terminal::detect_ctrl_h();
        let mut state = UiState {
            notifier: terminal::TerminalNotifier::new(ui.notifications).await,
            program_status: ui.program_status.then(ProgramStatusReporter::new),
            ..UiState::default()
        };
        // Apply the config theme before the warmup thread spawns, or warmup
        // could bake the syntax palette from the old theme. It is not
        // persisted, so the user's saved pick survives.
        if let Some(ref pair) = ui.theme {
            let background = appearance::background();
            if pair.follows_background() && background.is_none() {
                state.theme_warnings.push(RESTART_FOR_BACKGROUND.to_owned());
            }
            let name = pair.name(background == Some(Background::Light));
            match crate::theme::load_by_name(name) {
                Ok(theme) => crate::theme::set(theme),
                Err(e) => state.theme_warnings.push(format!("config ui.theme: {e}")),
            }
        }
        HIGHLIGHT_WARMUP.call_once(|| maki_highlight::pool::spawn(crate::highlight::warmup));

        let input = InputReader::new().context("watch terminal input")?;
        Ok(Self {
            terminal,
            input,
            state,
            guard,
        })
    }
}

pub(crate) type Catalogs = Option<(Vec<Descriptor>, Vec<String>)>;

#[derive(Default)]
pub(crate) struct UiState {
    catalogs: Option<AbortOnDropHandle<Catalogs>>,
    /// Whether the cwd was gone last frame, so the flash shows once per loss.
    cwd_lost: bool,
    /// One package command at a time. The work runs as its own task, so a
    /// second `/packupdate` would otherwise race the first over the same clones
    /// and locks.
    pack: Option<JoinHandle<PackPreparation>>,
    /// The stored session a focus is reading. One at a time, and none while
    /// an earlier one waits for its slot, with later requests in
    /// `queued_focus`, so they land in the order they were made, as they did
    /// when each one read inline.
    opening: Option<AbortOnDropHandle<Box<OpenedSession>>>,
    queued_focus: VecDeque<(MakiId, oneshot::Sender<UiReply>)>,
    /// Writes to sessions no tab has open, which shutdown waits for like it
    /// waits for the storage writer.
    pub stored_writes: TaskTracker,
    /// The `(session, task)` pair whose transcript was on screen last frame.
    last_focus: Option<(MakiId, Arc<str>)>,
    last_mode: Option<InputMode>,
    pub(crate) theme_warnings: Vec<String>,
    notifier: Option<terminal::TerminalNotifier>,
    program_status: Option<ProgramStatusReporter>,
    focus: Focus,
    last_paint: Option<Instant>,
}

impl UiState {
    pub(crate) fn refresh_catalogs(&mut self, host: &EventHandle) -> bool {
        if self.catalogs.is_some() {
            return false;
        }
        let host = host.clone();
        self.catalogs = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            host.refresh_model_catalogs().await.ok()
        })));
        true
    }

    pub(crate) async fn refreshed_catalogs(&mut self) -> Catalogs {
        answered(&mut self.catalogs).await.flatten()
    }

    fn emit_notifications(&mut self, tabs: &mut Tabs) {
        let Some(notifier) = &self.notifier else {
            return;
        };
        let mut selected = None;
        for entry in &mut tabs.entries {
            let app = entry.app_mut();
            let candidate = app.notifications.reconcile(&SessionStatus::of(app));
            selected = select_notification(selected, candidate);
        }
        if let Some(notification) = selected.filter(|n| self.focus.allows(n))
            && let Err(error) = notifier.notify(&notification.message(), notification.reason())
        {
            warn!(notifier = ?notifier.notifier(), %error, "terminal notifications disabled after write failure");
            self.notifier = None;
        }
    }

    pub(crate) fn clear_program_status(&mut self) {
        if let Some(reporter) = &mut self.program_status
            && let Err(error) = reporter.clear()
        {
            warn!(%error, "failed to clear program status");
        }
    }

    fn emit_program_status(&mut self, tabs: &Tabs) {
        let Some(reporter) = &mut self.program_status else {
            return;
        };
        let candidates = tabs.entries.iter().enumerate().map(|(index, entry)| {
            let app = entry.app();
            let (state, msg) = match &app.last_status {
                SessionStatus::NeedsInput(attention) => (
                    ProgramState::Blocked(blocked_kind(attention)),
                    Some(attention.message()),
                ),
                SessionStatus::Working => (ProgramState::Working, None),
                SessionStatus::Idle => (
                    app.notifications.outcome.unwrap_or(ProgramState::Idle),
                    None,
                ),
            };
            (
                state,
                index == tabs.current_index(),
                (app.state.session.title.as_str(), msg),
            )
        });
        let Some((state, (title, msg))) = select_program_status(candidates) else {
            return;
        };
        if let Err(error) = reporter.report(state, title, msg.as_deref()) {
            warn!(%error, "program status reporting disabled after write failure");
            self.program_status = None;
        }
    }

    pub(crate) async fn finish_writes(&self) -> Result<()> {
        self.stored_writes.close();
        timeout(STORAGE_DRAIN_TIMEOUT, self.stored_writes.wait())
            .await
            .wrap_err("Timed out saving session changes")
    }

    /// Drained input and input that woke the loop both bypass the frame budget.
    pub(crate) fn input(&mut self, event: Event) -> Option<Event> {
        self.last_paint = None;
        match event {
            Event::FocusGained => self.focus.report(Focus::Focused),
            Event::FocusLost => self.focus.report(Focus::Unfocused),
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.focus.note_input();
                let key = if terminal::ctrl_h_is_backspace() {
                    normalize_key(key)
                } else {
                    key
                };
                return Some(Event::Key(Key::from_event(key).map_or(key, KeyEvent::from)));
            }
            Event::Key(_) => {}
            Event::Paste(_) | Event::Mouse(_) => {
                self.focus.note_input();
                return Some(event);
            }
            Event::Resize(..) => {
                terminal_image::invalidate_if_font_changed();
                return Some(event);
            }
        }
        None
    }

    pub(crate) fn paint_in(&self) -> Duration {
        self.last_paint.map_or(Duration::ZERO, |at| {
            FRAME_BUDGET.saturating_sub(at.elapsed())
        })
    }

    pub(crate) fn painted(&mut self) {
        self.last_paint = Some(Instant::now());
    }

    fn load(
        &mut self,
        id: MakiId,
        from: MakiId,
        storage: StateDir,
        reply_tx: oneshot::Sender<UiReply>,
    ) {
        let focus = PendingFocus { reply_tx, from };
        self.opening = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            // A session another maki owns is refused here, where it costs a
            // flash, rather than at the first write, after a whole conversation.
            let opened = BrowserSession::load(id, storage)
                .await
                .map_err(|e| format!("Failed to load session: {e}"));
            Box::new(OpenedSession(focus, opened))
        })));
    }

    fn ready_focus(&mut self) -> Option<(MakiId, oneshot::Sender<UiReply>)> {
        if self.opening.is_some() {
            return None;
        }
        self.queued_focus.pop_front()
    }

    pub(crate) async fn activity(&mut self, tabs: &mut Tabs) -> Wake {
        tokio::select! {
            biased;
            catalogs = answered(&mut self.catalogs) => Wake::Catalogs(catalogs.flatten()),
            preparation = pack_done(&mut self.pack) => Wake::Pack(Box::new(preparation)),
            answer = answered(&mut self.opening) => Wake::Opened(answer),
            wake = session_wake(&mut tabs.entries) => wake,
        }
    }

    fn announce_sessions(&mut self, tabs: &mut Tabs) {
        let focused = tabs.current_index();
        for entry in &mut tabs.entries {
            entry.app_mut().emit_model_change();
        }
        let app = tabs.focused_app();
        if self.announce(
            &app.lua_event_handle,
            (app.state.session.id, app.active_task_id()),
        ) {
            app.announce_input();
        }
        app.announce_mode(self.last_mode.get_or_insert(InputMode::Insert));
        for (index, entry) in tabs.entries.iter_mut().enumerate() {
            let app = entry.app_mut();
            let focused = index == focused;
            let status = SessionStatus::of(app);
            if status != app.last_status {
                app.last_status = status;
                app.fire_session_event(HostEvent::SessionStatusChanged {
                    title: &app.state.session.title,
                    status: app.last_status.as_str(),
                    attention: app.last_status.attention().map(Attention::message),
                    focused,
                });
            }
            if app.state.session.title != app.last_title {
                app.last_title.clone_from(&app.state.session.title);
                app.fire_session_event(HostEvent::SessionTitleChanged {
                    title: &app.last_title,
                    focused,
                });
            }
        }
    }

    /// One diff per frame covers the session picker, the chat cycling keys
    /// and `maki.task.focus`, so none of them has to remember to fire an
    /// event. A session switch is a task switch too, so `TaskFocusChanged`
    /// always follows `SessionFocusChanged`.
    fn announce(&mut self, eh: &EventHandle, current: (MakiId, Arc<str>)) -> bool {
        if self.last_focus.as_ref() == Some(&current) {
            return false;
        }
        let previous_session = self.last_focus.replace(current.clone()).map(|(id, _)| id);
        let (session_id, task_id) = current;
        let switched = previous_session.is_some() && previous_session != Some(session_id);
        if previous_session != Some(session_id) {
            eh.fire(
                Some(&session_id),
                HostEvent::SessionFocusChanged {
                    previous_session_id: previous_session.map(|id| id.to_string()),
                },
            );
        }
        eh.fire(
            Some(&session_id),
            HostEvent::TaskFocusChanged { id: &task_id },
        );
        switched
    }
}

/// A focus that reads a stored session.
pub(crate) struct PendingFocus {
    pub(crate) reply_tx: oneshot::Sender<UiReply>,
    /// The tab focused when it was asked, the only one it may take over.
    from: MakiId,
}

/// A stored session a focus read off the loop, for the loop to bring up once
/// it has a slot for its model.
pub(crate) struct OpenedSession(PendingFocus, Result<BrowserSession, String>);

/// A model picked for the tab focused at the time.
struct Pick {
    /// The tab's slot cell, which stays the same when `/new` gives the tab
    /// another session while the build is out.
    tab: Weak<ArcSwap<ModelSlot>>,
    origin: PickOrigin,
}

/// Who hears how a pick went.
enum PickOrigin {
    /// The model picker or a login, which flash a failure.
    Picker,
    /// `maki.model.set`, whose thinking, fast and context window go on top of
    /// the new model before it answers.
    Lua {
        thinking: Option<String>,
        fast: Option<bool>,
        context_window: Option<Option<u32>>,
        reply_tx: oneshot::Sender<UiReply>,
    },
}

/// A session `maki.session.new` opens in a tab, which answers with its id.
struct CreatedSession {
    open: OpenSession,
    prompt: Option<String>,
    focus: bool,
    reply_tx: oneshot::Sender<UiReply>,
}

/// What a slot is wanted for.
enum Wanted {
    Pick(Pick),
    FromExternal(MakiId, Option<oneshot::Sender<UiReply>>),
    Open(PendingFocus, OpenSession),
    Create(CreatedSession),
}

struct Waiter {
    spec: String,
    built: Option<Built>,
    wanted: Wanted,
}

/// Everything waiting for a slot, in the order it asked. A session comes up
/// as soon as its slot is there. A pick also waits for the picks made before
/// it, so they apply in order and the last one wins.
#[derive(Default)]
struct SlotWaiters(VecDeque<Waiter>);

impl SlotWaiters {
    fn push(&mut self, slots: &mut ModelSlots, spec: String, wanted: Wanted) {
        let built = slots.get(&spec).map(Ok);
        if built.is_none() {
            slots.request(&spec);
        }
        self.0.push_back(Waiter {
            spec,
            built,
            wanted,
        });
    }

    fn landed(&mut self, spec: &str, built: &Built) {
        for waiter in self.0.iter_mut().filter(|waiter| waiter.spec == spec) {
            waiter.built.get_or_insert_with(|| built.clone());
        }
    }

    /// After an invalidate nothing a waiter holds is current, so each asks
    /// again.
    fn restart(&mut self, slots: &mut ModelSlots) {
        for waiter in &mut self.0 {
            waiter.built = None;
            slots.request(&waiter.spec);
        }
    }

    fn take_ready(&mut self) -> Vec<(Waiter, Built)> {
        let mut ready = Vec::new();
        let mut pick_ahead = false;
        for mut waiter in mem::take(&mut self.0) {
            let is_pick = matches!(waiter.wanted, Wanted::Pick(_));
            match waiter.built.take_if(|_| !(is_pick && pick_ahead)) {
                Some(built) => ready.push((waiter, built)),
                None => {
                    pick_ahead |= is_pick;
                    self.0.push_back(waiter);
                }
            }
        }
        ready
    }

    /// The spec `tab` ends up on once its picks have settled: the last one
    /// made for it.
    fn pending_pick(&self, tab: &Arc<ArcSwap<ModelSlot>>) -> Option<&str> {
        let tab = Arc::downgrade(tab);
        self.0
            .iter()
            .rfind(|waiter| matches!(&waiter.wanted, Wanted::Pick(pick) if Weak::ptr_eq(&pick.tab, &tab)))
            .map(|waiter| waiter.spec.as_str())
    }

    fn opens_a_session(&self) -> bool {
        self.0
            .iter()
            .any(|waiter| matches!(waiter.wanted, Wanted::Open(..)))
    }

    fn switching_from(&self, id: MakiId) -> bool {
        self.0.iter().any(
            |waiter| matches!(&waiter.wanted, Wanted::FromExternal(source, _) if *source == id),
        )
    }
}

pub(crate) enum Wake {
    Agent(usize, Box<maki_agent::Envelope>),
    Shell(usize, ShellEvent),
    Warn(String),
    Pack(Box<PackPreparation>),
    ModelsDiscovered,
    Catalogs(Catalogs),
    SlotBuilt(Landed),
    Opened(Option<Box<OpenedSession>>),
    Progress(Result<bool>),
    Input(Option<Event>),
    Action(UiAction),
    Repaint,
}

impl Wake {
    pub(crate) async fn next(
        input: &mut InputReader,
        actions: &mut UnboundedReceiver<UiAction>,
        windows: &UiWaker,
    ) -> Self {
        tokio::select! {
            biased;
            event = input.next() => Self::Input(event),
            action = next_or_pending(actions) => Self::Action(action),
            () = windows.woken() => Self::Repaint,
            () = decor_worker::wakes().woken() => Self::Repaint,
        }
    }
}

/// A value from the channel, or never, once it is closed: a closed channel
/// is not an event.
/// Outside tokio's coop budget: it would report an empty queue after 128
/// envelopes in one poll and end the drain at half of [`DRAIN_BUDGET`].
async fn next_or_pending<T>(rx: &mut UnboundedReceiver<T>) -> T {
    match unconstrained(rx.recv()).await {
        Some(value) => value,
        None => pending().await,
    }
}

/// The running package command's answer, or never, when none is running.
///
/// The handle is only cleared once it has answered, so a `select!` that drops
/// this future for another wake leaves the task in place. A panic still
/// answers, or every later package command would report "already running"
/// until the next `/reload`.
async fn pack_done(pack: &mut Option<JoinHandle<PackPreparation>>) -> PackPreparation {
    let Some(task) = pack else {
        return pending().await;
    };
    let preparation = task
        .await
        .unwrap_or_else(|_| PackPreparation::failed(PACK_PANIC_ERR.to_owned()));
    *pack = None;
    preparation
}

/// What a task answered, `None` when it panicked, or never, when none is
/// running. Cleared only once it answered, like [`pack_done`].
async fn answered<T>(task: &mut Option<AbortOnDropHandle<T>>) -> Option<T> {
    let Some(handle) = task else {
        return pending().await;
    };
    let answer = handle.await.ok();
    *task = None;
    answer
}

/// Poll every live tab in display order. No tab index survives the next dispatch.
async fn session_wake(sessions: &mut [Runtime]) -> Wake {
    let mut waits: Vec<LocalBoxFuture<'_, Wake>> = Vec::with_capacity(sessions.len() * 2);
    for (i, rt) in sessions.iter_mut().enumerate() {
        let shell = match rt {
            Runtime::External(rt) => {
                let (app, restores) = (&mut rt.app, &mut rt.restores);
                waits.push(Box::pin(async move {
                    tokio::select! {
                        result = app.next_progress() => Wake::Progress(result),
                        envelope = next_or_pending(restores) => {
                            app.update(Msg::Agent(Box::new(envelope)));
                            Wake::Repaint
                        }
                    }
                }));
                &mut rt.shell
            }
            Runtime::Native(rt) => {
                let agent_rx = &mut rt.handles.agent_rx;
                waits.push(Box::pin(async move {
                    Wake::Agent(i, Box::new(next_or_pending(agent_rx).await))
                }));
                &mut rt.shell
            }
        };
        waits.push(Box::pin(async move {
            Wake::Shell(i, next_or_pending(&mut shell.rx).await)
        }));
    }
    if waits.is_empty() {
        return pending().await;
    }
    select_all(waits).await.0
}

struct BackgroundModels {
    available: Arc<ArcSwapOption<ModelList>>,
    warn_rx: UnboundedReceiver<String>,
    warn_tx: UnboundedSender<String>,
    models_fetched: Arc<Notify>,
    task: AbortOnDropHandle<()>,
}

/// The one way discovery starts, so startup and `/models refresh` cannot drift
/// apart. It only reports that it finished and leaves rebuilding to the UI
/// thread, over a `Notify` so the loop wakes on it instead of noticing at the
/// next tick. It keeps one permit, which collapses overlapping fetches into a
/// single rebuild.
fn fetch_models(
    available: Arc<ArcSwapOption<ModelList>>,
    policy: Arc<ModelPolicy>,
    warn_tx: UnboundedSender<String>,
    models_fetched: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        fetch_all_models_cached(&policy, |list, warning| {
            if let Some(warning) = warning {
                let _ = warn_tx.send(warning);
            }
            available.store(Some(Arc::new(list)));
        })
        .await;
        models_fetched.notify_one();
    })
}

fn spawn_model_fetch(policy: Arc<ModelPolicy>) -> BackgroundModels {
    let available: Arc<ArcSwapOption<ModelList>> = Arc::new(ArcSwapOption::empty());
    let (warn_tx, warn_rx) = unbounded_channel::<String>();
    let models_fetched = Arc::new(Notify::new());
    let task = AbortOnDropHandle::new(fetch_models(
        Arc::clone(&available),
        policy,
        warn_tx.clone(),
        Arc::clone(&models_fetched),
    ));
    BackgroundModels {
        available,
        warn_rx,
        warn_tx,
        models_fetched,
        task,
    }
}

pub(crate) struct Ui<'a> {
    pub services: &'a AppServices,
    pub config: &'a AgentConfig,
    pub tabs: &'a mut Tabs,
    pub state: &'a mut UiState,
    pub input: &'a mut InputReader,
    pub terminal: &'a mut Tui,
}

impl Ui<'_> {
    /// One diff per frame covers every path that finishes, cancels or errors a
    /// chat, so none of them has to remember to fire an event.
    fn emit_task_changes(&mut self) {
        let handle = &self.services.lua_event_handle;
        for rt in self.tabs.native_tabs_mut() {
            let session_id = rt.app.state.session.id;
            rt.last_tasks
                .diff(session_id, rt.app.task_states(), |task| {
                    handle.fire(
                        Some(&session_id),
                        HostEvent::TaskStatusChanged {
                            id: task.id,
                            name: task.name,
                            status: task.status.into(),
                            plugin: task.plugin.map(|plugin| &**plugin),
                        },
                    );
                });
        }
    }

    /// One `getcwd` a frame, so a deleted directory is reported before it
    /// surfaces as an unrelated "no such file". The frame that flashes owes a
    /// paint, or an idle loop lets it expire unseen.
    fn watch_cwd(&mut self) -> Dirty {
        let lost = env::current_dir().is_err();
        if lost == self.state.cwd_lost {
            return Dirty::NO;
        }
        self.state.cwd_lost = lost;
        if !lost {
            return Dirty::NO;
        }
        self.tabs.focused_app().flash(CWD_GONE_FLASH.into());
        Dirty::YES
    }

    async fn prepare_delete(&mut self, id: &str) -> Result<(MakiId, Option<SessionClaim>), String> {
        let id = parse_session_id(id)?;
        let claim = self.tabs.release_for_delete(id).await?;
        let Some(i) = self.tabs.native_position(id) else {
            return Ok((id, claim));
        };
        if !self.tabs.can_remove_native(i) {
            return Err(DELETE_FOCUSED_ERR.into());
        }
        let rt = self.tabs.entries[i].native();
        if self.tabs.native_tabs().count() == 1
            && (self.state.pack.is_some()
                || rt.app.notifications.waiting_for_drain()
                || !rt.app.can_close_native())
        {
            return Err(
                "Finish pending work and clear drafts before deleting the last native session"
                    .into(),
            );
        }
        let rt = self.tabs.remove_runtime(i);
        self.services
            .lua_event_handle
            .end_session(rt.id(), SessionEndReason::Delete);
        rt.handles.cancel_all();
        Ok((id, Some(rt.app.state.claim.clone())))
    }

    async fn session_request(
        &mut self,
        req: SessionRequest,
        reply_tx: oneshot::Sender<UiReply>,
    ) -> Option<UiAction> {
        match req {
            SessionRequest::List => list_sessions(self.services.storage.clone(), reply_tx),
            // Deletes run on the storage writer thread after any queued
            // flushes, so the loop never blocks on disk and a queued save
            // cannot resurrect the files.
            SessionRequest::Delete { id } => {
                let (id, claim) = match self.prepare_delete(&id).await {
                    Ok(target) => target,
                    Err(error) => {
                        let _ = reply_tx.send(Err(error));
                        return None;
                    }
                };
                let pending = self.state.stored_writes.token();
                self.services.storage_writer.delete(id, claim, move |res| {
                    let _pending = pending;
                    let _ = reply_tx.send(res.map(|()| json!(true)).map_err(|err| err.to_string()));
                });
            }
            SessionRequest::Live => {
                let list: Vec<_> = self.tabs.live_entries().collect();
                let _ = reply_tx.send(Ok(json!(list)));
            }
            SessionRequest::Current => {
                let _ = reply_tx.send(Ok(json!(self.tabs.current_session_id())));
            }
            // A stored session is read from disk, off the loop like `List`.
            SessionRequest::Read { id } => match id.as_deref().map(parse_session_id).transpose() {
                Ok(id) => self.tabs.read(
                    id.unwrap_or_else(|| self.tabs.current_session_id()),
                    &self.services.storage,
                    reply_tx,
                ),
                Err(error) => {
                    let _ = reply_tx.send(Err(error));
                }
            },
            SessionRequest::SetTitle { id, title } => {
                let title = normalize_title(&title);
                match parse_session_id(&id) {
                    Ok(id) => self.tabs.set_title(
                        id,
                        title,
                        &self.services.storage,
                        &self.state.stored_writes,
                        reply_tx,
                    ),
                    Err(error) => {
                        let _ = reply_tx.send(Err(error));
                    }
                }
            }
            other => {
                return Some(UiAction::Session {
                    req: other,
                    reply_tx,
                });
            }
        }
        None
    }
}

pub(crate) trait Workspace {
    fn ui(&mut self) -> Ui<'_>;
    async fn wake(&mut self) -> Wake;
    async fn command(&mut self, command: &mut ExternalCommand) -> Result<()>;
    fn backend_action(&mut self, index: usize, action: Action);
    fn backend_wake(&mut self, event: Wake) -> Result<bool>;
    fn update_catalog(&mut self, agents: Vec<Descriptor>);
    async fn open_external(&mut self, open: OpenSession) -> Result<()>;
    fn open_native(&mut self, focus: PendingFocus, open: OpenSession) -> bool;

    fn tabs(&mut self) -> &mut Tabs {
        self.ui().tabs
    }

    fn building_session(&self) -> bool {
        false
    }

    /// Keep focus requests in order across both disk reads and model builds.
    fn next_focus(&mut self) {
        while !self.building_session() {
            let ui = self.ui();
            let Some((id, reply)) = ui.state.ready_focus() else {
                break;
            };
            if ui.tabs.focus_live(id) {
                let _ = reply.send(Ok(json!(true)));
            } else {
                ui.state.load(
                    id,
                    ui.tabs.current_session_id(),
                    ui.services.storage.clone(),
                    reply,
                );
            }
        }
    }

    fn dispatch_ui(&mut self, index: usize, actions: Vec<Action>) {
        for action in actions {
            let mut ui = self.ui();
            match action {
                Action::ShellCommand {
                    id,
                    command,
                    visible,
                } => {
                    let rt = &mut ui.tabs.entries[index];
                    let tx = match rt {
                        Runtime::Native(rt) => rt.shell.tx.clone(),
                        Runtime::External(rt) => rt.shell.tx.clone(),
                    };
                    let cancel = rt.app_mut().shell.cancel_token();
                    spawn_shell(command, id, visible, tx, cancel, ui.config.clone());
                }
                Action::PreparePack(command) => ui.start_pack(index, command),
                Action::ChangeDirectory(path) => {
                    ui.tabs.request(ExternalCommand::ChangeDirectory(path))
                }
                Action::OpenEditor(path) => {
                    ui.open_editor(index, &path);
                }
                Action::EditInputInEditor | Action::Suspend | Action::OpenUrl(_) => {
                    ui.terminal_action(index, action);
                }
                _ => {
                    if let Some(action) = ui.tabs.tab_action(index, action) {
                        self.backend_action(index, action);
                    }
                }
            }
        }
    }

    async fn dispatch_wake(&mut self, event: Wake) -> Result<bool> {
        match event {
            Wake::Catalogs(result) => {
                let warnings = result.map(|(agents, warnings)| {
                    self.update_catalog(agents);
                    warnings
                });
                for tab in &mut self.tabs().entries {
                    tab.app_mut()
                        .model_picker
                        .finish_refresh(warnings.as_deref());
                }
            }
            Wake::Input(Some(event)) => {
                let mut ui = self.ui();
                let index = ui.tabs.current_index();
                let actions = ui.handle_input(event);
                self.dispatch_ui(index, actions);
            }
            Wake::Pack(preparation) => {
                // A package change reloads the whole host. Review it in the tab visible now.
                let tabs = self.tabs();
                let index = tabs.current_index();
                let actions = tabs.focused_app().handle_pack_preparation(*preparation);
                self.dispatch_ui(index, actions);
            }
            Wake::Action(action) => {
                if let Some(action) = self
                    .local_action(action)
                    .await
                    .and_then(|action| self.tabs().route_action(action))
                {
                    return self.backend_wake(Wake::Action(action));
                }
            }
            Wake::Opened(answer) => {
                match answer.map(|answer| *answer) {
                    Some(OpenedSession(focus, Ok(BrowserSession::External(open)))) => {
                        self.tabs().abandon_native_typeahead();
                        let reply = self
                            .open_external(open)
                            .await
                            .map(|()| json!(true))
                            .map_err(|err| err.to_string());
                        let _ = focus.reply_tx.send(reply);
                    }
                    Some(OpenedSession(focus, Ok(BrowserSession::Native(open)))) => {
                        return Ok(self.open_native(focus, open));
                    }
                    Some(OpenedSession(focus, Err(error))) => {
                        let _ = focus.reply_tx.send(Err(error));
                    }
                    None => {}
                }
                self.next_focus();
            }
            Wake::Shell(i, event) => self.tabs().entries[i].app_mut().handle_shell_event(event),
            Wake::Progress(progress) => return Ok(!self.tabs().should_exit(progress)?),
            Wake::Repaint => {}
            other => return self.backend_wake(other),
        }
        Ok(true)
    }

    fn submit_text(&mut self, idx: usize, text: String) -> UiReply {
        let msg = QueuedMessage {
            text,
            images: Vec::new(),
        };
        match self.tabs().entries[idx].native_mut().app.submit_prompt(msg) {
            SubmitOutcome::Started(actions) => {
                self.dispatch_ui(idx, actions);
                Ok(json!("started"))
            }
            SubmitOutcome::Queued => Ok(json!("queued")),
            SubmitOutcome::Rejected(e) => Err(e.into()),
        }
    }

    fn tick_ui(&mut self) -> Dirty {
        let dirty = self.tabs().tick_apps();
        for index in 0..self.tabs().entries.len() {
            let actions = mem::take(&mut self.tabs().entries[index].app_mut().pending_actions);
            if !actions.is_empty() {
                self.dispatch_ui(index, actions);
            }
        }
        self.replay_typeahead();
        dirty
    }

    /// Replay through the next action, dispatch it, then check who has focus
    /// again. A model change or fork can move the keyboard to another session.
    fn replay_typeahead(&mut self) {
        loop {
            let tabs = self.tabs();
            let index = tabs.current_index();
            if tabs.command_pending() || tabs.picking_tab() {
                return;
            }
            let app = tabs.entries[index].app_mut();
            if app.exit_request != ExitRequest::None {
                return;
            }
            let actions = app.replay_typeahead();
            if actions.is_empty() {
                return;
            }
            self.dispatch_ui(index, actions);
        }
    }

    /// Reply before dispatch, as an action can suspend the UI or open an editor.
    async fn local_action(&mut self, action: UiAction) -> Option<UiAction> {
        let mut ui = self.ui();
        let index = ui.tabs.current_index();
        match action {
            UiAction::Flash(msg) => ui.tabs.focused_app().flash(msg),
            UiAction::Task { req, reply_tx } => {
                let app = ui.tabs.focused_app();
                let reply = match req {
                    TaskRequest::List => Ok(json!(app.tasks())),
                    TaskRequest::Focus { id } => app.focus_task(&id).map(|()| json!(true)),
                    TaskRequest::Remove { id } => app.remove_task(&id).map(|()| json!(true)),
                    TaskRequest::Stop { id, session } => {
                        app.stop_task_in_session(&id, &session).map(|action| {
                            self.dispatch_ui(index, vec![action]);
                            json!(true)
                        })
                    }
                };
                let _ = reply_tx.send(reply);
            }
            UiAction::ChatItem { session, item } => {
                if let Some(index) = ui.tabs.live_position(session) {
                    ui.tabs.entries[index].app_mut().handle_chat_item(&item);
                }
            }
            UiAction::ExportSession { id, reply_tx } => {
                ui.tabs.export(id, &ui.services.storage, reply_tx);
            }
            UiAction::Session {
                req: SessionRequest::Prompt { id, text, caller },
                reply_tx,
            } => {
                let target = match id {
                    None => Ok(index),
                    Some(id) => parse_session_id(&id).and_then(|id| {
                        ui.tabs
                            .live_position(id)
                            .ok_or_else(|| format!("{NOT_LIVE_ERR}: {id}"))
                    }),
                };
                let result = target.and_then(|idx| {
                    let app = self.tabs().entries[idx].app_mut();
                    if app.is_cli() {
                        app.prompt_cli(text, &caller)
                    } else {
                        app.check_plugin_handoff()?;
                        self.submit_text(idx, text)
                    }
                });
                let _ = reply_tx.send(result);
            }
            UiAction::Session {
                req: SessionRequest::Focus { id },
                reply_tx,
            } => match parse_session_id(&id) {
                Ok(id) => {
                    ui.state.queued_focus.push_back((id, reply_tx));
                    self.next_focus();
                }
                Err(e) => {
                    let _ = reply_tx.send(Err(e));
                }
            },
            UiAction::Session {
                req: SessionRequest::New { blank: true, .. },
                reply_tx,
            } if ui.tabs.focus.is_some() => {
                let result = self.command(&mut ExternalCommand::New).await;
                let _ = reply_tx.send(self.tabs().new_reply(result));
            }
            UiAction::Session { req, reply_tx } => {
                return ui.session_request(req, reply_tx).await;
            }
            UiAction::OpenEditor { path, reply_tx } => {
                let code = ui.open_editor(index, &path);
                let _ = reply_tx.send(code);
            }
            UiAction::SetWindowTitle(title) => {
                if let Err(error) = terminal::set_window_title(&title) {
                    warn!(%error, "failed to set window title");
                }
            }
            UiAction::OpenWin {
                session,
                buf,
                config,
                focus,
                event_tx,
                cmd_rx,
            } => {
                let tabs = ui.tabs;
                let Some(target) = session.map_or(Some(index), |id| tabs.live_position(id)) else {
                    debug!(?session, "open_win for a session open in no tab, closed");
                    let _ = event_tx.send(WinEvent::Close);
                    return None;
                };
                tabs.entries[target]
                    .app_mut()
                    .float_mgr
                    .open(buf, config, focus, event_tx, cmd_rx);
            }
            UiAction::Input { req, reply_tx } => {
                if !reply_tx.is_closed() {
                    let area = ui.terminal_area();
                    let (reply, actions) = ui.tabs.handle_input_request(req, area);
                    let _ = reply_tx.send(reply);
                    self.dispatch_ui(index, actions);
                }
            }
            UiAction::WinSaveView { reply_tx } => {
                let _ = reply_tx.send(ui.tabs.focused_app().win_view());
            }
            UiAction::WinRestView { scroll_top } => {
                ui.tabs.focused_app().scroll_to_row(scroll_top);
            }
            UiAction::Builtin {
                action,
                caller,
                reply_tx,
            } => {
                if reply_tx.is_closed() {
                    return None;
                }
                if ui.tabs.focused() {
                    let area = ui.terminal_area();
                    if ui.tabs.focused_input().is_none()
                        || !ui.tabs.entries[index].app().input_live(area)
                    {
                        let _ = reply_tx.send(false);
                        return None;
                    }
                }
                let (handled, actions) = ui.tabs.focused_app().run_action(action, Some(&caller));
                let _ = reply_tx.send(handled);
                self.dispatch_ui(index, actions);
            }
            UiAction::KeybindDone(ticket) => {
                let actions = ui.tabs.focused_app().keybind_done(ticket);
                self.dispatch_ui(index, actions);
                self.replay_typeahead();
            }
            UiAction::KeybindFallback(ticket) => {
                let actions = ui.tabs.focused_app().keybind_fallback(ticket);
                self.dispatch_ui(index, actions);
            }
            UiAction::PluginUnloaded(plugin) => ui.tabs.plugin_unloaded(&plugin),
            UiAction::RunCommand {
                cmdline,
                depth,
                caller,
                reply_tx,
            } => match ui.tabs.focused_app().run_cmdline(&cmdline, depth, &caller) {
                Ok(actions) => {
                    let _ = reply_tx.send(Ok(()));
                    self.dispatch_ui(index, actions);
                }
                Err(error) => {
                    warn!(cmdline, depth, %error, "run_command refused");
                    let _ = reply_tx.send(Err(error));
                }
            },
            other => return Some(other),
        };
        None
    }

    /// An event that is already pending, checked once. A zero timeout would
    /// still arm a timer and wait for its next tick. A `select!` rather than
    /// `now_or_never`, so the poll carries the loop's own waker: crossterm's
    /// reader thread keeps whatever waker it is first polled with.
    async fn pending_wake(&mut self) -> Option<Wake> {
        tokio::select! {
            biased;
            wake = self.wake() => Some(wake),
            () = ready(()) => None,
        }
    }

    fn start_woken_runs(&mut self) -> Dirty {
        let mut dirty = Dirty::NO;
        for index in 0..self.tabs().entries.len() {
            let Runtime::Native(rt) = &mut self.tabs().entries[index] else {
                continue;
            };
            if let Some(request) = rt.app.take_requested_compact() {
                rt.app.mark_compacting();
                rt.queue_compact(CompactTrigger::Requested(request));
                dirty = Dirty::YES;
            }
            let actions = rt.app.start_woken_run();
            dirty |= Dirty::from(!actions.is_empty());
            self.dispatch_ui(index, actions);
        }
        dirty
    }

    async fn drain_channels(&mut self) -> Result<Option<Dirty>> {
        let mut dirty = Dirty::NO;
        // Leftovers beyond the budget are picked up right after the next draw.
        for _ in 0..DRAIN_BUDGET {
            let tabs = self.tabs();
            if tabs.command_pending()
                || tabs
                    .focus
                    .is_some_and(|i| tabs.entries[i].app().exit_request != ExitRequest::None)
            {
                break;
            }
            match self.pending_wake().await {
                Some(wake) => {
                    if !self.dispatch_wake(wake).await? {
                        return Ok(None);
                    }
                    dirty = Dirty::YES;
                }
                None => break,
            }
        }

        dirty |= self.start_woken_runs();
        let mut ui = self.ui();
        ui.state.announce_sessions(ui.tabs);
        for rt in ui.tabs.native_tabs_mut() {
            rt.app.settle_stranded_parts();
        }
        ui.emit_task_changes();
        ui.state.emit_notifications(ui.tabs);
        ui.state.emit_program_status(ui.tabs);
        // An `exit_on_done` exit waits on `QueueDrained`; a dead agent loop
        // can never send it, so fail instead of hanging forever.
        if let Some(runtime) = ui.tabs.native_tabs().find(|rt| {
            rt.app.exit_request != ExitRequest::None
                && rt.app.notifications.waiting_for_drain()
                && rt.handles.is_finished()
                && rt.handles.agent_rx.is_empty()
        }) {
            return Err(eyre!(
                "agent for session {} stopped before queue drain",
                runtime.id()
            ));
        }
        Ok(Some(dirty))
    }

    async fn frame(&mut self, dirty: &mut Dirty) -> Result<Option<Cadence>> {
        *dirty |= self.ui().watch_cwd() | self.tick_ui();
        let Some(drained) = self.drain_channels().await? else {
            return Ok(None);
        };
        *dirty |= drained;
        if let Some(mut command) = self.tabs().requested() {
            let result = self.command(&mut command).await;
            let tabs = self.tabs();
            let result = tabs.finish_command(command, result);
            if tabs.entries.is_empty() || (!tabs.focused() && tabs.last_native_tab().is_none()) {
                result?;
                return Ok(None);
            }
            if let Err(err) = result {
                tabs.focused_app().flash(err.to_string());
            }
            if tabs.focused() {
                tabs.abandon_native_typeahead();
            }
            *dirty = Dirty::YES;
        }
        let ui = self.ui();
        if ui
            .tabs
            .focus
            .is_some_and(|i| ui.tabs.entries[i].app().exit_request != ExitRequest::None)
        {
            return Ok(None);
        }
        for rt in ui.tabs.native_tabs_mut() {
            rt.app.checkpoint();
            rt.handles.publish_chat_settings(&rt.app);
        }
        let paint_in = ui.state.paint_in();
        if paint_in.is_zero() && dirty.take() {
            present(ui.terminal, |frame| ui.tabs.draw(frame))?;
            ui.state.painted();
        }
        if let Some(i) = ui.tabs.entries.iter().position(|runtime| {
            runtime.as_native().is_some_and(|rt| {
                rt.app.exit_request != ExitRequest::None
                    && !rt.app.notifications.waiting_for_drain()
                    && !rt.app.awaits_background(Instant::now())
            })
        }) {
            // A result settling since the drain above clears its receipt and wakes
            // the session. Claim the wake before accepting the exit.
            if ui.tabs.entries[i].native().app.exits_on_done() {
                *dirty |= self.start_woken_runs();
            }
            let ui = self.ui();
            if ui.tabs.entries[i].native().app.exit_request != ExitRequest::None {
                ui.tabs.last_native = i;
                ui.state.emit_notifications(ui.tabs);
                return Ok(None);
            }
        }

        // A held frame sleeps until it may paint. An overdue animation
        // would otherwise ask for zero delay on every pass.
        Ok(Some(if *dirty == Dirty::YES {
            Cadence::clock(paint_in)
        } else {
            self.tabs().cadence()
        }))
    }
}

pub(crate) async fn drive(workspace: &mut impl Workspace) -> Result<()> {
    let mut dirty = Dirty::YES;
    while let Some(cadence) = workspace.frame(&mut dirty).await? {
        // Only waiting is cancellable. Dispatch can own a reply or be opening a session.
        match timeout(cadence.frame().unwrap_or(IDLE_POLL), workspace.wake()).await {
            Ok(event) => {
                if !workspace.dispatch_wake(event).await? {
                    break;
                }
                dirty = Dirty::YES;
            }
            Err(_) => dirty |= Dirty::from(cadence.moves()),
        }
    }
    Ok(())
}

impl Workspace for EventLoop<'_> {
    fn update_catalog(&mut self, agents: Vec<Descriptor>) {
        self.ctx
            .picker_memory
            .set_external(&agents, &self.ctx.model_policy, &self.ctx.permissions);
    }

    fn ui(&mut self) -> Ui<'_> {
        Ui {
            services: &self.ctx.services,
            config: &self.ctx.config,
            state: &mut self.state,
            tabs: &mut self.tabs,
            input: &mut self.input,
            terminal: self.terminal,
        }
    }

    fn building_session(&self) -> bool {
        self.waiting.opens_a_session()
    }

    fn backend_action(&mut self, index: usize, action: Action) {
        self.handle_action(index, action);
    }

    async fn command(&mut self, command: &mut ExternalCommand) -> Result<()> {
        if self.tabs.last_native_tab().is_none() && matches!(command, ExternalCommand::Native) {
            *command = ExternalCommand::Models;
        }
        if self.tabs.run_local(command).await? {
            return Ok(());
        }
        if matches!(
            command,
            ExternalCommand::Models | ExternalCommand::Model { .. }
        ) {
            if let Some(id) = self.tabs.current_id() {
                if self.waiting.switching_from(id) {
                    return Err(eyre!(MODEL_PENDING_ERR));
                }
            } else {
                let app = self.last_native_app();
                if app.picking.is_some() {
                    return Err(eyre!(MODEL_PENDING_ERR));
                }
                if SessionStatus::of(app) != SessionStatus::Idle
                    || !app.shell.active_ids().is_empty()
                {
                    return Err(eyre!(MODEL_BUSY_ERR));
                }
            }
        }
        if matches!(command, ExternalCommand::Models) {
            if let Some(rt) = self.tabs.last_native_tab() {
                self.ctx
                    .picker_memory
                    .record_recent(&rt.app.state.session.model, &self.ctx.model_policy);
            }
            let picker = ModelPicker::new(Arc::clone(&self.ctx.available_models))
                .sharing(Arc::clone(&self.ctx.picker_memory));
            return self.tabs.show_picker(picker);
        }
        command.resolve_alias(|spec| self.ctx.picker_memory.selector(spec));
        if let ExternalCommand::Model { spec, reply } = command
            && !spec.starts_with(EXTERNAL_PREFIX)
        {
            let (id, _) = self.tabs.idle_session()?;
            self.wait_for_slot(spec.to_owned(), Wanted::FromExternal(id, reply.take()));
            return Ok(());
        }
        let cwd = self.ctx.permissions.cwd();
        let same_project = self.ctx.in_launch_project(&cwd);
        let cwd = cwd.to_string_lossy();
        if !self.allow_external {
            return Err(eyre!("CLI models cannot honor these command-line options"));
        }
        let navigation = matches!(command, ExternalCommand::Agents);
        if !same_project && !navigation {
            return Err(eyre!(
                "Start Maki in the new project to open a CLI model, or return to the original project for review"
            ));
        }
        if !matches!(self.ctx.trust, TrustState::Trusted) {
            if same_project && self.ctx.trust.grantable().is_some() {
                return Err(eyre!(
                    "CLI models need a trusted folder. Review this project, run /trust and select the model again."
                ));
            }
            return Err(eyre!("Open Maki in a trusted project to use CLI models"));
        }
        let agents = if same_project {
            self.ctx.services.lua_event_handle.external_agents().await?
        } else {
            Vec::new()
        };
        let project = self.ctx.cli_project(agents);
        self.tabs
            .command(
                &project,
                &cwd,
                command,
                &mut Startup {
                    terminal: self.terminal,
                    input: &mut self.input,
                    stop: &CancelToken::none(),
                },
                |spec| self.ctx.remember_pick(spec.to_owned(), spec.to_owned()),
            )
            .await
    }

    /// Terminal input first, then plugin UI actions, then the rest, so a
    /// keypress is never queued behind a burst of agent events.
    async fn wake(&mut self) -> Wake {
        tokio::select! {
            biased;
            ui = Wake::next(&mut self.input, &mut self.ui_action_rx, &self.ui_waker) => ui,
            Some(warning) = self.warn_rx.recv() => Wake::Warn(warning),
            Some(landed) = self.slots.next_built() => Wake::SlotBuilt(landed),
            () = self.models_fetched.notified() => Wake::ModelsDiscovered,
            event = self.state.activity(&mut self.tabs) => event,
        }
    }

    async fn open_external(&mut self, open: OpenSession) -> Result<()> {
        let agents = if self.allow_external
            && matches!(self.ctx.trust, TrustState::Trusted)
            && self.ctx.in_launch_project(&self.ctx.permissions.cwd())
        {
            self.ctx.services.lua_event_handle.external_agents().await?
        } else {
            Vec::new()
        };
        self.tabs
            .open_saved(
                open,
                &self.ctx.cli_project(agents),
                &mut Startup {
                    terminal: self.terminal,
                    input: &mut self.input,
                    stop: &CancelToken::none(),
                },
            )
            .await
    }

    fn open_native(&mut self, focus: PendingFocus, open: OpenSession) -> bool {
        self.wait_for_slot(open.session.model.clone(), Wanted::Open(focus, open));
        true
    }

    fn backend_wake(&mut self, wake: Wake) -> Result<bool> {
        match wake {
            Wake::Input(None) => return Err(eyre!("terminal input reader stopped")),
            Wake::Action(action) => self.handle_ui_action(action),
            Wake::Repaint
            | Wake::Catalogs(_)
            | Wake::Shell(..)
            | Wake::Input(Some(_))
            | Wake::Pack(_)
            | Wake::Progress(_)
            | Wake::Opened(_) => {
                unreachable!("handled by dispatch_wake")
            }
            Wake::Agent(i, envelope) => self.handle_agent(i, envelope),
            Wake::Warn(warning) => self.tabs.focused_app().queue_flash(warning),
            Wake::ModelsDiscovered => self.rebuild_models(),
            Wake::SlotBuilt(landed) => self.land_slot(landed),
        }
        Ok(true)
    }
}

/// Used when [`terminal::ctrl_h_is_backspace`] holds. Alt is kept, so
/// Alt+Backspace still deletes a word.
fn normalize_key(mut key: KeyEvent) -> KeyEvent {
    if key.code == KeyCode::Char('h')
        && key.modifiers.difference(KeyModifiers::ALT) == KeyModifiers::CONTROL
    {
        key.code = KeyCode::Backspace;
        key.modifiers.remove(KeyModifiers::CONTROL);
    }
    key
}

impl<'t> EventLoop<'t> {
    pub(crate) async fn new(
        terminal: &'t mut Tui,
        params: EventLoopParams,
        input: InputReader,
        mut state: UiState,
    ) -> Result<Self> {
        let EventLoopParams {
            mut external,
            reopen,
            allow_external,
            mut model,
            needs_login,
            commands,
            mut sessions,
            focused,
            mut startup_warnings,
            startup_notice,
            startup_alert,
            storage,
            config,
            ui_config,
            session_defaults,
            input_history_size,
            max_log_bytes: _,
            permissions,
            timeouts,
            exit_on_done,
            background_wait,
            lua_command_reader,
            keymap_reader,
            hint_reader,
            input_rules_reader,
            ui_action_rx,
            ui_waker,
            lua_event_handle,
            model_policy,
            project_config,
            trust,
            handed_over,
            host_prompt,
        } = params;
        startup_warnings.append(&mut state.theme_warnings);
        UPDATE_CHECK.call_once(crate::update::spawn_check);

        let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
        let (mcp_handle, mcp_config_errors) = external
            .mcp
            .get_or_init(|| mcp::start(&cwd, project_config))
            .await
            .clone();

        let (startup_slot, selection_reply, handoff) =
            if let Some(prepared) = external.prepared.take() {
                let open = sessions
                    .get_mut(focused)
                    .ok_or_else(|| eyre!("Missing session for the selected model"))?;
                open.session.meta.mode = Some(prepared.mode.into());
                (prepared.slot, prepared.reply, Some(prepared.handoff))
            } else {
                let provider: Arc<dyn Provider> = if needs_login {
                    Arc::from(maki_providers::provider::from_model_fallback(
                        &mut model, timeouts,
                    ))
                } else {
                    Arc::from(from_model(&mut model, timeouts).context("create provider")?)
                };
                (Arc::new(ModelSlot { model, provider }), None, None)
            };
        let mut slots = ModelSlots::new(startup_slot, Arc::clone(&model_policy), timeouts);
        let bg = spawn_model_fetch(Arc::clone(&model_policy));
        let storage_writer = Arc::new(StorageWriter::new(storage.clone(), bg.warn_tx.clone()));

        let recent_models = read_recents(&storage)
            .into_iter()
            .filter(|spec| model_policy.allows(spec))
            .collect();
        let picker_memory = PickerMemory::new(recent_models, read_expanded_providers(&storage));
        let agents = if allow_external {
            lua_event_handle.external_agents().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        picker_memory.set_external(&agents, &model_policy, &permissions);
        let ctx = SpawnCtx {
            services: AppServices {
                storage,
                ui_config,
                lua_event_handle,
                input_history_size,
                custom_commands: Arc::from(commands),
                lua_command_reader,
                keymap_reader,
                hint_reader,
                input_rules_reader,
                storage_writer,
            },
            config,
            session_defaults,
            permissions,
            timeouts,
            mcp_handle,
            mcp_config_errors,
            available_models: bg.available,
            picker_memory: Arc::new(picker_memory),
            model_policy,
            trust,
            host_prompt: Arc::new(host_prompt),
        };

        external.last_native =
            external.entries.len() + focused.min(sessions.len().saturating_sub(1));
        external.entries.extend(sessions.into_iter().map(|open| {
            let (slot, reason) = slots.get_or_fallback(&open.session.model);
            let mut rt = ctx.spawn_runtime(open, slot);
            if let Some(reason) = reason {
                rt.app.flash(reason);
            }
            Runtime::Native(Box::new(rt))
        }));
        drop(handed_over);
        if !reopen.is_empty() {
            let trusted = matches!(ctx.trust, TrustState::Trusted) && ctx.in_launch_project(&cwd);
            let project = ctx.cli_project(if trusted { agents } else { Vec::new() });
            reopen
                .restore(&mut external, &project, &CancelToken::none(), terminal)
                .await?;
        }
        if external.entries.is_empty() {
            return Err(eyre!("event loop needs at least one session"));
        }
        let exit_on_done = exit_on_done && !external.exit_after_cli;
        let app = external.focused_app();
        if let Some(handoff) = handoff {
            handoff.apply(app);
        }
        if let Some(reply) = selection_reply {
            let _ = reply.send(Ok(app.model_state()));
        }
        if !app.is_cli() {
            if exit_on_done {
                app.exit_when_done(background_wait);
            }
            if needs_login {
                if ctx.picker_memory.external_models().is_empty() || exit_on_done {
                    app.login_picker.open(app.storage.clone());
                } else {
                    app.model_picker.open(&app.state.session.model);
                }
            }
        }
        if !ctx.mcp_config_errors.is_empty() {
            let msg = format!("MCP config error: {}", ctx.mcp_config_errors);
            app.queue_flash(msg);
        }
        if let Some(notice) = startup_notice {
            app.queue_flash(notice);
        }
        if let Some(alert) = startup_alert {
            app.open_alert(alert);
        }
        for warning in startup_warnings {
            external.startup_warning(warning);
        }
        Ok(Self {
            terminal,
            tabs: external,
            state,
            ctx,
            slots,
            input,
            warn_rx: bg.warn_rx,
            warn_tx: bg.warn_tx,
            models_fetched: bg.models_fetched,
            ui_action_rx,
            ui_waker,
            waiting: SlotWaiters::default(),
            _model_fetch_task: bg.task,
            allow_external,
        })
    }

    fn last_native_app(&mut self) -> &mut App {
        &mut self.tabs.entries[self.tabs.last_native].native_mut().app
    }

    pub(crate) async fn run(mut self, initial_prompt: Option<String>) -> Result<ShutdownReport> {
        self.next_focus();
        if let Some(prompt) = initial_prompt {
            let sub = Submission {
                text: prompt,
                images: Vec::new(),
            };
            let actions = self.last_native_app().handle_submit(sub);
            self.dispatch_ui(self.tabs.last_native, actions);
        }
        let result = drive(&mut self).await;
        // Fatal errors still save every session, kill MCP process groups,
        // and drain the storage writer before the process exits.
        let report = self.shutdown().await;
        result.and(report)
    }

    fn handle_agent(&mut self, idx: usize, envelope: Box<maki_agent::Envelope>) {
        let rt = self.tabs.entries[idx].native_mut();
        let current = is_current_top_level(rt.app.run_id, &envelope);
        match &envelope.event {
            AgentEvent::QueueDrained => {
                if current {
                    rt.app.notifications.on_drain();
                    rt.app.on_queue_drained();
                }
                return;
            }
            AgentEvent::QueueItemConsumed { .. } if current => {
                rt.app.notifications.on_queue_item_consumed();
                if rt.app.exits_on_done() {
                    rt.app.clear_exit_request();
                }
            }
            AgentEvent::TurnComplete(turn) if current => {
                rt.app.notifications.on_turn_complete(&turn.message);
            }
            event if current => rt.app.notifications.on_done(event),
            _ => {}
        }
        self.tabs.entries[idx]
            .native_mut()
            .app
            .update(Msg::Agent(envelope));
    }

    fn handle_ui_action(&mut self, action: UiAction) {
        match action {
            UiAction::Session {
                req:
                    SessionRequest::New {
                        transcript,
                        prompt,
                        focus,
                        ..
                    },
                reply_tx,
            } => self.create_session(*transcript, prompt, focus, reply_tx),
            UiAction::Session {
                req: SessionRequest::SetMode { id, mode },
                reply_tx,
            } => {
                let reply = parse_mode(&mode).and_then(|mode| {
                    let idx = self.tabs.resolve_session_index(id.as_deref())?;
                    self.tabs.entries[idx].native_mut().app.set_mode(mode);
                    Ok(json!(true))
                });
                let _ = reply_tx.send(reply);
            }
            UiAction::Model { req, reply_tx } => self.handle_model_request(req, reply_tx),
            UiAction::ProviderUsage { slug, reply_tx } => {
                if self.tabs.last_native_tab().is_none() {
                    let _ = reply_tx.send(Err(
                        "Open a native tab before requesting provider usage".into(),
                    ));
                    return;
                }
                let slots = self
                    .tabs
                    .native_tabs()
                    .map(|rt| Arc::clone(&rt.slot))
                    .collect();
                tokio::spawn(async move {
                    let _ = reply_tx.send(provider_usage_reply(slots, slug).await);
                });
            }
            UiAction::Plan { req, reply_tx } => {
                let _ = reply_tx.send(self.handle_plan_request(req));
            }
            UiAction::PluginTaskEvent {
                session,
                plugin,
                envelope,
            } => {
                // A straggler after `/new` finds no tab and is dropped.
                if let Some(idx) = self.tabs.native_position(session) {
                    self.tabs.entries[idx]
                        .native_mut()
                        .app
                        .deliver(*envelope, Some(plugin));
                }
            }
            UiAction::PluginTaskOpened {
                session,
                plugin,
                info,
            } => {
                if let Some(rt) = self.tabs.native_tabs_mut().find(|rt| rt.id() == session) {
                    rt.app.open_plugin_task(&info, plugin);
                }
            }
            UiAction::PluginTaskEnded { session, id, end } => {
                if let Some(rt) = self.tabs.native_tabs_mut().find(|rt| rt.id() == session) {
                    rt.app.end_task(&id, end.into());
                }
            }
            _ => unreachable!("handled by local_action"),
        }
    }

    /// Called only after the cancel went out, so a handler that checks
    /// `maki.agent.list()` already finds a stopped plugin task gone.
    fn emit_task_stopped(&self, idx: usize, id: &str, plugin: Option<&str>) {
        self.ctx.services.lua_event_handle.fire(
            Some(&self.tabs.entries[idx].native().app.state.session.id),
            HostEvent::TaskStopped { id, plugin },
        );
    }

    /// Lua acts on the focused session, the same target the model picker
    /// writes to.
    fn handle_model_request(&mut self, req: ModelRequest, reply_tx: oneshot::Sender<UiReply>) {
        let reply = match req {
            ModelRequest::Get => Ok(self.last_native_app().model_state()),
            ModelRequest::Available => {
                let available = self.ctx.available_models.load();
                let native = available
                    .as_deref()
                    .map(|list| list.specs.as_slice())
                    .unwrap_or_default();
                Ok(json!(
                    native
                        .iter()
                        .cloned()
                        .chain(self.ctx.picker_memory.external_models())
                        .collect::<Vec<_>>()
                ))
            }
            ModelRequest::Set {
                spec: Some(spec),
                thinking,
                fast,
                context_window,
            } => {
                let origin = PickOrigin::Lua {
                    thinking,
                    fast,
                    context_window,
                    reply_tx,
                };
                return self.change_model(spec, origin);
            }
            ModelRequest::Set {
                spec: None,
                thinking,
                fast,
                context_window,
            } => self.tabs.entries[self.tabs.last_native]
                .native_mut()
                .apply_settings(thinking, fast, context_window),
        };
        let _ = reply_tx.send(reply);
    }

    /// Route a plan-surface request to the session it names, or the focused
    /// one when it names none. Plan state is per session, so a plugin woken
    /// by a background tab's `PlanReady` would otherwise read the wrong plan.
    fn handle_plan_request(&mut self, req: PlanRequest) -> UiReply {
        let idx = self.tabs.resolve_session_index(req.session())?;
        match req {
            PlanRequest::Read { .. } => Ok(self.tabs.entries[idx].native().app.plan_snapshot()),
        }
    }

    /// Without `prompt` or `focus` the session is only stored, and the reply
    /// waits for the write. Otherwise it opens in a tab, which saves it on its
    /// first checkpoint.
    fn create_session(
        &mut self,
        transcript: Transcript,
        prompt: Option<String>,
        focus: bool,
        reply_tx: oneshot::Sender<UiReply>,
    ) {
        let inherits_model = transcript
            .model
            .as_deref()
            .is_none_or(|model| model.trim().is_empty());
        let open = if self.tabs.focused() {
            native_from_external(
                transcript,
                &self.ctx.permissions.cwd().to_string_lossy(),
                &self.ctx.services.storage,
            )
        } else {
            self.tabs.native_tab().app.session_from(transcript)
        };
        let open = match open {
            Ok(open) => open,
            Err(e) => {
                let _ = reply_tx.send(Err(e));
                return;
            }
        };
        if prompt.is_none() && !focus {
            let storage = self.ctx.services.storage.clone();
            self.state.stored_writes.spawn_blocking(move || {
                let reply = open.store(&storage).map(|id| json!(id));
                let _ = reply_tx.send(reply.map_err(|e| e.to_string()));
            });
            return;
        }
        let created = CreatedSession {
            open,
            prompt,
            focus,
            reply_tx,
        };
        // An inherited model's slot is already built and sitting right here.
        if inherits_model {
            let slot = Arc::clone(&self.tabs.native_tab().base);
            self.show_created(created, slot, None);
        } else {
            let spec = created.open.session.model.clone();
            self.wait_for_slot(spec, Wanted::Create(created));
        }
    }

    fn show_created(
        &mut self,
        created: CreatedSession,
        slot: Arc<ModelSlot>,
        fallback: Option<String>,
    ) {
        let CreatedSession {
            open,
            prompt,
            focus,
            reply_tx,
        } = created;
        let idx = self.tabs.push_runtime(self.ctx.spawn_runtime(open, slot));
        let id = self.tabs.entries[idx].native().id();
        maki_otel::emit::session_started(maki_otel::emit::START_FRESH, Some(&id.to_string()));
        if let Some(reason) = fallback {
            self.tabs.entries[idx].native_mut().app.flash(reason);
        }
        if let Some(prompt) = prompt {
            let _ = self.submit_text(idx, prompt);
        }
        if focus {
            self.tabs.select_native(idx);
        }
        let _ = reply_tx.send(Ok(json!(id)));
    }

    fn wait_for_slot(&mut self, spec: String, wanted: Wanted) {
        self.waiting.push(&mut self.slots, spec, wanted);
        self.settle_waiters();
    }

    /// A slot that landed goes to whoever waits for it and to every tab on
    /// its spec, which is how a rebuild reaches them. A tab that picked
    /// another model in the meantime is on another spec and stays.
    fn land_slot(&mut self, landed: Landed) {
        let Some((spec, built)) = self.slots.land(landed) else {
            return;
        };
        let on_spec = |rt: &SessionRuntime| rt.app.state.session.model == spec;
        match &built {
            Ok(slot) => {
                for rt in self.tabs.native_tabs_mut() {
                    if on_spec(rt) && !Arc::ptr_eq(&rt.base, slot) {
                        rt.apply_model(Arc::clone(slot));
                    }
                }
            }
            Err(error) if self.tabs.native_tabs().any(on_spec) => {
                warn!(%spec, %error, "keeping the previous model");
            }
            Err(_) => {}
        }
        self.waiting.landed(&spec, &built);
        self.settle_waiters();
    }

    fn settle_waiters(&mut self) {
        for (Waiter { spec, wanted, .. }, built) in self.waiting.take_ready() {
            match (wanted, built) {
                (Wanted::Pick(pick), Ok(slot)) => self.apply_pick(pick, spec, slot),
                (Wanted::Pick(pick), Err(error)) => self.refuse_pick(pick.origin, error),
                (Wanted::FromExternal(id, reply), built) => {
                    self.pick_from_external(id, spec, built, reply)
                }
                (Wanted::Open(focus, open), built) => {
                    let (slot, fallback) = self.session_slot(&spec, built);
                    self.show_opened(open, focus, slot, fallback);
                }
                (Wanted::Create(created), built) => {
                    let (slot, fallback) = self.session_slot(&spec, built);
                    self.show_created(created, slot, fallback);
                }
            }
        }
        for rt in self.tabs.native_tabs_mut() {
            rt.app.picking = self.waiting.pending_pick(&rt.slot).map(str::to_owned);
        }
        self.next_focus();
    }

    /// A session always comes up, on the model the process started on when
    /// its own would not build.
    fn session_slot(&self, spec: &str, built: Built) -> (Arc<ModelSlot>, Option<String>) {
        built.map_or_else(
            |reason| self.slots.fall_back(spec, reason),
            |slot| (slot, None),
        )
    }

    /// In place of the tab the focus was asked from, while it is still focused
    /// and a blank idle one (nothing worth keeping), otherwise as a new runtime
    /// so the session you came from stays live. Decided now rather than at the
    /// request, since the read and the build may have taken a while.
    fn show_opened(
        &mut self,
        open: OpenSession,
        focus: PendingFocus,
        slot: Arc<ModelSlot>,
        fallback: Option<String>,
    ) {
        let replace = !self.tabs.focused()
            && self.tabs.native_tab().id() == focus.from
            && reusable_native_tab(&self.tabs.native_tab().app, Mode::Build);
        self.tabs.focus_native();
        if replace {
            let idx = self.tabs.last_native;
            let rt = self.tabs.entries[idx].native_mut();
            let history = rt.app.apply_loaded_session(open, &slot.model);
            rt.apply_model(slot);
            self.respawn_agent(idx, history, Respawn::Load);
        } else {
            let idx = self.tabs.push_runtime(self.ctx.spawn_runtime(open, slot));
            self.tabs.select_native(idx);
        }
        if let Some(reason) = fallback {
            self.last_native_app().flash(reason);
        }
        let _ = focus.reply_tx.send(Ok(json!(true)));
    }

    /// Discovery landed or a provider was re-authenticated. Invalidating alone
    /// would leave the tabs on stale providers, so every session's spec builds
    /// again, one build per spec, and [`Self::land_slot`] moves the tabs over.
    fn rebuild_models(&mut self) {
        self.slots.invalidate();
        for rt in self.tabs.native_tabs() {
            self.slots.request(&rt.app.state.session.model);
        }
        self.waiting.restart(&mut self.slots);
    }

    fn respawn_agent(&mut self, idx: usize, history: Vec<Message>, reason: Respawn) {
        let rt = self.tabs.entries[idx].native_mut();
        rt.reset_run_notifications();
        rt.handles.respawn(
            history,
            &rt.slot,
            self.ctx.config.clone(),
            self.ctx.services.ui_config.tool_output_lines,
            &mut rt.app,
            reason,
        );
    }

    fn start_native(&mut self, open: OpenSession, slot: Arc<ModelSlot>) {
        let index = self.tabs.push_runtime(self.ctx.spawn_runtime(open, slot));
        self.tabs.select_native(index);
        let id = self.tabs.native_tab().id();
        maki_otel::emit::session_started(maki_otel::emit::START_FRESH, Some(&id.to_string()));
    }

    /// The fork runs on the model of the session it came from, whose slot is
    /// already built.
    fn open_fork(&mut self, idx: usize, open: OpenSession) {
        let slot = Arc::clone(&self.tabs.entries[idx].native().base);
        self.start_native(open, slot);
        self.last_native_app()
            .flash(FORKED_MSG.replace("{key}", key::SESSIONS.label));
    }

    fn handle_action(&mut self, idx: usize, action: Action) {
        match action {
            Action::SendMessage(input) => {
                let rt = self.tabs.entries[idx].native_mut();
                rt.reset_run_notifications();
                let mut input = *input;
                prepend_preamble(&mut input.preamble, rt.app.shell.drain_results());
                let run_id = rt.app.run_id;
                rt.handles.queue.push(QueueItem::Message(QueuedInput {
                    text: input.message.clone(),
                    input,
                    run_id,
                    displayed: true,
                }));
            }
            Action::CancelAgent { run_id } => {
                let rt = self.tabs.entries[idx].native_mut();
                rt.app.notifications.reset();
                rt.handles.cancel_run(run_id);
            }
            Action::CancelSubagent { tool_use_id } => {
                self.tabs.entries[idx]
                    .native_mut()
                    .handles
                    .cancel_subagent(tool_use_id.clone());
                self.emit_task_stopped(idx, &tool_use_id, None);
            }
            Action::CancelPluginTask { id, plugin } => {
                self.ctx
                    .services
                    .lua_event_handle
                    .cancel_plugin_session(&id);
                self.emit_task_stopped(idx, &id, Some(&plugin));
            }
            Action::RestartAgent(history) => self.respawn_agent(idx, history, Respawn::Restart),
            Action::OpenFork(open) => self.open_fork(idx, *open),
            Action::ChangeModel(spec) if spec.starts_with(EXTERNAL_PREFIX) => {
                self.tabs.request(ExternalCommand::model(spec))
            }
            Action::ChangeModel(spec) => match self.ctx.picker_memory.selector(&spec) {
                Some(selector) => self.tabs.request(ExternalCommand::model(selector)),
                None => self.change_model(spec, PickOrigin::Picker),
            },
            Action::ReapplyModel => {
                let rt = self.tabs.entries[idx].native_mut();
                rt.apply_model(Arc::clone(&rt.base))
            }
            Action::RebuildModel => self.rebuild_models(),
            Action::RefreshProvider { slug } => self.refresh_provider(slug),
            Action::AssignTier(spec, tier) => {
                self.persist_tiers(model_registry::set(spec, tier));
            }
            Action::UnassignTier(spec, tier) => {
                self.persist_tiers(model_registry::unset(&spec, tier));
            }
            Action::Compact(instructions) => {
                self.tabs.entries[idx]
                    .native_mut()
                    .queue_compact(CompactTrigger::Manual(instructions));
            }
            Action::ToggleMcp(server_name, enabled) => {
                self.tabs.entries[idx]
                    .native_mut()
                    .handles
                    .send_mcp(McpCommand::Toggle {
                        server: server_name,
                        enabled,
                    });
            }
            Action::Btw(question) => {
                let rt = self.tabs.entries[idx].native_mut();
                let slot = rt.slot.load_full();
                rt.app
                    .start_btw(question, Arc::clone(&slot.provider), slot.model.clone());
            }
            Action::RefreshCatalogs => {
                if !self.allow_external {
                    self.tabs.entries[idx]
                        .app_mut()
                        .model_picker
                        .finish_refresh(Some(&[]));
                    self.refresh_models();
                } else if self
                    .state
                    .refresh_catalogs(&self.ctx.services.lua_event_handle)
                {
                    self.refresh_models();
                }
            }
            Action::PreparePack(_)
            | Action::ShellCommand { .. }
            | Action::EditInputInEditor
            | Action::Suspend
            | Action::OpenUrl(_)
            | Action::OpenEditor(_)
            | Action::ChangeDirectory(_)
            | Action::External(_)
            | Action::ManualExit
            | Action::RemoveSavedPermission(_) => unreachable!("handled by dispatch_ui"),
            Action::RefreshModels => self.refresh_models(),
            Action::RefreshUsage => self.refresh_usage(idx),
        }
    }

    fn change_model(&mut self, spec: String, origin: PickOrigin) {
        let tab = Arc::downgrade(&self.tabs.native_tab().slot);
        self.wait_for_slot(spec, Wanted::Pick(Pick { tab, origin }));
    }

    fn pick_from_external(
        &mut self,
        id: MakiId,
        spec: String,
        built: Built,
        reply: Option<oneshot::Sender<UiReply>>,
    ) {
        let Some((_, mode)) = self
            .tabs
            .idle_session()
            .ok()
            .filter(|(current, _)| *current == id)
        else {
            if let Some(reply) = reply {
                let _ = reply.send(Err(
                    "External session changed while selecting a model".into()
                ));
            }
            return;
        };
        let slot = match built {
            Ok(slot) => slot,
            Err(error) => {
                if let Some(reply) = reply {
                    let _ = reply.send(Err(error));
                } else {
                    self.tabs.notice(error);
                }
                return;
            }
        };
        let handoff = self.tabs.model_handoff(reply.is_none());
        let picked = slot.model.spec();
        if self.tabs.last_native_tab().is_none_or(|rt| {
            rt.app.state.session.model != picked || !reusable_native_tab(&rt.app, mode)
        }) {
            let cwd = self.ctx.permissions.cwd();
            let mut open =
                OpenSession::fresh(&picked, &cwd.to_string_lossy(), &self.ctx.services.storage);
            open.session.meta.mode = Some(mode.into());
            self.start_native(open, slot);
        }
        self.tabs.focus_native();
        handoff.apply(self.tabs.focused_app());
        self.ctx.remember_pick(spec, picked);
        if let Some(reply) = reply {
            let _ = reply.send(Ok(self.last_native_app().model_state()));
        }
    }

    fn apply_pick(&mut self, pick: Pick, spec: String, slot: Arc<ModelSlot>) {
        let Some(rt) = self
            .tabs
            .native_tabs_mut()
            .find(|rt| Weak::ptr_eq(&Arc::downgrade(&rt.slot), &pick.tab))
        else {
            return self.refuse_pick(pick.origin, NOT_LIVE_ERR.to_owned());
        };
        let picked = slot.model.spec();
        rt.apply_model(slot);
        self.ctx.remember_pick(spec, picked);
        if let PickOrigin::Lua {
            thinking,
            fast,
            context_window,
            reply_tx,
        } = pick.origin
        {
            let reply = rt.apply_settings(thinking, fast, context_window);
            let _ = reply_tx.send(reply);
        }
    }

    fn refuse_pick(&mut self, origin: PickOrigin, error: String) {
        match origin {
            PickOrigin::Picker => self.tabs.focused_app().flash(error),
            PickOrigin::Lua { reply_tx, .. } => {
                let _ = reply_tx.send(Err(error));
            }
        }
    }

    fn refresh_models(&self) {
        fetch_models(
            Arc::clone(&self.ctx.available_models),
            Arc::clone(&self.ctx.model_policy),
            self.warn_tx.clone(),
            Arc::clone(&self.models_fetched),
        );
    }

    fn refresh_usage(&mut self, idx: usize) {
        let rt = self.tabs.entries[idx].native_mut();
        let current = Arc::clone(&rt.slot.load().model.provider);
        let mut slugs: Vec<Arc<str>> = vec![Arc::clone(&current)];
        // Providers named by the session's rows, keyed `provider/id`. Dedup: a
        // provider with several models must yield one quota entry, or the merge
        // loop fills the first copy twice and the rest sit on `Loading` forever.
        for key in rt.app.state.session.usage_by_spec().keys() {
            if let Some((provider, _)) = key.split_once('/')
                && !slugs.iter().any(|s| &**s == provider)
            {
                slugs.push(Arc::from(provider));
            }
        }
        // A late answer from an earlier request can only update its own slot.
        let slot = Arc::new(ArcSwapOption::from_pointee(
            slugs
                .iter()
                .map(|slug| ProviderQuota {
                    slug: Arc::clone(slug),
                    state: UsageFetchState::Loading,
                })
                .collect::<Vec<_>>(),
        ));
        rt.app.usage_slot = Arc::clone(&slot);
        let live = Arc::new(live_providers(self.tabs.native_tabs().map(|s| &*s.slot)));
        tokio::spawn(async move {
            let mut pending = FuturesUnordered::new();
            for slug in slugs {
                let live = Arc::clone(&live);
                pending.push(async move {
                    let state = provider_quota_for_slug(&live, &slug).await;
                    (slug, state)
                });
            }
            let mut merged = slot.load_full().map(|v| (*v).clone()).unwrap_or_default();
            while let Some((slug, state)) = pending.next().await {
                if let Some(q) = merged.iter_mut().find(|q| q.slug == slug) {
                    q.state = state;
                }
                slot.store(Some(Arc::new(merged.clone())));
            }
        });
    }

    /// Re-login rebuilds the provider for every tab on it, not just the focused
    /// one. A tab the user has not looked at would otherwise keep using the
    /// credentials that just failed.
    fn refresh_provider(&mut self, slug: String) {
        if self
            .tabs
            .native_tabs()
            .any(|rt| *rt.base.model.provider == *slug)
        {
            self.rebuild_models();
        } else if !self.tabs.focused()
            && let Some(default_model) =
                maki_config::providers::builtin_provider(&slug).and_then(|b| b.default_model)
        {
            self.change_model(default_model.to_owned(), PickOrigin::Picker);
        }
    }

    fn persist_tiers(&self, overrides: BTreeMap<ModelTier, String>) {
        self.ctx
            .services
            .storage_writer
            .persist(move |dir| model_registry::persist_overrides(dir, &overrides));
    }

    async fn shutdown(mut self) -> Result<ShutdownReport> {
        let external = self
            .tabs
            .current_session()
            .map(|open| (open.claim.clone(), open.session.cwd.clone()));
        let owner = self
            .tabs
            .entries
            .get(self.tabs.current_index())
            .map(Runtime::app)
            .filter(|app| app.exit_request != ExitRequest::None)
            .or_else(|| self.tabs.last_native_tab().map(|rt| &rt.app));
        let mut exit = owner.map_or(ExitRequest::Success, |app| app.exit_request.clone());
        if !owner.is_some_and(App::exits_on_done) {
            self.state.clear_program_status();
        }
        let reload = matches!(exit, ExitRequest::Reload | ExitRequest::Pack(_));
        let reopen = if reload {
            Reopen::capture(&mut self.tabs)
        } else {
            Reopen::default()
        };
        let sessions: Vec<_> = self.tabs.entries.iter().map(Runtime::id).collect();
        let shutdown = self.tabs.shutdown().await;
        if let Err(error) = &shutdown {
            tracing::warn!(%error, "external session shutdown failed");
            if reload {
                exit = ExitRequest::Error;
            }
        }
        let started = Instant::now();
        let mut phase_start = started;
        let mut lap = || {
            let elapsed = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();
            elapsed
        };
        // The loop already stopped draining `UiAction`, so close the channel
        // before the handlers run. The receiver lives until this returns, and
        // a handler touching the UI would otherwise park until the shared
        // deadline, taking every later tab's `SessionEnd` down with it.
        self.ui_action_rx.close();
        // `/reload` hands these same sessions to the next generation, so
        // their handlers must not hear that the process is quitting.
        let reason = match exit {
            ExitRequest::Reload | ExitRequest::Pack(_) => SessionEndReason::Reload,
            _ => SessionEndReason::Shutdown,
        };
        self.ctx
            .services
            .lua_event_handle
            .end_sessions(sessions, reason)
            .await;
        let session_end_ms = lap();
        if let Some(ref h) = self.ctx.mcp_handle {
            mcp::kill_process_groups(&h.reader().load().pids);
        }
        for rt in self.tabs.native_tabs() {
            rt.handles.cancel_all();
        }
        let kill_mcp_ms = lap();
        let mut tabs = Vec::with_capacity(self.tabs.entries.len());
        let mut mailboxes = Vec::with_capacity(self.tabs.entries.len());
        let mut agent_tasks = Vec::with_capacity(self.tabs.entries.len());
        for runtime in self.tabs.entries.drain(..) {
            let Runtime::Native(rt) = runtime else {
                unreachable!("external tabs already closed")
            };
            let SessionRuntime {
                mut app, handles, ..
            } = *rt;
            app.checkpoint_now();
            // `app` drops at the end of this iteration, closing the
            // channels the agent loop waits on, so `join_all` can finish.
            tabs.push(OpenSession {
                session: Arc::unwrap_or_clone(app.state.session),
                claim: app.state.claim,
            });
            mailboxes.push(handles.mailbox().clone());
            agent_tasks.push(handles.into_task());
        }
        let save_sessions_ms = lap();
        crate::agent::join_all(agent_tasks, AGENT_SHUTDOWN_TIMEOUT).await;
        let join_agents_ms = lap();
        if let Some(ref h) = self.ctx.mcp_handle {
            h.shutdown().await;
        }
        let mcp_shutdown_ms = lap();
        let writer = Arc::try_unwrap(self.ctx.services.storage_writer)
            .map_err(|_| eyre!("Storage writer still in use during shutdown"))?;
        let (unsaved, stored) = tokio::join!(
            writer.shutdown(STORAGE_DRAIN_TIMEOUT),
            self.state.finish_writes(),
        );
        let storage_drain_ms = lap();
        info!(
            session_end_ms,
            kill_mcp_ms,
            save_sessions_ms,
            join_agents_ms,
            mcp_shutdown_ms,
            storage_drain_ms,
            total_ms = started.elapsed().as_millis() as u64,
            "ui shutdown phases"
        );
        let unsaved = unsaved?;
        stored?;
        if reload {
            shutdown.wrap_err("Reload stopped because a CLI tab failed to close. Check running processes before restarting Maki")?;
        }
        let resume_id = match external {
            Some((claim, cwd)) => claim.mark_latest(&cwd).unwrap_or_else(|error| {
                warn!(%error, "could not record the focused external session");
                Some(claim.id())
            }),
            None => tabs
                .get(self.tabs.last_native)
                .filter(|tab| session_has_content(&tab.session))
                .map(|tab| tab.session.id),
        };
        Ok(ShutdownReport {
            resume_id,
            reopen,
            exit,
            tabs,
            focused: self.tabs.last_native,
            unsaved,
            mailboxes,
        })
    }
}

impl Ui<'_> {
    fn terminal_area(&self) -> Rect {
        self.terminal.size().map(Rect::from).unwrap_or_default()
    }

    fn open_editor(&mut self, index: usize, path: &Path) -> i32 {
        let result = {
            let _pause = self.input.pause();
            terminal::open_in_editor(path, self.terminal)
        };
        self.state.focus.on_resume();
        match result {
            Ok(code) => code,
            Err(error) => {
                self.tabs.entries[index].app_mut().flash(error);
                -1
            }
        }
    }

    /// Prepares a package command as a task.
    ///
    /// Preparation fetches over the network, and inline it would freeze drawing
    /// and input for as long as the slowest remote takes, so the answer comes
    /// back as a wake instead.
    fn start_pack(&mut self, index: usize, command: PackCommand) {
        let app = self.tabs.entries[index].app_mut();
        if self.state.pack.is_some() {
            app.flash(PACK_BUSY_ERR.into());
            return;
        }
        app.flash(PACK_PREPARING.into());
        let handle = app.lua_event_handle.clone();
        self.state.pack = Some(tokio::spawn(async move {
            match handle.package_context().await {
                Ok(context) => maki_lua::prepare_pack_command(&command, &context).await,
                Err(error) => PackPreparation::failed(error),
            }
        }));
    }

    fn terminal_action(&mut self, index: usize, action: Action) {
        let app = self.tabs.entries[index].app_mut();
        match action {
            Action::OpenUrl(url) => {
                if maki_providers::browser::browser_env_uses_tty() {
                    let result = {
                        let _pause = self.input.pause();
                        terminal::teardown();
                        let result = maki_providers::open_url(&url);
                        terminal::resume(self.terminal);
                        result
                    };
                    self.state.focus.on_resume();
                    if let Err(e) = result {
                        warn!(error = %e, url, "failed to open browser");
                    }
                } else {
                    // A GUI launcher may wait on xdg-settings; keep it off the UI thread.
                    drop(spawn_blocking(move || {
                        if let Err(e) = maki_providers::open_url(&url) {
                            warn!(error = %e, url, "failed to open browser");
                        }
                    }));
                }
            }
            Action::EditInputInEditor => {
                let current_text = app.input_box.buffer.value();
                let result = {
                    let _pause = self.input.pause();
                    terminal::edit_temp_content(current_text, self.terminal)
                };
                self.state.focus.on_resume();
                match result {
                    Ok(edited) if edited == current_text => {}
                    Ok(edited) => app.input_box.rewrite_input(&edited),
                    Err(e) => app.flash(e),
                }
            }
            Action::Suspend if !terminal::can_suspend() => {
                app.flash(SUSPEND_UNAVAILABLE_MSG.into())
            }
            Action::Suspend => {
                self.state.clear_program_status();
                let _pause = self.input.pause();
                terminal::suspend(self.terminal);
                self.state.focus.on_resume();
            }
            _ => app.flash(ACTION_UNAVAILABLE.into()),
        }
    }

    fn handle_input(&mut self, raw: Event) -> Vec<Action> {
        let mut pending = Some(raw);
        while let Some(event) = pending.take().and_then(|event| self.state.input(event)) {
            let Some(event) = self.tabs.picker_input(event) else {
                break;
            };
            let (actions, leftover) = self
                .tabs
                .focused_app()
                .input_event(event, || self.input.try_next());
            if leftover.is_none() {
                return actions;
            }
            debug_assert!(
                actions.is_empty(),
                "only mouse motion can leave another event"
            );
            pending = leftover;
        }
        Vec::new()
    }
}

impl App {
    pub(crate) fn input_event(
        &mut self,
        event: Event,
        mut next: impl FnMut() -> Option<Event>,
    ) -> (Vec<Action>, Option<Event>) {
        let _ = self.float_mgr.drain_commands();
        let mut leftover = None;
        let msg = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => Msg::Key(key),
            Event::Paste(text) => Msg::Paste(text),
            Event::Mouse(mouse)
                if matches!(
                    mouse.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                ) =>
            {
                let lines = self.ui_config.mouse_scroll_lines;
                let mut delta = scroll_delta(mouse.kind, lines);
                while let Some(event) = next() {
                    match event {
                        Event::Mouse(m)
                            if matches!(
                                m.kind,
                                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            ) =>
                        {
                            delta = delta.saturating_add(scroll_delta(m.kind, lines));
                        }
                        other => {
                            leftover = Some(other);
                            break;
                        }
                    }
                }
                Msg::Scroll {
                    column: mouse.column,
                    row: mouse.row,
                    delta,
                }
            }
            Event::Mouse(mut mouse)
                if matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left)) =>
            {
                while let Some(event) = next() {
                    match event {
                        Event::Mouse(m)
                            if matches!(m.kind, MouseEventKind::Drag(MouseButton::Left)) =>
                        {
                            mouse = m
                        }
                        other => {
                            leftover = Some(other);
                            break;
                        }
                    }
                }
                Msg::Mouse(mouse)
            }
            Event::Mouse(mouse) => Msg::Mouse(mouse),
            _ => return (Vec::new(), None),
        };
        (self.update(msg), leftover)
    }
}

fn scroll_delta(kind: MouseEventKind, lines: u32) -> i32 {
    if kind == MouseEventKind::ScrollUp {
        lines as i32
    } else {
        -(lines as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use std::env;

    use crate::agent::model_slots::tests::{OTHER_SPEC, STARTUP_SPEC, slots, strict_policy};
    use crate::app::tests::{
        MOVED_ID, WorkingDir, answer_permission, app_with_moved_call, ask_tool_permission,
        end_turn, enter_runtime, open_question_float, streaming_app, submit_cd, test_app,
    };
    use crate::components::BackgroundOutcome;
    use maki_agent::DoneReason;
    use maki_config::PermissionsConfig;
    use maki_config::project::{self, TrustMode};
    use maki_providers::provider::BoxFuture;
    use maki_providers::{
        AgentError, ModelInfo, ProviderEvent, ProviderUsage, RequestOptions, StreamResponse,
        TokenUsage, UsageLimit,
    };
    use maki_storage::paths::canonicalize_clean;
    use serde_json::json;
    use tempfile::{TempDir, tempdir};
    use test_case::test_case;
    use tokio::sync::oneshot;

    const OBSERVATION: &str = "failed";
    const ASKED_TOOL: &str = "bash";
    const OTHER_TOOL: &str = "write";
    const USER_TEXT: &str = "hello";
    const SHELL_RESULT: &str = "command finished";

    #[test_case(|app| app.input_box.set_input(USER_TEXT); "uncheckpointed_draft")]
    #[test_case(|app| app.state.session_mut().push_message(Message::user(USER_TEXT.into())); "history")]
    #[test_case(|app| app.shell.push_result(Message::user(SHELL_RESULT.into())); "unsent_shell_output")]
    #[test_case(|app| { app.shell.reserve_id(); }; "running_command")]
    #[test_case(|app| { app.permissions.toggle_yolo(); }; "session_permissions")]
    #[test_case(|app| app.picking = Some(OTHER_SPEC.into()); "another_model_pending")]
    fn switching_back_only_reuses_an_untouched_native_tab(change: fn(&mut App)) {
        let mut app = test_app();
        app.checkpoint();
        assert!(reusable_native_tab(&app, Mode::Build));
        change(&mut app);
        assert!(!reusable_native_tab(&app, Mode::Build));
    }

    #[test_case(None ; "missing_model")]
    #[test_case(Some("   ") ; "blank_model")]
    #[test_case(Some(STARTUP_SPEC) ; "explicit_native_model")]
    fn new_native_sessions_from_external_tabs_require_an_explicit_model(model: Option<&str>) {
        let dir = tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_owned());
        let transcript = Transcript {
            model: model.map(str::to_owned),
            ..Transcript::default()
        };
        let result = native_from_external(transcript, CREATED_CWD, &storage);
        if model == Some(STARTUP_SPEC) {
            let session = result.unwrap().session;
            assert_eq!(session.model, STARTUP_SPEC);
            assert_eq!(session.cwd, CREATED_CWD);
            assert_eq!(session.meta.yolo, None);
        } else {
            assert_eq!(result.err().as_deref(), Some(EXTERNAL_INHERIT_ERR));
        }
    }

    fn test_context(root: &Path) -> (SpawnCtx, Arc<ModelSlot>) {
        let current = env::current_dir().unwrap();
        let storage = StateDir::from_path(root.to_owned());
        let prototype = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            current.clone(),
            project::resolve_noninteractive(root, TrustMode::Session).project_config,
            Arc::default(),
        ));
        let ctx = SpawnCtx {
            session_defaults: Default::default(),
            services: AppServices::disconnected(
                storage.clone(),
                Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0)),
                LuaCommandReader::empty(),
            ),
            config: AgentConfig::default(),
            permissions: prototype,
            timeouts: Timeouts::default(),
            mcp_handle: None,
            mcp_config_errors: McpConfigErrors::new(root.to_owned()),
            available_models: Arc::new(ArcSwapOption::empty()),
            picker_memory: Arc::new(PickerMemory::new(Vec::new(), Default::default())),
            model_policy: Arc::default(),
            trust: TrustState::Inert,
            host_prompt: Arc::default(),
        };
        let mut model = Model::from_spec(STARTUP_SPEC).unwrap();
        let provider = Arc::from(from_model(&mut model, ctx.timeouts).unwrap());
        let slot = Arc::new(ModelSlot { model, provider });
        (ctx, slot)
    }

    impl Tabs {
        pub(crate) fn with_native(root: &Path) -> Self {
            let (ctx, slot) = test_context(root);
            let mut tabs = Self::default();
            let open =
                OpenSession::fresh(STARTUP_SPEC, &root.to_string_lossy(), &ctx.services.storage);
            tabs.push_runtime(ctx.spawn_runtime(open, slot));
            tabs
        }
    }

    #[test_case(false ; "spawned_tab")]
    #[test_case(true ; "loaded_into_a_blank_tab")]
    fn tabs_share_the_prototype_directory_and_cd(load_in_place: bool) {
        let _runtime = enter_runtime();
        let root = tempdir().unwrap();
        let start = tempdir().unwrap();
        let target = tempdir().unwrap();
        let _cwd = WorkingDir::enter(start.path());
        let current = env::current_dir().unwrap();
        let (ctx, slot) = test_context(root.path());
        let open = || {
            OpenSession::fresh(
                STARTUP_SPEC,
                &root.path().to_string_lossy(),
                &ctx.services.storage,
            )
        };
        let mut first = ctx.spawn_runtime(open(), Arc::clone(&slot));
        let mut second = ctx.spawn_runtime(open(), Arc::clone(&slot));
        if load_in_place {
            second.app.apply_loaded_session(open(), &slot.model);
        }
        assert_ne!(first.app.state.session.cwd, current.to_string_lossy());
        assert_eq!(*first.app.permissions.cwd(), current);
        assert_eq!(*second.app.permissions.cwd(), current);
        submit_cd(&mut first.app, &target.path().to_string_lossy());
        let cwd = canonicalize_clean(target.path());
        for permissions in [
            &first.app.permissions,
            &second.app.permissions,
            &ctx.permissions,
        ] {
            assert_eq!(*permissions.cwd(), cwd);
        }
        let opened = ctx.spawn_runtime(open(), slot);
        assert_eq!(*opened.app.permissions.cwd(), cwd);
    }

    fn done_event() -> AgentEvent {
        AgentEvent::Done {
            usage: TokenUsage::default(),
            cost: None,
            list_cost: None,
            context_size: 0,
            context_window: 0,
            num_turns: 1,
            reason: DoneReason::EndTurn,
        }
    }

    fn due_completion() -> RunNotificationState {
        let mut state = RunNotificationState::default();
        state.on_done(&done_event());
        state.on_drain();
        state
    }

    const FOCUSED_TITLE: &str = "focused";
    const BACKGROUND_TITLE: &str = "background";

    #[test_case(ProgramState::Idle, ProgramState::Working, BACKGROUND_TITLE ; "background_working_beats_focused_idle")]
    #[test_case(ProgramState::Blocked(BlockedKind::Question), ProgramState::Working, FOCUSED_TITLE ; "blocked_beats_working")]
    #[test_case(ProgramState::Done, ProgramState::Error, BACKGROUND_TITLE ; "error_beats_done")]
    #[test_case(ProgramState::Done, ProgramState::Done, FOCUSED_TITLE ; "tie_goes_to_focused")]
    fn select_program_status_cases(
        focused: ProgramState,
        background: ProgramState,
        expected_title: &str,
    ) {
        let candidates = [
            (background, false, BACKGROUND_TITLE),
            (focused, true, FOCUSED_TITLE),
            (background, false, BACKGROUND_TITLE),
        ];
        let (_, title) = select_program_status(candidates.into_iter()).unwrap();
        assert_eq!(title, expected_title);
    }

    struct QuotaProvider {
        usage: Option<ProviderUsage>,
    }

    impl Provider for QuotaProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a serde_json::Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(std::future::pending())
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn fetch_usage(&self) -> BoxFuture<'_, Result<Option<ProviderUsage>, AgentError>> {
            let usage = self.usage.clone();
            Box::pin(async move { Ok(usage) })
        }
    }

    #[tokio::test]
    async fn provider_usage_reply_finds_the_session_running_that_slug() {
        let provider = QuotaProvider {
            usage: Some(ProviderUsage {
                plan: Some("lite".into()),
                limits: vec![UsageLimit {
                    label: "rotated key".into(),
                    percentage: Some(7),
                    reset_at: None,
                    detail: None,
                }],
                ..Default::default()
            }),
        };
        let model = Model::from_spec("anthropic/claude-opus-4-6").unwrap();
        let slots = vec![Arc::new(ArcSwap::from_pointee(ModelSlot {
            model,
            provider: Arc::new(provider),
        }))];

        let reply = provider_usage_reply(slots, "anthropic".into())
            .await
            .unwrap();
        assert_eq!(reply["plan"], json!("lite"));
        assert_eq!(reply["limits"][0]["label"], json!("rotated key"));
    }

    const CAP: u32 = 50_000;

    /// Every install derives from the shared slot, so lifting a cap brings
    /// the model's own window back instead of keeping the last cap.
    #[test]
    fn capped_slot_derives_from_the_shared_slot() {
        let base = Arc::new(ModelSlot {
            model: Model::from_spec("anthropic/claude-opus-4-6").unwrap(),
            provider: Arc::new(QuotaProvider { usage: None }),
        });
        let window = base.model.context_window;

        let capped = capped_slot(&base, Some(CAP));
        assert_eq!(capped.model.context_window, CAP);
        assert!(Arc::ptr_eq(&capped.provider, &base.provider));

        assert!(Arc::ptr_eq(&capped_slot(&base, None), &base));
        assert!(Arc::ptr_eq(&capped_slot(&base, Some(window + 1)), &base));
    }

    #[test]
    fn outcome_survives_drain_and_clears_on_next_run() {
        let mut state = due_completion();
        assert_eq!(state.outcome, Some(ProgramState::Done));
        state.on_queue_item_consumed();
        assert_eq!(state.outcome, None);
    }

    #[test]
    fn completion_waits_for_queue_drain() {
        let mut state = RunNotificationState {
            response_candidate: Some("done".into()),
            ..RunNotificationState::default()
        };

        state.on_done(&done_event());
        assert!(state.waiting_for_drain());
        assert_eq!(state.reconcile(&SessionStatus::Idle), None);

        state.on_drain();
        assert!(!state.waiting_for_drain());
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete {
                response: Some("done".into())
            })
        );
    }

    #[test_case(false, true ; "fires_once_the_session_settles")]
    #[test_case(true, false ; "new_work_drops_it")]
    fn due_completion_waits_while_the_session_works(new_work: bool, fires: bool) {
        let mut state = due_completion();
        assert_eq!(state.reconcile(&SessionStatus::Working), None);

        if new_work {
            state.on_queue_item_consumed();
        }

        assert_eq!(state.reconcile(&SessionStatus::Idle).is_some(), fires);
        assert_eq!(state.reconcile(&SessionStatus::Idle), None);
    }

    /// A background task can ask something after the turn ended. The turn
    /// still notifies once the user answers and the work is done.
    #[test]
    fn prompt_wins_over_completion_and_is_not_repeated_unchanged() {
        let waiting = SessionStatus::NeedsInput(Attention::Question);
        let mut state = due_completion();

        assert_eq!(
            state.reconcile(&waiting),
            Some(Notification::Attention(Attention::Question))
        );
        assert_eq!(state.reconcile(&waiting), None);
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete { response: None })
        );
    }

    #[test_case(Focus::Focused, false ; "watching_user_already_saw_the_turn_end")]
    #[test_case(Focus::Unfocused, true ; "away_from_the_terminal")]
    #[test_case(Focus::default(), true ; "unproven_terminal_without_input_notifies")]
    #[test_case(stale_input(), true ; "unproven_terminal_left_alone_notifies")]
    #[test_case(fresh_input(), false ; "unproven_terminal_typed_into_just_now")]
    fn focus_suppresses_only_turn_completions(focus: Focus, completion_fires: bool) {
        let completion = Notification::TurnComplete { response: None };

        assert_eq!(focus.allows(&completion), completion_fires);
        assert!(focus.allows(&Notification::Attention(Attention::Question)));
    }

    fn stale_input() -> Focus {
        Focus::Unproven {
            last_input: Instant::now().checked_sub(INPUT_IMPLIES_WATCHING),
        }
    }

    fn fresh_input() -> Focus {
        let mut focus = Focus::default();
        focus.note_input();
        focus
    }

    #[test]
    fn input_never_latches_on_an_unproven_terminal() {
        let mut focus = fresh_input();

        focus.on_resume();

        assert_eq!(focus, Focus::default());
    }

    #[cfg(not(windows))]
    #[test]
    fn a_focus_report_makes_input_and_resume_meaningful() {
        let mut focus = Focus::default();

        focus.report(Focus::Focused);
        assert_eq!(focus, Focus::Focused);

        focus.on_resume();
        assert_eq!(focus, Focus::Unfocused);

        focus.note_input();
        assert_eq!(focus, Focus::Focused);

        focus.report(Focus::Unfocused);
        assert_eq!(focus, Focus::Unfocused);
    }

    #[test]
    fn notification_selection_prefers_priority_then_session_order() {
        let completion = Notification::TurnComplete { response: None };
        let first_prompt = Notification::Attention(Attention::Question);
        let second_prompt = Notification::Attention(Attention::Authentication);

        let selected = select_notification(None, Some(completion));
        let selected = select_notification(selected, Some(first_prompt.clone()));
        let selected = select_notification(selected, Some(second_prompt));

        assert_eq!(selected, Some(first_prompt));
    }

    #[test]
    fn shell_results_do_not_replace_existing_preamble() {
        let mut preamble = vec![Message::observation(OBSERVATION.into())];

        prepend_preamble(
            &mut preamble,
            vec![Message::observation(SHELL_RESULT.into())],
        );

        let text = preamble.iter().map(Message::user_text).collect::<Vec<_>>();
        assert_eq!(text, [Some(SHELL_RESULT), Some(OBSERVATION)]);
    }

    /// A turn that moved a call out is not over for the user: the session
    /// picker keeps its spinner until the task ends, with no "finished"
    /// flash in between.
    #[test]
    fn a_session_stays_working_while_its_background_task_runs() {
        let (mut app, _buf) = app_with_moved_call();
        end_turn(&mut app);
        assert_eq!(SessionStatus::of(&app), SessionStatus::Working);

        app.end_task(MOVED_ID, BackgroundOutcome::Done);
        assert_eq!(SessionStatus::of(&app), SessionStatus::Idle);
    }

    /// The next permission prompt opens the moment one is answered, so the
    /// session never leaves `needs_input` in between. Only a status that
    /// names the prompt tells a plugin the session waits on something new.
    #[test_case(OTHER_TOOL, true ; "another_tool_is_a_new_status")]
    #[test_case(ASKED_TOOL, false ; "the_same_tool_reads_the_same")]
    fn a_prompt_right_behind_an_answered_one(next_tool: &str, changed: bool) {
        let mut app = test_app();
        ask_tool_permission(&mut app, ASKED_TOOL);
        let before = SessionStatus::of(&app);

        answer_permission(&mut app);
        ask_tool_permission(&mut app, next_tool);
        assert_eq!(SessionStatus::of(&app) != before, changed);
    }

    /// The question tool asks mid-turn. The user has to hear about it, not
    /// just see a spinner.
    #[test]
    fn a_question_outranks_the_turn_that_asks_it() {
        let mut app = streaming_app();
        assert_eq!(SessionStatus::of(&app), SessionStatus::Working);
        open_question_float(&mut app);
        assert_eq!(
            SessionStatus::of(&app),
            SessionStatus::NeedsInput(Attention::Question)
        );
    }

    #[test]
    fn a_live_entry_names_the_prompt_and_whether_the_session_resumes() {
        let mut app = test_app();
        let blank = live_entry(&app, true);
        assert_eq!(blank["status"], STATUS_IDLE);
        assert!(blank["attention"].is_null());
        assert_eq!(blank["resumable"], false);

        app.state
            .session_mut()
            .push_message(Message::user(USER_TEXT.into()));
        ask_tool_permission(&mut app, ASKED_TOOL);
        let waiting = live_entry(&app, true);
        let asked = Attention::Permission {
            tool: Some(ASKED_TOOL.into()),
        };
        assert_eq!(waiting["status"], STATUS_NEEDS_INPUT);
        assert_eq!(waiting["attention"], asked.message());
        assert_eq!(waiting["resumable"], true);
    }

    const PACK_ANSWER: &str = "prepared";

    #[tokio::test]
    async fn a_panicked_pack_task_still_answers_and_frees_the_slot() {
        let mut pack: Option<JoinHandle<PackPreparation>> =
            Some(tokio::spawn(async { panic!("the preparation broke") }));
        let answer = pack_done(&mut pack).await;
        assert_eq!(answer, PackPreparation::failed(PACK_PANIC_ERR.to_owned()));
        assert!(pack.is_none());
    }

    #[tokio::test]
    async fn a_dropped_pack_wait_keeps_the_task() {
        let (answer_tx, answer_rx) = oneshot::channel();
        let mut pack = Some(tokio::spawn(async move { answer_rx.await.unwrap() }));
        tokio::select! {
            biased;
            _ = pack_done(&mut pack) => panic!("the task has not answered yet"),
            () = ready(()) => {}
        }
        assert!(pack.is_some());

        let expected = PackPreparation::failed(PACK_ANSWER.to_owned());
        answer_tx.send(expected.clone()).unwrap();
        assert_eq!(pack_done(&mut pack).await, expected);
        assert!(pack.is_none());
    }

    const OPEN_ERROR: &str = "no such session";

    #[tokio::test]
    async fn a_panicked_open_answers_nothing_and_frees_the_slot() {
        let mut opening = Some(AbortOnDropHandle::new(tokio::spawn(async {
            panic!("the read broke")
        })));
        assert!(answered(&mut opening).await.is_none());
        assert!(opening.is_none());
    }

    #[tokio::test]
    async fn a_dropped_open_wait_keeps_the_read() {
        let (go_tx, go_rx) = oneshot::channel::<()>();
        let (reply_tx, _reply_rx) = oneshot::channel();
        let mut opening = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            go_rx.await.unwrap();
            Box::new(OpenedSession(
                PendingFocus {
                    reply_tx,
                    from: MakiId::generate(),
                },
                Err(OPEN_ERROR.to_owned()),
            ))
        })));
        tokio::select! {
            biased;
            _ = answered(&mut opening) => panic!("the read has not answered yet"),
            () = ready(()) => {}
        }
        assert!(opening.is_some());

        go_tx.send(()).unwrap();
        let answer = answered(&mut opening).await.unwrap();
        assert!(matches!(&*answer, OpenedSession(_, Err(e)) if e == OPEN_ERROR));
        assert!(opening.is_none());
    }

    #[test_case(KeyEventKind::Press, Some(KeyCode::BackTab); "shift_tab")]
    #[test_case(KeyEventKind::Release,None; "release")]
    #[test_case(KeyEventKind::Repeat,None; "repeat")]
    fn shared_key_input(kind: KeyEventKind, expected: Option<KeyCode>) {
        let mut state = UiState::default();
        let key = KeyEvent::new_with_kind(KeyCode::Tab, KeyModifiers::SHIFT, kind);
        let event = state.input(Event::Key(key));
        assert_eq!(
            event,
            expected.map(|code| Event::Key(KeyEvent::new(code, KeyModifiers::SHIFT)))
        );
        assert_eq!(state.focus.is_watched(), expected.is_some());
    }

    #[tokio::test]
    async fn stored_focus_blocks_later_requests_until_the_answer_is_taken() {
        let dir = TempDir::new().unwrap();
        let storage = StateDir::from_path(dir.path().to_owned());
        let mut state = UiState::default();
        let live = MakiId::generate();
        let (reply, rx) = oneshot::channel();
        state.load(MakiId::generate(), live, storage, reply);
        let (next, _rx) = oneshot::channel();
        state.queued_focus.push_back((live, next));
        assert!(state.ready_focus().is_none());
        let Wake::Opened(Some(opened)) = state.activity(&mut Tabs::default()).await else {
            panic!("expected a stored session result")
        };
        let OpenedSession(focus, result) = *opened;
        assert!(result.is_err());
        focus.reply_tx.send(result.map(|_| json!(true))).unwrap();
        assert!(rx.await.unwrap().is_err());
        assert_eq!(state.ready_focus().unwrap().0, live);
    }

    const THIRD_SPEC: &str = "opencode/third";
    const OUT_OF_ORDER: &str = "a pick must wait for the picks made before it";
    const SESSION_HELD: &str = "a session must not wait for a pick";
    const NO_STARTUP_SLOT: &str = "the startup spec has a slot from the start";
    const CREATED_CWD: &str = "/tmp";
    const NOT_BUILDING: &str = "a waiter with no slot has a build running";
    const NO_SLOT: &str = "every waiter here gets a slot";
    const STALE_HELD: &str = "a slot from before an invalidate must not reach a waiter";

    fn pick_for(tab: &Arc<ArcSwap<ModelSlot>>) -> Wanted {
        Wanted::Pick(Pick {
            tab: Arc::downgrade(tab),
            origin: PickOrigin::Picker,
        })
    }

    fn created(dir: &TempDir) -> Wanted {
        let (reply_tx, _reply_rx) = oneshot::channel();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        Wanted::Create(CreatedSession {
            open: OpenSession::fresh(STARTUP_SPEC, CREATED_CWD, &storage),
            prompt: None,
            focus: false,
            reply_tx,
        })
    }

    async fn land_next(slots: &mut ModelSlots, waiting: &mut SlotWaiters) {
        let landed = slots.next_built().await.expect(NOT_BUILDING);
        if let Some((spec, built)) = slots.land(landed) {
            waiting.landed(&spec, &built);
        }
    }

    fn ready_specs(waiting: &mut SlotWaiters) -> Vec<(String, bool)> {
        waiting
            .take_ready()
            .into_iter()
            .map(|(waiter, built)| (waiter.spec, built.is_ok()))
            .collect()
    }

    #[test_case(ModelPolicy::default(), false, &[(OTHER_SPEC, true), (THIRD_SPEC, true)] ; "two_builds_apply_in_order")]
    #[test_case(ModelPolicy::default(), false, &[(OTHER_SPEC, true), (STARTUP_SPEC, true)] ; "a_built_spec_waits_behind_a_build")]
    #[test_case(ModelPolicy::default(), true, &[(OTHER_SPEC, true), (STARTUP_SPEC, true)] ; "a_build_from_before_an_invalidate_runs_again")]
    #[test_case(strict_policy(), false, &[(OTHER_SPEC, false), (STARTUP_SPEC, true)] ; "a_refused_pick_does_not_hold_up_the_queue")]
    #[tokio::test]
    async fn picks_settle_in_the_order_they_were_made(
        policy: ModelPolicy,
        invalidate_mid_build: bool,
        expected: &[(&str, bool)],
    ) {
        let mut slots = slots(policy);
        let tab = Arc::new(ArcSwap::from(
            slots.get(STARTUP_SPEC).expect(NO_STARTUP_SLOT),
        ));
        let mut waiting = SlotWaiters::default();
        for (spec, _) in expected {
            waiting.push(&mut slots, (*spec).to_owned(), pick_for(&tab));
        }
        assert!(ready_specs(&mut waiting).is_empty(), "{OUT_OF_ORDER}");
        assert_eq!(
            waiting.pending_pick(&tab),
            expected.last().map(|(spec, _)| *spec)
        );
        if invalidate_mid_build {
            slots.invalidate();
            waiting.restart(&mut slots);
        }

        let mut settled = Vec::new();
        while settled.len() < expected.len() {
            land_next(&mut slots, &mut waiting).await;
            settled.extend(ready_specs(&mut waiting));
        }

        let expected: Vec<(String, bool)> = expected
            .iter()
            .map(|(spec, built)| ((*spec).to_owned(), *built))
            .collect();
        assert_eq!(settled, expected, "{OUT_OF_ORDER}");
        assert_eq!(waiting.pending_pick(&tab), None);
    }

    #[tokio::test]
    async fn a_pending_native_selection_only_holds_its_external_tab() {
        let mut slots = slots(ModelPolicy::default());
        let mut waiting = SlotWaiters::default();
        let source = MakiId::generate();
        waiting.push(
            &mut slots,
            OTHER_SPEC.into(),
            Wanted::FromExternal(source, None),
        );
        assert!(waiting.switching_from(source));
        assert!(!waiting.switching_from(MakiId::generate()));
        land_next(&mut slots, &mut waiting).await;
        assert_eq!(ready_specs(&mut waiting), [(OTHER_SPEC.to_owned(), true)]);
        assert!(!waiting.switching_from(source));
    }

    #[tokio::test]
    async fn a_pick_held_through_an_invalidate_gets_a_slot_built_after_it() {
        let mut slots = slots(ModelPolicy::default());
        let before = slots.get(STARTUP_SPEC).expect(NO_STARTUP_SLOT);
        let tab = Arc::new(ArcSwap::from(Arc::clone(&before)));
        let mut waiting = SlotWaiters::default();
        waiting.push(&mut slots, OTHER_SPEC.to_owned(), pick_for(&tab));
        waiting.push(&mut slots, STARTUP_SPEC.to_owned(), pick_for(&tab));
        slots.invalidate();
        waiting.restart(&mut slots);

        let mut settled = Vec::new();
        while settled.len() < 2 {
            land_next(&mut slots, &mut waiting).await;
            settled.extend(waiting.take_ready());
        }
        let Some((_, Ok(startup))) = settled.last() else {
            panic!("{NO_SLOT}");
        };
        assert!(!Arc::ptr_eq(startup, &before), "{STALE_HELD}");
    }

    #[tokio::test]
    async fn a_session_comes_up_while_an_earlier_pick_still_builds() {
        let mut slots = slots(ModelPolicy::default());
        let tab = Arc::new(ArcSwap::from(
            slots.get(STARTUP_SPEC).expect(NO_STARTUP_SLOT),
        ));
        let mut waiting = SlotWaiters::default();
        waiting.push(&mut slots, OTHER_SPEC.to_owned(), pick_for(&tab));
        let dir = TempDir::new().unwrap();
        waiting.push(&mut slots, STARTUP_SPEC.to_owned(), created(&dir));

        assert_eq!(
            ready_specs(&mut waiting),
            [(STARTUP_SPEC.to_owned(), true)],
            "{SESSION_HELD}"
        );
    }

    #[tokio::test]
    async fn two_waiters_on_one_spec_share_its_build() {
        let mut slots = slots(ModelPolicy::default());
        let mut waiting = SlotWaiters::default();
        let dir = TempDir::new().unwrap();
        waiting.push(&mut slots, OTHER_SPEC.to_owned(), created(&dir));
        waiting.push(&mut slots, OTHER_SPEC.to_owned(), created(&dir));

        land_next(&mut slots, &mut waiting).await;
        let ready = waiting.take_ready();
        assert_eq!(ready.len(), 2);
        let [(_, Ok(first)), (_, Ok(second))] = &ready[..] else {
            panic!("{NO_SLOT}");
        };
        assert!(Arc::ptr_eq(first, second));
        assert!(
            timeout(Duration::ZERO, slots.next_built())
                .await
                .is_ok_and(|next| next.is_none())
        );
    }

    #[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL, KeyCode::Backspace, KeyModifiers::NONE ; "ctrl_h_is_backspace")]
    #[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL.union(KeyModifiers::ALT), KeyCode::Backspace, KeyModifiers::ALT ; "ctrl_alt_h_is_alt_backspace")]
    #[test_case(KeyCode::Char('h'), KeyModifiers::NONE, KeyCode::Char('h'), KeyModifiers::NONE ; "plain_h_untouched")]
    #[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL.union(KeyModifiers::SHIFT), KeyCode::Char('h'), KeyModifiers::CONTROL.union(KeyModifiers::SHIFT) ; "ctrl_shift_h_untouched")]
    #[test_case(KeyCode::Char('g'), KeyModifiers::CONTROL, KeyCode::Char('g'), KeyModifiers::CONTROL ; "other_ctrl_untouched")]
    fn normalize_key_cases(
        code: KeyCode,
        modifiers: KeyModifiers,
        want_code: KeyCode,
        want_modifiers: KeyModifiers,
    ) {
        let got = normalize_key(KeyEvent::new(code, modifiers));
        assert_eq!((got.code, got.modifiers), (want_code, want_modifiers));
    }
}
