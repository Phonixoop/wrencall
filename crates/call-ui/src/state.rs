//! Application state: screens, session lifecycle, audio lifecycle, key input.
//!
//! Threading model:
//! * GPUI main thread — this struct, rendered each frame.
//! * one `call-net` session thread per call attempt (commands in, events out).
//! * the audio pipeline threads, created on `Connected`, dropped on hang-up.
//!
//! UI ↔ threads communication uses `std::sync::mpsc` for commands (the
//! session thread needs `recv` timeouts for str0m anyway) and
//! `async_channel` for events (so a GPUI async task can `await` them).

use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    div, prelude::*, px, rgb, Context, FocusHandle, KeyDownEvent, KeyUpEvent, Render,
    SharedString, Window,
};

use call_audio::{device_names, AudioCommand, AudioControls, AudioEvent, AudioPipeline, Side};
use call_net::{spawn_session, Command, Event as NetEvent};

use crate::widgets::{button, card, colors, CodeInput};

/// The root view entity.
pub struct AppState {
    focus: FocusHandle,
    phase: Phase,

    // --- session wiring (one session per call attempt) ---
    session: Option<Session>,

    // --- audio (exists only while in a call) ---
    audio: Option<AudioPipeline>,
    controls: Arc<AudioControls>,
    mic_active: String,
    speaker_active: String,

    // --- device lists for the pickers ---
    input_devices: Vec<String>,
    input_idx: usize,
    output_devices: Vec<String>,
    output_idx: usize,

    // --- UI state ---
    input: CodeInput,
    status: SharedString,
    error: Option<SharedString>,
    muted: bool,
    ptt_enabled: bool,
    volume: f32,
    volume_steps: u32,
}

/// What screen the user is on and what data it carries.
enum Phase {
    /// Home: create or join.
    Idle,
    /// A call code was created; waiting for the friend's reply code.
    Created { code: String },
    /// An offer was accepted; a reply code is shown to send back.
    Joining { reply: String },
    /// Reply applied (caller) — ICE in progress.
    Connecting,
    /// Live call.
    InCall { started: Instant },
}

/// One spawned session plus the channel ends the UI keeps.
struct Session {
    commands: Sender<Command>,
    frames_tx: Sender<Vec<u8>>,
    /// Handed over to the audio pipeline when the call connects.
    packets_rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
}

impl AppState {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let controls = AudioControls::new();

        // 1-second ticker so the call duration updates without other events.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        })
        .detach();

        Self {
            focus: cx.focus_handle(),
            phase: Phase::Idle,
            session: None,
            audio: None,
            controls,
            mic_active: String::new(),
            speaker_active: String::new(),
            input_devices: Vec::new(),
            input_idx: 0,
            output_devices: Vec::new(),
            output_idx: 0,
            input: CodeInput::new(),
            status: "Start a call, or paste a code your friend sent you.".into(),
            error: None,
            muted: true,
            ptt_enabled: false,
            volume: 1.0,
            volume_steps: 10,
        }
    }

    // ------------------------------------------------------------------
    // Session lifecycle
    // ------------------------------------------------------------------

    /// Drop any previous session, bind a fresh UDP socket and start a new
    /// session thread. Returns Err(message) on socket failure.
    fn start_new_session(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        self.teardown(cx);
        let socket = std::net::UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| format!("cannot open a UDP port: {e}"))?;

        let (command_tx, command_rx) = std::sync::mpsc::channel();
        let (frames_tx, frames_rx) = std::sync::mpsc::channel();
        let (packets_tx, packets_rx) = std::sync::mpsc::channel();
        let (event_tx, event_rx) = async_channel::unbounded();

        spawn_session(socket, frames_rx, packets_tx, command_rx, event_tx);
        // Pump session events into the UI until the session ends.
        cx.spawn(async move |this, cx| {
            while let Ok(event) = event_rx.recv().await {
                let ok = this
                    .update(cx, |this, cx| this.on_net_event(event, cx))
                    .is_ok();
                if !ok {
                    return;
                }
            }
        })
        .detach();

        self.session = Some(Session {
            commands: command_tx,
            frames_tx,
            packets_rx: Some(packets_rx),
        });
        Ok(())
    }

    fn send_command(&mut self, cmd: Command) {
        if let Some(session) = &self.session {
            if session.commands.send(cmd).is_err() {
                self.error = Some("The session thread is gone; try again.".into());
            }
        }
    }

    /// Stop audio and drop the session (not the UI state).
    fn teardown(&mut self, _cx: &mut Context<Self>) {
        self.audio = None;
        self.session = None; // senders dropped → threads wind down
        self.controls.muted.store(true, Ordering::Relaxed);
        self.controls.ptt_active.store(false, Ordering::Relaxed);
        self.muted = true;
    }

    // ------------------------------------------------------------------
    // UI actions
    // ------------------------------------------------------------------

    fn create_call(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = self.start_new_session(cx) {
            self.error = Some(e.into());
            return;
        }
        self.error = None;
        self.status = "Preparing your call code…".into();
        self.send_command(Command::CreateOffer);
        cx.notify();
    }

    fn join_call(&mut self, cx: &mut Context<Self>) {
        let code = self.input.trimmed();
        if code.is_empty() {
            self.error = Some("Paste your friend's call code first.".into());
            cx.notify();
            return;
        }
        if let Err(e) = self.start_new_session(cx) {
            self.error = Some(e.into());
            return;
        }
        self.error = None;
        self.status = "Reading the call code…".into();
        self.send_command(Command::AcceptOffer(code));
        cx.notify();
    }

    fn connect_with_reply(&mut self, cx: &mut Context<Self>) {
        let reply = self.input.trimmed();
        if reply.is_empty() {
            self.error = Some("Paste your friend's reply code first.".into());
            cx.notify();
            return;
        }
        self.error = None;
        self.status = "Connecting — punching a direct path…".into();
        self.phase = Phase::Connecting;
        self.send_command(Command::ApplyAnswer(reply));
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.send_command(Command::HangUp);
        self.teardown(cx);
        self.phase = Phase::Idle;
        self.status = "Cancelled.".into();
        cx.notify();
    }

    fn hang_up(&mut self, cx: &mut Context<Self>) {
        self.send_command(Command::HangUp);
        self.teardown(cx);
        self.phase = Phase::Idle;
        self.status = "Call ended.".into();
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.muted = !self.muted;
        self.controls.muted.store(self.muted, Ordering::Relaxed);
        cx.notify();
    }

    fn toggle_ptt(&mut self, cx: &mut Context<Self>) {
        self.ptt_enabled = !self.ptt_enabled;
        self.controls
            .ptt_enabled
            .store(self.ptt_enabled, Ordering::Relaxed);
        cx.notify();
    }

    fn set_volume_steps(&mut self, steps: u32, cx: &mut Context<Self>) {
        self.volume_steps = steps;
        self.volume = steps as f32 / 10.0;
        *self.controls.volume.lock().expect("volume") = self.volume;
        cx.notify();
    }

    fn cycle_input_device(&mut self, delta: i32, cx: &mut Context<Self>) {
        if self.input_devices.is_empty() {
            return;
        }
        let n = self.input_devices.len() as i32;
        self.input_idx = ((self.input_idx as i32 + delta).rem_euclid(n)) as usize;
        self.audio
            .as_ref()
            .and_then(|a| {
                a.send(AudioCommand::SetInputDevice(
                    self.input_devices[self.input_idx].clone(),
                ))
                .then_some(())
        });
        cx.notify();
    }

    fn cycle_output_device(&mut self, delta: i32, cx: &mut Context<Self>) {
        if self.output_devices.is_empty() {
            return;
        }
        let n = self.output_devices.len() as i32;
        self.output_idx = ((self.output_idx as i32 + delta).rem_euclid(n)) as usize;
        self.audio
            .as_ref()
            .and_then(|a| {
                a.send(AudioCommand::SetOutputDevice(
                    self.output_devices[self.output_idx].clone(),
                ))
                .then_some(())
        });
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Event handling
    // ------------------------------------------------------------------

    fn on_net_event(&mut self, event: NetEvent, cx: &mut Context<Self>) {
        match event {
            NetEvent::OfferReady(code) => {
                self.phase = Phase::Created { code };
                self.status = "Send this code to your friend, then paste their reply below."
                    .into();
            }
            NetEvent::AnswerReady(reply) => {
                self.phase = Phase::Joining { reply };
                self.status = "Send this reply code back to your friend.".into();
            }
            NetEvent::Connected => self.begin_call(cx),
            NetEvent::Failed(msg) => {
                self.teardown(cx);
                self.phase = Phase::Idle;
                self.error = Some(msg.into());
            }
            NetEvent::Disconnected => {
                let was_in_call = matches!(self.phase, Phase::InCall { .. });
                self.teardown(cx);
                self.phase = Phase::Idle;
                if was_in_call && self.error.is_none() {
                    self.status = "Call ended — the connection was closed.".into();
                }
            }
        }
        cx.notify();
    }

    fn begin_call(&mut self, cx: &mut Context<Self>) {
        // Audio needs the media channels of the *current* session.
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(packets_rx) = session.packets_rx.take() else {
            self.error = Some("Audio was already started for this call.".into());
            return;
        };
        let frames_tx = session.frames_tx.clone();
        self.controls.muted.store(false, Ordering::Relaxed);
        self.muted = false;

        self.input_devices = device_names(Side::Input);
        self.output_devices = device_names(Side::Output);
        self.input_idx = 0;
        self.output_idx = 0;

        match AudioPipeline::start(Arc::clone(&self.controls), frames_tx, packets_rx) {
            Ok(pipeline) => {
                let events = pipeline.events();
                self.audio = Some(pipeline);
                cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        if this
                            .update(cx, |this, cx| this.on_audio_event(event, cx))
                            .is_err()
                        {
                            return;
                        }
                    }
                })
                .detach();
            }
            Err(e) => {
                self.error = Some(format!("Audio failed: {e}").into());
            }
        }

        self.phase = Phase::InCall {
            started: Instant::now(),
        };
        self.status = "Connected — voice goes straight to your friend.".into();
        cx.notify();
    }

    fn on_audio_event(&mut self, event: AudioEvent, cx: &mut Context<Self>) {
        match event {
            AudioEvent::DeviceStarted { side, name } => match side {
                "input" => self.mic_active = name,
                "output" => self.speaker_active = name,
                _ => {}
            },
            AudioEvent::Error(msg) => {
                self.error = Some(msg.into());
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Key input (paste field + push-to-talk)
    // ------------------------------------------------------------------

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        // Push-to-talk: hold V while PTT is enabled during a call.
        if event.keystroke.key == "v"
            && self.ptt_enabled
            && matches!(self.phase, Phase::InCall { .. })
            && !CodeInput::wants_paste(event)
        {
            self.controls.ptt_active.store(true, Ordering::Relaxed);
            cx.notify();
            return;
        }

        // On call screens there is nothing to type into.
        if matches!(self.phase, Phase::InCall { .. } | Phase::Joining { .. }) {
            return;
        }

        if CodeInput::wants_paste(event) {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.input.paste(&text);
                cx.notify();
            }
            return;
        }
        if self.input.handle_key(event) {
            cx.notify();
        }
    }

    fn on_key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "v" {
            self.controls.ptt_active.store(false, Ordering::Relaxed);
            cx.notify();
        }
    }

    fn format_duration(started: Instant) -> String {
        let secs = started.elapsed().as_secs();
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

impl Render for AppState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keep the window focused so PTT and paste keys always arrive.
        if !self.focus.is_focused(window) {
            window.focus(&self.focus);
        }

        let phase = match &self.phase {
            Phase::Idle => self.render_idle(cx).into_any_element(),
            Phase::Created { code } => self.render_created(code, cx).into_any_element(),
            Phase::Joining { reply } => self.render_joining(reply, cx).into_any_element(),
            Phase::Connecting => self.render_connecting(cx).into_any_element(),
            Phase::InCall { started } => self.render_in_call(*started, cx).into_any_element(),
        };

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
            .flex_col()
            .bg(rgb(colors::WINDOW_BG))
            .text_color(rgb(colors::TEXT))
            .p_6()
            .gap_4()
            .child(self.render_header())
            .child(phase)
            .child(self.render_footer())
    }
}

impl AppState {
    fn render_header(&self) -> impl IntoElement {
        div().flex().flex_col().gap_1().child(
            div()
                .text_size(px(22.))
                .text_color(rgb(colors::TEXT))
                .child("WrenCall"),
        )
    }

    fn render_footer(&self) -> impl IntoElement {
        let mut footer = div().flex().flex_col().gap_1();
        if let Some(err) = &self.error {
            footer = footer.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(colors::RED))
                    .child(SharedString::from(err.clone())),
            );
        }
        footer = footer.child(
            div()
                .text_size(px(12.))
                .text_color(rgb(colors::TEXT_MUTED))
                .child(SharedString::from(self.status.clone())),
        );
        footer
    }

    // ---- Idle ----------------------------------------------------------

    fn render_idle(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                card("Start a call").child(
                    button(
                        "create",
                        "Create call code",
                        colors::ACCENT,
                        colors::ACCENT_HOVER,
                    )
                    .on_click(cx.listener(|this, _ev: &gpui::ClickEvent, _window, cx| {
                        this.create_call(cx);
                    })),
                ),
            )
            .child(
                card("Join a call")
                    .child(self.input.render("Paste the call code (Ctrl+V)"))
                    .child(
                        button(
                            "join",
                            "Join call",
                            colors::GREEN,
                            colors::GREEN_HOVER,
                        )
                        .on_click(cx.listener(|this, _ev: &gpui::ClickEvent, _window, cx| {
                            this.join_call(cx);
                        })),
                    ),
            )
    }

    // ---- Created (host showing offer code) ------------------------------

    fn render_created(&self, code: &str, cx: &Context<Self>) -> impl IntoElement {
        let code_text = SharedString::from(code.to_string());
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                card("Step 1 — send this code to your friend")
                    .child(
                        div()
                            .max_h_24()
                            .overflow_hidden()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_MUTED))
                            .child(code_text.clone()),
                    )
                    .child(
                        button(
                            "copy-code",
                            "Copy code",
                            colors::ACCENT,
                            colors::ACCENT_HOVER,
                        )
                        .on_click(cx.listener(move |this, _ev: &gpui::ClickEvent, _window, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                code_text.to_string(),
                            ));
                            this.status = "Copied. Send it to your friend.".into();
                            cx.notify();
                        })),
                    ),
            )
            .child(
                card("Step 2 — paste your friend's reply code").child(self.input.render(
                    "Paste the reply code (Ctrl+V)",
                ))
                .child(
                    button(
                        "connect",
                        "Connect",
                        colors::GREEN,
                        colors::GREEN_HOVER,
                    )
                    .on_click(cx.listener(
                        |this, _ev: &gpui::ClickEvent, _window, cx| {
                            this.connect_with_reply(cx);
                        },
                    )),
                ),
            )
            .child(self.cancel_button(cx))
    }

    // ---- Joining (guest showing answer code) ----------------------------

    fn render_joining(&self, reply: &str, cx: &Context<Self>) -> impl IntoElement {
        let reply_text = SharedString::from(reply.to_string());
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                card("Send this reply code back to your friend")
                    .child(
                        div()
                            .max_h_24()
                            .overflow_hidden()
                            .text_size(px(11.))
                            .text_color(rgb(colors::TEXT_MUTED))
                            .child(reply_text.clone()),
                    )
                    .child(
                        button(
                            "copy-reply",
                            "Copy reply code",
                            colors::ACCENT,
                            colors::ACCENT_HOVER,
                        )
                        .on_click(cx.listener(move |_this, _ev: &gpui::ClickEvent, _window, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                reply_text.to_string(),
                            ));
                            cx.notify();
                        })),
                    ),
            )
            .child(
                card("Waiting").child(
                    div()
                        .text_size(px(13.))
                        .text_color(rgb(colors::TEXT_MUTED))
                        .child(
                            "As soon as your friend pastes this reply, the call connects.",
                        ),
                ),
            )
            .child(self.cancel_button(cx))
    }

    // ---- Connecting ------------------------------------------------------

    fn render_connecting(&self, cx: &Context<Self>) -> impl IntoElement {
        div().flex().flex_col().gap_4().child(
            card("Connecting").child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(colors::TEXT_MUTED))
                    .child(
                        "Trying to punch a direct path… this can take up to 30 seconds.",
                    ),
            ),
        ).child(self.cancel_button(cx))
    }

    // ---- In call -----------------------------------------------------------

    fn render_in_call(&self, started: Instant, cx: &Context<Self>) -> impl IntoElement {
        // Status row
        let status_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w_2()
                    .h_2()
                    .rounded_full()
                    .bg(rgb(colors::GREEN)),
            )
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(rgb(colors::GREEN))
                    .child("Connected"),
            )
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(rgb(colors::TEXT_MUTED))
                    .child(SharedString::from(Self::format_duration(started))),
            );

        // Mic / speaker controls
        let mute_label = if self.muted {
            "Unmute mic"
        } else {
            "Mute mic"
        };
        let mute_color = if self.muted {
            colors::RED
        } else {
            colors::ACCENT
        };
        let mute_hover = if self.muted {
            colors::RED_HOVER
        } else {
            colors::ACCENT_HOVER
        };

        let controls_row = div()
            .flex()
            .flex_row()
            .gap_2()
            .child(
                button(
                    "mute",
                    mute_label,
                    mute_color,
                    mute_hover,
                )
                .on_click(cx.listener(
                    |this, _ev: &gpui::ClickEvent, _window, cx| {
                        this.toggle_mute(cx);
                    },
                )),
            )
            .child({
                let ptt_label = if self.ptt_enabled {
                    SharedString::from("Push-to-talk: ON (hold V)")
                } else {
                    SharedString::from("Push-to-talk: off")
                };
                let ptt_color = if self.ptt_enabled {
                    colors::GREEN
                } else {
                    colors::ACCENT
                };
                button("ptt", ptt_label, ptt_color, colors::ACCENT_HOVER).on_click(cx.listener(
                    |this, _ev: &gpui::ClickEvent, _window, cx| {
                        this.toggle_ptt(cx);
                    },
                ))
            });

        // Volume segments
        let mut segments = div().flex().flex_row().gap_1().items_center();
        for i in 1..=10u32 {
            let color = if i <= self.volume_steps {
                colors::ACCENT
            } else {
                colors::SEGMENT_OFF
            };
            segments = segments.child(
                div()
                    .id(i as i32)
                    .w_5()
                    .h_4()
                    .rounded_sm()
                    .bg(rgb(color))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _ev: &gpui::ClickEvent, _window, cx| {
                        this.set_volume_steps(i, cx);
                    })),
            );
        }
        let volume_row = card("Speaker volume").child(segments).child(
            div()
                .text_size(px(12.))
                .text_color(rgb(colors::TEXT_MUTED))
                .child(SharedString::from(format!(
                    "{}%",
                    (self.volume * 100.0) as u32
                ))),
        );

        // Device pickers
        let mic_name = if self.mic_active.is_empty() {
            "System default".to_string()
        } else {
            self.mic_active.clone()
        };
        let speaker_name = if self.speaker_active.is_empty() {
            "System default".to_string()
        } else {
            self.speaker_active.clone()
        };
        let devices_card = card("Devices")
            .child(self.device_row("Mic", &mic_name, true, cx))
            .child(self.device_row("Speaker", &speaker_name, false, cx));

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(card("In call").child(status_row).child(controls_row))
            .child(volume_row)
            .child(devices_card)
            .child(
                button(
                    "hangup",
                    "Hang up",
                    colors::RED,
                    colors::RED_HOVER,
                )
                .on_click(cx.listener(
                    |this, _ev: &gpui::ClickEvent, _window, cx| {
                        this.hang_up(cx);
                    },
                )),
            )
    }

    fn device_row(
        &self,
        label: &str,
        current: &str,
        input: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w_16()
                    .text_size(px(12.))
                    .text_color(rgb(colors::TEXT_MUTED))
                    .child(SharedString::from(label.to_string())),
            )
            .child(
                button(
                    "mic-prev",
                    "◀",
                    colors::SEGMENT_OFF,
                    colors::CARD_BORDER,
                )
                .on_click(cx.listener(
                    move |this, _ev: &gpui::ClickEvent, _window, cx| {
                        if input {
                            this.cycle_input_device(-1, cx);
                        } else {
                            this.cycle_output_device(-1, cx);
                        }
                    },
                )),
            )
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.))
                    .overflow_hidden()
                    .child(SharedString::from(current.to_string())),
            )
            .child(
                button(
                    "mic-next",
                    "▶",
                    colors::SEGMENT_OFF,
                    colors::CARD_BORDER,
                )
                .on_click(cx.listener(
                    move |this, _ev: &gpui::ClickEvent, _window, cx| {
                        if input {
                            this.cycle_input_device(1, cx);
                        } else {
                            this.cycle_output_device(1, cx);
                        }
                    },
                )),
            )
    }

    fn cancel_button(&self, cx: &Context<Self>) -> impl IntoElement {
        button("back", "Back", colors::SEGMENT_OFF, colors::CARD_BORDER).on_click(cx.listener(
            |this, _ev: &gpui::ClickEvent, _window, cx| {
                this.cancel(cx);
            },
        ))
    }
}
