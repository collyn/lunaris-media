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
use objc2::{define_class, msg_send, AnyThread, DefinedClass, Message};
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
    /// What ScreenCaptureKit says of the picture: the part of it the
    /// content fills (pixels) and how much the content was scaled to fit
    /// (a window with a sheet larger than itself: below 1).
    content: Option<(f64, f64, f64)>,
    /// Counts delivered frames, to tell a new one from the one already taken.
    seq: u64,
}

#[derive(Default)]
struct Slot {
    latest: Mutex<Option<Latest>>,
    ready: Condvar,
    /// Keep the buffers (zero copy) instead of copying BGRA out.
    zero_copy: bool,
    /// Pictures stored so far (the BGRA copy takes the latest out to reuse
    /// its memory: the count is not read from it).
    count: std::sync::atomic::AtomicU64,
}

impl Slot {
    fn new(zero_copy: bool) -> Self {
        Self {
            zero_copy,
            ..Default::default()
        }
    }

    fn store(&self, picture: Picture, width: usize, height: usize, content: Option<(f64, f64, f64)>) {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        let seq = self.count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        *latest = Some(Latest {
            picture,
            width: width as u32,
            height: height as u32,
            content,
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
        let content = frame_content(sample);
        if self.zero_copy {
            let (width, height) = (
                CVPixelBufferGetWidth(&pixels),
                CVPixelBufferGetHeight(&pixels),
            );
            if width > 0 && height > 0 {
                self.store(Picture::Surface(Surface(pixels)), width, height, content);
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
            self.store(Picture::Bgra(data), width, height, content);
        }
        unsafe { CVPixelBufferUnlockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) };
    }
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetSampleAttachmentsArray(
        sample: *mut std::ffi::c_void,
        create: u8,
    ) -> core_foundation::array::CFArrayRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGRectMakeWithDictionaryRepresentation(
        dict: core_foundation::dictionary::CFDictionaryRef,
        rect: *mut core_graphics::geometry::CGRect,
    ) -> bool;
}

/// A frame's SCStreamFrameInfo content rect (its size) and content scale.
fn frame_content(sample: &CMSampleBuffer) -> Option<(f64, f64, f64)> {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    let array = unsafe {
        CMSampleBufferGetSampleAttachmentsArray(sample as *const CMSampleBuffer as *mut std::ffi::c_void, 0)
    };
    if array.is_null() {
        return None;
    }
    // SAFETY: the sample's own array (get rule), of dictionaries.
    let array: core_foundation::array::CFArray<CFDictionary<CFString, CFType>> =
        unsafe { core_foundation::array::CFArray::wrap_under_get_rule(array) };
    let info = array.get(0)?;
    // The keys are NSStrings, toll-free CFStrings.
    let key = |k: &objc2_foundation::NSString| unsafe {
        CFString::wrap_under_get_rule(k as *const objc2_foundation::NSString as core_foundation::string::CFStringRef)
    };
    let scale = info
        .find(key(unsafe { objc2_screen_capture_kit::SCStreamFrameInfoContentScale }))
        .and_then(|v| v.downcast::<CFNumber>())
        .and_then(|n| n.to_f64())?;
    let rect = info.find(key(unsafe { objc2_screen_capture_kit::SCStreamFrameInfoContentRect }))?;
    let mut r = core_graphics::geometry::CGRect::new(
        &core_graphics::geometry::CGPoint::new(0.0, 0.0),
        &core_graphics::geometry::CGSize::new(0.0, 0.0),
    );
    if !unsafe { CGRectMakeWithDictionaryRepresentation(rect.as_CFTypeRef() as _, &mut r) } {
        return None;
    }
    Some((r.size.width, r.size.height, scale))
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

/// A stream's filter and configuration, handed to a blocking thread.
struct Objects(Retained<SCContentFilter>, Retained<SCStreamConfiguration>);
// SAFETY: only read there, while the stream that owns them waits.
unsafe impl Send for Objects {}

/// One screenshot of `filter` as `config` says, stored as a delivered
/// picture.
fn screenshot_into(filter: &SCContentFilter, config: &SCStreamConfiguration, slot: &Arc<Slot>) -> Result<(), MediaError> {
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let tx = Mutex::new(tx);
    let into = slot.clone();
    let block = block2::RcBlock::new(move |sample: *mut CMSampleBuffer, err: *mut objc2_foundation::NSError| {
        let answer = if let Some(sample) = unsafe { sample.as_ref() } {
            into.put(sample);
            Ok(())
        } else if err.is_null() {
            Err("no picture".to_string())
        } else {
            Err(unsafe { (*err).localizedDescription() }.to_string())
        };
        let _ = tx.lock().map(|tx| tx.send(answer));
    });
    unsafe {
        objc2_screen_capture_kit::SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
            filter,
            config,
            Some(&block),
        )
    };
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(r) => r.map_err(MediaError::CaptureError),
        Err(_) => Err(MediaError::CaptureError("the screenshot did not come".into())),
    }
}

pub struct ScreenCaptureKitCapture {
    stream: Option<Retained<SCStream>>,
    /// The stream's configuration (a window's stream changes its size).
    config: Option<Retained<SCStreamConfiguration>>,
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
    /// The stream's filter (for a screenshot when it sends nothing).
    filter: Option<Retained<SCContentFilter>>,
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
            config: None,
            awake: None,
            output: None,
            _queue: None,
            slot: Arc::new(Slot::new(true)),
            last: None,
            taken_seq: 0,
            frame_interval: Duration::from_millis(16),
            started_at: Instant::now(),
            filter: None,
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
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            )
        };
        self.run(&filter, width, height, config.fps, zero_copy, |_| {}, &format!("display {id}"))
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        self.take_frame().await
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        self.end()
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.frame_interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.stream.is_some()
    }
}

impl ScreenCaptureKitCapture {
    /// Streams what `filter` shows at `width`x`height`; `more` sets the
    /// rest of the configuration.
    fn run(
        &mut self,
        filter: &SCContentFilter,
        width: u32,
        height: u32,
        fps: u32,
        zero_copy: bool,
        more: impl FnOnce(&SCStreamConfiguration),
        what: &str,
    ) -> Result<(), MediaError> {
        let fps = fps.max(1) as i32;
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
        more(&stream_config);

        let slot = Arc::new(Slot::new(zero_copy));
        let output = CaptureOutput::new(slot.clone());
        let queue = DispatchQueue::new("lunaris.capture", None);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                filter,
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
            "ScreenCaptureKit capture of {what} at {width}x{height}, up to {fps} fps ({})",
            if zero_copy {
                "zero copy: NV12 IOSurfaces to VideoToolbox"
            } else {
                "BGRA copied through the CPU"
            }
        );

        self.stream = Some(stream);
        self.filter = Some(filter.retain());
        self.config = Some(stream_config);
        self.output = Some(output);
        self._queue = Some(queue);
        self.slot = slot;
        self.last = None;
        self.taken_seq = 0;
        self.frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
        self.started_at = Instant::now();
        Ok(())
    }

    /// Gives the stream's pictures the size `width`x`height`.
    fn resize(&mut self, width: u32, height: u32) -> Result<(), MediaError> {
        let (Some(stream), Some(config)) = (self.stream.as_ref(), self.config.as_ref()) else {
            return Err(MediaError::CaptureNotStarted);
        };
        unsafe {
            config.setWidth(width as usize);
            config.setHeight(height as usize);
        }
        wait_completion(|done| unsafe { stream.updateConfiguration_completionHandler(config, Some(done)) })
    }

    /// Streams only `rect` (points, in the filter's content; none: all of
    /// it) at `width`x`height`.
    fn set_source(&mut self, rect: Option<(f64, f64, f64, f64)>, width: u32, height: u32) -> Result<(), MediaError> {
        let (Some(stream), Some(config)) = (self.stream.as_ref(), self.config.as_ref()) else {
            return Err(MediaError::CaptureNotStarted);
        };
        let (x, y, w, h) = rect.unwrap_or_default();
        unsafe {
            config.setWidth(width as usize);
            config.setHeight(height as usize);
            config.setSourceRect(objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(x, y),
                objc2_core_foundation::CGSize::new(w, h),
            ));
        }
        wait_completion(|done| unsafe { stream.updateConfiguration_completionHandler(config, Some(done)) })
    }

    /// The first picture: a still window (or one on another Space) may
    /// send none until something in it changes. As OpenUU does: no picture
    /// 140, 450 or 900 ms after the start, a screenshot of the same filter
    /// is taken in its place.
    async fn first_picture(&mut self) {
        if self.slot.latest.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return;
        }
        for at in [140u64, 450, 900] {
            let since = self.started_at.elapsed();
            let slot = self.slot.clone();
            let wait = Duration::from_millis(at).saturating_sub(since);
            let came = tokio::task::spawn_blocking(move || {
                let latest = slot.latest.lock().unwrap_or_else(|e| e.into_inner());
                slot.ready.wait_timeout_while(latest, wait, |l| l.is_none()).map(|(l, _)| l.is_some()).unwrap_or(true)
            })
            .await
            .unwrap_or(true);
            if came {
                return;
            }
            let (Some(filter), Some(config)) = (self.filter.clone(), self.config.clone()) else { return };
            let slot = self.slot.clone();
            let objects = Objects(filter, config);
            let shot = tokio::task::spawn_blocking(move || {
                let objects = objects;
                screenshot_into(&objects.0, &objects.1, &slot)
            })
            .await;
            match shot {
                Ok(Ok(())) => {
                    log::info!("ScreenCaptureKit sent no picture in {at} ms: a screenshot in its place");
                    return;
                }
                Ok(Err(e)) => log::debug!("Screenshot in place of a first picture: {e}"),
                Err(_) => return,
            }
        }
    }

    async fn take_frame(&mut self) -> Result<CapturedFrame, MediaError> {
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
        if self.last.is_none() {
            self.first_picture().await;
        }
        let wait = if self.last.is_none() {
            Duration::from_secs(1)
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

    fn end(&mut self) -> Result<(), MediaError> {
        self.config = None;
        self.filter = None;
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
}

/// Window streams find their window among all of the desktop's, off screen
/// ones included (another Space, behind others).
fn all_windows_content() -> Result<Retained<SCShareableContent>, MediaError> {
    super::macos_sck::shareable_content_all()
}

/// How long a new size of a window's content must hold before the stream
/// takes it (a sheet slides in over ~0.25 s, a window being resized).
const SIZE_SETTLES: Duration = Duration::from_millis(250);

/// How often the window's place is looked at again for the pointer mapping.
const PLACE_EVERY: Duration = Duration::from_millis(200);

/// The capture of one application window (`window:<CGWindowID>`):
/// ScreenCaptureKit's desktop-independent window filter, without its
/// shadow, with its child windows (menus, sheets: windows of their own,
/// drawn in). The stream follows the window's size, and the size of the
/// window with its sheets when one is larger than it (ScreenCaptureKit
/// otherwise shrinks the whole to fit: told by each frame's content rect
/// and scale).
pub struct MacWindowCapture {
    sck: ScreenCaptureKitCapture,
    handle: isize,
    display_id: String,
    /// The pictures' size (pixels) and the points to pixels scale.
    size: Option<(u32, u32)>,
    scale: f64,
    /// A different size the content asks for, and since when.
    wanted: Option<((u32, u32), Instant)>,
    reinit: bool,
    /// The region last given to the pointer mapping (points), and when.
    region: Option<(i32, i32, u32, u32)>,
    region_at: Option<Instant>,
    /// A picture was sent (a minimised window sends none: the last stays).
    pictured: bool,
    /// Points cut off the top: a window in its own full screen is often
    /// pictured with its hidden title bar above the screen (1080 + 44
    /// points on a 1080 screen), black in the viewer and the rest pushed
    /// down; only what is on the screen is streamed.
    cut_top: f64,
}

/// A window stream's settings.
fn window_settings(c: &SCStreamConfiguration) {
    unsafe {
        // The frame alone, as the viewer's window has no shadow; its menus
        // and sheets drawn in.
        c.setIgnoreShadowsSingleWindow(true);
        c.setIncludeChildWindows(true);
        // As OpenUU does: the window's own pixels on a Retina screen, all of
        // it when it reaches past the screen's edge, and no "presenter
        // overlay" alert.
        c.setCaptureResolution(objc2_screen_capture_kit::SCCaptureResolutionType::Best);
        c.setIgnoreGlobalClipSingleWindow(true);
        c.setPresenterOverlayPrivacyAlertSetting(objc2_screen_capture_kit::SCPresenterOverlayAlertSetting::Never);
    }
}

// SAFETY: as ScreenCaptureKitCapture's.
unsafe impl Send for MacWindowCapture {}
unsafe impl Sync for MacWindowCapture {}

impl MacWindowCapture {
    pub fn new() -> Result<Self, MediaError> {
        Ok(Self {
            sck: ScreenCaptureKitCapture::new()?,
            handle: 0,
            display_id: String::new(),
            size: None,
            scale: 1.0,
            wanted: None,
            reinit: false,
            region: None,
            region_at: None,
            pictured: false,
            cut_top: 0.0,
        })
    }

    /// The pointer of this stream lands where the window (with its sheets,
    /// when they make the picture larger) is now.
    fn map_input(&mut self, force: bool) {
        if !force && self.region_at.is_some_and(|at| at.elapsed() < PLACE_EVERY) {
            return;
        }
        self.region_at = Some(Instant::now());
        let Some(w) = super::macos_windows::window(self.handle) else { return };
        let frame = w.geometry;
        let mut region = frame;
        if let Some((pw, ph)) = self.size {
            let points = ((pw as f64 / self.scale).round() as i32, (ph as f64 / self.scale).round() as i32);
            if (points.0 - frame.2 as i32).abs() > 2 || (points.1 - frame.3 as i32).abs() > 2 {
                let bounds = super::macos_windows::sheets_of(self.handle)
                    .into_iter()
                    .fold(frame, super::macos_windows::union);
                if (bounds.2 as i32 - points.0).abs() <= 4 && (bounds.3 as i32 - points.1).abs() <= 4 {
                    region = bounds;
                }
            }
        }
        if self.region == Some(region) || region.2 == 0 || region.3 == 0 {
            return;
        }
        self.region = Some(region);
        crate::input::set_capture_region_for(
            &self.display_id,
            crate::input::ScreenRegion { x: region.0, y: region.1, width: region.2 as i32, height: region.3 as i32 },
        );
    }

    /// A window in its own full screen pictured taller than its frame (its
    /// hidden title bar above the screen): only its frame is streamed, the
    /// bottom of the picture. Back when the strip goes (what is cut comes
    /// out shorter than the frame) or the window leaves full screen.
    /// `Some`: what next_frame returns.
    fn follow_full_screen(&mut self) -> Result<Option<Result<CapturedFrame, MediaError>>, MediaError> {
        let Some(content) = self.content_size() else { return Ok(None) };
        let scale = self.scale.max(1.0);
        let content_h = content.1 as f64 / scale;
        let full = super::macos_windows::window(self.handle)
            .filter(|w| w.state & super::macos_windows::state::FULLSCREEN != 0)
            .map(|w| (w.geometry.2 as f64, w.geometry.3 as f64));
        let pixels = |w: f64, h: f64| (even((w * scale).round() as u32), even((h * scale).round() as u32));
        let cut = match (full, self.cut_top > 0.0) {
            (Some((w, h)), false) if content_h > h + 2.0 => Some((content_h - h, w, h)),
            (Some((w, h)), true) if content_h < h - 2.0 => Some((0.0, w, h)),
            (None, true) => {
                // Out of full screen: all of the window again; its new size
                // follows as any other.
                let size = self.size.unwrap_or(content);
                self.sck.set_source(None, size.0, size.1)?;
                self.cut_top = 0.0;
                return Ok(Some(Ok(empty_frame())));
            }
            _ => None,
        };
        let Some((top, w, h)) = cut else { return Ok(None) };
        let size = pixels(w, h);
        log::info!("Window {}: full screen, {} points cut off the top ({}x{})", self.handle, top.round(), size.0, size.1);
        self.sck.set_source((top > 0.0).then_some((0.0, top, w, h)), size.0, size.1)?;
        self.cut_top = top;
        self.size = Some(size);
        self.wanted = None;
        self.reinit = true;
        self.map_input(true);
        Ok(Some(Err(MediaError::CaptureReinit)))
    }

    /// The size the latest picture's content asks for: its content rect
    /// over its content scale.
    fn content_size(&self) -> Option<(u32, u32)> {
        let latest = self.sck.slot.latest.lock().unwrap_or_else(|e| e.into_inner());
        content_pixels(latest.as_ref()?.content?, self.scale)
    }
}

/// The pixels a picture's content needs: contentRect (points) over
/// contentScale (below 1 when it was shrunk to fit: a sheet larger than its
/// window), at the screen's scale (`size` is in pixels), even for NV12.
fn content_pixels(content: (f64, f64, f64), screen_scale: f64) -> Option<(u32, u32)> {
    let (w, h, scale) = content;
    let px = screen_scale.max(1.0);
    (scale > 0.01 && w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite())
        .then(|| (even((w / scale * px).round() as u32), even((h / scale * px).round() as u32)))
}

/// Two sizes differ by more than rounding (a point or two).
fn size_differs(a: (u32, u32), b: (u32, u32)) -> bool {
    (a.0 as i64 - b.0 as i64).abs() > 2 || (a.1 as i64 - b.1 as i64).abs() > 2
}

/// Even: NV12 needs it.
fn even(v: u32) -> u32 {
    (v + 1) & !1
}

fn empty_frame() -> CapturedFrame {
    CapturedFrame {
        buffer: GpuBuffer::CpuBuffer { data: Vec::new(), stride: 0, format: PixelFormat::BGRA, width: 0, height: 0 },
        timestamp_us: 0,
        width: 0,
        height: 0,
        format: PixelFormat::BGRA,
        is_new_frame: false,
        cursor: None,
    }
}

#[async_trait::async_trait]
impl ScreenCapture for MacWindowCapture {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        Ok(super::macos_windows::windows()
            .into_iter()
            .map(|w| DisplayInfo {
                id: format!("window:{}", w.handle),
                name: w.title,
                width: w.geometry.2,
                height: w.geometry.3,
                refresh_rate: 60.0,
                is_primary: false,
            })
            .collect())
    }

    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        let handle = super::macos_windows::parse_window_id(display_id)
            .ok_or_else(|| MediaError::CaptureError(format!("not a window id: {display_id}")))?;
        if std::mem::take(&mut self.reinit) && handle == self.handle && self.sck.is_capturing() {
            // A new size: the stream goes on, the encoder is made again.
            return Ok(());
        }
        self.sck.end().ok();
        let content = all_windows_content()?;
        let window = unsafe { content.windows() }
            .to_vec()
            .into_iter()
            .find(|w| unsafe { w.windowID() } as isize == handle)
            .ok_or_else(|| MediaError::CaptureError(format!("window {handle} is not offered by ScreenCaptureKit")))?;
        let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) };
        let scale = unsafe { filter.pointPixelScale() } as f64;
        let rect = unsafe { filter.contentRect() };
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let (width, height) = (even((rect.size.width * scale).round() as u32), even((rect.size.height * scale).round() as u32));
        let zero_copy = std::env::var("LUNARIS_MAC_ZERO_COPY").map_or(true, |v| v != "0");
        let fps = config.fps;
        {
            self.sck.run(
                &filter,
                width.max(2),
                height.max(2),
                fps,
                zero_copy,
                window_settings,
                &format!("window {handle}"),
            )
        }?;
        self.pictured = false;
        self.cut_top = 0.0;
        // As a display's stream: the screen asleep draws no window.
        self.sck.awake = DisplayAwake::hold();
        self.handle = handle;
        self.display_id = display_id.to_string();
        self.size = Some((width.max(2), height.max(2)));
        self.scale = scale;
        self.wanted = None;
        self.region = None;
        self.map_input(true);
        log::info!("Window {handle}: {width}x{height} pictures (scale {scale})");
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        if !super::macos_windows::exists(self.handle) {
            // Closed: the pipeline ends.
            return Err(MediaError::SourceClosed);
        }
        self.map_input(false);
        if super::macos_windows::screen_locked() {
            let _ = self.sck.take_frame().await;
            return Ok(empty_frame());
        }
        // Minimised (OpenUU stops streaming it): no picture comes until it
        // is shown again; the last one stays, none is not an error.
        let minimized = super::macos_windows::window(self.handle)
            .is_some_and(|w| w.state & super::macos_windows::state::MINIMIZED != 0);
        if minimized && !self.pictured {
            tokio::time::sleep(Duration::from_millis(50)).await;
            return Ok(empty_frame());
        }
        let frame = match self.sck.take_frame().await {
            Ok(f) => f,
            Err(_) if minimized => return Ok(empty_frame()),
            Err(e) => return Err(e),
        };
        self.pictured = true;
        if let Some(reinit) = self.follow_full_screen()? {
            return reinit;
        }
        // Its content asks for another size (the window resized, a sheet
        // larger than it): once that holds, the stream takes it.
        if let (Some(size), Some(content)) = (self.size, self.content_size()) {
            let differs = size_differs(content, size);
            if !differs {
                self.wanted = None;
            } else {
                match self.wanted {
                    Some((w, since)) if w == content && since.elapsed() >= SIZE_SETTLES => {
                        log::info!("Window {}: now {}x{}", self.handle, content.0, content.1);
                        self.sck.resize(content.0, content.1)?;
                        self.size = Some(content);
                        self.wanted = None;
                        self.reinit = true;
                        self.map_input(true);
                        return Err(MediaError::CaptureReinit);
                    }
                    Some((w, _)) if w == content => {}
                    _ => self.wanted = Some((content, Instant::now())),
                }
                // Meanwhile its pictures are not sent: a window smaller than
                // the stream is drawn in its top left corner, the rest of the
                // picture left as the buffer was (black, bits of an older
                // picture); a larger one is cut. The viewer keeps the last
                // whole picture until the stream takes the new size.
                return Ok(empty_frame());
            }
        }
        if frame.width > 0 && Some((frame.width, frame.height)) != self.size {
            // A picture of the size before (still on its way).
            return Ok(empty_frame());
        }
        Ok(frame)
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        if self.reinit {
            return Ok(());
        }
        self.sck.end()
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.sck.set_fps(fps).await
    }

    fn is_capturing(&self) -> bool {
        self.sck.is_capturing()
    }

    fn stream_size(&self) -> Option<(u32, u32)> {
        self.size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_picture_counts_as_new_when_its_memory_is_reused() {
        // The BGRA copy takes the latest picture out to reuse its memory:
        // the next one must still be numbered after it (it was numbered 1
        // again, and only the first picture of a stream was sent).
        let slot = Slot::new(false);
        let mut seen = Vec::new();
        for _ in 0..3 {
            let reuse = slot.latest.lock().unwrap().take();
            let data = match reuse {
                Some(Latest { picture: Picture::Bgra(d), .. }) => d,
                _ => vec![0u8; 16],
            };
            slot.store(Picture::Bgra(data), 2, 2, None);
            seen.push(slot.latest.lock().unwrap().as_ref().unwrap().seq);
        }
        assert_eq!(seen, vec![1, 2, 3]);
    }

    #[test]
    fn content_is_measured_in_the_streams_pixels() {
        // A window of 646x418 points on a screen of scale 1 and 2.
        assert_eq!(content_pixels((646.0, 418.0, 1.0), 1.0), Some((646, 418)));
        assert_eq!(content_pixels((646.0, 418.0, 1.0), 2.0), Some((1292, 836)));
        // A sheet larger than its window: shrunk to fit (0.833), its real
        // size is the rect over the scale.
        assert_eq!(content_pixels((646.0, 542.8, 0.8325), 1.0), Some((776, 652)));
        // Odd sizes made even (NV12).
        assert_eq!(content_pixels((645.0, 417.0, 1.0), 1.0), Some((646, 418)));
        // A screen scale below 1 is not one: taken as 1.
        assert_eq!(content_pixels((100.0, 50.0, 1.0), 0.0), Some((100, 50)));
    }

    #[test]
    fn content_without_a_size_asks_for_none() {
        for c in [(0.0, 418.0, 1.0), (646.0, 0.0, 1.0), (646.0, 418.0, 0.0), (f64::NAN, 418.0, 1.0), (f64::INFINITY, 1.0, 1.0)] {
            assert_eq!(content_pixels(c, 1.0), None, "{c:?}");
        }
    }

    #[test]
    fn a_size_differs_beyond_rounding() {
        assert!(!size_differs((646, 418), (646, 418)));
        assert!(!size_differs((646, 418), (648, 416)), "two pixels: rounding");
        assert!(size_differs((646, 418), (649, 418)));
        assert!(size_differs((646, 418), (646, 415)));
        assert!(size_differs((0, 0), (u32::MAX, u32::MAX)), "no overflow");
    }

    #[test]
    fn an_empty_frame_is_not_new() {
        let f = empty_frame();
        assert!(!f.is_new_frame);
        assert_eq!((f.width, f.height), (0, 0));
    }
}
