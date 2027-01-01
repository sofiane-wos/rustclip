# RustClip

Lightweight, native Windows 10/11 screen recorder and instant replay clipping app written in Rust.

- **Instant Replay buffer** — keep the last **30s** or **60s** in compressed H.264 RAM (tiny memory footprint, zero disk thrashing) and save clips on demand.
- **Full recording** — record directly to `.mp4` whenever you want.
- **Resolutions & frame rates** — **720p**, **1080p**, and **4K (2160p)** at **30 FPS** or **60 FPS**.
- **Hardware-accelerated pipeline** — DXGI Desktop Duplication + Direct3D 11 Video Processor (GPU scaling & BGRA→NV12) + Media Foundation H.264 hardware encoder (AMD AMF / NVIDIA NVENC / Intel QuickSync), with automatic Microsoft software H.264 fallback.
- **Audio** — WASAPI system loopback audio + optional microphone toggle with independent volume sliders, muxed as AAC.
- **Global hotkeys & tray** — works inside fullscreen games; shows native Windows toast notifications and plays a subtle confirmation chime when clips are saved.
- **Voice Clip ("clip it")** — lightweight offline Windows SAPI 5.4 voice trigger; runs **only** while Instant Replay is active (0% extra CPU & 0 MB RAM when idle).
- **Discord Rich Presence** — native Rust IPC client showing your RustClip status (and optionally detected game) on Discord.
- **Desktop UI** — sleek dark interface with Dashboard, Clips library (play, reveal in Explorer, rename, delete, filter by game folder), and Settings.
- **Idle-zero overhead** — when Instant Replay and Recording are both off, capture threads sleep completely (0% capture CPU/GPU, 0 MB buffer RAM).

## Default Hotkeys

| Action | Default Hotkey |
| --- | --- |
| Save Instant Replay Clip | `Alt + F10` |
| Start / Stop Recording | `Alt + F9` |
| Toggle Instant Replay Buffer | `Alt + F8` |

All hotkeys can be customized from the **Settings** tab inside RustClip.

## Building & Rebuilding (Windows 10 / 11)

This PC already has **Rust (`stable-x86_64-pc-windows-gnu`)** and **WinLibs MinGW-w64** installed (no Visual Studio Build Tools required). You can launch the compiled app directly from the **RustClip** shortcut on your Desktop.

If you ever want to install on another PC:
1. **Option A (No admin / lightweight — GNU toolchain):**
   - Install Rust with `--default-host x86_64-pc-windows-gnu` via [rustup.rs](https://rustup.rs).
   - Install WinLibs MinGW-w64 (provides `dlltool` and `as`):
     ```powershell
     winget install --id BrechtSanders.WinLibs.POSIX.UCRT --exact --source winget
     ```
2. **Option B (MSVC toolchain):**
   ```powershell
   winget install Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
   winget install Rustlang.Rustup
   ```

Close and reopen your terminal so `cargo` is on your `PATH`, then build and run:

```powershell
cd C:\Users\S\.gemini\antigravity\scratch\rustclip
cargo build --release
.\target\release\rustclip.exe
```

The release build is optimized for small binary size and low runtime overhead (`opt-level = 3`, `lto = "thin"`, `strip = true`, `windows_subsystem = "windows"` so no console window opens).

For debug logs while testing, run:
```powershell
$env:RUST_LOG="info"
cargo run
```

## Architecture

```
DXGI Desktop Duplication (GPU)
        │  ID3D11Texture2D (BGRA)
        ▼
D3D11 Video Processor (GPU scale + BT.709 BGRA → NV12)
        │  ID3D11Texture2D (NV12 ring pool)
        ▼
Media Foundation H.264 MFT (AMD / NVIDIA / Intel HW, or SW fallback)
        │  Annex-B H.264 packets
        ├──► Instant Replay Ring Buffer (RAM, 30s / 60s) ──► MP4 Saver (zero re-encode)
        └──► Live MP4 Writer (IMFSinkWriter, passthrough) ◄── WASAPI Audio Mixer (48 kHz)
```

## Troubleshooting

- **First compilation notes:** If `cargo build --release` reports any minor `windows` crate signature difference on your toolchain version, double-check the exact crate versions in `Cargo.toml` (`windows = "0.58"`, `eframe = "0.29"`).
- **Hybrid laptops (iGPU + dGPU):** Open **Settings → Video → Monitor** and pick the display adapter attached to your monitor.
- **No sound in clips:** Make sure **System Audio** is enabled on the Dashboard or Settings, and check Windows Sound output device settings.
- **Output folder & config locations:**
  - Clips/Recordings default to `%USERPROFILE%\Videos\RustClip`
  - Config is stored at `%APPDATA%\RustClip\config.toml`
- **Antivirus false positives:** Locally compiled unsigned executables that register global hotkeys occasionally trigger Windows Defender heuristics; add the project folder as an exclusion if needed.
