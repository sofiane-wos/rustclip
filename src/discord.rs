use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use parking_lot::RwLock;
use serde_json::{json, Value};

const OPCODE_HANDSHAKE: u32 = 0;
const OPCODE_FRAME: u32 = 1;
const OPCODE_CLOSE: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresenceSnapshot {
    pub enabled: bool,
    pub client_id: String,
    pub show_game_name: bool,
    pub replay_active: bool,
    pub recording_active: bool,
    pub clip_secs: u64,
    pub resolution_label: String,
    pub fps_label: String,
    pub detected_game: String,
}

enum DiscordMsg {
    Update(PresenceSnapshot),
    Shutdown,
}

/// Pure-Rust Discord Rich Presence IPC client over `\\.\pipe\discord-ipc-{0..9}`.
/// Uses 0% CPU and <1 MB RAM when idle or waiting for Discord.
pub struct DiscordPresenceHandle {
    tx: Sender<DiscordMsg>,
    pub status: Arc<RwLock<String>>,
    join_handle: Option<JoinHandle<()>>,
}

impl DiscordPresenceHandle {
    pub fn start(initial: PresenceSnapshot) -> Self {
        let (tx, rx) = mpsc::channel::<DiscordMsg>();
        let status = Arc::new(RwLock::new("Initializing...".to_string()));
        let status_clone = Arc::clone(&status);

        let handle = thread::Builder::new()
            .name("rustclip-discord".into())
            .spawn(move || {
                run_discord_loop(initial, rx, status_clone);
            })
            .expect("Failed to spawn discord RPC thread");

        Self {
            tx,
            status,
            join_handle: Some(handle),
        }
    }

    pub fn update(&self, snapshot: PresenceSnapshot) {
        let _ = self.tx.send(DiscordMsg::Update(snapshot));
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(DiscordMsg::Shutdown);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DiscordPresenceHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_discord_loop(
    mut current: PresenceSnapshot,
    rx: mpsc::Receiver<DiscordMsg>,
    status: Arc<RwLock<String>>,
) {
    let mut pipe: Option<File> = None;
    let mut connected_client_id = String::new();
    let mut start_timestamp = unix_now_secs();
    let mut last_sent: Option<PresenceSnapshot> = None;
    let mut nonce: u64 = 1;

    sync_presence(
        &current,
        &mut pipe,
        &mut connected_client_id,
        &mut last_sent,
        start_timestamp,
        &mut nonce,
        &status,
    );

    loop {
        match rx.recv_timeout(Duration::from_secs(12)) {
            Ok(DiscordMsg::Update(next)) => {
                if next.client_id.trim() != current.client_id.trim() || next.enabled != current.enabled {
                    disconnect_pipe(&mut pipe, &mut connected_client_id, &mut last_sent);
                    start_timestamp = unix_now_secs();
                }
                current = next;
                sync_presence(
                    &current,
                    &mut pipe,
                    &mut connected_client_id,
                    &mut last_sent,
                    start_timestamp,
                    &mut nonce,
                    &status,
                );
            }
            Ok(DiscordMsg::Shutdown) => break,
            Err(RecvTimeoutError::Timeout) => {
                if current.enabled && !current.client_id.trim().is_empty() && pipe.is_none() {
                    sync_presence(
                        &current,
                        &mut pipe,
                        &mut connected_client_id,
                        &mut last_sent,
                        start_timestamp,
                        &mut nonce,
                        &status,
                    );
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    disconnect_pipe(&mut pipe, &mut connected_client_id, &mut last_sent);
}

fn sync_presence(
    snap: &PresenceSnapshot,
    pipe: &mut Option<File>,
    connected_client_id: &mut String,
    last_sent: &mut Option<PresenceSnapshot>,
    start_timestamp: u64,
    nonce: &mut u64,
    status: &Arc<RwLock<String>>,
) {
    if !snap.enabled {
        disconnect_pipe(pipe, connected_client_id, last_sent);
        *status.write() = "Disabled".to_string();
        return;
    }

    let client_id = snap.client_id.trim();
    if client_id.is_empty() {
        disconnect_pipe(pipe, connected_client_id, last_sent);
        *status.write() = "Set Application ID in Settings".to_string();
        return;
    }

    if pipe.is_none() || connected_client_id != client_id {
        disconnect_pipe(pipe, connected_client_id, last_sent);
        match connect_and_handshake(client_id) {
            Ok(f) => {
                *pipe = Some(f);
                *connected_client_id = client_id.to_string();
                *last_sent = None;
                *status.write() = "Connected".to_string();
            }
            Err(err) => {
                *status.write() = err.to_string();
                return;
            }
        }
    }

    if last_sent.as_ref() == Some(snap) {
        return;
    }

    let payload = build_activity_payload(snap, start_timestamp, *nonce);
    *nonce += 1;

    if let Some(f) = pipe.as_mut() {
        match write_frame(f, OPCODE_FRAME, &payload) {
            Ok(()) => {
                *last_sent = Some(snap.clone());
                *status.write() = "Connected".to_string();
            }
            Err(err) => {
                log::debug!("Discord IPC write failed ({}), will reconnect", err);
                disconnect_pipe(pipe, connected_client_id, last_sent);
                *status.write() = "Discord not detected (retrying)".to_string();
            }
        }
    }
}

fn connect_and_handshake(client_id: &str) -> Result<File> {
    let mut opened: Option<File> = None;
    for i in 0..10 {
        let pipe_name = format!(r"\\.\pipe\discord-ipc-{}", i);
        if let Ok(f) = OpenOptions::new().read(true).write(true).open(&pipe_name) {
            opened = Some(f);
            break;
        }
    }

    let mut file = opened.ok_or_else(|| anyhow!("Discord not running"))?;
    let handshake = json!({
        "v": 1,
        "client_id": client_id,
    })
    .to_string();
    write_frame(&mut file, OPCODE_HANDSHAKE, &handshake)?;

    let (op, reply) = read_frame(&mut file)?;
    if op == OPCODE_CLOSE {
        return Err(anyhow!("Invalid Application ID"));
    }
    if let Ok(val) = serde_json::from_str::<Value>(&reply) {
        if val.get("evt").and_then(|v| v.as_str()) == Some("ERROR") {
            let msg = val
                .get("data")
                .and_then(|d| d.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("Discord rejected handshake");
            return Err(anyhow!("{}", msg));
        }
    }

    Ok(file)
}

fn disconnect_pipe(
    pipe: &mut Option<File>,
    connected_client_id: &mut String,
    last_sent: &mut Option<PresenceSnapshot>,
) {
    if let Some(mut f) = pipe.take() {
        let _ = write_frame(&mut f, OPCODE_CLOSE, "{}");
    }
    connected_client_id.clear();
    *last_sent = None;
}

pub fn encode_ipc_frame(opcode: u32, payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

fn write_frame(file: &mut File, opcode: u32, payload: &str) -> Result<()> {
    let frame = encode_ipc_frame(opcode, payload);
    file.write_all(&frame)?;
    file.flush()?;
    Ok(())
}

fn read_frame(file: &mut File) -> Result<(u32, String)> {
    let mut header = [0u8; 8];
    file.read_exact(&mut header)?;
    let opcode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > 1024 * 1024 {
        return Err(anyhow!("Discord IPC frame too large"));
    }
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok((opcode, String::from_utf8_lossy(&buf).to_string()))
}

pub fn build_activity_payload(snap: &PresenceSnapshot, start_ts: u64, nonce: u64) -> String {
    let details = match (snap.recording_active, snap.replay_active) {
        (true, true) => format!("Recording + Replay ({}s)", snap.clip_secs),
        (true, false) => "Recording Gameplay".to_string(),
        (false, true) => format!("Instant Replay Ready ({}s)", snap.clip_secs),
        (false, false) => "Idle — Ready to Clip".to_string(),
    };

    let state = if snap.show_game_name
        && !snap.detected_game.is_empty()
        && snap.detected_game != "Desktop"
    {
        format!("{} {} · {}", snap.resolution_label, snap.fps_label, snap.detected_game)
    } else {
        format!("{} {}", snap.resolution_label, snap.fps_label)
    };

    json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": std::process::id(),
            "activity": {
                "details": details,
                "state": state,
                "timestamps": {
                    "start": start_ts
                },
                "assets": {
                    "large_image": "rustclip",
                    "large_text": "RustClip"
                }
            }
        },
        "nonce": nonce.to_string()
    })
    .to_string()
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_frame_encoding_is_valid() {
        let frame = encode_ipc_frame(0, r#"{"v":1}"#);
        assert_eq!(u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]), 0);
        assert_eq!(u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]), 7);
        assert_eq!(&frame[8..], br#"{"v":1}"#);
    }

    #[test]
    fn activity_payload_includes_game_when_enabled() {
        let snap = PresenceSnapshot {
            enabled: true,
            client_id: "123456789".into(),
            show_game_name: true,
            replay_active: true,
            recording_active: false,
            clip_secs: 30,
            resolution_label: "1080p".into(),
            fps_label: "60 FPS".into(),
            detected_game: "Counter-Strike 2".into(),
        };
        let raw = build_activity_payload(&snap, 1000, 1);
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["args"]["activity"]["details"], "Instant Replay Ready (30s)");
        assert_eq!(v["args"]["activity"]["state"], "1080p 60 FPS · Counter-Strike 2");
    }
}
