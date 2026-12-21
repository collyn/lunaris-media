//! Media pipeline orchestration.
//!
//! [`MediaPipeline`] ties together the capture, encode, audio, and cursor
//! subsystems into a single async event loop. Consumers receive
//! [`MediaEvent`]s via a channel and can send [`PipelineCommand`]s to control
//! the pipeline at runtime.
//!
//! # Design
//!
//! ```text
//!  ┌────────────────────────────────────────────────────────┐
//!  │                   MediaPipeline::run()                 │
//!  │                                                        │
//!  │  ┌─ main select! loop ──────────────────────────────┐  │
//!  │  │  capture.next_frame() ──▶ encoder.encode()       │  │
//!  │  │                          ──▶ send VideoFrame     │  │
//!  │  │  commands.recv()    ──▶ handle command            │  │
//!  │  └──────────────────────────────────────────────────┘  │
//!  │                                                        │
//!  │  ┌─ audio task ─────────────────────────────────────┐  │
//!  │  │  audio.next_frame() ──▶ send AudioFrame          │  │
//!  │  └──────────────────────────────────────────────────┘  │
//!  │                                                        │
//!  │  ┌─ cursor task ────────────────────────────────────┐  │
//!  │  │  cursor.get_cursor_state() at 60Hz               │  │
//!  │  │  ──▶ send CursorUpdate (on change)               │  │
//!  │  └──────────────────────────────────────────────────┘  │
//!  └────────────────────────────────────────────────────────┘
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::audio;
use crate::capture;
use crate::cursor;
use crate::encode;
use crate::encode::EncoderConfig;
use crate::error::MediaError;
use crate::types::*;

/// `LUNARIS_FRAME_TRACE=1`: one info line per captured and per encoded frame
/// ("frame_trace ...") with the wall clock in ms since the epoch, to follow a
/// frame from the screen to the viewer across machines (their clock offset
/// is measured apart). Off by default: read once.
pub fn frame_trace_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LUNARIS_FRAME_TRACE").is_ok_and(|v| v == "1"))
}

/// Wall clock in ms since the epoch (for frame_trace lines).
pub fn wall_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Events emitted by the running media pipeline.
#[derive(Debug, Clone)]
pub enum MediaEvent {
    /// The video encoder backend has been initialized.
    EncoderStarted {
        encoder: EncoderInfo,
        gpu_name: Option<String>,
        requested_encoder: Option<String>,
        /// The picture's size: the stream's, or the source's when it is
        /// smaller (a window, `follow_source_size`). Comes again when it
        /// changes (the encoder is started again then).
        size: Option<(u32, u32)>,
    },
    /// A new encoded video frame is available.
    VideoFrame(EncodedVideoFrame),
    /// A new encoded audio frame is available.
    AudioFrame(EncodedAudioFrame),
    /// The cursor state has changed.
    CursorUpdate(CursorState),
    /// The pipeline has started successfully.
    Started,
    /// The pipeline has stopped.
    Stopped,
    /// A non-fatal error occurred; the pipeline continues running.
    Error(String),
}

/// Commands that can be sent to a running pipeline.
#[derive(Debug, Clone)]
pub enum PipelineCommand {
    /// Request an immediate keyframe from the video encoder.
    RequestKeyframe,
    /// Change the target video bitrate.
    SetBitrate(u32),
    /// Change the target video FPS.
    SetFps(u32),
    /// Encode at most this many frames a second, without reconfiguring the
    /// capture or the encoder (0: no limit). Cheap enough to follow a
    /// congestion controller every second; frames in between are not encoded.
    /// With a rate control that budgets per frame the bitrate falls with it.
    SetFrameLimit(u32),
    /// Stop the pipeline gracefully.
    Stop,
}

/// Orchestrates capture, encoding, audio, and cursor subsystems.
///
/// Create a pipeline with [`MediaPipeline::new`], which returns the pipeline
/// instance, a receiver for [`MediaEvent`]s, and a sender for
/// [`PipelineCommand`]s.
///
/// # Usage
///
/// ```no_run
/// use lunaris_media::pipeline::{MediaPipeline, MediaEvent, PipelineCommand};
/// use lunaris_media::types::StreamConfig;
///
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let config = StreamConfig::default();
/// let (pipeline, mut events, commands) = MediaPipeline::new(config);
///
/// // Spawn the pipeline
/// tokio::spawn(async move {
///     pipeline.run("default").await.ok();
/// });
///
/// // Process events
/// while let Some(event) = events.recv().await {
///     match event {
///         MediaEvent::VideoFrame(f) => log::info!("video: {} bytes", f.data.len()),
///         MediaEvent::Stopped => break,
///         _ => {}
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub struct MediaPipeline {
    config: StreamConfig,
    command_rx: mpsc::Receiver<PipelineCommand>,
    event_tx: mpsc::Sender<MediaEvent>,
    audio_shutdown: Arc<AtomicBool>,
}

impl MediaPipeline {
    /// Create a new media pipeline.
    ///
    /// Returns `(pipeline, event_receiver, command_sender)`. The caller should
    /// spawn [`run`](Self::run) on a tokio task and consume events from the
    /// receiver.
    pub fn new(
        config: StreamConfig,
    ) -> (
        Self,
        mpsc::Receiver<MediaEvent>,
        mpsc::Sender<PipelineCommand>,
    ) {
        let (event_tx, event_rx) = mpsc::channel(64);
        let (command_tx, command_rx) = mpsc::channel(16);
        let audio_shutdown = Arc::new(AtomicBool::new(false));

        let pipeline = Self {
            config,
            command_rx,
            event_tx,
            audio_shutdown,
        };

        (pipeline, event_rx, command_tx)
    }

    /// Run the pipeline, capturing from `display_id` until stopped.
    ///
    /// This method takes ownership and runs until a [`PipelineCommand::Stop`]
    /// is received or an unrecoverable error occurs.
    ///
    /// # Pipeline lifecycle
    ///
    /// 1. Create and initialize all subsystem components (capture, encoder,
    ///    audio, cursor).
    /// 2. Start screen capture on the requested display.
    /// 3. Spawn a blocking task for audio capture (cpal streams are `!Send`).
    /// 4. Spawn an async task for cursor tracking at ~60 Hz.
    /// 5. Enter the main `select!` loop:
    ///    - Capture a video frame → encode → emit [`MediaEvent::VideoFrame`].
    ///    - Receive and handle [`PipelineCommand`]s.
    /// 6. On shutdown: flush encoder, stop capture, abort background tasks,
    ///    and log statistics.
    pub async fn run(mut self, display_id: &str) -> Result<(), MediaError> {
        log::info!(
            "Starting media pipeline for display '{}' at {}x{} {}fps",
            display_id,
            self.config.width,
            self.config.height,
            self.config.fps,
        );

        // 1. Create components
        let mut capture = capture::create_capture_for(display_id)?;
        let mut encoder = encode::create_encoder()?;
        let mut audio_capture = audio::create_audio_capture()?;
        let mut cursor_capture = cursor::create_cursor_capture()?;

        let requested_encoder = self.config.preferred_encoder.clone();
        let preferred_encoder = requested_encoder.as_deref().unwrap_or("auto");
        let preferred_hw = StreamConfig::parse_encoder_preference(preferred_encoder);
        let force_ffmpeg = StreamConfig::encoder_prefers_ffmpeg(preferred_encoder);

        let use_gdi_only = std::env::var("LUNARIS_USE_GDI")
            .map(|val| val == "1" || val.to_lowercase() == "true")
            .unwrap_or(false);

        let is_hw_preferred = preferred_hw.map_or(true, |hw| hw != HwAccelType::Software);

        if cfg!(target_os = "windows") && !use_gdi_only && is_hw_preferred {
            log::info!("Zero-copy GPU pipeline requested. Setting LUNARIS_ZERO_COPY=1");
            std::env::set_var("LUNARIS_ZERO_COPY", "1");
        }

        // 2. Start capture
        #[allow(unused_mut)]
        let mut capture_display_id = display_id.to_string();
        // A locked pointer's moves are scaled by the capture's size over the
        // stream's (input::set_relative_scale), kept by the id the viewer's
        // input names.
        let relative_display = display_id.to_string();
        let mut relative_sizes: Option<((u32, u32), (u32, u32))> = None;

        // Raising the panel refresh via xrandr only applies to X11 outputs;
        // with portal/PipeWire capture the compositor owns the refresh rate.
        #[cfg(target_os = "linux")]
        if self.config.fps > 60 && !capture.paces_frames() {
            if let Ok(displays) = capture.list_displays().await {
                if let Some(display) = displays
                    .iter()
                    .find(|display| display.id == capture_display_id)
                    .or_else(|| displays.iter().find(|display| display.is_primary))
                {
                    if (display.refresh_rate as u32) < self.config.fps {
                        log::info!(
                            "Target FPS {} > display refresh rate {}, attempting to change display '{}'",
                            self.config.fps,
                            display.refresh_rate,
                            display.id
                        );
                        Self::try_set_refresh_rate(&display.id, self.config.fps);
                    }
                }
            }
        }

        capture.start(&capture_display_id, &self.config).await?;
        log::info!("Screen capture started on '{}'", capture_display_id);
        // The size the viewer asked for: a source that sets its own size
        // (`stream_size`) is fitted into it.
        let requested_size = (self.config.width, self.config.height);
        self.follow_source_size(capture.as_ref(), requested_size);

        // 3. Initialize encoder
        Self::start_encoder(
            &self.config,
            capture.as_mut(),
            encoder.as_mut(),
            preferred_hw,
            force_ffmpeg,
            &requested_encoder,
            &self.event_tx,
        )
        .await?;

        // 4. Start audio on a separate blocking task (cpal is !Send for Stream)
        let mut audio_config = AudioCaptureConfig::default();
        audio_config.frame_size_ms = 10;
        audio_config.microphone = self.config.microphone;
        let audio_event_tx = self.event_tx.clone();
        let audio_shutdown = self.audio_shutdown.clone();
        let audio_shutdown_clone = audio_shutdown.clone();
        let audio_handle = tokio::task::spawn_blocking(move || {
            if let Err(e) = audio_capture.start(&audio_config) {
                log::warn!("Audio capture failed to start: {}", e);
                return;
            }
            let mut audio_drop_count: u64 = 0;
            loop {
                // Check shutdown flag before blocking on next_frame
                if audio_shutdown_clone.load(Ordering::Relaxed) {
                    log::info!("Audio task received shutdown signal");
                    audio_capture.stop().ok();
                    break;
                }
                match audio_capture.next_frame() {
                    Ok(frame) => {
                        if let Err(e) = audio_event_tx.try_send(MediaEvent::AudioFrame(frame)) {
                            if matches!(e, mpsc::error::TrySendError::Closed(_)) {
                                break; // channel closed
                            } else {
                                audio_drop_count += 1;
                                // Rate-limit warning to prevent log spam from freezing the agent
                                if audio_drop_count == 1 || audio_drop_count % 100 == 0 {
                                    log::warn!(
                                        "Audio event channel full, dropped {} audio frames total",
                                        audio_drop_count
                                    );
                                }
                            }
                        } else {
                            // Reset counter on successful send
                            if audio_drop_count > 0 {
                                log::info!(
                                    "Audio channel recovered after dropping {} frames",
                                    audio_drop_count
                                );
                                audio_drop_count = 0;
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("Audio capture error: {}", e);
                        break;
                    }
                }
            }
        });

        // 5. Start cursor tracking (each backend says how often)
        cursor_capture.start().ok(); // Non-fatal if cursor capture fails
        let cursor_event_tx = self.event_tx.clone();
        // Positions in the stream's pixels (cursor/map.rs).
        let cursor_display = relative_display.clone();
        let cursor_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(cursor_capture.poll_interval());
            // A late tick is not made up with a burst of polls.
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_state: Option<CursorState> = None;
            loop {
                interval.tick().await;
                if let Ok(mut state) = cursor_capture.get_cursor_state() {
                    (state.x, state.y) = crate::cursor::map::to_stream(&cursor_display, state.x, state.y);
                    if last_state.as_ref() != Some(&state) {
                        last_state = Some(state.clone());
                        if let Err(e) = cursor_event_tx.try_send(MediaEvent::CursorUpdate(state)) {
                            if matches!(e, mpsc::error::TrySendError::Closed(_)) {
                                break; // channel closed
                            } else {
                                log::warn!("Cursor event channel full, dropping cursor update");
                            }
                        }
                    }
                }
            }
        });

        // Notify started
        let _ = self.event_tx.send(MediaEvent::Started).await;

        // 6. Main loop — video capture + encode + command handling
        let mut total_frames: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut skipped_frames: u64 = 0;
        let mut dropped_frames: u64 = 0;
        let start_time = Instant::now();
        let event_capacity = 64usize; // must match mpsc::channel capacity above
        let mut target_interval = Duration::from_nanos(1_000_000_000 / self.config.fps as u64);
        // Backends that pace themselves (PipeWire: wait for the compositor's
        // next frame, pad when idle) must not be throttled by a second
        // fixed-rate ticker; give them a ticker that is effectively always
        // ready.
        // Re-read after a capture re-initialisation: the new backend may pace
        // differently (the login screen comes through the capture service).
        let mut self_paced = capture.paces_frames();
        let tick_interval = |interval: Duration, self_paced: bool| {
            if self_paced {
                Duration::from_millis(1)
            } else {
                interval
            }
        };
        log::info!(
            "Pipeline pacing: {}",
            if self_paced {
                "frame-driven (capture paces)"
            } else {
                "fixed-rate ticker"
            }
        );
        let mut frame_ticker = tokio::time::interval(tick_interval(target_interval, self_paced));
        frame_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Constant-FPS output pads the stream with duplicate frames so it always
        // reaches the target FPS, instead of only emitting frames when the screen
        // changes. Default ON so the stream honours the client's requested rate;
        // set LUNARIS_CONSTANT_FPS=0 to fall back to change-driven encoding (lower
        // bitrate/CPU on static screens).
        let constant_fps = std::env::var("LUNARIS_CONSTANT_FPS")
            .map(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(true);
        log::info!("Pipeline constant-FPS output: {}", constant_fps);

        let mut last_sent_time = Instant::now() - Duration::from_secs(5);
        // `PipelineCommand::SetFrameLimit`: frames a second (0: none) and
        // when the next frame may be encoded.
        let mut frame_limit: u32 = 0;
        let mut frame_limit_due = Instant::now();
        let mut keyframe_requested = true; // Force first frame immediately
        let mut last_frame: Option<crate::capture::CapturedFrame> = None;
        let mut log_size_after_reinit = false;
        let mut metrics_started = Instant::now();
        let mut metrics_ticks: u64 = 0;
        // Tick-to-tick interval of the video loop within one metrics period
        // (frame pacing quality: all three should be close to 1000/fps).
        let mut metrics_last_tick: Option<Instant> = None;
        let mut metrics_tick_min = Duration::MAX;
        let mut metrics_tick_max = Duration::ZERO;
        let mut metrics_tick_late: u64 = 0;
        let mut metrics_new_captures: u64 = 0;
        let mut metrics_encode_attempts: u64 = 0;
        let mut metrics_encoded_frames: u64 = 0;
        let mut metrics_sent_frames: u64 = 0;
        let mut metrics_dropped_frames: u64 = 0;
        let mut metrics_bytes: u64 = 0;
        let mut metrics_encode_time = Duration::ZERO;

        loop {
            tokio::select! {
                // Video: capture → encode → send
                _ = frame_ticker.tick() => {
                    metrics_ticks += 1;
                    {
                        let now = Instant::now();
                        if let Some(prev) = metrics_last_tick {
                            let dt = now - prev;
                            metrics_tick_min = metrics_tick_min.min(dt);
                            metrics_tick_max = metrics_tick_max.max(dt);
                            if dt > target_interval + target_interval / 4 {
                                metrics_tick_late += 1;
                            }
                        }
                        metrics_last_tick = Some(now);
                    }
                    let frame_result = capture.next_frame().await;
                    if matches!(frame_result, Err(MediaError::CaptureReinit)) {
                        // Port of Sunshine's handling of `capture_e::reinit`
                        // (video.cpp:1752-1810; encode session rebuilt on the new
                        // display: video.cpp:2847-2853 / 2931-2975).
                        log::info!("Capture re-initialisation started: rebuilding display and encoder session");
                        // The encoder holds raw pointers to the capture's D3D11
                        // device, so it goes first (Sunshine waits until nothing
                        // references the display any more, video.cpp:1759-1775).
                        encoder.shutdown();
                        // disp.reset() (video.cpp:1794)
                        capture.stop().await.ok();
                        // The last frame references the old device's texture.
                        last_frame = None;

                        // `while (capture_ctx_queue->running())` (video.cpp:1793)
                        // around `reset_display` (video.cpp:1491-1503: two
                        // attempts, 200 ms sleep after a failed one; the sleep is
                        // inside `attempt`). Adaptation: every await point is
                        // raced against the command channel so that Stop (and the
                        // other commands) are still served while the display
                        // cannot be created.
                        let start_config = self.config.clone();
                        let mut stop_requested = false;
                        let mut restarted = false;
                        'rounds: loop {
                            for _ in 0..2 {
                                let attempt = async {
                                    match capture.start(&capture_display_id, &start_config).await {
                                        Ok(()) => true,
                                        Err(e) => {
                                            log::warn!("Display re-initialisation attempt failed: {e}");
                                            // "The capture code depends on us to sleep between failures"
                                            tokio::time::sleep(Duration::from_millis(200)).await;
                                            false
                                        }
                                    }
                                };
                                tokio::pin!(attempt);
                                let started = loop {
                                    tokio::select! {
                                        ok = &mut attempt => break ok,
                                        Some(cmd) = self.command_rx.recv() => match cmd {
                                            PipelineCommand::Stop => {
                                                log::info!("Stop command received");
                                                stop_requested = true;
                                                break false;
                                            }
                                            // No encoder exists right now: the new
                                            // one starts with an IDR and with the
                                            // parameters stored here.
                                            PipelineCommand::RequestKeyframe => {}
                                            PipelineCommand::SetBitrate(kbps) => {
                                                self.config.bitrate_kbps = kbps;
                                            }
                                            PipelineCommand::SetFps(new_fps) => {
                                                self.config.fps = new_fps.clamp(1, 240);
                                            }
                                            PipelineCommand::SetFrameLimit(limit) => {
                                                frame_limit = limit;
                                            }
                                        },
                                    }
                                };
                                if stop_requested {
                                    break 'rounds;
                                }
                                if started {
                                    restarted = true;
                                    break 'rounds;
                                }
                            }
                        }
                        if stop_requested {
                            break;
                        }
                        debug_assert!(restarted);

                        // A window may have a new size (resized, or now a monitor).
                        self.follow_source_size(capture.as_ref(), requested_size);
                        // New encoder session on the new capture device.
                        match encode::create_encoder() {
                            Ok(new_encoder) => encoder = new_encoder,
                            Err(e) => {
                                log::error!("Capture re-initialisation: cannot create encoder: {}", e);
                                let _ = self.event_tx.try_send(MediaEvent::Error(e.to_string()));
                                break;
                            }
                        }
                        if let Err(e) = Self::start_encoder(
                            &self.config,
                            capture.as_mut(),
                            encoder.as_mut(),
                            preferred_hw,
                            force_ffmpeg,
                            &requested_encoder,
                            &self.event_tx,
                        )
                        .await
                        {
                            log::error!("Capture re-initialisation: cannot start encoder: {}", e);
                            let _ = self.event_tx.try_send(MediaEvent::Error(e.to_string()));
                            break;
                        }
                        // A new session starts with an IDR frame.
                        encoder.request_keyframe();
                        keyframe_requested = true;
                        last_sent_time = Instant::now() - Duration::from_secs(5);
                        // SetFps may have arrived meanwhile.
                        target_interval = Duration::from_nanos(1_000_000_000 / self.config.fps as u64);
                        self_paced = capture.paces_frames();
                        frame_ticker = tokio::time::interval(tick_interval(target_interval, self_paced));
                        frame_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        log_size_after_reinit = true;
                        log::info!("Capture re-initialisation completed: capture and encoder session rebuilt");
                        continue;
                    }
                    // Backpressure: skip encode if downstream is congested.
                    // This prevents unbounded queue growth and keeps latency low.
                    let queue_len = event_capacity - self.event_tx.capacity();
                    if queue_len >= 56 {
                        // Downstream can't keep up — skip this frame.
                        // Threshold at ~87% of 64 (was 75%=48) gives the encoder
                        // more breathing room before we start dropping frames,
                        // reducing visible stutter during high-motion scenes.
                        skipped_frames += 1;
                        if skipped_frames % 60 == 1 {
                            log::warn!("Pipeline backpressure: skipped {} frames (queue_len={})",
                                skipped_frames, queue_len);
                        }
                        continue;
                    }

                    match frame_result {
                        Ok(captured) => {
                            let is_empty = matches!(&captured.buffer, crate::capture::gpu_buffer::GpuBuffer::CpuBuffer { data, .. } if data.is_empty());
                            let is_new_frame = !is_empty && captured.is_new_frame;
                            if is_new_frame {
                                metrics_new_captures += 1;
                                if frame_trace_enabled() {
                                    // timestamp_us: when the capture produced
                                    // it (wall clock for the capture service).
                                    let now = wall_ms();
                                    log::info!(
                                        "frame_trace capture wall={:.2} age_ms={:.2}",
                                        now,
                                        now - captured.timestamp_us as f64 / 1000.0
                                    );
                                }
                            }

                            if !is_empty {
                                let sizes = ((captured.width, captured.height), (self.config.width, self.config.height));
                                if relative_sizes != Some(sizes) {
                                    relative_sizes = Some(sizes);
                                    crate::input::set_relative_scale(&relative_display, Some(sizes));
                                    crate::cursor::map::set_sizes(&relative_display, Some(sizes));
                                }
                                if log_size_after_reinit {
                                    log_size_after_reinit = false;
                                    log::info!(
                                        "Capture re-initialised: capture size {}x{} (stream {}x{})",
                                        captured.width,
                                        captured.height,
                                        self.config.width,
                                        self.config.height
                                    );
                                }
                                last_frame = Some(captured);
                            }

                            let frame = match &last_frame {
                                Some(f) => f,
                                None => continue, // No frame captured yet
                            };

                            let should_encode = constant_fps
                                || is_new_frame
                                || keyframe_requested
                                || last_sent_time.elapsed() >= Duration::from_millis(500);

                            if !should_encode {
                                continue;
                            }

                            // Frame limit: this frame is kept as `last_frame`
                            // but not encoded before its turn. A requested key
                            // frame is not held back.
                            if frame_limit > 0 && !keyframe_requested {
                                let now = Instant::now();
                                let interval = Duration::from_nanos(1_000_000_000 / frame_limit as u64);
                                // Half a capture interval of tolerance, so a
                                // limit that divides the capture rate takes
                                // every n-th frame despite jitter.
                                if now + target_interval / 2 < frame_limit_due {
                                    continue;
                                }
                                frame_limit_due = (frame_limit_due + interval).max(now + interval / 2);
                            }

                            keyframe_requested = false;
                            last_sent_time = Instant::now();

                            let pts = start_time.elapsed().as_micros() as u64;
                            metrics_encode_attempts += 1;
                            let encode_started = Instant::now();
                            match encoder.encode(&frame.buffer, pts) {
                                Ok(encoded_frames) => {
                                    metrics_encode_time += encode_started.elapsed();
                                    if frame_trace_enabled() {
                                        log::info!(
                                            "frame_trace encoded wall={:.2} encode_ms={:.2} new={} packets={} bytes={}",
                                            wall_ms(),
                                            encode_started.elapsed().as_secs_f64() * 1000.0,
                                            frame.is_new_frame,
                                            encoded_frames.len(),
                                            encoded_frames.iter().map(|f| f.data.len()).sum::<usize>()
                                        );
                                    }
                                    for ef in encoded_frames {
                                        total_frames += 1;
                                        total_bytes += ef.data.len() as u64;
                                        metrics_encoded_frames += 1;
                                        metrics_bytes += ef.data.len() as u64;
                                        if self.event_tx.try_send(MediaEvent::VideoFrame(ef)).is_err() {
                                            dropped_frames += 1;
                                            metrics_dropped_frames += 1;
                                            log::warn!("Video event channel full, dropping frame");
                                        } else {
                                            metrics_sent_frames += 1;
                                        }
                                    }
                                }
                                Err(e) => {
                                    metrics_encode_time += encode_started.elapsed();
                                    log::error!("Encode error: {}", e);
                                    let _ = self.event_tx.try_send(MediaEvent::Error(e.to_string()));
                                }
                            }
                        }
                        Err(MediaError::SourceClosed) => {
                            // A window that was closed: nothing more to show.
                            log::info!("The captured window was closed: the pipeline ends");
                            break;
                        }
                        Err(e) => {
                            log::error!("Capture error: {}", e);
                            let _ = self.event_tx.try_send(MediaEvent::Error(e.to_string()));
                        }
                    }
                    let metrics_elapsed = metrics_started.elapsed();
                    if metrics_elapsed >= Duration::from_secs(1) {
                        let secs = metrics_elapsed.as_secs_f64();
                        let avg_encode_ms = if metrics_encode_attempts > 0 {
                            metrics_encode_time.as_secs_f64() * 1000.0 / metrics_encode_attempts as f64
                        } else {
                            0.0
                        };
                        let queue_len = event_capacity - self.event_tx.capacity();
                        log::debug!(
                            "Pipeline metrics: ticks={:.1}/s capture_new={:.1}/s encode_attempts={:.1}/s encoded={:.1}/s sent={:.1}/s dropped={} bitrate={:.2}Mbps queue={} avg_encode={:.2}ms constant_fps={} tick_ms(min/max)={:.1}/{:.1} late_ticks={}",
                            metrics_ticks as f64 / secs,
                            metrics_new_captures as f64 / secs,
                            metrics_encode_attempts as f64 / secs,
                            metrics_encoded_frames as f64 / secs,
                            metrics_sent_frames as f64 / secs,
                            metrics_dropped_frames,
                            (metrics_bytes as f64 * 8.0 / secs) / 1_000_000.0,
                            queue_len,
                            avg_encode_ms,
                            constant_fps,
                            if metrics_tick_min == Duration::MAX { 0.0 } else { metrics_tick_min.as_secs_f64() * 1000.0 },
                            metrics_tick_max.as_secs_f64() * 1000.0,
                            metrics_tick_late
                        );
                        metrics_tick_min = Duration::MAX;
                        metrics_tick_max = Duration::ZERO;
                        metrics_tick_late = 0;
                        metrics_started = Instant::now();
                        metrics_ticks = 0;
                        metrics_new_captures = 0;
                        metrics_encode_attempts = 0;
                        metrics_encoded_frames = 0;
                        metrics_sent_frames = 0;
                        metrics_dropped_frames = 0;
                        metrics_bytes = 0;
                        metrics_encode_time = Duration::ZERO;
                    }
                    tokio::task::yield_now().await;
                }

                // Commands
                Some(cmd) = self.command_rx.recv() => {
                    match cmd {
                        PipelineCommand::RequestKeyframe => {
                            log::debug!("Keyframe requested");
                            encoder.request_keyframe();
                            keyframe_requested = true;
                        }
                        PipelineCommand::SetBitrate(kbps) => {
                            log::debug!("Setting bitrate to {} kbps", kbps);
                            if let Err(e) = encoder.set_bitrate(kbps) {
                                log::warn!("Failed to set bitrate: {}", e);
                            }
                            keyframe_requested = true;
                        }
                        PipelineCommand::SetFps(new_fps) => {
                            let new_fps = new_fps.clamp(1, 240);
                            log::info!("Changing target FPS from {} to {}", self.config.fps, new_fps);
                            self.config.fps = new_fps;
                            if let Err(e) = encoder.set_fps(new_fps) {
                                log::warn!("Failed to update encoder FPS: {}", e);
                            }
                            // On Linux, capturing above the display's refresh rate is
                            // impossible unless we raise it first — the compositor
                            // simply won't produce new frames any faster.
                            #[cfg(target_os = "linux")]
                            if new_fps > 60 {
                                if let Ok(displays) = capture.list_displays().await {
                                    if let Some(display) = displays
                                        .iter()
                                        .find(|display| display.is_primary)
                                        .or_else(|| displays.first())
                                    {
                                        if (display.refresh_rate as u32) < new_fps {
                                            log::info!(
                                                "Target FPS {} > display refresh rate {}, attempting to change display '{}'",
                                                new_fps,
                                                display.refresh_rate,
                                                display.id
                                            );
                                            Self::try_set_refresh_rate(&display.id, new_fps);
                                        }
                                    }
                                }
                            }
                            // Reconfigure the capture backend so it actually captures
                            // at the new rate. Some backends (e.g. NvFBC) bake the
                            // capture pacing into the session and must recreate it;
                            // without this the stream stays stuck at the initial FPS.
                            if let Err(e) = capture.set_fps(new_fps).await {
                                log::warn!("Failed to update capture FPS: {}", e);
                            }
                            target_interval = Duration::from_nanos(1_000_000_000 / new_fps as u64);
                            frame_ticker = tokio::time::interval(tick_interval(target_interval, self_paced));
                            frame_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                            keyframe_requested = true;
                        }
                        PipelineCommand::SetFrameLimit(limit) => {
                            log::debug!("Frame limit: {}", limit);
                            frame_limit = limit;
                            frame_limit_due = Instant::now();
                        }
                        PipelineCommand::Stop => {
                            log::info!("Stop command received");
                            break;
                        }
                    }
                }
            }
        }

        // 7. Cleanup
        log::info!("Pipeline shutting down...");

        // Flush encoder
        if let Ok(remaining) = encoder.flush() {
            for ef in remaining {
                let _ = self.event_tx.try_send(MediaEvent::VideoFrame(ef));
            }
        }
        encoder.shutdown();

        // Stop capture
        capture.stop().await.ok();

        // Signal audio shutdown and wait for the task to finish.
        // NOTE: `abort()` does NOT stop `spawn_blocking` tasks — the thread keeps running.
        // We must signal via the flag and wait for the task to self-terminate.
        audio_shutdown.store(true, Ordering::Relaxed);
        // Give the audio task up to 500ms to notice the flag and exit cleanly.
        match tokio::time::timeout(Duration::from_millis(500), audio_handle).await {
            Ok(_) => log::info!("Audio task stopped cleanly"),
            Err(_) => {
                log::warn!("Audio task did not stop within 500ms (will be cleaned up on drop)")
            }
        }
        cursor_handle.abort();
        crate::input::set_relative_scale(&relative_display, None);
        crate::cursor::map::set_sizes(&relative_display, None);

        // Stats
        let elapsed = start_time.elapsed();
        log::info!(
            "Pipeline stopped. {} frames ({} skipped, {} dropped), {:.2} MB, {:.1} FPS, {:.1}s",
            total_frames,
            skipped_frames,
            dropped_frames,
            total_bytes as f64 / 1_048_576.0,
            total_frames as f64 / elapsed.as_secs_f64(),
            elapsed.as_secs_f64(),
        );

        let _ = self.event_tx.send(MediaEvent::Stopped).await;
        Ok(())
    }

    /// Sets the stream size to the source's own size (`stream_size`),
    /// scaled down to fit into `requested`, for sources that have one.
    fn follow_source_size(&mut self, capture: &dyn capture::ScreenCapture, requested: (u32, u32)) {
        if let Some(source) = capture.stream_size() {
            let (w, h) = fit_stream_size(source, requested);
            if (w, h) != (self.config.width, self.config.height) {
                log::info!(
                    "Stream size follows the source: {}x{} -> {}x{} (asked for {}x{})",
                    source.0, source.1, w, h, requested.0, requested.1
                );
            }
            self.config.width = w;
            self.config.height = h;
        }
    }

    /// Build the encoder session on the running capture and report it.
    ///
    /// Used at start-up and after a capture re-initialisation (Sunshine builds
    /// the encode session again with `make_encode_device` on the new display,
    /// video.cpp:2947-2951): takes the D3D11 device of the capture backend
    /// (Windows), initialises the encoder with the stream's parameters and
    /// emits [`MediaEvent::EncoderStarted`].
    async fn start_encoder(
        stream: &StreamConfig,
        capture: &mut dyn capture::ScreenCapture,
        encoder: &mut dyn encode::VideoEncoder,
        preferred_hw: Option<HwAccelType>,
        force_ffmpeg: bool,
        requested_encoder: &Option<String>,
        event_tx: &mpsc::Sender<MediaEvent>,
    ) -> Result<(), MediaError> {
        let (d3d11_device, d3d11_context) = if cfg!(target_os = "windows") {
            if let Some((device, context)) = capture.get_d3d11_device() {
                log::info!(
                    "Retrieved shared D3D11 device from capture backend (device={:#x}, context={:#x})",
                    device,
                    context
                );
                (Some(device), Some(context))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        // Zero-copy: a DMA-BUF from the display GPU can only be consumed
        // without a copy by VAAPI on that same GPU. In "auto" mode prefer it
        // (other encoders remain as fallbacks via EGL readback).
        // H.264 4:4:4 needs NVENC (or the software encoder); VAAPI on
        // AMD/Intel and QSV only encode 4:2:0, so don't steer towards them.
        // HEVC 4:4:4 is the native Windows NVENC encoder's; elsewhere the
        // encoder the stream would have had encodes it 4:2:0. AV1: 4:2:0.
        let yuv444 = stream.yuv444 && matches!(stream.codec, VideoCodec::H264 | VideoCodec::H265);
        if stream.yuv444 && !yuv444 {
            log::warn!("YUV 4:4:4 is only supported with H.264 and HEVC; encoding 4:2:0");
        }
        let preferred_hw = if yuv444 && stream.codec == VideoCodec::H264 && preferred_hw.is_none() {
            log::info!("YUV 4:4:4 requested — preferring NVENC (falls back to software)");
            Some(HwAccelType::Nvenc)
        } else if preferred_hw.is_none() && capture.delivers_dmabuf() {
            log::info!("Capture delivers DMA-BUF frames — preferring VAAPI for zero-copy encode");
            Some(HwAccelType::Vaapi)
        } else {
            preferred_hw
        };

        encoder.initialize(&EncoderConfig {
            codec: stream.codec,
            width: stream.width,
            height: stream.height,
            fps: stream.fps,
            bitrate_kbps: stream.bitrate_kbps,
            low_latency: true,
            // FFmpeg (Linux/macOS): no periodic IDR, like Sunshine — every
            // periodic IDR caused a visible quality "pulse" (measured: frame
            // error 0.5 → 15 for ~20 frames every 4 s). Keyframes are still
            // produced on demand (PLI on join / packet loss).
            // Native Windows encoders keep the previous 4 s period.
            keyframe_interval: if cfg!(target_os = "windows") {
                240
            } else {
                encode::KEYFRAME_INTERVAL_ON_DEMAND
            },
            preferred_hw,
            force_ffmpeg,
            d3d11_device,
            d3d11_context,
            yuv444,
            colorspace: stream.colorspace,
            hardware_only: false,
        })?;
        let encoder_info = encoder.encoder_info();
        // Only VAAPI imports DMA-BUFs zero-copy; for any other encoder let the
        // capture backend read frames back (once per new frame).
        capture.set_dmabuf_passthrough(encoder_info.hw_type == HwAccelType::Vaapi);
        let gpu_name = encode::describe_encoder_gpu(encoder_info.hw_type, d3d11_device);
        log::info!(
            "Encoder initialized: {} ({}) on {} chroma={}",
            encoder_info.name,
            encoder_info.hw_type,
            gpu_name.as_deref().unwrap_or("unknown GPU"),
            if encoder.yuv444() { "4:4:4" } else { "4:2:0" }
        );
        let _ = event_tx
            .send(MediaEvent::EncoderStarted {
                encoder: encoder_info,
                gpu_name,
                requested_encoder: requested_encoder.clone(),
                size: Some((stream.width, stream.height)),
            })
            .await;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn try_set_refresh_rate(display_id: &str, target_fps: u32) {
        // xrandr / the NVIDIA driver will happily accept `--rate N` and return a
        // success exit code while silently clamping to the panel's real maximum.
        // So: only attempt the change when the output actually advertises a mode
        // at ~target_fps, and verify the rate that was truly applied afterwards.
        if !Self::output_advertises_rate(display_id, target_fps) {
            log::warn!(
                "Display '{}' does not advertise a ~{}Hz mode; leaving its refresh \
                 rate unchanged. Capture stays capped at the panel's real refresh \
                 rate — use a genuine high-refresh output (or a forced-EDID \
                 display) to exceed it.",
                display_id,
                target_fps
            );
            return;
        }

        let target = target_fps.to_string();
        if let Err(e) = std::process::Command::new("xrandr")
            .args(["--output", display_id, "--rate", target.as_str()])
            .output()
        {
            log::warn!(
                "Failed to run xrandr for {}Hz refresh-rate change on display {}: {}",
                target_fps,
                display_id,
                e
            );
            return;
        }

        // Read back the rate the driver actually applied instead of trusting the
        // exit code.
        match Self::active_refresh_rate(display_id) {
            Some(actual) if (actual - target_fps as f64).abs() <= 1.5 => {
                log::info!(
                    "Changed display {} refresh rate to {}Hz",
                    display_id,
                    target_fps
                );
            }
            Some(actual) => {
                log::warn!(
                    "Requested {}Hz on display {} but the driver applied {:.2}Hz — \
                     capture stays capped at ~{:.0}fps.",
                    target_fps,
                    display_id,
                    actual,
                    actual
                );
            }
            None => {
                log::warn!(
                    "Set {}Hz on display {} but could not verify the applied rate.",
                    target_fps,
                    display_id
                );
            }
        }
    }

    /// Returns `true` if `xrandr` lists any mode for `display_id` whose refresh
    /// rate is within ~1.5 Hz of `target_fps`.
    #[cfg(target_os = "linux")]
    fn output_advertises_rate(display_id: &str, target_fps: u32) -> bool {
        Self::xrandr_output_rates(display_id)
            .iter()
            .any(|rate| (rate - target_fps as f64).abs() <= 1.5)
    }

    /// Returns the currently-active refresh rate (the one marked with `*`) for
    /// `display_id`, parsed from `xrandr --query`.
    #[cfg(target_os = "linux")]
    fn active_refresh_rate(display_id: &str) -> Option<f64> {
        Self::xrandr_rates(display_id, true).into_iter().next()
    }

    /// Returns all refresh rates advertised for `display_id`.
    #[cfg(target_os = "linux")]
    fn xrandr_output_rates(display_id: &str) -> Vec<f64> {
        Self::xrandr_rates(display_id, false)
    }

    /// Parse refresh rates for a single output from `xrandr --query`. When
    /// `active_only` is set, only the rate marked with `*` is returned.
    #[cfg(target_os = "linux")]
    fn xrandr_rates(display_id: &str, active_only: bool) -> Vec<f64> {
        let mut rates = Vec::new();
        let output = match std::process::Command::new("xrandr").arg("--query").output() {
            Ok(o) => o,
            Err(_) => return rates,
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let mut in_block = false;
        for line in text.lines() {
            // Output header lines start at column 0 (e.g. "DP-1 connected ...").
            let is_header = !line.is_empty() && !line.starts_with(char::is_whitespace);
            if is_header {
                in_block = line.split_whitespace().next() == Some(display_id);
                continue;
            }
            if !in_block {
                continue;
            }
            // Mode lines are indented: "   1920x1080  60.00*+  59.94  50.00".
            for tok in line.split_whitespace() {
                if active_only && !tok.contains('*') {
                    continue;
                }
                let cleaned = tok.trim_end_matches(|c| c == '*' || c == '+');
                if let Ok(rate) = cleaned.parse::<f64>() {
                    rates.push(rate);
                }
            }
        }
        rates
    }
}

impl Drop for MediaPipeline {
    fn drop(&mut self) {
        log::info!("MediaPipeline dropped — signaling audio shutdown");
        self.audio_shutdown.store(true, Ordering::Relaxed);
    }
}

/// `source` scaled down (never up) to fit into `bound`, aspect kept, even
/// sizes for the encoders.
pub(crate) fn fit_stream_size(source: (u32, u32), bound: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (source.0.max(2) as u64, source.1.max(2) as u64);
    let (bw, bh) = (bound.0.max(2) as u64, bound.1.max(2) as u64);
    let (w, h) = if sw <= bw && sh <= bh {
        (sw, sh)
    } else if sw * bh > sh * bw {
        (bw, (sh * bw / sw).max(2))
    } else {
        ((sw * bh / sh).max(2), bh)
    };
    ((w as u32 & !1).max(2), (h as u32 & !1).max(2))
}

#[cfg(test)]
mod fit_stream_size_tests {
    use super::fit_stream_size;

    #[test]
    fn smaller_source_keeps_its_size_made_even() {
        assert_eq!(fit_stream_size((946, 633), (1920, 1080)), (946, 632));
    }

    #[test]
    fn larger_source_is_scaled_down_keeping_aspect() {
        assert_eq!(fit_stream_size((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(fit_stream_size((2000, 500), (1000, 1000)), (1000, 250));
        assert_eq!(fit_stream_size((500, 2000), (1000, 1000)), (250, 1000));
    }
}
