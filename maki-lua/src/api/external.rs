mod project;
mod research;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::result::Result as StdResult;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use maki_agent::agent::tool_dispatch::resolves_to_plugin;
use maki_agent::external::{
    CODE, Choice, Choices, Configure, Decision, Descriptor, Driver, Event, MAX_TOOL_ID_BYTES, Open,
    Operation, Outcome, Progress, ProjectTools, Prompt, READ, SessionError, SessionInfo, Status,
};
use maki_agent::permissions::{PermissionCheck, PermissionManager};
use maki_agent::tools::{
    BASH_TOOL_NAME, BackgroundFor, CODE_EXECUTION_TOOL_NAME, FileAccess, GLOB_TOOL_NAME,
    GREP_TOOL_NAME, ToolContext, ToolFilter, ToolRegistry,
};
use maki_agent::{AgentEvent, AgentSeed, CancelToken, EventSender};
use maki_config::{
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_OUTPUT_LINES, FILE_WRITE_TOOLS, RawConfig, ToolKey,
};
use maki_providers::catalog_provider_if_available;
use maki_providers::model::EXTERNAL_PREFIX;
use maki_providers::plugin::is_valid_slug;
use maki_providers::spec::Owner;
use maki_storage::id::MakiId;
use maki_storage::sessions::NATIVE_AGENT;
#[cfg(target_os = "linux")]
use mlua::AnyUserData;
use mlua::{AppDataRefMut, Error, Function, Lua, LuaSerdeExt, RegistryKey, Result, Table, Value};
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use shell_words::join as shell_join;
use tokio::sync::{mpsc, oneshot};
use tokio::task::spawn_blocking;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use self::research::Parent;
use super::util::command::plugin_loading;
use super::util::convert::TableExt;
use super::util::pair::pair;
#[cfg(target_os = "linux")]
use super::{
    util::pair::{Pair, err_pair},
    workspace::source,
};
use crate::PluginPermissions;
use crate::review::{
    Approval, ImportPlan, ReviewRequest, ReviewResult, Reviewer, Selection, valid_selection,
};
use crate::runtime::{ConfigScope, TaskCell, TaskScope, run_detached, run_scoped};

const ACCESS_INTERVAL: Duration = Duration::from_secs(1);
const UNTRUSTED: &str = "CLI models require a trusted canonical project directory";
const EDIT: &str = "edit";
const CHECK: &str = "check";
const BASH_ARGV: [&str; 4] = ["/usr/bin/bash", "--noprofile", "--norc", "-c"];
const REVISION_HEX_LEN: usize = 64;
const MAX_COMMAND_BYTES: usize = 512;
const CHECK_RESTRICTED: &str = "External checks require an unrestricted command policy";
const ALLOW_ONCE: &str = "allow_once";
const CANCELLED: &str = "cancelled";
const CLOSE_GRACE: Duration = Duration::from_secs(10);
const CANCEL_GRACE: Duration = Duration::from_secs(3);
const SESSION_CHANGED: &str = "external session changed unexpectedly";
pub(crate) const MODEL_RESTRICTED: &str =
    "External worker cannot confirm its model under this model policy";
const UNCONFIRMED_MODEL: &str = "CLI did not confirm the selected model";
const UNAVAILABLE: &str = "CLI model unavailable or reloaded";
const INVALID: &str = "invalid external agent registration";
const MAX_PERMISSION_TOOLS: usize = 256;
const EXPIRED: &str = "external turn has ended";

#[derive(Default)]
struct CommandLimit {
    agent: Option<usize>,
    bash: Option<usize>,
}

impl CommandLimit {
    fn update(&mut self, agent: Option<usize>, bash: Option<usize>) {
        self.agent = agent.or(self.agent);
        self.bash = bash.or(self.bash);
    }

    fn resolve(&self, default: usize) -> usize {
        self.bash.or(self.agent).unwrap_or(default)
    }
}

#[derive(Default)]
struct LaunchRestrictions {
    project_plugins: HashSet<String>,
    model_policy: bool,
    project_model: bool,
    global_model: Option<String>,
    no_rtk: bool,
    stale_read_check: Option<bool>,
    max_output_lines: CommandLimit,
    max_output_bytes: CommandLimit,
}

pub(crate) fn record_config(lua: &Lua, config: &RawConfig, project: bool) {
    let mut restrictions = lua
        .remove_app_data::<LaunchRestrictions>()
        .unwrap_or_default();
    restrictions.no_rtk |= config.agent.rtk == Some(false);
    if config.agent.stale_read_check.is_some() {
        restrictions.stale_read_check = config.agent.stale_read_check;
    }
    let limit = |key: &str| {
        let value = config
            .plugins
            .get(BASH_TOOL_NAME)?
            .opts
            .get(key)?
            .as_u64()?;
        usize::try_from(value).ok()
    };
    restrictions
        .max_output_lines
        .update(config.agent.max_output_lines, limit("max_output_lines"));
    restrictions
        .max_output_bytes
        .update(config.agent.max_output_bytes, limit("max_output_bytes"));
    restrictions.model_policy |= [
        &config.provider.allowed_models,
        &config.provider.excluded_models,
    ]
    .into_iter()
    .any(|patterns| patterns.as_ref().is_some_and(|values| !values.is_empty()));
    if project {
        restrictions.project_model |= config.provider.default_model.is_some();
        restrictions
            .project_plugins
            .extend(config.plugins.keys().cloned());
    } else {
        restrictions
            .global_model
            .clone_from(&config.provider.default_model);
    }
    lua.set_app_data(restrictions);
}

pub(crate) fn model_restricted(lua: &Lua) -> bool {
    lua.app_data_ref::<LaunchRestrictions>()
        .is_some_and(|r| r.model_policy)
}

pub(super) fn require_global_options(lua: &Lua, plugin: &str) -> Result<()> {
    if lua
        .app_data_ref::<LaunchRestrictions>()
        .is_some_and(|r| r.project_plugins.contains(plugin))
    {
        return Err(Error::runtime(format!(
            "Configure plugins.{plugin} only in global init.lua for external agents"
        )));
    }
    Ok(())
}

struct Registered {
    agent: Descriptor,
    withdrawn: bool,
    task_thinking: bool,
    task_args: HashMap<String, String>,
    task_edit_args: Option<HashMap<String, String>>,
    open: RegistryKey,
    resume: Option<RegistryKey>,
    resume_build: Option<RegistryKey>,
    review: Option<RegistryKey>,
    grants: PluginPermissions,
    unload: CancellationToken,
}

type Registry = HashMap<String, Registered>;

fn registry_mut(lua: &Lua) -> Result<AppDataRefMut<'_, Registry>> {
    if lua.app_data_ref::<Registry>().is_none() {
        lua.set_app_data(Registry::new());
    }
    lua.app_data_mut::<Registry>()
        .ok_or_else(|| Error::runtime(UNAVAILABLE))
}

fn valid_label(label: &str) -> bool {
    !label.trim().is_empty() && !label.chars().any(char::is_control)
}

fn valid_alias(alias: &str) -> bool {
    alias.split_once('/').is_some_and(|(slug, id)| {
        is_valid_slug(slug)
            && matches!(Owner::of(slug), Owner::Unknown)
            && catalog_provider_if_available(slug).is_none()
            && id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    })
}

pub(crate) fn register(
    lua: &Lua,
    plugin: &str,
    grants: PluginPermissions,
    spec: Table,
) -> Result<()> {
    if !plugin_loading() {
        return Err(Error::runtime(INVALID));
    }
    let entry = registration(lua, plugin, grants, spec)?;
    let mut registry = registry_mut(lua)?;
    insert(&mut registry, entry)
}

fn registration(
    lua: &Lua,
    plugin: &str,
    grants: PluginPermissions,
    spec: Table,
) -> Result<Registered> {
    require_global_options(lua, plugin)?;
    let name = spec.get::<String>("name")?;
    let model_alias = spec.opt::<String>("model_alias")?;
    let alternate_alias = spec.opt::<String>("alternate_alias")?;
    let selectable = spec.opt("selectable")?.unwrap_or(false);
    let model_label = spec.opt::<String>("model_label")?;
    let model_hint = spec.opt::<String>("model_hint")?;
    let display_name = spec.get::<String>("display_name")?;
    let profiles = spec.get::<Vec<String>>("profiles")?;
    for alias in model_alias.iter().chain(&alternate_alias) {
        if !selectable || !profiles.iter().any(|p| p == READ) || !valid_alias(alias) {
            return Err(Error::runtime(format!(
                "Invalid or reserved model alias {alias:?}"
            )));
        }
    }
    if let Some(other) = &alternate_alias
        && model_alias.as_ref().is_none_or(|alias| {
            alias == other || alias.split('/').next() != other.split('/').next()
        })
    {
        return Err(Error::runtime(
            "alternate_alias requires a different model_alias under the same provider",
        ));
    }
    let open = spec.get::<Function>("open")?;
    let review = spec.opt::<Function>("review")?;
    let resume_build = spec.opt::<Function>("resume_build")?;
    let inline_review = spec.opt("inline_review")?.unwrap_or(false);
    let coding = profiles.iter().any(|p| p == CODE);
    if inline_review && !coding {
        return Err(Error::runtime("inline_review requires the code profile"));
    }
    if coding && review.is_none() {
        return Err(Error::runtime("coding requires a review callback"));
    }
    if resume_build.is_some() && !coding {
        return Err(Error::runtime("resume_build requires the code profile"));
    }
    if plugin == ConfigScope::Project.label()
        || name == NATIVE_AGENT
        || !name.starts_with(|c: char| c.is_ascii_lowercase())
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
        || [model_label.as_deref(), model_hint.as_deref()]
            .into_iter()
            .flatten()
            .any(|label| !valid_label(label))
        || !valid_label(&display_name)
        || profiles.is_empty()
        || profiles.iter().any(|p| !matches!(p.as_str(), READ | CODE))
        || profiles.iter().collect::<HashSet<_>>().len() != profiles.len()
    {
        return Err(Error::runtime(INVALID));
    }
    let task_edit_args = spec.opt("task_edit_args")?;
    let sandbox_checks = spec.opt_bool("sandbox_checks").unwrap_or(false);
    if sandbox_checks && !coding {
        return Err(Error::runtime("sandbox_checks requires the code profile"));
    }
    if task_edit_args.is_some() && !coding {
        return Err(Error::runtime("task_edit_args requires the code profile"));
    }
    Ok(Registered {
        withdrawn: false,
        task_edit_args,
        agent: Descriptor {
            selectable,
            unlisted: spec.opt("unlisted")?.unwrap_or(false),
            model_alias,
            alternate_alias,
            model_hint,
            inline_review,
            resume_interrupted: spec.opt("resume_interrupted")?.unwrap_or(false),
            sandbox_checks,
            project_tools: coding && spec.opt_bool("project_tools").unwrap_or(false),
            task_tool: spec.opt("task_tool")?,
            profile_scopes: spec.opt("profile_scopes")?.unwrap_or_default(),
            name,
            display_name,
            model_label,
            plugin: plugin.into(),
            generation: MakiId::generate(),
            profiles,
        },
        task_thinking: spec.opt_bool("task_thinking").unwrap_or(false),
        task_args: spec.opt("task_args")?.unwrap_or_default(),
        open: lua.create_registry_value(open)?,
        resume: spec
            .opt::<Function>("resume")?
            .map(|f| lua.create_registry_value(f))
            .transpose()?,
        resume_build: resume_build
            .map(|f| lua.create_registry_value(f))
            .transpose()?,
        review: review.map(|f| lua.create_registry_value(f)).transpose()?,
        grants,
        unload: CancellationToken::new(),
    })
}

fn has_alias(registry: &Registry, alias: &str) -> bool {
    registry
        .values()
        .any(|entry| entry.agent.aliases().any(|name| name == alias))
}

fn insert(registry: &mut Registry, entry: Registered) -> Result<()> {
    let name = entry.agent.name.clone();
    if registry.contains_key(&name) {
        return Err(Error::runtime(format!("duplicate external agent {name}")));
    }
    for alias in entry.agent.aliases() {
        if has_alias(registry, alias) {
            return Err(Error::runtime(format!("duplicate model alias {alias}")));
        }
    }
    registry.insert(name, entry);
    Ok(())
}

fn same_registration(before: &Descriptor, after: &Descriptor) -> bool {
    if before == after {
        return true;
    }
    let mut expected = before.clone();
    expected.model_hint.clone_from(&after.model_hint);
    expected.unlisted = after.unlisted;
    expected.model_alias.clone_from(&after.model_alias);
    expected.alternate_alias.clone_from(&after.alternate_alias);
    expected == *after
}

pub(super) fn replace_models(
    lua: &Lua,
    plugin: &str,
    grants: &PluginPermissions,
    specs: Table,
) -> Result<()> {
    let mut batch = Registry::new();
    for spec in specs.clone().sequence_values::<Table>() {
        let entry = registration(lua, plugin, grants.clone(), spec?)?;
        if !entry.agent.selectable {
            return Err(Error::runtime(INVALID));
        }
        insert(&mut batch, entry)?;
    }
    if batch.len() != specs.pairs::<Value, Value>().count() {
        return Err(Error::runtime(INVALID));
    }
    let mut registry = registry_mut(lua)?;
    let owned = |entry: &Registered| entry.agent.plugin == plugin && entry.agent.selectable;
    for old in registry.values() {
        if owned(old) {
            if let Some(new) = batch.get_mut(&old.agent.name) {
                new.agent.generation = old.agent.generation;
                if !same_registration(&old.agent, &new.agent)
                    || new.task_thinking != old.task_thinking
                    || new.task_args != old.task_args
                    || new.task_edit_args != old.task_edit_args
                {
                    return Err(Error::runtime(INVALID));
                }
            }
        } else if batch.contains_key(&old.agent.name)
            || old.agent.aliases().any(|alias| has_alias(&batch, alias))
        {
            return Err(Error::runtime(INVALID));
        }
    }
    // Keep callbacks for live forks and outstanding reviews. A refresh
    // changes discovery, never the identity or authority of an open tab.
    for old in registry.values_mut().filter(|entry| owned(entry)) {
        let next = batch.remove(&old.agent.name);
        old.withdrawn = next.is_none();
        if let Some(next) = next {
            old.agent = next.agent;
        }
    }
    registry.extend(batch);
    Ok(())
}

pub(crate) fn clear(lua: &Lua, owner: Option<&str>) {
    if let Some(mut registry) = lua.app_data_mut::<Registry>() {
        registry.retain(|_, entry| {
            if owner.is_some_and(|plugin| entry.agent.plugin != plugin) {
                return true;
            }
            entry.unload.cancel();
            false
        });
    }
}

pub(crate) fn has_workers(lua: &Lua) -> bool {
    !model_restricted(lua)
        && lua.app_data_ref::<Registry>().is_some_and(|registry| {
            registry
                .values()
                .any(|entry| !entry.withdrawn && entry.agent.task_tool.is_some())
        })
}

pub(crate) fn list(lua: &Lua) -> Option<Vec<Descriptor>> {
    if model_restricted(lua) {
        return None;
    }
    let mut agents = lua
        .app_data_ref::<Registry>()
        .map(|r| {
            r.values()
                .filter(|e| !e.withdrawn)
                .map(|e| e.agent.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    agents.sort_by(|a, b| a.name.cmp(&b.name));
    Some(agents)
}

pub(super) fn model(lua: &Lua, plugin: &str, name: &str) -> Option<Descriptor> {
    if model_restricted(lua) {
        return None;
    }
    let registry = lua.app_data_ref::<Registry>()?;
    let agent = &registry.get(name).filter(|entry| !entry.withdrawn)?.agent;
    (agent.selectable && agent.plugin == plugin && agent.supports_profile(READ))
        .then(|| agent.clone())
}

pub(super) fn resolve_alias(lua: &Lua, spec: &str) -> Option<String> {
    let registry = lua.app_data_ref::<Registry>()?;
    Descriptor::resolve_alias(
        registry.values().filter(|r| !r.withdrawn).map(|r| &r.agent),
        spec,
    )
}

pub(super) fn resolve_spec(lua: &Lua, spec: String) -> String {
    resolve_alias(lua, &spec).unwrap_or(spec)
}

pub(crate) fn startup_alias(
    lua: &Lua,
    spec: &str,
    default: bool,
) -> StdResult<Option<String>, SessionError> {
    let selector = resolve_alias(lua, spec);
    if default
        && (selector.is_some() || spec.starts_with(EXTERNAL_PREFIX))
        && let Some(config) = lua.app_data_ref::<LaunchRestrictions>()
        && config.project_model
    {
        let fallback = config
            .global_model
            .clone()
            .map(|spec| resolve_spec(lua, spec));
        return Err(SessionError::ProjectDefault(fallback));
    }
    Ok(selector)
}

pub(super) fn worker_model(lua: &Lua, ctx: &ToolContext, spec: &str, agent: &str) -> Result<Table> {
    let entries = lua
        .app_data_ref::<Registry>()
        .ok_or_else(|| Error::runtime(UNAVAILABLE))?;
    let entry = entries
        .get(agent)
        .filter(|entry| !entry.withdrawn && entry.agent.matches_model(&ctx.model_policy, spec))
        .ok_or_else(|| Error::runtime(UNAVAILABLE))?;
    let tool = entry
        .agent
        .task_tool
        .as_ref()
        .ok_or_else(|| Error::runtime(UNAVAILABLE))?;
    if !ctx
        .permissions
        .project_still_trusted(&ctx.permissions.cwd())
        || ctx
            .external_research
            .as_ref()
            .is_some_and(|target| !same_registration(&target.agent, &entry.agent))
        || model_restricted(lua)
        || ctx.task_id.is_some()
        || !resolves_to_plugin(ctx, tool, &entry.agent.plugin)
    {
        return Err(Error::runtime(UNAVAILABLE));
    }
    let table = lua.create_table()?;
    table.set("spec", spec)?;
    table.set("id", agent)?;
    table.set("provider", entry.agent.plugin.as_str())?;
    table.set("task_tool", tool.as_str())?;
    table.set("task_thinking", entry.task_thinking)?;
    table.set("task_args", lua.to_value(&entry.task_args)?)?;
    if ctx.external_research.is_none()
        && let Some(args) = &entry.task_edit_args
    {
        table.set("task_edit_args", lua.to_value(args)?)?;
    }
    Ok(table)
}

pub(crate) struct Access {
    permissions: Arc<PermissionManager>,
    registry: Arc<ToolRegistry>,
    tools: ToolFilter,
    cwd: PathBuf,
    scope: AccessScope,
    background: BackgroundFor,
    checks: Checks,
    parent: Option<Parent>,
}

enum Checks {
    Disabled,
    Tab,
    Project(Arc<FileAccess>),
    Worker(Mutex<HashSet<String>>),
}

enum AccessScope {
    Registered(Descriptor, String),
    Handler {
        plugin: String,
        tool: ToolKey,
        resolved: OnceLock<(bool, String)>,
    },
}

impl AccessScope {
    fn resolved(&self) -> Option<(&str, bool)> {
        match self {
            Self::Registered(agent, profile) => Some((&agent.plugin, profile == CODE)),
            Self::Handler {
                plugin, resolved, ..
            } => Some((plugin, resolved.get()?.0)),
        }
    }
}

impl Access {
    fn builtin(&self, name: &str) -> bool {
        self.tools.matches(name)
            && self
                .registry
                .get(name)
                .is_some_and(|entry| entry.source.plugin.as_ref() == name)
    }

    pub(crate) fn code_execution(&self, lua: &Lua) -> bool {
        cfg!(target_os = "linux")
            && self.builtin(CODE_EXECUTION_TOOL_NAME)
            && self
                .permissions
                .allows_external_code_execution(&self.registry)
            && self.check(lua).is_ok()
    }

    pub(crate) fn search_tools(&self, lua: &Lua) -> Result<Option<Table>> {
        if !self.code_execution(lua) {
            return Ok(None);
        }
        let tools = lua.create_table()?;
        for name in [GLOB_TOOL_NAME, GREP_TOOL_NAME] {
            if self.builtin(name) {
                tools.set(name, true)?;
            }
        }
        Ok(Some(tools))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn source(
        &self,
        lua: &Lua,
        root: AnyUserData,
        request: Table,
        cancelled: impl Fn() -> bool,
    ) -> Result<Pair<String>> {
        let Some((_, edit)) = self.scope.resolved() else {
            return Ok(err_pair(UNAVAILABLE));
        };
        source::view(lua, root, request, &self.cwd, edit, |tool| {
            !cancelled()
                && self.builtin(tool)
                && match tool {
                    GLOB_TOOL_NAME | GREP_TOOL_NAME => self.code_execution(lua),
                    _ => self.check(lua).is_ok(),
                }
        })
        .await
    }

    pub(crate) fn worker_checks(&self) -> bool {
        matches!(self.checks, Checks::Worker(_)) && self.background.chat().is_none()
    }

    fn allows_scopes(&self, tools: &[&str], scopes: &[String], force_prompt: bool) -> bool {
        let scopes: Vec<_> = scopes.iter().map(String::as_str).collect();
        !scopes.is_empty()
            && tools.iter().all(|tool| {
                matches!(
                    self.permissions.check_multi(
                        &ToolKey::native(tool),
                        &scopes,
                        force_prompt,
                        None
                    ),
                    PermissionCheck::Allowed
                )
            })
    }

    fn edit_allowed(&self, paths: Vec<String>) -> bool {
        let mut scopes = Vec::with_capacity(paths.len());
        for path in paths {
            let path = self.cwd.join(path);
            if self.permissions.boundary_block_reason(&path).is_some() {
                return false;
            }
            let Ok(scope) = path.into_os_string().into_string() else {
                return false;
            };
            scopes.push(scope);
        }
        // ACP groups writes and edits together. A standing grant must cover either operation.
        self.allows_scopes(FILE_WRITE_TOOLS, &scopes, false)
    }

    fn allows_bash(&self) -> bool {
        cfg!(target_os = "linux")
            && (matches!(self.checks, Checks::Tab) || self.worker_checks())
            && self.builtin(BASH_TOOL_NAME)
            && self.permissions.allows_external_checks(&self.registry)
    }

    pub(crate) fn command_options(&self, lua: &Lua) -> Result<Option<Table>> {
        if !self.allows_bash() {
            return Ok(None);
        }
        let options = lua.create_table()?;
        if let Some(config) = lua.app_data_ref::<LaunchRestrictions>() {
            options.set(
                "max_output_lines",
                config.max_output_lines.resolve(DEFAULT_MAX_OUTPUT_LINES),
            )?;
            options.set(
                "max_output_bytes",
                config.max_output_bytes.resolve(DEFAULT_MAX_OUTPUT_BYTES),
            )?;
        }
        Ok(Some(options))
    }

    pub(crate) async fn ask_check(
        &self,
        lua: &Lua,
        events: &EventSender,
        cancel: &CancelToken,
        request: Table,
    ) -> Result<&'static str> {
        let (AccessScope::Registered(agent, _), Checks::Worker(used)) = (&self.scope, &self.checks)
        else {
            return Ok(CANCELLED);
        };
        let Some(tool) = &agent.task_tool else {
            return Ok(CANCELLED);
        };
        let id = request.get::<String>("id")?;
        let Some((_, target)) = SandboxCheck::parse(lua, &request, self) else {
            return Ok(CANCELLED);
        };
        let can_approve =
            || self.worker_checks() && !cancel.is_cancelled() && self.check(lua).is_ok();
        if id.trim().is_empty() || !can_approve() {
            return Ok(CANCELLED);
        }
        {
            let mut used = used.lock().unwrap_or_else(PoisonError::into_inner);
            if used.len() >= MAX_PERMISSION_TOOLS || !used.insert(id.clone()) {
                return Ok(CANCELLED);
            }
        }
        let (reply, rx) = oneshot::channel();
        let request = AgentEvent::ExternalCheck {
            id,
            tool: ToolKey::native(tool),
            target: format!("{} · {target}", agent.name),
            reply,
        };
        if events.send(request).is_err() {
            return Ok(CANCELLED);
        }
        let answer = cancel.race(rx);
        let result = if let BackgroundFor::Call(call) = &self.background {
            tokio::select! {
                _ = call.moved() => return Ok(CANCELLED),
                result = answer => result,
            }
        } else {
            answer.await
        };
        let Ok(reply) = result else {
            return Ok(CANCELLED);
        };
        Ok(permission_answer(reply.ok(), can_approve))
    }

    pub(crate) fn registered(&self) -> bool {
        matches!(self.scope, AccessScope::Registered(..))
    }

    pub(crate) fn bind(&self, lua: &Lua, edit: bool, scope: String) -> Result<()> {
        let matches = match &self.scope {
            AccessScope::Registered(agent, profile) => {
                edit == (profile == CODE) && agent.profile_scopes.get(profile) == Some(&scope)
            }
            AccessScope::Handler { resolved, .. } => {
                let current = resolved.get_or_init(|| (edit, scope.clone()));
                current.0 == edit && current.1 == scope
            }
        };
        if !matches || scope.trim().is_empty() {
            return Err(Error::runtime("External worker permission scope changed"));
        }
        self.check(lua)
    }

    pub(crate) fn check(&self, lua: &Lua) -> Result<()> {
        self.check_access(lua, || self.permissions.project_still_trusted(&self.cwd))
    }

    fn check_access(&self, lua: &Lua, trusted: impl FnOnce() -> bool) -> Result<()> {
        let Some((plugin, edit)) = self.scope.resolved() else {
            return Ok(());
        };
        if model_restricted(lua) {
            return Err(Error::runtime(MODEL_RESTRICTED));
        }
        require_global_options(lua, plugin)?;
        if !trusted() {
            return Err(Error::runtime(UNTRUSTED));
        }
        if edit
            && let Some(reason) = self
                .background
                .chat()
                .and_then(AgentSeed::background_write_block)
        {
            return Err(Error::runtime(reason));
        }
        // Native writes carry scopes. Reads have none, so a read restriction
        // still needs to stop a provider before it sees the project.
        self.permissions
            .check_external_tools(
                edit && !matches!(self.checks, Checks::Project(_)),
                &self.registry,
            )
            .map_err(Error::runtime)?;
        if matches!(self.checks, Checks::Tab | Checks::Worker(_))
            && !self.permissions.allows_external_checks(&self.registry)
        {
            return Err(Error::runtime(CHECK_RESTRICTED));
        }
        match &self.scope {
            AccessScope::Registered(agent, profile) => agent
                .check_profile_scope(&self.permissions, profile)
                .map_err(Error::runtime),
            AccessScope::Handler { tool, resolved, .. } => {
                if let Some((_, scope)) = resolved.get()
                    && let PermissionCheck::Denied(reason) =
                        self.permissions.check(tool, scope, None)
                {
                    return Err(Error::runtime(reason));
                }
                Ok(())
            }
        }
    }

    pub(crate) async fn revoked(&self, lua: &Lua) -> Error {
        loop {
            sleep(ACCESS_INTERVAL).await;
            let permissions = Arc::clone(&self.permissions);
            let cwd = self.cwd.clone();
            let trusted = spawn_blocking(move || permissions.project_still_trusted(&cwd))
                .await
                .unwrap_or(false);
            if let Err(reason) = self.check_access(lua, || trusted) {
                return reason;
            }
        }
    }
}

pub(crate) fn worker_access(
    lua: &Lua,
    plugin: &str,
    tool: &str,
    input: &JsonValue,
    ctx: &ToolContext,
) -> Option<Arc<Access>> {
    let entries = lua.app_data_ref::<Registry>();
    let matches = |args: &HashMap<String, String>| {
        args.iter()
            .all(|(key, value)| input.get(key).and_then(|v| v.as_str()) == Some(value))
    };
    let scope = entries
        .iter()
        .flat_map(|entries| entries.values())
        .find_map(|entry| {
            if entry.withdrawn
                || entry.agent.plugin != plugin
                || entry.agent.task_tool.as_deref() != Some(tool)
            {
                return None;
            }
            let profile = if entry.task_edit_args.as_ref().is_some_and(matches) {
                CODE
            } else if matches(&entry.task_args) {
                READ
            } else {
                return None;
            };
            Some(AccessScope::Registered(entry.agent.clone(), profile.into()))
        })
        .or_else(|| {
            (ctx.registry.get(tool)?.tool.tool_kind() == Some("agent")).then(|| {
                AccessScope::Handler {
                    plugin: plugin.to_owned(),
                    tool: ToolKey::native(tool),
                    resolved: OnceLock::new(),
                }
            })
        })?;
    let tools = ToolFilter::configured(&ctx.config);
    let checks = match &scope {
        AccessScope::Registered(agent, profile)
            if agent.sandbox_checks
                && profile == CODE
                && tools.matches(BASH_TOOL_NAME)
                && ctx.event_tx.supports_check_prompts()
                && ctx.session_id.is_some()
                && ctx.mode.plan_path().is_none()
                && ctx.permissions.allows_external_checks(&ctx.registry) =>
        {
            Checks::Worker(Mutex::default())
        }
        _ => Checks::Disabled,
    };
    Some(Arc::new(Access {
        parent: None,
        tools,
        permissions: Arc::clone(&ctx.permissions),
        registry: Arc::clone(&ctx.registry),
        cwd: ctx.permissions.cwd().as_ref().clone(),
        scope,
        background: ctx.background_for.clone(),
        checks,
    }))
}

fn with_registration<T>(
    lua: &Lua,
    agent: &Descriptor,
    profile: &str,
    read: impl FnOnce(&Registered) -> Result<T>,
) -> Result<T> {
    let registry = lua
        .app_data_ref::<Registry>()
        .ok_or_else(|| Error::runtime(UNAVAILABLE))?;
    let entry = registry
        .get(&agent.name)
        .filter(|entry| {
            same_registration(&entry.agent, agent) && entry.agent.supports_profile(profile)
        })
        .ok_or_else(|| Error::runtime(UNAVAILABLE))?;
    read(entry)
}

async fn open(
    lua: &Lua,
    request: Open,
    access: &Access,
    disconnected: CancellationToken,
) -> Result<(Table, CancellationToken)> {
    let (callback, unload) = with_registration(lua, &request.agent, &request.profile, |entry| {
        if entry.withdrawn {
            return Err(Error::runtime(UNAVAILABLE));
        }
        let key = match (&request.resume_id, request.profile.as_str()) {
            (None, _) => Some(&entry.open),
            (Some(_), READ) => entry.resume.as_ref(),
            (Some(_), CODE) if request.interactive => entry.resume_build.as_ref(),
            _ => None,
        }
        .ok_or_else(|| Error::runtime("session resume unavailable"))?;
        Ok((lua.registry_value::<Function>(key)?, entry.unload.clone()))
    })?;
    access.check(lua)?;
    let ctx = lua.create_table()?;
    ctx.set("session_id", request.session.to_string())?;
    ctx.set(
        "disconnect",
        lua.create_function(move |_, ()| {
            disconnected.cancel();
            Ok(())
        })?,
    )?;
    ctx.set("cwd", request.cwd)?;
    ctx.set("trusted", true)?;
    ctx.set("interactive", request.interactive)?;
    ctx.set("reviewer", request.reviewer)?;
    if matches!(access.checks, Checks::Project(_)) {
        ctx.set("project_tools", access.project_tools(lua)?)?;
    }
    let search = access.search_tools(lua)?;
    ctx.set("code_execution", search.is_some())?;
    ctx.set("search_tools", search)?;
    ctx.set("research", access.research_target(lua).is_some())?;
    ctx.set("sandbox_checks", matches!(access.checks, Checks::Tab))?;
    ctx.set("sandbox_commands", access.command_options(lua)?)?;
    ctx.set(
        "rtk",
        !lua.app_data_ref::<LaunchRestrictions>()
            .is_some_and(|r| r.no_rtk),
    )?;
    ctx.set("instructions", request.instructions.text)?;
    let opts = lua.create_table()?;
    opts.set("profile", request.profile)?;
    opts.set("resume_id", request.resume_id)?;
    opts.set("interrupted_prompt", request.interrupted_prompt)?;
    opts.set("interrupted_digest", request.interrupted_digest)?;
    if let Some(fork) = request.fork {
        opts.set("fork_from", fork.source.to_string())?;
        opts.set("side_question", fork.side_question)?;
    }
    if request.stop.is_cancelled() || unload.is_cancelled() {
        return Err(Error::runtime(UNAVAILABLE));
    }
    let (trigger, cancel) = CancelToken::new();
    let scope = TaskScope::new(lua, TaskCell::new(cancel, None, None));
    let callback = callback.call_async::<(Option<Table>, Option<String>)>((ctx, opts));
    let mut opening = Box::pin(run_scoped(lua, scope, callback));
    let opened = tokio::select! {
        biased;
        _ = unload.cancelled() => None,
        _ = request.stop.cancelled() => None,
        _ = access.revoked(lua) => None,
        answer = &mut opening => Some(answer?),
    };
    let Some((session, err)) = opened else {
        trigger.cancel();
        let confirmed = match timeout(CANCEL_GRACE, opening).await {
            Ok(Ok((Some(session), _))) => close_session(lua, session).await,
            Ok(Ok((None, _))) => true,
            _ => false,
        };
        if !confirmed {
            return Err(Error::external(SessionError::ShutdownUnconfirmed));
        }
        return Err(Error::runtime(UNAVAILABLE));
    };
    let session = session.ok_or_else(|| Error::runtime(err.as_deref().unwrap_or(UNAVAILABLE)))?;
    Ok((session, unload))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxCheck {
    argv: Vec<String>,
    cwd: String,
    revision: String,
}

impl SandboxCheck {
    fn parse(lua: &Lua, request: &Table, access: &Access) -> Option<(Self, String)> {
        let check = lua.from_value::<Self>(request.get("check").ok()?).ok()?;
        let target = check.target(access.allows_bash())?;
        Some((check, target))
    }

    async fn allowed(&self, access: &Access) -> bool {
        if !access.allows_bash() {
            return false;
        }
        let Some(bash) = access.registry.get(BASH_TOOL_NAME) else {
            return false;
        };
        let command = match self.argv.split_last() {
            Some((script, prefix)) if prefix == BASH_ARGV => script.clone(),
            _ => self.argv.join(" "),
        };
        let Ok(call) = bash.tool.parse(&json!({"command": command})) else {
            return false;
        };
        let Some(scopes) = call.permission_scopes().await else {
            return false;
        };
        access.allows_scopes(&[BASH_TOOL_NAME], &scopes.scopes, scopes.force_prompt)
    }

    fn target(&self, allow_bash: bool) -> Option<String> {
        let word = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/=._-+".contains(&c))
        };
        if self.revision.len() != REVISION_HEX_LEN
            || !self.revision.bytes().all(|c| c.is_ascii_hexdigit())
            || !self.cwd.starts_with('/')
            || self.cwd.len() > MAX_COMMAND_BYTES
            || !self.argv.first()?.starts_with('/')
        {
            return None;
        }
        let (command, cwd, mode) = if self.argv[0] == BASH_ARGV[0] {
            let (script, prefix) = self.argv.split_last()?;
            let printable = |s: &str| s.bytes().all(|b| b.is_ascii_graphic() || b == b' ');
            if !allow_bash
                || prefix != BASH_ARGV
                || !printable(script)
                || script.trim().is_empty()
                || script.len() > MAX_COMMAND_BYTES
                || !printable(&self.cwd)
                || self.cwd[1..]
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
            {
                return None;
            }
            (
                shell_join(&self.argv),
                shell_join([&self.cwd]),
                "disposable",
            )
        } else if word(&self.cwd) && self.argv.iter().all(|arg| word(arg)) {
            (self.argv.join(" "), self.cwd.clone(), "read-only")
        } else {
            return None;
        };
        (command.len() + cwd.len() <= MAX_COMMAND_BYTES).then(|| {
            format!(
                "{command} in {cwd} (offline, {mode} snapshot {})",
                self.revision
            )
        })
    }
}

fn permission_answer(
    reply: Option<Decision>,
    still_allowed: impl FnOnce() -> bool,
) -> &'static str {
    match reply {
        Some(Decision::AllowOnce) if still_allowed() => ALLOW_ONCE,
        Some(Decision::RejectOnce) => "reject_once",
        _ => CANCELLED,
    }
}

#[derive(PartialEq)]
enum ToolState {
    Available(MakiId),
    Asked,
}

#[derive(Default)]
struct TurnTools {
    active: HashMap<String, ToolState>,
    // A repeated remote ID must never acquire a second permission or a new row.
    finished: HashSet<String>,
}

struct TurnPermissions {
    access: Arc<Access>,
    events: mpsc::Sender<Event>,
    cancel: CancellationToken,
    expired: CancellationToken,
    tools: Mutex<TurnTools>,
    project: Option<project::Answers>,
    features: ProjectTools,
    research_model: Option<Choice>,
    research_requests: AtomicUsize,
}

impl TurnPermissions {
    fn cancelled(&self) -> bool {
        self.expired.is_cancelled() || self.cancel.is_cancelled()
    }

    fn emit(&self, lua: &Lua, event: Table) -> Result<bool> {
        if self.expired.is_cancelled() {
            return Err(Error::runtime(EXPIRED));
        }
        let progress = lua.from_value::<Progress>(Value::Table(event))?;
        if matches!(progress, Progress::Compaction { active: false })
            && let Some(parent) = &self.access.parent
        {
            parent.loaded.reset_to(&parent.startup);
        }
        let Ok(slot) = self.events.try_reserve() else {
            return Ok(false);
        };
        if let Progress::Tool { id, key, state, .. } = &progress {
            if id.trim().is_empty() || id.len() > MAX_TOOL_ID_BYTES {
                return Ok(false);
            }
            let mut tools = self.tools.lock().unwrap_or_else(PoisonError::into_inner);
            if tools.finished.contains(id) {
                return Ok(true);
            }
            if matches!(state.as_str(), "completed" | "failed") {
                tools.active.remove(id);
                tools.finished.insert(id.clone());
            } else if !tools.active.contains_key(id) {
                if tools.active.len() >= MAX_PERMISSION_TOOLS {
                    return Ok(false);
                }
                tools.active.insert(id.clone(), ToolState::Available(*key));
            }
        }
        slot.send(Event::Progress(progress));
        Ok(true)
    }

    fn claim(&self, id: &str) -> Option<MakiId> {
        let mut ids = self.tools.lock().unwrap_or_else(PoisonError::into_inner);
        let state = ids.active.get_mut(id)?;
        let ToolState::Available(key) = *state else {
            return None;
        };
        *state = ToolState::Asked;
        Some(key)
    }

    async fn ask(self: Arc<Self>, lua: Lua, request: Table) -> Result<&'static str> {
        let tool_id = request.get::<String>("id")?;
        if self.claim(&tool_id).is_none()
            || !matches!(&self.access.scope, AccessScope::Registered(_, profile) if profile == CODE)
        {
            return Ok(CANCELLED);
        }
        let action = request.get::<String>("action")?;
        let (target, allowed) = match action.as_str() {
            EDIT => {
                let target = request.get::<String>("target")?;
                let allowed = if let Some(paths) = request.opt::<Vec<String>>("paths")? {
                    if !valid_selection(&paths) {
                        return Ok(CANCELLED);
                    }
                    self.access.edit_allowed(paths)
                } else {
                    false
                };
                (target, allowed)
            }
            CHECK if matches!(self.access.checks, Checks::Tab) => {
                let Some((check, target)) = SandboxCheck::parse(&lua, &request, &self.access)
                else {
                    return Ok(CANCELLED);
                };
                (target, check.allowed(&self.access).await)
            }
            _ => return Ok(CANCELLED),
        };
        Ok(self.approve(&lua, tool_id, action, target, allowed).await)
    }

    async fn approve(
        &self,
        lua: &Lua,
        tool_id: String,
        action: String,
        target: String,
        allowed: bool,
    ) -> &'static str {
        // Research shares the prompt with project tools, including parallel Bash calls.
        let _prompt = match &self.project {
            Some(project) => tokio::select! {
                biased;
                _ = self.expired.cancelled() => return CANCELLED,
                _ = self.cancel.cancelled() => return CANCELLED,
                guard = project.pending.lock() => Some(guard),
            },
            None => None,
        };
        let can_approve = || {
            !self.cancelled()
                && self.access.check(lua).is_ok()
                && self
                    .tools
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .active
                    .get(&tool_id)
                    == Some(&ToolState::Asked)
        };
        if !can_approve() {
            return CANCELLED;
        }
        let reply =
            if self.access.parent.is_some() && (allowed || self.access.permissions.is_yolo()) {
                Some(Decision::AllowOnce)
            } else {
                let (reply, rx) = oneshot::channel();
                let event = Event::Permission {
                    tool_id: tool_id.clone(),
                    action,
                    target,
                    reply,
                };
                if self.events.try_send(event).is_err() {
                    return CANCELLED;
                }
                tokio::select! {
                    biased;
                    _ = self.expired.cancelled() => return CANCELLED,
                    _ = self.cancel.cancelled() => return CANCELLED,
                    result = rx => result.ok(),
                }
            };
        permission_answer(reply, can_approve)
    }
}

fn turn_table(
    lua: &Lua,
    prompt: &Prompt,
    access: &Arc<Access>,
    expired: CancellationToken,
    model: Option<Choice>,
) -> Result<Table> {
    let turn = lua.create_table()?;
    turn.set("tool_locations", true)?;
    turn.set("compaction_updates", true)?;
    turn.set("retry_updates", true)?;
    #[cfg(target_os = "linux")]
    if !matches!(access.checks, Checks::Project(_)) {
        let access = Arc::clone(access);
        let cancel = prompt.cancel.clone();
        let expired = expired.clone();
        turn.set(
            "external_source",
            lua.create_async_function(
                move |lua, (_, root, request): (Table, AnyUserData, Table)| {
                    let (access, cancel, expired) =
                        (Arc::clone(&access), cancel.clone(), expired.clone());
                    async move {
                        access
                            .source(&lua, root, request, || {
                                expired.is_cancelled() || cancel.is_cancelled()
                            })
                            .await
                    }
                },
            )?,
        )?;
    }
    let permissions = Arc::new(TurnPermissions {
        access: Arc::clone(access),
        events: prompt.events.clone(),
        cancel: prompt.cancel.clone(),
        expired,
        tools: Mutex::default(),
        project: matches!(access.checks, Checks::Project(_)).then(project::Answers::new),
        features: prompt.tools.clone(),
        research_model: model.filter(|_| access.research_target(lua).is_some()),
        research_requests: AtomicUsize::new(0),
    });
    if permissions.project.is_some() {
        project::install(lua, &turn, &permissions)?;
    }
    if permissions.research_model.is_some() {
        research::install(lua, &turn, &permissions)?;
    }
    let emitter = Arc::clone(&permissions);
    let interpreter = Arc::clone(&permissions);
    turn.set(
        "external_code_execution",
        lua.create_function(move |lua, _: Table| {
            Ok(!interpreter.cancelled() && interpreter.access.code_execution(lua))
        })?,
    )?;
    turn.set(
        "emit",
        lua.create_function(move |lua, (_, event): (Table, Table)| emitter.emit(lua, event))?,
    )?;
    turn.set(
        "ask",
        lua.create_async_function(move |lua, (_, request): (Table, Table)| {
            Arc::clone(&permissions).ask(lua, request)
        })?,
    )?;
    Ok(turn)
}

fn empty_outcome(status: Status) -> Outcome {
    Outcome {
        status,
        unsent: false,
        text: String::new(),
        usage: None,
        artifact: None,
        checks: None,
        error: None,
    }
}

fn cancel_unsent(prompt: Prompt) {
    let mut outcome = empty_outcome(Status::Cancelled);
    outcome.unsent = prompt.operation == Operation::Prompt;
    let _ = prompt.result.send(Ok(outcome));
}

pub(crate) async fn drive(
    lua: Lua,
    request: Open,
    registry: Arc<ToolRegistry>,
    mut driver: Driver,
    ready: oneshot::Sender<StdResult<(), SessionError>>,
) {
    let resume_id = request.resume_id.clone();
    let require_model = request.agent.model_label.is_some();
    let access = Arc::new(Access {
        parent: request.interactive.then(|| Parent::new(&request)),
        tools: request.tool_filter.clone(),
        checks: if request.interactive && request.profile == CODE && request.agent.project_tools {
            Checks::Project(FileAccess::fresh())
        } else if request.interactive
            && request.profile == CODE
            && request.agent.sandbox_checks
            && request.tool_filter.matches(BASH_TOOL_NAME)
            && request.permissions.allows_external_checks(&registry)
        {
            Checks::Tab
        } else {
            Checks::Disabled
        },
        scope: AccessScope::Registered(request.agent.clone(), request.profile.clone()),
        cwd: request.cwd.clone(),
        permissions: Arc::clone(&request.permissions),
        registry,
        background: BackgroundFor::None,
    });
    let disconnected = CancellationToken::new();
    let opened = open(&lua, request, &access, disconnected.clone()).await;
    let (session, unload) = match opened {
        Ok(pair) => pair,
        Err(err) => {
            let error = match err.downcast_ref::<SessionError>() {
                Some(SessionError::ShutdownUnconfirmed) => SessionError::ShutdownUnconfirmed,
                _ => driver_error(err),
            };
            let _ = ready.send(Err(error));
            return;
        }
    };
    let connection = Connection {
        lua: &lua,
        session,
        access,
        unload,
        resume_id,
    };
    match connection.initialize(require_model) {
        Ok(info) => {
            driver.info.send_replace(info);
        }
        Err(err) => {
            let problem = driver_error(err);
            driver.close.cancel();
            let err = if close_session(&lua, connection.session).await {
                problem
            } else {
                SessionError::ShutdownUnconfirmed
            };
            let _ = ready.send(Err(err));
            return;
        }
    }
    if ready.send(Ok(())).is_ok() {
        connection.run(&mut driver, disconnected).await;
    }
    driver.close.cancel();
    if close_session(&lua, connection.session).await {
        let _ = driver.closed.send(());
    }
}

fn driver_error(error: Error) -> SessionError {
    SessionError::Driver(error.to_string())
}

struct Connection<'lua> {
    lua: &'lua Lua,
    session: Table,
    access: Arc<Access>,
    unload: CancellationToken,
    resume_id: Option<String>,
}

impl Connection<'_> {
    fn initialize(&self, require_model: bool) -> Result<SessionInfo> {
        self.access.check(self.lua)?;
        for name in ["close", "cancel", "prompt"] {
            self.session.get::<Function>(name)?;
        }
        let info = self.info()?;
        if require_model && !info.choices.contains_key("model") {
            return Err(Error::runtime(UNCONFIRMED_MODEL));
        }
        Ok(info)
    }

    fn info(&self) -> Result<SessionInfo> {
        let choices = match self.session.get::<Value>("options")? {
            Value::Nil => Choices::default(),
            options => self.lua.from_value(options)?,
        };
        if choices.get("model").is_some_and(|choice| {
            !valid_label(&choice.current)
                || choice.label.as_deref().is_some_and(|s| !valid_label(s))
        }) {
            return Err(Error::runtime(UNCONFIRMED_MODEL));
        }
        Ok(SessionInfo {
            unsent: self.session.opt_bool("unsent").unwrap_or(false),
            resume_hint: self.session.opt("resume_hint")?,
            can_fork: self.session.opt_bool("can_fork").unwrap_or(false),
            can_workflow: matches!(self.access.checks, Checks::Project(_))
                && self.session.opt_bool("can_workflow").unwrap_or(false),
            can_mcp: matches!(self.access.checks, Checks::Project(_))
                && self.session.opt_bool("can_mcp").unwrap_or(false),
            choices,
            review_tools: self.session.opt("review_tools")?.unwrap_or_default(),
            review_installation: self.session.opt("review_installation")?,
            remote_id: self.session.opt::<String>("remote_id")?,
        })
    }

    fn validate(&self, driver: &Driver, confirmed: Option<SessionInfo>) -> Result<()> {
        self.access.check(self.lua)?;
        let current = self.info()?;
        let mut expected = confirmed.unwrap_or_else(|| driver.info.borrow().clone());
        // The CLI can revoke fast mode after the SDK checks account eligibility.
        if current.fast() == Some(false)
            && expected.fast() == Some(true)
            && let Some(choice) = expected.choices.get_mut("fast")
        {
            choice.current = "off".into();
        }
        if (self.resume_id.is_some() && self.resume_id != current.remote_id) || current != expected
        {
            return Err(Error::runtime(SESSION_CHANGED));
        }
        if *driver.info.borrow() != current {
            driver.info.send_replace(current);
        }
        Ok(())
    }

    async fn run(&self, driver: &mut Driver, disconnected: CancellationToken) {
        loop {
            let prompt = tokio::select! {
                biased;
                _ = driver.close.cancelled() => break,
                _ = disconnected.cancelled() => {
                    // Enter can race an idle disconnect on the Lua thread.
                    driver.prompts.close();
                    while let Some(prompt) = driver.prompts.recv().await {
                        cancel_unsent(prompt);
                    }
                    break;
                }
                _ = self.unload.cancelled() => break,
                _ = self.access.revoked(self.lua) => break,
                Some(change) = driver.config.recv() => {
                    if let Err(err) = self.validate(driver, None) {
                        let _ = change.reply.send(Err(driver_error(err)));
                        break;
                    }
                    let mut expected = driver.info.borrow().clone();
                    let result = tokio::select! {
                        biased;
                        _ = driver.close.cancelled() => break,
                        _ = self.unload.cancelled() => break,
                        _ = self.access.revoked(self.lua) => break,
                        result = run_detached(self.lua, self.configure(&change, &expected, &driver.close)) => result,
                    };
                    let result = result.map(|choices| expected.choices = choices);
                    if let Err(err) = self.validate(driver, Some(expected)) {
                        let _ = change.reply.send(Err(driver_error(err)));
                        break;
                    }
                    let _ = change.reply.send(result.map_err(driver_error));
                    continue;
                }
                item = driver.prompts.recv() => item,
            };
            let Some(prompt) = prompt else {
                break;
            };
            if prompt.cancel.is_cancelled() {
                cancel_unsent(prompt);
                continue;
            }
            if let Err(err) = self.validate(driver, None) {
                let _ = prompt.result.send(Err(driver_error(err)));
                break;
            }
            let expired = CancellationToken::new();
            let result = run_detached(self.lua, self.prompt_once(&prompt, expired.clone())).await;
            expired.cancel();
            let result = result.and_then(|outcome| self.validate(driver, None).map(|()| outcome));
            if prompt.operation == Operation::Compact
                && result
                    .as_ref()
                    .is_ok_and(|out| out.status == Status::Completed)
                && let Some(parent) = &self.access.parent
            {
                parent.loaded.reset_to(&parent.startup);
            }
            let failed = result.is_err();
            let _ = prompt.result.send(result.map_err(|err| {
                if prompt.cancel.is_cancelled() {
                    SessionError::Cancelled
                } else {
                    driver_error(err)
                }
            }));
            if failed {
                break;
            }
        }
    }

    async fn configure(
        &self,
        change: &Configure,
        before: &SessionInfo,
        close: &CancellationToken,
    ) -> Result<Choices> {
        if !matches!(change.option.as_str(), "model" | "thinking" | "fast")
            || !before
                .choices
                .get(&change.option)
                .is_some_and(|c| c.values.contains(&change.value))
        {
            return Err(Error::runtime("option unavailable"));
        }
        let (confirmed, reason, disconnected) = self
            .session
            .get::<Function>("configure")?
            .call_async::<(Option<Table>, Option<String>, Option<bool>)>((
                self.session.clone(),
                change.option.as_str(),
                change.value.as_str(),
            ))
            .await?;
        let Some(confirmed) = confirmed else {
            if disconnected == Some(true) {
                close.cancel();
            }
            return Err(Error::runtime(
                reason.as_deref().unwrap_or("configuration failed"),
            ));
        };
        let choices: Choices = self.lua.from_value(Value::Table(confirmed))?;
        if choices
            .get(&change.option)
            .is_none_or(|c| c.current != change.value)
        {
            return Err(Error::runtime("agent did not confirm the requested value"));
        }
        if change.option != "model" && choices.get("model") != before.choices.get("model") {
            return Err(Error::runtime(SESSION_CHANGED));
        }
        Ok(choices)
    }

    async fn prompt_once(&self, prompt: &Prompt, expired: CancellationToken) -> Result<Outcome> {
        let (callback, args) = match &prompt.operation {
            Operation::Prompt => {
                let mut info = self.info()?;
                if (prompt.tools.workflow && !info.can_workflow)
                    || (prompt.tools.mcp.is_some() && !info.can_mcp)
                {
                    return Err(Error::runtime(UNAVAILABLE));
                }
                let model = info.choices.remove("model");
                let turn = turn_table(self.lua, prompt, &self.access, expired, model)?;
                (
                    self.session.get::<Function>("prompt")?,
                    self.lua
                        .pack_multi((self.session.clone(), turn, prompt.text.as_str()))?,
                )
            }
            Operation::SideQuestion => (
                self.session.get::<Function>("side_question")?,
                self.lua
                    .pack_multi((self.session.clone(), prompt.text.as_str()))?,
            ),
            Operation::Usage => {
                let Some(callback) = self.session.opt::<Function>("usage")? else {
                    return Ok(empty_outcome(Status::Completed));
                };
                (callback, self.lua.pack_multi(self.session.clone())?)
            }
            Operation::Compact => {
                let Some(callback) = self.session.opt::<Function>("compact")? else {
                    return Ok(empty_outcome(Status::Refused));
                };
                (
                    callback,
                    self.lua
                        .pack_multi((self.session.clone(), prompt.text.as_str()))?,
                )
            }
        };
        let mut call = callback.call_async::<(Option<Table>, Option<String>)>(args);
        let (answer, error) = tokio::select! {
            biased;
            _ = self.unload.cancelled() => return Err(Error::runtime(UNAVAILABLE)),
            err = self.access.revoked(self.lua) => return Err(err),
            result = &mut call => result?,
            _ = prompt.cancel.cancelled() => {
                timeout(CANCEL_GRACE, async {
                    self.session.get::<Function>("cancel")?.call_async::<bool>(self.session.clone()).await?;
                    call.await
                }).await.map_err(|_| Error::runtime("external cancellation timed out"))??
            }
        };
        let answer = answer
            .ok_or_else(|| Error::runtime(error.as_deref().unwrap_or("external prompt failed")))?;
        self.lua.from_value(Value::Table(answer))
    }
}

async fn close_session(lua: &Lua, session: Table) -> bool {
    let Ok(close) = session.get::<Function>("close") else {
        return false;
    };
    matches!(
        timeout(
            CLOSE_GRACE,
            run_detached(lua, close.call_async::<bool>(session))
        )
        .await,
        Ok(Ok(true))
    )
}

fn apply_callback(
    lua: &Lua,
    reviewer: Reviewer,
    approval: oneshot::Sender<Approval>,
    selection: Selection,
    expired: CancellationToken,
) -> Result<Function> {
    let permit = Mutex::new(Some((reviewer, approval, selection)));
    lua.create_async_function(move |_, args: Table| {
        let pending = permit.lock().unwrap_or_else(PoisonError::into_inner).take();
        let expired = expired.clone();
        async move {
            let (reviewer, send, selection) = pending.ok_or_else(|| Error::runtime(EXPIRED))?;
            let cwd = args.get::<PathBuf>("workdir")?;
            if expired.is_cancelled() || selection.checkout != cwd {
                return Err(Error::runtime(EXPIRED));
            }
            let plan = ImportPlan {
                agent: selection.agent,
                session: selection.session,
                checkout: cwd,
                revision: selection.revision,
                paths: selection.paths,
                command: args.get::<String>("command")?,
                timeout: Duration::from_secs(args.get::<u64>("timeout")?),
            };
            let result = tokio::select! {
                biased;
                _ = expired.cancelled() => Err(EXPIRED.to_string()),
                result = reviewer.apply(plan, send, selection.cancel) => result,
            };
            Ok(pair(result.map(|()| true)))
        }
    })
}

pub(crate) async fn review(lua: Lua, registry: Arc<ToolRegistry>, request: ReviewRequest) {
    let ReviewRequest {
        selection,
        inline,
        approval,
        done,
    } = request;
    let scope = TaskScope::new(&lua, TaskCell::new(selection.cancel.clone(), None, None));
    let result = run_scoped(&lua, scope, async {
        let (callback, grants, unload) =
            with_registration(&lua, &selection.agent, CODE, |entry| {
                let key = entry
                    .review
                    .as_ref()
                    .ok_or_else(|| Error::runtime(UNAVAILABLE))?;
                Ok((
                    lua.registry_value::<Function>(key)?,
                    entry.grants.clone(),
                    entry.unload.clone(),
                ))
            })?;
        if selection.permissions.cwd().as_path() != selection.checkout
            || tokio::fs::canonicalize(&selection.checkout).await? != selection.checkout
        {
            return Err(Error::runtime(UNAVAILABLE));
        }
        let opts = lua.create_table()?;
        opts.set("session_id", selection.session.to_string())?;
        if inline {
            if !selection.agent.inline_review || approval.is_some() || !selection.paths.is_empty() {
                return Err(Error::runtime(UNAVAILABLE));
            }
            opts.set("inline", true)?;
        }
        opts.set("id", selection.revision.clone())?;
        opts.set("project", selection.checkout.clone())?;
        opts.set("paths", lua.to_value(&selection.paths)?)?;
        let cancel = selection.cancel.clone();
        let expired = CancellationToken::new();
        if let Some(approval) = approval {
            let reviewer = Reviewer {
                grants,
                registry,
                permissions: Arc::clone(&selection.permissions),
            };
            opts.set(
                "apply",
                apply_callback(&lua, reviewer, approval, selection, expired.clone())?,
            )?;
        }
        let mut call =
            callback.call_async::<(Option<String>, Option<String>, Option<Vec<String>>)>(opts);
        let reply = tokio::select! {
            biased;
            _ = unload.cancelled() => Err(Error::runtime(UNAVAILABLE)),
            _ = cancel.cancelled() => timeout(CANCEL_GRACE, &mut call).await
                .unwrap_or_else(|_| Err(Error::runtime(EXPIRED))),
            reply = &mut call => reply,
        };
        expired.cancel();
        let (text, err, ready) = reply?;
        let text = text.ok_or_else(|| Error::runtime(err.as_deref().unwrap_or(UNAVAILABLE)))?;
        Ok(ReviewResult::new(text, ready.unwrap_or_default()))
    })
    .await;
    let _ = done.send(result.map_err(|err| err.to_string()));
}

#[cfg(test)]
mod tests {
    use super::{BASH_ARGV, MAX_COMMAND_BYTES, REVISION_HEX_LEN, SandboxCheck};
    use shell_words::split;
    use test_case::test_case;

    fn bash(script: &str, cwd: &str) -> SandboxCheck {
        SandboxCheck {
            argv: BASH_ARGV
                .into_iter()
                .chain([script])
                .map(str::to_owned)
                .collect(),
            cwd: cwd.to_owned(),
            revision: "a".repeat(REVISION_HEX_LEN),
        }
    }

    #[test_case("git status", "/project"; "simple")]
    #[test_case("printf '%s' \"$HOME\" | wc -l", "/project/it's here"; "quoted")]
    fn bash_approval_shows_the_exact_arguments(script: &str, cwd: &str) {
        let check = bash(script, cwd);
        assert!(check.target(false).is_none());
        let target = check.target(true).unwrap();
        let suffix = format!(" (offline, disposable snapshot {})", check.revision);
        let display = target.strip_suffix(&suffix).unwrap();
        let mut args = split(display).unwrap();
        assert_eq!(args.pop().as_deref(), Some(cwd));
        assert_eq!(args.pop().as_deref(), Some("in"));
        assert_eq!(args, check.argv);
    }

    #[test_case(" ", "/project"; "blank")]
    #[test_case("pwd\nid", "/project"; "second_line")]
    #[test_case("pwd\u{202e}", "/project"; "bidi_control")]
    #[test_case("pwd", "/project/../tmp"; "parent")]
    #[test_case("pwd", "src"; "relative")]
    #[test_case("pwd", "/project/\x1b[0m"; "escape")]
    fn rejects_ambiguous_bash_approval(script: &str, cwd: &str) {
        assert!(bash(script, cwd).target(true).is_none());
    }

    #[test]
    fn rejects_extra_bash_arguments_and_long_displays() {
        let mut check = bash("pwd", "/project");
        check.argv.push("other".to_owned());
        assert!(check.target(true).is_none());
        assert!(
            bash(&"x".repeat(MAX_COMMAND_BYTES), "/project")
                .target(true)
                .is_none()
        );
    }
}
