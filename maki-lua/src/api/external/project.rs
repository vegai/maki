use std::sync::Arc;
use std::time::Duration;

use futures::{FutureExt, future::OptionFuture};
use maki_agent::agent::tool_dispatch;
use maki_agent::external::{CODE, Event};
use maki_agent::tools::{
    BASH_TOOL_NAME, CODE_EXECUTION_TOOL_NAME, CallOrigin, DescriptionContext, EDIT_TOOL_NAME,
    GLOB_TOOL_NAME, GREP_TOOL_NAME, READ_TOOL_NAME, ToolAudience, ToolFilter, ToolOutputMode,
    WRITE_TOOL_NAME, execution_ctx,
};
use maki_agent::{AgentEvent, AgentMode, CancelToken, EventSender};
use maki_config::Permission;
use mlua::{Error, Lua, Result, Table, Value};
use serde_json::Value as JsonValue;
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;

use super::{
    Access, AccessScope, Checks, LaunchRestrictions, TurnPermissions, UNAVAILABLE,
    with_registration,
};
use crate::api::util::convert::{json_to_lua, lua_to_json};
use crate::api::util::pair::{Pair, err_pair};

const READ_TOOLS: &[&str] = &[
    "list",
    READ_TOOL_NAME,
    "index",
    GLOB_TOOL_NAME,
    GREP_TOOL_NAME,
];
const BUILD_TOOLS: &[&str] = &[
    CODE_EXECUTION_TOOL_NAME,
    WRITE_TOOL_NAME,
    EDIT_TOOL_NAME,
    BASH_TOOL_NAME,
];
const RUN_ID: u64 = 0;
const STOP_GRACE: Duration = Duration::from_secs(2);

pub(super) struct Answers {
    respond: UnboundedSender<String>,
    pub(super) pending: Arc<Mutex<UnboundedReceiver<String>>>,
}

impl Answers {
    pub(super) fn new() -> Self {
        let (respond, answers) = unbounded_channel();
        Self {
            respond,
            pending: Arc::new(Mutex::new(answers)),
        }
    }
}

impl Access {
    fn project_access(&self, lua: &Lua) -> Result<()> {
        let AccessScope::Registered(agent, profile) = &self.scope else {
            return Err(Error::runtime(UNAVAILABLE));
        };
        if !matches!(self.checks, Checks::Project(_))
            || profile != CODE
            || self.parent.is_none()
            || self.permissions.cwd().as_ref() != &self.cwd
        {
            return Err(Error::runtime(UNAVAILABLE));
        }
        self.check(lua)?;
        with_registration(lua, agent, profile, |entry| {
            if [Permission::FsRead, Permission::FsWrite, Permission::Run]
                .iter()
                .all(|p| entry.grants.is_allowed(*p))
                && !entry.unload.is_cancelled()
            {
                Ok(())
            } else {
                Err(Error::runtime(UNAVAILABLE))
            }
        })
    }

    fn project_filter(&self, tool: &str) -> ToolFilter {
        let mut allowed = vec![tool.to_owned()];
        if tool == CODE_EXECUTION_TOOL_NAME {
            allowed.extend(
                READ_TOOLS
                    .iter()
                    .filter(|name| self.builtin(name))
                    .map(|&name| name.to_owned()),
            );
        }
        ToolFilter::Only(allowed)
    }

    fn project_tool_enabled(&self, lua: &Lua, name: &str) -> bool {
        if name == CODE_EXECUTION_TOOL_NAME {
            return self.code_execution(lua);
        }
        (READ_TOOLS.contains(&name) || BUILD_TOOLS.contains(&name)) && self.builtin(name)
    }

    pub(super) fn project_tools(&self, lua: &Lua) -> Result<Table> {
        self.project_access(lua)?;
        let tools = lua.create_table()?;
        let description = DescriptionContext {
            filter: &self.project_filter(CODE_EXECUTION_TOOL_NAME),
            audience: ToolAudience::MAIN,
            workflow: false,
            mcp: false,
        };
        for &name in READ_TOOLS.iter().chain(BUILD_TOOLS) {
            if self.project_tool_enabled(lua, name)
                && let Some(entry) = self.registry.get(name)
                && let Some(schema) = entry.tool.offered_schema(false)
            {
                let spec = lua.create_table()?;
                spec.set("name", name)?;
                spec.set("description", entry.tool.description(&description).as_ref())?;
                spec.set("inputSchema", json_to_lua(lua, &schema)?)?;
                tools.set(name, spec)?;
            }
        }
        Ok(tools)
    }
}

pub(super) fn install(lua: &Lua, turn: &Table, permissions: &Arc<TurnPermissions>) -> Result<()> {
    let owner = Arc::clone(permissions);
    turn.set(
        "project_tool",
        lua.create_async_function(
            move |lua, (_, id, name, args, limit): (Table, String, String, Table, Option<usize>)| {
                let owner = Arc::clone(&owner);
                async move {
                    let input = lua_to_json(&lua, &Value::Table(args))?;
                    Ok(owner.project_tool(&lua, id, name, input, limit).await)
                }
            },
        )?,
    )
}

impl TurnPermissions {
    async fn project_tool(
        &self,
        lua: &Lua,
        id: String,
        name: String,
        input: JsonValue,
        limit: Option<usize>,
    ) -> Pair<String> {
        let access = &self.access;
        let (Some(parent), Checks::Project(files), Some(prompts)) =
            (&access.parent, &access.checks, &self.project)
        else {
            return err_pair(UNAVAILABLE);
        };
        if self.cancelled()
            || !access.project_tool_enabled(lua, &name)
            || access.project_access(lua).is_err()
        {
            return err_pair(UNAVAILABLE);
        }
        let Some(key) = self.claim(&id) else {
            return err_pair(UNAVAILABLE);
        };
        let (events, mut rx) = unbounded_channel();
        let (stop, cancel) = CancelToken::new();
        let mut ctx = execution_ctx(
            &AgentMode::Build,
            &EventSender::new(events, RUN_ID),
            cancel,
            Arc::clone(&access.permissions),
            Arc::clone(files),
            Some(Arc::clone(&prompts.pending)),
            Arc::clone(&access.registry),
        );
        let key = key.to_string();
        ctx.session_id = Some(parent.session.into());
        ctx.loaded_instructions = parent.loaded.clone();
        ctx.instruction_files = Arc::clone(&parent.instruction_files);
        ctx.tool_use_id = Some(key.clone());
        ctx.tool_output_lines = parent.tool_output_lines;
        ctx.tool_filter = Arc::new(access.project_filter(&name));
        ctx.output_mode = limit
            .filter(|&bytes| bytes > 0)
            .map_or(ToolOutputMode::Compact, ToolOutputMode::Capped);
        let mut workflow = None;
        if name == CODE_EXECUTION_TOOL_NAME {
            ctx.mcp = self.features.mcp.clone();
            if self.features.workflow && self.research_model.is_some() {
                workflow = Some(self.workflow(lua, &mut ctx, &id));
            }
        }
        let workflow = OptionFuture::from(workflow).fuse();
        tokio::pin!(workflow);
        if let Some(config) = lua.app_data_ref::<LaunchRestrictions>() {
            ctx.config.rtk = !config.no_rtk;
            if let Some(check) = config.stale_read_check {
                ctx.config.stale_read_check = check;
            }
            ctx.config.max_output_lines =
                config.max_output_lines.resolve(ctx.config.max_output_lines);
            ctx.config.max_output_bytes =
                config.max_output_bytes.resolve(ctx.config.max_output_bytes);
        }
        if let ToolOutputMode::Capped(cap) = ctx.output_mode {
            ctx.config.max_output_bytes = ctx.config.max_output_bytes.min(cap);
        }
        let call = tool_dispatch::run(key.clone(), &name, &input, &ctx, CallOrigin::Model);
        tokio::pin!(call);
        let revoked = access.revoked(lua);
        tokio::pin!(revoked);
        let forward = async {
            while let Some(envelope) = rx.recv().await {
                let event = envelope.event;
                if let AgentEvent::PermissionRequest {
                    id,
                    tool,
                    scopes,
                    reason,
                } = event
                {
                    let (reply, mut answers) = unbounded_channel();
                    if self
                        .events
                        .send(Event::ToolPermission {
                            id,
                            tool,
                            scopes,
                            reason,
                            reply,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let Some(answer) = answers.recv().await else {
                        return;
                    };
                    if access.project_access(lua).is_err() || prompts.respond.send(answer).is_err()
                    {
                        return;
                    }
                    continue;
                }
                if !matches!(event, AgentEvent::Notice { .. }) && event.tool_row_id() != Some(&key)
                {
                    continue;
                }
                let terminal = matches!(event, AgentEvent::ToolDone(_));
                if self
                    .events
                    .send(Event::ProjectTool(Box::new(event)))
                    .await
                    .is_err()
                    || terminal
                {
                    return;
                }
            }
        };
        tokio::pin!(forward);
        let mut result = None;
        loop {
            tokio::select! {
                biased;
                _ = self.expired.cancelled() => break,
                _ = self.cancel.cancelled() => break,
                _ = &mut revoked => break,
                _ = &mut workflow => {},
                _ = &mut forward => {
                    if let Some(output) = result {
                        return output;
                    }
                    break;
                }
                done = &mut call, if result.is_none() => {
                    let output = done.output.as_text();
                    result = Some(if done.is_error { err_pair(output) } else { (Some(output), None) });
                    // A fast tool can finish with its start and render events still queued.
                    ctx.event_tx.try_send(AgentEvent::ToolDone(Box::new(done)));
                }
            }
        }
        if result.is_none() {
            stop.cancel();
            let _ = timeout(STOP_GRACE, call).await;
        }
        err_pair(UNAVAILABLE)
    }
}
