//! Microphone capture → mono 48 kHz → 20 ms Opus frames.
//!
//! Runs on three lanes:
//!   cpal callback (realtime) ─▶ chunk channel ─▶ encoder thread ─▶ `frames_tx`
//!
//! The callback never allocates heavily: it downmixes, resamples and only
//! hands full 20 ms chunks to a bounded channel (frames are dropped if the
//! encoder falls behind — much better than growing latency).

use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, Stream};

use crate::devices::{find_device, Side};
use crate::resample::Resampler;
use crate::{AudioControls, AudioError, TARGET_RATE};

/// Opus frame duration in milliseconds.
pub const FRAME_MS: u32 = 20;
/// 48 kHz × 20 ms = 960 mono samples per frame.
pub const FRAME_SAMPLES: usize = (TARGET_RATE / 1000 * FRAME_MS) as usize;

/// Everything the realtime callback needs.
struct CaptureLane {
    controls: Arc<AudioControls>,
    resampler: Mutex<Resampler>,
    accumulator: Mutex<Vec<f32>>,
    chunks: SyncSender<Vec<f32>>,
    channels: usize,
}

impl CaptureLane {
    /// Push one device-rate interleaved buffer into the pipeline.
    fn feed(&self, data: &[f32]) {
        // Gate FIRST: muted or not-keyed audio never leaves the machine.
        let muted = self.controls.muted.load(Ordering::Relaxed);
        let ptt_enabled = self.controls.ptt_enabled.load(Ordering::Relaxed);
        let ptt_active = self.controls.ptt_active.load(Ordering::Relaxed);
        if muted || (ptt_enabled && !ptt_active) {
            self.accumulator.lock().expect("accumulator").clear();
            return;
        }

        // Interleaved N-channel → mono.
        let mono: Vec<f32> = if self.channels == 1 {
            data.to_vec()
        } else {
            data.chunks(self.channels)
                .map(|frame| frame.iter().sum::<f32>() / self.channels as f32)
                .collect()
        };

        // Device rate → 48 kHz (linear).
        let up = self
            .resampler
            .lock()
            .expect("resampler")
            .process(&mono);

        // Accumulate exact 20 ms frames.
        let mut acc = self.accumulator.lock().expect("accumulator");
        acc.extend(up);
        while acc.len() >= FRAME_SAMPLES {
            let frame: Vec<f32> = acc.drain(..FRAME_SAMPLES).collect();
            match self.chunks.try_send(frame) {
                Ok(()) => {}
                // Encoder is busy or gone; drop the frame instead of
                // accumulating latency inside a realtime callback.
                Err(TrySendError::Full(_)) => {
                    tracing::debug!("encoder backlog, dropping frame");
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
    }
}

/// Encode 48 kHz mono chunks into Opus packets and forward them to the net
/// session. Exits when either side hangs up.
pub fn spawn_encoder_thread(
    chunks: Receiver<Vec<f32>>,
    frames_tx: Sender<Vec<u8>>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("call-enc".into())
        .spawn(move || {
            let mut encoder = match opus_rs::OpusEncoder::new(
                TARGET_RATE as i32,
                1,
                opus_rs::Application::Voip,
            ) {
                Ok(enc) => enc,
                Err(e) => {
                    tracing::error!(err = %e, "cannot create Opus encoder");
                    return;
                }
            };
            // 40 kbit/s mono is plenty for speech and very firewall-friendly.
            encoder.bitrate_bps = 40_000;
            encoder.use_cbr = true;

            // Worst-case Opus packet is far below this.
            let mut out = vec![0u8; 4000];
            while let Ok(samples) = chunks.recv() {
                match encoder.encode(&samples, samples.len(), &mut out) {
                    Ok(n) if n > 0 => {
                        if frames_tx.send(out[..n].to_vec()).is_err() {
                            return; // session closed
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(err = %e, "opus encode failed"),
                }
            }
        })
        .expect("spawn encoder thread")
}

/// Build (and start) the microphone capture stream.
///
/// Returns the alive stream (dropping it stops the stream) and the device
/// name actually used.
pub fn build_capture_stream(
    device_name: Option<&str>,
    controls: Arc<AudioControls>,
    chunks: SyncSender<Vec<f32>>,
) -> Result<(Stream, String), AudioError> {
    let device = find_device(Side::Input, device_name).ok_or(AudioError::NoDevice)?;
    let config = device
        .default_input_config()
        .map_err(AudioError::from)?;
    let channels = config.channels() as usize;
    let rate = config.sample_rate().0;

    let lane = Arc::new(CaptureLane {
        controls,
        resampler: Mutex::new(Resampler::new(rate, TARGET_RATE)),
        accumulator: Mutex::new(Vec::with_capacity(FRAME_SAMPLES * 2)),
        chunks,
        channels,
    });

    let err_cb = |err| tracing::error!(err = %err, "capture stream error");
    let stream = match config.sample_format() {
        SampleFormat::F32 => {
            let lane = Arc::clone(&lane);
            device.build_input_stream(
                &config.clone().into(),
                move |data: &[f32], _| lane.feed(data),
                err_cb,
                None,
            )?
        }
        SampleFormat::I16 => {
            let lane = Arc::clone(&lane);
            device.build_input_stream(
                &config.clone().into(),
                move |data: &[i16], _| {
                    let f32s: Vec<f32> = data.iter().map(|s| *s as f32 / 32768.0).collect();
                    lane.feed(&f32s)
                },
                err_cb,
                None,
            )?
        }
        other => return Err(AudioError::UnsupportedFormat(other)),
    };
    stream.play().map_err(AudioError::from)?;

    let used = device.name().unwrap_or_else(|_| "<unnamed>".into());
    tracing::info!(device = %used, rate, channels, "capture started");
    Ok((stream, used))
}
