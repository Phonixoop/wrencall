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

use gpui::{Context, FocusHandle, KeyDownEvent, KeyUpEvent, SharedString, Window};

use call_audio::{device_names, AudioCommand, AudioControls, AudioEvent, AudioPipeline, Side};
use call_net::{spawn_session, Command, Event as NetEvent};

use crate::update::{self, UpdateInfo};
use crate::widgets::CodeInput;

/// The root view entity.
pub struct AppState {
    focus: FocusHandle,
    input_focus: FocusHandle,
    focused_once: bool,
    session_generation: u64,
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

    // --- in-app updates (GitHub Releases) ---
    update_status: UpdateStatus,
}

/// Lifecycle of the "check for updates" flow, mirrored 1:1 by the footer UI.
#[derive(Clone, Debug)]
pub enum UpdateStatus {
    /// No check has been run, or the user dismissed the result.
    Idle,
    Checking,
    /// A newer release exists and can be downloaded.
    Available(UpdateInfo),
    UpToDate,
    /// Percentage in `0.0..=1.0`.
    Downloading(f32),
    /// Staged next to the exe; only a restart is left.
    Ready,
    Error(String),
}

/// What screen the user is on and what data it carries.
enum Phase {
    /// Home: create or join.
    Idle,
    Preparing,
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

        // Silent startup check: an offline user must not see an error banner,
        // so failures collapse back to `Idle`.
        Self::spawn_check(cx, true);

        Self {
            focus: cx.focus_handle(),
            input_focus: cx.focus_handle(),
            focused_once: false,
            session_generation: 0,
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
            update_status: UpdateStatus::Idle,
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
        let generation = self.session_generation;
        cx.spawn(async move |this, cx| {
            while let Ok(event) = event_rx.recv().await {
                let ok = this
                    .update(cx, |this, cx| {
                        if this.session_generation == generation { this.on_net_event(event, cx); }
                    })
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
        self.session_generation = self.session_generation.wrapping_add(1);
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
        self.input.clear();
        self.phase = Phase::Preparing;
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
        self.phase = Phase::Preparing;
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
        self.input.clear();
        self.error = None;
        self.status = "Cancelled.".into();
        cx.notify();
    }

    fn hang_up(&mut self, cx: &mut Context<Self>) {
        self.send_command(Command::HangUp);
        self.teardown(cx);
        self.phase = Phase::Idle;
        self.input.clear();
        self.error = None;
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
        self.controls.ptt_active.store(false, Ordering::Relaxed);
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
    // Updates (GitHub Releases)
    // ------------------------------------------------------------------

    /// Ask GitHub for the latest release and surface the result in the footer.
    ///
    /// The network call runs on a background thread; only the resulting state
    /// change happens on the UI thread. A click while a check or download is
    /// already running is ignored so requests cannot pile up.
    fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_status,
            UpdateStatus::Checking | UpdateStatus::Downloading(_) | UpdateStatus::Ready
        ) {
            return;
        }
        self.update_status = UpdateStatus::Checking;
        cx.notify();
        Self::spawn_check(cx, false);
    }

    /// Fires `check_for_update()` off the UI thread.
    ///
    /// `silent` is used by the startup check: a failure there collapses back to
    /// `Idle` so an offline user never sees an error banner.
    fn spawn_check(cx: &mut Context<Self>, silent: bool) {
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = background.spawn(async { update::check_for_update() }).await;
            let _ = this.update(cx, |this, cx| {
                // A late startup result must not stomp on something the user
                // has already started themselves.
                if silent && !matches!(this.update_status, UpdateStatus::Idle) {
                    return;
                }
                this.update_status = match result {
                    Ok(Some(info)) => UpdateStatus::Available(info),
                    // A silent startup check says nothing when there is no
                    // news: no "up to date" banner the user never asked for.
                    Ok(None) if silent => UpdateStatus::Idle,
                    Ok(None) => UpdateStatus::UpToDate,
                    Err(_) if silent => UpdateStatus::Idle,
                    Err(msg) => UpdateStatus::Error(msg),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Download + verify + stage the release found by `check_for_updates`.
    ///
    /// Progress is written to an atomic by the download thread and read by a
    /// foreground ticker, so the render thread only ever sees whole numbers.
    fn start_update_download(&mut self, cx: &mut Context<Self>) {
        let UpdateStatus::Available(info) = self.update_status.clone() else {
            return;
        };
        self.update_status = UpdateStatus::Downloading(0.0);
        cx.notify();

        let percent = Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Foreground ticker: repaints the percentage without animating anything.
        // It re-checks `finished` *inside* the state update, because the download
        // can complete between the check above and the write below; without that
        // guard the ticker could clobber `Ready` with a stale `Downloading`.
        let tick_percent = Arc::clone(&percent);
        let tick_finished = Arc::clone(&finished);
        cx.spawn(async move |this, cx| {
            loop {
                if tick_finished.load(Ordering::Relaxed) {
                    return;
                }
                let pct = f32::from_bits(tick_percent.load(Ordering::Relaxed));
                let keep_going = this
                    .update(cx, |this, cx| {
                        if tick_finished.load(Ordering::Relaxed) {
                            return false;
                        }
                        if matches!(this.update_status, UpdateStatus::Downloading(_)) {
                            this.update_status = UpdateStatus::Downloading(pct);
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    return;
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(120))
                    .await;
            }
        })
        .detach();

        // The download itself, on the background pool.
        let bg_percent = Arc::clone(&percent);
        let bg_finished = Arc::clone(&finished);
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = background
                .spawn(async move {
                    let result = update::download_and_stage(&info, |pct| {
                        bg_percent.store(pct.to_bits(), Ordering::Relaxed);
                    });
                    // Set before the terminal state is published, so the ticker
                    // can never overwrite it with a late percentage.
                    bg_finished.store(true, Ordering::Relaxed);
                    result
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.update_status = match result {
                    Ok(_) => UpdateStatus::Ready,
                    Err(msg) => UpdateStatus::Error(msg),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Swap in the staged binary and exit.
    ///
    /// The exit is mandatory: `relaunch_with_new_binary` starts a detached
    /// script that can only replace `wrencall.exe` once this process releases
    /// the running image.
    fn apply_update_and_restart(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.update_status, UpdateStatus::Ready) {
            return;
        }
        match update::relaunch_with_new_binary() {
            Ok(()) => cx.quit(),
            Err(msg) => {
                self.update_status = UpdateStatus::Error(msg);
                cx.notify();
            }
        }
    }

    /// "Later": forget the check result until the next explicit check.
    fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        self.update_status = UpdateStatus::Idle;
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Event handling
    // ------------------------------------------------------------------

    fn on_net_event(&mut self, event: NetEvent, cx: &mut Context<Self>) {
        match event {
            NetEvent::OfferReady(code) => {
                self.input.clear();
                self.phase = Phase::Created { code };
                self.status = "Send this code to your friend, then paste their reply below."
                    .into();
            }
            NetEvent::AnswerReady(reply) => {
                self.input.clear();
                self.phase = Phase::Joining { reply };
                self.status = "Send this reply code back to your friend.".into();
            }
            NetEvent::Connected => self.begin_call(cx),
            NetEvent::Failed(msg) => {
                self.teardown(cx);
                self.phase = Phase::Idle;
                self.error = Some(msg.into());
                self.status = "The call could not be completed. Try a new code.".into();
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
                let generation = self.session_generation;
                self.audio = Some(pipeline);
                cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        if this
                            .update(cx, |this, cx| {
                                if this.session_generation == generation { this.on_audio_event(event, cx); }
                            })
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

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" && !matches!(self.phase, Phase::Idle | Phase::InCall { .. }) {
            self.cancel(cx);
            return;
        }
        if event.keystroke.key == "m" && matches!(self.phase, Phase::InCall { .. })
            && !event.keystroke.modifiers.control && !event.keystroke.modifiers.platform {
            self.toggle_mute(cx);
            return;
        }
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
        if !matches!(self.phase, Phase::Idle | Phase::Created { .. }) {
            return;
        }

        if CodeInput::wants_paste(event) {
            self.paste_code(cx);
            return;
        }
        if !self.input_focus.is_focused(window) { return; }
        if event.keystroke.key == "enter" {
            if matches!(self.phase, Phase::Created { .. }) { self.connect_with_reply(cx); }
            else { self.join_call(cx); }
            return;
        }
        if self.input.handle_key(event) {
            self.error = None;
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

    fn paste_code(&mut self, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        self.error = self.input.paste(&text).err().map(Into::into);
        cx.notify();
    }
}

// `views` lives next to this file (`src/views.rs`), not in `src/state/`.
#[path = "views.rs"]
mod views;
