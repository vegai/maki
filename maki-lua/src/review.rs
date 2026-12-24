use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use maki_agent::agent::tool_dispatch;
use maki_agent::external::{CODE, Descriptor};
use maki_agent::permissions::{PermissionAnswer, PermissionManager, TaggedAnswer};
use maki_agent::tools::{
    BASH_TOOL_NAME, CallOrigin, Deadline, FileAccess, ToolFilter, ToolRegistry, execution_ctx,
};
use maki_agent::{AgentMode, CancelToken, EventSender, invalidate_for};
use maki_config::Permission;
use maki_storage::id::MakiId;
use serde_json::json;
use tokio::sync::{Mutex, mpsc::unbounded_channel, oneshot};

use crate::PluginPermissions;
use tokio::task::spawn_blocking;

const UNAVAILABLE: &str = "the selected import is no longer available";
const DECLINED: &str = "import declined or unattended";
const RUN_ID: u64 = 0;
const MAX_READY_FILES: usize = 256;
const MAX_PATH_BYTES: usize = 4096;

pub struct ImportPlan {
    pub session: MakiId,
    pub agent: Descriptor,
    pub checkout: PathBuf,
    pub revision: String,
    pub paths: Vec<PathBuf>,
    pub command: String,
    pub timeout: Duration,
}

pub struct Approval {
    pub plan: Arc<ImportPlan>,
    pub answer: oneshot::Sender<bool>,
}

pub struct Selection {
    pub agent: Descriptor,
    pub session: MakiId,
    pub revision: String,
    pub paths: Vec<PathBuf>,
    pub checkout: PathBuf,
    pub permissions: Arc<PermissionManager>,
    pub cancel: CancelToken,
}

pub struct ReviewRequest {
    pub selection: Selection,
    pub inline: bool,
    pub approval: Option<oneshot::Sender<Approval>>,
    pub done: oneshot::Sender<Result<ReviewResult, String>>,
}

#[derive(Debug)]
pub struct ReviewResult {
    pub text: String,
    pub ready: Vec<String>,
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

pub(crate) fn valid_selection(paths: &[String]) -> bool {
    let mut seen = HashSet::new();
    !paths.is_empty()
        && paths.len() <= MAX_READY_FILES
        && paths.iter().all(|path| {
            path.len() <= MAX_PATH_BYTES
                && !path.chars().any(char::is_control)
                && relative(Path::new(path))
                && seen.insert(Path::new(path))
        })
}

impl ReviewResult {
    pub(crate) fn new(text: String, mut ready: Vec<String>) -> Self {
        if text.trim().is_empty() || !valid_selection(&ready) {
            ready.clear();
        }
        Self { text, ready }
    }
}

pub(crate) struct Reviewer {
    pub registry: Arc<ToolRegistry>,
    pub permissions: Arc<PermissionManager>,
    pub grants: PluginPermissions,
}

impl Reviewer {
    async fn validate(&self, plan: &ImportPlan) -> Result<(), String> {
        let permissions = Arc::clone(&self.permissions);
        let checkout = plan.checkout.clone();
        let trusted = spawn_blocking(move || permissions.project_still_trusted(&checkout))
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.permissions
            .check_external_tools(true, &self.registry)?;
        plan.agent.check_profile_scope(&self.permissions, CODE)?;
        if !self.grants.is_allowed(Permission::Run)
            || !self.grants.is_allowed(Permission::FsWrite)
            || plan.agent.plugin.is_empty()
            || plan.revision.is_empty()
            || !plan.revision.bytes().all(|c| c.is_ascii_alphanumeric())
            || plan.command.is_empty()
            || Instant::now().checked_add(plan.timeout).is_none()
            || plan.timeout.as_secs() == 0
            || plan.paths.is_empty()
            || !plan.paths.iter().all(|path| relative(path))
            || !trusted
            || self
                .registry
                .get(BASH_TOOL_NAME)
                .is_none_or(|entry| entry.source.plugin.as_ref() != BASH_TOOL_NAME)
        {
            return Err(UNAVAILABLE.into());
        }
        Ok(())
    }

    pub async fn apply(
        &self,
        plan: ImportPlan,
        ask: oneshot::Sender<Approval>,
        cancel: CancelToken,
    ) -> Result<(), String> {
        self.validate(&plan).await?;
        let plan = Arc::new(plan);
        let (answer, decision) = oneshot::channel();
        ask.send(Approval {
            plan: Arc::clone(&plan),
            answer,
        })
        .map_err(|_| DECLINED)?;
        if !cancel.race(decision).await?.unwrap_or(false) {
            return Err(DECLINED.into());
        }
        self.validate(&plan).await?;
        if cancel.is_cancelled() {
            return Err(DECLINED.into());
        }
        let id = MakiId::generate().to_string();
        let (events, _rx) = unbounded_channel();
        let (response, answers) = unbounded_channel();
        response
            .send(TaggedAnswer::new(&id, PermissionAnswer::AllowOnce).encode())
            .map_err(|_| DECLINED)?;
        drop(response);
        let mut ctx = execution_ctx(
            &AgentMode::Build,
            &EventSender::new(events, RUN_ID),
            cancel,
            Arc::clone(&self.permissions),
            FileAccess::fresh(),
            Some(Arc::new(Mutex::new(answers))),
            Arc::clone(&self.registry),
        );
        ctx.session_id = Some(plan.session.into());
        ctx.tool_filter = Arc::new(ToolFilter::Only(vec![BASH_TOOL_NAME.into()]));
        ctx.deadline = Deadline::after(plan.timeout);
        let input = json!({"command":plan.command,"workdir":plan.checkout,"timeout":plan.timeout.as_secs()});
        let done = tool_dispatch::run(id, BASH_TOOL_NAME, &input, &ctx, CallOrigin::Reviewed).await;
        // An import can write some selected paths before a later one fails.
        for path in &plan.paths {
            invalidate_for(&plan.checkout.join(path));
        }
        if done.is_error {
            return Err(done.output.as_text());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::time::Duration;

    use maki_agent::permissions::PermissionManager;
    use maki_agent::tools::ToolRegistry;
    use maki_agent::{CancelToken, file_index};
    use maki_config::project::{self, TrustMode};
    use maki_config::{Effect, PermissionRule, PermissionsConfig, ToolKey};
    use maki_storage::StateDir;
    use maki_storage::id::MakiId;
    use tempfile::tempdir;
    use test_case::test_case;
    use tokio::sync::oneshot;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use super::{ImportPlan, ReviewResult, Reviewer};
    use crate::{PluginHost, PluginPermissions};

    const WALK_TIMEOUT: Duration = Duration::from_secs(5);
    const TARGET: &str = "selected";
    const COMMAND: &str = "printf approved > selected";
    const PARTIAL: &str = "printf approved > selected; exit 1";
    const FIXTURE: &str = r#"maki.agent.register({
        name="fixture", display_name="Test", profiles={"code"},
        task_tool="acp", profile_scopes={code="fixture:code"},
        open=function() end, review=function() end,
    })"#;

    #[test_case(&["a b", "dir/other"], true; "paths_are_not_split")]
    #[test_case(&["/etc/file"], false; "absolute")]
    #[test_case(&["a", "foo/../outside"], false; "no_partial_selection")]
    #[test_case(&[""], false; "empty")]
    #[test_case(&["a", "a"], false; "duplicate")]
    #[test_case(&["a\nb"], false; "control")]
    fn preview_selects_only_unambiguous_relative_paths(paths: &[&str], valid: bool) {
        let paths = paths.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let preview = ReviewResult::new(TARGET.into(), paths.clone());
        assert_eq!(preview.ready, if valid { paths } else { Vec::new() });
    }

    enum Change {
        None,
        Cancel,
        Revoke,
        DenyEdit,
        DenyProfile,
    }

    #[test_case(COMMAND, true, false, Change::None; "approve")]
    #[test_case(PARTIAL, true, false, Change::None; "partial_failure")]
    #[test_case(COMMAND, false, false, Change::None; "decline")]
    #[test_case(COMMAND, true, true, Change::None; "explicit_deny")]
    #[test_case(COMMAND, true, false, Change::Cancel; "stale_approval")]
    #[test_case(COMMAND, true, false, Change::Revoke; "revoked_trust")]
    #[test_case(COMMAND, true, false, Change::DenyEdit; "revoked_edit")]
    #[test_case(COMMAND, true, false, Change::DenyProfile; "revoked_profile")]
    #[tokio::test]
    async fn review_dispatch(command: &str, allow: bool, deny: bool, change: Change) {
        let project = tempdir().unwrap();
        let checkout = project.path().canonicalize().unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let host = PluginHost::with_all_builtins(Arc::clone(&registry)).unwrap();
        host.load_source("fixture", FIXTURE).unwrap();
        let agent = host
            .event_handle()
            .external_agents()
            .await
            .unwrap()
            .pop()
            .unwrap();
        let mut policy = PermissionsConfig::default();
        if deny {
            policy.rules.push(PermissionRule {
                tool: ToolKey::native("bash"),
                scope: None,
                effect: Effect::Deny,
            });
        }
        let state = tempdir().unwrap();
        let storage = StateDir::from_path(state.path().to_owned());
        let initial = project::resolve(&storage, &checkout, TrustMode::Consult);
        let question = initial.state.grantable().unwrap();
        project::grant(&storage, question).unwrap();
        let reviewer = Reviewer {
            registry,
            permissions: Arc::new(PermissionManager::new(
                policy,
                checkout.clone(),
                project::resolve(&storage, &checkout, TrustMode::Consult).project_config,
                host.plugin_rules(),
            )),
            grants: PluginPermissions::from_approved(["run", "fs_write"]),
        };
        let plan = ImportPlan {
            session: MakiId::generate(),
            agent,
            checkout: checkout.clone(),
            revision: "Rev1".into(),
            paths: vec![TARGET.into()],
            command: command.into(),
            timeout: Duration::from_secs(10),
        };
        let index = file_index(&checkout);
        timeout(WALK_TIMEOUT, async {
            while !index.corpus().complete {
                index.refresh();
                yield_now().await;
            }
        })
        .await
        .unwrap();
        let (send, recv) = oneshot::channel();
        let (trigger, cancel) = CancelToken::new();
        let (result, ()) = tokio::join!(reviewer.apply(plan, send, cancel), async {
            let approval = recv.await.unwrap();
            assert_eq!(approval.plan.command, command);
            assert!(!checkout.join(TARGET).exists());
            match change {
                Change::None => {}
                Change::Cancel => {
                    trigger.handle().fire();
                }
                Change::Revoke => project::deny(&storage, question).unwrap(),
                Change::DenyEdit => reviewer.permissions.add_session_rule(PermissionRule {
                    tool: ToolKey::native("edit"),
                    scope: Some(TARGET.into()),
                    effect: Effect::Deny,
                }),
                Change::DenyProfile => reviewer.permissions.add_session_rule(PermissionRule {
                    tool: ToolKey::native("acp"),
                    scope: Some("fixture:code".into()),
                    effect: Effect::Deny,
                }),
            }
            approval.answer.send(allow).unwrap();
        });
        let written = allow && !deny && matches!(change, Change::None);
        assert_eq!(result.is_ok(), written && command != PARTIAL, "{result:?}");
        if written {
            index.expire();
            timeout(WALK_TIMEOUT, async {
                while !index.corpus().iter().any(|path| path == TARGET) {
                    index.refresh();
                    yield_now().await;
                }
            })
            .await
            .expect("approved import must refresh the file picker");
        }
        assert_eq!(
            fs::read_to_string(checkout.join(TARGET)).ok().as_deref(),
            written.then_some("approved")
        );
    }
}
