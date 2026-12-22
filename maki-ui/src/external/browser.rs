mod input;

use std::path::Path;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::{bail, eyre};
use maki_agent::permissions::PermissionManager;
use maki_lua::session_snapshot::STATUS_IDLE;
use maki_lua::{ModelRequest, SessionRequest, UiAction, UiReply};
use maki_providers::model::EXTERNAL_PREFIX;
use maki_providers::provider::startup_model_specs;
use maki_storage::id::MakiId;
use maki_storage::sessions::SessionClaim;
use serde_json::json;

use super::{
    App, Command, ConnectionState, HISTORY_ONLY, Launch, MODEL_CANCELLED, Project, Startup, Tabs,
    session_owner, shutdown_unconfirmed,
};
use crate::OpenSession;
use crate::app::AppServices;
use crate::event_loop::{DELETE_FOCUSED_ERR, MODEL_PENDING_ERR};

impl Tabs {
    pub(crate) async fn run_local(&mut self, command: &Command) -> Result<bool> {
        match command {
            Command::Close => self.close_focused().await?,
            Command::ChangeDirectory(path) if self.focus.is_none() => {
                self.disconnect().await?;
                self.focused_app().change_directory(path)?;
            }
            Command::Focus(id) => {
                if !self.focus_live(*id) {
                    bail!("Session is no longer open");
                }
            }
            Command::Number(number) => {
                let id = number
                    .checked_sub(1)
                    .and_then(|i| self.external_tabs().nth(i))
                    .ok_or_else(|| eyre!("No such external tab"))?
                    .state
                    .session
                    .id;
                self.focus_live(id);
            }
            Command::Native => self.focus_native(),
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(crate) fn new_reply(&self, result: Result<()>) -> UiReply {
        result.map_err(|err| err.to_string())?;
        self.current_id()
            .map(|id| json!(id))
            .ok_or_else(|| "No focused session".into())
    }

    pub(crate) async fn release_for_delete(
        &mut self,
        id: MakiId,
    ) -> Result<Option<SessionClaim>, String> {
        let Some(index) = self.position(id) else {
            return Ok(None);
        };
        if self.focus == Some(index) {
            return Err(DELETE_FOCUSED_ERR.into());
        }
        let tab = self.entries[index].app();
        if tab.status() != STATUS_IDLE
            || !tab.queue.is_empty()
            || !tab.input_box.is_empty()
            || tab
                .state
                .session
                .meta
                .external
                .as_ref()
                .is_some_and(|meta| !meta.artifacts.is_empty())
        {
            return Err(
                "Finish pending work, drafts and reviews before deleting this session".into(),
            );
        }
        let claim = tab.state.claim.clone();
        self.close_at(index).await.map_err(|err| err.to_string())?;
        Ok(Some(claim))
    }

    pub(crate) fn route_action(&mut self, action: UiAction) -> Option<UiAction> {
        match action {
            UiAction::Model {
                req: ModelRequest::Get,
                reply_tx,
            } if self.focus.is_some() => {
                let _ = reply_tx.send(
                    self.model_state()
                        .ok_or_else(|| "No external model selected".into()),
                );
            }
            UiAction::Model {
                req:
                    ModelRequest::Set {
                        spec: Some(spec),
                        thinking,
                        fast,
                        context_window,
                    },
                reply_tx,
            } if spec.starts_with(EXTERNAL_PREFIX) || self.focused() => {
                if thinking.is_some() || fast.is_some() || context_window.is_some() {
                    let _ = reply_tx.send(Err(
                        "External model switches do not support thinking, fast or context window overrides".into(),
                    ));
                } else if self.command_pending() || self.overlay_open() {
                    let _ = reply_tx.send(Err(MODEL_PENDING_ERR.into()));
                } else {
                    self.request(Command::Model {
                        spec,
                        reply: Some(reply_tx),
                    });
                }
            }
            UiAction::Model {
                req:
                    ModelRequest::Set {
                        spec: None,
                        thinking: Some(value),
                        fast: None,
                        context_window: None,
                    },
                reply_tx,
            } if self.focus.is_some() => {
                if self.command_pending() || self.overlay_open() {
                    let _ = reply_tx.send(Err(MODEL_PENDING_ERR.into()));
                } else if !self.focused_app().cli_thinking_levels().contains(&value) {
                    let _ = reply_tx.send(Err("Thinking level unavailable for this model".into()));
                } else {
                    self.request(Command::Configure {
                        id: "thinking",
                        value,
                        reply: Some(reply_tx),
                    });
                }
            }
            UiAction::Model {
                req: ModelRequest::Set { .. },
                reply_tx,
            } if self.focused() => {
                let _ = reply_tx.send(Err(
                    "Return to a native tab before changing native settings".into(),
                ));
            }
            UiAction::Task { reply_tx, .. } if self.focused() => {
                let _ = reply_tx.send(Err(
                    "Native tasks are unavailable in external sessions".into()
                ));
            }
            other => return Some(other),
        }
        None
    }

    pub(crate) async fn open_saved(
        &mut self,
        open: OpenSession,
        project: &Project<'_>,
        ui: &mut Startup<'_>,
    ) -> Result<()> {
        if open.claim.is_locked()
            && project
                .permissions
                .project_still_trusted(Path::new(&open.session.cwd))
            && let Some(agent) = session_owner(&open, &project.agents, project.policy)
            && let Some(meta) = &open.session.meta.external
        {
            let profile = meta.identity.profile.clone();
            let tab = project
                .open_interactive(open, &agent.name, &profile, Launch::Interactive, ui)
                .await
                .inspect_err(|err| self.shutdown_failed |= shutdown_unconfirmed(err))?
                .ok_or_else(|| eyre!(MODEL_CANCELLED))?;
            self.push_external(tab);
        } else {
            self.open_history(open, project.services, &project.permissions);
        }
        Ok(())
    }

    pub(super) fn open_history(
        &mut self,
        open: OpenSession,
        services: &AppServices,
        permissions: &PermissionManager,
    ) {
        self.push_external(App::for_cli(
            open,
            services,
            Arc::new(permissions.fork()),
            None,
            ConnectionState::History,
            HISTORY_ONLY.into(),
        ));
    }

    pub(super) fn direct_action(&mut self, action: UiAction, project: &Project<'_>) {
        match action {
            UiAction::Model {
                req: ModelRequest::Available,
                reply_tx,
            } => {
                let mut specs = startup_model_specs(&project.services.storage, project.policy);
                specs.extend(
                    project
                        .agents
                        .iter()
                        .filter_map(|agent| agent.public_model(project.policy)),
                );
                let _ = reply_tx.send(Ok(json!(specs)));
            }
            UiAction::Session { req, reply_tx } => {
                let reply = match req {
                    SessionRequest::New { .. } => {
                        Err("Use /model to open a new conversation".into())
                    }
                    _ => Err("Action unavailable in an external session".into()),
                };
                let _ = reply_tx.send(reply);
            }
            _ => {}
        }
    }
}
