use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSinkWriter, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Audio, MFMediaType_Video, MFVideoFormat_H264,
    MFVideoInterlace_Progressive, MFSampleExtension_CleanPoint, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::capture::audio::{AudioPcmPacket, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};
use crate::encode::{pack_u32_pair, EncodedVideoPacket, MfGuard};

/// Muxes pre-encoded Annex-B H.264 video (passthrough, zero video re-encoding)
/// and optional 48 kHz stereo PCM audio (encoded to AAC) into an MP4 file.
pub struct Mp4Writer {
    sink_writer: IMFSinkWriter,
    video_stream_index: u32,
    audio_stream_index: Option<u32>,
    base_video_pts: Option<i64>,
    base_audio_pts: Option<i64>,
}

impl Mp4Writer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        sps_pps: &[u8],
        has_audio: bool,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create output folder {:?}", parent))?;
        }

        let wide_path: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let mut attrs_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs_opt, 1) }?;
        let attrs = attrs_opt.context("MFCreateAttributes returned null")?;
        unsafe { attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)? };

        let sink_writer: IMFSinkWriter = unsafe {
            MFCreateSinkWriterFromURL(PCWSTR(wide_path.as_ptr()), None, Some(&attrs))
        }
        .with_context(|| format!("MFCreateSinkWriterFromURL failed for {:?}", path))?;

        // Configure H.264 passthrough video stream (no re-encoding!).
        let video_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
        unsafe {
            video_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            video_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            video_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            video_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            video_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            video_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            video_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            if !sps_pps.is_empty() {
                video_type.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, sps_pps)?;
            }
        }

        let video_stream_index = unsafe { sink_writer.AddStream(&video_type) }
            .context("IMFSinkWriter::AddStream(video) failed")?;
        unsafe { sink_writer.SetInputMediaType(video_stream_index, &video_type, None) }
            .context("IMFSinkWriter::SetInputMediaType(video) failed")?;

        // Optional AAC audio stream (PCM input -> automatic AAC encode by SinkWriter).
        let audio_stream_index = if has_audio {
            let aac_out: IMFMediaType = unsafe { MFCreateMediaType() }?;
            let pcm_in: IMFMediaType = unsafe { MFCreateMediaType() }?;
            let channels = AUDIO_CHANNELS as u32;
            let bits = 16u32;
            let block_align = channels * (bits / 8);

            unsafe {
                aac_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                aac_out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                aac_out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits)?;
                aac_out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)?;
                aac_out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                aac_out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?; // 192 kbps AAC

                pcm_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                pcm_in.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                pcm_in.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits)?;
                pcm_in.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)?;
                pcm_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                pcm_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
                pcm_in.SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    AUDIO_SAMPLE_RATE * block_align,
                )?;
            }

            let idx = unsafe { sink_writer.AddStream(&aac_out) }
                .context("IMFSinkWriter::AddStream(audio) failed")?;
            unsafe { sink_writer.SetInputMediaType(idx, &pcm_in, None) }
                .context("IMFSinkWriter::SetInputMediaType(audio) failed")?;
            Some(idx)
        } else {
            None
        };

        unsafe { sink_writer.BeginWriting() }.context("IMFSinkWriter::BeginWriting failed")?;

        Ok(Self {
            sink_writer,
            video_stream_index,
            audio_stream_index,
            base_video_pts: None,
            base_audio_pts: None,
        })
    }

    pub fn write_video(&mut self, pkt: &EncodedVideoPacket) -> Result<()> {
        let base = *self.base_video_pts.get_or_insert(pkt.pts_hns);
        let pts = (pkt.pts_hns - base).max(0);
        let len = pkt.data.len() as u32;

        let buf = unsafe { MFCreateMemoryBuffer(len) }?;
        let mut dst: *mut u8 = std::ptr::null_mut();
        unsafe {
            buf.Lock(&mut dst, None, None)?;
            std::ptr::copy_nonoverlapping(pkt.data.as_ptr(), dst, pkt.data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(len)?;
        }

        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(pkt.duration_hns.max(1))?;
            if pkt.is_keyframe {
                sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
            self.sink_writer
                .WriteSample(self.video_stream_index, &sample)?;
        }
        Ok(())
    }

    pub fn write_audio(&mut self, pkt: &AudioPcmPacket) -> Result<()> {
        let Some(stream_idx) = self.audio_stream_index else {
            return Ok(());
        };
        if pkt.data.is_empty() {
            return Ok(());
        }

        let base = *self.base_audio_pts.get_or_insert(pkt.pts_hns);
        let pts = (pkt.pts_hns - base).max(0);
        let byte_len = (pkt.data.len() * std::mem::size_of::<i16>()) as u32;

        let buf = unsafe { MFCreateMemoryBuffer(byte_len) }?;
        let mut dst: *mut u8 = std::ptr::null_mut();
        unsafe {
            buf.Lock(&mut dst, None, None)?;
            std::ptr::copy_nonoverlapping(
                pkt.data.as_ptr() as *const u8,
                dst,
                byte_len as usize,
            );
            buf.Unlock()?;
            buf.SetCurrentLength(byte_len)?;
        }

        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(pkt.duration_hns.max(1))?;
            self.sink_writer.WriteSample(stream_idx, &sample)?;
        }
        Ok(())
    }

    pub fn finalize(self) -> Result<()> {
        unsafe { self.sink_writer.Finalize() }.context("IMFSinkWriter::Finalize failed")?;
        Ok(())
    }
}

/// Standalone helper executed on a background thread to save an instant replay snapshot.
#[allow(clippy::too_many_arguments)]
pub fn write_clip_snapshot(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    sps_pps: &[u8],
    video: &[EncodedVideoPacket],
    audio: &[AudioPcmPacket],
) -> Result<u64> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _mf = MfGuard::start()?;

    let has_audio = !audio.is_empty();
    let mut writer = Mp4Writer::new(path, width, height, fps, bitrate_bps, sps_pps, has_audio)?;

    // Interleave video and audio in timestamp order for clean MP4 muxing.
    let mut vi = 0usize;
    let mut ai = 0usize;
    while vi < video.len() || ai < audio.len() {
        let write_v = match (video.get(vi), audio.get(ai)) {
            (Some(v), Some(a)) => v.pts_hns <= a.pts_hns,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if write_v {
            writer.write_video(&video[vi])?;
            vi += 1;
        } else {
            writer.write_audio(&audio[ai])?;
            ai += 1;
        }
    }

    writer.finalize()?;
    drop(_mf);
    unsafe {
        CoUninitialize();
    }

    let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok(size_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::dxgi::DxgiCapturer;
    use crate::encode::h264::H264Encoder;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore]
    fn live_hardware_capture_to_mp4() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let _mf = MfGuard::start().expect("MFStartup failed");

        let width = 1920;
        let height = 1080;
        let fps = 60;
        let bitrate = 22_000_000;
        let frame_dur_hns = 10_000_000_i64 / fps as i64;

        let mut capturer =
            DxgiCapturer::new(0, width, height, fps).expect("DxgiCapturer::new failed");
        let mut encoder =
            H264Encoder::new(&capturer.device, width, height, fps, bitrate)
                .expect("H264Encoder::new failed");

        println!("Encoder backend: {}", encoder.backend.display_name());
        println!("use_d3d11_input: {}", encoder.use_d3d11_input);

        let mut video_packets = Vec::new();
        let mut keyframes = 0usize;
        let start = Instant::now();
        for i in 0..90u64 {
            match capturer.capture_next_nv12(20) {
                Ok(Some(tex)) => {
                    let pts = (i as i64) * frame_dur_hns;
                    match encoder.encode_frame(
                        &tex,
                        &capturer.device,
                        &capturer.context,
                        pts,
                        frame_dur_hns,
                    ) {
                        Ok(pkts) => {
                            for p in pkts {
                                if p.is_keyframe {
                                    keyframes += 1;
                                }
                                video_packets.push(p);
                            }
                        }
                        Err(e) => {
                            panic!("encode_frame failed at frame {}: {:#}", i, e);
                        }
                    }
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => println!("capture_next_nv12 err at {}: {:#}", i, e),
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        let sps_pps = encoder.sps_pps().map(|b| b.to_vec()).unwrap_or_default();
        println!(
            "Captured in {:?}: {} video packets, {} keyframes, sps_pps len={}",
            start.elapsed(),
            video_packets.len(),
            keyframes,
            sps_pps.len()
        );
        assert!(!video_packets.is_empty(), "No video packets produced!");
        assert!(!sps_pps.is_empty(), "No SPS/PPS extracted!");

        // Synthetic silent 48 kHz stereo PCM audio (~1.5s)
        let mut audio_packets = Vec::new();
        for i in 0..75i64 {
            audio_packets.push(AudioPcmPacket {
                data: vec![0i16; 960 * 2],
                pts_hns: i * 200_000,
                duration_hns: 200_000,
            });
        }

        let out_path = std::env::temp_dir().join("rustclip_diag_test.mp4");
        let size = write_clip_snapshot(
            &out_path,
            width,
            height,
            fps,
            bitrate,
            &sps_pps,
            &video_packets,
            &audio_packets,
        )
        .expect("write_clip_snapshot failed");

        let bytes = fs::read(&out_path).expect("failed to read output mp4");
        println!("Output MP4: {:?}, size={} bytes", out_path, size);
        let has_ftyp = bytes.len() >= 8 && &bytes[4..8] == b"ftyp";
        println!("Has ftyp header: {}", has_ftyp);
        let _ = fs::remove_file(&out_path);

        drop(encoder);
        drop(capturer);
        drop(_mf);
        unsafe { CoUninitialize() };

        assert!(size > 50_000, "Output MP4 too small: {} bytes", size);
        assert!(has_ftyp, "Output MP4 missing ftyp header!");
    }
}
