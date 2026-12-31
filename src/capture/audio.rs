use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use windows::core::GUID;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const WAVE_FORMAT_PCM: u32 = 1;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
/// 20 ms chunk at 48 kHz stereo = 960 frames = 1920 interleaved i16 samples.
const CHUNK_FRAMES: usize = (AUDIO_SAMPLE_RATE as usize) / 50;
const CHUNK_DURATION_HNS: i64 = 200_000;

/// Interleaved 48 kHz stereo signed 16-bit PCM packet.
#[derive(Clone, Debug)]
pub struct AudioPcmPacket {
    pub data: Vec<i16>,
    pub pts_hns: i64,
    pub duration_hns: i64,
}

#[derive(Clone, Copy, Debug)]
enum SampleFormat {
    Float32,
    Int16,
    Int24,
    Int32,
}

struct WasapiCaptureStream {
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    sample_rate: u32,
    channels: usize,
    bits_per_sample: u16,
    sample_format: SampleFormat,
    raw_stereo_f32: Vec<f32>,
}

impl WasapiCaptureStream {
    fn open(is_loopback: bool) -> Result<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;

        let (data_flow, stream_flags) = if is_loopback {
            (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK)
        } else {
            (eCapture, 0)
        };

        let device = unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, eConsole) }
            .with_context(|| {
                if is_loopback {
                    "No default playback audio device found"
                } else {
                    "No default microphone device found"
                }
            })?;

        let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .context("IMMDevice::Activate(IAudioClient) failed")?;

        let mix_format_ptr = unsafe { audio_client.GetMixFormat() }
            .context("IAudioClient::GetMixFormat failed")?;

        let parsed = parse_wave_format(mix_format_ptr);
        let (sample_rate, channels, bits_per_sample, sample_format) = match parsed {
            Ok(v) => v,
            Err(e) => {
                unsafe { CoTaskMemFree(Some(mix_format_ptr as *const c_void)) };
                return Err(e);
            }
        };

        // 100ms internal WASAPI buffer.
        let hns_buffer_duration: i64 = 1_000_000;
        let init_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                hns_buffer_duration,
                0,
                mix_format_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_format_ptr as *const c_void)) };
        init_res.context("IAudioClient::Initialize failed")?;

        let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
            .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;

        unsafe { audio_client.Start() }.context("IAudioClient::Start failed")?;

        log::info!(
            "WASAPI {} started: {} Hz, {} ch, {}-bit ({:?})",
            if is_loopback { "loopback" } else { "microphone" },
            sample_rate,
            channels,
            bits_per_sample,
            sample_format
        );

        Ok(Self {
            audio_client,
            capture_client,
            sample_rate,
            channels,
            bits_per_sample,
            sample_format,
            raw_stereo_f32: Vec::with_capacity(CHUNK_FRAMES * 4),
        })
    }

    /// Drains all currently queued WASAPI packets, converts them to stereo f32,
    /// resamples to 48 kHz if needed, and pushes interleaved L/R samples into `out`.
    fn drain_to_48k_stereo_f32(&mut self, out: &mut VecDeque<f32>) {
        self.raw_stereo_f32.clear();

        loop {
            let _packet_frames = match unsafe { self.capture_client.GetNextPacketSize() } {
                Ok(n) if n > 0 => n,
                _ => break,
            };

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut frames_read: u32 = 0;
            let mut flags: u32 = 0;

            if unsafe {
                self.capture_client
                    .GetBuffer(&mut data_ptr, &mut frames_read, &mut flags, None, None)
            }
            .is_err()
            {
                break;
            }

            let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            let n_frames = frames_read as usize;

            if is_silent || data_ptr.is_null() {
                self.raw_stereo_f32
                    .resize(self.raw_stereo_f32.len() + n_frames * 2, 0.0);
            } else {
                let bytes_per_sample = (self.bits_per_sample as usize) / 8;
                let frame_stride = bytes_per_sample * self.channels;
                let total_bytes = n_frames * frame_stride;
                let bytes = unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };

                for f in 0..n_frames {
                    let base = f * frame_stride;
                    let (left, right) = if self.channels == 1 {
                        let s = decode_sample(&bytes[base..base + bytes_per_sample], self.sample_format);
                        (s, s)
                    } else {
                        let l = decode_sample(&bytes[base..base + bytes_per_sample], self.sample_format);
                        let r = decode_sample(
                            &bytes[base + bytes_per_sample..base + bytes_per_sample * 2],
                            self.sample_format,
                        );
                        (l, r)
                    };
                    self.raw_stereo_f32.push(left);
                    self.raw_stereo_f32.push(right);
                }
            }

            let _ = unsafe { self.capture_client.ReleaseBuffer(frames_read) };
        }

        if self.raw_stereo_f32.is_empty() {
            return;
        }

        if self.sample_rate == AUDIO_SAMPLE_RATE {
            out.extend(self.raw_stereo_f32.iter().copied());
        } else {
            // Simple linear interpolation resampler to 48 kHz stereo.
            let in_frames = self.raw_stereo_f32.len() / 2;
            let ratio = AUDIO_SAMPLE_RATE as f64 / self.sample_rate as f64;
            let out_frames = ((in_frames as f64) * ratio).round() as usize;

            for i in 0..out_frames {
                let src_pos = (i as f64) / ratio;
                let idx0 = (src_pos.floor() as usize).min(in_frames.saturating_sub(1));
                let idx1 = (idx0 + 1).min(in_frames.saturating_sub(1));
                let frac = (src_pos - idx0 as f64) as f32;

                let l0 = self.raw_stereo_f32[idx0 * 2];
                let r0 = self.raw_stereo_f32[idx0 * 2 + 1];
                let l1 = self.raw_stereo_f32[idx1 * 2];
                let r1 = self.raw_stereo_f32[idx1 * 2 + 1];

                out.push_back(l0 + (l1 - l0) * frac);
                out.push_back(r0 + (r1 - r0) * frac);
            }
        }
    }
}

impl Drop for WasapiCaptureStream {
    fn drop(&mut self) {
        let _ = unsafe { self.audio_client.Stop() };
    }
}

fn decode_sample(bytes: &[u8], fmt: SampleFormat) -> f32 {
    match fmt {
        SampleFormat::Float32 if bytes.len() >= 4 => {
            f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        }
        SampleFormat::Int16 if bytes.len() >= 2 => {
            i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0
        }
        SampleFormat::Int24 if bytes.len() >= 3 => {
            let v = (bytes[0] as i32) | ((bytes[1] as i32) << 8) | ((bytes[2] as i8 as i32) << 16);
            v as f32 / 8_388_608.0
        }
        SampleFormat::Int32 if bytes.len() >= 4 => {
            i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 2_147_483_648.0
        }
        _ => 0.0,
    }
}

fn parse_wave_format(ptr: *const WAVEFORMATEX) -> Result<(u32, usize, u16, SampleFormat)> {
    if ptr.is_null() {
        return Err(anyhow!("GetMixFormat returned null"));
    }
    let wf = unsafe { std::ptr::read_unaligned(ptr) };
    let sample_rate = wf.nSamplesPerSec;
    let channels = wf.nChannels.max(1) as usize;
    let bits = wf.wBitsPerSample;

    // IEEE float tag is 0x0003.
    const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;

    let format_tag = wf.wFormatTag;
    let sample_format = if format_tag as u32 == WAVE_FORMAT_EXTENSIBLE {
        let ext = unsafe { std::ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE) };
        let sub = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!(ext.SubFormat)) };
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            SampleFormat::Float32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            match bits {
                16 => SampleFormat::Int16,
                24 => SampleFormat::Int24,
                32 => SampleFormat::Int32,
                _ => return Err(anyhow!("Unsupported PCM bit depth: {}", bits)),
            }
        } else {
            return Err(anyhow!("Unsupported WAVEFORMATEXTENSIBLE subtype"));
        }
    } else if format_tag == WAVE_FORMAT_IEEE_FLOAT_TAG && bits == 32 {
        SampleFormat::Float32
    } else if format_tag as u32 == WAVE_FORMAT_PCM {
        match bits {
            16 => SampleFormat::Int16,
            24 => SampleFormat::Int24,
            32 => SampleFormat::Int32,
            _ => return Err(anyhow!("Unsupported PCM bit depth: {}", bits)),
        }
    } else {
        return Err(anyhow!("Unsupported audio format tag: {}", format_tag));
    };

    Ok((sample_rate, channels, bits, sample_format))
}

#[derive(Clone, Copy, Debug)]
pub struct AudioVolumes {
    pub system_volume: f32,
    pub mic_volume: f32,
}

pub struct AudioCaptureHandle {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl AudioCaptureHandle {
    pub fn start(
        capture_system: bool,
        capture_mic: bool,
        volumes: Arc<Mutex<AudioVolumes>>,
        session_start: Instant,
        tx: Sender<AudioPcmPacket>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("rustclip-audio".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }

                let mut sys_stream = if capture_system {
                    match WasapiCaptureStream::open(true) {
                        Ok(s) => Some(s),
                        Err(e) => {
                            log::warn!("System audio disabled: {}", e);
                            None
                        }
                    }
                } else {
                    None
                };

                let mut mic_stream = if capture_mic {
                    match WasapiCaptureStream::open(false) {
                        Ok(s) => Some(s),
                        Err(e) => {
                            log::warn!("Microphone disabled: {}", e);
                            None
                        }
                    }
                } else {
                    None
                };

                let mut sys_q: VecDeque<f32> = VecDeque::with_capacity(CHUNK_FRAMES * 8);
                let mut mic_q: VecDeque<f32> = VecDeque::with_capacity(CHUNK_FRAMES * 8);

                let chunk_samples = CHUNK_FRAMES * AUDIO_CHANNELS;
                let max_queue_samples = chunk_samples * 10; // Cap latency at ~200ms
                let mut next_chunk_idx: u64 = 0;

                while !stop_clone.load(Ordering::Relaxed) {
                    if let Some(s) = &mut sys_stream {
                        s.drain_to_48k_stereo_f32(&mut sys_q);
                    }
                    if let Some(m) = &mut mic_stream {
                        m.drain_to_48k_stereo_f32(&mut mic_q);
                    }

                    // Keep queues bounded if a device emits a burst.
                    while sys_q.len() > max_queue_samples {
                        sys_q.pop_front();
                    }
                    while mic_q.len() > max_queue_samples {
                        mic_q.pop_front();
                    }

                    let elapsed_hns = (session_start.elapsed().as_nanos() / 100) as i64;
                    let target_chunk_end_hns = (next_chunk_idx as i64 + 1) * CHUNK_DURATION_HNS;

                    if elapsed_hns >= target_chunk_end_hns {
                        let vols = *volumes.lock();
                        let mut mixed = Vec::with_capacity(chunk_samples);

                        for _ in 0..chunk_samples {
                            let s = sys_q.pop_front().unwrap_or(0.0) * vols.system_volume;
                            let m = mic_q.pop_front().unwrap_or(0.0) * vols.mic_volume;
                            let v = (s + m).clamp(-1.0, 1.0);
                            mixed.push((v * 32767.0) as i16);
                        }

                        let pts_hns = (next_chunk_idx as i64) * CHUNK_DURATION_HNS;
                        next_chunk_idx += 1;

                        if tx
                            .send(AudioPcmPacket {
                                data: mixed,
                                pts_hns,
                                duration_hns: CHUNK_DURATION_HNS,
                            })
                            .is_err()
                        {
                            break;
                        }
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                }

                drop(sys_stream);
                drop(mic_stream);
                unsafe {
                    CoUninitialize();
                }
            })
            .expect("Failed to spawn audio thread");

        Self {
            stop_flag,
            join_handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioCaptureHandle {
    fn drop(&mut self) {
        self.stop();
    }
}
