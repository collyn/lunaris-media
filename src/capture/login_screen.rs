//! The login screen (a greeter) on Linux, as RustDesk shows it.
//!
//! The agent runs in its user's desktop session and captures that session
//! (X11, the portal). When the person at the computer locks the screen and
//! then picks "switch user", or the display manager's greeter otherwise
//! takes the seat, that session is no longer shown: X11 then delivers a
//! picture nobody sees (black on most drivers) and the agent's input goes to
//! it too. [`LoginScreenAware`] notices the greeter (logind: the active
//! session of seat0 is of class `greeter`) and switches the stream to the
//! capture service, which reads what the screen really shows (KMS) and lets
//! this user see the greeter (`drm_service::auth::seat_view`); input follows
//! through the service (input.rs `InputInjector::active_backend`). When the
//! desktop is back, the stream returns to the usual backend.
//!
//! Each switch rebuilds capture and encoder through the pipeline's
//! [`MediaError::CaptureReinit`] path (as a display change does).

use std::time::{Duration, Instant};

use super::drm_service::{self, DrmServiceCapture};
use super::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::{DisplayInfo, StreamConfig};

/// How often the seat is looked at while streaming.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// After the service could not be used, how long until it is tried again.
const SERVICE_RETRY: Duration = Duration::from_secs(10);

/// Whether seat0 shows the login screen, cached for [`CHECK_EVERY`] (input
/// asks for every event).
pub fn login_screen_shown() -> bool {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, shown)) = *guard {
        if at.elapsed() < CHECK_EVERY {
            return shown;
        }
    }
    let shown = drm_service::auth::login_screen_shown();
    *guard = Some((Instant::now(), shown));
    shown
}

/// Which backend a stream uses (pure): the service while the login screen
/// shows, unless it failed a moment ago.
fn want_service(login_screen: bool, service_failed_at: Option<Instant>, now: Instant) -> bool {
    login_screen && service_failed_at.is_none_or(|at| now.duration_since(at) >= SERVICE_RETRY)
}

/// A capture backend of the user's session, with the login screen through
/// the capture service (module doc).
pub struct LoginScreenAware {
    /// In a mutex only so that `list_displays(&self)` may await it (the
    /// backends are `Send`, not `Sync`); every `&mut self` method reaches it
    /// with `get_mut`.
    session: tokio::sync::Mutex<Box<dyn ScreenCapture>>,
    service: Option<DrmServiceCapture>,
    /// The stream currently comes from the service.
    on_service: bool,
    service_failed_at: Option<Instant>,
    next_check: Instant,
    dmabuf_passthrough: Option<bool>,
}

impl LoginScreenAware {
    pub fn new(session: Box<dyn ScreenCapture>) -> Self {
        LoginScreenAware {
            session: tokio::sync::Mutex::new(session),
            service: None,
            on_service: false,
            service_failed_at: None,
            next_check: Instant::now(),
            dmabuf_passthrough: None,
        }
    }

    /// A question to the backend in use (`None`: the session's backend is
    /// busy in `list_displays`, which never overlaps the stream's calls).
    fn ask<T>(&self, f: impl Fn(&dyn ScreenCapture) -> T) -> Option<T> {
        match (&self.service, self.on_service) {
            (Some(s), true) => Some(f(s)),
            _ => self.session.try_lock().ok().map(|g| f(g.as_ref())),
        }
    }

    fn current_mut(&mut self) -> &mut dyn ScreenCapture {
        match (&mut self.service, self.on_service) {
            (Some(s), true) => s,
            _ => self.session.get_mut().as_mut(),
        }
    }

    async fn start_service(&mut self, display_id: &str, config: &StreamConfig) -> bool {
        let socket = drm_service::socket_path();
        let connected = tokio::task::spawn_blocking(move || DrmServiceCapture::connect(&socket))
            .await
            .map_err(|e| MediaError::CaptureError(e.to_string()))
            .and_then(|r| r);
        let mut service = match connected {
            Ok(s) => s,
            Err(e) => {
                log::warn!("Login screen: the capture service cannot show it: {}", e);
                return false;
            }
        };
        // Display ids of the session's backend (X11 output names) match the
        // service's connector names on most drivers; else it picks the one
        // at the origin.
        match service.start(display_id, config).await {
            Ok(()) => {
                if let Some(p) = self.dmabuf_passthrough {
                    service.set_dmabuf_passthrough(p);
                }
                self.service = Some(service);
                true
            }
            Err(e) => {
                log::warn!("Login screen: capture service start failed: {}", e);
                false
            }
        }
    }
}

#[async_trait::async_trait]
impl ScreenCapture for LoginScreenAware {
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, MediaError> {
        self.session.lock().await.list_displays().await
    }

    async fn start(&mut self, display_id: &str, config: &StreamConfig) -> Result<(), MediaError> {
        let now = Instant::now();
        self.next_check = now + CHECK_EVERY;
        if want_service(login_screen_shown(), self.service_failed_at, now) {
            if self.start_service(display_id, config).await {
                self.on_service = true;
                log::info!("Login screen shown: streaming it through the capture service");
                return Ok(());
            }
            self.service_failed_at = Some(Instant::now());
        }
        self.on_service = false;
        self.session.get_mut().start(display_id, config).await
    }

    async fn next_frame(&mut self) -> Result<CapturedFrame, MediaError> {
        let now = Instant::now();
        if now >= self.next_check {
            self.next_check = now + CHECK_EVERY;
            if want_service(login_screen_shown(), self.service_failed_at, now) != self.on_service {
                log::info!(
                    "{}: switching the stream",
                    if self.on_service {
                        "The desktop is back"
                    } else {
                        "The login screen took the seat"
                    }
                );
                return Err(MediaError::CaptureReinit);
            }
        }
        self.current_mut().next_frame().await
    }

    async fn stop(&mut self) -> Result<(), MediaError> {
        if self.on_service {
            self.on_service = false;
            if let Some(mut s) = self.service.take() {
                return s.stop().await;
            }
            Ok(())
        } else {
            self.session.get_mut().stop().await
        }
    }

    async fn set_fps(&mut self, fps: u32) -> Result<(), MediaError> {
        self.current_mut().set_fps(fps).await
    }

    fn is_capturing(&self) -> bool {
        self.ask(|c| c.is_capturing()).unwrap_or(true)
    }

    fn delivers_dmabuf(&self) -> bool {
        self.ask(|c| c.delivers_dmabuf()).unwrap_or(false)
    }

    fn paces_frames(&self) -> bool {
        self.ask(|c| c.paces_frames()).unwrap_or(false)
    }

    fn set_dmabuf_passthrough(&mut self, enabled: bool) {
        self.dmabuf_passthrough = Some(enabled);
        self.current_mut().set_dmabuf_passthrough(enabled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_is_wanted_for_the_login_screen_unless_it_just_failed() {
        let now = Instant::now();
        assert!(want_service(true, None, now));
        assert!(!want_service(false, None, now));
        let failed = Some(now);
        assert!(!want_service(true, failed, now + Duration::from_secs(1)));
        assert!(want_service(true, failed, now + SERVICE_RETRY));
        assert!(!want_service(false, failed, now + SERVICE_RETRY));
    }
}
