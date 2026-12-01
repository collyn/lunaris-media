//! macOS system sound through ScreenCaptureKit (macOS 13+): an audio-only
//! SCStream (its picture is a 2x2 frame once a second, ignored), Float32 at
//! the requested rate and channel count, encoded to Opus as on Windows.
//! The agent's own sound is left out. Needs the Screen Recording permission,
//! like the picture. No virtual audio driver is needed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, AudioBuffer, AudioBufferList,
};
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCStream, SCStreamConfiguration, SCStreamOutput, SCStreamOutputType,
};

use super::AudioCapture;
use crate::capture::macos_sck::{shareable_content, wait_completion};
use crate::error::MediaError;
use crate::types::{AudioCaptureConfig, EncodedAudioFrame};

/// Opus encoding of the delivered samples, frame by frame.
struct Encoding {
    encoder: opus::Encoder,
    pcm: Vec<f32>,
    samples_per_frame: usize,
    frame_samples: usize,
    sample_rate: u32,
    channels: u16,
    started: Instant,
    tx: mpsc::SyncSender<EncodedAudioFrame>,
    sent: u64,
}

impl Encoding {
    fn push(&mut self, interleaved: &[f32]) {
        self.pcm.extend_from_slice(interleaved);
        while self.pcm.len() >= self.samples_per_frame {
            let frame: Vec<f32> = self.pcm.drain(..self.samples_per_frame).collect();
            let mut out = vec![0u8; 4000];
            match self.encoder.encode_float(&frame, &mut out) {
                Ok(len) => {
                    out.truncate(len);
                    self.sent += 1;
                    if self.sent % 500 == 1 {
                        log::debug!(
                            "macOS sound: {} Opus frames so far ({} bytes this one)",
                            self.sent,
                            len
                        );
                    }
                    let _ = self.tx.try_send(EncodedAudioFrame {
                        data: out,
                        pts: self.started.elapsed().as_micros() as u64,
                        duration: self.frame_samples as u64 * 1_000_000
                            / u64::from(self.sample_rate),
                        sample_rate: self.sample_rate,
                        channels: self.channels,
                    });
                }
                Err(e) => log::warn!("Opus encode error: {e}"),
            }
        }
    }
}

/// The samples of an audio sample buffer, interleaved to `channels`.
/// ScreenCaptureKit gives Float32, usually planar (one buffer per channel);
/// they are copied into buffers of ours (CMSampleBufferCopyPCMDataIntoAudioBufferList).
fn interleaved_samples(sample: &CMSampleBuffer, channels: usize) -> Option<Vec<f32>> {
    let frames = unsafe { sample.num_samples() } as usize;
    if frames == 0 {
        return None;
    }
    let format = unsafe { sample.format_description() }?;
    let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref() }?;
    if asbd.mBitsPerChannel != 32 || asbd.mFormatFlags & kAudioFormatFlagIsFloat == 0 {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            log::warn!(
                "macOS sound: unexpected sample format ({} bits, flags 0x{:x})",
                asbd.mBitsPerChannel,
                asbd.mFormatFlags
            )
        });
        return None;
    }
    let have = (asbd.mChannelsPerFrame as usize).max(1);
    let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
    let (n_buffers, per_buffer) = if planar {
        (have, frames)
    } else {
        (1, frames * have)
    };
    let mut planes: Vec<Vec<f32>> = vec![vec![0f32; per_buffer]; n_buffers];
    // An AudioBufferList with room for n_buffers entries.
    let header = std::mem::size_of::<AudioBufferList>() - std::mem::size_of::<AudioBuffer>();
    let size = header + n_buffers * std::mem::size_of::<AudioBuffer>();
    let mut storage = vec![0u64; size.div_ceil(8)];
    let list = storage.as_mut_ptr() as *mut AudioBufferList;
    unsafe {
        (*list).mNumberBuffers = n_buffers as u32;
        let entries = (list as *mut u8).add(header) as *mut AudioBuffer;
        for (i, plane) in planes.iter_mut().enumerate() {
            entries.add(i).write(AudioBuffer {
                mNumberChannels: if planar { 1 } else { have as u32 },
                mDataByteSize: (plane.len() * 4) as u32,
                mData: plane.as_mut_ptr().cast(),
            });
        }
    }
    let status = unsafe {
        sample.copy_pcm_data_into_audio_buffer_list(0, frames as i32, std::ptr::NonNull::new(list)?)
    };
    if status != 0 {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            log::warn!("macOS sound: the samples could not be read (CoreMedia status {status})")
        });
        return None;
    }
    let at = |frame: usize, ch: usize| -> f32 {
        let ch = ch.min(have - 1);
        if planar {
            planes[ch][frame]
        } else {
            planes[0][frame * have + ch]
        }
    };
    let mut out = Vec::with_capacity(frames * channels);
    for f in 0..frames {
        for c in 0..channels {
            out.push(at(f, c));
        }
    }
    Some(out)
}

struct OutputIvars {
    encoding: Mutex<Encoding>,
    channels: usize,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[name = "LunarisAudioOutput"]
    #[ivars = OutputIvars]
    struct AudioOutput;

    unsafe impl NSObjectProtocol for AudioOutput {}

    unsafe impl SCStreamOutput for AudioOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind != SCStreamOutputType::Audio {
                return;
            }
            let ivars = self.ivars();
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| {
                log::info!(
                    "macOS sound: first samples from ScreenCaptureKit ({} frames)",
                    unsafe { sample.num_samples() }
                )
            });
            if let Some(samples) = interleaved_samples(sample, ivars.channels) {
                ivars
                    .encoding
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(&samples);
            }
        }
    }
);

impl AudioOutput {
    fn new(encoding: Encoding, channels: usize) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars {
            encoding: Mutex::new(encoding),
            channels,
        });
        unsafe { msg_send![super(this), init] }
    }
}

pub struct MacOsAudioCapture {
    stream: Option<Retained<SCStream>>,
    _output: Option<Retained<AudioOutput>>,
    _queue: Option<DispatchRetained<DispatchQueue>>,
    rx: Option<mpsc::Receiver<EncodedAudioFrame>>,
    stopping: Arc<AtomicBool>,
}

// SAFETY: the SCStream is started and stopped through &mut self only.
unsafe impl Send for MacOsAudioCapture {}

impl MacOsAudioCapture {
    pub fn new() -> Result<Self, MediaError> {
        Ok(Self {
            stream: None,
            _output: None,
            _queue: None,
            rx: None,
            stopping: Arc::new(AtomicBool::new(false)),
        })
    }
}

impl AudioCapture for MacOsAudioCapture {
    fn start(&mut self, config: &AudioCaptureConfig) -> Result<(), MediaError> {
        if self.stream.is_some() {
            return Err(MediaError::AudioError(
                "Audio capture already started".into(),
            ));
        }
        let channels = config.channels.clamp(1, 2);
        let sample_rate = config.sample_rate;
        let mut encoder = opus::Encoder::new(
            sample_rate,
            if channels == 1 {
                opus::Channels::Mono
            } else {
                opus::Channels::Stereo
            },
            opus::Application::LowDelay,
        )
        .map_err(|e| MediaError::AudioError(format!("Opus encoder init failed: {e}")))?;
        encoder
            .set_bitrate(opus::Bitrate::Bits(128_000))
            .map_err(|e| MediaError::AudioError(format!("Opus set_bitrate failed: {e}")))?;
        let frame_samples = (sample_rate * config.frame_size_ms / 1000) as usize;
        let (tx, rx) = mpsc::sync_channel(64);
        let encoding = Encoding {
            encoder,
            pcm: Vec::new(),
            samples_per_frame: frame_samples * channels as usize,
            frame_samples,
            sample_rate,
            channels,
            started: Instant::now(),
            tx,
            sent: 0,
        };

        let content = shareable_content()?;
        let display = unsafe { content.displays() }
            .to_vec()
            .into_iter()
            .next()
            .ok_or_else(|| {
                MediaError::AudioError("no display to attach the sound capture to".into())
            })?;
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::new(),
            )
        };
        let sc = unsafe { SCStreamConfiguration::new() };
        unsafe {
            sc.setCapturesAudio(true);
            sc.setExcludesCurrentProcessAudio(true);
            sc.setSampleRate(sample_rate as isize);
            sc.setChannelCount(channels as isize);
            // The picture this stream must have: as small and rare as can be.
            sc.setWidth(2);
            sc.setHeight(2);
            sc.setMinimumFrameInterval(CMTime::new(1, 1));
            sc.setQueueDepth(3);
        }
        let output = AudioOutput::new(encoding, channels as usize);
        let queue = DispatchQueue::new("lunaris.audio", None);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &sc, None)
        };
        for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Screen] {
            unsafe {
                stream.addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    kind,
                    Some(&queue),
                )
            }
            .map_err(|e| {
                MediaError::AudioError(format!("ScreenCaptureKit: {}", e.localizedDescription()))
            })?;
        }
        wait_completion(|done| unsafe { stream.startCaptureWithCompletionHandler(Some(done)) })
            .map_err(|e| MediaError::AudioError(e.to_string()))?;
        log::info!("macOS sound capture (ScreenCaptureKit): {sample_rate} Hz, {channels} ch, {} ms Opus frames", config.frame_size_ms);
        self.stopping.store(false, Ordering::Relaxed);
        self.stream = Some(stream);
        self._output = Some(output);
        self._queue = Some(queue);
        self.rx = Some(rx);
        Ok(())
    }

    fn next_frame(&mut self) -> Result<EncodedAudioFrame, MediaError> {
        let rx = self
            .rx
            .as_ref()
            .ok_or_else(|| MediaError::AudioError("Audio capture not started".into()))?;
        loop {
            const WAIT: Duration = Duration::from_millis(100);
            match rx.recv_timeout(WAIT) {
                Ok(frame) => return Ok(frame),
                Err(mpsc::RecvTimeoutError::Timeout) if !self.stopping.load(Ordering::Relaxed) => {
                    // Nothing delivered (macOS may send nothing while all is
                    // quiet): silence, as a loopback device would give, so
                    // the sound keeps its clock and the caller its turns.
                    if let Some(output) = &self._output {
                        let mut enc = output
                            .ivars()
                            .encoding
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if enc.pcm.is_empty() {
                            // As much silence as the time waited.
                            let frames = (WAIT.as_micros() as usize * enc.sample_rate as usize
                                / 1_000_000)
                                / enc.frame_samples.max(1);
                            let silence = vec![0f32; enc.samples_per_frame * frames.max(1)];
                            enc.push(&silence);
                        }
                    }
                }
                Err(_) => return Err(MediaError::AudioError("Audio frame channel closed".into())),
            }
        }
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(stream) = self.stream.take() {
            let _ = wait_completion(|done| unsafe {
                stream.stopCaptureWithCompletionHandler(Some(done))
            });
            log::info!("macOS sound capture stopped");
        }
        self._output = None;
        self._queue = None;
        self.rx = None;
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.stream.is_some()
    }
}

impl Drop for MacOsAudioCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
