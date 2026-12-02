//! Shared visual controls and the paste-oriented signaling field.
//!
//! Styled after Discord's dark theme: a 4px spacing grid, 8px radii on
//! buttons/cards, 4px on inputs, and the blurple accent for primary actions.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    div, px, rgb, App, Div, ElementId, FontWeight, KeyDownEvent, SharedString, Stateful,
    StyleRefinement, Window,
};

/// Discord dark-theme palette.
pub mod colors {
    /// Main chat surface.
    pub const APP_BG: u32 = 0x313338;
    /// Far-left guild rail and the user dock strip.
    pub const APP_RAIL: u32 = 0x1E1F22;
    /// Channel sidebar (also the raised card surface).
    pub const SIDEBAR: u32 = 0x2B2D31;
    pub const CARD_BG: u32 = SIDEBAR;
    pub const SIDEBAR_HOVER: u32 = 0x35373C;
    pub const SIDEBAR_ACTIVE: u32 = 0x404249;
    /// Inputs sit darker than the surface they live on.
    pub const INPUT_BG: u32 = 0x1E1F22;
    /// Discord separates with darker lines, not lighter ones.
    pub const DIVIDER: u32 = 0x1F2023;
    pub const TEXT: u32 = 0xF2F3F5;
    pub const TEXT_MUTED: u32 = 0x949BA4;
    pub const ON_ACCENT: u32 = 0xFFFFFF;
    pub const ACCENT: u32 = 0x5865F2;
    pub const ACCENT_HOVER: u32 = 0x4752C4;
    pub const GREEN: u32 = 0x23A55A;
    pub const GREEN_HOVER: u32 = 0x1E8E4E;
    pub const DANGER: u32 = 0xDA373C;
    pub const DANGER_HOVER: u32 = 0xC02C31;
    pub const SEGMENT_OFF: u32 = 0x35373C;
}

#[derive(Clone, Copy)]
pub enum ButtonStyle {
    Primary,
    Secondary,
    Success,
    /// Secondary surface with red text — Discord's "muted" look.
    DangerTint,
    Danger,
}

type PressHandler = Rc<dyn Fn(&(), &mut Window, &mut App)>;

#[derive(IntoElement)]
pub struct Button {
    base: Stateful<Div>,
    style: ButtonStyle,
    label: SharedString,
    disabled: bool,
    on_press: Option<PressHandler>,
}

pub fn button(id: impl Into<ElementId>, label: impl Into<SharedString>, style: ButtonStyle) -> Button {
    Button { base: div().id(id), style, label: label.into(), disabled: false, on_press: None }
}

impl Button {
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_press = Some(Rc::new(handler));
        self
    }
}

impl Styled for Button {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let (bg, hover, text) = match self.style {
            ButtonStyle::Primary => (colors::ACCENT, colors::ACCENT_HOVER, colors::ON_ACCENT),
            ButtonStyle::Secondary => (colors::SIDEBAR_HOVER, colors::SIDEBAR_ACTIVE, colors::TEXT),
            ButtonStyle::Success => (colors::GREEN, colors::GREEN_HOVER, colors::ON_ACCENT),
            ButtonStyle::DangerTint => (colors::SIDEBAR_HOVER, colors::SIDEBAR_ACTIVE, colors::DANGER),
            ButtonStyle::Danger => (colors::DANGER, colors::DANGER_HOVER, colors::ON_ACCENT),
        };
        self.base
            .min_h(px(34.))
            .px_4()
            .py(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_lg()
            .border_2()
            .border_color(rgb(bg))
            .bg(rgb(bg))
            .text_color(rgb(text))
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .when(self.disabled, |s| s.opacity(0.5).cursor_not_allowed())
            .when(!self.disabled, |s| {
                s.focusable()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(hover)))
                    .active(move |s| s.bg(rgb(hover)))
                    .focus(|s| s.border_color(rgb(colors::ACCENT)))
                    .when_some(self.on_press, |s, handler| {
                        let keyboard_handler = Rc::clone(&handler);
                        s.on_click(move |_, window, cx| handler(&(), window, cx))
                            .on_key_down(move |event, window, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    keyboard_handler(&(), window, cx);
                                    cx.stop_propagation();
                                }
                            })
                    })
            })
            .child(self.label)
    }
}

/// A raised Discord-style card: sidebar surface, 8px radius, 16px padding.
pub fn card(title: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .w_full()
        .min_w_0()
        .p_4()
        .rounded_lg()
        .bg(rgb(colors::CARD_BG))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(colors::TEXT_MUTED))
                .child(title.into()),
        )
}

/// A muted body-copy line.
pub fn caption(text: impl Into<SharedString>) -> Div {
    div().text_size(px(13.)).text_color(rgb(colors::TEXT_MUTED)).child(text.into())
}

/// Codes are ASCII; invalid pastes never truncate or overwrite the existing code.
#[derive(Default)]
pub struct CodeInput {
    pub text: String,
    selected: bool,
}

const MAX_CODE_LEN: usize = 24_000;

impl CodeInput {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.selected = false;
    }
    pub fn trimmed(&self) -> String {
        self.text.clone()
    }
    pub fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        if cleaned.is_empty() {
            return Err("The clipboard is empty. Copy a WrenCall code first.");
        }
        if cleaned.len() > MAX_CODE_LEN {
            return Err("This code is too long. Copy the original code again.");
        }
        if !cleaned.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
            return Err("That contains characters outside a WrenCall code. Copy only the code.");
        }
        self.text = cleaned;
        self.selected = false;
        Ok(())
    }
    pub fn handle_key(&mut self, event: &KeyDownEvent) -> bool {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if (modifiers.control || modifiers.platform) && key == "a" {
            self.selected = true;
            return true;
        }
        if modifiers.control || modifiers.platform || modifiers.alt {
            return false;
        }
        if matches!(key, "backspace" | "delete") {
            if self.selected {
                self.clear();
            } else if key == "backspace" {
                self.text.pop();
            }
            return true;
        }
        let character = match key {
            "minus" | "-" => Some(if modifiers.shift { '_' } else { '-' }),
            "_" => Some('_'),
            single if single.len() == 1 => single
                .chars()
                .next()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| if modifiers.shift { c.to_ascii_uppercase() } else { c }),
            _ => None,
        };
        if let Some(c) = character {
            if self.selected {
                self.clear();
            }
            if self.text.len() < MAX_CODE_LEN {
                self.text.push(c);
            }
            return true;
        }
        false
    }
    pub fn wants_paste(event: &KeyDownEvent) -> bool {
        (event.keystroke.modifiers.control || event.keystroke.modifiers.platform)
            && event.keystroke.key == "v"
    }

    /// Discord-style input: darker than the surface, 4px radius, accent border
    /// when focused, monospace 12px code text.
    pub fn render(&self, placeholder: &str, focused: bool) -> Div {
        let preview = if self.text.is_empty() {
            placeholder.to_owned()
        } else if self.text.len() > 46 {
            format!("{}…{}", &self.text[..22], &self.text[self.text.len() - 18..])
        } else {
            self.text.clone()
        };
        div()
            .flex()
            .items_center()
            .min_h(px(40.))
            .w_full()
            .min_w_0()
            .px_3()
            .rounded_sm()
            .bg(rgb(colors::INPUT_BG))
            .border_1()
            .border_color(rgb(if focused { colors::ACCENT } else { colors::DIVIDER }))
            .font_family("Consolas")
            .text_size(px(12.))
            .text_color(rgb(if self.text.is_empty() { colors::TEXT_MUTED } else { colors::TEXT }))
            .when(self.selected && focused, |s| s.bg(rgb(colors::SIDEBAR_HOVER)))
            .child(div().min_w_0().overflow_hidden().truncate().child(preview))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paste_replaces_code_and_removes_chat_whitespace() {
        let mut input = CodeInput::new();
        input.paste("WRENCALL1-old").unwrap();
        input.paste(" WRENCALL1-new\r\n_value ").unwrap();
        assert_eq!(input.trimmed(), "WRENCALL1-new_value");
    }
    #[test]
    fn invalid_or_oversized_paste_preserves_existing_code() {
        let mut input = CodeInput::new();
        input.paste("WRENCALL1-valid").unwrap();
        assert!(input.paste("🐦").is_err());
        assert!(input.paste(&"a".repeat(MAX_CODE_LEN + 1)).is_err());
        assert_eq!(input.trimmed(), "WRENCALL1-valid");
    }
}
