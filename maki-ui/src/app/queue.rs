//! Queue for messages typed while the agent is busy, and the subagent
//! inbox a message typed in a subagent's chat goes to instead.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::mem;

use crossterm::event::KeyEvent;
use maki_agent::{
    AgentInput, AgentMode, CompactTrigger, Delivery, ImageSource, InputSource, SessionMailbox,
};

use super::{Action, App, Status};

use crate::agent::shared_queue::{Compaction, QueueItem, QueueSender, QueuedInput};
use crate::components::queue_panel::{self, QueueEntry};
use crate::text_buffer::Writers;
use crate::theme;

pub(crate) use crate::agent::shared_queue::QueuedMessage;

pub(crate) const EMPTY_PROMPT_ERR: &str = "prompt is empty";
pub(crate) const NO_QUEUE_ERR: &str = "session cannot queue messages";
pub(crate) const SUBAGENT_REFUSED_PREFIX: &str = "Message not delivered, subagent ";

pub(crate) enum SubmitOutcome {
    Started(Vec<Action>),
    Queued,
    Rejected(&'static str),
}

#[derive(Default)]
pub(crate) struct MessageQueue {
    pending: Pending,
    focus: Option<usize>,
}

enum Pending {
    Shared(QueueSender),
    Serial(VecDeque<(String, Writers)>),
}

impl Default for Pending {
    fn default() -> Self {
        Self::Serial(VecDeque::new())
    }
}

impl MessageQueue {
    pub(crate) fn set_shared(&mut self, shared: QueueSender) {
        self.pending = Pending::Shared(shared);
    }

    pub(crate) fn push(&mut self, text: String, writers: Writers) {
        if let Pending::Serial(items) = &mut self.pending {
            items.push_back((text, writers));
        }
    }

    pub(crate) fn revoke_writer(&mut self, plugin: &str) {
        if let Pending::Serial(items) = &mut self.pending {
            for (_, writers) in items {
                writers.revoke(plugin);
            }
        }
    }

    pub(crate) fn take_next(&mut self) -> Option<(String, Writers)> {
        self.focus = None;
        match &mut self.pending {
            Pending::Serial(items) => items.pop_front(),
            _ => None,
        }
    }

    pub(crate) fn take_pending(&mut self) -> VecDeque<(String, Writers)> {
        self.focus = None;
        match &mut self.pending {
            Pending::Serial(items) => mem::take(items),
            _ => VecDeque::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        match &mut self.pending {
            Pending::Shared(shared) => shared.clear(),
            Pending::Serial(items) => items.clear(),
        }
        self.focus = None;
    }

    pub(crate) fn panel_entries(&self) -> Vec<QueueEntry<'_>> {
        match &self.pending {
            Pending::Shared(shared) => shared.panel_entries(),
            Pending::Serial(items) => {
                let color = theme::current().foreground;
                items
                    .iter()
                    .map(|(text, _)| QueueEntry {
                        text: Cow::Borrowed(text),
                        color,
                    })
                    .collect()
            }
        }
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        match &self.pending {
            Pending::Shared(shared) => shared.text_messages(),
            Pending::Serial(items) => items.iter().map(|(text, _)| text.clone()).collect(),
        }
    }

    fn panel_len(&self) -> usize {
        match &self.pending {
            Pending::Shared(shared) => shared.panel_len(),
            _ => self.len(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match &self.pending {
            Pending::Serial(items) => items.len(),
            Pending::Shared(shared) => shared.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn remove(&mut self, index: usize) {
        match &mut self.pending {
            Pending::Shared(shared) => shared.remove_visible(index),
            Pending::Serial(items) => {
                items.remove(index);
            }
        }
        self.clamp_focus();
    }

    pub(crate) fn focus(&self) -> Option<usize> {
        self.focus
    }

    pub(crate) fn set_focus(&mut self) {
        self.set_focus_at(0);
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) {
        let len = self.panel_len();
        if let Some(index) = queue_panel::handle_key(&mut self.focus, len, key) {
            self.remove(index);
        }
    }

    fn clamp_focus(&mut self) {
        let len = self.panel_len();
        queue_panel::clamp(&mut self.focus, len);
    }

    pub(crate) fn set_focus_at(&mut self, index: usize) {
        if index < self.panel_len() {
            self.focus = Some(index);
        }
    }
}

impl App {
    /// The one queue-or-start decision, shared by the keyboard and Lua
    /// paths so they cannot drift. Expects raw text: interpretation (slash
    /// commands, `exit`, `!`) is the caller's job, or skipped on purpose.
    pub(crate) fn submit_prompt(&mut self, msg: QueuedMessage) -> SubmitOutcome {
        if msg.text.trim().is_empty() && msg.images.is_empty() {
            return SubmitOutcome::Rejected(EMPTY_PROMPT_ERR);
        }
        if self.status == Status::Streaming {
            if self.queue_and_notify(msg) {
                SubmitOutcome::Queued
            } else {
                SubmitOutcome::Rejected(NO_QUEUE_ERR)
            }
        } else {
            SubmitOutcome::Started(self.start_from_queue(&msg))
        }
    }

    /// Keyboard path: nobody is around to receive an `Err`, so
    /// rejections flash on screen instead.
    pub(super) fn submit_or_queue(&mut self, msg: QueuedMessage) -> Vec<Action> {
        match self.submit_prompt(msg) {
            SubmitOutcome::Started(actions) => actions,
            SubmitOutcome::Queued => vec![],
            SubmitOutcome::Rejected(e) => {
                self.flash(e.into());
                vec![]
            }
        }
    }

    /// A message typed in a subagent's chat is for that subagent: it waits in
    /// the subagent's inbox until its loop reaches a turn boundary, and the
    /// `QueueItemConsumed` relayed from there draws it in this chat. The
    /// subagent runs its own settings, so the input carries them. A chat
    /// without an inbox shows no input box, see `App::chat_accepts_input`.
    /// A session can end before its chat hears about it, so a refused message
    /// flashes the reason instead of vanishing.
    pub(super) fn queue_for_subagent(&mut self, msg: QueuedMessage) -> Vec<Action> {
        let chat = &self.chats[self.active_chat];
        let Some(control) = chat.control.as_ref() else {
            return vec![];
        };
        let (thinking, fast) = chat
            .opts
            .map_or((self.state.thinking, self.state.fast), |o| {
                (o.thinking, o.fast)
            });
        let sent = control.send(
            AgentInput {
                message: msg.text,
                mode: AgentMode::Build,
                images: msg.images,
                preamble: Vec::new(),
                earlier: Vec::new(),
                thinking,
                fast,
                workflow: false,
                prompt: None,
                source: InputSource::Tui,
            },
            Delivery::NextTurn,
        );
        if let Err(reason) = sent {
            self.flash(format!("{SUBAGENT_REFUSED_PREFIX}{reason}"));
        }
        vec![]
    }

    /// The panel above the input shows the queue of the chat in front: the
    /// session's for the main chat, the subagent's inbox otherwise.
    pub(super) fn active_queue_len(&self) -> usize {
        if self.is_main_chat() {
            return self.queue.panel_len();
        }
        self.chats[self.active_chat]
            .control
            .as_ref()
            .map_or(0, |control| control.len())
    }

    pub(super) fn active_queue_entries(&self) -> Vec<QueueEntry<'_>> {
        if self.is_main_chat() {
            return self.queue.panel_entries();
        }
        let color = theme::current().foreground;
        self.chats[self.active_chat]
            .control
            .as_ref()
            .map_or_else(Vec::new, |control| control.texts())
            .into_iter()
            .map(|text| QueueEntry {
                text: Cow::Owned(text),
                color,
            })
            .collect()
    }

    pub(super) fn pop_active_queue(&mut self) {
        if self.is_main_chat() {
            return self.queue.remove(0);
        }
        if let Some(ref control) = self.chats[self.active_chat].control {
            control.remove(0);
        }
    }

    /// Deferred path: the agent is busy, so park the message and let
    /// `QueueItemConsumed` draw it once the agent picks it up. Returns
    /// false when there is no shared queue, meaning the message was dropped.
    pub(super) fn queue_and_notify(&mut self, msg: QueuedMessage) -> bool {
        let Pending::Shared(ref shared) = self.queue.pending else {
            return false;
        };
        let input = self.build_agent_input(&msg);
        shared.push(QueueItem::Message(QueuedInput {
            text: msg.text,
            input,
            run_id: self.run_id,
            displayed: false,
        }));
        true
    }

    /// Push restored queue items only here, never in `restore_display`: on
    /// load/rewind the display is restored before `respawn` swaps the shared
    /// queue, so pushing earlier would fill a queue that is about to die.
    pub(crate) fn flush_restored_queue(&mut self) {
        // The live queue owns the text from here on, so the recovery
        // snapshot must stop overriding it on save.
        self.recoverable_queue.clear();
        // Read, not taken: the live queue is what the next checkpoint mirrors
        // back into the session, so emptying it here changes nothing on disk.
        for text in self.state.session.meta.queued_messages.clone() {
            self.queue_and_notify(QueuedMessage {
                text,
                images: Vec::new(),
            });
        }
    }

    /// A queued compaction looks like running work to Esc and the status bar.
    pub(crate) fn mark_compacting(&mut self) {
        self.status = Status::Streaming;
    }

    pub(super) fn queue_compact(&mut self, instructions: Option<String>) {
        let Pending::Shared(ref shared) = self.queue.pending else {
            return;
        };
        shared.push(QueueItem::Compact(Compaction {
            run_id: self.run_id,
            trigger: CompactTrigger::Manual(instructions),
            workflow: self.state.workflow,
        }));
    }

    /// Agent reached a deferred message: time to draw the bubble. Restored
    /// queue items start runs without `start_run`, so this is where the app
    /// learns the agent is busy. Immediate-dispatch items skip this event,
    /// so no dedup needed.
    pub(super) fn on_queue_item_consumed(&mut self, text: String, images: Vec<ImageSource>) {
        self.plan_answers.yield_to_run();
        self.status = Status::Streaming;
        self.main_chat().show_user_message(text, images);
    }

    /// Immediate path: kick off the agent and draw the bubble in the same
    /// frame, so the user sees their message land where it will stay.
    pub(super) fn start_from_queue(&mut self, msg: &QueuedMessage) -> Vec<Action> {
        let input = self.build_agent_input(msg);
        self.start_run(input, msg.text.clone())
    }

    pub(crate) fn start_woken_run(&mut self) -> Vec<Action> {
        if !self.takes_wake() {
            return Vec::new();
        }
        let preamble = self
            .live_mailbox()
            .map(SessionMailbox::claim_wake)
            .unwrap_or_default();
        if preamble.is_empty() {
            return Vec::new();
        }
        self.start_mailbox_run(preamble)
    }

    pub(super) fn start_mailbox_run(
        &mut self,
        preamble: Vec<maki_providers::Message>,
    ) -> Vec<Action> {
        let mut input = self.build_agent_input(&QueuedMessage {
            text: String::new(),
            images: Vec::new(),
        });
        input.preamble = preamble;
        self.start_run(input, String::new())
    }

    /// The one place a fresh run starts: every path that emits
    /// `Action::SendMessage` must go through here so `run_id` bumps exactly
    /// once per run.
    pub(super) fn start_run(&mut self, input: AgentInput, display: String) -> Vec<Action> {
        self.plan_answers.yield_to_run();
        self.run_id += 1;
        self.clear_exit_request();
        // New work supersedes text held for recovery after an agent error.
        self.recoverable_queue.clear();
        self.status = Status::Streaming;
        if !display.is_empty() || !input.images.is_empty() {
            self.main_chat()
                .show_user_message(display, input.images.clone());
        }
        vec![Action::SendMessage(Box::new(input))]
    }
}
