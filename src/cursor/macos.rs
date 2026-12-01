//! macOS pointer: its position, and its picture (NSCursor's current system
//! cursor) each time it changes shape, so the viewer draws the pointer where
//! the person's own mouse is, at once, instead of waiting for it in the
//! video (ScreenCaptureKit leaves it out of the picture: capture/macos.rs).
//!
//! Positions and pictures are in the display's pixels, as on Windows (a Retina
//! display has two pixels to a point).

use objc2::encode::{Encode, Encoding, RefEncode};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};

use super::CursorCapture;
use crate::error::MediaError;
use crate::types::{CursorImage, CursorKind, CursorState};

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    /// A number that changes each time the pointer changes shape (exported by
    /// CoreGraphics; screen recorders such as OBS use it for this).
    fn CGSCurrentCursorSeed() -> i32;
    fn CGCursorIsVisible() -> u32;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}
// SAFETY: NSPoint is CGPoint { CGFloat, CGFloat }.
unsafe impl Encode for Point {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    width: f64,
    height: f64,
}
// SAFETY: NSSize is CGSize { CGFloat, CGFloat }.
unsafe impl Encode for Size {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}
#[repr(C)]
struct Rect {
    origin: Point,
    size: Size,
}
// SAFETY: NSRect is CGRect { CGPoint, CGSize }.
unsafe impl Encode for Rect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[Point::ENCODING, Size::ENCODING]);
}
// SAFETY: a pointer to it is `CGRect *`.
unsafe impl RefEncode for Rect {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
}
/// The opaque CGImage, for the type of the pointer AppKit returns.
#[repr(C)]
struct OpaqueCGImage {
    _private: [u8; 0],
}
// SAFETY: CGImageRef is `struct CGImage *`.
unsafe impl RefEncode for OpaqueCGImage {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

/// The largest pointer side sent, in pixels.
const MAX_CURSOR_SIDE: f64 = 32.0;

pub struct MacOsCursorCapture {
    /// The shape's seed when its picture was last sent.
    seed: Option<i32>,
    /// The picture last sent, and whether to read it again once (right
    /// after a change of shape AppKit may still hand the previous one).
    last: Option<Vec<u8>>,
    recheck: bool,
    /// Pixels to a point on the main display.
    scale: f64,
}

impl MacOsCursorCapture {
    pub fn new() -> Result<Self, MediaError> {
        Ok(Self {
            seed: None,
            last: None,
            recheck: false,
            scale: display_scale(),
        })
    }
}

/// Pixels to a point of the main display (2 on Retina).
fn display_scale() -> f64 {
    use core_graphics::display::CGDisplay;
    let display = CGDisplay::main();
    let points = display.bounds().size.width;
    let pixels = display.pixels_wide() as f64;
    if points > 0.0 && pixels > 0.0 {
        (pixels / points).max(1.0)
    } else {
        1.0
    }
}

/// Where the pointer is, in global display points (as Sunshine's get_mouse_loc).
fn pointer_location() -> Option<(f64, f64)> {
    use core_graphics::event::CGEvent;
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
    let event = CGEvent::new(source).ok()?;
    let at = event.location();
    Some((at.x, at.y))
}

/// The current system pointer's picture, in straight-alpha RGBA at `scale`
/// pixels to a point, with its hot spot.
fn cursor_image(scale: f64) -> Option<CursorImage> {
    use core_graphics::base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast};
    use core_graphics::color_space::CGColorSpace;
    use core_graphics::context::CGContext;
    use core_graphics::geometry::{CGPoint, CGRect, CGSize};
    use foreign_types::ForeignType;

    autoreleasepool(|_| {
        // SAFETY: AppKit class methods and getters; the objects are retained
        // (Retained) or live in this autorelease pool, and the CGImage is
        // retained before it is wrapped (released when `cg` drops).
        unsafe {
            let cursor: Option<Retained<AnyObject>> =
                msg_send![class!(NSCursor), currentSystemCursor];
            let cursor = cursor?;
            let image: Option<Retained<AnyObject>> = msg_send![&*cursor, image];
            let image = image?;
            let hot: Point = msg_send![&*cursor, hotSpot];
            let size: Size = msg_send![&*image, size];
            if size.width <= 0.0 || size.height <= 0.0 {
                return None;
            }
            let none: Option<&AnyObject> = None;
            let cg: *mut OpaqueCGImage = msg_send![
                &*image,
                CGImageForProposedRect: std::ptr::null_mut::<Rect>(),
                context: none,
                hints: none
            ];
            if cg.is_null() {
                return None;
            }
            core_foundation::base::CFRetain(cg as *const _);
            let cg = core_graphics::image::CGImage::from_ptr(cg as *mut _);

            // At most 32x32: Chrome does not draw a larger CSS cursor where
            // it would cross the browser's own bars, and shows its default
            // one there (macOS's drag-copy, not-allowed and context-menu
            // pointers are 28x40).
            let scale = scale.min(MAX_CURSOR_SIDE / size.width.max(size.height));
            let width = (size.width * scale).round().clamp(1.0, MAX_CURSOR_SIDE) as usize;
            let height = (size.height * scale).round().clamp(1.0, MAX_CURSOR_SIDE) as usize;
            let mut ctx = CGContext::create_bitmap_context(
                None,
                width,
                height,
                8,
                width * 4,
                &CGColorSpace::create_device_rgb(),
                kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
            );
            ctx.draw_image(
                CGRect::new(
                    &CGPoint::new(0.0, 0.0),
                    &CGSize::new(width as f64, height as f64),
                ),
                &cg,
            );
            let mut rgba = ctx.data().to_vec();
            // Premultiplied to straight alpha.
            for px in rgba.chunks_exact_mut(4) {
                let a = px[3] as u32;
                if a != 0 && a != 255 {
                    for c in &mut px[..3] {
                        *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                    }
                }
            }
            Some(CursorImage {
                width: width as u32,
                height: height as u32,
                hotspot_x: ((hot.x * scale).round().max(0.0) as u32).min(width as u32 - 1),
                hotspot_y: ((hot.y * scale).round().max(0.0) as u32).min(height as u32 - 1),
                rgba_data: rgba,
            })
        }
    })
}

impl CursorCapture for MacOsCursorCapture {
    fn start(&mut self) -> Result<(), MediaError> {
        self.seed = None;
        self.last = None;
        self.recheck = false;
        self.scale = display_scale();
        Ok(())
    }

    fn get_cursor_state(&mut self) -> Result<CursorState, MediaError> {
        let (x, y) = pointer_location().unwrap_or((0.0, 0.0));
        // SAFETY: plain queries.
        let (seed, visible) = unsafe { (CGSCurrentCursorSeed(), CGCursorIsVisible() != 0) };
        let changed = self.seed != Some(seed);
        let image = if changed || self.recheck {
            self.recheck = changed;
            match cursor_image(self.scale) {
                Some(image) if self.last.as_deref() != Some(&image.rgba_data[..]) => {
                    self.seed = Some(seed);
                    self.last = Some(image.rgba_data.clone());
                    Some(image)
                }
                Some(_) => {
                    self.seed = Some(seed);
                    None
                }
                None => None,
            }
        } else {
            None
        };
        Ok(CursorState {
            x: (x * self.scale).round() as i32,
            y: (y * self.scale).round() as i32,
            visible,
            kind: CursorKind::Arrow,
            image,
            in_window_move_size: false,
        })
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        Ok(())
    }
}
