use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Local;
use eframe::egui::Context as EguiContext;
use parking_lot::{Mutex, RwLock};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::buffer::ReplayBuffer;
use crate::capture::audio::{AudioCaptureHandle, AudioPcmPacket, AudioVolumes};
use crate::capture::dxgi::DxgiCapturer;
use crate::config::AppConfig;
use crate::encode::h264::H264Encoder;
use crate::encode::mp4::{write_clip_snapshot, Mp4Writer};
use crate::encode::MfGuard;
use crate::game_detect::detect_foreground_window;
use crate::sound;
use crate::tray_and_hotkeys::TrayHandle;
use crate::voice::VoiceListenerHandle;

#[derive(Clone, Debug)]
pub enum EngineCommand {
    StartReplay,
    StopReplay,
    ToggleReplay,
    StartRecording,
    StopRecording,
    ToggleRecording,
    SaveClip { duration_secs: Option<u64> },
    UpdateConfig(AppConfig),
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum EngineEvent {
    ClipSaved {
        path: PathBuf,
        duration_secs: f64,
        size_bytes: u64,
    },
    RecordingSaved {
        path: PathBuf,
        duration_secs: f64,
        size_bytes: u64,
    },
    Info(String),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct EngineStatus {
    pub replay_active: bool,
    pub recording_active: bool,
    pub recording_elapsed_secs: f64,
    pub buffered_secs: f64,
    pub buffer_memory_bytes: usize,
    pub encoder_name: String,
    pub detected_game: String,
    pub voice_status: String,
    pub voice_last_heard: Option<String>,
    pub actual_fps: f32,
    pub saving_clip: bool,
    pub last_message: Option<String>,
    pub last_error: Option<String>,
}

impl Default for EngineStatus {
    fn default() -> Self {
        Self {
            replay_active: false,
            recording_active: false,
            recording_elapsed_secs: 0.0,
            buffered_secs: 0.0,
            buffer_memory_bytes: 0,
            encoder_name: "Idle".to_string(),
            detected_game: "Desktop".to_string(),
            voice_status: "Off".to_string(),
            voice_last_heard: None,
            actual_fps: 0.0,
            saving_clip: false,
            last_message: None,
            last_error: None,
        }
    }
}

pub struct EngineHandle {
    cmd_tx: Sender<EngineCommand>,
    pub status: Arc<RwLock<EngineStatus>>,
    join_handle: Option<JoinHandle<()>>,
}

impl EngineHandle {
    pub fn start(
        initial_config: AppConfig,
        event_tx: Sender<EngineEvent>,
        tray: Option<TrayHandle>,
        egui_ctx: EguiContext,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>();
        let cmd_tx_engine = cmd_tx.clone();
        let status = Arc::new(RwLock::new(EngineStatus::default()));
        let status_clone = Arc::clone(&status);

        let join_handle = thread::Builder::new()
            .name("rustclip-engine".into())
            .spawn(move || {
                run_engine(
                    initial_config,
                    cmd_tx_engine,
                    cmd_rx,
                    event_tx,
                    status_clone,
                    tray,
                    egui_ctx,
                );
            })
            .expect("Failed to spawn engine thread");

        Self {
            cmd_tx,
            status,
            join_handle: Some(join_handle),
        }
    }

    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn cmd_sender(&self) -> Sender<EngineCommand> {
        self.cmd_tx.clone()
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ActivePipeline {
    capturer: DxgiCapturer,
    encoder: H264Encoder,
    audio_handle: Option<AudioCaptureHandle>,
    audio_rx: Receiver<AudioPcmPacket>,
    session_start: Instant,
    next_frame_idx: u64,
    frame_duration_hns: i64,
    has_audio: bool,
    fps_counter: u32,
    fps_timer: Instant,
    current_fps: f32,
}

impl ActivePipeline {
    fn new(config: &AppConfig, volumes: Arc<Mutex<AudioVolumes>>) -> Result<Self> {
        let (width, height) = config.resolution.dimensions();
        let fps = config.fps.as_u32();
        let bitrate_bps = config.bitrate_bps();

        let capturer = DxgiCapturer::new(config.monitor_index, width, height, fps)
            .context("Failed to start DXGI screen capture")?;
        let encoder = H264Encoder::new(&capturer.device, width, height, fps, bitrate_bps)
            .context("Failed to initialize H.264 encoder")?;

        let session_start = Instant::now();
        let (audio_tx, audio_rx) = mpsc::channel::<AudioPcmPacket>();
        let has_audio = config.audio.any_enabled();
        let audio_handle = if has_audio {
            Some(AudioCaptureHandle::start(
                config.audio.capture_system,
                config.audio.capture_mic,
                volumes,
                session_start,
                audio_tx,
            ))
        } else {
            None
        };

        Ok(Self {
            capturer,
            encoder,
            audio_handle,
            audio_rx,
            session_start,
            next_frame_idx: 0,
            frame_duration_hns: config.fps.frame_duration_hns(),
            has_audio,
            fps_counter: 0,
            fps_timer: Instant::now(),
            current_fps: 0.0,
        })
    }

    fn stop_audio(&mut self) {
        if let Some(mut h) = self.audio_handle.take() {
            h.stop();
        }
    }
}

impl Drop for ActivePipeline {
    fn drop(&mut self) {
        self.stop_audio();
    }
}

struct LiveRecording {
    path: PathBuf,
    writer: Option<Mp4Writer>,
    started_at: Instant,
    waiting_for_keyframe: bool,
}

fn run_engine(
    mut config: AppConfig,
    cmd_tx_self: Sender<EngineCommand>,
    cmd_rx: Receiver<EngineCommand>,
    event_tx: Sender<EngineEvent>,
    status: Arc<RwLock<EngineStatus>>,
    tray: Option<TrayHandle>,
    egui_ctx: EguiContext,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _mf = match MfGuard::start() {
        Ok(g) => g,
        Err(err) => {
            let msg = format!("Media Foundation init failed: {}", err);
            log::error!("{}", msg);
            status.write().last_error = Some(msg.clone());
            let _ = event_tx.send(EngineEvent::Error(msg));
            unsafe { CoUninitialize() };
            return;
        }
    };

    let volumes = Arc::new(Mutex::new(AudioVolumes {
        system_volume: config.audio.system_volume,
        mic_volume: config.audio.mic_volume,
    }));

    let mut replay_active = false;
    let mut live_recording: Option<LiveRecording> = None;
    let mut pipeline: Option<ActivePipeline> = None;
    let mut voice_listener: Option<VoiceListenerHandle> = None;
    let mut voice_key: Option<(Vec<String>, u32)> = None;
    let mut replay_buffer = ReplayBuffer::new(config.clip_duration.as_secs());
    let mut last_status_push = Instant::now();
    let mut last_game_poll = Instant::now();
    let mut last_active_game = "Desktop".to_string();
    refresh_detected_game(&mut last_active_game, &status);
    let mut shutdown = false;

    while !shutdown {
        // Keep the lightweight SAPI voice listener alive ONLY while Instant Replay & Voice Clip are both ON.
        sync_voice_listener(
            replay_active,
            &config,
            &mut voice_listener,
            &mut voice_key,
            &cmd_tx_self,
            &egui_ctx,
            &status,
        );

        // When both replay buffer and recording are OFF, block completely on cmd_rx
        // so RustClip uses 0% CPU, 0% GPU, and 0 MB buffer RAM while idle.
        let need_pipeline = replay_active || live_recording.is_some();

        if !need_pipeline {
            if pipeline.is_some() {
                pipeline = None;
                replay_buffer.clear();
                {
                    let mut st = status.write();
                    st.replay_active = false;
                    st.recording_active = false;
                    st.recording_elapsed_secs = 0.0;
                    st.buffered_secs = 0.0;
                    st.buffer_memory_bytes = 0;
                    st.encoder_name = "Idle".to_string();
                    st.actual_fps = 0.0;
                }
                if let Some(t) = &tray {
                    t.update_tooltip("RustClip — Idle");
                }
                egui_ctx.request_repaint();
            }

            match cmd_rx.recv() {
                Ok(cmd) => handle_command(
                    cmd,
                    &mut config,
                    &volumes,
                    &mut replay_active,
                    &mut live_recording,
                    &mut pipeline,
                    &mut replay_buffer,
                    &mut last_active_game,
                    &event_tx,
                    &status,
                    &tray,
                    &egui_ctx,
                    &mut shutdown,
                ),
                Err(_) => break,
            }
            continue;
        }

        // Drain any pending commands without blocking while capturing.
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    handle_command(
                        cmd,
                        &mut config,
                        &volumes,
                        &mut replay_active,
                        &mut live_recording,
                        &mut pipeline,
                        &mut replay_buffer,
                        &mut last_active_game,
                        &event_tx,
                        &status,
                        &tray,
                        &egui_ctx,
                        &mut shutdown,
                    );
                    if shutdown {
                        break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    shutdown = true;
                    break;
                }
            }
        }
        if shutdown {
            break;
        }

        // If user stopped everything inside command handling, loop back to idle sleep.
        if !replay_active && live_recording.is_none() {
            continue;
        }

        // Ensure capture + encoder pipeline is initialized.
        if pipeline.is_none() {
            match ActivePipeline::new(&config, Arc::clone(&volumes)) {
                Ok(p) => {
                    let enc_name = p.encoder.backend.display_name();
                    status.write().encoder_name = enc_name;
                    pipeline = Some(p);
                    update_tray_tooltip(&tray, replay_active, live_recording.is_some());
                }
                Err(err) => {
                    let msg = format!("{:#}", err);
                    log::error!("Pipeline start failed: {}", msg);
                    replay_active = false;
                    live_recording = None;
                    {
                        let mut st = status.write();
                        st.replay_active = false;
                        st.recording_active = false;
                        st.last_error = Some(msg.clone());
                        st.encoder_name = "Idle".to_string();
                    }
                    let _ = event_tx.send(EngineEvent::Error(msg.clone()));
                    if config.show_notifications {
                        if let Some(t) = &tray {
                            t.show_toast("RustClip Error", &msg);
                        }
                    }
                    egui_ctx.request_repaint();
                    continue;
                }
            }
        }

        // Capture & encode one paced video frame + drain audio packets.
        if let Some(pipe) = pipeline.as_mut() {
            let now_hns = (pipe.session_start.elapsed().as_nanos() / 100) as i64;
            let next_pts_hns = (pipe.next_frame_idx as i64) * pipe.frame_duration_hns;

            // Drain any queued audio chunks immediately so audio stays synced.
            while let Ok(audio_pkt) = pipe.audio_rx.try_recv() {
                if replay_active {
                    replay_buffer.push_audio(audio_pkt.clone());
                }
                if let Some(rec) = live_recording.as_mut() {
                    if let Some(writer) = rec.writer.as_mut() {
                        if let Err(err) = writer.write_audio(&audio_pkt) {
                            log::warn!("Live audio write error: {}", err);
                        }
                    }
                }
            }

            if now_hns + 15_000 >= next_pts_hns {
                let timeout_ms = (pipe.frame_duration_hns / 10_000).clamp(4, 32) as u32;
                match pipe.capturer.capture_next_nv12(timeout_ms) {
                    Ok(Some(nv12_tex)) => {
                        let pts = next_pts_hns;
                        let dur = pipe.frame_duration_hns;
                        pipe.next_frame_idx += 1;

                        // Keep pacing from accumulating huge debt after a hitch.
                        let behind_hns = now_hns - next_pts_hns;
                        if behind_hns > pipe.frame_duration_hns * 4 {
                            pipe.next_frame_idx = (now_hns / pipe.frame_duration_hns) as u64 + 1;
                        }

                        match pipe.encoder.encode_frame(
                            &nv12_tex,
                            &pipe.capturer.device,
                            &pipe.capturer.context,
                            pts,
                            dur,
                        ) {
                            Ok(packets) => {
                                pipe.fps_counter += 1;
                                for pkt in packets {
                                    // Feed live recording first (wait for a clean IDR keyframe + SPS/PPS).
                                    if let Some(rec) = live_recording.as_mut() {
                                        if rec.waiting_for_keyframe && pkt.is_keyframe {
                                            if let Some(sps_pps) = pipe.encoder.sps_pps() {
                                                let (w, h) = config.resolution.dimensions();
                                                match Mp4Writer::new(
                                                    &rec.path,
                                                    w,
                                                    h,
                                                    config.fps.as_u32(),
                                                    config.bitrate_bps(),
                                                    sps_pps,
                                                    pipe.has_audio,
                                                ) {
                                                    Ok(w) => {
                                                        rec.writer = Some(w);
                                                        rec.waiting_for_keyframe = false;
                                                        rec.started_at = Instant::now();
                                                        log::info!(
                                                            "Live recording started: {:?}",
                                                            rec.path
                                                        );
                                                    }
                                                    Err(err) => {
                                                        let msg = format!(
                                                            "Failed to start recording file: {}",
                                                            err
                                                        );
                                                        log::error!("{}", msg);
                                                        status.write().last_error = Some(msg.clone());
                                                        let _ = event_tx.send(EngineEvent::Error(msg));
                                                        live_recording = None;
                                                    }
                                                }
                                            }
                                        }
                                        if let Some(rec2) = live_recording.as_mut() {
                                            if let Some(writer) = rec2.writer.as_mut() {
                                                if let Err(err) = writer.write_video(&pkt) {
                                                    log::warn!("Live video write error: {}", err);
                                                }
                                            }
                                        }
                                    }

                                    if replay_active {
                                        replay_buffer.push_video(pkt);
                                    }
                                }
                            }
                            Err(err) => {
                                log::warn!("Encode frame error: {}", err);
                            }
                        }
                    }
                    Ok(None) => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => {
                        log::warn!("Capture frame error: {}", err);
                        thread::sleep(Duration::from_millis(10));
                    }
                }

                let fps_elapsed = pipe.fps_timer.elapsed().as_secs_f32();
                if fps_elapsed >= 1.0 {
                    pipe.current_fps = pipe.fps_counter as f32 / fps_elapsed;
                    pipe.fps_counter = 0;
                    pipe.fps_timer = Instant::now();
                }
            } else {
                let wait_us = ((next_pts_hns - now_hns) / 10).clamp(500, 8000) as u64;
                thread::sleep(Duration::from_micros(wait_us));
            }
        }

        // Poll foreground window ~once per second so the active game name stays fresh.
        if last_game_poll.elapsed() >= Duration::from_secs(1) {
            last_game_poll = Instant::now();
            refresh_detected_game(&mut last_active_game, &status);
        }

        // Push status snapshot ~4 times per second.
        if last_status_push.elapsed() >= Duration::from_millis(250) {
            last_status_push = Instant::now();
            let mut st = status.write();
            st.replay_active = replay_active;
            st.recording_active = live_recording.is_some();
            st.recording_elapsed_secs = live_recording
                .as_ref()
                .map(|r| r.started_at.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            st.buffered_secs = if replay_active {
                replay_buffer.buffered_seconds()
            } else {
                0.0
            };
            st.buffer_memory_bytes = if replay_active {
                replay_buffer.memory_bytes()
            } else {
                0
            };
            st.actual_fps = pipeline.as_ref().map(|p| p.current_fps).unwrap_or(0.0);
            if let Some(vl) = voice_listener.as_ref() {
                st.voice_status = vl.status.read().clone();
                st.voice_last_heard = vl.last_heard.read().clone();
            }
        }
    }

    // Finalize any active recording cleanly before exiting.
    drop(voice_listener);
    if let Some(rec) = live_recording.take() {
        finalize_recording(rec, &config, &event_tx, &status, &tray, &egui_ctx);
    }
    drop(pipeline);
    drop(_mf);
    unsafe {
        CoUninitialize();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_command(
    cmd: EngineCommand,
    config: &mut AppConfig,
    volumes: &Arc<Mutex<AudioVolumes>>,
    replay_active: &mut bool,
    live_recording: &mut Option<LiveRecording>,
    pipeline: &mut Option<ActivePipeline>,
    replay_buffer: &mut ReplayBuffer,
    last_active_game: &mut String,
    event_tx: &Sender<EngineEvent>,
    status: &Arc<RwLock<EngineStatus>>,
    tray: &Option<TrayHandle>,
    egui_ctx: &EguiContext,
    shutdown: &mut bool,
) {
    match cmd {
        EngineCommand::StartReplay => {
            if !*replay_active {
                *replay_active = true;
                replay_buffer.set_target_secs(config.clip_duration.as_secs());
                replay_buffer.clear();
                status.write().last_message = Some("Instant Replay enabled".to_string());
                status.write().last_error = None;
                if config.play_sound_on_clip {
                    sound::play_subtle_click();
                }
                update_tray_tooltip(tray, *replay_active, live_recording.is_some());
                if config.show_notifications {
                    if let Some(t) = tray {
                        t.show_toast(
                            "RustClip — Replay On",
                            &format!(
                                "Buffering last {} at {} {}",
                                config.clip_duration.label(),
                                config.resolution.label(),
                                config.fps.label()
                            ),
                        );
                    }
                }
            }
        }
        EngineCommand::StopReplay => {
            if *replay_active {
                *replay_active = false;
                replay_buffer.clear();
                status.write().buffered_secs = 0.0;
                status.write().buffer_memory_bytes = 0;
                status.write().last_message = Some("Instant Replay stopped".to_string());
                if config.play_sound_on_clip {
                    sound::play_subtle_click();
                }
                update_tray_tooltip(tray, *replay_active, live_recording.is_some());
            }
        }
        EngineCommand::ToggleReplay => {
            let next = if *replay_active {
                EngineCommand::StopReplay
            } else {
                EngineCommand::StartReplay
            };
            handle_command(
                next,
                config,
                volumes,
                replay_active,
                live_recording,
                pipeline,
                replay_buffer,
                last_active_game,
                event_tx,
                status,
                tray,
                egui_ctx,
                shutdown,
            );
        }
        EngineCommand::StartRecording => {
            if live_recording.is_none() {
                refresh_detected_game(last_active_game, status);
                let target_dir = config.target_dir_for_game(last_active_game);
                let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
                let path = target_dir.join(format!("Recording_{}.mp4", stamp));
                let folder_label = if config.organize_by_game {
                    last_active_game.clone()
                } else {
                    String::new()
                };
                *live_recording = Some(LiveRecording {
                    path,
                    writer: None,
                    started_at: Instant::now(),
                    waiting_for_keyframe: true,
                });
                if let Some(pipe) = pipeline.as_ref() {
                    pipe.encoder.request_keyframe();
                }
                status.write().recording_active = true;
                status.write().last_error = None;
                let msg = if folder_label.is_empty() {
                    "Recording started".to_string()
                } else {
                    format!("Recording started (folder: {})", folder_label)
                };
                status.write().last_message = Some(msg.clone());
                if config.play_sound_on_clip {
                    sound::play_subtle_click();
                }
                update_tray_tooltip(tray, *replay_active, true);
                if config.show_notifications {
                    if let Some(t) = tray {
                        t.show_toast("RustClip — Recording", &msg);
                    }
                }
            }
        }
        EngineCommand::StopRecording => {
            if let Some(rec) = live_recording.take() {
                finalize_recording(rec, config, event_tx, status, tray, egui_ctx);
                status.write().recording_active = false;
                status.write().recording_elapsed_secs = 0.0;
                update_tray_tooltip(tray, *replay_active, false);
            }
        }
        EngineCommand::ToggleRecording => {
            let next = if live_recording.is_some() {
                EngineCommand::StopRecording
            } else {
                EngineCommand::StartRecording
            };
            handle_command(
                next,
                config,
                volumes,
                replay_active,
                live_recording,
                pipeline,
                replay_buffer,
                last_active_game,
                event_tx,
                status,
                tray,
                egui_ctx,
                shutdown,
            );
        }
        EngineCommand::SaveClip { duration_secs } => {
            if !*replay_active {
                let msg = "Enable Instant Replay first to save clips.".to_string();
                status.write().last_message = Some(msg.clone());
                if config.play_sound_on_clip {
                    sound::play_clip_error();
                }
                if config.show_notifications {
                    if let Some(t) = tray {
                        t.show_toast("RustClip — Not Saved", &msg);
                    }
                }
                egui_ctx.request_repaint();
                return;
            }

            let target_secs = duration_secs.unwrap_or_else(|| config.clip_duration.as_secs());
            let Some(sps_pps) = pipeline
                .as_ref()
                .and_then(|p| p.encoder.sps_pps())
                .map(|b| b.to_vec())
            else {
                let msg = "Warming up encoder — try clipping again in a moment.".to_string();
                status.write().last_message = Some(msg.clone());
                if config.play_sound_on_clip {
                    sound::play_clip_error();
                }
                if config.show_notifications {
                    if let Some(t) = tray {
                        t.show_toast("RustClip — Not Saved", &msg);
                    }
                }
                egui_ctx.request_repaint();
                return;
            };

            let Some((video, audio, actual_secs)) = replay_buffer.snapshot_last(target_secs) else {
                let msg = "No buffered frames yet — wait 1–2 seconds and try again.".to_string();
                status.write().last_message = Some(msg.clone());
                if config.play_sound_on_clip {
                    sound::play_clip_error();
                }
                if config.show_notifications {
                    if let Some(t) = tray {
                        t.show_toast("RustClip — Not Saved", &msg);
                    }
                }
                egui_ctx.request_repaint();
                return;
            };

            refresh_detected_game(last_active_game, status);
            let target_dir = config.target_dir_for_game(last_active_game);
            let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
            let path = target_dir.join(format!("Clip_{}_{}s.mp4", stamp, target_secs));
            let saved_game_folder = if config.organize_by_game {
                Some(last_active_game.clone())
            } else {
                None
            };
            let (width, height) = config.resolution.dimensions();
            let fps = config.fps.as_u32();
            let bitrate_bps = config.bitrate_bps();
            let show_notif = config.show_notifications;
            let play_sound = config.play_sound_on_clip;
            let event_tx_bg = event_tx.clone();
            let status_bg = Arc::clone(status);
            let tray_bg = tray.clone();
            let egui_bg = egui_ctx.clone();

            status_bg.write().saving_clip = true;
            egui_ctx.request_repaint();

            thread::Builder::new()
                .name("rustclip-saver".into())
                .spawn(move || {
                    let res = write_clip_snapshot(
                        &path,
                        width,
                        height,
                        fps,
                        bitrate_bps,
                        &sps_pps,
                        &video,
                        &audio,
                    );
                    status_bg.write().saving_clip = false;
                    match res {
                        Ok(size_bytes) if size_bytes > 0 => {
                            let fname = path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let msg = match &saved_game_folder {
                                Some(folder) => {
                                    format!("Saved to {} · {} ({:.1}s)", folder, fname, actual_secs)
                                }
                                None => format!("Saved {} ({:.1}s)", fname, actual_secs),
                            };
                            status_bg.write().last_message = Some(msg.clone());
                            status_bg.write().last_error = None;
                            if play_sound {
                                sound::play_clip_saved();
                            }
                            let _ = event_tx_bg.send(EngineEvent::ClipSaved {
                                path,
                                duration_secs: actual_secs,
                                size_bytes,
                            });
                            if show_notif {
                                if let Some(t) = &tray_bg {
                                    t.show_toast("Clip Saved!", &msg);
                                }
                            }
                        }
                        Ok(_) => {
                            let _ = fs::remove_file(&path);
                            let msg = "Failed to save clip: output file was empty.".to_string();
                            log::error!("{}", msg);
                            status_bg.write().last_error = Some(msg.clone());
                            if play_sound {
                                sound::play_clip_error();
                            }
                            let _ = event_tx_bg.send(EngineEvent::Error(msg.clone()));
                            if show_notif {
                                if let Some(t) = &tray_bg {
                                    t.show_toast("RustClip Error", &msg);
                                }
                            }
                        }
                        Err(err) => {
                            let _ = fs::remove_file(&path);
                            let msg = format!("Failed to save clip: {:#}", err);
                            log::error!("{}", msg);
                            status_bg.write().last_error = Some(msg.clone());
                            if play_sound {
                                sound::play_clip_error();
                            }
                            let _ = event_tx_bg.send(EngineEvent::Error(msg.clone()));
                            if show_notif {
                                if let Some(t) = &tray_bg {
                                    t.show_toast("RustClip Error", &msg);
                                }
                            }
                        }
                    }
                    egui_bg.request_repaint();
                })
                .ok();
        }
        EngineCommand::UpdateConfig(new_cfg) => {
            *volumes.lock() = AudioVolumes {
                system_volume: new_cfg.audio.system_volume,
                mic_volume: new_cfg.audio.mic_volume,
            };

            let need_restart = config.capture_params_changed(&new_cfg);
            let duration_changed = config.clip_duration != new_cfg.clip_duration;
            *config = new_cfg;

            if duration_changed {
                replay_buffer.set_target_secs(config.clip_duration.as_secs());
            }

            if need_restart && pipeline.is_some() {
                if let Some(rec) = live_recording.take() {
                    finalize_recording(rec, config, event_tx, status, tray, egui_ctx);
                }
                *pipeline = None;
                replay_buffer.clear();
                status.write().last_message =
                    Some("Restarted capture with new video/audio settings".to_string());
            }
        }
        EngineCommand::Shutdown => {
            *shutdown = true;
        }
    }
    egui_ctx.request_repaint();
}

fn finalize_recording(
    rec: LiveRecording,
    config: &AppConfig,
    event_tx: &Sender<EngineEvent>,
    status: &Arc<RwLock<EngineStatus>>,
    tray: &Option<TrayHandle>,
    egui_ctx: &EguiContext,
) {
    let elapsed = rec.started_at.elapsed().as_secs_f64();
    if let Some(writer) = rec.writer {
        match writer.finalize() {
            Ok(()) => {
                let size_bytes = fs::metadata(&rec.path).map(|m| m.len()).unwrap_or(0);
                let fname = rec
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let folder_hint = rec
                    .path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string());
                let msg = if config.organize_by_game {
                    if let Some(folder) = folder_hint {
                        format!("Saved to {} · {} ({:.1}s)", folder, fname, elapsed)
                    } else {
                        format!("Saved recording {} ({:.1}s)", fname, elapsed)
                    }
                } else {
                    format!("Saved recording {} ({:.1}s)", fname, elapsed)
                };
                status.write().last_message = Some(msg.clone());
                if size_bytes > 0 && config.play_sound_on_clip {
                    sound::play_clip_saved();
                }
                let _ = event_tx.send(EngineEvent::RecordingSaved {
                    path: rec.path,
                    duration_secs: elapsed,
                    size_bytes,
                });
                if config.show_notifications {
                    if let Some(t) = tray {
                        t.show_toast("Recording Saved!", &msg);
                    }
                }
            }
            Err(err) => {
                let _ = fs::remove_file(&rec.path);
                let msg = format!("Failed to finalize recording: {:#}", err);
                log::error!("{}", msg);
                status.write().last_error = Some(msg.clone());
                if config.play_sound_on_clip {
                    sound::play_clip_error();
                }
                let _ = event_tx.send(EngineEvent::Error(msg));
            }
        }
    } else {
        let msg = "Recording stopped before first frame was written.".to_string();
        status.write().last_message = Some(msg);
        if config.play_sound_on_clip {
            sound::play_clip_error();
        }
    }
    egui_ctx.request_repaint();
}

fn sync_voice_listener(
    replay_active: bool,
    config: &AppConfig,
    voice_listener: &mut Option<VoiceListenerHandle>,
    voice_key: &mut Option<(Vec<String>, u32)>,
    cmd_tx: &Sender<EngineCommand>,
    egui_ctx: &EguiContext,
    status: &Arc<RwLock<EngineStatus>>,
) {
    let want_active = replay_active && config.voice.enabled;
    if !want_active {
        if voice_listener.is_some() {
            *voice_listener = None;
            *voice_key = None;
        }
        let mut st = status.write();
        st.voice_status = if config.voice.enabled {
            "Standby (enable Instant Replay)".to_string()
        } else {
            "Off".to_string()
        };
        st.voice_last_heard = None;
        return;
    }

    let phrases = config.voice.parsed_phrases();
    let conf_key = (config.voice.sensitivity.min_confidence() * 100.0) as u32;
    let desired = (phrases.clone(), conf_key);

    if voice_listener.is_none() || voice_key.as_ref() != Some(&desired) {
        let vl = VoiceListenerHandle::start(
            phrases,
            config.voice.sensitivity.min_confidence(),
            cmd_tx.clone(),
            egui_ctx.clone(),
        );
        status.write().voice_status = vl.status.read().clone();
        *voice_listener = Some(vl);
        *voice_key = Some(desired);
    }
}

fn refresh_detected_game(last_active_game: &mut String, status: &Arc<RwLock<EngineStatus>>) {
    if let Some(win) = detect_foreground_window() {
        // Ignore RustClip itself so alt-tabbing in to click "Clip" still saves under the game's folder.
        if !win.is_self {
            if *last_active_game != win.game_name {
                *last_active_game = win.game_name;
                status.write().detected_game = last_active_game.clone();
            }
        }
    }
}

fn update_tray_tooltip(tray: &Option<TrayHandle>, replay: bool, recording: bool) {
    let Some(t) = tray else { return };
    let text = match (replay, recording) {
        (true, true) => "RustClip — Replay ON · Recording",
        (false, true) => "RustClip — Recording",
        (true, false) => "RustClip — Instant Replay ON",
        (false, false) => "RustClip — Idle",
    };
    t.update_tooltip(text);
}
