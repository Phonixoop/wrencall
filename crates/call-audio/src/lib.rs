//! Audio I/O for the P2P voice call: cpal capture/playback + pure-Rust Opus.
//!
//! Public surface:
//! * [`AudioControls`] — lock-free flags and volume shared with the UI.
//! * [`AudioPipeline`] — owns all threads/streams; commands to switch devices.
//! * [`device_names`] — enumerate microphones / speakers.

pub mod capture;
pub mod devices;
pub mod playout;
pub mod resample;

pub use devices::{device_names, Side};

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use thiserror::Error;

/// The codec runs at 48 kHz mono — the Opus sweet spot for speech.
pub const TARGET_RATE: u32 = 48_000;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no usable audio device found")]
    NoDevice,
    #[error("cpal error: {0}")]
    Cpal(#[from] cpal::StreamError),
    #[error("cpal device error: {0}")]
    Device(#[from] cpal::DefaultStreamConfigError),
    #[error("cpal build error: {0}")]
    Build(#[from] cpal::BuildStreamError),
    #[error("unsupported sample format: {0:?}")]
    UnsupportedFormat(cpal::SampleFormat),
    #[error("codec error: {0}")]
    Codec(String),
}

/// Shared, realtime-safe controls. The capture callback reads these every
/// frame, so they are atomics / small locks only.
pub struct AudioControls {
    /// Fully suppress transmission (nothing is encoded or sent).
    pub muted: AtomicBool,
    /// When true, transmit only while `ptt_active` is true (push-to-talk).
    pub ptt_enabled: AtomicBool,
    /// Set by holding the PTT key in the UI.
    pub ptt_active: AtomicBool,
    /// Playback volume multiplier, 0.0 … 1.0+.
    pub volume: Mutex<f32>,
}

impl AudioControls {
    /// New controls, muted by default (un-mute on connect).
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            muted: AtomicBool::new(true),
            ptt_enabled: AtomicBool::new(false),
            ptt_active: AtomicBool::new(false),
            volume: Mutex::new(1.0),
        })
    }
}

/// Commands from the UI to the audio control thread.
#[derive(Debug, Clone)]
pub enum AudioCommand {
    /// Switch the microphone (name as returned by [`device_names`]).
    SetInputDevice(String),
    /// Switch the speaker.
    SetOutputDevice(String),
}

/// Async events from the audio subsystem to the UI.
#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// A stream (re)started successfully on this device.
    DeviceStarted { side: &'static str, name: String },
    /// Non-fatal problem the user should see.
    Error(String),
}

/// Owns the whole audio graph. Dropping it stops capture, playout and
/// encoding (the threads detect the closed channels and exit).
pub struct AudioPipeline {
    commands: Sender<AudioCommand>,
    events: async_channel::Receiver<AudioEvent>,
    _encoder_thread: JoinHandle<()>,
    _playout_thread: JoinHandle<()>,
    _control_thread: JoinHandle<()>,
}

impl AudioPipeline {
    /// Start capture + playout and wire the encoder to `frames_tx`
    /// (consumed by the net session) and `packets_rx` (fed by the session).
    pub fn start(
        controls: Arc<AudioControls>,
        frames_tx: Sender<Vec<u8>>,
        packets_rx: Receiver<Vec<u8>>,
    ) -> Result<Self, AudioError> {
        let (command_tx, command_rx) = std::sync::mpsc::channel();
        let (event_tx, event_rx) = async_channel::unbounded();
        let (chunk_tx, chunk_rx) = std::sync::mpsc::sync_channel(4);

        // Capture stream is built eagerly so a missing microphone fails fast.
        let (capture_stream, input_name) =
            capture::build_capture_stream(None, Arc::clone(&controls), chunk_tx.clone())?;
        let _ = event_tx.try_send(AudioEvent::DeviceStarted {
            side: "input",
            name: input_name,
        });

        // Playout thread owns the output stream (and honors output switches).
        let output_switch = playout::OutputSwitch::new();
        let playout_thread = playout::spawn_playout_thread(
            packets_rx,
            Arc::clone(&controls),
            output_switch.clone(),
            event_tx.clone(),
        );

        let encoder_thread = capture::spawn_encoder_thread(chunk_rx, frames_tx);

        // Control thread: owns the capture stream, honors device switches.
        let control_thread = std::thread::Builder::new()
            .name("call-ctl".into())
            .spawn(move || {
                let mut stream = capture_stream;
                while let Ok(cmd) = command_rx.recv() {
                    match cmd {
                        AudioCommand::SetInputDevice(name) => {
                            let wanted = if name == "System default" {
                                None
                            } else {
                                Some(name)
                            };
                            drop(stream); // stop current capture
                            match capture::build_capture_stream(wanted.as_deref(), Arc::clone(&controls), chunk_tx.clone())
                            {
                                Ok((s, used)) => {
                                    stream = s;
                                    let _ = event_tx.try_send(AudioEvent::DeviceStarted {
                                        side: "input",
                                        name: used,
                                    });
                                }
                                Err(e) => {
                                    let _ = event_tx.try_send(AudioEvent::Error(e.to_string()));
                                }
                            }
                        }
                        AudioCommand::SetOutputDevice(name) => {
                            let wanted = if name == "System default" {
                                None
                            } else {
                                Some(name)
                            };
                            output_switch.request(wanted);
                        }
                    }
                }
            })
            .expect("spawn audio control thread");

        Ok(Self {
            commands: command_tx,
            events: event_rx,
            _encoder_thread: encoder_thread,
            _playout_thread: playout_thread,
            _control_thread: control_thread,
        })
    }

    /// Send a command; returns false if the pipeline is already shut down.
    pub fn send(&self, command: AudioCommand) -> bool {
        self.commands.send(command).is_ok()
    }

    /// Receive async audio events from the UI's event pump.
    pub fn events(&self) -> async_channel::Receiver<AudioEvent> {
        self.events.clone()
    }
}
