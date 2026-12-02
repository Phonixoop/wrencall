//! Opus playout with a small jitter buffer.
//!
//! ```text
//! net packets ─▶ playout thread ─▶ shared ring ─▶ cpal output callback
//!                (decode 48 kHz,   (f32 mono,     (volume applied here;
//!                 pace 20 ms)      device rate)   stream can be switched
//!                                                  live via the watch)
//! ```
//!
//! The playout thread waits for 3 packets (≈60 ms) before it starts, then
//! releases one frame every 20 ms. On underrun it emits silence — simple,
//! deterministic, and good enough for a 1:1 call.

use std::collections::VecDeque;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};

use crate::capture::FRAME_MS;
use crate::devices::{find_device, Side};
use crate::resample::Resampler;
use crate::{AudioControls, AudioEvent, AudioError, TARGET_RATE};

/// Packets buffered before playout starts.
const PREBUFFER_PACKETS: usize = 3;
/// Hard cap on the jitter queue (≈240 ms) — beyond that we drop the oldest.
const MAX_QUEUED: usize = 12;
/// Safety cap for the f32 ring (~200 ms at 48 kHz mono).
const RING_CAP: usize = 9600;

/// The ring the realtime callback pulls from. A mutex is fine here: the
/// callback only ever does O(1) pops while holding it.
type Ring = Arc<Mutex<VecDeque<f32>>>;

/// Requested output-device change, observed by the playout thread each cycle.
#[derive(Clone, Default)]
pub struct OutputSwitch(Arc<Mutex<Option<String>>>);

impl OutputSwitch {
    pub fn new() -> Self {
        Self::default()
    }
    /// Ask the playout thread to move to this device (name from
    /// [`crate::device_names`], `None` = system default).
    pub fn request(&self, name: Option<String>) {
        *self.0.lock().expect("switch") = name;
    }
    fn take(&self) -> Option<Option<String>> {
        Some(self.0.lock().expect("switch").take())
    }
}

/// Decode received Opus packets, pace them onto the shared ring and keep the
/// output stream alive (switchable at runtime). Exits when the net session
/// drops the packet channel.
pub fn spawn_playout_thread(
    packets: Receiver<Vec<u8>>,
    controls: Arc<AudioControls>,
    switch: OutputSwitch,
    events: async_channel::Sender<AudioEvent>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("call-play".into())
        .spawn(move || {
            if let Err(e) = run_playout(packets, controls, switch, events) {
                tracing::error!(err = %e, "playout ended with error");
            }
        })
        .expect("spawn playout thread")
}

fn run_playout(
    packets: Receiver<Vec<u8>>,
    controls: Arc<AudioControls>,
    switch: OutputSwitch,
    events: async_channel::Sender<AudioEvent>,
) -> Result<(), AudioError> {
    // Output state — all of it is rebuilt on a device switch.
    let device_name: Option<String> = None;
    let mut out = open_output(&device_name, &controls)?;
    let _ = events.try_send(AudioEvent::DeviceStarted {
        side: "output",
        name: out.used_name.clone(),
    });

    let mut decoder = opus_rs::OpusDecoder::new(TARGET_RATE as i32, 1)
        .map_err(|e| AudioError::Codec(e.to_string()))?;

    let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut started = false;
    let mut next_play = Instant::now();

    loop {
        // ---- live output-device switch ------------------------------------
        if let Some(requested) = switch.take() {
            drop(out.stream); // stop current output
            out = open_output(&requested, &controls)?;
            let _ = events.try_send(AudioEvent::DeviceStarted {
                side: "output",
                name: out.used_name.clone(),
            });
        }

        // ---- prebuffer ------------------------------------------------------
        if !started {
            match packets.recv_timeout(Duration::from_millis(200)) {
                Ok(p) => {
                    queue.push_back(p);
                    if queue.len() >= PREBUFFER_PACKETS {
                        started = true;
                        next_play = Instant::now();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    tracing::info!("packet channel closed, playout stops");
                    return Ok(()); // drops `out.stream`, stopping output
                }
            }
        }

        // ---- absorb whatever arrived while we were waiting -------------------
        while let Ok(p) = packets.try_recv() {
            if queue.len() >= MAX_QUEUED {
                queue.pop_front();
            }
            queue.push_back(p);
        }

        // ---- paced 20 ms release ---------------------------------------------
        let now = Instant::now();
        if now >= next_play {
            let frame_samples = TARGET_RATE as usize / 1000 * FRAME_MS as usize;
            let decoded: Vec<f32> = match queue.pop_front() {
                Some(pkt) => {
                    let mut pcm = vec![0.0f32; frame_samples];
                    match decoder.decode(&pkt, frame_samples, &mut pcm) {
                        Ok(_) => pcm,
                        Err(e) => {
                            tracing::warn!(err = %e, "opus decode failed");
                            vec![0.0; frame_samples]
                        }
                    }
                }
                None => vec![0.0; frame_samples], // underrun → silence
            };

            // 48 kHz mono → output-rate mono → duplicate into N channels.
            let up = out.resampler.process(&decoded);
            let mut ring = out.ring.lock().expect("ring");
            for sample in up {
                for _ in 0..out.channels {
                    if ring.len() >= RING_CAP {
                        ring.pop_front();
                    }
                    ring.push_back(sample);
                }
            }

            next_play += Duration::from_millis(FRAME_MS as u64);
            if next_play < now {
                // We fell behind; don't try to catch up in a burst.
                next_play = now + Duration::from_millis(FRAME_MS as u64);
            }
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

struct OpenOutput {
    stream: cpal::Stream,
    ring: Ring,
    resampler: Resampler,
    channels: usize,
    rate: u32,
    used_name: String,
}

/// Build and start an output stream for `device_name` (None = default).
fn open_output(
    device_name: &Option<String>,
    controls: &Arc<AudioControls>,
) -> Result<OpenOutput, AudioError> {
    let device = find_device(Side::Output, device_name.as_deref()).ok_or(AudioError::NoDevice)?;
    let config = device.default_output_config().map_err(AudioError::from)?;
    let channels = config.channels() as usize;
    let rate = config.sample_rate().0;

    let ring: Ring = Arc::new(Mutex::new(VecDeque::with_capacity(RING_CAP)));

    let ring_cb = Arc::clone(&ring);
    let controls_cb = Arc::clone(controls);
    let err_cb = |err| tracing::error!(err = %err, "output stream error");

    use cpal::SampleFormat;
    let stream = match config.sample_format() {
        SampleFormat::F32 => {
            let ring_cb = Arc::clone(&ring_cb);
            let controls_cb = Arc::clone(&controls_cb);
            device.build_output_stream(
                &config.clone().into(),
                move |data: &mut [f32], _| {
                    let vol = *controls_cb.volume.lock().expect("volume");
                    let mut ring = ring_cb.lock().expect("ring");
                    for sample in data.iter_mut() {
                        *sample = ring.pop_front().unwrap_or(0.0) * vol;
                    }
                },
                err_cb,
                None,
            )?
        }
        SampleFormat::I16 => {
            let ring_cb = Arc::clone(&ring_cb);
            let controls_cb = Arc::clone(&controls_cb);
            device.build_output_stream(
                &config.clone().into(),
                move |data: &mut [i16], _| {
                    let vol = *controls_cb.volume.lock().expect("volume");
                    let mut ring = ring_cb.lock().expect("ring");
                    for sample in data.iter_mut() {
                        let s = ring.pop_front().unwrap_or(0.0) * vol;
                        *sample = (s * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    }
                },
                err_cb,
                None,
            )?
        }
        other => return Err(AudioError::UnsupportedFormat(other)),
    };
    stream.play().map_err(AudioError::from)?;

    let used = device.name().unwrap_or_else(|_| "<unnamed>".into());
    tracing::info!(device = %used, rate, channels, "output started");
    Ok(OpenOutput {
        stream,
        ring,
        resampler: Resampler::new(TARGET_RATE, rate),
        channels,
        rate,
        used_name: used,
    })
}
