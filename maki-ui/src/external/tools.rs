use maki_agent::AgentEvent;
use maki_agent::external::MAX_TOOL_ID_BYTES;
use maki_storage::id::MakiId;

use super::{App, TOOL_LABEL_LIMIT, TOOL_LIMIT};
use crate::components::ToolStatus;
use crate::components::messages::MessagesPanel;

const MAX_LOCATIONS: usize = 32;
const UNCONFIRMED: &str = "unconfirmed";
const SEPARATOR: &str = "  ";

pub(super) struct ToolRow {
    remote: String,
    key: String,
    pub label: String,
    status: ToolStatus,
    project: bool,
}

fn label(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(TOOL_LABEL_LIMIT)
        .collect()
}

fn status(state: &str) -> ToolStatus {
    match state {
        "completed" => ToolStatus::Success,
        "failed" => ToolStatus::Error,
        "pending" | "in_progress" => ToolStatus::InProgress,
        _ => ToolStatus::Unconfirmed,
    }
}

impl ToolRow {
    pub(super) fn restore(
        messages: &mut MessagesPanel,
        name: &str,
        labels: &[String],
    ) -> Vec<Self> {
        labels
            .iter()
            .take(TOOL_LIMIT)
            .enumerate()
            .map(|(index, summary)| {
                let key = format!("saved-{index}");
                let label = summary
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(TOOL_LABEL_LIMIT + UNCONFIRMED.len() + SEPARATOR.len())
                    .collect::<String>();
                let status = match label.rsplit_once(SEPARATOR).map(|(_, state)| status(state)) {
                    Some(ToolStatus::Success) => ToolStatus::Success,
                    Some(ToolStatus::Error) => ToolStatus::Error,
                    _ => ToolStatus::Unconfirmed,
                };
                messages.tool_pending(key.clone(), name);
                messages.report_tool(&key, &label, status, None);
                Self {
                    remote: String::new(),
                    key,
                    label,
                    status,
                    project: false,
                }
            })
            .collect()
    }

    pub(super) fn finish(&mut self, messages: &mut MessagesPanel) {
        if self.status == ToolStatus::InProgress {
            if let Some((title, _)) = self.label.rsplit_once(SEPARATOR) {
                self.label.truncate(title.len());
            }
            self.label.push_str(SEPARATOR);
            self.label.push_str(UNCONFIRMED);
            self.status = ToolStatus::Unconfirmed;
            if self.project {
                messages.settle_tool(&self.key, self.status);
            } else {
                messages.report_tool(&self.key, &self.label, self.status, None);
            }
        }
    }
}

impl App {
    pub(super) fn project_tool(&mut self, event: AgentEvent) {
        let Some(key) = event.tool_row_id() else {
            return;
        };
        let Some(row) = self
            .state
            .cli_mut()
            .tools
            .iter_mut()
            .find(|row| row.key == key)
        else {
            return;
        };
        if let AgentEvent::ToolDone(done) = &event {
            let state = if done.is_error { "failed" } else { "completed" };
            row.status = status(state);
            row.label = format!("{}{SEPARATOR}{state}", done.tool);
            // Invalid arguments and denied input hooks finish before ToolStart.
            if !row.project {
                self.chats[0]
                    .messages_panel
                    .report_tool(key, &row.label, row.status, None);
            }
        }
        row.project = true;
        self.chats[0].handle_event(event);
    }

    pub(super) fn report_tool(
        &mut self,
        id: String,
        key: MakiId,
        title: &str,
        state: &str,
        locations: Option<Vec<String>>,
    ) {
        if id.is_empty() || id.len() > MAX_TOOL_ID_BYTES {
            return;
        }
        let messages = &mut self.chats[0].messages_panel;
        let cli = self.state.cli();
        let index = if let Some(index) = cli.tools.iter().position(|row| row.remote == id) {
            index
        } else {
            let key = key.to_string();
            messages.tool_pending(key.clone(), cli.tool_source());
            let tools = &mut self.state.cli_mut().tools;
            // Keep active rows addressable. Finished rows stay in the messages panel.
            if tools.len() >= TOOL_LIMIT
                && let Some(old) = tools
                    .iter()
                    .position(|row| matches!(row.status, ToolStatus::Success | ToolStatus::Error))
            {
                tools.remove(old);
            }
            let index = tools.len();
            tools.push(ToolRow {
                remote: id,
                key,
                label: String::new(),
                status: ToolStatus::InProgress,
                project: false,
            });
            index
        };
        let row = &mut self.state.cli_mut().tools[index];
        if row.project || matches!(row.status, ToolStatus::Success | ToolStatus::Error) {
            return;
        }
        row.status = status(state);
        let state = if row.status == ToolStatus::Unconfirmed {
            UNCONFIRMED
        } else {
            state
        };
        row.label = format!("{}{SEPARATOR}{state}", label(title));
        let body = locations.map(|paths| {
            paths
                .into_iter()
                .take(MAX_LOCATIONS)
                .filter(|path| {
                    !path.is_empty()
                        && !path.starts_with('/')
                        && !path.split('/').any(|part| part == "..")
                        && !path.contains(char::is_control)
                })
                .map(|path| label(&path))
                .collect::<Vec<_>>()
                .join("\n")
        });
        messages.report_tool(&row.key, &row.label, row.status, body.as_deref());
    }

    pub(super) fn show_tools(&mut self) {
        if let Some(first) = self.state.cli().tools.first() {
            self.chats[0].messages_panel.scroll_to_tool(&first.key);
        } else {
            self.state.cli_mut().notice = "No tools reported for this turn".into();
        }
    }
}
