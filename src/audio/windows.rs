//! Windows audio capture using cpal (WASAPI loopback) and Opus encoding.
//!
//! On Windows, WASAPI provides loopback capture from the default output device.
//! The capture flow is identical to the Linux backend:
//!
//! ```text
//!   cpal input stream (WASAPI loopback)  ← runs on dedicated thread
//!       → accumulate f32 PCM into frame-sized chunks
//!       → Opus encode each chunk
//!       → send EncodedAudioFrame through internal channel
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;

use crate::audio::AudioCapture;
use crate::error::MediaError;
use crate::types::*;

pub struct WindowsAudioCapture {
    frame_rx: Option<mpsc::Receiver<EncodedAudioFrame>>,
    stream_thread: Option<std::thread::JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
    capturing: bool,
}

impl WindowsAudioCapture {
    pub fn new() -> Result<Self, MediaError> {
        // A computer without an audio output still has a screen to stream:
        // the missing device is found, and said, when the capture starts
        // (`run_audio_stream`), which only ends the audio.
        Ok(Self {
            frame_rx: None,
            stream_thread: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            capturing: false,
        })
    }
}

impl AudioCapture for WindowsAudioCapture {
    fn start(&mut self, config: &AudioCaptureConfig) -> Result<(), MediaError> {
        if self.capturing {
            return Err(MediaError::AudioError(
                "Audio capture already started".into(),
            ));
        }

        let sample_rate = config.sample_rate;
        let channels = config.channels;
        let frame_size_ms = config.frame_size_ms;

        let (tx, rx) = mpsc::sync_channel::<EncodedAudioFrame>(64);
        let shutdown = Arc::clone(&self.shutdown);
        self.shutdown.store(false, Ordering::Relaxed);

        let thread = std::thread::Builder::new()
            .name("lunaris-audio-capture".into())
            .spawn(move || {
                if let Err(e) = run_audio_stream(tx, shutdown, sample_rate, channels, frame_size_ms)
                {
                    log::error!("Audio stream thread error: {e}");
                }
            })
            .map_err(|e| MediaError::AudioError(format!("Failed to spawn audio thread: {e}")))?;

        self.stream_thread = Some(thread);
        self.frame_rx = Some(rx);
        self.capturing = true;

        log::info!(
            "Windows audio capture started: {}Hz, {} ch, {}ms frames",
            sample_rate,
            channels,
            frame_size_ms
        );
        Ok(())
    }

    fn next_frame(&mut self) -> Result<EncodedAudioFrame, MediaError> {
        let rx = self
            .frame_rx
            .as_ref()
            .ok_or_else(|| MediaError::AudioError("Audio capture not started".into()))?;
        rx.recv()
            .map_err(|_| MediaError::AudioError("Audio frame channel closed".into()))
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.stream_thread.take() {
            let _ = handle.join();
        }
        self.frame_rx.take();
        self.capturing = false;
        log::info!("Windows audio capture stopped");
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.capturing
    }
}

impl Drop for WindowsAudioCapture {
    fn drop(&mut self) {
        if self.capturing {
            log::info!("WindowsAudioCapture dropped while capturing — stopping audio thread");
            self.shutdown.store(true, Ordering::Relaxed);
            if let Some(handle) = self.stream_thread.take() {
                let _ = handle.join();
            }
            self.frame_rx.take();
            self.capturing = false;
        }
    }
}

/// What the capture callback keeps between calls: the Opus encoder and the
/// samples not yet in a frame. Shared by the streams of the devices the
/// capture follows (one at a time).
struct EncodeState {
    opus: opus::Encoder,
    pcm: Vec<f32>,
}

/// How often the default output device is looked at.
const DEVICE_CHECK: std::time::Duration = std::time::Duration::from_millis(500);

/// Captures the default output device by WASAPI loopback, and follows it:
/// when another device becomes the default (the agent moves the sound to a
/// virtual speaker to mute this computer, or the person here picks other
/// speakers), the capture moves to it.
fn run_audio_stream(
    tx: mpsc::SyncSender<EncodedAudioFrame>,
    shutdown: Arc<AtomicBool>,
    sample_rate: u32,
    channels: u16,
    frame_size_ms: u32,
) -> Result<(), MediaError> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    // A computer without an output device: said once, the sound ends.
    if host.default_output_device().is_none() {
        return Err(MediaError::AudioError("No default output device for loopback".into()));
    }

    let opus_channels = match channels {
        1 => opus::Channels::Mono,
        _ => opus::Channels::Stereo,
    };
    let mut opus_encoder =
        opus::Encoder::new(sample_rate, opus_channels, opus::Application::LowDelay)
            .map_err(|e| MediaError::AudioError(format!("Opus encoder init failed: {e}")))?;
    opus_encoder
        .set_bitrate(opus::Bitrate::Bits(128_000))
        .map_err(|e| MediaError::AudioError(format!("Opus set_bitrate failed: {e}")))?;

    let frame_size_samples = (sample_rate * frame_size_ms / 1000) as usize;
    let samples_per_frame = frame_size_samples * channels as usize;
    let state = Arc::new(std::sync::Mutex::new(EncodeState {
        opus: opus_encoder,
        pcm: Vec::with_capacity(samples_per_frame),
    }));
    let start_time = Instant::now();

    let build = |device: &cpal::Device| -> Result<cpal::Stream, MediaError> {
        let stream_config = cpal::StreamConfig {
            channels: cpal::ChannelCount::from(channels),
            sample_rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let state = Arc::clone(&state);
        let tx = tx.clone();
        let stream = device
            .build_input_stream(
                stream_config,
                move |data: &[f32], _info: &cpal::InputCallbackInfo| {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.pcm.extend_from_slice(data);
                    while st.pcm.len() >= samples_per_frame {
                        let frame_pcm: Vec<f32> = st.pcm.drain(..samples_per_frame).collect();
                        let mut opus_out = vec![0u8; 4000];
                        match st.opus.encode_float(&frame_pcm, &mut opus_out) {
                            Ok(len) => {
                                opus_out.truncate(len);
                                let pts = start_time.elapsed().as_micros() as u64;
                                let duration_us = u64::from(frame_size_samples as u32) * 1_000_000
                                    / u64::from(sample_rate);
                                let _ = tx.try_send(EncodedAudioFrame {
                                    data: opus_out,
                                    pts,
                                    duration: duration_us,
                                    sample_rate,
                                    channels,
                                });
                            }
                            Err(e) => log::warn!("Opus encode error: {e}"),
                        }
                    }
                },
                |err| log::error!("cpal stream error: {err}"),
                None,
            )
            .map_err(|e| MediaError::AudioError(format!("Failed to build cpal input stream: {e}")))?;
        stream
            .play()
            .map_err(|e| MediaError::AudioError(format!("Failed to start cpal stream: {e}")))?;
        Ok(stream)
    };

    // The device captured now (its id and name) and its stream.
    let mut current: Option<(Option<cpal::DeviceId>, String, cpal::Stream)> = None;
    // The device last tried and failed, not tried again until it changes.
    let mut failed: Option<Option<cpal::DeviceId>> = None;
    let mut checked: Option<Instant> = None;
    while !shutdown.load(Ordering::Relaxed) {
        if checked.is_none_or(|t| t.elapsed() >= DEVICE_CHECK) {
            checked = Some(Instant::now());
            match host.default_output_device() {
                Some(device) => {
                    let id = device.id().ok();
                    let same = current.as_ref().is_some_and(|c| c.0.is_some() && c.0 == id);
                    if !same && failed.as_ref() != Some(&id) {
                        let name = device
                            .description()
                            .map(|d| d.name().to_string())
                            .unwrap_or_else(|_| "<unknown>".into());
                        // The old stream first: one device at a time.
                        if let Some((_, old, _)) = current.take() {
                            log::info!("Audio: the default output is now '{name}' (was '{old}'); following it");
                        }
                        match build(&device) {
                            Ok(stream) => {
                                log::info!("Audio thread: using device '{name}' for WASAPI loopback");
                                current = Some((id, name, stream));
                                failed = None;
                            }
                            Err(e) => {
                                log::warn!("Audio: '{name}' cannot be captured: {e}");
                                failed = Some(id);
                            }
                        }
                    }
                }
                None => {
                    if current.take().is_some() {
                        log::warn!("Audio: no default output device now; waiting for one");
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    log::info!("Audio stream thread shutting down");
    Ok(())
}
