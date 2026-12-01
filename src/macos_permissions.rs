//! The two macOS privacy permissions the agent needs: Screen & System Audio
//! Recording (the picture and the sound) and Accessibility (mouse and
//! keyboard). Asking for them makes macOS show its own prompt and list this
//! very program in System Settings, under the identity it is signed with, so
//! the person turns on the right entry (an older build of the same name may
//! be listed too).

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringRef};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: core_foundation::dictionary::CFDictionaryRef)
        -> bool;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

/// What this program may do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    pub screen_recording: bool,
    pub accessibility: bool,
}

pub fn current() -> Permissions {
    // SAFETY: plain queries of this process's TCC state.
    unsafe {
        Permissions {
            screen_recording: CGPreflightScreenCaptureAccess(),
            accessibility: AXIsProcessTrusted(),
        }
    }
}

/// Asks for what is missing (macOS shows each prompt once per program; later
/// calls only answer). Returns the state before asking.
pub fn ask_missing() -> Permissions {
    let now = current();
    if !now.screen_recording {
        log::warn!(
            "Screen Recording is not allowed for this program: asking macOS (System Settings > Privacy & Security > \
             Screen & System Audio Recording: turn on Lunaris; it takes effect when the agent restarts)"
        );
        // SAFETY: shows the system prompt / adds the program to the list.
        unsafe { CGRequestScreenCaptureAccess() };
    }
    if !now.accessibility {
        log::warn!(
            "Accessibility is not allowed for this program: asking macOS (System Settings > Privacy & Security > \
             Accessibility: turn on Lunaris), else the mouse and keyboard are dropped"
        );
        // SAFETY: a dictionary of one CFString key and CFBoolean value, as
        // AXIsProcessTrustedWithOptions documents.
        unsafe {
            let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
            let options = CFDictionary::from_CFType_pairs(&[(
                key.as_CFType(),
                CFBoolean::true_value().as_CFType(),
            )]);
            AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef());
        }
    }
    if now.screen_recording && now.accessibility {
        log::info!("macOS permissions: Screen Recording and Accessibility allowed");
    }
    now
}
