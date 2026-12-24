use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::{StreamExt, channel::mpsc};
use maki_agent::agent::{LoadedInstructions, tool_dispatch};
use maki_agent::external::{Descriptor, Open, READ, RESEARCH, Research};
use maki_agent::permissions::{PermissionAnswer, TaggedAnswer};
use maki_agent::tools::{
    CallOrigin, Deadline, FileAccess, TASK_TOOL_NAME, ToolAudience, ToolContext, ToolFilter,
    execution_ctx, local_tool,
};
use maki_agent::{AgentEvent, AgentMode, CancelToken, EventSender};
use maki_config::{ToolKey, ToolOutputLines};
use maki_storage::id::MakiId;
use mlua::{Lua, LuaSerdeExt, Result as LuaResult, Table};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, mpsc::unbounded_channel, oneshot};
use tokio::time::{sleep, timeout};

use super::{
    ACCESS_INTERVAL, ALLOW_ONCE, Access, AccessScope, CANCELLED, TurnPermissions, with_registration,
};
use crate::api::util::pair::{Pair, pair};

const MAX_PROMPT: usize = 512;
const MAX_ANSWER: usize = 8192;
const MAX_REQUESTS: usize = 4;
const LIMIT: Duration = Duration::from_secs(180);
const STOP_GRACE: Duration = Duration::from_secs(1);
const RUN_ID: u64 = 0;
const UNAVAILABLE: &str = "Read-only research is unavailable. Do not retry.";
const INVALID_PROMPT: &str = "Use one nonempty research question on one line, up to 512 bytes.";
const QUOTA: &str = "Four research requests have already been sent this turn.";
const RESEARCH_CANCELLED: &str = "Research request cancelled.";
const DECLINED: &str = "Research request declined. Do not retry.";
const FAILED: &str = "Research did not finish. Do not retry.";

pub(super) struct Parent {
    pub(super) session: MakiId,
    pub(super) tool_output_lines: ToolOutputLines,
    instructions: Arc<str>,
    pub(super) loaded: LoadedInstructions,
    pub(super) startup: HashSet<PathBuf>,
    pub(super) instruction_files: Arc<Vec<String>>,
}

impl Parent {
    pub(super) fn new(request: &Open) -> Self {
        Self {
            session: request.session,
            tool_output_lines: request.tool_output_lines,
            instructions: request.instructions.text.as_str().into(),
            startup: request.instructions.loaded.snapshot(),
            loaded: request.instructions.loaded.clone(),
            instruction_files: Arc::clone(&request.instructions.files),
        }
    }
}

pub(super) struct Target<'a> {
    parent: &'a Parent,
    agent: &'a Descriptor,
    tool: &'a str,
    scope: &'a str,
}

impl Access {
    pub(super) fn research_target(&self, lua: &Lua) -> Option<Target<'_>> {
        let parent = self.parent.as_ref()?;
        let AccessScope::Registered(agent, _) = &self.scope else {
            return None;
        };
        let tool = agent.task_tool.as_deref()?;
        let scope = agent.profile_scopes.get(READ)?;
        if !agent.selectable
            || !self.builtin(TASK_TOOL_NAME)
            || self.registry.get(tool)?.source.plugin.as_ref() != agent.plugin
            || self.permissions.cwd().as_ref() != &self.cwd
            || !self.permissions.allows_external_research(&self.registry)
            || !with_registration(lua, agent, READ, |entry| {
                Ok(entry.task_args.get("profile").is_some_and(|p| p == READ))
            })
            .ok()?
        {
            return None;
        }
        self.check(lua).ok()?;
        agent.check_profile_scope(&self.permissions, READ).ok()?;
        Some(Target {
            parent,
            agent,
            tool,
            scope,
        })
    }
}

#[derive(Serialize)]
struct Answer {
    text: String,
    tokens: Option<u64>,
}

pub(super) fn install(
    lua: &Lua,
    turn: &Table,
    permissions: &Arc<TurnPermissions>,
) -> LuaResult<()> {
    let permissions = Arc::clone(permissions);
    turn.set(
        "research",
        lua.create_async_function(move |lua, (_, id, prompt): (Table, String, String)| {
            let permissions = Arc::clone(&permissions);
            async move {
                let result = if permissions.claim(&id).is_some() {
                    permissions.research(&lua, id, prompt).await
                } else {
                    Err(UNAVAILABLE)
                };
                let (answer, err): Pair<Answer> = pair(result);
                Ok((answer.map(|value| lua.to_value(&value)).transpose()?, err))
            }
        })?,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    prompt: String,
    subagent_type: Option<String>,
    #[serde(rename = "description")]
    _description: Option<String>,
}

impl TurnPermissions {
    pub(super) fn workflow<'a>(
        &'a self,
        lua: &'a Lua,
        ctx: &mut ToolContext,
        id: &'a str,
    ) -> impl Future<Output = ()> + use<'a> {
        let (tasks, queue) = mpsc::unbounded();
        let task = local_tool(
            ToolAudience::MAIN | ToolAudience::WORKFLOW,
            move |input, _| {
                let tasks = tasks.clone();
                Box::pin(async move {
                    let task: Task = serde_json::from_value(input).map_err(|_| UNAVAILABLE)?;
                    if task
                        .subagent_type
                        .as_deref()
                        .is_some_and(|kind| kind != RESEARCH)
                    {
                        return Err(UNAVAILABLE.to_owned());
                    }
                    let (reply, result) = oneshot::channel();
                    tasks
                        .unbounded_send((task.prompt, reply))
                        .map_err(|_| FAILED)?;
                    result.await.map_err(|_| FAILED)?
                })
            },
        );
        ctx.workflow = true;
        Arc::make_mut(&mut ctx.local_tools).insert(TASK_TOOL_NAME.to_owned(), task);
        queue.for_each_concurrent(MAX_REQUESTS, move |(prompt, mut reply)| async move {
            tokio::select! {
                biased;
                _ = reply.closed() => {}
                answer = self.research(lua, id.to_owned(), prompt) => {
                    let _ = reply.send(answer.map(|a| a.text).map_err(str::to_owned));
                }
            }
        })
    }

    async fn research(
        &self,
        lua: &Lua,
        id: String,
        prompt: String,
    ) -> Result<Answer, &'static str> {
        let model = self.research_model.as_ref().ok_or(UNAVAILABLE)?;
        if prompt.trim().is_empty()
            || prompt.len() > MAX_PROMPT
            || prompt.contains(char::is_control)
        {
            return Err(INVALID_PROMPT);
        }
        let access = &self.access;
        let agent = access.research_target(lua).ok_or(UNAVAILABLE)?.agent;
        let label = agent.model_alias.as_deref().unwrap_or(&agent.name);
        let version = model.label.as_ref().unwrap_or(&model.current);
        let target =
            format!("{label} ({version}) · read-only checkout, excludes private edits · {prompt}");
        self.research_requests
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_REQUESTS).then_some(count + 1)
            })
            .map_err(|_| QUOTA)?;
        let decision = self.approve(lua, id, RESEARCH.into(), target, false).await;
        if decision != ALLOW_ONCE {
            self.research_requests.fetch_sub(1, Ordering::Relaxed);
            return Err(if decision == CANCELLED {
                RESEARCH_CANCELLED
            } else {
                DECLINED
            });
        }
        let Target {
            parent,
            agent,
            tool,
            scope,
        } = access.research_target(lua).ok_or(UNAVAILABLE)?;
        let (events, mut rx) = unbounded_channel();
        let (reply, answers) = unbounded_channel();
        let (stop, cancel) = CancelToken::new();
        let mut ctx = execution_ctx(
            &AgentMode::Build,
            &EventSender::new(events, RUN_ID),
            cancel,
            Arc::clone(&access.permissions),
            FileAccess::fresh(),
            Some(Arc::new(Mutex::new(answers))),
            Arc::clone(&access.registry),
        );
        ctx.session_id = Some(parent.session.into());
        ctx.deadline = Deadline::after(LIMIT);
        ctx.tool_filter = Arc::new(ToolFilter::Only(vec![TASK_TOOL_NAME.into(), tool.into()]));
        ctx.external_research = Some(Arc::new(Research {
            agent: agent.clone(),
            model: model.current.clone(),
            instructions: Arc::clone(&parent.instructions),
        }));
        let input = json!({"description": "Read-only research", "subagent_type": RESEARCH, "prompt": prompt});
        let call = tool_dispatch::run(
            MakiId::generate().to_string(),
            TASK_TOOL_NAME,
            &input,
            &ctx,
            CallOrigin::Reviewed,
        );
        tokio::pin!(call);
        let mut answered = false;
        let revoked = async {
            loop {
                sleep(ACCESS_INTERVAL).await;
                if access.research_target(lua).is_none() {
                    break;
                }
            }
        };
        tokio::pin!(revoked);
        let deadline = sleep(LIMIT);
        tokio::pin!(deadline);
        let done = loop {
            tokio::select! {
                biased;
                _ = self.expired.cancelled() => break None,
                _ = self.cancel.cancelled() => break None,
                _ = &mut revoked => break None,
                _ = &mut deadline => break None,
                done = &mut call => break Some(done),
                Some(event) = rx.recv() => {
                    if let AgentEvent::PermissionRequest { id, tool: name, scopes, reason } = event.event {
                        if answered || name != ToolKey::native(tool) || scopes != [scope]
                            || reason.is_some() || access.research_target(lua).is_none() {
                            break None;
                        }
                        answered = true;
                        let answer = TaggedAnswer::new(&id, PermissionAnswer::AllowOnce).encode();
                        reply.send(answer).map_err(|_| FAILED)?;
                    }
                }
            }
        };
        let Some(done) = done else {
            stop.cancel();
            let _ = timeout(STOP_GRACE, call).await;
            return Err(FAILED);
        };
        if done.is_error || done.backgrounded || access.research_target(lua).is_none() {
            return Err(FAILED);
        }
        let tokens = done
            .output
            .state()
            .and_then(|state| state.get("tokens")?.as_u64());
        let mut text = done.output.as_text();
        if text.len() > MAX_ANSWER {
            const CLIPPED: &str = " … [truncated]";
            text.truncate(text.floor_char_boundary(MAX_ANSWER - CLIPPED.len()));
            text.push_str(CLIPPED);
        }
        Ok(Answer { text, tokens })
    }
}
