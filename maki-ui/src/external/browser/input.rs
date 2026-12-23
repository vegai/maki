use color_eyre::Result;
use color_eyre::eyre::bail;
use maki_lua::{PluginReach, UiReply};
use maki_storage::id::MakiId;
use serde_json::json;

use crate::app::shell::parse_shell_prefix;
use crate::app::{
    EXIT_WORD, INPUT_CHANGED_UNSENT, NOTHING_TO_SEND_ERR, SEND_MESSAGE, WRITTEN_MESSAGE,
    written_refusal,
};
use crate::components::Action;
use crate::components::command::SUBMITS_PROMPT;
use crate::components::input::{COMMAND_PREFIX, sent_text};
use crate::external::{App, Command, ConnectionState, Tabs};
use crate::text_buffer::Writers;

const PROMPTS_ONLY: &str = "Plugins can submit only plain messages in an external session";
const FIRST_PROMPT: &str = "Press Enter to start this external session";
const NO_SHELL: &str = "Shell unavailable. Nothing was sent.";

fn prompt_refusal(text: &str, caller: &PluginReach) -> Option<String> {
    let text = sent_text(text);
    if text.starts_with([COMMAND_PREFIX, '!']) || text == EXIT_WORD {
        return Some(PROMPTS_ONLY.into());
    }
    SUBMITS_PROMPT.refusal(SEND_MESSAGE, caller)
}

fn check_prompt(text: &str, writers: &Writers) -> Result<()> {
    if let Some(reason) = written_refusal(writers, WRITTEN_MESSAGE, |writer| {
        prompt_refusal(text, writer)
    }) {
        bail!(reason);
    }
    if parse_shell_prefix(text).is_some() {
        bail!(NO_SHELL);
    }
    Ok(())
}

impl Tabs {
    pub(crate) fn focused_input(&mut self) -> Option<usize> {
        if self.command_pending() || self.overlay_open() {
            return None;
        }
        let index = self.focus?;
        let tab = self.entries[index].app_mut();
        (!tab.cli_input_blocked() && !tab.float_mgr.focused_on_screen()).then_some(index)
    }

    pub(in crate::external) fn first_prompt_index(
        &mut self,
        session: MakiId,
        version: u64,
    ) -> Result<usize> {
        let Some(index) = self.focused_input() else {
            bail!(INPUT_CHANGED_UNSENT);
        };
        let tab = self.entries[index].app();
        if session != tab.state.session.id || version != tab.input_box.buffer.version() {
            bail!(INPUT_CHANGED_UNSENT);
        }
        tab.check_writers()?;
        Ok(index)
    }
}

impl App {
    pub(crate) fn check_cli_plugin_prompt(&self) -> Result<(), String> {
        if self.pending_handoff().is_some() {
            return Err("Send or clear the pending mode context before plugin submission".into());
        }
        if matches!(self.state.cli().connection, ConnectionState::Blank(_)) {
            return Err(FIRST_PROMPT.into());
        }
        Ok(())
    }

    pub(crate) fn prompt_cli(&mut self, text: String, caller: &PluginReach) -> UiReply {
        self.check_cli_prompt(&text, caller)?;
        if self.cli_input_blocked() || self.state.cli().review.offer.is_some() {
            return Err("Finish the current prompt or review before sending".into());
        }
        let queued = self.state.cli().turn.is_some();
        let mut writers = Writers::default();
        writers.add(caller);
        self.send_as(text, writers)
            .map_err(|error| error.to_string())?;
        Ok(json!(if queued { "queued" } else { "started" }))
    }

    pub(crate) fn check_cli_prompt(&self, text: &str, caller: &PluginReach) -> Result<(), String> {
        self.check_cli_plugin_prompt()?;
        if sent_text(text).is_empty() {
            return Err(NOTHING_TO_SEND_ERR.into());
        }
        if let Some(reason) = prompt_refusal(text, caller) {
            return Err(reason);
        }
        Ok(())
    }

    fn first_prompt(&self) -> Vec<Action> {
        vec![Action::External(Command::FirstPrompt {
            session: self.state.session.id,
            version: self.input_box.buffer.version(),
        })]
    }

    pub(crate) fn send_cli_custom(
        &mut self,
        text: String,
        writers: Writers,
    ) -> Result<Vec<Action>> {
        check_prompt(&text, &writers)?;
        if matches!(self.state.cli().connection, ConnectionState::Blank(_)) {
            self.input_box.rewrite_input(&text);
            return Ok(self.first_prompt());
        }
        self.send_as(text, writers)?;
        Ok(Vec::new())
    }

    pub(crate) fn send_cli_input(
        &mut self,
        caller: Option<&PluginReach>,
    ) -> Result<Vec<Action>, String> {
        let text = sent_text(self.input_box.buffer.value());
        if text.starts_with(COMMAND_PREFIX) {
            return Err("Command unavailable for this model".into());
        }
        if matches!(self.state.cli().connection, ConnectionState::Blank(_)) {
            self.check_writers().map_err(|error| error.to_string())?;
            return Ok(self.first_prompt());
        }
        self.submit_cli_input(caller)
            .map_err(|err| err.to_string())?;
        Ok(Vec::new())
    }

    pub(crate) fn cli_input_blocked(&self) -> bool {
        let Some(cli) = self.state.as_cli() else {
            return false;
        };
        self.confirming()
            || self.queue.focus().is_some()
            || cli.review.busy()
            || !cli.review.text.is_empty()
    }

    pub(in crate::external) fn check_writers(&self) -> Result<()> {
        check_prompt(
            sent_text(self.input_box.buffer.value()),
            self.input_box.buffer.writers(),
        )
    }

    pub(in crate::external) fn send_queued(
        &mut self,
        (text, writers): &(String, Writers),
    ) -> Result<()> {
        check_prompt(text, writers)?;
        self.send(text.clone())
    }

    pub(in crate::external) fn recover_queue(&mut self, failed: Option<(String, Writers)>) {
        let mut pending = failed.into_iter().chain(self.queue.take_pending());
        let Some((mut draft, mut writers)) = pending.next() else {
            return;
        };
        let mut append = |text: &str, others: &Writers| {
            draft.push('\n');
            draft.push_str(text);
            for writer in others.iter() {
                writers.add(writer);
            }
        };
        for (text, others) in pending {
            append(&text, &others);
        }
        let (unsent, draft_writers) = self.input_box.draft();
        if !unsent.is_empty() {
            append(unsent, draft_writers);
        }
        self.input_box.discard();
        self.input_box.handle_paste(&draft);
        for writer in writers.iter() {
            self.input_box.buffer.add_writer(writer);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crossterm::event::{Event, KeyCode};
    use maki_lua::{
        InputDecorate, InputEdit, InputMarks, InputRequest, InputSnapshot, InputSubmit, Mark,
        PluginPermissions, PluginReach, UiReply,
    };
    use ratatui::layout::Rect;
    use serde_json::json;
    use tempfile::tempdir;
    use test_case::test_case;

    use super::{FIRST_PROMPT, NO_SHELL, PROMPTS_ONLY, Tabs};
    use crate::app::{INPUT_CHANGED_UNSENT, TYPE_IT_YOURSELF};
    use crate::components::command::USER_ONLY_SUFFIX;
    use crate::components::input::{INPUT_NOT_LIVE_ERR, STALE_VERSION_ERR, SUBMIT_NOT_LIVE_ERR};
    use crate::external::tests::{code_tabs, direct_tabs, echo_tabs, paste_and_enter};
    use crate::external::{Command, ConnectionState};
    use crate::text_buffer::test_support::{mark_ranges, text_edit};

    impl Tabs {
        fn input_request(&mut self, req: InputRequest, area: Rect) -> UiReply {
            let (reply, actions) = self.handle_input_request(req, area);
            for action in actions {
                assert!(self.tab_action(self.current_index(), action).is_none());
            }
            reply
        }
    }

    const AREA: Rect = Rect::new(0, 0, 80, 24);
    const PLUGIN: &str = "snippet";
    const PROMPT: &str = "check the diff";

    fn snapshot(tabs: &Tabs) -> InputSnapshot {
        let tab = tabs.entries[tabs.current_index()].app();
        tab.input_box.snapshot(tab.state.session.id)
    }

    fn caller() -> PluginReach {
        PluginReach::new(PluginPermissions::trusted()).owned_by(Arc::from(PLUGIN))
    }

    fn edit(st: &InputSnapshot, text: &str) -> InputRequest {
        InputRequest::Edit(InputEdit {
            session_id: st.session_id.clone(),
            version: st.version,
            edits: vec![text_edit(0, st.text.len(), text)],
            caller: caller(),
            cursor: None,
            anchor: None,
            strict: true,
            marks: None,
        })
    }

    fn submit(st: &InputSnapshot) -> InputRequest {
        InputRequest::Submit(InputSubmit {
            session_id: st.session_id.clone(),
            version: st.version,
            caller: caller(),
        })
    }

    fn decorate(st: &InputSnapshot) -> InputRequest {
        InputRequest::Decorate(InputDecorate {
            session_id: st.session_id.clone(),
            version: st.version,
            plugin: Arc::from(PLUGIN),
            marks: InputMarks {
                ns: PLUGIN.into(),
                marks: vec![Mark {
                    start: 0,
                    stop: Some(st.text.len()),
                    decoration: Arc::default(),
                }],
            },
        })
    }

    #[tokio::test]
    async fn edits_and_submits_are_bound_to_the_focused_input() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let (_other_host, _other_dir, mut other) = echo_tabs().await;
        tabs.entries.append(&mut other.entries);
        let original = snapshot(&tabs);
        let changed = tabs.input_request(edit(&original, PROMPT), AREA).unwrap();
        assert_eq!(changed["cursor"], PROMPT.len());
        let ready = snapshot(&tabs);
        assert_eq!(changed["version"], ready.version);
        for req in [edit(&original, ""), submit(&original)] {
            let err = tabs.input_request(req, AREA).unwrap_err();
            assert!(err.starts_with(STALE_VERSION_ERR), "{err}");
        }
        tabs.focus_tab(1);
        tabs.input(Event::Paste("other".into()));
        assert_eq!(snapshot(&tabs).version, ready.version);
        for req in [edit(&ready, ""), submit(&ready), decorate(&ready)] {
            let err = tabs.input_request(req, AREA).unwrap_err();
            assert!(err.contains(&ready.session_id), "{err}");
        }
        assert_eq!(snapshot(&tabs).text, "other");
        assert!(tabs.entries[1].app().state.cli().turn.is_none());
        tabs.focus_tab(0);
        assert_eq!(
            tabs.input_request(submit(&ready), AREA).unwrap(),
            json!(true)
        );
        let tab = tabs.entries[0].app_mut();
        assert!(tab.input_box.is_empty());
        assert_eq!(tab.next().await.unwrap().unwrap().text, PROMPT);
        assert!(tab.input_box.history_up());
        assert_eq!(tab.input_box.buffer.value(), PROMPT);
        tabs.shutdown().await.unwrap();
    }

    #[test_case("!git diff", true; "plan")]
    #[test_case("  !! echo private", false; "private_build")]
    #[tokio::test]
    async fn shell_input_stays_in_the_editor(text: &str, plan: bool) {
        let (_host, _dir, mut tabs) = if plan {
            echo_tabs().await
        } else {
            code_tabs().await
        };
        paste_and_enter(&mut tabs, text);
        let tab = tabs.entries[0].app();
        assert_eq!(tab.status_bar.flash_text(), Some(NO_SHELL));
        assert_eq!(tab.input_box.buffer.value(), text);
        assert!(tab.state.cli().turn.is_none());
        assert!(tab.state.session.messages().is_empty());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_plugin_cannot_run_yolo_as_a_command() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        let app = tabs.entries[0].app_mut();
        let reason = app.run_cmdline("YoLo", 1, &caller()).err().unwrap();
        assert_eq!(reason, format!("/yolo{USER_ONLY_SUFFIX}"));
        assert!(!app.permissions.is_yolo());
        tabs.shutdown().await.unwrap();
    }

    #[test_case("/yolo"; "yolo")]
    #[test_case("/exit"; "quit_command")]
    #[test_case("/model"; "model_picker")]
    #[test_case("  /usage "; "allowance")]
    #[test_case("/compact keep tests"; "compaction")]
    #[test_case("!echo hello"; "shell")]
    #[test_case("exit"; "exit")]
    #[tokio::test]
    async fn neither_submit_nor_typed_enter_runs_plugin_commands(text: &str) {
        let (_host, _dir, mut tabs) = direct_tabs().await;
        let err = tabs
            .focused_app()
            .prompt_cli(text.into(), &caller())
            .unwrap_err();
        assert_eq!(err, PROMPTS_ONLY);
        tabs.input_request(edit(&snapshot(&tabs), text), AREA)
            .unwrap();
        let err = tabs
            .input_request(submit(&snapshot(&tabs)), AREA)
            .unwrap_err();
        assert_eq!(err, PROMPTS_ONLY);
        tabs.input(Event::Key(KeyCode::Enter.into()));
        let tab = tabs.entries[tabs.current_index()].app();
        let reason = tab.status_bar.flash_text().unwrap();
        assert!(reason.contains(PLUGIN), "{reason}");
        if text.trim().starts_with('/') {
            assert!(reason.contains(USER_ONLY_SUFFIX), "{reason}");
        }
        assert!(tab.state.cli().turn.is_none());
        assert!(!tab.permissions.is_yolo());
        assert!(!tabs.command_pending());
        assert_eq!(tab.input_box.buffer.value(), text);
        tabs.shutdown().await.unwrap();
    }

    #[test_case(true; "focus_changed")]
    #[test_case(false; "text_changed")]
    #[tokio::test]
    async fn starting_a_worker_requires_the_prompt_seen_at_enter(switch: bool) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        tabs.disconnect().await.unwrap();
        tabs.entries[0].app_mut().state.cli_mut().connection = ConnectionState::Blank(None);
        tabs.input(Event::Paste(PROMPT.into()));
        assert_eq!(
            tabs.input_request(submit(&snapshot(&tabs)), AREA)
                .unwrap_err(),
            FIRST_PROMPT
        );
        tabs.input(Event::Key(KeyCode::Enter.into()));
        let Some(Command::FirstPrompt { session, version }) = tabs.requested() else {
            panic!("expected first prompt");
        };
        assert_eq!(tabs.first_prompt_index(session, version).unwrap(), 0);
        if switch {
            tabs.focus_native();
        } else {
            tabs.input(Event::Paste("!".into()));
        }
        assert_eq!(
            tabs.first_prompt_index(session, version)
                .unwrap_err()
                .to_string(),
            INPUT_CHANGED_UNSENT
        );
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tab_picker_protects_the_native_draft() {
        let dir = tempdir().unwrap();
        let mut tabs = Tabs::with_native(dir.path());
        tabs.focused_app().input_box.handle_paste(PROMPT);
        let draft = snapshot(&tabs);
        tabs.open_agents(&[]);
        assert_eq!(
            tabs.input_request(edit(&draft, ""), AREA).unwrap_err(),
            INPUT_NOT_LIVE_ERR
        );
        assert_eq!(
            tabs.input_request(submit(&draft), AREA).unwrap_err(),
            SUBMIT_NOT_LIVE_ERR
        );
        assert_eq!(snapshot(&tabs).text, PROMPT);
        tabs.picker_input(Event::Key(KeyCode::Esc.into()));
        tabs.input_request(edit(&draft, ""), AREA).unwrap();
    }

    #[tokio::test]
    async fn hidden_input_and_missing_grants_leave_the_draft_intact() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        tabs.input(Event::Paste(PROMPT.into()));
        let ready = snapshot(&tabs);
        for area in [Rect::default(), AREA] {
            if area == AREA {
                tabs.entries[0].app_mut().state.cli_mut().review.text = "Review".into();
            }
            assert_eq!(
                tabs.input_request(edit(&ready, ""), area).unwrap_err(),
                INPUT_NOT_LIVE_ERR
            );
            assert_eq!(
                tabs.input_request(submit(&ready), area).unwrap_err(),
                SUBMIT_NOT_LIVE_ERR
            );
        }
        tabs.focused_app().state.cli_mut().review.text.clear();
        let mut req = submit(&ready);
        if let InputRequest::Submit(req) = &mut req {
            req.caller = PluginReach::new(PluginPermissions::denied());
        }
        assert!(tabs.input_request(req, AREA).is_err());
        assert_eq!(snapshot(&tabs).text, PROMPT);
        assert!(tabs.entries[0].app().state.cli().turn.is_none());
        tabs.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_queue_keeps_text_and_writers_under_a_history_recall() {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        paste_and_enter(&mut tabs, "cancelled");
        paste_and_enter(&mut tabs, "queued");
        assert!(tabs.blocks_reload(false));
        tabs.input_request(edit(&snapshot(&tabs), PROMPT), AREA)
            .unwrap();
        let tab = tabs.focused_app();
        assert!(tab.input_box.history_up());
        assert_eq!(tab.input_box.buffer.value(), "queued");
        tab.next().await.unwrap().unwrap();
        assert_eq!(tab.input_box.buffer.value(), format!("queued\n{PROMPT}"));
        assert!(tab.queue.is_empty());
        assert!(tabs.blocks_reload(false));
        tabs.plugin_unloaded(PLUGIN);
        assert!(tabs.focused_app().submit_cli_input(None).is_err());
        tabs.shutdown().await.unwrap();
    }

    enum Submission {
        Edit,
        Submit,
        Prompt,
        Command,
    }

    #[test_case(Submission::Edit; "plugin_wrote_the_draft")]
    #[test_case(Submission::Submit; "plugin_submitted_a_user_draft")]
    #[test_case(Submission::Prompt; "plugin_queued_its_own_prompt")]
    #[test_case(Submission::Command; "plugin_queued_a_template")]
    #[tokio::test]
    async fn unloading_a_plugin_revokes_queued_sends_and_clears_its_marks(via: Submission) {
        let (_host, _dir, mut tabs) = echo_tabs().await;
        tabs.entries[0].app_mut().send("first".into()).unwrap();
        match via {
            Submission::Edit => {
                tabs.input_request(edit(&snapshot(&tabs), PROMPT), AREA)
                    .unwrap();
                tabs.input(Event::Key(KeyCode::Enter.into()));
            }
            Submission::Submit => {
                tabs.input(Event::Paste(PROMPT.into()));
                tabs.input_request(submit(&snapshot(&tabs)), AREA).unwrap();
            }
            Submission::Prompt => {
                let queued = tabs
                    .focused_app()
                    .prompt_cli(PROMPT.into(), &caller())
                    .unwrap();
                assert_eq!(queued, json!("queued"));
            }
            Submission::Command => {
                tabs.focused_app()
                    .run_cmdline(&format!("user:expand {PROMPT}"), 1, &caller())
                    .unwrap();
            }
        }
        assert_eq!(tabs.entries[0].app_mut().queue.len(), 1);
        tabs.input(Event::Paste("draft".into()));
        tabs.input_request(decorate(&snapshot(&tabs)), AREA)
            .unwrap();
        assert_eq!(
            mark_ranges(&tabs.entries[0].app().input_box.buffer).len(),
            1
        );
        tabs.focus_native();
        tabs.plugin_unloaded(PLUGIN);
        let tab = tabs.entries[0].app_mut();
        assert!(mark_ranges(&tab.input_box.buffer).is_empty());
        let err = tab.next().await.unwrap_err().to_string();
        assert!(err.contains(TYPE_IT_YOURSELF), "{err}");
        assert_eq!(tab.state.session.messages().len(), 2);
        assert_eq!(tab.input_box.buffer.value(), format!("{PROMPT}\ndraft"));
        assert!(tab.submit_cli_input(None).is_err());
        assert!(tab.state.cli().turn.is_none());
        tabs.shutdown().await.unwrap();
    }
}
