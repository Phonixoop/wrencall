//! Rendering for `AppState`: the Discord-shaped three-column shell plus the
//! per-phase call screens.
//!
//! Layout is plain flexbox — guild rail, channel sidebar, main pane — stacked
//! in a single `flex_row`. No absolute positioning and no animations.

use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    div, px, rgb, ClickEvent, Context, Div, ElementId, FontWeight, IntoElement, KeyDownEvent,
    KeyUpEvent, Render, SharedString, Stateful, Window,
};

use super::{AppState, Phase, UpdateStatus};
use crate::widgets::{button, caption, card, colors, ButtonStyle};

impl Render for AppState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Focus handling: the first paint focuses the root (so key events have a
        // dispatch target). On the screens that accept typing we then move focus
        // to the code field, but only while the root itself holds focus — a click
        // on a button/input has already moved focus and must not be overridden.
        let wants_text = matches!(self.phase, Phase::Idle | Phase::Created { .. });
        if !self.focused_once {
            self.focused_once = true;
            self.focus.focus(window);
        } else if wants_text && self.focus.is_focused(window) {
            self.input_focus.focus(window);
        } else if window.focused(cx).is_none() {
            self.focus.focus(window);
        }
        let input_focused = self.input_focus.is_focused(window);

        let body = match &self.phase {
            Phase::Idle => self.render_idle(input_focused, cx).into_any_element(),
            Phase::Preparing => self
                .render_connecting(
                    "Preparing…",
                    "Reading the code and opening a direct path.",
                    cx,
                )
                .into_any_element(),
            Phase::Created { code } => self.render_created(code, input_focused, cx).into_any_element(),
            Phase::Joining { reply } => self.render_joining(reply, cx).into_any_element(),
            Phase::Connecting => self
                .render_connecting(
                    "Connecting…",
                    "Trying to punch a direct path… this can take up to 30 seconds.",
                    cx,
                )
                .into_any_element(),
            Phase::InCall { started } => self.render_in_call(*started, cx).into_any_element(),
        };

        let error = self.error.clone().map(SharedString::from);
        let status = self.status.clone();
        let header_text = self.status.clone();

        div()
            .id("root")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_key_down(event, window, cx);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                this.on_key_up(event, window, cx);
            }))
            .size_full()
            .flex()
            .flex_row()
            .bg(rgb(colors::APP_BG))
            .text_color(rgb(colors::TEXT))
            .font_family(".SystemUIFont")
            .child(self.render_guild_rail())
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(render_channel_header(header_text))
                    .child(
                        div()
                            .id("main-scroll")
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .p_6()
                            .child(div().w_full().max_w(px(760.)).child(body)),
                    )
                    .child(render_footer(error, status)),
            )
    }
}

impl AppState {
    // ---- Shell ---------------------------------------------------------

    /// Far-left guild rail: logo tile, divider, and the local-user avatar.
    fn render_guild_rail(&self) -> impl IntoElement {
        div()
            .w(px(72.))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .pt_3()
            .pb_3()
            .bg(rgb(colors::APP_RAIL))
            .child(
                div()
                    .w_12()
                    .h_12()
                    .rounded_2xl()
                    .bg(rgb(colors::ACCENT))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(colors::ON_ACCENT))
                    .child("W"),
            )
            .child(div().w_8().h(px(1.)).bg(rgb(colors::DIVIDER)))
            .child(
                div()
                    .w_12()
                    .h_12()
                    .rounded_2xl()
                    .bg(rgb(colors::SIDEBAR_ACTIVE))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(colors::TEXT))
                    .child("WC"),
            )
    }

    /// Channel sidebar: server header, channel list, and the user dock.
    fn render_sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        let (status_line, connected) = match &self.phase {
            Phase::InCall { started } => (
                SharedString::from(format!(
                    "Connected · {}",
                    AppState::format_duration(*started)
                )),
                true,
            ),
            Phase::Connecting | Phase::Preparing => ("Connecting…".into(), false),
            _ => ("Idle".into(), false),
        };

        div()
            .w(px(240.))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(colors::SIDEBAR))
            .border_r_1()
            .border_color(rgb(colors::DIVIDER))
            .child(
                div()
                    .h(px(72.))
                    .flex_shrink_0()
                    .px_4()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(rgb(colors::DIVIDER))
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("WrenCall"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_2()
                    .pt_4()
                    .child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(colors::TEXT_MUTED))
                            .child("VOICE CHANNELS"),
                    )
                    .child(channel_row("channel-general", "general", true))
                    .child(channel_row("channel-direct", "direct-calls", false)),
            )
            .child(self.render_update_panel(cx))
            .child(
                div()
                    .h(px(52.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .bg(rgb(colors::APP_RAIL))
                    .border_t_1()
                    .border_color(rgb(colors::DIVIDER))
                    .child(
                        div()
                            .w_8()
                            .h_8()
                            .flex_none()
                            .rounded_full()
                            .bg(rgb(colors::ACCENT))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(colors::ON_ACCENT))
                            .child("WC"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(colors::TEXT))
                                    .child("You"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(12.))
                                    .text_color(rgb(colors::TEXT_MUTED))
                                    .child(div().w_1().h_1().rounded_full().bg(rgb(if connected {
                                        colors::GREEN
                                    } else {
                                        colors::TEXT_MUTED
                                    })))
                                    .child(div().min_w_0().truncate().child(status_line)),
                            ),
                    )
                    .child(dock_toggle(
                        "dock-mute",
                        "MIC",
                        self.muted,
                        colors::DANGER,
                        cx.listener(|this, _: &ClickEvent, _window, cx| this.toggle_mute(cx)),
                    ))
                    .child(dock_toggle(
                        "dock-ptt",
                        "PTT",
                        self.ptt_enabled,
                        colors::ACCENT,
                        cx.listener(|this, _: &ClickEvent, _window, cx| this.toggle_ptt(cx)),
                    )),
            )
    }

    // ---- Screens -------------------------------------------------------

    /// Update controls, pinned just above the user dock — the same slot where
    /// Discord keeps account-level actions. It stays visible no matter how far
    /// the channel list scrolls, and it does not compete with the main footer,
    /// which belongs to the call status/error line.
    fn render_update_panel(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut panel = div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_2()
            .pt_2()
            .pb_3();

        match &self.update_status {
            UpdateStatus::Idle => {
                panel = panel.child(update_link("Check for updates", cx.listener(
                    |this, _: &ClickEvent, _window, cx| this.check_for_updates(cx),
                )));
            }
            UpdateStatus::Checking => {
                panel = panel.child(muted_line("Checking for updates…"));
            }
            UpdateStatus::Available(info) => {
                let version = SharedString::from(info.version.clone());
                panel = panel
                    .child(
                        div()
                            .px_1()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(colors::TEXT))
                            .child(SharedString::from(format!("Version {version} is available"))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                button("update-download", "Update", ButtonStyle::Primary).on_press(
                                    cx.listener(|this, _: &(), _window, cx| {
                                        this.start_update_download(cx)
                                    }),
                                ),
                            )
                            .child(update_link("Later", cx.listener(
                                |this, _: &ClickEvent, _window, cx| this.dismiss_update(cx),
                            ))),
                    );
            }
            UpdateStatus::UpToDate => {
                panel = panel
                    .child(muted_line(format!(
                        "You're up to date (v{})",
                        crate::update::current_version()
                    )))
                    .child(update_link("Check again", cx.listener(
                        |this, _: &ClickEvent, _window, cx| this.check_for_updates(cx),
                    )));
            }
            UpdateStatus::Downloading(pct) => {
                let percent = (pct.clamp(0.0, 1.0) * 100.0).round() as u32;
                panel = panel.child(muted_line(format!("Downloading… {percent}%")));
            }
            UpdateStatus::Ready => {
                panel = panel
                    .child(
                        div()
                            .px_1()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(colors::GREEN))
                            .child("Restart to finish update"),
                    )
                    .child(
                        button("update-restart", "Restart", ButtonStyle::Primary).on_press(
                            cx.listener(|this, _: &(), _window, cx| {
                                this.apply_update_and_restart(cx)
                            }),
                        ),
                    );
            }
            UpdateStatus::Error(msg) => {
                panel = panel
                    .child(
                        div()
                            .px_1()
                            .text_size(px(12.))
                            .text_color(rgb(colors::DANGER))
                            .child(SharedString::from(msg.clone())),
                    )
                    .child(update_link("Try again", cx.listener(
                        |this, _: &ClickEvent, _window, cx| this.check_for_updates(cx),
                    )));
            }
        }

        panel
    }

    fn render_idle(&self, input_focused: bool, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .pt_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Welcome to WrenCall"),
                    )
                    .child(caption(
                        "Serverless, peer-to-peer voice. Start a call and send the code, or paste one a friend sent you.",
                    )),
            )
            .child(
                card("CREATE A CALL")
                    .child(caption("Generate a code, send it over any chat, then paste the reply you get back."))
                    .child(
                        button("create", "Create call code", ButtonStyle::Primary).on_press(
                            cx.listener(|this, _: &(), _window, cx| this.create_call(cx)),
                        ),
                    ),
            )
            .child(
                card("JOIN A CALL")
                    .child(caption("Use the code your friend copied for you."))
                    .child(
                        self.input
                            .render("Paste the call code (Ctrl+V)", input_focused)
                            .track_focus(&self.input_focus),
                    )
                    .child(
                        button("join", "Join call", ButtonStyle::Success)
                            .disabled(self.input.trimmed().is_empty())
                            .on_press(cx.listener(|this, _: &(), _window, cx| this.join_call(cx))),
                    ),
            )
    }

    fn render_created(
        &self,
        code: &str,
        input_focused: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let code_text = SharedString::from(code.to_owned());
        let copied = code_text.clone();

        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(
                card("STEP 1 — SEND THIS CODE")
                    .child(code_block(code_text))
                    .child(
                        button("copy-code", "Copy code", ButtonStyle::Primary).on_press(
                            cx.listener(move |this, _: &(), _window, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copied.to_string(),
                                ));
                                this.status = "Copied. Send it to your friend.".into();
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .child(
                card("STEP 2 — PASTE YOUR FRIEND'S REPLY")
                    .child(
                        self.input
                            .render("Paste the reply code (Ctrl+V)", input_focused)
                            .track_focus(&self.input_focus),
                    )
                    .child(
                        button("connect", "Connect", ButtonStyle::Success)
                            .disabled(self.input.trimmed().is_empty())
                            .on_press(cx.listener(|this, _: &(), _window, cx| {
                                this.connect_with_reply(cx)
                            })),
                    ),
            )
            .child(cancel_button(cx))
    }

    fn render_joining(&self, reply: &str, cx: &Context<Self>) -> impl IntoElement {
        let reply_text = SharedString::from(reply.to_owned());
        let copied = reply_text.clone();

        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(
                card("SEND THIS REPLY CODE BACK")
                    .child(code_block(reply_text))
                    .child(
                        button("copy-reply", "Copy reply code", ButtonStyle::Primary).on_press(
                            cx.listener(move |this, _: &(), _window, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copied.to_string(),
                                ));
                                this.status = "Copied. Send it back to your friend.".into();
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .child(card("WAITING").child(caption(
                "As soon as your friend pastes this reply, the call connects.",
            )))
            .child(cancel_button(cx))
    }

    fn render_connecting(&self, title: &str, message: &str, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .pt_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(colors::TEXT))
                            .child(SharedString::from(title.to_owned())),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(rgb(colors::TEXT_MUTED))
                            .child(SharedString::from(message.to_owned())),
                    ),
            )
            .child(div().flex().justify_center().child(cancel_button(cx)))
    }

    fn render_in_call(&self, started: Instant, cx: &Context<Self>) -> impl IntoElement {
        let duration = SharedString::from(AppState::format_duration(started));

        let status_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().w_2().h_2().rounded_full().bg(rgb(colors::GREEN)))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(colors::GREEN))
                    .child("Connected"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .font_family("Consolas")
                    .text_size(px(13.))
                    .text_color(rgb(colors::TEXT_MUTED))
                    .child(duration),
            );

        let mute_label = if self.muted { "Unmute" } else { "Mute" };
        let mute_style = if self.muted { ButtonStyle::DangerTint } else { ButtonStyle::Secondary };
        let ptt_label = if self.ptt_enabled {
            "Push-to-talk: on (hold V)"
        } else {
            "Push-to-talk: off"
        };
        let ptt_style = if self.ptt_enabled { ButtonStyle::Primary } else { ButtonStyle::Secondary };

        let control_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                button("mute", mute_label, mute_style)
                    .on_press(cx.listener(|this, _: &(), _window, cx| this.toggle_mute(cx))),
            )
            .child(
                button("ptt", ptt_label, ptt_style)
                    .on_press(cx.listener(|this, _: &(), _window, cx| this.toggle_ptt(cx))),
            );

        let mut segments = div().flex().flex_row().items_center().gap_1();
        for i in 1..=10u32 {
            let color = if i <= self.volume_steps { colors::ACCENT } else { colors::SEGMENT_OFF };
            segments = segments.child(
                div()
                    .id(("volume", i as usize))
                    .w(px(20.))
                    .h(px(16.))
                    .rounded_sm()
                    .bg(rgb(color))
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.85))
                    .on_click(
                        cx.listener(move |this, _: &ClickEvent, _window, cx| {
                            this.set_volume_steps(i, cx);
                        }),
                    ),
            );
        }

        let volume_card = card("SPEAKER VOLUME").child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(segments)
                .child(
                    div()
                        .font_family("Consolas")
                        .text_size(px(12.))
                        .text_color(rgb(colors::TEXT_MUTED))
                        .child(SharedString::from(format!(
                            "{}%",
                            (self.volume * 100.0) as u32
                        ))),
                ),
        );

        let mic_name = if self.mic_active.is_empty() {
            "System default".to_owned()
        } else {
            self.mic_active.clone()
        };
        let speaker_name = if self.speaker_active.is_empty() {
            "System default".to_owned()
        } else {
            self.speaker_active.clone()
        };

        let devices_card = card("DEVICES")
            .child(self.device_row("mic", "Mic", &mic_name, true, cx))
            .child(self.device_row("speaker", "Speaker", &speaker_name, false, cx));

        div()
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .w_full()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(colors::CARD_BG))
                    .child(status_row)
                    .child(control_bar),
            )
            .child(volume_card)
            .child(devices_card)
            .child(
                div().flex().justify_end().child(
                    button("hangup", "Hang up", ButtonStyle::Danger)
                        .on_press(cx.listener(|this, _: &(), _window, cx| this.hang_up(cx))),
                ),
            )
    }

    fn device_row(
        &self,
        id_prefix: &'static str,
        label: &'static str,
        current: &str,
        is_input: bool,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(64.))
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_MUTED))
                    .child(label),
            )
            .child(ghost_button((id_prefix, 0usize), "◀").on_click(cx.listener(
                move |this, _: &ClickEvent, _window, cx| {
                    if is_input {
                        this.cycle_input_device(-1, cx);
                    } else {
                        this.cycle_output_device(-1, cx);
                    }
                },
            )))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT))
                    .child(SharedString::from(current.to_owned())),
            )
            .child(ghost_button((id_prefix, 1usize), "▶").on_click(cx.listener(
                move |this, _: &ClickEvent, _window, cx| {
                    if is_input {
                        this.cycle_input_device(1, cx);
                    } else {
                        this.cycle_output_device(1, cx);
                    }
                },
            )))
    }
}

// ---- Small building blocks --------------------------------------------

/// A small ghost button: borderless text that gains a surface on hover.
fn update_link(
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let label = label.into();
    div()
        .id(SharedString::from(format!("link-{label}")))
        .flex_none()
        .px_2()
        .py(px(3.))
        .rounded_sm()
        .text_size(px(12.))
        .text_color(rgb(colors::TEXT_MUTED))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(colors::SIDEBAR_HOVER)).text_color(rgb(colors::TEXT)))
        .child(label)
        .on_click(on_click)
}

/// A muted status line used by the update panel.
fn muted_line(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .px_1()
        .text_size(px(12.))
        .text_color(rgb(colors::TEXT_MUTED))
        .child(text.into())
}

fn render_channel_header(status: SharedString) -> impl IntoElement {
    div()
        .h(px(48.))
        .flex_shrink_0()
        .px_4()
        .flex()
        .items_center()
        .gap_2()
        .border_b_1()
        .border_color(rgb(colors::DIVIDER))
        .child(
            div()
                .text_size(px(16.))
                .text_color(rgb(colors::TEXT_MUTED))
                .child("#"),
        )
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("general"),
        )
        .child(div().w(px(1.)).h(px(20.)).bg(rgb(colors::DIVIDER)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .text_color(rgb(colors::TEXT_MUTED))
                .child(status),
        )}

fn render_footer(error: Option<SharedString>, status: SharedString) -> impl IntoElement {
    let mut footer = div()
        .flex_shrink_0()
        .px_4()
        .py_2()
        .border_t_1()
        .border_color(rgb(colors::DIVIDER))
        .flex()
        .items_center()
        .gap_1();
    if let Some(err) = error {
        footer = footer.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .text_color(rgb(colors::DANGER))
                .child(err),
        );
    } else {
        footer = footer.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .text_color(rgb(colors::TEXT_MUTED))
                .child(status),
        );
    }
    footer
}

/// One inert channel row; the selected one gets Discord's active surface.
fn channel_row(id: &'static str, label: &'static str, selected: bool) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .h(px(34.))
        .px_2()
        .rounded_sm()
        .text_size(px(13.))
        .cursor_pointer()
        .when(selected, |s| {
            s.bg(rgb(colors::SIDEBAR_ACTIVE)).text_color(rgb(colors::TEXT))
        })
        .when(!selected, |s| {
            s.text_color(rgb(colors::TEXT_MUTED))
                .hover(|s| s.bg(rgb(colors::SIDEBAR_HOVER)).text_color(rgb(colors::TEXT)))
        })
        .child(
            div()
                .flex_shrink_0()
                .text_color(rgb(if selected { colors::TEXT } else { colors::TEXT_MUTED }))
                .child("#"),
        )
        .child(div().min_w_0().truncate().child(label))
}

/// Compact 32px square ghost toggle for the user dock.
fn dock_toggle(
    id: &'static str,
    glyph: &'static str,
    active: bool,
    active_bg: u32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .w_8()
        .h_8()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .when(active, |s| s.bg(rgb(active_bg)).text_color(rgb(colors::ON_ACCENT)))
        .when(!active, |s| {
            s.bg(rgb(colors::SIDEBAR_HOVER))
                .text_color(rgb(colors::TEXT_MUTED))
                .hover(|s| s.bg(rgb(colors::SIDEBAR_ACTIVE)).text_color(rgb(colors::TEXT)))
        })
        .child(glyph)
        .on_click(on_click)
}

fn ghost_button(id: impl Into<ElementId>, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .w_7()
        .h_7()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .bg(rgb(colors::SIDEBAR_HOVER))
        .text_size(px(11.))
        .text_color(rgb(colors::TEXT))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(colors::SIDEBAR_ACTIVE)))
        .child(label)
}

fn cancel_button(cx: &Context<AppState>) -> impl IntoElement {
    div().flex().child(
        button("back", "Back", ButtonStyle::Secondary)
            .on_press(cx.listener(|this, _: &(), _window, cx| this.cancel(cx))),
    )
}

/// Long signaling codes: monospace, muted, height-bounded, never widening the card.
fn code_block(code: SharedString) -> Div {
    div()
        .w_full()
        .min_w_0()
        .max_h(px(88.))
        .overflow_hidden()
        .p_2()
        .rounded_sm()
        .bg(rgb(colors::INPUT_BG))
        .font_family("Consolas")
        .text_size(px(12.))
        .text_color(rgb(colors::TEXT_MUTED))
        .child(code)
}
