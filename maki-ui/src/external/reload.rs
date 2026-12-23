use std::path::Path;
use std::sync::Arc;

use color_eyre::Result;
use maki_agent::CancelToken;
use maki_agent::external::{Choice, Descriptor};
use maki_config::ModelPolicy;
use maki_providers::model::EXTERNAL_PREFIX;
use maki_storage::id::MakiId;

use super::{
    App, CODE, ConnectionState, HISTORY_ONLY, HISTORY_REVIEW, Launch, Project, Runtime, Tabs,
};
use crate::OpenSession;

pub fn session_owner<'a>(
    tab: &OpenSession,
    agents: &'a [Descriptor],
    policy: &ModelPolicy,
) -> Option<&'a Descriptor> {
    let session = &tab.session;
    let meta = session.meta.external.as_ref()?;
    if policy.is_restrictive() || meta.project != session.cwd || meta.status == "imported" {
        return None;
    }
    let owner = &meta.identity;
    agents.iter().find(|agent| {
        agent.name == owner.agent
            && agent.plugin == owner.plugin
            && agent.supports_profile(&owner.profile)
            && (!session.model.starts_with(EXTERNAL_PREFIX)
                || agent.matches_model(policy, &session.model))
    })
}

/// A tab opened as local history must never start a connection on reload.
#[derive(Default)]
pub struct Reopen {
    tabs: Vec<SavedTab>,
    focus: Option<MakiId>,
    previous: Option<MakiId>,
}

struct SavedTab {
    index: usize,
    open: OpenSession,
    draft: String,
    restore: Restore,
    partner: Option<(MakiId, usize)>,
}

enum Restore {
    Live(Option<Choice>),
    Review,
    History,
}

impl App {
    fn reload_draft(&self) -> Option<&str> {
        let (text, writers) = self.input_box.draft();
        // A new plugin host cannot vouch for the previous writers' grants.
        (writers.is_empty() && !self.input_box.has_images()).then_some(text)
    }
}

impl Tabs {
    pub(crate) fn blocks_reload(&self, removing_permission: bool) -> bool {
        self.external_tabs().any(|app| {
            !app.queue.is_empty()
                || app
                    .reload_draft()
                    .is_none_or(|text| removing_permission && !text.is_empty())
        })
    }
}

impl Reopen {
    pub(crate) fn capture(tabs: &Tabs) -> Self {
        let focus = tabs.current_id();
        let saved = tabs
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let app = entry.as_external()?;
                let cli = app.state.cli();
                Some(SavedTab {
                    index,
                    open: app.open_session(),
                    draft: app.reload_draft().unwrap_or_default().to_owned(),
                    restore: match &cli.connection {
                        ConnectionState::Blank(choice) => Restore::Live(choice.clone()),
                        ConnectionState::Connected(c) if !c.session.is_closed() => {
                            Restore::Live(app.cli_thinking_choice())
                        }
                        _ if cli.agent.is_some() && app.profile() == CODE => Restore::Review,
                        _ => Restore::History,
                    },
                    partner: cli
                        .alternate
                        .as_ref()
                        .and_then(|mode| Some((mode.session?, mode.seen))),
                })
            })
            .collect();
        Self {
            tabs: saved,
            focus,
            previous: tabs.previous,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub(crate) async fn restore(
        self,
        tabs: &mut Tabs,
        project: &Project<'_>,
        stop: &CancelToken,
    ) -> Result<()> {
        let last_native = tabs.last_native_tab().map(|rt| rt.id());
        let mut pairs = Vec::new();
        for SavedTab {
            index,
            open,
            draft,
            restore,
            partner,
        } in self.tabs
        {
            let mut app = project.restore_tab(open, restore, stop).await?;
            if !draft.is_empty() {
                app.input_box.set_input(&draft);
                app.input_box.buffer.move_to_end();
            }
            if let Some((partner, seen)) = partner {
                pairs.push((app.state.session.id, partner, seen));
            }
            tabs.entries
                .insert(index.min(tabs.entries.len()), Runtime::external(app));
        }
        tabs.last_native = last_native
            .and_then(|id| tabs.live_position(id))
            .unwrap_or_default();
        tabs.focus = self.focus.and_then(|id| tabs.position(id));
        tabs.previous = self.previous;
        for (id, partner, seen) in pairs {
            if let Some(i) = tabs.position(id)
                && let Some(j) = tabs.position(partner)
                && tabs.entries[j].app().state.cli().alternate.is_some()
                && let Some(mode) = &mut tabs.entries[i].app_mut().state.cli_mut().alternate
            {
                mode.pair(Some(partner));
                mode.seen = seen;
            }
        }
        Ok(())
    }
}

impl Project<'_> {
    async fn restore_tab(
        &self,
        open: OpenSession,
        restore: Restore,
        stop: &CancelToken,
    ) -> Result<App> {
        let mut review = None;
        if !matches!(restore, Restore::History)
            && !stop.is_cancelled()
            && let Some(agent) = session_owner(&open, &self.agents, self.policy)
            && let Some(meta) = &open.session.meta.external
        {
            let cwd = Path::new(&open.session.cwd);
            if let Restore::Live(thinking) = restore
                && self.permissions.project_still_trusted(cwd)
            {
                if open.session.messages().is_empty() {
                    return Ok(self.blank_tab(open, agent, thinking));
                }
                let profile = meta.identity.profile.clone();
                return self
                    .open(
                        open,
                        &agent.name,
                        &profile,
                        stop.clone(),
                        Launch::Interactive(None),
                    )
                    .await;
            }
            if !meta.artifacts.is_empty() && self.permissions.project_config().still_trusted(cwd) {
                review = Some(agent.clone());
            }
        }
        let notice = if review.is_some() {
            HISTORY_REVIEW
        } else {
            HISTORY_ONLY
        };
        Ok(App::for_cli(
            open,
            self.services,
            Arc::new(self.permissions.fork()),
            review,
            ConnectionState::History,
            notice.into(),
        ))
    }
}
