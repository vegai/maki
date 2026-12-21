use std::collections::{HashMap, VecDeque};
use std::env;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Result as IoResult;
use std::mem;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use maki_config::ShellPreference;
use maki_providers::process::{GroupSignals, PATH, STDERR_TAIL_LINES, cap_stderr_line};
use maki_providers::{process, shell_command, strip_provider_keys};
use maki_storage::id::MakiId;
use mlua::{Function, Lua, RegistryKey, Result as LuaResult};
use shell_words::join as shell_join;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command as AsyncCommand};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{
    Mutex as AsyncMutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, TryAcquireError, watch,
};
#[cfg(unix)]
use tokio::task::spawn_blocking;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::sleep;
use tokio_util::task::AbortOnDropHandle;

use crate::agent_autocmd::HostEvent;
use crate::api::fs::{Line, LineCutter, MAX_READ_BYTES, expand_tilde};
use crate::loader::EventHandle;
use crate::plugin_permissions::Ceiling;
use crate::runtime::{Narrowed, off_thread, with_jobs};

const DEFAULT_TAIL: usize = 20;
pub(crate) const MAX_TAIL_LINES: usize = 1024;
const SHARED_SCOPE_ERR: &str = "jobstart: shared requires a session scope";
/// The wait thread reports unreapable children as -1; a killed job reuses it.
const JOB_KILLED_EXIT_CODE: i32 = -1;
const MAX_COMPLETED_SESSION_JOBS: usize = 256;
#[cfg(not(target_os = "linux"))]
const GUARD_UNSUPPORTED: &str = "jobstart: guard requires Linux";
const CWD_NOT_DIRECTORY: &str = "cwd is not a directory";
const PROGRAM_NOT_UTF8: &str = "jobstart: program path is not valid UTF-8";
const PROGRAM_NOT_FOUND: &str = "jobstart: program not found on PATH";

const READER_BUF_SIZE: usize = 8 * 1024;
/// Unread output a job may queue while Lua is busy. Past this its readers
/// wait, so the pipe fills and the child blocks on write until callbacks
/// catch up. Far above what a job normally has unread, so only a runaway
/// command ever meets it.
const JOB_QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// The run of bytes a reader parked on a full queue waits for, then spends
/// line by line. Waking it for every freed line cost a cross-thread wake per
/// line, about a third of a saturated run's time.
const JOB_QUEUE_RESUME: u32 = JOB_QUEUE_BYTES as u32 / 2;
const STDOUT_STREAM: &str = "stdout";
const STDERR_STREAM: &str = "stderr";
const EXIT_EVENT: &str = "exit";
pub(crate) const STDIN_STREAM: &str = "stdin";
const NO_PID_ERR: &str = "the spawned job has no pid";
pub(crate) const JOB_NOT_FOUND_ERR: &str = "job: not found";
const NO_STDIN_ERR: &str = "job: stdin is not an open pipe";
const STDIN_CLOSED_ERR: &str = "job: stdin is closed";
/// Input a job may have queued and unread. A send past this waits for the
/// child to read, the way [`JOB_QUEUE_BYTES`] holds back output.
pub(crate) const STDIN_QUEUE_BYTES: usize = 16 * 1024 * 1024;

/// `agent.shell`, set once from config at startup. Jobs get built far away
/// from any config, on whatever Lua thread runs the plugin, so they read it here.
static SHELL: LazyLock<ArcSwap<ShellPreference>> = LazyLock::new(ArcSwap::default);

pub fn set_shell_preference(shell: ShellPreference) {
    SHELL.store(Arc::new(shell));
}

/// The `JobStart` event for a session-owned job, or `None` for the transient
/// task and plugin jobs the autocmds skip.
fn job_started_event<'a>(
    job_id: u32,
    owner: &'a JobOwner,
    name: &'a Option<String>,
    command: &'a str,
    shared: bool,
) -> Option<(&'a MakiId, HostEvent<'a>)> {
    let JobOwner::Session { session, plugin } = owner else {
        return None;
    };
    Some((
        session,
        HostEvent::JobStart {
            id: job_id,
            plugin,
            name: name.as_deref(),
            command,
            shared,
        },
    ))
}

/// The `JobExit` counterpart, same ownership rule.
fn job_exit_event<'a>(
    job_id: u32,
    owner: &'a JobOwner,
    code: i32,
    shared: bool,
) -> Option<(&'a MakiId, HostEvent<'a>)> {
    let JobOwner::Session { session, plugin } = owner else {
        return None;
    };
    Some((
        session,
        HostEvent::JobExit {
            id: job_id,
            plugin,
            exit_code: code,
            shared,
        },
    ))
}

#[derive(Clone)]
pub(crate) enum JobEvent {
    Stdout(Line),
    Stderr(Line),
    /// The exit code, and whether the job's own `timeout` stopped it.
    Exit(i32, bool),
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum JobOwner {
    Task(u64),
    Plugin(Arc<str>),
    /// Lives until the session ends (or the host process exits). Survives
    /// plugin reload: the starting plugin can still inspect and stop it.
    Session {
        session: MakiId,
        plugin: Arc<str>,
    },
}

/// A shell line, or an argv the plugin built itself so there are no quoting
/// rules to get wrong.
pub(crate) enum JobCommand {
    Shell(String),
    Argv(Vec<String>),
}

impl From<&str> for JobCommand {
    fn from(cmd: &str) -> Self {
        Self::Shell(cmd.to_string())
    }
}

impl JobCommand {
    /// With a {lookup} dir and `PATH`, the program is resolved there instead
    /// of through a child environment that has no `PATH` to search.
    fn build(&self, lookup: Option<(&Path, Option<&OsStr>)>) -> Result<Command, String> {
        let command = match self {
            Self::Shell(cmd) => shell_command(cmd, &SHELL.load()),
            Self::Argv(argv) => {
                let mut command = Command::new(&argv[0]);
                command.args(&argv[1..]);
                command
            }
        };
        let Some((dir, path)) = lookup else {
            return Ok(command);
        };
        let program = command
            .get_program()
            .to_str()
            .ok_or_else(|| format!("{PROGRAM_NOT_UTF8}: {:?}", command.get_program()))?;
        let path = process::find_program_with_path(program, dir, path)
            .ok_or_else(|| format!("{PROGRAM_NOT_FOUND}: {program}"))?;
        let mut resolved = Command::new(path);
        resolved.args(command.get_args());
        Ok(resolved)
    }

    /// Only for `jobinfo` / `joblist` rows: an argv job spawns from the vec,
    /// so nothing ever re-parses this.
    fn display(&self) -> String {
        match self {
            Self::Shell(cmd) => cmd.clone(),
            Self::Argv(argv) => shell_join(argv),
        }
    }
}

pub(crate) enum Redirect {
    /// Piped to a reader, so callbacks and tails see the lines.
    Capture,
    Discard,
    /// The child appends to the file on its own: no reader, no events,
    /// no tail.
    File(PathBuf),
}

impl Redirect {
    fn stdio(&self) -> Result<Stdio, String> {
        match self {
            Self::Capture => Ok(Stdio::piped()),
            Self::Discard => Ok(Stdio::null()),
            Self::File(path) => File::options()
                .create(true)
                .append(true)
                .open(path)
                .map(Stdio::from)
                .map_err(|e| format!("cannot open {}: {e}", path.display())),
        }
    }
}

pub(crate) struct JobSpec {
    pub owner: JobOwner,
    pub cmd: JobCommand,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub env: Option<HashMap<String, String>>,
    /// `env` becomes the whole environment, with nothing inherited from maki,
    /// so a variable the child must not see cannot leak in.
    pub clear_env: bool,
    /// Kill remaining group members once the leader exits, so descendants
    /// cannot outlive the job, and when maki dies. Linux only.
    pub guard: bool,
    /// Stops the process group once it runs out, whatever Lua is doing.
    pub timeout: Option<Duration>,
    pub stdout: Redirect,
    pub stderr: Redirect,
    pub on_stdout: Option<RegistryKey>,
    pub on_stderr: Option<RegistryKey>,
    pub on_exit: Option<RegistryKey>,
    /// Give the job a stdin pipe for `chansend` instead of `/dev/null`.
    pub pipe_stdin: bool,
    /// Other plugins may list and stop this job, so it can appear in a job
    /// picker it does not own. Session scope only.
    pub shared: bool,
    /// The [`Ceiling`] the job was started under, which its callbacks run
    /// under too.
    pub ceiling: Option<Ceiling>,
    /// Longest line a reader hands on. The rest of a longer line is skipped
    /// without being read into memory.
    pub max_line_bytes: u64,
}

impl JobSpec {
    pub(crate) fn new(owner: JobOwner, cmd: impl Into<JobCommand>) -> Self {
        Self {
            owner,
            cmd: cmd.into(),
            name: None,
            cwd: None,
            env: None,
            clear_env: false,
            guard: false,
            timeout: None,
            stdout: Redirect::Capture,
            stderr: Redirect::Capture,
            on_stdout: None,
            on_stderr: None,
            on_exit: None,
            pipe_stdin: false,
            shared: false,
            ceiling: None,
            max_line_bytes: MAX_READ_BYTES,
        }
    }

    /// The cwd is checked before the program lookup and before a redirect
    /// creates its file, so a bad cwd reports itself and leaves nothing behind.
    fn command(&self) -> Result<Command, String> {
        #[cfg(not(target_os = "linux"))]
        if self.guard {
            return Err(GUARD_UNSUPPORTED.into());
        }
        let cwd = self.cwd.as_deref().map(expand_tilde);
        if let Some(dir) = &cwd
            && !dir.is_dir()
        {
            return Err(format!("{CWD_NOT_DIRECTORY}: {}", dir.display()));
        }
        let child_has_path = !self.clear_env
            || self
                .env
                .iter()
                .flat_map(HashMap::keys)
                .any(|name| name == PATH || (cfg!(windows) && name.eq_ignore_ascii_case(PATH)));
        let resolve = |dir: &Path| self.cmd.build(Some((dir, env::var_os(PATH).as_deref())));
        let mut command = match (child_has_path, cwd.as_deref()) {
            (true, _) => self.cmd.build(None),
            (false, Some(dir)) => resolve(dir),
            (false, None) => resolve(&env::current_dir().map_err(|error| error.to_string())?),
        }?;
        // `clear_env` already keeps every key out.
        if !self.clear_env {
            strip_provider_keys(&mut command);
        }
        command
            .stdout(self.stdout.stdio()?)
            .stderr(self.stderr.stdio()?)
            .stdin(if self.pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            });

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe, so it is sound to call in pre_exec.
            unsafe {
                command.pre_exec(|| {
                    rustix::process::setsid()?;
                    Ok(())
                });
            }
        }

        if let Some(dir) = cwd {
            command.current_dir(dir);
        }
        if self.clear_env {
            command.env_clear();
        }
        if let Some(ref env_map) = self.env {
            for (k, v) in env_map {
                command.env(k, v);
            }
        }
        Ok(command)
    }
}

struct JobMeta {
    owner: JobOwner,
    command: String,
    /// A reloaded plugin looks its job up by this instead of matching on the
    /// command string. See [`JobStore::find_named`].
    name: Option<String>,
    pid: u32,
    started: Instant,
    on_stdout: Option<RegistryKey>,
    on_stderr: Option<RegistryKey>,
    on_exit: Option<RegistryKey>,
    /// The way into the child's stdin. Teardown stops it at once, dropping
    /// what is still queued.
    stdin: Option<StdinWriter>,
    /// Session jobs only: lets [`JobStore::list`] answer plugins other than
    /// the owner.
    shared: bool,
    ceiling: Option<Ceiling>,
    /// Locked while a `jobwait` holds it through its [`WaitLease`], which keeps
    /// the pumps off the job until the lease drops.
    events: JobEvents,
    _queue: QueueOwner,
    stdout_tail: VecDeque<String>,
    stderr_tail: VecDeque<String>,
    tail_cap: usize,
    /// The last [`STDERR_TAIL_LINES`] stderr lines, each capped, for the exit
    /// callback. Kept apart from `stderr_tail`, so a small `tail` still feeds
    /// it and one long line cannot make it hold much.
    exit_tail: VecDeque<String>,
    /// Whether the tails ever lost a line, which is what `truncated` answers.
    /// True from the start for a stream sent to a file or dropped, since
    /// nothing ever reaches the tail there and an empty tail is no evidence
    /// the job stayed quiet.
    dropped_output: bool,
    /// Coordinates reaping, signals and timeouts across the job's task and
    /// the deadline.
    reap_state: Arc<ReapState>,
    deadline: Option<AbortOnDropHandle<()>>,
    exit_code: Option<i32>,
    /// Recorded at exit so elapsed time stops counting once the process is gone.
    elapsed_secs: Option<u64>,
    /// Exit event owed to an `on_exit` attached after the process already died,
    /// served once by [`JobStore::next_matching`] as a synthetic event.
    replay_exit: Option<(i32, bool)>,
}

impl JobMeta {
    fn session(&self) -> Option<MakiId> {
        match self.owner {
            JobOwner::Session { session, .. } => Some(session),
            _ => None,
        }
    }

    /// Listed by plugins other than the owner. A session filter always has to
    /// name the job's own session, so sharing never reaches past it.
    fn shared_in(&self, session: Option<MakiId>) -> bool {
        self.shared && session.is_some_and(|s| self.session() == Some(s))
    }

    fn lifecycle_started(&self, job_id: u32) -> Option<(&MakiId, HostEvent<'_>)> {
        job_started_event(job_id, &self.owner, &self.name, &self.command, self.shared)
    }

    fn lifecycle_exit(&self, job_id: u32, code: i32) -> Option<(&MakiId, HostEvent<'_>)> {
        job_exit_event(job_id, &self.owner, code, self.shared)
    }

    /// Owning plugin of a session job. Other owners drop their job on exit, so
    /// only these keep a history worth capping.
    fn session_plugin(&self) -> Option<&Arc<str>> {
        match &self.owner {
            JobOwner::Session { plugin, .. } => Some(plugin),
            _ => None,
        }
    }

    fn stop_stdin(&mut self) {
        if let Some(stdin) = self.stdin.take() {
            stdin.stop();
        }
    }

    fn record_line(&mut self, stdout: bool, line: &str) {
        if !stdout {
            if self.exit_tail.len() >= STDERR_TAIL_LINES {
                self.exit_tail.pop_front();
            }
            self.exit_tail.push_back(cap_stderr_line(line));
        }
        let cap = self.tail_cap;
        if cap == 0 {
            self.dropped_output = true;
            return;
        }
        let tail = if stdout {
            &mut self.stdout_tail
        } else {
            &mut self.stderr_tail
        };
        let evicting = tail.len() >= cap;
        if evicting {
            tail.pop_front();
        }
        tail.push_back(line.to_string());
        self.dropped_output |= evicting;
    }

    fn has_pending(&self) -> bool {
        self.replay_exit.is_some() || !self.events.is_empty()
    }
}

/// What a `jobattach` opts table says about one callback slot.
pub(crate) enum CallbackUpdate {
    Keep,
    Clear,
    Set(RegistryKey),
}

impl CallbackUpdate {
    fn apply(self, lua: &Lua, slot: &mut Option<RegistryKey>) {
        let replacement = match self {
            Self::Keep => return,
            Self::Clear => None,
            Self::Set(key) => Some(key),
        };
        if let Some(old) = mem::replace(slot, replacement) {
            lua.remove_registry_value(old).ok();
        }
    }
}

pub(crate) struct CallbackUpdates {
    pub on_stdout: CallbackUpdate,
    pub on_stderr: CallbackUpdate,
    pub on_exit: CallbackUpdate,
}

pub(crate) struct JobStore {
    jobs: HashMap<u32, JobMeta>,
    next_id: u32,
    /// Id served by the last [`JobStore::next_matching`], so the next scan
    /// starts past it.
    scan_cursor: u32,
    /// Bumped by anything a pump could act on, so pumps park instead of
    /// polling. A `watch`, because each pump keeps its own place in it: a bump
    /// landing while a pump is busy delivering still wakes it afterwards. The
    /// store outlives every pump, each one holds the `Lua` that owns it.
    changed: watch::Sender<()>,
    /// Tasks a [`JobReaper`] reported, reaped on the next access.
    ended: Arc<Mutex<Vec<u64>>>,
    /// Where the `JobStart` / `JobExit` autocmds go, the same request channel
    /// every other host autocmd rides.
    events: Option<EventHandle>,
}

impl JobStore {
    pub fn new(events: Option<EventHandle>) -> Self {
        Self {
            jobs: HashMap::new(),
            next_id: 1,
            scan_cursor: 0,
            changed: watch::Sender::new(()),
            ended: Arc::default(),
            events,
        }
    }

    pub fn reaper(&self) -> JobReaper {
        JobReaper {
            ended: Arc::clone(&self.ended),
            changed: self.changed.clone(),
        }
    }

    /// Kills and forgets the jobs of every task a [`JobReaper`] reported.
    /// Coming late is fine: only the dead scope's own pump delivered its
    /// `Task` jobs, so none of their callbacks can run in between.
    pub fn reap_ended(&mut self, lua: &Lua) {
        let ended = mem::take(&mut *self.ended.lock().unwrap_or_else(PoisonError::into_inner));
        for task in ended {
            let killed = self.kill_owner(lua, &JobOwner::Task(task));
            if !killed.is_empty() {
                tracing::warn!(
                    task,
                    jobs = ?killed,
                    "scope finished with live jobs; they were killed"
                );
            }
        }
    }

    /// Subscribe before the first scan: a change after this point wakes the
    /// next `changed()`, even if it landed before the scan finished.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub fn start(&mut self, spec: JobSpec) -> Result<u32, String> {
        if spec.shared && !matches!(spec.owner, JobOwner::Session { .. }) {
            return Err(SHARED_SCOPE_ERR.to_string());
        }
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut command = spec.command()?;
        let JobSpec {
            owner,
            cmd,
            name,
            stdout,
            stderr,
            on_stdout,
            on_stderr,
            on_exit,
            shared,
            ceiling,
            max_line_bytes,
            timeout,
            #[cfg(target_os = "linux")]
            guard,
            ..
        } = spec;
        #[cfg(target_os = "linux")]
        let lifetime = guard
            .then(|| process::guard::bind(&mut command))
            .transpose()
            .map_err(|e| e.to_string())?;

        let mut child = AsyncCommand::from(command)
            .spawn()
            .map_err(|e| e.to_string())?;
        let pid = child.id().ok_or(NO_PID_ERR)?;
        let stdin = child.stdin.take().map(spawn_stdin_writer);
        let id = self.next_id;
        self.next_id += 1;

        let (mut sender, events, queue) = job_queue(self.changed.clone());
        let readers = [
            child
                .stdout
                .take()
                .map(|out| sender.spawn_reader(out, max_line_bytes, JobEvent::Stdout)),
            child
                .stderr
                .take()
                .map(|err| sender.spawn_reader(err, max_line_bytes, JobEvent::Stderr)),
        ];
        let reap_state = Arc::new(ReapState {
            group: Mutex::new(GroupSignals::new(pid)),
            ..Default::default()
        });
        let stopped = Arc::clone(&reap_state);
        tokio::spawn(async move {
            // The guard's `lifetime` socket must outlive the child, since
            // dropping it stops the job's group: it stays here until the
            // job is reaped.
            #[cfg(target_os = "linux")]
            if lifetime.is_some() {
                let _ = spawn_blocking(move || kill_group_once_leader_exits(pid)).await;
            }
            // Reaping frees the pid, and that pid is the process group
            // `kill_job` signals. The readers only return once every
            // descendant dropped the pipes, so awaiting them first keeps a
            // kill target around for as long as the job is really alive.
            for reader in readers.into_iter().flatten() {
                if let Ok(Err(error)) = reader.await {
                    tracing::warn!(job_id = id, pid, %error, "job output reader failed");
                }
            }
            let code = reap(child, &stopped).await;
            let timed_out = stopped.timed_out.load(Ordering::Acquire);
            sender.send(JobEvent::Exit(code, timed_out)).await;
        });

        let deadline = timeout.map(|timeout| {
            let state = Arc::clone(&reap_state);
            AbortOnDropHandle::new(tokio::spawn(async move {
                sleep(timeout).await;
                off_thread(move || kill_unreaped(&state, true));
            }))
        });

        self.jobs.insert(
            id,
            JobMeta {
                owner,
                command: cmd.display(),
                name,
                shared,
                pid,
                started: Instant::now(),
                on_stdout,
                on_stderr,
                on_exit,
                stdin,
                ceiling,
                events,
                _queue: queue,
                stdout_tail: VecDeque::new(),
                stderr_tail: VecDeque::new(),
                tail_cap: DEFAULT_TAIL,
                exit_tail: VecDeque::new(),
                dropped_output: !matches!(
                    (&stdout, &stderr),
                    (Redirect::Capture, Redirect::Capture)
                ),
                reap_state,
                deadline,
                exit_code: None,
                elapsed_secs: None,
                replay_exit: None,
            },
        );

        let notice = self.jobs.get(&id).and_then(|job| job.lifecycle_started(id));
        self.emit_lifecycle(notice);

        Ok(id)
    }

    pub fn set_tail(&mut self, id: u32, tail: Option<usize>) {
        if let Some(job) = self.jobs.get_mut(&id)
            && let Some(cap) = tail
        {
            job.tail_cap = cap.min(MAX_TAIL_LINES);
        }
    }

    pub fn stdin_writer(
        &self,
        job_id: u32,
        task_id: Option<u64>,
        plugin: &str,
    ) -> Result<StdinWriter, &'static str> {
        let job = self.jobs.get(&job_id).ok_or(JOB_NOT_FOUND_ERR)?;
        if !job.can_access(task_id, plugin) {
            return Err(JOB_NOT_FOUND_ERR);
        }
        job.stdin
            .as_ref()
            .filter(|stdin| stdin.is_open())
            .cloned()
            .ok_or(NO_STDIN_ERR)
    }

    pub fn close_stdin(
        &self,
        job_id: u32,
        task_id: Option<u64>,
        plugin: &str,
    ) -> Result<(), &'static str> {
        self.stdin_writer(job_id, task_id, plugin)
            .map(|stdin| stdin.close())
    }

    pub fn is_empty(&self, owner: &JobOwner) -> bool {
        !self.jobs.values().any(|job| job.owner == *owner)
    }

    pub fn callback_key(&self, job_id: u32, event: &JobEvent) -> Option<&RegistryKey> {
        let meta = self.jobs.get(&job_id)?;
        match event {
            JobEvent::Stdout(_) => meta.on_stdout.as_ref(),
            JobEvent::Stderr(_) => meta.on_stderr.as_ref(),
            JobEvent::Exit(..) => meta.on_exit.as_ref(),
        }
    }

    pub fn ceiling(&self, job_id: u32) -> Option<Ceiling> {
        self.jobs.get(&job_id)?.ceiling.clone()
    }

    /// None for a job this caller can't see, or one another wait holds.
    pub fn lease_events(
        &self,
        job_id: u32,
        task_id: Option<u64>,
        plugin: &str,
    ) -> Option<WaitLease> {
        let job = self.jobs.get(&job_id)?;
        if !job.can_access(task_id, plugin) {
            return None;
        }
        Some(WaitLease {
            rx: Arc::clone(&job.events.rx).try_lock_owned().ok()?,
            queue: Arc::clone(&job.events.queue),
            _wake: WakePumps(self.changed.clone()),
        })
    }

    /// Pop one queued event. Deliberately one at a time: a batch pulled into
    /// a caller-owned buffer is lost if that caller is dropped mid-delivery,
    /// and with it the tail and exit code the event carries.
    pub fn next_event(&mut self, owner: &JobOwner) -> Option<(u32, JobEvent)> {
        self.next_matching(|job| job.owner == *owner)
    }

    /// Jobs the host pumps that hold events: plugin-owned ones and
    /// session-owned ones, which outlive the task that started them. The
    /// host delivers each on a task of its own.
    pub fn plugin_jobs_with_events(&self) -> Vec<u32> {
        self.jobs
            .iter()
            .filter(|(_, job)| {
                matches!(job.owner, JobOwner::Plugin(_) | JobOwner::Session { .. })
                    && job.has_pending()
            })
            .map(|(&id, _)| id)
            .collect()
    }

    /// Pop one queued event of {job_id}, a replayed exit first.
    pub fn next_event_of(&mut self, job_id: u32) -> Option<JobEvent> {
        let job = self.jobs.get_mut(&job_id)?;
        if let Some((code, timed_out)) = job.replay_exit.take() {
            return Some(JobEvent::Exit(code, timed_out));
        }
        job.events.try_recv()
    }

    /// Round-robins over the jobs holding events: taking the first match every
    /// time would let a job printing faster than we deliver starve the rest.
    fn next_matching(&mut self, pred: impl Fn(&JobMeta) -> bool) -> Option<(u32, JobEvent)> {
        let mut past_cursor = None;
        let mut lowest = None;
        for (&id, job) in &self.jobs {
            if !pred(job) || !job.has_pending() {
                continue;
            }
            if id > self.scan_cursor {
                past_cursor = Some(past_cursor.map_or(id, |seen: u32| seen.min(id)));
            }
            lowest = Some(lowest.map_or(id, |seen: u32| seen.min(id)));
        }
        let id = past_cursor.or(lowest)?;
        self.scan_cursor = id;
        Some((id, self.next_event_of(id)?))
    }

    pub fn record_event(&mut self, job_id: u32, event: &JobEvent) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        match event {
            JobEvent::Stdout(line) => job.record_line(true, &line.text),
            JobEvent::Stderr(line) => job.record_line(false, &line.text),
            // Termination is [`Self::complete`]'s business: it owns
            // `exit_code` and runs once per job.
            JobEvent::Exit(..) => {}
        }
    }

    /// The exit callback's stderr tail. Read it before [`Self::complete`] can
    /// release the job.
    pub fn exit_stderr(&self, job_id: u32) -> Vec<String> {
        self.jobs
            .get(&job_id)
            .map(|job| job.exit_tail.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Session-owned jobs stay inspectable after exit. Task/plugin jobs are
    /// removed the way they always were.
    pub fn complete(&mut self, lua: &Lua, job_id: u32, code: i32) {
        // A replayed exit reaches here a second time: the job is already
        // booked, only the callbacks the replay just used need releasing.
        if self
            .jobs
            .get(&job_id)
            .is_none_or(|job| job.exit_code.is_some())
        {
            if let Some(job) = self.jobs.get_mut(&job_id) {
                drop_callbacks(lua, job);
            }
            return;
        }
        let notice = self.jobs[&job_id].lifecycle_exit(job_id, code);
        self.emit_lifecycle(notice);
        let job = self.jobs.get_mut(&job_id).expect("the job is still here");
        job.exit_code = Some(code);
        job.deadline = None;
        job.elapsed_secs = Some(job.started.elapsed().as_secs());
        job.stop_stdin();
        let session_plugin = job.session_plugin().cloned();
        drop_callbacks(lua, job);
        match session_plugin {
            Some(plugin) => self.evict_completed(lua, &plugin),
            None => self.finish(lua, job_id),
        }
    }

    /// Cap the exited session jobs {plugin} keeps, dropping the oldest ids
    /// first, so a chatty plugin only ever evicts its own history. Scanning
    /// `jobs` beats keeping a second list in sync with it.
    fn evict_completed(&mut self, lua: &Lua, plugin: &str) {
        let mut exited: Vec<u32> = self
            .jobs
            .iter()
            .filter(|(_, job)| {
                job.exit_code.is_some()
                    && job
                        .session_plugin()
                        .is_some_and(|owner| owner.as_ref() == plugin)
            })
            .map(|(&id, _)| id)
            .collect();
        if exited.len() <= MAX_COMPLETED_SESSION_JOBS {
            return;
        }
        exited.sort_unstable();
        for oldest in &exited[..exited.len() - MAX_COMPLETED_SESSION_JOBS] {
            self.remove(lua, *oldest, false);
        }
    }

    pub fn kill_session(&mut self, lua: &Lua, session: MakiId) {
        let ids: Vec<u32> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.session() == Some(session))
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.remove(lua, id, true);
        }
    }

    /// Drop Lua callbacks for session jobs started by {plugin} without
    /// killing the process. Used on plugin unload/reload.
    pub fn detach_plugin_callbacks(&mut self, lua: &Lua, plugin: &str) {
        for job in self.jobs.values_mut() {
            if let JobOwner::Session {
                plugin: owner_plugin,
                ..
            } = &job.owner
                && owner_plugin.as_ref() == plugin
            {
                drop_callbacks(lua, job);
            }
        }
    }

    /// Re-arm callbacks on an existing job, the way a reloaded plugin picks up
    /// a session job it started before. An `on_exit` attached to an already
    /// exited job is owed a replay, queued rather than fired inline so the
    /// attaching plugin finishes its own setup first.
    pub fn attach(
        &mut self,
        lua: &Lua,
        job_id: u32,
        task_id: Option<u64>,
        plugin: &str,
        updates: CallbackUpdates,
    ) -> bool {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return false;
        };
        if !job.can_access(task_id, plugin) {
            return false;
        }
        if matches!(updates.on_exit, CallbackUpdate::Set(_)) {
            job.replay_exit = job
                .exit_code
                .map(|code| (code, job.reap_state.timed_out.load(Ordering::Acquire)));
            self.changed.send_replace(());
        }
        updates.on_stdout.apply(lua, &mut job.on_stdout);
        updates.on_stderr.apply(lua, &mut job.on_stderr);
        updates.on_exit.apply(lua, &mut job.on_exit);
        true
    }

    pub fn snapshot(&self, job_id: u32, task_id: Option<u64>, plugin: &str) -> Option<JobSnapshot> {
        let job = self.jobs.get(&job_id)?;
        job.can_access(task_id, plugin)
            .then(|| JobSnapshot::from_job(job_id, job, true))
    }

    /// Id of the live job this plugin can see holding `name`. An exited job
    /// keeps its name on the row but stops answering here, so a plugin that
    /// adopts by name restarts a job that died instead of taking over its id.
    pub fn find_named(&self, name: &str, task_id: Option<u64>, plugin: &str) -> Option<u32> {
        self.jobs
            .iter()
            .find(|(_, job)| {
                job.exit_code.is_none()
                    && job.name.as_deref() == Some(name)
                    && job.can_access(task_id, plugin)
            })
            .map(|(&id, _)| id)
    }

    /// List jobs this plugin can see. Task and plugin jobs leave the map on
    /// exit; session-owned jobs stay so exited ids stay findable. Tails live
    /// on `snapshot` / `jobinfo`. A session filter only ever widens to the
    /// session's shared jobs, so a plugin still never reads another's
    /// private command lines.
    pub fn list(
        &self,
        session: Option<MakiId>,
        task_id: Option<u64>,
        plugin: &str,
    ) -> Vec<JobSnapshot> {
        self.jobs
            .iter()
            .filter(|(_, job)| job.can_access(task_id, plugin) || job.shared_in(session))
            .filter(|(_, job)| session.is_none_or(|s| job.session() == Some(s)))
            .map(|(&id, job)| JobSnapshot::from_job(id, job, false))
            .collect()
    }

    /// Drop an exited job this plugin can see. Running jobs are left alone.
    pub fn forget(&mut self, lua: &Lua, job_id: u32, task_id: Option<u64>, plugin: &str) {
        let Some(job) = self.jobs.get(&job_id) else {
            return;
        };
        if !job.can_access(task_id, plugin) || job.exit_code.is_none() {
            return;
        }
        self.remove(lua, job_id, false);
    }

    /// A plugin may stop another plugin's shared job only by naming the job's
    /// session, the same match [`Self::list`] uses to show it. A job this
    /// plugin owns needs no session, but a session it does name must still be
    /// the job's own, so an id from another session cannot be stopped by
    /// accident.
    pub fn kill(
        &mut self,
        job_id: u32,
        task_id: Option<u64>,
        plugin: &str,
        session: Option<MakiId>,
    ) {
        if let Some(job) = self.jobs.get_mut(&job_id) {
            let owned = job.can_access(task_id, plugin)
                && session.is_none_or(|s| job.session().is_none_or(|js| js == s));
            if owned || job.shared_in(session) {
                job.deadline = None;
                job.stop_stdin();
                kill_job(job);
            }
        }
    }

    /// Fires the `JobStart` / `JobExit` autocmd a lifecycle notice carries,
    /// the way every other host event goes out.
    fn emit_lifecycle(&self, notice: Option<(&MakiId, HostEvent<'_>)>) {
        if let (Some(events), Some((session, event))) = (&self.events, notice) {
            events.fire(Some(session), event);
        }
    }

    pub fn kill_owner(&mut self, lua: &Lua, owner: &JobOwner) -> Vec<u32> {
        let ids = self
            .jobs
            .iter()
            .filter_map(|(&id, job)| (job.owner == *owner).then_some(id))
            .collect::<Vec<_>>();
        for id in &ids {
            self.remove(lua, *id, true);
        }
        ids
    }

    pub fn finish(&mut self, lua: &Lua, job_id: u32) {
        self.remove(lua, job_id, false);
    }

    fn remove(&mut self, lua: &Lua, job_id: u32, kill: bool) {
        if let Some(mut job) = self.jobs.remove(&job_id) {
            job.stop_stdin();
            if kill {
                kill_job(&job);
            }
            // A killed or forgotten job never runs [`Self::complete`], so the
            // autocmd pair would be left without a close; already-booked exits
            // were reported there.
            if job.exit_code.is_none() {
                self.emit_lifecycle(job.lifecycle_exit(job_id, JOB_KILLED_EXIT_CODE));
            }
            drop_callbacks(lua, &mut job);
            self.changed.send_replace(());
        }
    }

    fn kill_all(&mut self) {
        for job in self.jobs.values_mut() {
            job.stop_stdin();
            kill_job(job);
        }
    }
}

impl Drop for JobStore {
    fn drop(&mut self) {
        self.kill_all();
    }
}

/// A `jobwait`'s exclusive hold on one job's events: the lock on the job's
/// receiver, so the pumps cannot read it until the lease drops.
pub(crate) struct WaitLease {
    rx: OwnedMutexGuard<UnboundedReceiver<JobEvent>>,
    queue: Arc<JobQueue>,
    /// Declared after `rx`, since fields drop in order: the pumps are woken
    /// only once the receiver is free again.
    _wake: WakePumps,
}

impl WaitLease {
    pub async fn recv(&mut self) -> Option<JobEvent> {
        let event = self.rx.recv().await?;
        self.queue.popped(&event);
        Some(event)
    }
}

/// The GC runs this when it frees a coroutine parked in `jobwait`, so it
/// must stay Lua-free. The bump wakes a parked pump for the events the wait
/// left queued.
struct WakePumps(watch::Sender<()>);

impl Drop for WakePumps {
    fn drop(&mut self) {
        self.0.send_replace(());
    }
}

/// Hands a finished task's jobs to the store. A scope can end inside a GC
/// sweep, where neither the store nor the VM is in reach, so it leaves the
/// task here and [`JobStore::reap_ended`] does the rest.
pub(crate) struct JobReaper {
    ended: Arc<Mutex<Vec<u64>>>,
    changed: watch::Sender<()>,
}

impl JobReaper {
    pub fn task_ended(&self, task_id: u64) {
        self.ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task_id);
        self.changed.send_replace(());
    }
}

pub(crate) struct JobSnapshot {
    pub id: u32,
    pub command: String,
    pub name: Option<String>,
    pub session: Option<MakiId>,
    pub pid: u32,
    pub elapsed_secs: u64,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout_lines: Vec<String>,
    pub stderr_lines: Vec<String>,
    /// Some output never reached the tails, so what they hold is a window
    /// onto a longer stream.
    pub dropped_output: bool,
}

impl JobSnapshot {
    fn from_job(id: u32, job: &JobMeta, tails: bool) -> Self {
        Self {
            id,
            command: job.command.clone(),
            name: job.name.clone(),
            session: job.session(),
            pid: job.pid,
            elapsed_secs: job
                .elapsed_secs
                .unwrap_or_else(|| job.started.elapsed().as_secs()),
            exit_code: job.exit_code,
            timed_out: job.reap_state.timed_out.load(Ordering::Acquire),
            stdout_lines: if tails {
                job.stdout_tail.iter().cloned().collect()
            } else {
                Vec::new()
            },
            stderr_lines: if tails {
                job.stderr_tail.iter().cloned().collect()
            } else {
                Vec::new()
            },
            dropped_output: job.dropped_output,
        }
    }
}

impl JobMeta {
    fn can_access(&self, task_id: Option<u64>, plugin: &str) -> bool {
        match &self.owner {
            JobOwner::Task(owner_id) => task_id == Some(*owner_id),
            JobOwner::Plugin(owner_plugin) => owner_plugin.as_ref() == plugin,
            JobOwner::Session {
                plugin: owner_plugin,
                ..
            } => owner_plugin.as_ref() == plugin,
        }
    }
}

fn drop_callbacks(lua: &Lua, job: &mut JobMeta) {
    for key in [&mut job.on_stdout, &mut job.on_stderr, &mut job.on_exit]
        .into_iter()
        .filter_map(Option::take)
    {
        lua.remove_registry_value(key).ok();
    }
}

/// The bytes a job may have queued, as permits. Readers take a line's bytes
/// before sending it and park once [`JOB_QUEUE_BYTES`] are out, until
/// consumers have given [`JOB_QUEUE_RESUME`] back. Dropping the job closes
/// the semaphore, which frees them even while a `jobwait` lease keeps the
/// pump off a job whose waiter is not draining.
struct JobQueue {
    bytes: Arc<Semaphore>,
}

impl Default for JobQueue {
    fn default() -> Self {
        Self {
            bytes: Arc::new(Semaphore::new(JOB_QUEUE_BYTES)),
        }
    }
}

impl JobQueue {
    fn popped(&self, event: &JobEvent) {
        self.bytes.add_permits(permits(event) as usize);
    }
}

/// Capped at one run: a parked reader keeps the run it waited for, so a line
/// costing more than the half left to the other reader could never fit.
fn permits(event: &JobEvent) -> u32 {
    (queued_bytes(event) as u32).min(JOB_QUEUE_RESUME)
}

/// What an event holds in the queue. The fixed part keeps a flood of empty
/// lines from queueing without bound, as `read_line_page` charges per line.
fn queued_bytes(event: &JobEvent) -> usize {
    size_of::<JobEvent>()
        + match event {
            JobEvent::Stdout(line) | JobEvent::Stderr(line) => line.text.len(),
            JobEvent::Exit(..) => 0,
        }
}

/// A job's receiving end. Taking an event through it settles that event's
/// bytes with the [`JobQueue`], so no consumer can forget to and leave the
/// readers waiting on a queue that is long drained.
///
/// A [`WaitLease`] holds the receiver's lock while a `jobwait` reads, and the
/// pumps find it locked and leave the job alone.
pub(crate) struct JobEvents {
    rx: Arc<AsyncMutex<UnboundedReceiver<JobEvent>>>,
    queue: Arc<JobQueue>,
}

impl JobEvents {
    fn try_recv(&self) -> Option<JobEvent> {
        let event = self.rx.try_lock().ok()?.try_recv().ok()?;
        self.queue.popped(&event);
        Some(event)
    }

    /// A leased receiver counts as empty, as it does for [`Self::try_recv`]:
    /// what is queued there is the wait's to take.
    fn is_empty(&self) -> bool {
        self.rx.try_lock().ok().is_none_or(|rx| rx.is_empty())
    }
}

struct QueueOwner(Arc<JobQueue>);

impl Drop for QueueOwner {
    fn drop(&mut self) {
        self.0.bytes.close();
    }
}

/// The sending, receiving and owning ends of one job's queue.
fn job_queue(changed: watch::Sender<()>) -> (JobEventSender, JobEvents, QueueOwner) {
    let (tx, rx) = unbounded_channel();
    let queue = Arc::new(JobQueue::default());
    let sender = JobEventSender {
        tx,
        queue: Arc::clone(&queue),
        changed,
        reserve: None,
    };
    let events = JobEvents {
        rx: Arc::new(AsyncMutex::new(rx)),
        queue: Arc::clone(&queue),
    };
    (sender, events, QueueOwner(queue))
}

struct JobEventSender {
    tx: UnboundedSender<JobEvent>,
    queue: Arc<JobQueue>,
    changed: watch::Sender<()>,
    /// The run a parked reader waited for, spent line by line. Given back
    /// when the reader ends.
    reserve: Option<OwnedSemaphorePermit>,
}

/// Each reader starts without a reserve: permits are per reader.
impl Clone for JobEventSender {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            queue: Arc::clone(&self.queue),
            changed: self.changed.clone(),
            reserve: None,
        }
    }
}

impl JobEventSender {
    /// Returns false once the job is gone, so the reader can stop.
    async fn send(&mut self, event: JobEvent) -> bool {
        let cost = permits(&event);
        loop {
            if let Some(spent) = self
                .reserve
                .as_mut()
                .and_then(|run| run.split(cost as usize))
            {
                spent.forget();
                break;
            }
            match self.queue.bytes.try_acquire_many(cost) {
                Ok(taken) => {
                    taken.forget();
                    break;
                }
                // The job is gone, so nothing drains the queue and parking
                // would never end. What is left runs to EOF unbounded; a
                // dropped receiver fails the send below.
                Err(TryAcquireError::Closed) => break,
                Err(TryAcquireError::NoPermits) => {}
            }
            // Parks until a whole run is free and keeps it: one wake per
            // drained run instead of one per line, and nothing handed back
            // for the other stream's reader to race for. The leftover goes
            // back first: kept through the park, it plus the other reader's
            // idle run could leave the pool one line short of a run for good.
            self.reserve = None;
            if let Ok(run) = Arc::clone(&self.queue.bytes)
                .acquire_many_owned(JOB_QUEUE_RESUME)
                .await
            {
                self.reserve = Some(run);
            }
        }
        self.tx
            .send(event)
            .inspect(|()| self.changed.send_replace(()))
            .is_ok()
    }

    /// A reader of its own that sends the lines of a piped {stream} as
    /// {event}s until it ends or the job is gone.
    fn spawn_reader(
        &self,
        stream: impl AsyncRead + Unpin + Send + 'static,
        max_line_bytes: u64,
        event: fn(Line) -> JobEvent,
    ) -> JoinHandle<IoResult<()>> {
        let mut sender = self.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(READER_BUF_SIZE, stream);
            let mut cutter = LineCutter::new(Some(max_line_bytes), true);
            loop {
                let buf = reader.fill_buf().await?;
                let line = if buf.is_empty() {
                    let Some(last) = cutter.finish()? else {
                        return Ok(());
                    };
                    last
                } else {
                    let (consumed, line) = cutter.feed(buf)?;
                    reader.consume(consumed);
                    let Some(line) = line else { continue };
                    line
                };
                if !sender.send(event(line)).await {
                    return Ok(());
                }
            }
        })
    }
}

/// What a message holds in the stdin queue. The fixed part keeps a flood of
/// empty sends from queueing without bound, as [`queued_bytes`] does for
/// output. The cap lets a message bigger than the whole queue wait for it to
/// drain, instead of waiting for room that can never exist.
fn stdin_permits(len: usize) -> u32 {
    (size_of::<Vec<u8>>() + len).min(STDIN_QUEUE_BYTES) as u32
}

/// The way into a child's stdin. Writes run on a task of their own, so a
/// send returns once its data is queued instead of waiting for the child to
/// read it. Each send queues one whole message, so two sends never
/// interleave, and a send dropped while it waits for room has queued nothing.
/// [`STDIN_QUEUE_BYTES`] bounds what waits unread, through permits the writer
/// hands back as it writes.
#[derive(Clone)]
pub(crate) struct StdinWriter {
    /// `None` ends stdin once everything queued before it is written.
    tx: UnboundedSender<Option<Vec<u8>>>,
    room: Arc<Semaphore>,
    writer: AbortHandle,
}

impl StdinWriter {
    /// Queues {data} once the queue has room for it. Fails once stdin is
    /// closed or stopped, or the child closes its stdin or exits.
    pub(crate) async fn send(&self, data: Vec<u8>) -> Result<usize, &'static str> {
        let len = data.len();
        self.room
            .acquire_many(stdin_permits(len))
            .await
            .map_err(|_| STDIN_CLOSED_ERR)?
            .forget();
        self.tx.send(Some(data)).map_err(|_| STDIN_CLOSED_ERR)?;
        Ok(len)
    }

    /// Ends stdin after what is already queued. Closing the room fails every
    /// waiting and later send, so nothing lands behind the end.
    fn close(&self) {
        self.room.close();
        let _ = self.tx.send(None);
    }

    fn is_open(&self) -> bool {
        !self.room.is_closed()
    }

    /// Ends stdin now, for a job that is being killed or is already gone.
    /// Whatever is still queued is dropped.
    fn stop(&self) {
        self.room.close();
        self.writer.abort();
    }
}

fn spawn_stdin_writer(mut stdin: impl AsyncWrite + Unpin + Send + 'static) -> StdinWriter {
    let (tx, mut rx) = unbounded_channel::<Option<Vec<u8>>>();
    let room = Arc::new(Semaphore::new(STDIN_QUEUE_BYTES));
    let freed = Arc::clone(&room);
    let task = tokio::spawn(async move {
        while let Some(Some(data)) = rx.recv().await {
            if stdin.write_all(&data).await.is_err() {
                break;
            }
            freed.add_permits(stdin_permits(data.len()) as usize);
        }
        // A child that closed its stdin must not leave sends waiting for room.
        freed.close();
        let _ = stdin.shutdown().await;
    });
    StdinWriter {
        tx,
        room,
        writer: task.abort_handle(),
    }
}

/// The reap lock protects pid ownership through each signal. Status reads stay
/// independent so a slow platform kill cannot block the Lua thread.
#[derive(Default)]
struct ReapState {
    group: Mutex<GroupSignals>,
    timed_out: AtomicBool,
}

impl ReapState {
    /// A panic elsewhere must not block a reap or a kill.
    fn lock(&self) -> MutexGuard<'_, GroupSignals> {
        self.group.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for the leader to exit without reaping it, so its pid keeps naming
    /// the group while a kill may still need it. The wait blocks, hence the
    /// blocking pool: a kill never waits on the child, and the lock is free.
    #[cfg(unix)]
    async fn await_exit(&self) {
        let pid = self.lock().id();
        if !matches!(
            spawn_blocking(move || process::wait_without_reaping(pid)).await,
            Ok(true)
        ) {
            tracing::warn!(
                pid,
                "maki cannot wait for the job without reaping it, so a stop cannot kill it"
            );
        }
    }
}

/// Waits for {child} to exit and reaps it, so no kill can hit a pid the kernel
/// already handed on. On Unix the exit is awaited without the reap first, so
/// the pid keeps naming the group until every kill has finished, and only
/// then are the signals stopped: the lock is never held across the wait.
/// Elsewhere there is no wait without a reap, so the signals stop only once
/// the wait returns, as before. tokio closes the process handle as the wait
/// returns, which leaves a short window where a kill can name a reused pid.
async fn reap(mut child: Child, state: &ReapState) -> i32 {
    #[cfg(unix)]
    {
        state.await_exit().await;
        state.lock().disable();
    }
    let code = child
        .wait()
        .await
        .ok()
        .and_then(|status| status.code())
        .unwrap_or(JOB_KILLED_EXIT_CODE);
    #[cfg(not(unix))]
    state.lock().disable();
    code
}

/// A descendant that closed its output keeps no reader open, so it can
/// outlive the leader unseen. Only the job's own task reaps the leader, and
/// has not yet, so the group is still the right target.
#[cfg(target_os = "linux")]
fn kill_group_once_leader_exits(pid: u32) {
    if process::wait_without_reaping(pid) {
        process::kill_group(pid);
    }
}

/// A reaped pid can identify another process. Hold the lock until the signal
/// completes so [`reap`] cannot release the pid first.
fn kill_unreaped(state: &ReapState, timed_out: bool) {
    let reaped = state.lock();
    if reaped.is_enabled() {
        #[cfg(unix)]
        let timed_out = timed_out && !process::exited_without_reaping(reaped.id());
        if timed_out {
            state.timed_out.store(true, Ordering::Release);
        }
        reaped.kill();
    }
}

/// On Windows the kill waits for taskkill, which must not hold the Lua thread.
fn kill_job(job: &JobMeta) {
    let state = Arc::clone(&job.reap_state);
    #[cfg(windows)]
    off_thread(move || kill_unreaped(&state, false));
    #[cfg(not(windows))]
    kill_unreaped(&state, false);
}

/// Fire the job's Lua callback for {event} (if any) and mark the job
/// dead on exit. Shared by `jobwait` and the async dispatch loop so
/// both deliver events identically. The stderr tail an exit callback gets is
/// read before the exit releases the job.
///
/// The callback runs through `call_async`, in a coroutine of its own, so it
/// may suspend (the `maki.fs.*` helpers park on `spawn_blocking`). Resumed
/// inline from a poll loop, it would die with "attempt to yield across
/// metamethod / C-call boundary" on its first suspension.
pub(crate) async fn deliver_job_event(lua: &Lua, job_id: u32, event: &JobEvent) -> LuaResult<()> {
    let (callback, ceiling, stderr_tail) = with_jobs(lua, |store| {
        store.record_event(job_id, event);
        let callback = store
            .callback_key(job_id, event)
            .and_then(|key| lua.registry_value::<Function>(key).ok());
        let ceiling = store.ceiling(job_id);
        let tail = match event {
            JobEvent::Exit(..) if callback.is_some() => store.exit_stderr(job_id),
            _ => Vec::new(),
        };
        if let JobEvent::Exit(code, _) = event {
            store.complete(lua, job_id, *code);
        }
        (callback, ceiling, tail)
    });
    match callback {
        Some(callback) => {
            Narrowed::under(
                lua,
                ceiling,
                call_back(lua, callback, job_id, event, stderr_tail),
            )
            .await
        }
        None => Ok(()),
    }
}

/// Neovim's `(job_id, data, event)`, then the line's byte count before any
/// cut, or for an exit whether the deadline stopped it and the stderr tail.
async fn call_back(
    lua: &Lua,
    callback: Function,
    job_id: u32,
    event: &JobEvent,
    stderr_tail: Vec<String>,
) -> LuaResult<()> {
    let (line, stream) = match event {
        JobEvent::Stdout(line) => (line, STDOUT_STREAM),
        JobEvent::Stderr(line) => (line, STDERR_STREAM),
        JobEvent::Exit(code, timed_out) => {
            return callback
                .call_async((job_id, *code, EXIT_EVENT, *timed_out, stderr_tail))
                .await;
        }
    };
    let text = lua.create_string(&line.text)?;
    callback
        .call_async((job_id, text, stream, line.bytes))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::api::r#fn::create_fn_table;
    #[cfg(unix)]
    use crate::api::fs::LINE_CUT_MARKER;
    #[cfg(unix)]
    use crate::plugin_permissions::PluginPermissions;
    use crate::runtime::Request;
    use crate::test_support::runtime;
    use futures::FutureExt;
    use maki_providers::process::{STDERR_LINE_BYTES, STDERR_TRUNCATED};
    use mlua::Table;
    #[cfg(unix)]
    use std::fs::{self, Permissions};
    use std::future::pending;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::pin::pin;
    use std::sync::mpsc::sync_channel;
    use std::thread;
    use std::time::Duration;
    use test_case::test_case;
    use tokio::io::{AsyncReadExt, DuplexStream, duplex};
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::time::timeout;

    const TEST_PLUGIN: &str = "test-plugin";
    const JOB_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
    const JOB_POLL_INTERVAL: Duration = Duration::from_millis(10);
    /// What the in-memory child's pipe holds before a write waits, like an
    /// OS pipe buffer.
    const PIPE_BYTES: usize = 64 * 1024;
    /// Bigger than the pipe, so a waiting send is not written in one go.
    const WAITING_BYTES: usize = 3 * PIPE_BYTES;
    const FULL_QUEUE_WAITS: &str = "a send must wait while the queue is full";
    #[cfg(unix)]
    const EXIT_WITHOUT_REAP: &str =
        "an exit event must mean the child was reaped, or a later kill can signal a recycled pid";
    const NEVER_EXITED: &str = "job never reported its exit";
    #[cfg(unix)]
    const GROUP_SURVIVED: &str = "the job's process group outlived the kill";
    #[cfg(unix)]
    const NEVER_ENDS: &str = "sleep 30";
    #[cfg(unix)]
    const PRINTS_ENV: &str = "env";
    #[cfg(unix)]
    const KEPT_VARIABLE: (&str, &str) = ("MAKI_JOB_ENV", "kept");
    #[cfg(unix)]
    const JOB_SHELL: &str = "bash";
    #[cfg(unix)]
    const SHELL_MODE: u32 = 0o700;
    #[cfg(unix)]
    const SELECTED_SHELL: &str = "the shell selected from the invoking path";
    #[cfg(target_os = "linux")]
    const ZOMBIE: char = 'Z';
    /// Exits only after the test writes `@GO@`, so it can neither exit nor be
    /// reaped before the test holds the lock.
    #[cfg(target_os = "linux")]
    const EXITS_ONCE_TOLD: &str = "until [ -e '@GO@' ]; do sleep 0.01; done";
    #[cfg(target_os = "linux")]
    const GO_MARKER: &str = "go";
    /// Keeps a `sleep` that closed all its output, and prints its pid.
    #[cfg(target_os = "linux")]
    const LEFT_ITS_OUTPUT: &str = "sleep 30 >/dev/null 2>&1 </dev/null & echo $!";
    /// Keeps a `sleep` that still holds the job's output, and prints its pid.
    #[cfg(target_os = "linux")]
    const KEPT_ITS_OUTPUT: &str = "sleep 30 & echo $!";
    const MISSING_PROGRAM: &str = "nonexistent_program_xyz";
    const CALLBACK_LINE: &str = "output";
    const CUT_LINE_BYTES: u64 = 4096;

    /// Pull events until {id} reports its exit, so assertions run against a
    /// job that is certainly done.
    fn recv_within(lease: &mut WaitLease, limit: Duration) -> Option<JobEvent> {
        runtime()
            .block_on(async { timeout(limit, lease.recv()).await })
            .ok()
            .flatten()
    }

    fn senders_gone(lease: &WaitLease) -> bool {
        lease.rx.is_closed()
    }

    fn collect_until_exit(
        id: u32,
        mut next: impl FnMut() -> Option<(u32, JobEvent)>,
    ) -> Vec<(u32, JobEvent)> {
        let deadline = Instant::now() + JOB_EXIT_TIMEOUT;
        let mut events = Vec::new();
        loop {
            while let Some(event) = next() {
                events.push(event);
            }
            if events
                .iter()
                .any(|(job_id, event)| *job_id == id && matches!(event, JobEvent::Exit(..)))
            {
                return events;
            }
            assert!(Instant::now() < deadline, "{NEVER_EXITED}");
            thread::sleep(JOB_POLL_INTERVAL);
        }
    }

    #[cfg(unix)]
    fn stdout_of(events: &[(u32, JobEvent)]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|(_, event)| match event {
                JobEvent::Stdout(line) => Some(line.text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn make_store() -> JobStore {
        JobStore::new(None)
    }

    fn next_plugin_event(store: &mut JobStore) -> Option<(u32, JobEvent)> {
        let id = *store.plugin_jobs_with_events().iter().min()?;
        store.next_event_of(id).map(|event| (id, event))
    }

    fn task_owner(id: u64) -> JobOwner {
        JobOwner::Task(id)
    }

    fn plugin_owner() -> JobOwner {
        JobOwner::Plugin(Arc::from(TEST_PLUGIN))
    }

    fn session_owner(session: MakiId) -> JobOwner {
        JobOwner::Session {
            session,
            plugin: Arc::from(TEST_PLUGIN),
        }
    }

    fn stub_job(
        owner: JobOwner,
        on_stdout: Option<RegistryKey>,
        on_exit: Option<RegistryKey>,
    ) -> JobMeta {
        let (_, events, queue) = job_queue(watch::Sender::new(()));
        JobMeta {
            owner,
            command: String::new(),
            name: None,
            pid: 0,
            started: Instant::now(),
            on_stdout,
            on_stderr: None,
            on_exit,
            stdin: None,
            shared: false,
            ceiling: None,
            events,
            _queue: queue,
            stdout_tail: VecDeque::new(),
            stderr_tail: VecDeque::new(),
            tail_cap: DEFAULT_TAIL,
            exit_tail: VecDeque::new(),
            dropped_output: false,
            reap_state: Arc::new(ReapState::default()),
            deadline: None,
            exit_code: None,
            elapsed_secs: None,
            replay_exit: None,
        }
    }

    /// `start` spawns the job's tasks onto the runtime it is called in.
    fn start_job(store: &mut JobStore, spec: JobSpec) -> u32 {
        let _runtime = runtime().enter();
        store.start(spec).unwrap()
    }

    fn start_echo(store: &mut JobStore) -> u32 {
        start_job(store, JobSpec::new(task_owner(1), "echo hello"))
    }

    /// The in-memory child waits for the test to read, so the queue stays full.
    async fn full_pipe(byte: u8) -> (StdinWriter, DuplexStream) {
        let (child_stdin, child_reads) = duplex(PIPE_BYTES);
        let writer = spawn_stdin_writer(child_stdin);
        assert_eq!(
            writer.send(vec![byte; STDIN_QUEUE_BYTES]).await,
            Ok(STDIN_QUEUE_BYTES)
        );
        (writer, child_reads)
    }

    #[cfg(unix)]
    fn start_piped(store: &mut JobStore, owner: JobOwner, command: &str) -> u32 {
        start_job(
            store,
            JobSpec {
                pipe_stdin: true,
                ..JobSpec::new(owner, command)
            },
        )
    }

    #[test]
    fn a_send_waiting_for_room_resumes_once_the_child_reads() {
        runtime().block_on(async {
            let (writer, mut child) = full_pipe(0).await;
            let mut first = pin!(writer.send(vec![1; WAITING_BYTES]));
            let mut second = pin!(writer.send(vec![2; WAITING_BYTES]));
            assert!(
                first.as_mut().now_or_never().is_none(),
                "{FULL_QUEUE_WAITS}"
            );
            assert!(
                second.as_mut().now_or_never().is_none(),
                "{FULL_QUEUE_WAITS}"
            );

            let mut received = vec![0; STDIN_QUEUE_BYTES + 2 * WAITING_BYTES];
            let (sent, read) = tokio::join!(
                async { (first.await, second.await) },
                child.read_exact(&mut received),
            );

            assert_eq!(sent, (Ok(WAITING_BYTES), Ok(WAITING_BYTES)));
            read.unwrap();
            let waited = &received[STDIN_QUEUE_BYTES..];
            let whole = |sent: &[u8]| sent.iter().all(|&byte| byte == sent[0]);
            assert!(
                waited.chunks(WAITING_BYTES).all(whole)
                    && waited.contains(&1)
                    && waited.contains(&2),
                "each send must arrive whole"
            );
        });
    }

    /// Cancelling a tool call drops its waiting `chansend`. The pipe must
    /// stay usable, with nothing of the dropped message in it.
    #[test]
    fn a_send_dropped_while_waiting_queues_nothing() {
        runtime().block_on(async {
            let (writer, mut child) = full_pipe(0).await;
            {
                let mut dropped = pin!(writer.send(vec![1; WAITING_BYTES]));
                assert!(
                    dropped.as_mut().now_or_never().is_none(),
                    "{FULL_QUEUE_WAITS}"
                );
            }

            let mut received = vec![0; STDIN_QUEUE_BYTES + 1];
            let (sent, read) = tokio::join!(writer.send(vec![2]), child.read_exact(&mut received));

            assert_eq!(sent, Ok(1));
            read.unwrap();
            assert_eq!(received[STDIN_QUEUE_BYTES], 2);
        });
    }

    #[test]
    fn closing_fails_a_waiting_send_and_ends_after_the_queue() {
        runtime().block_on(async {
            let (writer, mut child) = full_pipe(1).await;
            let mut sending = pin!(writer.send(vec![2; WAITING_BYTES]));
            assert!(
                sending.as_mut().now_or_never().is_none(),
                "{FULL_QUEUE_WAITS}"
            );
            writer.close();
            assert_eq!(sending.await, Err(STDIN_CLOSED_ERR));

            let mut received = Vec::new();
            child.read_to_end(&mut received).await.unwrap();
            assert_eq!(received.len(), STDIN_QUEUE_BYTES);
            assert!(received.iter().all(|&byte| byte == 1));
        });
    }

    #[test]
    fn a_child_that_closes_its_stdin_fails_waiting_sends() {
        runtime().block_on(async {
            let (writer, child) = full_pipe(0).await;
            let mut sending = pin!(writer.send(vec![1]));
            assert!(
                sending.as_mut().now_or_never().is_none(),
                "{FULL_QUEUE_WAITS}"
            );

            drop(child);

            assert_eq!(sending.await, Err(STDIN_CLOSED_ERR));
            assert_eq!(writer.send(vec![1]).await, Err(STDIN_CLOSED_ERR));
        });
    }

    #[cfg(unix)]
    #[test]
    fn piped_stdin_reaches_the_job_until_it_is_closed() {
        const LINE: &str = "probe-stdin";
        let mut store = make_store();
        let id = start_piped(&mut store, task_owner(1), "cat");
        let writer = store.stdin_writer(id, Some(1), TEST_PLUGIN).unwrap();
        let data = format!("{LINE}\n").into_bytes();
        assert_eq!(
            runtime().block_on(writer.send(data.clone())),
            Ok(data.len())
        );
        store.close_stdin(id, Some(1), TEST_PLUGIN).unwrap();

        let events = collect_until_exit(id, || store.next_event(&task_owner(1)));
        assert_eq!(stdout_of(&events), [LINE]);
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, JobEvent::Exit(0, false)))
        );
    }

    #[cfg(unix)]
    #[test_case(false ; "without_a_pipe")]
    #[test_case(true ; "after_closing_it")]
    fn writing_to_a_closed_or_missing_stdin_is_an_error(pipe_stdin: bool) {
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec {
                pipe_stdin,
                ..JobSpec::new(task_owner(1), NEVER_ENDS)
            },
        );
        if pipe_stdin {
            store.close_stdin(id, Some(1), TEST_PLUGIN).unwrap();
        }
        assert!(matches!(
            store.stdin_writer(id, Some(1), TEST_PLUGIN),
            Err(NO_STDIN_ERR)
        ));
        assert_eq!(
            store.close_stdin(id, Some(1), TEST_PLUGIN),
            Err(NO_STDIN_ERR)
        );
    }

    #[cfg(unix)]
    #[test]
    fn another_task_cannot_write_to_the_pipe() {
        let mut store = make_store();
        let id = start_piped(&mut store, task_owner(1), "cat");
        assert!(matches!(
            store.stdin_writer(id, Some(2), TEST_PLUGIN),
            Err(JOB_NOT_FOUND_ERR)
        ));
        assert_eq!(
            store.close_stdin(id, Some(2), TEST_PLUGIN),
            Err(JOB_NOT_FOUND_ERR)
        );
        let session_job = start_piped(&mut store, session_owner(MakiId::generate()), "cat");
        assert!(matches!(
            store.stdin_writer(session_job, None, "another-plugin"),
            Err(JOB_NOT_FOUND_ERR)
        ));
        assert_eq!(
            store.close_stdin(session_job, None, "another-plugin"),
            Err(JOB_NOT_FOUND_ERR)
        );
    }

    /// `jobstop` must release a `chansend` waiting on a child that never
    /// reads, or the call would outlive the job.
    #[cfg(unix)]
    #[test]
    fn stopping_a_job_fails_a_send_waiting_for_room() {
        let mut store = make_store();
        let id = start_piped(&mut store, task_owner(1), NEVER_ENDS);
        let writer = store.stdin_writer(id, Some(1), TEST_PLUGIN).unwrap();
        runtime().block_on(async {
            assert_eq!(
                writer.send(vec![0; STDIN_QUEUE_BYTES]).await,
                Ok(STDIN_QUEUE_BYTES)
            );
            let mut sending = pin!(writer.send(vec![1]));
            assert!(
                sending.as_mut().now_or_never().is_none(),
                "{FULL_QUEUE_WAITS}"
            );

            store.kill(id, Some(1), TEST_PLUGIN, None);

            assert_eq!(sending.await, Err(STDIN_CLOSED_ERR));
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_completed_session_job_drops_its_stdin() {
        let lua = Lua::new();
        let owner = session_owner(MakiId::generate());
        let mut store = make_store();
        let id = start_piped(&mut store, owner.clone(), "true");
        collect_until_exit(id, || store.next_event(&owner));
        store.complete(&lua, id, 0);
        assert!(matches!(
            store.stdin_writer(id, None, TEST_PLUGIN),
            Err(NO_STDIN_ERR)
        ));
    }

    #[cfg(unix)]
    fn group_alive(pid: u32) -> bool {
        use rustix::process::{Pid, test_kill_process_group};
        i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .is_some_and(|pid| test_kill_process_group(pid).is_ok())
    }

    #[cfg(unix)]
    fn wait_for_group_exit(pid: u32) -> bool {
        let deadline = Instant::now() + JOB_EXIT_TIMEOUT;
        while Instant::now() < deadline {
            if !group_alive(pid) {
                return true;
            }
            thread::sleep(JOB_POLL_INTERVAL);
        }
        false
    }

    #[cfg(unix)]
    #[test]
    fn dropping_the_store_kills_its_jobs() {
        let mut store = make_store();
        let id = start_job(&mut store, JobSpec::new(task_owner(1), "sleep 30"));
        let pid = store.jobs[&id].pid;
        assert!(group_alive(pid), "job should be running before the drop");

        drop(store);

        assert!(
            wait_for_group_exit(pid),
            "dropping the store must not orphan the process group"
        );
    }

    #[test_case(false ; "inherited_environment")]
    #[test_case(true ; "clear_environment")]
    fn start_validates_cwd_before_lookup_and_redirection(clear_env: bool) {
        const INVALID_CWD: &str = "missing-cwd";
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join(INVALID_CWD);
        let redirected = temp.path().join("output");
        let mut store = make_store();
        let result = store.start(JobSpec {
            cwd: Some(cwd.to_str().unwrap().into()),
            clear_env,
            stdout: Redirect::File(redirected.clone()),
            ..JobSpec::new(
                task_owner(1),
                JobCommand::Argv(vec![MISSING_PROGRAM.into()]),
            )
        });
        assert_eq!(
            result.unwrap_err(),
            format!("{CWD_NOT_DIRECTORY}: {}", cwd.display())
        );
        assert!(!redirected.exists());
    }

    #[cfg(unix)]
    #[test]
    fn clear_env_shell_jobs_use_the_invoking_path() {
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join(JOB_SHELL);
        fs::write(
            &shell,
            format!("#!/bin/sh\nprintf '%s\\n' '{SELECTED_SHELL}'\n"),
        )
        .unwrap();
        fs::set_permissions(&shell, Permissions::from_mode(SHELL_MODE)).unwrap();
        let mut command = JobCommand::Shell("exit 1".to_owned())
            .build(Some((dir.path(), Some(dir.path().as_os_str()))))
            .unwrap();
        let output = command.env_clear().output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            SELECTED_SHELL
        );
    }

    #[cfg(unix)]
    #[test]
    fn clear_env_leaves_only_the_given_variables() {
        let (var, value) = KEPT_VARIABLE;
        let path = env::var(PATH).unwrap();
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec {
                env: Some(HashMap::from([
                    (PATH.to_string(), path.clone()),
                    (var.to_string(), value.to_string()),
                ])),
                clear_env: true,
                ..JobSpec::new(task_owner(1), JobCommand::Argv(vec![PRINTS_ENV.into()]))
            },
        );

        let events = collect_until_exit(id, || store.next_event(&task_owner(1)));
        let mut lines = stdout_of(&events);
        lines.sort();
        assert_eq!(lines, [format!("{var}={value}"), format!("{PATH}={path}")]);
    }

    #[cfg(unix)]
    #[test]
    fn a_job_deadline_kills_without_lua_polling() {
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec {
                timeout: Some(Duration::ZERO),
                ..JobSpec::new(plugin_owner(), NEVER_ENDS)
            },
        );
        let mut lease = store.lease_events(id, None, TEST_PLUGIN).unwrap();
        loop {
            let event = recv_within(&mut lease, JOB_EXIT_TIMEOUT).expect(NEVER_EXITED);
            if let JobEvent::Exit(_, timed_out) = event {
                assert!(timed_out);
                assert!(!store.jobs[&id].reap_state.lock().is_enabled());
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test_case(false ; "running_leader_times_out")]
    #[test_case(true ; "exited_leader_waiting_for_readers_does_not_time_out")]
    #[tokio::test]
    async fn a_deadline_checks_the_leaders_exit_before_reporting_a_timeout(exited: bool) {
        let child = AsyncCommand::new("sh")
            .args(["-c", if exited { "exit 0" } else { NEVER_ENDS }])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let state = ReapState {
            group: Mutex::new(GroupSignals::new(pid)),
            ..Default::default()
        };
        if exited {
            assert!(process::wait_without_reaping(pid));
        }
        kill_unreaped(&state, true);
        assert_eq!(state.timed_out.load(Ordering::Acquire), !exited);
        reap(child, &state).await;
        assert!(!state.lock().is_enabled());
    }

    /// A kill holds the lock from its state check to its signal. Meanwhile the
    /// exited child must stay an unreaped zombie, so no other process can get
    /// its pid and its exit is not reported yet.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_kill_in_progress_keeps_the_child_unreaped() {
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join(GO_MARKER);
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec::new(
                task_owner(1),
                EXITS_ONCE_TOLD
                    .replace("@GO@", &go.to_string_lossy())
                    .as_str(),
            ),
        );
        let (pid, reaped) = (store.jobs[&id].pid, Arc::clone(&store.jobs[&id].reap_state));
        let kill_in_progress = reaped.lock();
        fs::write(&go, "").unwrap();
        let zombie = || {
            fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with(ZOMBIE))
            })
        };
        wait_until(
            "the child did not become a zombie that is not reaped",
            zombie,
        );
        assert!(
            store.next_event(&task_owner(1)).is_none(),
            "maki gave an exit while a kill held the lock"
        );
        drop(kill_in_progress);
        collect_until_exit(id, || store.next_event(&task_owner(1)));
    }

    /// The `sleep` holds none of the job's pipes, so without the group kill
    /// nothing waits for it or stops it after the shell exits.
    #[cfg(target_os = "linux")]
    #[test_case(LEFT_ITS_OUTPUT ; "closed_output")]
    #[test_case(KEPT_ITS_OUTPUT ; "retained_output")]
    fn a_child_dies_with_the_guarded_leader(command: &str) {
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec {
                guard: true,
                ..JobSpec::new(
                    task_owner(1),
                    JobCommand::Argv(vec!["sh".into(), "-c".into(), command.into()]),
                )
            },
        );
        let events = collect_until_exit(id, || store.next_event(&task_owner(1)));
        let child: u32 = stdout_of(&events)
            .iter()
            .find_map(|line| line.trim().parse().ok())
            .expect("the shell printed the child's pid");
        // A killed child stays a zombie until its new parent reaps it, and a
        // zombie has an empty cmdline.
        let running =
            || fs::read(format!("/proc/{child}/cmdline")).is_ok_and(|cmdline| !cmdline.is_empty());
        wait_until(
            "the child in the background continued after its job",
            || !running(),
        );
    }

    /// Without a cap of its own a job still stops at the `maki.fs` read
    /// limit, so one endless line cannot fill the shared heap.
    #[cfg(unix)]
    #[test]
    fn reader_cuts_at_the_read_limit_by_default() {
        let over = MAX_READ_BYTES + 1;
        let mut store = make_store();
        let cmd = format!("head -c {over} /dev/zero");
        let id = start_job(&mut store, JobSpec::new(task_owner(1), cmd.as_str()));

        let events = collect_until_exit(id, || store.next_event(&task_owner(1)));

        let [(_, JobEvent::Stdout(line)), (_, JobEvent::Exit(0, false))] = events.as_slice() else {
            panic!("expected one line and the exit");
        };
        assert_eq!(
            line.text.len() as u64,
            MAX_READ_BYTES + LINE_CUT_MARKER.len() as u64
        );
        assert_eq!(line.bytes, over);
    }

    #[test]
    fn finishing_a_job_removes_it() {
        let lua = Lua::new();
        let mut store = make_store();
        let owner = task_owner(1);
        assert!(store.is_empty(&owner));

        let id = start_echo(&mut store);
        assert!(!store.is_empty(&owner));
        let mut lease = store.lease_events(id, Some(1), TEST_PLUGIN).unwrap();
        while !matches!(
            recv_within(&mut lease, Duration::from_secs(5)).unwrap(),
            JobEvent::Exit(..)
        ) {}

        store.finish(&lua, id);
        assert!(store.is_empty(&owner));
    }

    #[test]
    fn unknown_job_operations_are_noops() {
        let mut store = make_store();
        store.kill(999, Some(1), TEST_PLUGIN, None);
        assert!(store.lease_events(999, Some(1), TEST_PLUGIN).is_none());
        assert!(store.callback_key(999, &JobEvent::Exit(0, false)).is_none());
    }

    #[test]
    fn a_session_job_reports_its_normal_exit_to_autocmds() {
        let (tx, mut rx) = unbounded_channel();
        let events = EventHandle::probed_for_test(tx);
        let mut store = JobStore::new(Some(events));
        let lua = Lua::new();
        let session = MakiId::generate();
        let id = start_job(
            &mut store,
            JobSpec::new(session_owner(session), "echo hello"),
        );
        let start = loop {
            match rx.try_recv() {
                Ok(Request::FireAutocmd { event, data, .. }) if event == "JobStart" => break data,
                Ok(_) => continue,
                Err(_) => panic!("a session job must fire JobStart"),
            }
        };
        assert_eq!(start["shared"], false);

        store.complete(&lua, id, 0);

        let data = loop {
            match rx.try_recv() {
                Ok(Request::FireAutocmd { event, data, .. }) if event == "JobExit" => break data,
                Ok(_) => continue,
                Err(_) => panic!("a normal exit must fire JobExit"),
            }
        };
        assert_eq!(data["id"], id);
        assert_eq!(data["exit_code"], 0);
        assert_eq!(data["session_id"], session.to_string());
        assert_eq!(data["plugin"], TEST_PLUGIN);
        assert_eq!(data["shared"], false);
    }

    #[test]
    fn a_shared_session_job_reports_shared_on_both_events() {
        let (tx, mut rx) = unbounded_channel();
        let events = EventHandle::probed_for_test(tx);
        let mut store = JobStore::new(Some(events));
        let lua = Lua::new();
        let session = MakiId::generate();
        let mut spec = JobSpec::new(session_owner(session), "echo hello");
        spec.shared = true;
        let id = start_job(&mut store, spec);

        let start = loop {
            match rx.try_recv() {
                Ok(Request::FireAutocmd { event, data, .. }) if event == "JobStart" => break data,
                Ok(_) => continue,
                Err(_) => panic!("a session job must fire JobStart"),
            }
        };
        assert_eq!(start["shared"], true);

        store.complete(&lua, id, 0);
        let exit = loop {
            match rx.try_recv() {
                Ok(Request::FireAutocmd { event, data, .. }) if event == "JobExit" => break data,
                Ok(_) => continue,
                Err(_) => panic!("a normal exit must fire JobExit"),
            }
        };
        assert_eq!(exit["shared"], true);
    }

    #[test]
    fn lease_lifecycle() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        assert!(
            store.lease_events(id, Some(2), TEST_PLUGIN).is_none(),
            "another task must not access the job"
        );
        let lease = store.lease_events(id, Some(1), TEST_PLUGIN);
        assert!(lease.is_some());
        assert!(
            store.lease_events(id, Some(1), TEST_PLUGIN).is_none(),
            "a second wait must not share the lease"
        );
        drop(lease);
        assert!(
            store.lease_events(id, Some(1), TEST_PLUGIN).is_some(),
            "dropping the lease frees the job"
        );
    }

    #[test]
    fn plugin_owner_can_be_accessed_only_by_its_plugin() {
        let mut store = make_store();
        let id = start_job(&mut store, JobSpec::new(plugin_owner(), "echo hello"));

        assert!(store.lease_events(id, Some(1), "other-plugin").is_none());
        assert!(store.lease_events(id, None, TEST_PLUGIN).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn kill_requires_owner_access() {
        let lua = Lua::new();
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec {
                timeout: Some(JOB_EXIT_TIMEOUT),
                ..JobSpec::new(task_owner(1), NEVER_ENDS)
            },
        );
        let pid = store.jobs[&id].pid;

        store.kill(id, Some(2), TEST_PLUGIN, None);
        assert!(group_alive(pid));
        assert!(store.jobs[&id].deadline.is_some());

        store.kill(id, Some(1), TEST_PLUGIN, None);
        assert!(store.jobs[&id].deadline.is_none());
        assert!(wait_for_group_exit(pid), "{GROUP_SURVIVED}");
        store.finish(&lua, id);
    }

    #[cfg(unix)]
    #[test]
    fn stopping_a_shared_job_requires_its_session() {
        let lua = Lua::new();
        let mut store = make_store();
        let session = MakiId::generate();
        let other_session = MakiId::generate();
        let mut spec = JobSpec::new(
            JobOwner::Session {
                session,
                plugin: "owner".into(),
            },
            "sleep 30",
        );
        spec.shared = true;
        let id = start_job(&mut store, spec);
        let pid = store.jobs[&id].pid;

        store.kill(id, None, "watcher", Some(other_session));
        assert!(group_alive(pid), "another session must not stop the job");
        store.kill(id, None, "watcher", None);
        assert!(group_alive(pid), "an unnamed session must not stop the job");
        store.kill(id, None, "watcher", Some(session));
        assert!(wait_for_group_exit(pid));
        store.finish(&lua, id);
    }

    #[cfg(unix)]
    #[test]
    fn naming_a_session_still_checks_an_owned_job() {
        let lua = Lua::new();
        let mut store = make_store();
        let session = MakiId::generate();
        let other_session = MakiId::generate();
        let id = start_job(&mut store, JobSpec::new(session_owner(session), "sleep 30"));
        let pid = store.jobs[&id].pid;

        store.kill(id, None, TEST_PLUGIN, Some(other_session));
        assert!(group_alive(pid), "a named session must match the owned job");
        store.kill(id, None, TEST_PLUGIN, Some(session));
        assert!(wait_for_group_exit(pid));
        store.finish(&lua, id);
    }

    #[cfg(unix)]
    #[test]
    fn owner_cleanup_is_isolated() {
        let lua = Lua::new();
        let mut store = make_store();
        let task = task_owner(1);
        let plugin = plugin_owner();
        let task_id = start_job(&mut store, JobSpec::new(task.clone(), "sleep 30"));
        let plugin_id = start_job(&mut store, JobSpec::new(plugin.clone(), "sleep 30"));
        let task_pid = store.jobs[&task_id].pid;
        let plugin_pid = store.jobs[&plugin_id].pid;

        store.kill_owner(&lua, &task);

        assert!(store.is_empty(&task));
        assert!(!store.is_empty(&plugin));
        assert!(wait_for_group_exit(task_pid));
        assert!(group_alive(plugin_pid));
        store.kill_owner(&lua, &plugin);
        assert!(wait_for_group_exit(plugin_pid));
    }

    #[test]
    fn callback_key_returns_none_without_callbacks() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        assert!(
            store
                .callback_key(id, &JobEvent::Stdout("x".into()))
                .is_none()
        );
        assert!(
            store
                .callback_key(id, &JobEvent::Stderr("x".into()))
                .is_none()
        );
        assert!(store.callback_key(id, &JobEvent::Exit(0, false)).is_none());
    }

    #[test]
    fn lease_delivers_events() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        let mut lease = store.lease_events(id, Some(1), TEST_PLUGIN).unwrap();

        let mut got_exit = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match recv_within(&mut lease, Duration::from_millis(200)) {
                Some(JobEvent::Exit(..)) => {
                    got_exit = true;
                    break;
                }
                Some(_) => continue,
                None if senders_gone(&lease) => break,
                None => continue,
            }
        }
        assert!(got_exit, "should receive exit event for completed job");
    }

    #[test]
    fn next_event_filters_by_owner() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        let plugin_id = start_job(&mut store, JobSpec::new(plugin_owner(), "echo plugin"));

        let task_events = collect_until_exit(id, || store.next_event(&task_owner(1)));
        assert!(task_events.iter().all(|(job_id, _)| *job_id != plugin_id));

        let plugin_events = collect_until_exit(plugin_id, || next_plugin_event(&mut store));
        assert!(plugin_events.iter().all(|(job_id, _)| *job_id != id));
    }

    #[test]
    fn next_event_is_empty_while_leased() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        let _lease = store.lease_events(id, Some(1), TEST_PLUGIN).unwrap();

        assert!(
            store.next_event(&task_owner(1)).is_none(),
            "a leased job yields no events to the pump"
        );
    }

    #[test]
    fn next_event_round_robins_so_a_chatty_job_cannot_starve_its_sibling() {
        const QUEUED_PER_JOB: usize = 2;
        let mut store = make_store();
        for id in [1, 2] {
            let (mut sender, events, queue) = job_queue(store.changed.clone());
            for _ in 0..QUEUED_PER_JOB {
                assert_eq!(
                    sender.send(JobEvent::Stdout("spam".into())).now_or_never(),
                    Some(true)
                );
            }
            let mut job = stub_job(task_owner(1), None, None);
            job.events = events;
            job._queue = queue;
            store.jobs.insert(id, job);
        }

        let served: Vec<u32> = std::iter::from_fn(|| store.next_event(&task_owner(1)))
            .map(|(id, _)| id)
            .collect();

        assert_eq!(served, [1, 2, 1, 2]);
    }

    #[tokio::test]
    async fn exit_cleanup_runs_before_a_failing_callback() {
        let lua = Lua::new();
        lua.set_app_data(JobStore::new(None));
        let callback = lua
            .create_function(|_, ()| Err::<(), _>(mlua::Error::runtime("callback failed")))
            .unwrap();
        let callback_key = lua.create_registry_value(callback).unwrap();
        with_jobs(&lua, |store| {
            store
                .jobs
                .insert(1, stub_job(task_owner(1), None, Some(callback_key)));
        });

        assert!(
            deliver_job_event(&lua, 1, &JobEvent::Exit(0, false))
                .await
                .is_err()
        );
        assert!(with_jobs(&lua, |store| store.is_empty(&task_owner(1))));
    }

    #[test]
    fn finish_releases_callback_registry_values() {
        let lua = Lua::new();
        let capture = Arc::new(());
        let callback_capture = Arc::clone(&capture);
        let callback = lua
            .create_function(move |_, ()| {
                let _ = &callback_capture;
                Ok(())
            })
            .unwrap();
        let callback_key = lua.create_registry_value(callback).unwrap();
        let mut store = make_store();
        store
            .jobs
            .insert(1, stub_job(task_owner(1), Some(callback_key), None));
        assert_eq!(Arc::strong_count(&capture), 2);

        store.finish(&lua, 1);
        lua.gc_collect().unwrap();

        assert_eq!(Arc::strong_count(&capture), 1);
    }

    #[test]
    fn snapshot_reports_live_tails_and_hides_inaccessible_jobs() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        store.record_event(id, &JobEvent::Stdout("hello".into()));
        store.record_event(id, &JobEvent::Stderr("warn".into()));

        let snap = store.snapshot(id, Some(1), TEST_PLUGIN).unwrap();
        assert_eq!(snap.command, "echo hello");
        assert_eq!(snap.stdout_lines, ["hello"]);
        assert_eq!(snap.stderr_lines, ["warn"]);
        assert!(snap.exit_code.is_none());
        assert!(store.snapshot(id, Some(2), TEST_PLUGIN).is_none());
        assert!(store.snapshot(999, Some(1), TEST_PLUGIN).is_none());
    }

    #[test]
    fn tail_cap_drops_oldest_lines() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        store.set_tail(id, Some(2));
        store.record_event(id, &JobEvent::Stdout("a".into()));
        store.record_event(id, &JobEvent::Stdout("b".into()));
        store.record_event(id, &JobEvent::Stdout("c".into()));
        let snap = store.snapshot(id, Some(1), TEST_PLUGIN).unwrap();
        assert_eq!(snap.stdout_lines, ["b", "c"]);
    }

    #[test]
    fn list_is_live_and_access_scoped() {
        let lua = Lua::new();
        let mut store = make_store();
        let task = start_echo(&mut store);
        let plugin = start_job(&mut store, JobSpec::new(plugin_owner(), "echo plugin"));

        let from_task: Vec<u32> = store
            .list(None, Some(1), TEST_PLUGIN)
            .iter()
            .map(|s| s.id)
            .collect();
        assert!(from_task.contains(&task));
        assert!(from_task.contains(&plugin));

        let from_other: Vec<u32> = store
            .list(None, Some(2), "other-plugin")
            .iter()
            .map(|s| s.id)
            .collect();
        assert!(from_other.is_empty());

        store.finish(&lua, task);
        let live: Vec<u32> = store
            .list(None, Some(1), TEST_PLUGIN)
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(live, [plugin]);
        assert!(store.snapshot(task, Some(1), TEST_PLUGIN).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn session_job_survives_plugin_detach_and_answers_after_exit() {
        let lua = Lua::new();
        let session = MakiId::generate();
        let owner = JobOwner::Session {
            session,
            plugin: Arc::from(TEST_PLUGIN),
        };
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec::new(owner.clone(), "echo hi; echo err >&2; exit 3"),
        );
        store.set_tail(id, Some(5));

        store.detach_plugin_callbacks(&lua, TEST_PLUGIN);
        assert!(store.jobs.contains_key(&id), "detach must keep the job");

        for (_, event) in collect_until_exit(id, || next_plugin_event(&mut store)) {
            store.record_event(id, &event);
        }
        store.complete(&lua, id, 3);

        let snap = store
            .snapshot(id, None, TEST_PLUGIN)
            .expect("peek after exit");
        assert_eq!(snap.exit_code, Some(3));
        assert!(
            snap.stdout_lines.iter().any(|l| l.contains("hi")),
            "stdout tail: {:?}",
            snap.stdout_lines
        );
        assert!(
            snap.stderr_lines.iter().any(|l| l.contains("err")),
            "stderr tail: {:?}",
            snap.stderr_lines
        );

        store.kill_session(&lua, session);
        assert!(store.snapshot(id, None, TEST_PLUGIN).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn kill_session_does_not_touch_other_sessions() {
        let lua = Lua::new();
        let a = MakiId::generate();
        let b = MakiId::generate();
        let mut store = make_store();
        let first = start_job(&mut store, JobSpec::new(session_owner(a), "sleep 30"));
        let second = start_job(&mut store, JobSpec::new(session_owner(b), "sleep 30"));
        store.kill_session(&lua, a);
        assert!(store.snapshot(first, None, TEST_PLUGIN).is_none());
        assert!(store.snapshot(second, None, TEST_PLUGIN).is_some());
        store.kill_session(&lua, b);
    }

    #[test]
    fn snapshot_elapsed_freezes_at_recorded_exit() {
        const PAST_SECS: u64 = 45;
        let lua = Lua::new();
        let mut store = make_store();
        let mut job = stub_job(session_owner(MakiId::generate()), None, None);
        job.started = Instant::now()
            .checked_sub(Duration::from_secs(PAST_SECS))
            .expect("clock has enough history");
        store.jobs.insert(1, job);

        store.complete(&lua, 1, 0);
        let at_exit = store.snapshot(1, None, TEST_PLUGIN).unwrap().elapsed_secs;
        assert!(
            at_exit >= PAST_SECS,
            "elapsed at exit should reflect the backdated start, got {at_exit}"
        );

        store.jobs.get_mut(&1).unwrap().started = Instant::now();
        let later = store.snapshot(1, None, TEST_PLUGIN).unwrap().elapsed_secs;
        assert_eq!(later, at_exit, "elapsed must freeze once the job exits");
    }

    fn keep_all() -> CallbackUpdates {
        CallbackUpdates {
            on_stdout: CallbackUpdate::Keep,
            on_stderr: CallbackUpdate::Keep,
            on_exit: CallbackUpdate::Keep,
        }
    }

    fn exit_updates(lua: &Lua) -> CallbackUpdates {
        CallbackUpdates {
            on_exit: CallbackUpdate::Set(noop_key(lua)),
            ..keep_all()
        }
    }

    fn noop_key(lua: &Lua) -> RegistryKey {
        let noop = lua.create_function(|_, ()| Ok(())).unwrap();
        lua.create_registry_value(noop).unwrap()
    }

    /// Which callbacks the stub job (always id 1 here) still holds, as
    /// (stdout, stderr, exit).
    fn armed_slots(store: &JobStore) -> (bool, bool, bool) {
        let held = |event| store.callback_key(1, &event).is_some();
        (
            held(JobEvent::Stdout("".into())),
            held(JobEvent::Stderr("".into())),
            held(JobEvent::Exit(0, false)),
        )
    }

    fn exited_session_job(lua: &Lua, store: &mut JobStore, code: i32) {
        store
            .jobs
            .insert(1, stub_job(session_owner(MakiId::generate()), None, None));
        store.complete(lua, 1, code);
    }

    #[test]
    fn an_argv_row_reads_back_as_the_same_argv() {
        const ARGV: [&str; 2] = ["echo", "a; echo pwned"];
        let row = JobCommand::Argv(ARGV.map(String::from).to_vec()).display();
        assert_eq!(
            shell_words::split(&row).unwrap(),
            ARGV,
            "the row a user reads must quote what the shell would have eaten"
        );
    }

    #[cfg(unix)]
    #[test]
    fn redirected_streams_append_to_the_file_and_keep_no_tail() {
        const EXISTING: &str = "older\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job.log");
        std::fs::write(&path, EXISTING).unwrap();
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec {
                stdout: Redirect::File(path.clone()),
                stderr: Redirect::Discard,
                ..JobSpec::new(task_owner(1), "echo hi; echo err >&2")
            },
        );

        for (_, event) in collect_until_exit(id, || store.next_event(&task_owner(1))) {
            store.record_event(id, &event);
        }

        let snap = store.snapshot(id, Some(1), TEST_PLUGIN).unwrap();
        assert!(
            snap.stdout_lines.is_empty() && snap.stderr_lines.is_empty(),
            "a redirected stream must not be buffered here"
        );
        assert!(
            snap.dropped_output,
            "an empty tail on a redirected stream must not read as the whole output"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{EXISTING}hi\n")
        );
    }

    #[test]
    fn a_name_is_held_by_the_live_job_only() {
        const NAME: &str = "log-tail";
        let lua = Lua::new();
        let mut store = make_store();
        let mut job = stub_job(session_owner(MakiId::generate()), None, None);
        job.name = Some(NAME.to_string());
        store.jobs.insert(1, job);

        assert_eq!(store.find_named(NAME, None, TEST_PLUGIN), Some(1));
        assert_eq!(store.find_named(NAME, None, "other-plugin"), None);
        assert_eq!(store.find_named("absent", None, TEST_PLUGIN), None);

        store.complete(&lua, 1, 0);

        assert_eq!(
            store.find_named(NAME, None, TEST_PLUGIN),
            None,
            "an exited job must release its name so the next start is not blocked"
        );
        assert_eq!(
            store
                .snapshot(1, None, TEST_PLUGIN)
                .unwrap()
                .name
                .as_deref(),
            Some(NAME),
            "the name stays on the row that explains the exit"
        );
    }

    #[test_case(false ; "completed")]
    #[test_case(true ; "timed_out")]
    fn attaching_on_exit_after_the_exit_replays_it_once(timed_out: bool) {
        const CODE: i32 = 5;
        const REWIND: Duration = Duration::from_secs(60);
        let lua = Lua::new();
        let mut store = make_store();
        exited_session_job(&lua, &mut store, CODE);
        store.jobs[&1]
            .reap_state
            .timed_out
            .store(timed_out, Ordering::Release);
        let at_exit = store.jobs[&1].elapsed_secs;

        assert!(store.attach(&lua, 1, None, TEST_PLUGIN, exit_updates(&lua)));

        let (id, event) = next_plugin_event(&mut store).expect("replayed exit");
        assert_eq!(id, 1);
        assert!(matches!(event, JobEvent::Exit(CODE, reported) if reported == timed_out));
        assert!(
            next_plugin_event(&mut store).is_none(),
            "the replay must be served once"
        );

        // Rewind the start so a second round of bookkeeping would show up in
        // the elapsed time instead of hiding in the same second.
        store.jobs.get_mut(&1).unwrap().started = Instant::now() - REWIND;
        store.complete(&lua, 1, CODE);
        assert_eq!(
            store.jobs[&1].elapsed_secs, at_exit,
            "a replayed exit must not restate when the job died"
        );
        assert_eq!(
            armed_slots(&store),
            (false, false, false),
            "completing on the replay must release the callback it used"
        );
    }

    #[test]
    fn job_status_does_not_wait_for_process_tree_termination() {
        let job = stub_job(task_owner(1), None, None);
        let state = Arc::clone(&job.reap_state);
        let killing = state.lock();
        state.timed_out.store(true, Ordering::Release);
        let (sent, received) = sync_channel(1);
        let reader = thread::spawn(move || {
            sent.send(JobSnapshot::from_job(1, &job, true)).unwrap();
        });
        let snapshot = received.recv_timeout(JOB_EXIT_TIMEOUT);
        drop(killing);
        reader.join().unwrap();
        assert!(snapshot.unwrap().timed_out);
    }

    #[test_case(0 ; "no_job_tail")]
    #[test_case(DEFAULT_TAIL ; "default_tail")]
    fn exit_stderr_retains_only_bounded_utf8_lines(cap: usize) {
        const LINE: &str = "ordinary error";
        const CHARACTER: &str = "é";
        let mut store = make_store();
        store.jobs.insert(1, stub_job(task_owner(1), None, None));
        store.jobs.get_mut(&1).unwrap().tail_cap = cap;
        for _ in 0..STDERR_TAIL_LINES {
            store.record_event(1, &JobEvent::Stderr(LINE.into()));
        }
        let oversized = CHARACTER.repeat(STDERR_LINE_BYTES);
        store.record_event(1, &JobEvent::Stderr(oversized.as_str().into()));
        let tail = store.exit_stderr(1);
        assert_eq!(tail.len(), STDERR_TAIL_LINES);
        assert!(
            tail[..STDERR_TAIL_LINES - 1]
                .iter()
                .all(|line| line == LINE)
        );
        let last = tail.last().unwrap();
        assert!(last.ends_with(STDERR_TRUNCATED));
        assert!(last.len() <= STDERR_LINE_BYTES + STDERR_TRUNCATED.len());
        assert!(oversized.starts_with(last.strip_suffix(STDERR_TRUNCATED).unwrap()));
    }

    /// The exit callback keeps its stderr tail longer than a small `tail`,
    /// but a snapshot still shows only `tail` lines, and `truncated` follows
    /// that window.
    #[test_case(0, true ; "tail_disabled")]
    #[test_case(2, true ; "tail_smaller_than_the_stderr_tail")]
    #[test_case(STDERR_TAIL_LINES, false ; "tail_holds_every_line")]
    fn the_exit_stderr_tail_outlasts_a_small_tail(cap: usize, dropped: bool) {
        let mut store = make_store();
        store.jobs.insert(1, stub_job(task_owner(1), None, None));
        store.set_tail(1, Some(cap));
        let lines: Vec<String> = (0..STDERR_TAIL_LINES).map(|n| n.to_string()).collect();
        for line in &lines {
            store.record_event(1, &JobEvent::Stderr(line.as_str().into()));
        }
        let snap = store.snapshot(1, Some(1), TEST_PLUGIN).unwrap();
        assert_eq!(snap.stderr_lines, lines[lines.len() - cap..]);
        assert_eq!(snap.dropped_output, dropped);
        assert_eq!(store.exit_stderr(1), lines);
    }

    #[cfg(unix)]
    #[test]
    fn on_exit_receives_the_exit_status_and_the_stderr_tail() {
        runtime().block_on(async {
            let lua = Lua::new();
            let functions = create_fn_table(
                &lua,
                TEST_PLUGIN.into(),
                &PluginPermissions::trusted(),
                PluginPermissions::trusted(),
                None,
            )
            .unwrap();
            lua.globals().set("f", functions).unwrap();
            let (code, event, timed_out, tail): (i32, String, bool, Vec<String>) = lua
                .load(format!(
                    r#"
                    local event, timed_out, tail
                    local id = assert(f.jobstart("echo first >&2; echo second >&2; exit 3", {{
                      scope = "plugin", tail = 0,
                      on_exit = function(_, _, name, timeout, stderr)
                        event, timed_out, tail = name, timeout, stderr
                      end,
                    }}))
                    local result = assert(f.jobwait(id, {wait_ms}))
                    return result.exit_code, event, timed_out, tail
                    "#,
                    wait_ms = JOB_EXIT_TIMEOUT.as_millis(),
                ))
                .eval_async()
                .await
                .unwrap();
            assert_eq!(code, 3);
            assert_eq!(event, EXIT_EVENT);
            assert!(!timed_out);
            assert_eq!(tail, ["first", "second"]);
        });
    }

    #[test_case(JobEvent::Stdout(CALLBACK_LINE.into()), STDOUT_STREAM ; "stdout")]
    #[test_case(JobEvent::Stderr(CALLBACK_LINE.into()), STDERR_STREAM ; "stderr")]
    #[test_case(JobEvent::Stdout(Line { text: CALLBACK_LINE.into(), bytes: CUT_LINE_BYTES }), STDOUT_STREAM ; "cut_line")]
    #[test_case(JobEvent::Exit(0, false), EXIT_EVENT ; "normal_exit")]
    #[test_case(JobEvent::Exit(1, true), EXIT_EVENT ; "timeout_exit")]
    fn job_callbacks_get_every_argument(event: JobEvent, name: &str) {
        const JOB_ID: u32 = 7;
        let lua = Lua::new();
        let callback = lua
            .load("return function(...) args = table.pack(...) end")
            .eval()
            .unwrap();
        let tail = vec![CALLBACK_LINE.to_owned()];
        runtime()
            .block_on(call_back(&lua, callback, JOB_ID, &event, tail.clone()))
            .unwrap();
        let args: Table = lua.globals().get("args").unwrap();
        assert_eq!(args.get::<u32>(1).unwrap(), JOB_ID);
        assert_eq!(args.get::<String>(3).unwrap(), name);
        match event {
            JobEvent::Stdout(line) | JobEvent::Stderr(line) => {
                assert_eq!(args.get::<usize>("n").unwrap(), 4);
                assert_eq!(args.get::<String>(2).unwrap(), line.text);
                assert_eq!(args.get::<u64>(4).unwrap(), line.bytes);
            }
            JobEvent::Exit(code, timed_out) => {
                assert_eq!(args.get::<usize>("n").unwrap(), 5);
                assert_eq!(args.get::<i32>(2).unwrap(), code);
                assert_eq!(args.get::<bool>(4).unwrap(), timed_out);
                assert_eq!(args.get::<Vec<String>>(5).unwrap(), tail);
            }
        }
    }

    #[test]
    fn completing_a_session_job_drops_its_deadline() {
        let lua = Lua::new();
        let mut store = make_store();
        let mut job = stub_job(session_owner(MakiId::generate()), None, None);
        job.deadline = Some(AbortOnDropHandle::new(runtime().spawn(pending::<()>())));
        store.jobs.insert(1, job);
        store.complete(&lua, 1, 0);
        assert!(store.jobs[&1].deadline.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn clear_env_without_path_finds_the_program_on_makis_path() {
        let (var, value) = KEPT_VARIABLE;
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec {
                env: Some(HashMap::from([(var.to_string(), value.to_string())])),
                clear_env: true,
                ..JobSpec::new(task_owner(1), JobCommand::Argv(vec![PRINTS_ENV.into()]))
            },
        );
        let events = collect_until_exit(id, || store.next_event(&task_owner(1)));
        assert_eq!(stdout_of(&events), [format!("{var}={value}")]);
    }

    #[test]
    fn clear_env_without_path_reports_a_missing_program() {
        let mut store = make_store();
        let error = store
            .start(JobSpec {
                clear_env: true,
                ..JobSpec::new(
                    task_owner(1),
                    JobCommand::Argv(vec![MISSING_PROGRAM.into()]),
                )
            })
            .unwrap_err();
        assert_eq!(error, format!("{PROGRAM_NOT_FOUND}: {MISSING_PROGRAM}"));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn guard_is_refused_off_linux() {
        let spec = JobSpec {
            guard: true,
            ..JobSpec::new(
                task_owner(1),
                JobCommand::Argv(vec![MISSING_PROGRAM.into()]),
            )
        };
        assert_eq!(spec.command().unwrap_err(), GUARD_UNSUPPORTED);
    }

    #[cfg(windows)]
    #[test_case("PATH" ; "upper_case")]
    #[test_case("Path" ; "title_case")]
    #[test_case("path" ; "lower_case")]
    fn explicit_windows_path_is_case_insensitive(name: &str) {
        const PROGRAM: &str = "maki-uninstalled-test-helper.exe";
        let command = JobSpec {
            clear_env: true,
            env: Some(HashMap::from([(name.to_owned(), String::new())])),
            ..JobSpec::new(task_owner(1), JobCommand::Argv(vec![PROGRAM.into()]))
        }
        .command()
        .unwrap();
        assert_eq!(command.get_program(), PROGRAM);
    }

    #[test]
    fn every_change_a_pump_can_act_on_wakes_it() {
        let lua = Lua::new();
        let mut store = make_store();
        let (mut sender, events, queue) = job_queue(store.changed.clone());
        let mut job = stub_job(plugin_owner(), None, None);
        job.events = events;
        job._queue = queue;
        job.exit_code = Some(0);
        store.jobs.insert(1, job);
        let mut changed = store.subscribe();
        let mut woke = || changed.changed().now_or_never().is_some();
        assert!(!woke(), "subscribing is not a change");

        assert_eq!(
            sender.send(JobEvent::Stdout("line".into())).now_or_never(),
            Some(true)
        );
        assert!(woke(), "a queued event");

        let lease = store.lease_events(1, None, TEST_PLUGIN).unwrap();
        assert!(!woke(), "taking the lease is not a change");
        assert!(
            store.plugin_jobs_with_events().is_empty(),
            "a leased job hides its queued event from the pump"
        );
        drop(lease);
        assert!(woke(), "a released lease may leave events queued");
        assert_eq!(
            store.plugin_jobs_with_events(),
            [1],
            "the queued event shows again once the lease drops"
        );

        assert!(store.attach(&lua, 1, None, TEST_PLUGIN, exit_updates(&lua)));
        assert!(woke(), "an exit replayed to a new on_exit");

        store.finish(&lua, 1);
        assert!(woke(), "a job leaving is what ends a dispatch");
    }

    #[test]
    fn attach_is_refused_for_jobs_this_plugin_cannot_see() {
        let lua = Lua::new();
        let mut store = make_store();
        exited_session_job(&lua, &mut store, 0);

        assert!(!store.attach(&lua, 1, None, "other-plugin", exit_updates(&lua)));
        assert!(!store.attach(&lua, 999, None, TEST_PLUGIN, exit_updates(&lua)));
        assert!(
            next_plugin_event(&mut store).is_none(),
            "a refused attach must not queue a replay"
        );
    }

    #[test]
    fn attach_keeps_absent_callbacks_and_clears_on_false() {
        let lua = Lua::new();
        let mut store = make_store();
        store
            .jobs
            .insert(1, stub_job(plugin_owner(), Some(noop_key(&lua)), None));

        store.attach(
            &lua,
            1,
            None,
            TEST_PLUGIN,
            CallbackUpdates {
                on_stderr: CallbackUpdate::Set(noop_key(&lua)),
                ..keep_all()
            },
        );
        assert_eq!(
            armed_slots(&store),
            (true, true, false),
            "an absent key must keep the callback it found"
        );

        store.attach(
            &lua,
            1,
            None,
            TEST_PLUGIN,
            CallbackUpdates {
                on_stdout: CallbackUpdate::Clear,
                ..keep_all()
            },
        );
        assert_eq!(
            armed_slots(&store),
            (false, true, false),
            "false must clear that callback and leave the rest"
        );
    }

    #[test_case(3, false ; "tail_holds_every_line")]
    #[test_case(2, true ; "tail_evicted_a_line")]
    #[test_case(0, true ; "tail_disabled")]
    fn dropped_says_whether_the_tail_is_the_whole_output(cap: usize, expected: bool) {
        let mut store = make_store();
        store.jobs.insert(1, stub_job(task_owner(1), None, None));
        store.set_tail(1, Some(cap));

        for line in ["a", "b", "c"] {
            store.record_event(1, &JobEvent::Stdout(line.into()));
        }

        assert_eq!(
            store
                .snapshot(1, Some(1), TEST_PLUGIN)
                .unwrap()
                .dropped_output,
            expected
        );
    }

    #[test]
    fn completed_history_is_evicted_per_plugin() {
        const QUIET_PLUGIN: &str = "quiet-plugin";
        const QUIET_JOB: u32 = 1;
        const OLDEST_CHATTY_JOB: u32 = 2;
        let lua = Lua::new();
        let session = MakiId::generate();
        let mut store = make_store();
        let exit_job = |store: &mut JobStore, id: u32, plugin: &str| {
            let owner = JobOwner::Session {
                session,
                plugin: Arc::from(plugin),
            };
            store.jobs.insert(id, stub_job(owner, None, None));
            store.complete(&lua, id, 0);
        };

        exit_job(&mut store, QUIET_JOB, QUIET_PLUGIN);
        for id in OLDEST_CHATTY_JOB..=(MAX_COMPLETED_SESSION_JOBS as u32 + OLDEST_CHATTY_JOB) {
            exit_job(&mut store, id, TEST_PLUGIN);
        }

        assert!(
            store.snapshot(QUIET_JOB, None, QUIET_PLUGIN).is_some(),
            "a chatty plugin must not evict another plugin's history"
        );
        assert!(
            store
                .snapshot(OLDEST_CHATTY_JOB, None, TEST_PLUGIN)
                .is_none(),
            "the chatty plugin evicts its own oldest job first"
        );
        assert_eq!(
            store.list(None, None, TEST_PLUGIN).len(),
            MAX_COMPLETED_SESSION_JOBS,
            "the cap counts only this plugin's exited jobs"
        );
    }

    #[test]
    fn list_omits_tails() {
        let mut store = make_store();
        let id = start_echo(&mut store);
        store.record_event(id, &JobEvent::Stdout("hello".into()));
        let listed = store.list(None, Some(1), TEST_PLUGIN);
        assert!(
            listed
                .iter()
                .any(|s| s.id == id && s.stdout_lines.is_empty() && s.stderr_lines.is_empty()),
            "joblist must not clone tails"
        );
        assert_eq!(
            store
                .snapshot(id, Some(1), TEST_PLUGIN)
                .unwrap()
                .stdout_lines,
            ["hello"]
        );
    }

    #[test]
    fn forget_drops_exited_session_jobs_only() {
        let lua = Lua::new();
        let session = MakiId::generate();
        let mut store = make_store();
        store.jobs.insert(
            1,
            stub_job(
                JobOwner::Session {
                    session,
                    plugin: Arc::from(TEST_PLUGIN),
                },
                None,
                None,
            ),
        );

        store.forget(&lua, 1, None, TEST_PLUGIN);
        assert!(
            store.snapshot(1, None, TEST_PLUGIN).is_some(),
            "running job must stay"
        );

        store.complete(&lua, 1, 0);
        assert!(
            store
                .list(Some(session), None, TEST_PLUGIN)
                .iter()
                .any(|s| s.id == 1)
        );

        store.forget(&lua, 1, None, "other-plugin");
        assert!(
            store.snapshot(1, None, TEST_PLUGIN).is_some(),
            "other plugin cannot forget"
        );

        store.forget(&lua, 1, None, TEST_PLUGIN);
        assert!(store.snapshot(1, None, TEST_PLUGIN).is_none());
        assert!(store.list(Some(session), None, TEST_PLUGIN).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn exited_session_job_stays_listed_and_kill_is_a_noop() {
        let lua = Lua::new();
        let session = MakiId::generate();
        let mut store = make_store();
        let id = start_job(
            &mut store,
            JobSpec::new(session_owner(session), "sleep 0.1"),
        );
        for (_, event) in collect_until_exit(id, || next_plugin_event(&mut store)) {
            store.record_event(id, &event);
        }
        assert!(
            !store.jobs[&id].reap_state.lock().is_enabled(),
            "{EXIT_WITHOUT_REAP}"
        );
        store.complete(&lua, id, 0);
        store.kill(id, None, TEST_PLUGIN, None);
        let snap = store
            .snapshot(id, None, TEST_PLUGIN)
            .expect("exited session job must stay inspectable");
        assert_eq!(snap.exit_code, Some(0));
        assert!(
            store
                .list(Some(session), None, TEST_PLUGIN)
                .iter()
                .any(|listed| listed.id == id && listed.exit_code == Some(0)),
            "exited session job must stay listed"
        );
        store.kill_session(&lua, session);
    }

    const PARKED_LINE_BYTES: usize = 4096;

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + JOB_EXIT_TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(JOB_POLL_INTERVAL);
        }
    }

    fn next_within(events: &JobEvents) -> Option<JobEvent> {
        let deadline = Instant::now() + JOB_EXIT_TIMEOUT;
        loop {
            if let Some(event) = events.try_recv() {
                return Some(event);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(JOB_POLL_INTERVAL);
        }
    }

    /// A parked reader keeps the run it waited for, so a line may never cost
    /// more than the run left to the other reader. Capped, a line longer than
    /// the whole queue still gets through past a reader holding a run idle.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_long_line_fits_past_an_idle_reserve() {
        let store = make_store();
        let (mut small, events, _queue) = job_queue(store.changed.clone());
        let line = || JobEvent::Stdout("0".repeat(PARKED_LINE_BYTES).as_str().into());
        let lines = JOB_QUEUE_BYTES / permits(&line()) as usize;
        for _ in 0..lines {
            assert!(small.send(line()).await);
        }
        let mut long = small.clone();
        let small = tokio::spawn(async move { (small.send(line()).await, small) });
        // A parked reader's owned acquire holds a clone of the semaphore.
        wait_until("the small reader parked", || {
            Arc::strong_count(&events.queue.bytes) == 2
        });
        for _ in 0..=lines {
            assert!(matches!(next_within(&events), Some(JobEvent::Stdout(_))));
        }
        let (sent, _idle_reserve) = small.await.unwrap();
        assert!(sent);

        let long = tokio::spawn(async move {
            long.send(JobEvent::Stderr(
                "0".repeat(JOB_QUEUE_BYTES).as_str().into(),
            ))
            .await
        });
        assert!(matches!(next_within(&events), Some(JobEvent::Stderr(_))));
        assert!(long.await.unwrap());
    }

    /// The other reader holds a run idle after one short line. A flooding
    /// reader that parks again must not count its leftover against the run
    /// it waits for, or the pool stays a few bytes short of one for good.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_parked_reader_drops_its_leftover() {
        let store = make_store();
        let (mut fill, events, _queue) = job_queue(store.changed.clone());
        let line = || JobEvent::Stdout("0".repeat(PARKED_LINE_BYTES).as_str().into());
        let lines = JOB_QUEUE_BYTES / permits(&line()) as usize;
        for _ in 0..lines {
            assert!(fill.send(line()).await);
        }
        // A line sized to the spare, so even a short one parks.
        let spare = events.queue.bytes.available_permits();
        let overhead = permits(&JobEvent::Stdout("".into())) as usize;
        assert!(
            fill.send(JobEvent::Stdout(
                "0".repeat(spare - overhead).as_str().into()
            ))
            .await
        );
        assert_eq!(events.queue.bytes.available_permits(), 0);
        let mut short = fill.clone();
        let short =
            tokio::spawn(async move { (short.send(JobEvent::Stderr("!".into())).await, short) });
        wait_until("the short line's reader parked", || {
            Arc::strong_count(&events.queue.bytes) == 2
        });
        for _ in 0..=lines {
            assert!(matches!(next_within(&events), Some(JobEvent::Stdout(_))));
        }
        assert!(matches!(next_within(&events), Some(JobEvent::Stderr(_))));
        let (sent, _idle_run) = short.await.unwrap();
        assert!(sent);

        let flood = 3 * lines;
        let flooder = tokio::spawn(async move {
            for _ in 0..flood {
                assert!(fill.send(line()).await);
            }
        });
        for _ in 0..flood {
            assert!(matches!(next_within(&events), Some(JobEvent::Stdout(_))));
        }
        flooder.await.unwrap();
    }

    #[cfg(unix)]
    mod backpressure {
        use super::*;
        use test_case::test_case;

        /// Prints 4 KiB lines forever: a few thousand of them fill the queue,
        /// fast enough on a slow CI runner.
        const FLOOD_CMD: &str = "yes \"$(printf '%04096d' 0)\"";
        /// Long lines, so filling the queue takes fewer of them.
        const PADDED_LINE_BYTES: usize = 4096;
        const NEVER_FILLED: &str = "the job's queue never filled";
        const NEVER_RELEASED: &str = "a reader blocked on a full queue was never released";

        /// A reader parks once the next padded line no longer fits.
        fn is_full(queue: &JobQueue) -> bool {
            let line = JobEvent::Stdout("0".repeat(PADDED_LINE_BYTES).as_str().into());
            queue.bytes.available_permits() < permits(&line) as usize
        }

        /// Starts {cmd} and waits for its queue to fill, so its readers are
        /// parked on a send.
        fn start_blocked(store: &mut JobStore, owner: JobOwner, cmd: &str) -> u32 {
            let id = start_job(store, JobSpec::new(owner, cmd));
            let queue = Arc::clone(&store.jobs[&id].events.queue);
            wait_until(NEVER_FILLED, || is_full(&queue));
            id
        }

        #[test]
        fn blocked_reader_delivers_every_line_in_order() {
            let lines = 2 * JOB_QUEUE_BYTES / PADDED_LINE_BYTES;
            let mut store = make_store();
            let cmd = format!("seq -f %0{PADDED_LINE_BYTES}g 1 {lines}");
            let id = start_blocked(&mut store, task_owner(1), &cmd);
            assert!(
                store.jobs[&id].reap_state.lock().is_enabled(),
                "a parked reader must hold off the reap"
            );

            let events = collect_until_exit(id, || store.next_event(&task_owner(1)));

            let stdout: Vec<String> = events
                .iter()
                .filter_map(|(_, event)| match event {
                    JobEvent::Stdout(line) => Some(line.text.clone()),
                    _ => None,
                })
                .collect();
            let expected: Vec<String> = (1..=lines)
                .map(|n| format!("{n:0PADDED_LINE_BYTES$}"))
                .collect();
            assert_eq!(stdout, expected);
            assert!(matches!(events.last(), Some((_, JobEvent::Exit(0, false)))));
        }

        enum Teardown {
            KillTask,
            KillPlugin,
            KillSession,
            DropStore,
            RemoveWhileLeased,
        }

        /// The leased case is `jobwait` holding the events inside a
        /// callback: nothing drains them, so only closing the job's queue can
        /// release the job's task.
        #[test_case(Teardown::KillTask ; "kill_task")]
        #[test_case(Teardown::KillPlugin ; "kill_plugin")]
        #[test_case(Teardown::KillSession ; "kill_session")]
        #[test_case(Teardown::DropStore ; "drop_store")]
        #[test_case(Teardown::RemoveWhileLeased ; "remove_while_leased")]
        fn teardown_releases_blocked_readers(teardown: Teardown) {
            let lua = Lua::new();
            let session = MakiId::generate();
            let owner = match teardown {
                Teardown::KillPlugin => plugin_owner(),
                Teardown::KillSession => session_owner(session),
                _ => task_owner(1),
            };
            let mut store = make_store();
            let id = start_blocked(&mut store, owner.clone(), FLOOD_CMD);
            let reaped = Arc::clone(&store.jobs[&id].reap_state);
            let held = matches!(teardown, Teardown::RemoveWhileLeased)
                .then(|| store.lease_events(id, Some(1), TEST_PLUGIN).unwrap());

            match teardown {
                Teardown::KillSession => store.kill_session(&lua, session),
                Teardown::DropStore => drop(store),
                _ => {
                    store.kill_owner(&lua, &owner);
                }
            }

            wait_until(NEVER_RELEASED, || !reaped.lock().is_enabled());
            if let Some(lease) = held {
                wait_until(NEVER_RELEASED, || senders_gone(&lease));
            }
        }

        /// Both readers park at once. Each keeps the run it waited for, so
        /// released permits never bounce between them.
        #[test]
        fn two_blocked_streams_drain_to_exit() {
            let mut store = make_store();
            let cmd = format!("{FLOOD_CMD} & {FLOOD_CMD} >&2");
            let id = start_blocked(&mut store, task_owner(1), &cmd);

            store.kill(id, Some(1), TEST_PLUGIN, None);
            let events = collect_until_exit(id, || store.next_event(&task_owner(1)));

            let stdout = events
                .iter()
                .filter(|(_, event)| matches!(event, JobEvent::Stdout(_)))
                .count();
            let stderr = events
                .iter()
                .filter(|(_, event)| matches!(event, JobEvent::Stderr(_)))
                .count();
            assert!(stdout > 0 && stderr > 0, "both streams were read");
            let delivered: usize = events.iter().map(|(_, event)| queued_bytes(event)).sum();
            assert!(delivered > JOB_QUEUE_BYTES, "queued lines were lost");
            assert!(matches!(events.last(), Some((_, JobEvent::Exit(..)))));
        }

        #[test]
        fn jobstop_on_a_blocked_job_drains_to_exit() {
            let mut store = make_store();
            let id = start_blocked(&mut store, task_owner(1), FLOOD_CMD);

            store.kill(id, Some(1), TEST_PLUGIN, None);
            let events = collect_until_exit(id, || store.next_event(&task_owner(1)));

            let delivered: usize = events.iter().map(|(_, event)| queued_bytes(event)).sum();
            assert!(delivered > JOB_QUEUE_BYTES, "queued lines were lost");
            assert!(matches!(events.last(), Some((_, JobEvent::Exit(..)))));
        }

        #[test]
        fn forget_keeps_a_blocked_job_until_it_exits() {
            let lua = Lua::new();
            let mut store = make_store();
            let id = start_blocked(&mut store, session_owner(MakiId::generate()), FLOOD_CMD);

            store.forget(&lua, id, None, TEST_PLUGIN);
            assert!(
                store.snapshot(id, None, TEST_PLUGIN).is_some(),
                "a job that has not exited must survive forget"
            );

            store.kill(id, None, TEST_PLUGIN, None);
            let events = collect_until_exit(id, || next_plugin_event(&mut store));
            let Some((_, JobEvent::Exit(code, _))) = events.last() else {
                panic!("{NEVER_EXITED}");
            };
            store.complete(&lua, id, *code);
            store.forget(&lua, id, None, TEST_PLUGIN);
            assert!(store.snapshot(id, None, TEST_PLUGIN).is_none());
        }
    }
}
