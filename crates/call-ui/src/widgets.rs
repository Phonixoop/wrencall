//! Small UI building blocks: buttons and the paste-oriented code input.
//!
//! The code input is deliberately minimal: one editable line whose purpose is
//! to receive a (long) pasted call code. It accepts the characters that can
//! appear in a WrenCall code (base64url: letters, digits, `-`, `_`), backspace
//! and Ctrl+V paste; everything else is ignored.

use gpui::prelude::*;
use gpui::{
    div, px, rgb, AnyElement, Div, ElementId, KeyDownEvent, Modifiers, SharedString, Stateful,
};

/// Palette shared by all screens.
pub mod colors {
    pub const WINDOW_BG: u32 = 0x0f1115;
    pub const CARD_BG: u32 = 0x171a21;
    pub const CARD_BORDER: u32 = 0x262b36;
    pub const INPUT_BG: u32 = 0x10131a;
    pub const TEXT: u32 = 0xe5e7eb;
    pub const TEXT_MUTED: u32 = 0x8b93a1;
    pub const ACCENT: u32 = 0x3b82f6;
    pub const ACCENT_HOVER: u32 = 0x2f6fd8;
    pub const GREEN: u32 = 0x22c55e;
    pub const GREEN_HOVER: u32 = 0x1da551;
    pub const RED: u32 = 0xef4444;
    pub const RED_HOVER: u32 = 0xd13c3c;
    pub const SEGMENT_OFF: u32 = 0x2a2f3a;
}

/// A clickable button. Returns a stateful `Div`; attach `.on_click(...)` to it.
/// The `id` must be unique among the rendered siblings.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    bg: u32,
    hover_bg: u32,
) -> Stateful<Div> {
    div()
        .id(id)
        .px_4()
        .py_2()
        .rounded_md()
        .bg(rgb(bg))
        .text_color(rgb(0xffffff))
        .text_size(px(14.))
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)))
        .child(label.into())
}

/// A titled card container.
pub fn card(title: &str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .w_full()
        .p_4()
        .rounded_lg()
        .bg(rgb(colors::CARD_BG))
        .border_1()
        .border_color(rgb(colors::CARD_BORDER))
        .child(
            div()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_MUTED))
                .child(SharedString::from(title.to_string())),
        )
}

/// The one-line code input.
pub struct CodeInput {
    pub text: String,
}

/// Codes can reach a few thousand characters; anything beyond this is a typo
/// or a paste accident.
const MAX_CODE_LEN: usize = 24_000;

impl CodeInput {
    pub fn new() -> Self {
        Self { text: String::new() }
    }

    pub fn clear(&mut self) {
        self.text.clear();
    }

    pub fn trimmed(&self) -> String {
        self.text.chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// Paste text, stripping whitespace (chat apps love to wrap lines).
    pub fn paste(&mut self, text: &str) {
        let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let room = MAX_CODE_LEN.saturating_sub(self.text.len());
        self.text.push_str(&cleaned[..room.min(cleaned.len())]);
    }

    /// Handle a key press; returns true if the event was consumed.
    /// Accepts base64url characters and backspace.
    pub fn handle_key(&mut self, event: &KeyDownEvent) -> bool {
        let key = event.keystroke.key.as_str();
        let shift = event.keystroke.modifiers.shift;

        match key {
            "backspace" => {
                self.text.pop();
                return true;
            }
            "minus" => {
                self.text.push(if shift { '_' } else { '-' });
                return true;
            }
            single if single.len() == 1 => {
                let c = single.chars().next().expect("len == 1 checked");
                let c = if shift { c.to_ascii_uppercase() } else { c };
                if c.is_ascii_alphanumeric() {
                    self.text.push(c);
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    /// Paste shortcut: Ctrl+V (or Cmd+V for macOS users of this codebase).
    pub fn wants_paste(event: &KeyDownEvent) -> bool {
        let Modifiers {
            control, platform, ..
        } = event.keystroke.modifiers;
        (control || platform) && event.keystroke.key == "v"
    }

    /// Render the field with a block caret.
    pub fn render(&self, placeholder: &str) -> AnyElement {
        let text = if self.text.is_empty() {
            placeholder.to_string()
        } else {
            self.text.clone()
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(colors::INPUT_BG))
            .border_1()
            .border_color(rgb(colors::CARD_BORDER))
            .text_size(px(12.))
            .text_color(if self.text.is_empty() {
                rgb(colors::TEXT_MUTED)
            } else {
                rgb(colors::TEXT)
            })
            .gap_1()
            .child(div().overflow_hidden().child(SharedString::from(text)))
            .child(
                // Caret block.
                div()
                    .w_1()
                    .h_4()
                    .flex_none()
                    .bg(rgb(colors::ACCENT)),
            )
    }
}
