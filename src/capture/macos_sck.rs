//! ScreenCaptureKit calls shared by the picture (capture/macos.rs) and the
//! sound (audio/macos.rs): their answers come through completion handlers.

use std::sync::{mpsc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_foundation::NSError;
use objc2_screen_capture_kit::SCShareableContent;

use crate::error::MediaError;

/// How long to wait for ScreenCaptureKit to answer (it asks for the Screen
/// Recording permission the first time).
const SCK_TIMEOUT: Duration = Duration::from_secs(10);

/// An Objective-C object handed from ScreenCaptureKit's queue to ours.
struct Handed<T>(T);
// SAFETY: the ScreenCaptureKit objects passed this way are immutable
// results (shareable content) or NSError, safe to use from any thread.
unsafe impl<T> Send for Handed<T> {}

fn ns_error(err: *mut NSError) -> String {
    if err.is_null() {
        "no answer".into()
    } else {
        unsafe { (*err).localizedDescription() }.to_string()
    }
}

/// The displays ScreenCaptureKit can capture (it asks for the Screen
/// Recording permission the first time).
pub(crate) fn shareable_content() -> Result<Retained<SCShareableContent>, MediaError> {
    let (tx, rx) = mpsc::channel::<Handed<Result<Retained<SCShareableContent>, String>>>();
    let tx = Mutex::new(tx);
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let answer = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(c),
            None => Err(ns_error(err)),
        };
        let _ = tx.lock().map(|tx| tx.send(Handed(answer)));
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    match rx.recv_timeout(SCK_TIMEOUT) {
        Ok(Handed(Ok(c))) => Ok(c),
        Ok(Handed(Err(e))) => Err(MediaError::CaptureError(format!(
            "ScreenCaptureKit could not list the screens ({e}): is Screen Recording allowed for Lunaris in System Settings > Privacy & Security?"
        ))),
        Err(_) => Err(MediaError::CaptureError("ScreenCaptureKit did not answer".into())),
    }
}

/// All windows ScreenCaptureKit can capture, off screen ones included (a
/// window behind others, in another Space).
pub(crate) fn shareable_content_all() -> Result<Retained<SCShareableContent>, MediaError> {
    let (tx, rx) = mpsc::channel::<Handed<Result<Retained<SCShareableContent>, String>>>();
    let tx = Mutex::new(tx);
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let answer = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(c),
            None => Err(ns_error(err)),
        };
        let _ = tx.lock().map(|tx| tx.send(Handed(answer)));
    });
    unsafe { SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true, false, &block) };
    match rx.recv_timeout(SCK_TIMEOUT) {
        Ok(Handed(Ok(c))) => Ok(c),
        Ok(Handed(Err(e))) => Err(MediaError::CaptureError(format!("ScreenCaptureKit could not list the windows ({e})"))),
        Err(_) => Err(MediaError::CaptureError("ScreenCaptureKit did not answer".into())),
    }
}

/// Runs a ScreenCaptureKit call that reports through a completion handler.
pub(crate) fn wait_completion(
    call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>),
) -> Result<(), MediaError> {
    let (tx, rx) = mpsc::channel::<Handed<Option<String>>>();
    let tx = Mutex::new(tx);
    let block = RcBlock::new(move |err: *mut NSError| {
        let answer = if err.is_null() {
            None
        } else {
            Some(ns_error(err))
        };
        let _ = tx.lock().map(|tx| tx.send(Handed(answer)));
    });
    call(&block);
    match rx.recv_timeout(SCK_TIMEOUT) {
        Ok(Handed(None)) => Ok(()),
        Ok(Handed(Some(e))) => Err(MediaError::CaptureError(format!("ScreenCaptureKit: {e}"))),
        Err(_) => Err(MediaError::CaptureError(
            "ScreenCaptureKit did not answer".into(),
        )),
    }
}
