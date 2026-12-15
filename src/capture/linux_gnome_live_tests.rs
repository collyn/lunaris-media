//! Live cases of `linux_gnome` in a GNOME session with the agent's extension
//! enabled: a headless gnome-shell of its own (`scripts/test-gnome-windows.sh`)
//! or a real GNOME desktop. The windows are the test's own
//! (`scripts/gnome-test-window.js`: one solid colour, a known title, size and
//! application id).
//!
//! `cargo test --lib gnome_live -- --ignored --nocapture --test-threads=1`
//!
//! Every case runs, the failures are listed at the end. Cases:
//!  1. listed: title, application id, pid, frame of the size asked for
//!  2. a dialog names its parent, has its application id, skips the taskbar
//!  3. activating a window
//!  4. the first picture: the window's size, its colour
//!  5. a window covered by another is still captured
//!  6. resizing: the size asked for, the pictures follow
//!  7. maximising and restoring
//!  8. minimising: no error; shown again: pictures again
//!  9. closing: the window goes, its stream ends

use super::*;
use crate::capture::gpu_buffer::GpuBuffer;
use crate::capture::linux_kwin::{state, Compositor, KwinWindowCapture};
use crate::capture::{CapturedFrame, ScreenCapture};
use crate::error::MediaError;
use crate::types::StreamConfig;
use std::process::{Child, Command};

/// Test windows, closed when dropped.
struct Apps(Vec<Child>);

impl Drop for Apps {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Apps {
    /// Opens a window (and its dialog) and waits until it is listed.
    async fn open(&mut self, app_id: &str, title: &str, size: (u32, u32), color: &str, dialog: Option<&str>) -> Result<KwinWindow, String> {
        // GNOME_TEST_WINDOW: the script elsewhere (the test run on another
        // computer).
        let script = std::env::var("GNOME_TEST_WINDOW")
            .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/gnome-test-window.js").into());
        let mut cmd = Command::new("gjs");
        cmd.args(["-m", &script, app_id, title, &size.0.to_string(), &size.1.to_string(), color]);
        if let Some(d) = dialog {
            cmd.arg(d);
        }
        self.0.push(cmd.spawn().map_err(|e| format!("gjs: {e}"))?);
        eprintln!("opened {title}");
        let mut found = None;
        wait_for(&format!("{title} listed"), || {
            found = windows().into_iter().find(|w| w.title == title);
            found.is_some()
        })
        .await?;
        Ok(found.unwrap())
    }
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) -> Result<(), String> {
    for _ in 0..50 {
        if ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("{what}: not within 5 s"))
}

fn listed(handle: isize) -> Result<KwinWindow, String> {
    window(handle).ok_or_else(|| format!("window {handle} not listed"))
}

/// The colour (0xRRGGBB) at `(x, y)` of a BGRA picture read back to memory.
fn color_at(frame: &CapturedFrame, x: u32, y: u32) -> Option<u64> {
    let GpuBuffer::CpuBuffer { data, stride, .. } = &frame.buffer else {
        return None;
    };
    let i = (y * stride + x * 4) as usize;
    let p = data.get(i..i + 4)?;
    Some(((p[2] as u64) << 16) | ((p[1] as u64) << 8) | p[0] as u64)
}

/// The next picture with something in it (following a size change as the
/// pipeline does).
async fn picture(capture: &mut KwinWindowCapture, id: &str) -> Result<CapturedFrame, String> {
    for _ in 0..90 {
        match tokio::time::timeout(Duration::from_secs(2), capture.next_frame()).await {
            Err(_) => return Err("no picture within 2 s".into()),
            Ok(Ok(f)) if f.width > 0 => return Ok(f),
            Ok(Ok(_)) => tokio::time::sleep(Duration::from_millis(30)).await,
            Ok(Err(MediaError::CaptureReinit)) => {
                capture.stop().await.map_err(|e| e.to_string())?;
                capture.start(id, &StreamConfig::default()).await.map_err(|e| e.to_string())?;
            }
            Ok(Err(e)) => return Err(format!("next_frame: {e}")),
        }
    }
    Err("no picture".into())
}

async fn streamed(handle: isize) -> Result<(KwinWindowCapture, String), String> {
    let mut capture = KwinWindowCapture::of(Compositor::Gnome).map_err(|e| e.to_string())?;
    // The pictures are read back, to look at their colour.
    capture.set_dmabuf_passthrough(false);
    let id = format!("window:{handle}");
    capture.start(&id, &StreamConfig::default()).await.map_err(|e| e.to_string())?;
    Ok((capture, id))
}

/// Red, or red dimmed (GNOME Shell dims a window with a modal dialog).
fn red(c: u64) -> bool {
    (c >> 16) & 0xff > 0x80 && (c >> 8) & 0xff < 0x40 && c & 0xff < 0x40
}

#[tokio::test]
#[ignore]
async fn gnome_live_suite() {
    let _ = env_logger::builder().is_test(false).try_init();
    eprintln!("checking the extension");
    assert!(available(), "the extension lunaris-windows@lunaris does not answer (a GNOME session with it enabled?)");
    let mut apps = Apps(Vec::new());
    let mut results: Vec<(&str, Result<(), String>)> = Vec::new();

    let main = apps.open("org.lunaris.TestRed", "Red window", (640, 400), "#ff0000", Some("Red dialog")).await;
    results.push(("1 listed", async {
        let w = main.clone()?;
        if w.app_id != "org.lunaris.TestRed" {
            return Err(format!("app id {:?}", w.app_id));
        }
        if w.pid == 0 {
            return Err("no pid".into());
        }
        if (w.geometry.2, w.geometry.3) != (640, 400) {
            return Err(format!("frame {:?}", w.geometry));
        }
        if w.state & state::SKIP_TASKBAR != 0 {
            return Err(format!("state {:#x}", w.state));
        }
        Ok(())
    }
    .await));

    results.push(("2 dialog", async {
        let w = main.clone()?;
        let mut dialog = None;
        wait_for("dialog listed", || {
            dialog = windows().into_iter().find(|d| d.title == "Red dialog");
            dialog.is_some()
        })
        .await?;
        let d = dialog.unwrap();
        if d.parent != Some(w.handle) {
            return Err(format!("parent {:?}, not {}", d.parent, w.handle));
        }
        if d.app_id != w.app_id {
            return Err(format!("app id {:?}", d.app_id));
        }
        if d.state & state::SKIP_TASKBAR == 0 {
            return Err(format!("state {:#x}", d.state));
        }
        Ok(())
    }
    .await));

    let other = apps.open("org.lunaris.TestBlue", "Blue window", (500, 300), "#0000ff", None).await;
    results.push(("3 activate", async {
        let w = main.clone()?;
        if windows().iter().all(|w| w.state & state::ACTIVE == 0) {
            // A headless shell has no seat: no window gets the focus.
            println!("   skipped: no window has the focus in this session");
            return Ok(());
        }
        set_state(w.handle, state::ACTIVE, true);
        // Its modal dialog takes the focus (as clicking it would).
        let has_focus = || {
            windows()
                .iter()
                .any(|x| (x.handle == w.handle || x.parent == Some(w.handle)) && x.state & state::ACTIVE != 0)
        };
        if let Err(e) = wait_for("red window or its dialog active", has_focus).await {
            let states: Vec<_> = windows().iter().map(|x| (x.title.clone(), x.state)).collect();
            return Err(format!("{e}; {states:?}"));
        }
        let b = other.clone()?;
        set_state(b.handle, state::ACTIVE, true);
        wait_for("blue window active", || listed(b.handle).is_ok_and(|w| w.state & state::ACTIVE != 0)).await?;
        if has_focus() {
            return Err("both active".into());
        }
        Ok(())
    }
    .await));

    let mut stream = match main.clone() {
        Ok(w) => streamed(w.handle).await,
        Err(e) => Err(e),
    };
    results.push(("4 first picture", async {
        let w = main.clone()?;
        let (capture, id) = stream.as_mut().map_err(|e| e.clone())?;
        let f = picture(capture, id).await?;
        println!("   frame {:?}, buffer picture {}x{}", w.geometry, f.width, f.height);
        if (f.width, f.height) != (w.geometry.2, w.geometry.3) {
            return Err(format!("picture {}x{}, frame {:?}", f.width, f.height, w.geometry));
        }
        match color_at(&f, f.width / 2, f.height / 2) {
            Some(c) if red(c) => Ok(()),
            Some(c) => Err(format!("colour {c:06x} in the middle")),
            None => Err("the picture was not read back".into()),
        }
    }
    .await));

    results.push(("5 covered", async {
        let w = main.clone()?;
        let b = other.clone()?;
        // The blue window over the red one.
        set_state(b.handle, state::ACTIVE, true);
        let (capture, id) = stream.as_mut().map_err(|e| e.clone())?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let f = picture(capture, id).await?;
        let c = color_at(&f, f.width / 2, f.height / 2).ok_or("not read back")?;
        if !red(c) {
            return Err(format!("colour {c:06x} with {} over it", b.title));
        }
        let _ = w;
        Ok(())
    }
    .await));

    results.push(("6 resize", async {
        let w = main.clone()?;
        resize(w.handle, 800, 500);
        wait_for("800x500", || listed(w.handle).is_ok_and(|w| (w.geometry.2, w.geometry.3) == (800, 500))).await?;
        let (capture, id) = stream.as_mut().map_err(|e| e.clone())?;
        for _ in 0..20 {
            let f = picture(capture, id).await?;
            if (f.width, f.height) == (800, 500) {
                return Ok(());
            }
        }
        Err("the pictures kept their size".into())
    }
    .await));

    results.push(("7 maximise", async {
        let w = main.clone()?;
        set_state(w.handle, state::MAXIMIZED, true);
        wait_for("maximised", || listed(w.handle).is_ok_and(|w| w.state & state::MAXIMIZED != 0)).await?;
        let m = listed(w.handle)?;
        println!("   maximised frame {:?}", m.geometry);
        set_state(w.handle, state::MAXIMIZED, false);
        wait_for("restored", || listed(w.handle).is_ok_and(|w| w.state & state::MAXIMIZED == 0)).await?;
        Ok(())
    }
    .await));

    results.push(("8 minimise", async {
        let w = main.clone()?;
        set_state(w.handle, state::MINIMIZED, true);
        wait_for("minimised", || listed(w.handle).is_ok_and(|w| w.state & state::MINIMIZED != 0)).await?;
        let (capture, id) = stream.as_mut().map_err(|e| e.clone())?;
        // Nothing new may come; what does must not be an error.
        match tokio::time::timeout(Duration::from_millis(800), capture.next_frame()).await {
            Ok(Err(MediaError::CaptureReinit)) | Err(_) | Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(format!("while minimised: {e}")),
        }
        set_state(w.handle, state::MINIMIZED, false);
        wait_for("shown", || listed(w.handle).is_ok_and(|w| w.state & state::MINIMIZED == 0)).await?;
        picture(capture, id).await.map(|_| ())
    }
    .await));

    results.push(("9 close", async {
        let b = other.clone()?;
        let (mut capture, id) = streamed(b.handle).await?;
        picture(&mut capture, &id).await?;
        close(b.handle);
        wait_for("blue window gone", || window(b.handle).is_none()).await?;
        for _ in 0..30 {
            match tokio::time::timeout(Duration::from_secs(1), capture.next_frame()).await {
                Ok(Err(MediaError::SourceClosed)) => return Ok(()),
                Ok(Err(e)) => return Err(format!("ended with {e}")),
                _ => {}
            }
        }
        Err("the stream went on".into())
    }
    .await));

    if let Ok((capture, _)) = stream.as_mut() {
        let _ = capture.stop().await;
    }
    drop(apps);
    for (name, r) in &results {
        println!("{} {name}{}", if r.is_ok() { "ok  " } else { "FAIL" }, r.as_ref().err().map(|e| format!(": {e}")).unwrap_or_default());
    }
    let failed: Vec<_> = results.iter().filter(|(_, r)| r.is_err()).collect();
    println!("\n{} of {} cases passed", results.len() - failed.len(), results.len());
    assert!(failed.is_empty(), "failed: {:?}", failed.iter().map(|(n, r)| format!("{n}: {}", r.as_ref().unwrap_err())).collect::<Vec<_>>());
}
