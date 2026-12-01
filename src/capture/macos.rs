//! macOS screen capture with ScreenCaptureKit (macOS 12.3+), through the
//! objc2 bindings (no Swift build step, builds with any recent SDK).
//!
//! Follows Sunshine's macOS capture (src/platform/macos/sc_capture.mm, GPL-3.0):
//! one SCStream per display, the pointer drawn into the picture, a minimum
//! frame interval slightly below 1/fps (exactly 1/fps beats against
//! WindowServer's delivery clock and drops frames that arrive a little
//! early), a queue depth of 8, and a "latest wins" slot: only the newest
//! frame is kept, the pipeline paces the stream.
//!
//! Zero copy (the default): frames stay in their IOSurface as NV12
//! ("420v"), scaled by WindowServer to the encoded size, and go to
//! VideoToolbox as CVPixelBuffers (GpuBuffer::CVPixelBuffer), as Sunshine's
//! nv12_zero_device does. `LUNARIS_MAC_ZERO_COPY=0` copies BGRA through the
//! CPU instead (CpuBuffer). Needs the Screen Recording permission (System Settings > Privacy &
//! Security), which macOS asks for at the first capture.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVPixelBuffer,
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamOutput, SCStreamOutputType,
};

use super::gpu_buffer::GpuBuffer;
use super::macos_sck::{shareable_content, wait_completion};
use super::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::{DisplayInfo, PixelFormat, StreamConfig};

/// A delivered picture: its IOSurface-backed buffer (zero copy), or the
/// pixels copied out as tightly packed BGRA.
#[derive(Clone)]
enum Picture {
    Surface(Surface),
    Bgra(Vec<u8>),
}

/// A CVPixelBuffer held between ScreenCaptureKit's queue and the pipeline.
#[derive(Clone)]
struct Surface(CFRetained<CVPixelBuffer>);
// SAFETY: a CVPixelBuffer is reference counted with atomic retains and its
// IOSurface is not written by WindowServer while a reference is held.
unsafe impl Send for Surface {}

/// The newest frame from ScreenCaptureKit.
#[derive(Clone)]
struct Latest {
    picture: Picture,
    width: u32,
    height: u32,
    /// Counts delivered frames, to tell a new one from the one already taken.
    seq: u64,
}

#[derive(Default)]
struct Slot {
    latest: Mutex<Option<Latest>>,
    ready: Condvar,
    /// Keep the buffers (zero copy) instead of copying BGRA out.
    zero_copy: bool,
}

impl Slot {
    fn new(zero_copy: bool) -> Self {
        Self {
            zero_copy,
            ..Default::default()
        }
    }

    fn store(&self, picture: Picture, width: usize, height: usize) {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        let seq = latest.as_ref().map_or(1, |l| l.seq + 1);
        *latest = Some(Latest {
            picture,
            width: width as u32,
            height: height as u32,
            seq,
        });
        drop(latest);
        self.ready.notify_all();
    }

    /// Takes a delivered frame in: the buffer itself (zero copy), or its
    /// pixels copied out, reusing the previous allocation.
    fn put(&self, sample: &CMSampleBuffer) {
        // Idle/blank updates carry no pixels: nothing changed on screen.
        let Some(pixels) = (unsafe { sample.image_buffer() }) else {
            return;
        };
        if self.zero_copy {
            let (width, height) = (
                CVPixelBufferGetWidth(&pixels),
                CVPixelBufferGetHeight(&pixels),
            );
            if width > 0 && height > 0 {
                self.store(Picture::Surface(Surface(pixels)), width, height);
            }
            return;
        }
        if unsafe { CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) } != 0 {
            return;
        }
        let width = CVPixelBufferGetWidth(&pixels);
        let height = CVPixelBufferGetHeight(&pixels);
        let stride = CVPixelBufferGetBytesPerRow(&pixels);
        let base = CVPixelBufferGetBaseAddress(&pixels) as *const u8;
        let row = width * 4;
        if !base.is_null() && width > 0 && height > 0 && stride >= row {
            // SAFETY: the buffer is locked; it holds `height` rows of `stride` bytes.
            let src = unsafe { std::slice::from_raw_parts(base, stride * (height - 1) + row) };
            let reuse = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
            let mut data = match reuse {
                Some(Latest {
                    picture: Picture::Bgra(d),
                    ..
                }) if d.len() == row * height => d,
                _ => vec![0u8; row * height],
            };
            if stride == row {
                data.copy_from_slice(&src[..row * height]);
            } else {
                for y in 0..height {
                    data[y * row..(y + 1) * row]
                        .copy_from_slice(&src[y * stride..y * stride + row]);
                }
            }
            self.store(Picture::Bgra(data), width, height);
        }
        unsafe { CVPixelBufferUnlockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) };
    }
}

struct OutputIvars {
    slot: Arc<Slot>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[name = "LunarisCaptureOutput"]
    #[ivars = OutputIvars]
    struct CaptureOutput;

    unsafe impl NSObjectProtocol for CaptureOutput {}

    unsafe impl SCStreamOutput for CaptureOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Screen {
                self.ivars().slot.put(sample);
            }
        }
    }
);

impl CaptureOutput {
    fn new(slot: Arc<Slot>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { slot });
        unsafe { msg_send![super(this), init] }
    }
}

/// The pixel size of a display (ScreenCaptureKit reports points, half the
/// pixels on a Retina screen), its refresh rate, and whether it is the main one.
fn display_mode(id: u32) -> (u32, u32, f64, bool) {
    use core_graphics::display::CGDisplay;
    let display = CGDisplay::new(id);
    let (mut w, mut h, mut hz) = (
        display.pixels_wide() as u32,
        display.pixels_high() as u32,
        0.0,
    );
    if let Some(mode) = display.display_mode() {
        w = mode.pixel_width() as u32;
        h = mode.pixel_height() as u32;
        hz = mode.refresh_rate();
    }
    // Built-in panels report 0 Hz.
    let hz = if hz > 0.0 { hz } else { 60.0 };
    (w, h, hz, CGDisplay::main().id == id)
}

/// Keeps the displays on while a viewer watches (as Chrome does while a video
/// plays): released on drop.
struct DisplayAwake(u32);

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        name: core_foundation::string::CFStringRef,
        kind: u32,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionCreateWithName(
        kind: core_foundation::string::CFStringRef,
        level: u32,
        name: core_foundation::string::CFStringRef,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// Wakes sleeping displays, as a key press would (kIOPMUserActiveLocal).
/// A display that sleeps is not offered by ScreenCaptureKit at all.
fn wake_displays() {
    use core_foundation::base::TCFType;
    let name = core_foundation::string::CFString::new("Lunaris: a viewer connected");
    let mut id = 0u32;
    // SAFETY: a CF string and an out parameter; the assertion ends by itself.
    let status =
        unsafe { IOPMAssertionDeclareUserActivity(name.as_concrete_TypeRef(), 0, &mut id) };
    if status != 0 {
        log::warn!("Cannot wake the displays (IOPMAssertionDeclareUserActivity: {status})");
    }
}

impl DisplayAwake {
    fn hold() -> Option<Self> {
        use core_foundation::base::TCFType;
        let kind = core_foundation::string::CFString::new("PreventUserIdleDisplaySleep");
        let name =
            core_foundation::string::CFString::new("Lunaris: the screen is shown to a viewer");
        let mut id = 0u32;
        // SAFETY: CF strings and an out parameter; released in Drop.
        let status = unsafe {
            IOPMAssertionCreateWithName(
                kind.as_concrete_TypeRef(),
                255,
                name.as_concrete_TypeRef(),
                &mut id,
            )
        };
        (status == 0).then_some(Self(id))
    }
}

impl Drop for DisplayAwake {
    fn drop(&mut self) {
        // SAFETY: the assertion this value created.
        unsafe { IOPMAssertionRelease(self.0) };
    }
}

pub struct ScreenCaptureKitCapture {
    stream: Option<Retained<SCStream>>,
    /// The displays kept on while capturing.
    awake: Option<DisplayAwake>,
    /// Kept alive while the stream delivers to it.
    output: Option<Retained<CaptureOutput>>,
    _queue: Option<DispatchRetained<DispatchQueue>>,
    slot: Arc<Slot>,
    /// The frame last handed out: returned again (not new) when nothing
    /// changed, which ScreenCaptureKit signals by sending nothing.
    last: Option<Latest>,
    taken_seq: u64,
    frame_interval: Duration,
    started_at: Instant,
}

// SAFETY: SCStream may be started and stopped from any thread; the objects
// are only used through &mut self.
unsafe impl Send for ScreenCaptureKitCapture {}
// SAFETY: the only &self methods (list_displays, is_capturing) do not touch
// the Objective-C objects.
unsafe impl Sync for ScreenCaptureKitCapture {}

impl ScreenCaptureKitCapture {
    pub fn new() -> Result<Self, MediaError> {
        Ok(Self {
            stream: None,
            awake: None,
            output: None,
            _queue: None,
            slot: Arc::new(Slot::new(true)),
            last: None,
            taken_seq: 0,
            frame_interval: Duration::from_millis(16),
            started_at: Instant::now(),
        })
    }
}

fn displays_of(content: &SCShareableContent) -> Vec<Retained<SCDisplay>> {
    unsafe { content.displays() }.to_vec()
}

#[async_trait::async_trait]
impl ScreenCapture for ScreenCaptureKitCapture {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        let ids: Vec<u32> = tokio::task::spawn_blocking(|| {
            shareable_content().map(|c| {
                displays_of(&c)
                    .iter()
                    .map(|d| unsafe { d.displayID() })
                    .collect()
            })
        })
        .await
        .map_err(|e| MediaError::CaptureError(e.to_string()))??;
        Ok(ids
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                let (width, height, refresh_rate, is_primary) = display_mode(id);
                DisplayInfo {
                    id: id.to_string(),
                    name: format!("Display {}", i + 1),
                    width,
                    height,
                    refresh_rate,
                    is_primary,
                }
            })
            .collect())
    }

    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        if self.stream.is_some() {
            return Err(MediaError::CaptureAlreadyStarted);
        }
        // A viewer is here: the displays are woken and kept on (asleep,
        // ScreenCaptureKit lists none and the session showed black). They
        // take a moment to come back.
        wake_displays();
        self.awake = DisplayAwake::hold();
        let deadline = Instant::now() + Duration::from_secs(5);
        let displays = loop {
            let displays = displays_of(&*shareable_content()?);
            if !displays.is_empty() || Instant::now() >= deadline {
                break displays;
            }
            log::info!("No display yet (asleep?): waiting for it to wake");
            std::thread::sleep(Duration::from_millis(250));
            wake_displays();
        };
        let main = core_graphics::display::CGDisplay::main().id;
        let display = displays
            .iter()
            .find(|d| unsafe { d.displayID() }.to_string() == display_id)
            .or_else(|| displays.iter().find(|d| unsafe { d.displayID() } == main))
            .or_else(|| displays.first())
            .ok_or(MediaError::NoDisplayFound)?;
        let id = unsafe { display.displayID() };
        let zero_copy = std::env::var("LUNARIS_MAC_ZERO_COPY").map_or(true, |v| v != "0");
        // Zero copy: WindowServer scales to the encoded size on the GPU (the
        // encoder takes the buffers as they are). Else the display's own size.
        let (width, height) = match (zero_copy, config.width, config.height) {
            (true, w, h) if w > 0 && h > 0 => (w, h),
            _ => {
                let (w, h, _, _) = display_mode(id);
                (w, h)
            }
        };
        let fps = config.fps.max(1) as i32;

        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            )
        };
        let stream_config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            stream_config.setWidth(width as usize);
            stream_config.setHeight(height as usize);
            stream_config.setPixelFormat(if zero_copy {
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            } else {
                kCVPixelFormatType_32BGRA
            });
            // The pointer goes to the viewer apart (cursor/macos.rs), which
            // draws it where the person's mouse is without the video's delay.
            stream_config.setShowsCursor(false);
            stream_config.setQueueDepth(8);
            stream_config.setMinimumFrameInterval(CMTime::new(9, fps * 10));
        }

        let slot = Arc::new(Slot::new(zero_copy));
        let output = CaptureOutput::new(slot.clone());
        let queue = DispatchQueue::new("lunaris.capture", None);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &stream_config,
                None,
            )
        };
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|e| {
            MediaError::CaptureError(format!("ScreenCaptureKit: {}", e.localizedDescription()))
        })?;
        wait_completion(|done| unsafe { stream.startCaptureWithCompletionHandler(Some(done)) })?;
        log::info!(
            "ScreenCaptureKit capture of display {id} at {width}x{height}, up to {fps} fps ({})",
            if zero_copy {
                "zero copy: NV12 IOSurfaces to VideoToolbox"
            } else {
                "BGRA copied through the CPU"
            }
        );

        self.stream = Some(stream);
        self.output = Some(output);
        self._queue = Some(queue);
        self.slot = slot;
        self.last = None;
        self.taken_seq = 0;
        self.frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
        self.started_at = Instant::now();
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        if self.stream.is_none() {
            return Err(MediaError::CaptureNotStarted);
        }
        // Wait a little for a new frame; nothing new (a still screen) is
        // answered with the last one again. The pipeline's ticker sets the
        // pace: a wait of a whole frame interval made it miss every other
        // tick on a still screen (48-62 fps for 75), so only a quarter of
        // one, for a frame that is just late.
        let slot = self.slot.clone();
        let taken = self.taken_seq;
        let wait = if self.last.is_none() {
            Duration::from_secs(3)
        } else {
            self.frame_interval / 4
        };
        let fresh = tokio::task::spawn_blocking(move || {
            let mut latest = slot.latest.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + wait;
            while latest.as_ref().map_or(true, |l| l.seq == taken) {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                latest = slot
                    .ready
                    .wait_timeout(latest, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            latest.clone()
        })
        .await
        .map_err(|e| MediaError::CaptureError(e.to_string()))?;

        let is_new_frame = fresh.is_some();
        if let Some(f) = fresh {
            self.taken_seq = f.seq;
            self.last = Some(f);
        }
        let Some(last) = self.last.as_ref() else {
            return Err(MediaError::CaptureError(
                "no picture from ScreenCaptureKit yet: is Screen Recording allowed for Lunaris?"
                    .into(),
            ));
        };
        let (buffer, format) = match &last.picture {
            // One more retain, owned by the GpuBuffer (released on drop).
            Picture::Surface(s) => (
                GpuBuffer::CVPixelBuffer {
                    pixel_buffer: CFRetained::into_raw(s.0.clone()).as_ptr().cast(),
                },
                PixelFormat::NV12,
            ),
            Picture::Bgra(data) => (
                GpuBuffer::CpuBuffer {
                    data: data.clone(),
                    stride: last.width * 4,
                    format: PixelFormat::BGRA,
                    width: last.width,
                    height: last.height,
                },
                PixelFormat::BGRA,
            ),
        };
        Ok(CapturedFrame {
            buffer,
            timestamp_us: self.started_at.elapsed().as_micros() as u64,
            width: last.width,
            height: last.height,
            format,
            is_new_frame,
            cursor: None,
        })
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        if let Some(stream) = self.stream.take() {
            let result = wait_completion(|done| unsafe {
                stream.stopCaptureWithCompletionHandler(Some(done))
            });
            log::info!("Stopped ScreenCaptureKit capture");
            result?;
        }
        self.output = None;
        self._queue = None;
        self.last = None;
        self.awake = None;
        Ok(())
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.frame_interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.stream.is_some()
    }
}
