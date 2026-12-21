use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Text};
use ratatui::widgets::Paragraph;

use crate::components::form::{FORM_WRAP, render_form};
use crate::components::hint_line;
use crate::components::keybindings::key;
use crate::theme;

const TITLE: &str = " Review changes ";
const RESIZE: &str = "Resize to see the full selection or press Esc to cancel";
const IMPORT_HINTS: &[(&str, &str)] = &[
    (key::CONFIRM_EXTERNAL.label, "Approve once"),
    ("Esc", "Decline"),
    ("↑ ↓", "Scroll command"),
];
const DISCARD_HINTS: &[(&str, &str)] =
    &[(key::CONFIRM_EXTERNAL.label, "Dismiss"), ("Esc", "Cancel")];

pub(super) fn command_text(command: &str) -> String {
    let mut result = String::with_capacity(command.len());
    for ch in command.chars() {
        match ch {
            '\n' | '\'' | '"' => result.push(ch),
            _ => result.extend(ch.escape_debug()),
        }
    }
    result
}

pub(super) fn show(
    frame: &mut Frame<'_>,
    area: Rect,
    summary: &str,
    command: Option<(&str, &mut u16)>,
    input_ready: bool,
) -> bool {
    let t = theme::current();
    let inner = render_form(&t, TITLE, frame, area, Vec::new(), (0, 0));
    let mut details = Text::from(summary);
    details.push_line(if !input_ready {
        hint_line(&[("Esc", "Cancel")])
    } else if command.is_some() {
        hint_line(IMPORT_HINTS)
    } else {
        hint_line(DISCARD_HINTS)
    });
    let details = Paragraph::new(details).wrap(FORM_WRAP);
    let rows = details.line_count(inner.width);
    if usize::from(inner.width) < TITLE.len() || rows > usize::from(inner.height) {
        frame.render_widget(Paragraph::new(RESIZE).wrap(FORM_WRAP), inner);
        return false;
    }
    let rows = rows as u16;
    if let Some((command, scroll)) = command {
        let body = Paragraph::new(command).wrap(FORM_WRAP);
        let height = inner.height.saturating_sub(rows + 1);
        let Ok(total) = u16::try_from(body.line_count(inner.width)) else {
            frame.render_widget(
                Paragraph::new("Command too long to review safely").wrap(FORM_WRAP),
                inner,
            );
            return false;
        };
        *scroll = (*scroll).min(total.saturating_sub(height));
        let end = scroll.saturating_add(height).min(total);
        let label = Line::styled(
            format!(
                "Command (escaped) {}–{end}/{total}",
                usize::from(*scroll) + 1
            ),
            t.tool_dim,
        );
        if height == 0 || total == 0 || label.width() > usize::from(inner.width) {
            frame.render_widget(Paragraph::new(RESIZE).wrap(FORM_WRAP), inner);
            return false;
        }
        let y = inner.y + rows;
        frame.render_widget(label, Rect::new(inner.x, y, inner.width, 1));
        frame.render_widget(
            body.scroll((*scroll, 0)),
            Rect::new(inner.x, y + 1, inner.width, height),
        );
    }
    frame.render_widget(
        details,
        Rect {
            height: rows,
            ..inner
        },
    );
    input_ready
}
