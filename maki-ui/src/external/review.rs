mod prompt;

use std::future::pending;
use std::path::PathBuf;

use color_eyre::eyre::{Result, bail, eyre};
use crossterm::event::{KeyCode, KeyEvent};
use maki_agent::external::Descriptor;
use maki_agent::{CancelToken, CancelTrigger};
use maki_lua::review::{Approval, ReviewRequest, ReviewResult, Selection};
use maki_storage::sessions::ExternalMeta;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;
use tokio::sync::oneshot;

use super::{AgentChoice, App, CODE, Command, Tabs, visible};
use crate::components::code_view::unified_diff;
use crate::components::form::FORM_WRAP;
use crate::components::keybindings::key;
use crate::components::list_picker::ListPicker;
use crate::components::messages::MessagesPanel;
use crate::components::scrollbar::ScrollOwner;
use crate::components::{DisplayMessage, DisplayRole};

const SCROLL_ROWS: u16 = 10;
const NO_REVIEWS: &str = "No revisions to review in this tab";

pub enum ReviewMode {
    Inline,
    Inspect,
    Apply,
}

#[derive(Default)]
pub(super) struct Review {
    pub text: String,
    pub scroll: u16,
    pub offer: Option<Command>,
    active: Option<Pending>,
}

struct Pending {
    cancel: CancelTrigger,
    approval: Option<oneshot::Receiver<Approval>>,
    confirm: Option<Import>,
    output: Output,
    done: oneshot::Receiver<Result<ReviewResult, String>>,
}

enum Output {
    Overlay,
    Changes(String),
    Receipt,
}

struct Import {
    pages: prompt::Pages,
    command: String,
    answer: oneshot::Sender<bool>,
    visible: bool,
}

pub(super) struct Discard {
    revision: String,
    visible: bool,
}

impl Discard {
    fn new(revision: String) -> Self {
        Self {
            revision,
            visible: false,
        }
    }

    pub fn view(&mut self, frame: &mut Frame<'_>, area: Rect, input_ready: bool) {
        let summary = format!("Dismiss {:?} and keep backups?", self.revision);
        self.visible = prompt::show(frame, area, &summary, None, input_ready);
    }

    pub fn confirm(self, key: KeyEvent) -> Option<String> {
        (self.visible && key::CONFIRM_EXTERNAL.pressed(key)).then_some(self.revision)
    }
}

impl Review {
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }

    pub fn preparing(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| matches!(active.output, Output::Changes(_)))
    }

    pub fn awaiting_approval(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.confirm.is_some())
    }

    pub async fn shutdown(&mut self) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
            let _ = active.done.await;
        }
    }

    pub fn view(&mut self, frame: &mut Frame<'_>, area: Rect, input_ready: bool) {
        if let Some(import) = self
            .active
            .as_mut()
            .and_then(|active| active.confirm.as_mut())
        {
            import.visible = prompt::show(
                frame,
                area,
                &self.text,
                Some((&import.command, &mut self.scroll, &mut import.pages)),
                input_ready,
            );
        } else {
            let body = Paragraph::new(unified_diff(&self.text)).wrap(FORM_WRAP);
            let bottom = body
                .line_count(area.width)
                .saturating_sub(usize::from(area.height));
            self.scroll = self.scroll.min(u16::try_from(bottom).unwrap_or(u16::MAX));
            frame.render_widget(body.scroll((self.scroll, 0)), area);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            _ if self.busy() && key::CONFIRM_EXTERNAL.pressed(key) => self.decide(true),
            KeyCode::Esc if self.busy() || !self.text.is_empty() => self.decide(false),
            _ if self.text.is_empty() => return false,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(SCROLL_ROWS),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(SCROLL_ROWS),
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            _ => return false,
        }
        true
    }

    pub fn decide(&mut self, allow: bool) {
        if let Some(active) = &mut self.active {
            if allow && !active.confirm.as_ref().is_some_and(|import| import.visible) {
                return;
            }
            if let Some(import) = active.confirm.take() {
                let _ = import.answer.send(allow);
            } else {
                active.approval = None;
                active.cancel.handle().fire();
            }
        }
        self.text.clear();
    }

    pub async fn next(&mut self, messages: &mut MessagesPanel) -> Option<String> {
        let Some(active) = &mut self.active else {
            return pending().await;
        };
        let answer = tokio::select! {
            biased;
            answer = &mut active.done => answer,
            approval = async {
                match &mut active.approval {
                    Some(rx) => rx.await,
                    None => pending().await,
                }
            } => {
                active.approval = None;
                if let Ok(Approval { plan, answer }) = approval {
                    self.scroll = 0;
                    self.text = format!(
                        "Apply {} from {:?}   Timeout {}s\nCheckout {:?}\nFiles {:?}",
                        plan.revision, plan.agent.plugin, plan.timeout.as_secs(), plan.checkout, plan.paths
                    );
                    active.confirm = Some(Import {
                        pages: prompt::Pages::default(),
                        command: prompt::command_text(&plan.command),
                        answer,
                        visible: false,
                    });
                }
                return None;
            }
        };
        let active = self.active.take()?;
        self.scroll = 0;
        let result = answer.unwrap_or_else(|_| Err("Review disconnected".into()));
        let (role, text) = match (active.output, result) {
            (Output::Overlay, result) => {
                self.text = visible(&result.map(|reply| reply.text).unwrap_or_else(|err| err));
                return Some("Review   ↑ ↓ scroll   Esc dismiss".into());
            }
            (Output::Changes(_), _) if active.cancel.is_cancelled() => {
                return Some("Preview cancelled   /review to return".into());
            }
            (Output::Changes(revision), Ok(ReviewResult { text, ready })) => {
                let text = visible(&text);
                if !ready.is_empty() && !text.trim().is_empty() {
                    self.offer = Some(Command::Review {
                        revision,
                        paths: ready,
                        mode: ReviewMode::Apply,
                    });
                }
                messages.push(DisplayMessage::new(DisplayRole::Diff, text));
                return None;
            }
            (Output::Receipt, Ok(reply)) => (DisplayRole::Notice, reply.text),
            (_, Err(err)) => (DisplayRole::Error, err),
        };
        messages.push(DisplayMessage::new(role, visible(&text)));
        Some(String::new())
    }
}

impl Tabs {
    pub(super) fn review_tab(&mut self) -> Result<&mut App> {
        let index = self
            .focus
            .ok_or_else(|| eyre!("Select a coding tab first"))?;
        Ok(self.entries[index].app_mut())
    }

    pub(super) fn open_reviews(&mut self) -> Result<()> {
        let (agent, meta) = self.review_tab()?.review_context()?;
        if meta.artifacts.is_empty() {
            bail!(NO_REVIEWS);
        }
        let choices = meta
            .artifacts
            .iter()
            .rev()
            .enumerate()
            .map(|(index, revision)| AgentChoice {
                label: if index == 0 {
                    format!("Latest changes   {}", revision.escape_debug())
                } else {
                    format!(
                        "Changes {}   {}",
                        meta.artifacts.len() - index,
                        revision.escape_debug()
                    )
                },
                command: Command::Review {
                    revision: revision.clone(),
                    paths: Vec::new(),
                    mode: if agent.inline_review {
                        ReviewMode::Inline
                    } else {
                        ReviewMode::Inspect
                    },
                },
            })
            .collect();
        let mut picker = ListPicker::new(ScrollOwner::Tabs);
        picker.open(choices, "Review changes · newest first");
        self.picker = Some(picker);
        Ok(())
    }
}

impl App {
    pub(super) fn hide_confirmations(&mut self) {
        self.permission_prompt.hide_external();
        if let Some(discard) = &mut self.state.cli_mut().discard {
            discard.visible = false;
        }
        if let Some(import) = self
            .state
            .cli_mut()
            .review
            .active
            .as_mut()
            .and_then(|active| active.confirm.as_mut())
        {
            import.visible = false;
        }
    }

    pub(super) fn request_discard(&mut self, revision: &str) -> Result<()> {
        self.check_trust()?;
        if self.cli_working()
            || !self
                .state
                .session
                .meta
                .external
                .as_ref()
                .is_some_and(|meta| meta.artifacts.iter().any(|id| id == revision))
        {
            bail!("No idle review with that ID");
        }
        self.open_prompt(|app| app.state.cli_mut().discard = Some(Discard::new(revision.into())));
        let cli = self.state.cli_mut();
        cli.review.offer = None;
        cli.notice.clear();
        Ok(())
    }

    fn review_context(&self) -> Result<(&Descriptor, &ExternalMeta)> {
        let agent = self.check_trust()?;
        let meta = self
            .state
            .session
            .meta
            .external
            .as_ref()
            .ok_or_else(|| eyre!("Missing external metadata"))?;
        if self.cli_working() || self.state.cli().discard.is_some() || meta.identity.profile != CODE
        {
            bail!("Select an idle coding tab to review changes");
        }
        Ok((agent, meta))
    }

    pub(super) fn review(
        &mut self,
        revision: &str,
        paths: &[String],
        mode: &ReviewMode,
    ) -> Result<()> {
        let (agent, meta) = self.review_context()?;
        let mode = if agent.inline_review && paths.is_empty() && matches!(mode, ReviewMode::Apply) {
            &ReviewMode::Inline
        } else {
            mode
        };
        let apply = matches!(mode, ReviewMode::Apply);
        let inline = matches!(mode, ReviewMode::Inline);
        if !meta.artifacts.iter().any(|id| id == revision) {
            bail!("No revision with that ID in this tab");
        }
        if apply && paths.is_empty() {
            bail!("Select files with /apply ID PATH ...");
        }
        let (trigger, cancel) = CancelToken::new();
        let output = match mode {
            ReviewMode::Inline => Output::Changes(revision.into()),
            ReviewMode::Apply if agent.inline_review => Output::Receipt,
            _ => Output::Overlay,
        };
        let selection = Selection {
            agent: agent.clone(),
            session: self.state.session.id,
            revision: revision.into(),
            paths: paths.iter().map(PathBuf::from).collect(),
            checkout: PathBuf::from(&meta.project),
            permissions: self.permissions.clone(),
            cancel,
        };
        let (send, done) = oneshot::channel();
        let (ask, approval) = oneshot::channel();
        self.lua_event_handle.review_external(ReviewRequest {
            selection,
            inline,
            approval: apply.then_some(ask),
            done: send,
        })?;
        let review = &mut self.state.cli_mut().review;
        review.offer = None;
        review.active = Some(Pending {
            cancel: trigger,
            output,
            approval: apply.then_some(approval),
            confirm: None,
            done,
        });
        review.text.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use maki_agent::CancelToken;
    use maki_lua::review::{Approval, ImportPlan, ReviewResult};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use test_case::test_case;
    use tokio::sync::oneshot::{self, error::TryRecvError};

    use super::{Command, Discard, NO_REVIEWS, Output, Pending, ReviewMode, Tabs};
    use crate::external::tests::{code_tabs, echo_tabs, paste_and_enter};

    const REVISION: &str = "Rev1";
    const RECENT: &str = "Rev2";
    const LAST_FILE: &str = "last selected file";
    const LAST_COMMAND: &str = "last command";
    const WIDTH: u16 = 80;
    const HEIGHT: u16 = 12;

    #[tokio::test]
    async fn preview_holds_submit_and_keeps_the_draft() {
        const DRAFT: &str = "/review Rev1";
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let (_finish, done) = oneshot::channel();
        tabs.entries[0].app_mut().state.cli_mut().review.active = Some(Pending {
            cancel: CancelToken::new().0,
            approval: None,
            confirm: None,
            output: Output::Changes(REVISION.into()),
            done,
        });
        paste_and_enter(&mut tabs, DRAFT);
        assert!(tabs.requested().is_none());
        assert_eq!(tabs.entries[0].app().input_box.buffer.value(), DRAFT);
    }

    #[test_case(false, false, true; "select_ready_files")]
    #[test_case(false, true, false; "dismiss_preview")]
    #[test_case(true, false, false; "cancelled_preview_cannot_select")]
    #[tokio::test]
    async fn inline_review(cancel: bool, dismiss: bool, select: bool) {
        const FILE: &str = "a file";
        const PATCH: &str = "+/apply OtherId malicious";
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        let (finish, done) = oneshot::channel();
        let (trigger, _token) = CancelToken::new();
        tab.state.cli_mut().review.active = Some(Pending {
            cancel: trigger,
            approval: None,
            confirm: None,
            output: Output::Changes(REVISION.into()),
            done,
        });
        if cancel {
            tab.state.cli_mut().review.decide(false);
        }
        finish
            .send(Ok(ReviewResult {
                text: PATCH.into(),
                ready: vec![FILE.into()],
            }))
            .unwrap();
        tab.state
            .cli_mut()
            .review
            .next(&mut tab.chats[0].messages_panel)
            .await;
        assert!(tab.state.cli().review.text.is_empty());
        assert!(!tab.state.cli().review.awaiting_approval());
        assert!(tab.state.session.messages().is_empty());
        if dismiss {
            tabs.input(Event::Key(KeyCode::Esc.into()));
        }
        tabs.input(Event::Key(KeyCode::Enter.into()));
        if select {
            assert!(
                matches!(tabs.requested(), Some(Command::Review { revision, paths, mode: ReviewMode::Apply })
                if revision == REVISION && paths == [FILE])
            );
        } else {
            assert!(tabs.requested().is_none());
        }
    }

    #[test_case(&[KeyCode::Enter], Some(RECENT); "newest_first")]
    #[test_case(&[KeyCode::Down, KeyCode::Enter], Some(REVISION); "older_revision")]
    #[test_case(&[KeyCode::Esc], None; "cancel")]
    #[tokio::test]
    async fn review_picker_only_opens_previews(keys: &[KeyCode], selected: Option<&str>) {
        let (_host, _dir, mut tabs) = code_tabs().await;
        let meta = tabs.focused_app().test_meta();
        meta.artifacts = vec![REVISION.into(), RECENT.into()];
        paste_and_enter(&mut tabs, "/review");
        assert!(matches!(tabs.requested(), Some(Command::Reviews)));
        tabs.open_reviews().unwrap();
        for &key in keys {
            tabs.input(Event::Key(key.into()));
        }
        assert!(tabs.picker.is_none());
        match selected {
            Some(id) => assert!(matches!(
                tabs.requested(),
                Some(Command::Review { revision, paths, mode: ReviewMode::Inspect }) if revision == id && paths.is_empty()
            )),
            None => assert!(tabs.requested().is_none()),
        }
        assert!(tabs.focused_app().state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn empty_review_picker_leaves_the_editor_open() {
        let (_host, _dir, mut tabs) = code_tabs().await;
        assert_eq!(tabs.open_reviews().unwrap_err().to_string(), NO_REVIEWS);
        assert!(tabs.picker.is_none());
        tabs.shutdown().await.unwrap();
    }

    fn paint(tabs: &mut Tabs, height: u16, ready: bool) -> String {
        paint_at(tabs, WIDTH, height, ready)
    }

    fn paint_at(tabs: &mut Tabs, width: u16, height: u16, ready: bool) -> String {
        let review = &mut tabs.entries[0].app_mut().state.cli_mut().review;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| review.view(frame, frame.area(), ready))
            .unwrap();
        terminal.backend().to_string()
    }

    #[test_case(true, false; "approve_after_scrolling")]
    #[test_case(false, false; "decline_even_when_clipped")]
    #[test_case(true, true; "page_through_large_selection")]
    #[tokio::test]
    async fn import_requires_a_visible_selection_and_fresh_input(approve: bool, large: bool) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let tab = tabs.entries[0].app_mut();
        let (send, approval) = oneshot::channel();
        let (finish, done) = oneshot::channel();
        let (answer, mut decision) = oneshot::channel();
        tab.state.cli_mut().review.active = Some(Pending {
            cancel: CancelToken::new().0,
            output: Output::Overlay,
            approval: Some(approval),
            confirm: None,
            done,
        });
        let plan = Arc::new(ImportPlan {
            session: tab.state.session.id,
            agent: tab.state.cli().agent.clone().unwrap(),
            checkout: "/project".into(),
            revision: REVISION.into(),
            paths: if large {
                (0..100)
                    .map(|i| format!("subdirectory/file-{i}.txt").into())
                    .chain([LAST_FILE.into()])
                    .collect()
            } else {
                vec!["first".into(), LAST_FILE.into()]
            },
            command: "step\n".repeat(usize::from(HEIGHT)) + LAST_COMMAND,
            timeout: Duration::from_secs(30),
        });
        assert!(send.send(Approval { plan, answer }).is_ok());
        tab.state
            .cli_mut()
            .review
            .next(&mut tab.chats[0].messages_panel)
            .await;
        let yes = Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        tabs.input(yes.clone());
        assert_eq!(decision.try_recv(), Err(TryRecvError::Empty));

        let first = paint(&mut tabs, HEIGHT, true);
        assert_eq!(first.contains(LAST_FILE), !large);
        assert!(!first.contains(LAST_COMMAND));
        if large {
            tabs.input(yes.clone());
            assert_eq!(decision.try_recv(), Err(TryRecvError::Empty));
            const NARROW: u16 = 34;
            let mut shown = paint_at(&mut tabs, NARROW, HEIGHT, true);
            for _ in 0..100 {
                if shown.contains(LAST_FILE) {
                    break;
                }
                assert!(shown.contains("review files"), "{shown}");
                tabs.input(Event::Key(KeyCode::PageDown.into()));
                shown = paint_at(&mut tabs, NARROW, HEIGHT, true);
            }
            assert!(shown.contains(LAST_FILE));
            tabs.input(yes);
            assert_eq!(decision.try_recv(), Ok(true));
            finish.send(Err(String::new())).unwrap();
            tabs.shutdown().await.unwrap();
            return;
        }
        tabs.entries[0].app_mut().hide_confirmations();
        tabs.input(yes.clone());
        assert_eq!(decision.try_recv(), Err(TryRecvError::Empty));
        for (height, ready) in [(HEIGHT, false), (4, true)] {
            paint(&mut tabs, HEIGHT, true);
            paint(&mut tabs, height, ready);
            tabs.input(yes.clone());
            assert_eq!(decision.try_recv(), Err(TryRecvError::Empty));
        }
        if approve {
            tabs.input(Event::Key(KeyCode::PageDown.into()));
            let end = paint(&mut tabs, HEIGHT, true);
            assert!(end.contains(LAST_FILE) && end.contains(LAST_COMMAND));
            tabs.input(yes);
        } else {
            tabs.input(Event::Key(KeyCode::Esc.into()));
        }
        assert_eq!(decision.try_recv(), Ok(approve));
        finish.send(Err(String::new())).unwrap();
        tabs.shutdown().await.unwrap();
    }

    #[test_case(HEIGHT, true, KeyEventKind::Press, true; "visible")]
    #[test_case(2, true, KeyEventKind::Press, false; "clipped")]
    #[test_case(HEIGHT, false, KeyEventKind::Press, false; "buffered")]
    #[test_case(HEIGHT, true, KeyEventKind::Repeat, false; "held_key")]
    fn discard_requires_a_visible_revision(
        height: u16,
        ready: bool,
        kind: KeyEventKind,
        confirm: bool,
    ) {
        let mut discard = Discard::new(REVISION.into());
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, height)).unwrap();
        terminal
            .draw(|frame| discard.view(frame, frame.area(), ready))
            .unwrap();
        let key = KeyEvent::new_with_kind(KeyCode::Char('y'), KeyModifiers::CONTROL, kind);
        assert_eq!(discard.confirm(key).as_deref(), confirm.then_some(REVISION));
    }
}
