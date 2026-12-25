use std::env;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};

use maki_agent::command::{self, CustomCommand};
use maki_agent::external::{Descriptor, READ, SessionError};
use maki_agent::permissions::PermissionManager;
use maki_agent::tools::ToolRegistry;
use maki_config::project::{self, ProjectDecision, TrustAnswer, TrustMode, policy_grant};
use maki_config::{
    Config, ProjectConfig, install_model_settings, load_env_files, load_permissions,
};
use maki_lua::{InitFiles, Interaction, PackPlan, PluginHost};
use maki_providers::model::{EXTERNAL_PREFIX, Model};
use maki_providers::provider::startup_model_specs;
use maki_providers::spec::Owner;
use maki_storage::StateDir;
use maki_storage::model::read_model;
use maki_ui::external::{
    CONFIG_FALLBACK_WARNING, Handoff, InitialModel, Reopen, Selection, choose_initial_model,
    session_owner,
};
use maki_ui::{OpenSession, RunOutcome};

use crate::cli::Cli;
use crate::provider_scripts;
use crate::resume::{self, Resolved};
use crate::setup;

const FALLBACK_MODEL_SPEC: &str = "anthropic/claude-sonnet-4-20250514";
const MODEL_FALLBACK_WARNING: &str = "model resolution failed, keeping previous model";
const POLICY_GRANT_NOTICE: &str = "folder trusted by trust.paths pattern";

/// One generation of the app: everything torn down and rebuilt on `/reload`.
/// Dropping it joins the Lua thread via `PluginHost::drop`.
struct Stack {
    plugin_host: PluginHost,
    config: Config,
    commands: Vec<CustomCommand>,
    model: Model,
    needs_login: bool,
}

impl Stack {
    fn timeouts(&self) -> maki_providers::Timeouts {
        maki_providers::Timeouts::from(&self.config.provider)
    }
}

/// Background teardown of the previous generation. `defer` keeps the slow
/// drop (a Lua thread join, capped at 2s in `PluginHost::drop`) off the
/// `/reload` hot path. Joining on replace and on drop covers every exit
/// path, including `?` unwinds, so no VM is abandoned mid-shutdown and at
/// most one teardown is ever in flight.
#[derive(Default)]
struct Teardown(Option<JoinHandle<()>>);

impl Teardown {
    fn defer(&mut self, work: impl FnOnce() + Send + 'static) {
        self.join();
        self.0 = Some(thread::spawn(work));
    }

    fn join(&mut self) {
        if let Some(handle) = self.0.take()
            && handle.join().is_err()
        {
            tracing::warn!("background teardown panicked");
        }
    }
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.join();
    }
}

pub(super) fn discover_commands(disable: bool, cwd: &Path) -> Vec<CustomCommand> {
    if disable {
        return Vec::new();
    }
    command::discover_commands(cwd)
}

fn load_config(
    plugin_host: &PluginHost,
    cli: &Cli,
    init_files: InitFiles,
    project_config: &ProjectConfig,
    names: &super::KnownNames<'_>,
    warnings: &mut Vec<String>,
) -> Result<Config> {
    let raw_config = plugin_host
        .load_init_files(init_files, warnings)
        .context("load init.lua files")?;

    let mut config = raw_config
        .unwrap_or_default()
        .into_config(&names(plugin_host)?)
        .context("invalid config")?;
    config.permissions = load_permissions(project_config);

    if cli.yolo || config.always_yolo {
        config.permissions.yolo = true;
    }
    cli.apply_tool_flags(&mut config.agent)?;
    // A turn cap would cut an interactive session short, so
    // `Cli::check_run_path_flags` already refused it outside `-p` and SDK mode.
    config.agent.max_turns = cli.max_turns;
    config.agent.max_budget_usd = cli.max_budget_usd;
    config.validate()?;
    install_model_settings(
        config.context_window,
        config.provider.model_defaults.clone(),
    );
    Ok(config)
}

fn config_or_fallback(
    loaded: Result<Config>,
    fallback: Option<Config>,
    warnings: &mut Vec<String>,
) -> Result<Config> {
    match (loaded, fallback) {
        (Ok(config), _) => Ok(config),
        (Err(e), Some(last_good)) => {
            warnings.push(format!("{CONFIG_FALLBACK_WARNING}: {e:#}"));
            Ok(last_good)
        }
        (Err(e), None) => Err(e),
    }
}

struct Launch<'a> {
    cli: Cli,
    cwd: &'a Path,
    storage: &'a StateDir,
    interaction: Interaction,
}

pub(super) struct LoadedHost {
    pub(super) plugin_host: PluginHost,
    pub(super) config: Config,
    pub(super) warnings: Vec<String>,
}

pub(super) fn session_permissions(
    host: &PluginHost,
    config: &Config,
    cwd: &Path,
    project: &ProjectConfig,
) -> Arc<PermissionManager> {
    Arc::new(PermissionManager::new(
        config.permissions.clone(),
        cwd.to_owned(),
        project.clone(),
        host.plugin_rules(),
    ))
}

async fn load_host(
    launch: &Launch<'_>,
    trust: &ProjectDecision,
    fallback_config: Option<Config>,
) -> Result<LoadedHost> {
    let cli = &launch.cli;
    let mut plugin_host = PluginHost::start(
        Arc::clone(ToolRegistry::global_arc()),
        launch.interaction,
        !cli.no_jit,
    )
    .context("initialize lua plugin host")?;

    let (config, warnings) = super::load_plugins(
        &mut plugin_host,
        cli.no_plugins,
        if fallback_config.is_some() {
            super::BuiltinFailure::Warn
        } else {
            super::BuiltinFailure::Fatal
        },
        launch.interaction,
        cli.print && cli.model.is_none() && cli.agent.is_none(),
        |host, names, warnings| {
            warnings.extend(trust.warning.clone());
            let loaded = load_config(
                host,
                cli,
                InitFiles::resolve(&trust.project_config, cli.no_plugins),
                &trust.project_config,
                names,
                warnings,
            );
            config_or_fallback(loaded, fallback_config, warnings)
        },
    )
    .await?;

    Ok(LoadedHost {
        plugin_host,
        config,
        warnings,
    })
}

async fn reload_trusted_host(
    launch: &Launch<'_>,
    trust: &ProjectDecision,
    mut host: LoadedHost,
) -> Result<LoadedHost> {
    host.plugin_host.begin_shutdown();
    ToolRegistry::global().clear_lua();
    drop(host);
    load_env_files(&trust.project_config);
    load_host(launch, trust, None).await
}

async fn native_stack(
    launch: &Launch<'_>,
    loaded: LoadedHost,
    fallback_model: Option<Model>,
    prepared: Option<&Model>,
    session_model: Option<&str>,
) -> Result<(Stack, Vec<String>)> {
    let cli = &launch.cli;
    let LoadedHost {
        plugin_host,
        mut config,
        mut warnings,
    } = loaded;
    let commands = discover_commands(cli.no_commands, launch.cwd);

    setup::remember_thinking(&mut config.session_defaults, launch.storage);
    let model_result = match prepared {
        Some(model) => Ok((model.clone(), None)),
        None => {
            setup::resolve_model(
                cli.model.as_deref(),
                &config.provider,
                launch.storage,
                session_model,
            )
            .await
        }
    };
    let (model, needs_login) = match (model_result, fallback_model) {
        (Ok((m, warning)), _) => {
            warnings.extend(warning);
            (m, false)
        }
        (Err(e), Some(last_model)) if config.provider.model_policy.allows(&last_model.spec()) => {
            warnings.push(format!("{MODEL_FALLBACK_WARNING}: {e:#}"));
            (last_model, false)
        }
        (Err(_), _) if !cli.print => {
            let placeholder = Model::from_spec(FALLBACK_MODEL_SPEC).expect("fallback model");
            (placeholder, true)
        }
        (Err(e), _) => return Err(e),
    };

    Ok((
        Stack {
            plugin_host,
            config,
            commands,
            model,
            needs_login,
        },
        super::sanitize_warnings(&warnings),
    ))
}

/// The tab a run opens on. Which session that is lives in [`crate::resume`],
/// and the only step left here is the TUI-only one: an explicit `--model` is a
/// choice about the session being opened, and a session's own spec is what
/// every later switch reads.
fn open_tab(resolved: Resolved, model: &str, explicit_model: bool, cwd: &str) -> OpenSession {
    let mut tab = resolved.into_session(model, cwd);
    if explicit_model {
        tab.session.set_model(model.to_owned());
    }
    tab
}

pub(super) fn read_initial_prompt(cli_prompt: Option<String>) -> Result<Option<String>> {
    match cli_prompt {
        Some(p) => Ok(Some(p)),
        None if !io::stdin().is_terminal() => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf).context("read stdin")?;
            Ok(Some(buf))
        }
        None => Ok(None),
    }
}

/// A project `.env` is loaded exactly once, when a folder that was not trusted
/// becomes trusted. Every other rebuild must leave the process env alone.
fn should_load_project_env(was_trusted: bool, now_trusted: bool) -> bool {
    !was_trusted && now_trusted
}

/// Join the old plugin host's thread before loading a newly trusted project
/// environment. The new host needs it in place before reading config.
async fn rebuild_host(
    launch: &Launch<'_>,
    mut plugin_host: PluginHost,
    config: Config,
    teardown: &mut Teardown,
    trust: &ProjectDecision,
    was_trusted: bool,
    pack: Option<PackPlan>,
) -> Result<LoadedHost> {
    // Shut the old host down first so nothing can repopulate the registry after
    // the clear: its senders disconnect, the watchdog aborts in-flight
    // callbacks, and only this thread issues loads.
    plugin_host.begin_shutdown();
    ToolRegistry::global().clear_lua();

    let load_env = should_load_project_env(was_trusted, trust.project_config.is_trusted());
    // A package plan has to wait for the old revision leases to close, and an
    // env load may not run beside a thread that can read the env; an ordinary
    // reload does neither and drops the stack in the background.
    if pack.is_some() || load_env {
        teardown.join();
        drop(plugin_host);
    } else {
        teardown.defer(move || drop(plugin_host));
    }
    let pack_report = match pack {
        Some(plan) => Some(maki_lua::apply_pack_plan(plan).await),
        None => None,
    };

    if load_env {
        // The plugin threads are joined before changing the environment.
        // Tokio's workers and any telemetry exporter may still be parked.
        load_env_files(&trust.project_config);
    }

    let mut host = load_host(launch, trust, Some(config)).await?;
    if let Some(report) = pack_report {
        let changes = report.changed().then(|| report.summary());
        host.warnings
            .splice(..0, changes.into_iter().chain(report.failures));
    }
    Ok(host)
}

enum StartupModel {
    Native(Option<Model>),
    External(String),
    Picked(InitialModel),
    Cancelled,
}

async fn startup_model(
    LoadedHost {
        plugin_host,
        config,
        ..
    }: &LoadedHost,
    launch: &Launch<'_>,
    project: &ProjectConfig,
    saved: Option<&str>,
    allow_picker: bool,
) -> Result<StartupModel> {
    let policy = &config.provider.model_policy;
    let default = config.provider.default_model.as_deref();
    if let Some(spec) = saved {
        if let Some(selector) = plugin_host.event_handle().model_alias(spec, false).await? {
            return Ok(StartupModel::External(selector));
        }
        // Only resolve here if a saved native model could preempt a CLI default or picker.
        if default.map_or(allow_picker, |s| s.starts_with(EXTERNAL_PREFIX))
            && policy.allows(spec)
            && let Ok(model) = setup::saved_model(spec).await
        {
            return Ok(StartupModel::Native(Some(model)));
        }
    }
    if let Some(spec) = default {
        return Ok(if spec.starts_with(EXTERNAL_PREFIX) {
            StartupModel::External(spec.to_owned())
        } else {
            StartupModel::Native(None)
        });
    }
    if !allow_picker {
        return Ok(StartupModel::Native(None));
    }
    let agents = plugin_host.event_handle().external_agents().await?;
    if !agents.iter().any(|a| a.model_spec(policy).is_some())
        || !startup_model_specs(launch.storage, policy).is_empty()
    {
        return Ok(StartupModel::Native(None));
    }
    let picked = choose_initial_model(
        &plugin_host.event_handle(),
        &agents,
        policy,
        &session_permissions(plugin_host, config, launch.cwd, project),
        launch.storage,
        config.storage.max_log_bytes,
        &config.ui,
    )
    .await?;
    Ok(picked.map_or(StartupModel::Cancelled, StartupModel::Picked))
}

async fn checked_agents(
    loaded: &mut LoadedHost,
    spec: Option<&str>,
    tab: &OpenSession,
) -> Result<Option<Vec<Descriptor>>> {
    let agents = loaded
        .plugin_host
        .event_handle()
        .permitted_external_agents()
        .await?;
    let policy = &loaded.config.provider.model_policy;
    let restricted = agents.is_none() || policy.is_restrictive();
    let agents = agents.unwrap_or_default();
    let unavailable =
        spec.filter(|&spec| !agents.iter().any(|agent| agent.matches_model(policy, spec)));
    if tab.session.meta.external.is_some()
        && (unavailable.is_some() || session_owner(tab, &agents, policy).is_none())
    {
        eprintln!(
            "The original model is unavailable or blocked by model policy. Showing local history."
        );
        return Ok(None);
    }
    if let Some(spec) = unavailable {
        if restricted {
            bail!(
                "Model policy blocks CLI model {spec}. Check allowed_models and excluded_models."
            );
        }
        bail!(SessionError::Unlisted(spec.to_owned()));
    }
    Ok(Some(agents))
}

fn start_diagnostics(config: &Config, trust: &ProjectDecision) {
    setup::init_logging(&config.storage, trust.project_config.config_root());
    setup::init_telemetry(&config.telemetry);
    setup::install_panic_log_hook();
    setup::warn_ignored_provider_fields();
}

pub async fn run(cli: Cli, mut legacy_notice: Option<String>) -> Result<()> {
    let storage = StateDir::resolve().context("resolve data directory")?;

    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());

    // Only the interactive UI can answer an install confirmation or a trust
    // prompt. The other modes refuse the install with its reason and skip
    // untrusted project config with a warning, terminal or not.
    let can_ask = !cli.print && io::stdin().is_terminal() && io::stderr().is_terminal();
    let interactive = can_ask && io::stdout().is_terminal();
    let interaction = if cli.print {
        Interaction::None
    } else {
        Interaction::Tty
    };
    // `--trust` answers the question up front, so it holds wherever Maki runs.
    // Without it the store is the only source of an answer this early.
    let mode = if cli.trust {
        TrustMode::Session
    } else {
        TrustMode::Consult
    };
    let mut trust = project::resolve(&storage, &cwd, mode);
    let mut teardown = Teardown::default();
    maki_providers::model_registry::load(&storage);
    load_env_files(&trust.project_config);
    let mut launch = Launch {
        cli,
        cwd: &cwd,
        storage: &storage,
        interaction,
    };
    let cli = &launch.cli;
    // A provider-style alias must be pinned before -c searches by owner.
    let mut loaded = if let Some(model) = &cli.model
        && cli.agent.is_none()
        && !cli.no_plugins
        && !model.starts_with(EXTERNAL_PREFIX)
        && let Some((slug, _)) = model.split_once('/')
        && matches!(Owner::of(slug), Owner::Unknown)
    {
        let host = load_host(&launch, &trust, None).await?;
        let handle = host.plugin_host.event_handle();
        if let Some(selector) = handle.model_alias(model, false).await? {
            launch.cli.model = Some(selector);
        } else if handle
            .external_agents()
            .await?
            .iter()
            .flat_map(Descriptor::aliases)
            .any(|alias| {
                alias
                    .split_once('/')
                    .is_some_and(|(provider, _)| provider == slug)
            })
        {
            bail!(SessionError::Unlisted(model.clone()));
        }
        Some(host)
    } else {
        None
    };
    let mut external_spec = launch.cli.take_external_model()?;
    if launch.cli.reviewer.is_some() && external_spec.is_none() {
        bail!("--reviewer requires an available CLI model. Check maki models --refresh");
    }
    let cwd_str = cwd.to_string_lossy().into_owned();
    let mut resolved = resume::resolve(&launch.cli, &cwd_str, &storage, external_spec.as_deref())?;
    let mut picked = None;
    let mut saved_native = None;
    let mut notice = None;
    let mut automatic_trust = |trust: &ProjectDecision, config: &Config| {
        let pattern = policy_grant(&trust.state, &config.trust)?;
        notice = Some(format!("{POLICY_GRANT_NOTICE} {pattern}"));
        Some(TrustAnswer::Trust)
    };
    if launch.cli.model.is_none()
        && launch.cli.agent.is_none()
        && resolved.session_model().is_none()
    {
        let saved = read_model(&storage);
        if saved
            .as_deref()
            .is_some_and(|s| s.starts_with(EXTERNAL_PREFIX))
        {
            launch.cli.model = saved;
        } else {
            let mut host = load_host(&launch, &trust, None).await?;
            // A trusted project may supply the key that makes a saved native
            // model available ahead of a CLI default or the initial picker.
            if let Some(answer) = automatic_trust(&trust, &host.config) {
                trust = project::apply_answer(&storage, trust, answer);
                host = reload_trusted_host(&launch, &trust, host).await?;
            }
            let allow_picker = interactive && launch.cli.check_external().is_ok();
            match startup_model(
                &host,
                &launch,
                &trust.project_config,
                saved.as_deref(),
                allow_picker,
            )
            .await?
            {
                StartupModel::Native(model) => saved_native = model,
                StartupModel::External(spec) => launch.cli.model = Some(spec),
                StartupModel::Picked(model) => {
                    launch.cli.model = Some(model.spec.clone());
                    picked = Some(model);
                }
                StartupModel::Cancelled => return Ok(()),
            }
            loaded = Some(host);
        }
        external_spec = launch.cli.take_external_model()?;
    }
    let cli = &launch.cli;
    let mut external = Default::default();
    let first_agent = resolved.external_agent(cli)?;
    let starts_native = first_agent.is_none();
    let mut host = if let Some(name) = first_agent {
        let start_type = resolved.start_type;
        let tab = resolved.into_session("", &cwd_str);
        if super::external::history_only(&tab, cli, interactive, &cwd_str)? {
            return super::external::history(tab, cli);
        }
        let was_trusted = trust.project_config.is_trusted();
        if !was_trusted && let Some(model) = &mut picked {
            model.release_terminal();
        }
        let mut startup = match loaded {
            Some(host) => host,
            None => load_host(&launch, &trust, None).await?,
        };
        let Some(mut agents) = checked_agents(&mut startup, external_spec.as_deref(), &tab).await?
        else {
            return super::external::history(tab, cli);
        };
        let config = &startup.config;
        let answer = automatic_trust(&trust, config).or_else(|| {
            if interactive
                && config.trust.prompt
                && let Some(question) = trust.state.unrecorded()
                && let Some(agent) = agents.iter().find(|agent| {
                    agent.name == name
                        && agent.supports_profile(cli.agent_profile.as_deref().unwrap_or(READ))
                })
            {
                let model = agent.model_alias.as_deref().unwrap_or(&name);
                Some(maki_ui::ask_agent_trust(question, model))
            } else {
                None
            }
        });
        if let Some(answer) = answer {
            trust = project::apply_answer(&storage, trust, answer);
            if let Some(warning) = &trust.warning {
                eprintln!("warning: {warning}");
            }
        }
        if !trust.project_config.is_trusted() {
            if tab.session.meta.external.is_some() {
                return super::external::history(tab, cli);
            }
            bail!("CLI models require a trusted project. Review it before using --trust");
        }
        if !was_trusted {
            startup = reload_trusted_host(&launch, &trust, startup).await?;
            let Some(reloaded) =
                checked_agents(&mut startup, external_spec.as_deref(), &tab).await?
            else {
                return super::external::history(tab, cli);
            };
            agents = reloaded;
        }
        start_diagnostics(&startup.config, &trust);
        setup::report_session_start(start_type, Some(&tab.session.id));
        tracing::info!(agent = %name, "starting CLI session");
        let profile = cli
            .agent_profile
            .clone()
            .or_else(|| {
                tab.session
                    .meta
                    .external
                    .as_ref()
                    .map(|meta| meta.identity.profile.clone())
            })
            .or_else(|| {
                (external_spec.is_none() || !can_ask || cli.exit_on_done).then(|| READ.to_owned())
            });
        let mut selection = Selection::Start {
            tab: Box::new(tab),
            name,
            profile,
            picked,
            initial: read_initial_prompt(cli.initial_prompt.clone())?,
        };
        loop {
            let permissions = session_permissions(
                &startup.plugin_host,
                &startup.config,
                &cwd,
                &trust.project_config,
            );
            permissions.set_cwd(env::current_dir().context("resolve session directory")?);
            match super::external::run(cli, &mut startup, agents, selection, &storage, permissions)
                .await?
            {
                None => return Ok(()),
                Some(Handoff::Native { tabs, native }) => {
                    external = *tabs;
                    resolved = native.map_or_else(
                        || Resolved::fresh(&storage),
                        |open| Resolved::from_open(*open),
                    );
                    break startup;
                }
                Some(Handoff::Reload { tabs, pack }) => {
                    let was_trusted = trust.project_config.is_trusted();
                    trust = project::resolve(&storage, &cwd, mode);
                    if !trust.project_config.is_trusted() {
                        bail!("Project trust changed. Review the project before restarting Maki.");
                    }
                    startup = rebuild_host(
                        &launch,
                        startup.plugin_host,
                        startup.config,
                        &mut teardown,
                        &trust,
                        was_trusted,
                        pack,
                    )
                    .await?;
                    agents = startup.plugin_host.event_handle().external_agents().await?;
                    selection = Selection::Reload(tabs);
                }
            }
        }
    } else if let Some(host) = loaded {
        host
    } else {
        load_host(&launch, &trust, None).await?
    };
    // The card owns the terminal, so it is drawn before logging, telemetry and
    // the panic hook claim it, and while the process is still single-threaded.
    // Every mode settles the question here, so a policy grant reaches `-p` and
    // the SDK exactly as it reaches the UI; only the card is TUI-only.
    let answer = automatic_trust(&trust, &host.config).or_else(|| {
        trust
            .state
            .unanswered()
            .filter(|_| can_ask && host.config.trust.prompt)
            .map(maki_ui::ask_trust)
    });
    match answer {
        Some(answer) => {
            let was_trusted = trust.project_config.is_trusted();
            trust = project::apply_answer(&storage, trust, answer);
            if should_load_project_env(was_trusted, trust.project_config.is_trusted()) {
                host = reload_trusted_host(&launch, &trust, host).await?;
                saved_native = None;
            } else {
                host.warnings.extend(trust.warning.clone());
            }
        }
        // A run that cannot ask says so instead of silently dropping the files.
        None => host.warnings.extend(trust.state.restricted_warning()),
    }

    let (mut stack, startup_warnings) = native_stack(
        &launch,
        host,
        None,
        external.prepared_model().or(saved_native.as_ref()),
        resolved.session_model(),
    )
    .await?;

    if starts_native {
        start_diagnostics(&stack.config, &trust);
    }

    // Discovery runs before logging is initialized, so a package problem has
    // no log to reach either. The TUI shows these in its first generation; a
    // mode that never opens the UI has to report them here or a broken
    // package fails in complete silence.
    if cli.print {
        for warning in startup_warnings
            .iter()
            .chain(&provider_scripts::startup_warning())
        {
            eprintln!("warning: {warning}");
        }
    }

    // Resolved before the modes diverge, so `--print`, the SDK and the UI
    // cannot pick different sessions, different ids or a different cwd to look
    // in, and all three report the same start to telemetry.
    setup::report_session_start(resolved.start_type, Some(&resolved.id));

    if cli.is_sdk_mode() {
        let prompt_slots = stack
            .plugin_host
            .event_handle()
            .collect_prompt_slots(Some(resolved.id.as_str()))
            .await;
        let (resumed, claim) = resolved.into_resumed();
        let timeouts = stack.timeouts();
        let interrupt = crate::sdk_mode::run(crate::sdk_mode::SdkParams {
            cli: launch.cli,
            resumed,
            claim,
            model: stack.model,
            config: stack.config.agent,
            permissions_config: stack.config.permissions,
            timeouts,
            state_dir: storage.clone(),
            prompt_slots,
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy.clone()),
            plugin_rules: stack.plugin_host.plugin_rules(),
            lua_handle: stack.plugin_host.event_handle(),
            project_config: trust.project_config.clone(),
        })
        .await
        .context("run sdk mode")?;
        drop(stack.plugin_host);
        teardown.join();
        interrupt.exit_if_caught();
        return Ok(());
    }

    if cli.print {
        let cli = launch.cli;
        let (resumed, claim) = resolved.into_resumed();
        let timeouts = stack.timeouts();
        let background_wait = cli.background_wait();
        let host_prompt = cli.host_prompt();
        let finished = crate::print::run(crate::print::PrintParams {
            model: stack.model,
            prompt: cli.initial_prompt,
            image_paths: cli.images,
            format: cli.output_format,
            verbose: cli.verbose,
            config: stack.config.agent,
            permissions_config: stack.config.permissions,
            timeouts,
            state_dir: storage.clone(),
            lua_handle: stack.plugin_host.event_handle(),
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy.clone()),
            plugin_rules: stack.plugin_host.plugin_rules(),
            project_config: trust.project_config.clone(),
            host_prompt,
            resumed,
            claim,
            background_wait,
        })
        .await
        .context("run print mode")?;
        drop(stack.plugin_host);
        teardown.join();
        finished.exit_if_failed();
        return Ok(());
    }

    let session_dir = env::current_dir().unwrap_or_else(|_| cwd.clone());
    let mut tabs = vec![open_tab(
        resolved,
        &stack.model.spec(),
        cli.model.is_some(),
        &session_dir.to_string_lossy(),
    )];
    let mut focused = 0;
    let mut handed_over = Vec::new();
    let mut reopen = Reopen::default();
    let mut warnings = startup_warnings;
    let mut initial_prompt = if cli.selects_external() {
        None
    } else {
        read_initial_prompt(launch.cli.initial_prompt.take())?
    };
    let cli = &launch.cli;

    loop {
        for OpenSession { session, .. } in &mut tabs {
            // Seeding is idempotent apart from a level the user picked, and
            // `seed` leaves that alone, so a tab that has not spoken yet can be
            // seeded on every pass without a set of the ones already done.
            if session.messages().is_empty() {
                stack
                    .config
                    .session_defaults
                    .seed(&mut session.meta, &session.model);
            }
        }
        // Write grants stay anchored at the launch directory, while the
        // session directory follows the process one, so a `/reload` after
        // `/cd` stays there.
        let permissions = external.project_permissions().unwrap_or_else(|| {
            session_permissions(
                &stack.plugin_host,
                &stack.config,
                &cwd,
                &trust.project_config,
            )
        });
        match env::current_dir() {
            Ok(current) => permissions.set_cwd(current),
            Err(error) => tracing::warn!(
                %error,
                launch_dir = %cwd.display(),
                "the current directory is unreadable, so the session directory falls back to the launch one"
            ),
        }

        let outcome = maki_ui::run(
            maki_ui::EventLoopParams {
                external: std::mem::take(&mut external),
                reopen: std::mem::take(&mut reopen),
                allow_external: cli.check_external_switch().is_ok(),
                // The startup default only (`--model`, then last-used, then
                // config). It seeds `ModelSlots` and catches a session whose
                // model will not resolve. Otherwise each tab runs on its own
                // recorded spec.
                model: stack.model.clone(),
                needs_login: stack.needs_login,
                commands: std::mem::take(&mut stack.commands),
                sessions: std::mem::take(&mut tabs),
                focused,
                startup_warnings: std::mem::take(&mut warnings),
                startup_notice: notice.take(),
                // The scripts are read per run: plugins have just (re)loaded,
                // and a script one of them now replaces is no longer worth a
                // word. An alert, not a status-bar flash: both say where the
                // user's files are, and a 1.5s flash is too short to read.
                startup_alert: [legacy_notice.take(), provider_scripts::startup_warning()]
                    .into_iter()
                    .flatten()
                    .reduce(|shown, next| format!("{shown}\n\n{next}")),
                storage: storage.clone(),
                config: stack.config.agent.clone(),
                ui_config: stack.config.ui.clone(),
                session_defaults: stack.config.session_defaults,
                input_history_size: stack.config.storage.input_history_size,
                max_log_bytes: stack.config.storage.max_log_bytes,
                permissions,
                timeouts: stack.timeouts(),
                exit_on_done: cli.exit_on_done,
                background_wait: cli.background_wait(),
                lua_command_reader: stack.plugin_host.command_reader(),
                keymap_reader: stack.plugin_host.keymap_reader(),
                hint_reader: stack.plugin_host.hint_reader(),
                input_rules_reader: stack.plugin_host.input_rules_reader(),
                ui_action_rx: stack
                    .plugin_host
                    .take_ui_action_rx()
                    .expect("the UI takes the plugin action queue once"),
                ui_waker: stack.plugin_host.ui_waker(),
                lua_event_handle: stack.plugin_host.event_handle(),
                model_policy: Arc::new(stack.config.provider.model_policy.clone()),
                project_config: trust.project_config.clone(),
                trust: trust.state.clone(),
                handed_over: std::mem::take(&mut handed_over),
                host_prompt: cli.host_prompt(),
            },
            initial_prompt.take(),
        )
        .await
        .context("run UI")?;

        match outcome {
            RunOutcome::Exit { session_id, code } => {
                if let Some(session_id) = session_id {
                    let argv0 = env::args_os().next().unwrap_or_default();
                    eprintln!(
                        "Resume session:\n\n  {} -r {session_id}",
                        argv0.to_string_lossy()
                    );
                }
                let started = Instant::now();
                drop(stack);
                let stack_ms = started.elapsed().as_millis() as u64;
                teardown.join();
                tracing::info!(
                    stack_ms,
                    teardown_ms = started.elapsed().as_millis() as u64 - stack_ms,
                    "plugin host and teardown joined"
                );
                if code != 0 {
                    crate::exit(code);
                }
                return Ok(());
            }
            RunOutcome::Reload {
                tabs: reloaded,
                reopen: saved,
                focused: f,
                pack,
                mailboxes,
            } => {
                // Held across the rebuild: a result no run drained yet lives
                // only there.
                handed_over = mailboxes;
                reopen = *saved;
                let started = Instant::now();
                let was_trusted = trust.project_config.is_trusted();
                // Re-read the store: a `/trust` grant, or a `maki trust add`
                // run in another terminal, only takes effect from here.
                trust = project::resolve(&storage, &cwd, mode);
                let host = rebuild_host(
                    &launch,
                    stack.plugin_host,
                    stack.config,
                    &mut teardown,
                    &trust,
                    was_trusted,
                    pack,
                )
                .await?;
                let fallback = (!stack.needs_login).then_some(stack.model);
                let previous = fallback.as_ref().map(Model::spec);
                let (new_stack, new_warnings) =
                    native_stack(&launch, host, fallback, None, previous.as_deref()).await?;
                tabs = reloaded;
                if tabs.is_empty() && reopen.is_empty() {
                    let replacement = Resolved::fresh(&storage);
                    setup::report_session_start(replacement.start_type, Some(&replacement.id));
                    tabs.push(replacement.into_session(&new_stack.model.spec(), &cwd_str));
                }
                stack = new_stack;
                warnings = new_warnings;
                focused = f.min(tabs.len().saturating_sub(1));
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    tabs = tabs.len(),
                    "reload: rebuilt plugins and config"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use color_eyre::eyre::eyre;
    use maki_agent::tools::ToolRegistry;
    use maki_config::{ModelPolicy, RawConfig};
    use maki_providers::Message;
    use maki_storage::id::MakiId;
    use maki_storage::sessions::{ExternalIdentity, ExternalMeta, SessionClaim};
    use maki_ui::AppSession;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::tempdir;
    use test_case::test_case;

    const STARTUP_SPEC: &str = "anthropic/claude-sonnet-4-5";
    const STORED_SPEC: &str = "zai/glm-4.6";
    const CWD: &str = "/project";
    const STORED_MESSAGE: &str = "the turn the stored session already had";
    const EXTERNAL_SPEC: &str = "@global/init.lua/fake";
    const OWNER: &str = "global/init.lua";

    #[test_case("read"; "explicit_read")]
    #[test_case("code"; "private_edits")]
    fn external_model_keeps_explicit_profile(profile: &str) {
        let mut cli =
            Cli::try_parse_from(["maki", "-m", EXTERNAL_SPEC, "--agent-profile", profile]).unwrap();
        let selector = cli.take_external_model().unwrap();
        assert_eq!(selector.as_deref(), Some(EXTERNAL_SPEC));
        assert_eq!(cli.agent.as_deref(), Some("fake"));
        assert_eq!(cli.agent_profile.as_deref(), Some(profile));
        cli.check_external().unwrap();
    }

    #[test_case(EXTERNAL_SPEC, OWNER, true, true; "reregistered")]
    #[test_case(EXTERNAL_SPEC, "replacement", true, false; "same_agent_different_plugin")]
    #[test_case(EXTERNAL_SPEC, OWNER, false, false; "selection_withdrawn")]
    #[test_case("", OWNER, false, true; "legacy_agent")]
    fn external_owner_after_reload(spec: &str, plugin: &str, selectable: bool, available: bool) {
        let dir = tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_owned());
        let mut tab = OpenSession::fresh(spec, CWD, &storage);
        let identity = ExternalIdentity {
            agent: "fake".into(),
            plugin: OWNER.into(),
            profile: "read".into(),
            ..Default::default()
        };
        let mut agents = [Descriptor {
            unlisted: false,
            name: identity.agent.clone(),
            plugin: plugin.into(),
            generation: MakiId::generate(),
            profiles: vec![identity.profile.clone()],
            selectable,
            sandbox_checks: false,
            project_tools: false,
            display_name: String::new(),
            model_alias: None,
            alternate_alias: None,
            inline_review: false,
            resume_interrupted: false,
            model_label: None,
            model_hint: None,
            task_tool: None,
            profile_scopes: Default::default(),
        }];
        tab.session.meta.external = Some(ExternalMeta {
            identity,
            project: CWD.into(),
            ..Default::default()
        });
        let allowed = ModelPolicy::default();
        let restricted = ModelPolicy::new(&[], &[EXTERNAL_SPEC.to_owned()]).unwrap();
        assert!(session_owner(&tab, &[], &allowed).is_none());
        assert_eq!(session_owner(&tab, &agents, &allowed).is_some(), available);
        assert!(session_owner(&tab, &agents, &restricted).is_none());
        agents[0].profiles.clear();
        assert!(session_owner(&tab, &agents, &allowed).is_none());
    }

    fn no_names(_: &PluginHost) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    #[test_case(false, false, false ; "untrusted reload leaves the env alone")]
    #[test_case(true, true, false ; "ordinary reload of a trusted folder does not reload the env")]
    #[test_case(true, false, false ; "a revoked folder does not reload the env")]
    #[test_case(false, true, true ; "a fresh grant loads the project env")]
    fn project_env_loads_only_on_the_grant(was_trusted: bool, now_trusted: bool, expected: bool) {
        assert_eq!(should_load_project_env(was_trusted, now_trusted), expected);
    }

    /// `second_saw_first` requires both joins: `defer` joining the first
    /// closure before spawning the second, and `Drop` joining the second
    /// before the assert reads the flag.
    #[test]
    fn teardown_defer_joins_previous_and_drop_joins_last() {
        let first_done = Arc::new(AtomicBool::new(false));
        let second_saw_first = Arc::new(AtomicBool::new(false));
        let mut teardown = Teardown::default();

        let set = Arc::clone(&first_done);
        teardown.defer(move || set.store(true, Ordering::Release));

        let read = Arc::clone(&first_done);
        let record = Arc::clone(&second_saw_first);
        teardown.defer(move || record.store(read.load(Ordering::Acquire), Ordering::Release));

        drop(teardown);
        assert!(second_saw_first.load(Ordering::Acquire));
    }

    #[test]
    fn teardown_swallows_panic_and_keeps_working() {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));

        let after_panic_ran = Arc::new(AtomicBool::new(false));
        let mut teardown = Teardown::default();
        teardown.defer(|| panic!("intentional"));
        let set = Arc::clone(&after_panic_ran);
        teardown.defer(move || set.store(true, Ordering::Release));
        drop(teardown);

        std::panic::set_hook(prev_hook);
        assert!(after_panic_ran.load(Ordering::Acquire));
    }

    fn test_config() -> Config {
        RawConfig::default()
            .into_config(&[])
            .expect("default config")
    }

    #[test]
    fn broken_config_with_fallback_uses_last_good_and_warns() {
        let mut last_good = test_config();
        last_good.session_defaults.fast = true;
        let mut warnings = Vec::new();

        let config = config_or_fallback(Err(eyre!("boom")), Some(last_good), &mut warnings)
            .expect("fallback config");

        assert!(config.session_defaults.fast);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].starts_with(CONFIG_FALLBACK_WARNING),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("boom"), "{warnings:?}");
    }

    #[test]
    fn broken_config_without_fallback_is_fatal() {
        let mut warnings = Vec::new();
        let err = match config_or_fallback(Err(eyre!("boom")), None, &mut warnings) {
            Err(e) => e,
            Ok(_) => panic!("expected error without fallback"),
        };
        assert!(err.to_string().contains("boom"));
        assert!(warnings.is_empty());
    }

    /// `--no-plugins` keeps the Lua host live (tools + default keymap
    /// still load) but skips user `init.lua`, so a broken project
    /// `init.lua` must not be executed in that mode.
    #[test]
    fn no_plugins_skips_broken_init_lua_but_keeps_host_alive() {
        let dir = tempdir().expect("tempdir");
        let maki_dir: PathBuf = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).expect("mkdir .maki");
        fs::write(
            maki_dir.join("init.lua"),
            "error('broken init lua must not run')",
        )
        .expect("write init.lua");

        let cli = Cli::parse_from(["maki", "--no-plugins"]);
        assert!(cli.no_plugins);

        let mut plugin_host = PluginHost::new(Arc::new(ToolRegistry::new()))
            .expect("live host boots under --no-plugins");

        let config = load_config(
            &plugin_host,
            &cli,
            InitFiles::Disabled,
            &project::resolve_noninteractive(dir.path(), TrustMode::Session).project_config,
            &no_names,
            &mut Vec::new(),
        )
        .expect("no-plugins must skip the broken init.lua and still load defaults");
        assert!(
            !config.plugins.names.is_empty(),
            "default builtin plugins must still be enabled under --no-plugins"
        );

        plugin_host
            .load_builtins(&config.plugins)
            .expect("builtins load on the live host under --no-plugins");

        plugin_host.begin_shutdown();
    }

    /// Negative control for the test above: without `--no-plugins`, the
    /// same broken `init.lua` must surface as an error so the skip path
    /// cannot silently regress into a tautology.
    #[test]
    fn broken_init_lua_errors_without_no_plugins() {
        let dir = tempdir().expect("tempdir");
        let maki_dir: PathBuf = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).expect("mkdir .maki");
        fs::write(
            maki_dir.join("init.lua"),
            "error('broken init lua must not run')",
        )
        .expect("write init.lua");

        let cli = Cli::parse_from(["maki"]);
        assert!(!cli.no_plugins);

        let mut plugin_host =
            PluginHost::new(Arc::new(ToolRegistry::new())).expect("live host boots");

        match load_config(
            &plugin_host,
            &cli,
            InitFiles::GlobalAndProject(maki_dir.join("init.lua")),
            &project::resolve_noninteractive(dir.path(), TrustMode::Session).project_config,
            &no_names,
            &mut Vec::new(),
        ) {
            Err(_) => {}
            Ok(_) => panic!("broken init.lua must error without --no-plugins"),
        }

        plugin_host.begin_shutdown();
    }

    /// A session's recorded spec is the single source of truth for the model
    /// its tab runs on, so both directions matter. An explicit `--model` used
    /// to be ignored on a resumed session, and without one the startup default
    /// must not overwrite the recorded spec, or per tab models die on every
    /// restart.
    #[test_case(false, STORED_SPEC ; "a resumed tab keeps its own spec")]
    #[test_case(true, STARTUP_SPEC ; "explicit model wins over a resumed spec")]
    fn explicit_model_overrides_only_a_resumed_spec(explicit_model: bool, expected_spec: &str) {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        let cwd = dir.path().to_string_lossy().into_owned();
        let mut stored = AppSession::new(STORED_SPEC, &cwd);
        stored.push_message(Message::user(STORED_MESSAGE.to_owned()));
        let stored_id = stored.id;
        stored
            .save(
                &SessionClaim::acquire(stored_id, &storage).expect("claim"),
                &storage,
            )
            .expect("write session to disk");
        let resolved = resume::resolve(&Cli::parse_from(["maki", "-c"]), &cwd, &storage, None)
            .expect("continue resolves");

        let session = open_tab(resolved, STARTUP_SPEC, explicit_model, &cwd).session;

        assert_eq!(session.id, stored_id);
        assert_eq!(
            session
                .messages()
                .iter()
                .filter_map(|m| m.user_text())
                .collect::<Vec<_>>(),
            vec![STORED_MESSAGE]
        );
        assert_eq!(session.model, expected_spec);
    }

    /// A fresh tab opens on the startup spec, which already folded in
    /// `--model`, and under the id the resolver picked, so what the run
    /// reports is what it writes.
    #[test]
    fn a_fresh_tab_opens_on_the_resolved_id_and_the_startup_spec() {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        let resolved = Resolved::fresh(&storage);
        let id = resolved.id.id();
        let session = open_tab(resolved, STARTUP_SPEC, false, CWD).session;

        assert_eq!(session.id, id);
        assert!(session.messages().is_empty());
        assert_eq!(session.model, STARTUP_SPEC);
    }
}
