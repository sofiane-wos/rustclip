use std::ffi::c_void;
use std::mem::ManuallyDrop;

use anyhow::{anyhow, Context, Result};
use windows::core::{Interface, IUnknown, VARIANT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, MFSampleExtension_CleanPoint,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::encode::{contains_idr_nalu, extract_annex_b_sps_pps, pack_u32_pair, EncodedVideoPacket};

#[derive(Clone, Debug)]
pub enum EncoderBackend {
    Hardware(String),
    Software(String),
}

impl EncoderBackend {
    pub fn display_name(&self) -> String {
        match self {
            EncoderBackend::Hardware(name) => format!("HW · {}", name),
            EncoderBackend::Software(name) => format!("SW · {}", name),
        }
    }
}

/// Windows Media Foundation H.264 encoder.
/// Prefers hardware encoders (AMD AMF / NVIDIA NVENC / Intel QSV) with zero-copy D3D11
/// NV12 textures, and falls back automatically to the built-in Microsoft software encoder.
pub struct H264Encoder {
    encoder: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    #[allow(dead_code)]
    device_manager: Option<IMFDXGIDeviceManager>,
    pub backend: EncoderBackend,
    pub use_d3d11_input: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    is_async: bool,
    provider_allocates_output: bool,
    cpu_staging: Option<ID3D11Texture2D>,
    sps_pps: Option<Vec<u8>>,
    need_input_pending: usize,
}

impl H264Encoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        // 1. Try hardware H.264 MFT first (AMD AMF / NVIDIA NVENC / Intel QuickSync).
        match Self::try_init(d3d_device, width, height, fps, bitrate_bps, true) {
            Ok(enc) => {
                log::info!("Using hardware encoder: {}", enc.backend.display_name());
                return Ok(enc);
            }
            Err(err) => {
                log::warn!("Hardware H.264 encoder unavailable ({}). Falling back to software.", err);
            }
        }

        // 2. Fallback to Microsoft built-in software H.264 MFT.
        let enc = Self::try_init(d3d_device, width, height, fps, bitrate_bps, false)
            .context("Both hardware and software H.264 encoders failed to initialize")?;
        log::info!("Using software encoder: {}", enc.backend.display_name());
        Ok(enc)
    }

    fn try_init(
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        prefer_hardware: bool,
    ) -> Result<Self> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let flags = if prefer_hardware {
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
        } else {
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER
        };

        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;

        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input_info),
                Some(&output_info),
                &mut activates_ptr,
                &mut count,
            )
        }
        .context("MFTEnumEx failed")?;

        if count == 0 || activates_ptr.is_null() {
            if !activates_ptr.is_null() {
                unsafe { CoTaskMemFree(Some(activates_ptr as *const c_void)) };
            }
            return Err(anyhow!(
                "No {} H.264 encoder MFT found",
                if prefer_hardware { "hardware" } else { "software" }
            ));
        }

        let mut last_err = anyhow!("Failed to activate any encoder MFT");
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };

        let mut result: Option<Self> = None;
        for item in slice.iter_mut() {
            let Some(activate) = item.take() else {
                continue;
            };
            let friendly_name = get_friendly_name(&activate);
            match Self::configure_mft(
                activate,
                friendly_name,
                d3d_device,
                width,
                height,
                fps,
                bitrate_bps,
                prefer_hardware,
            ) {
                Ok(enc) => {
                    result = Some(enc);
                    break;
                }
                Err(err) => {
                    log::debug!("Candidate MFT rejected: {}", err);
                    last_err = err;
                }
            }
        }

        // Release any remaining IMFActivate references and free COM task memory.
        for item in slice.iter_mut() {
            drop(item.take());
        }
        unsafe { CoTaskMemFree(Some(activates_ptr as *const c_void)) };

        result.ok_or(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn configure_mft(
        activate: IMFActivate,
        friendly_name: String,
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        is_hardware: bool,
    ) -> Result<Self> {
        let encoder: IMFTransform = unsafe { activate.ActivateObject() }
            .context("ActivateObject failed")?;

        let mut is_async = false;
        let mut d3d11_aware = false;

        if let Ok(attrs) = unsafe { encoder.GetAttributes() } {
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                is_async = true;
                unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                    .context("Failed to unlock async MFT")?;
            }
            if unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) != 0 {
                d3d11_aware = true;
            }
        }

        // Attach D3D11 device manager for zero-copy GPU encoding.
        let mut device_manager: Option<IMFDXGIDeviceManager> = None;
        let mut use_d3d11_input = false;
        if is_hardware && d3d11_aware {
            let mut reset_token = 0u32;
            let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
            if unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt) }.is_ok() {
                if let Some(mgr) = mgr_opt {
                    let unk: IUnknown = d3d_device.cast()?;
                    if unsafe { mgr.ResetDevice(&unk, reset_token) }.is_ok() {
                        let ptr = mgr.as_raw() as usize;
                        if unsafe { encoder.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, ptr) }.is_ok() {
                            use_d3d11_input = true;
                            device_manager = Some(mgr);
                        }
                    }
                }
            }
        }

        // Best-effort ICodecAPI tuning: CBR, target bitrate, 2s GOP, low latency.
        if let Ok(codec_api) = encoder.cast::<ICodecAPI>() {
            unsafe {
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &VARIANT::from(bitrate_bps),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncMPVGOPSize,
                    &VARIANT::from(fps * 2),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncCommonLowLatency,
                    &VARIANT::from(true),
                );
            }
        }

        // Output type MUST be set before input type on H.264 MFTs.
        let output_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
        let profile = if width >= 3840 {
            eAVEncH264VProfile_High.0 as u32
        } else {
            eAVEncH264VProfile_Main.0 as u32
        };
        unsafe {
            output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            output_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            output_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            output_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            output_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            let _ = output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
            encoder.SetOutputType(0, &output_type, 0)?;
        }

        let input_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
        unsafe {
            input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            input_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            input_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            input_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            encoder.SetInputType(0, &input_type, 0)?;
        }

        let out_info = unsafe { encoder.GetOutputStreamInfo(0) }
            .context("GetOutputStreamInfo failed")?;
        let provider_allocates_output =
            (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

        // Try reading SPS/PPS sequence header up-front if the MFT provides it.
        let sps_pps = read_sequence_header(&encoder);

        let event_gen = if is_async {
            Some(
                encoder
                    .cast::<IMFMediaEventGenerator>()
                    .context("Async MFT missing IMFMediaEventGenerator")?,
            )
        } else {
            None
        };

        unsafe {
            encoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let backend = if is_hardware {
            EncoderBackend::Hardware(friendly_name)
        } else {
            EncoderBackend::Software(friendly_name)
        };

        Ok(Self {
            encoder,
            event_gen,
            device_manager,
            backend,
            use_d3d11_input,
            width,
            height,
            fps,
            bitrate_bps,
            is_async,
            provider_allocates_output,
            cpu_staging: None,
            sps_pps,
            need_input_pending: 0,
        })
    }

    pub fn sps_pps(&self) -> Option<&[u8]> {
        self.sps_pps.as_deref()
    }

    /// Requests the encoder to emit an IDR keyframe on the next encoded frame.
    pub fn request_keyframe(&self) {
        if let Ok(codec_api) = self.encoder.cast::<ICodecAPI>() {
            unsafe {
                let _ = codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
        }
    }

    pub fn encode_frame(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        d3d_device: &ID3D11Device,
        d3d_ctx: &ID3D11DeviceContext,
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<Vec<EncodedVideoPacket>> {
        let input_sample = if self.use_d3d11_input {
            self.make_d3d11_sample(nv12_tex, pts_hns, duration_hns)?
        } else {
            self.make_cpu_nv12_sample(nv12_tex, d3d_device, d3d_ctx, pts_hns, duration_hns)?
        };

        let mut packets = Vec::new();

        if self.is_async {
            self.drive_async(&input_sample, &mut packets)?;
        } else {
            unsafe { self.encoder.ProcessInput(0, &input_sample, 0) }
                .context("Sync MFT ProcessInput failed")?;
            self.drain_outputs(&mut packets)?;
        }

        // Cache SPS/PPS as soon as we see them.
        if self.sps_pps.is_none() {
            for pkt in &packets {
                if let Some(seq) = extract_annex_b_sps_pps(&pkt.data) {
                    self.sps_pps = Some(seq);
                    break;
                }
            }
            if self.sps_pps.is_none() {
                self.sps_pps = read_sequence_header(&self.encoder);
            }
        }

        Ok(packets)
    }

    fn drive_async(
        &mut self,
        input_sample: &IMFSample,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<()> {
        let event_gen = self
            .event_gen
            .clone()
            .ok_or_else(|| anyhow!("Missing event generator on async MFT"))?;

        // First drain any events already waiting without blocking.
        let no_wait_flag = MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(MF_EVENT_FLAG_NO_WAIT.0 as u32);
        loop {
            match unsafe { event_gen.GetEvent(no_wait_flag) } {
                Ok(ev) => {
                    let ev_type = unsafe { ev.GetType() }?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_pending += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        self.drain_single_output(out_packets)?;
                    }
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(err) => return Err(err.into()),
            }
        }

        // Wait until the MFT requests input (emitting any finished output packets first).
        while self.need_input_pending == 0 {
            let ev = unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .context("Async MFT GetEvent failed")?;
            let ev_type = unsafe { ev.GetType() }?;
            if ev_type == METransformNeedInput.0 as u32 {
                self.need_input_pending += 1;
            } else if ev_type == METransformHaveOutput.0 as u32 {
                self.drain_single_output(out_packets)?;
            }
        }

        self.need_input_pending -= 1;
        unsafe { self.encoder.ProcessInput(0, input_sample, 0) }
            .context("Async MFT ProcessInput failed")?;

        // Non-blocking drain of any output packets produced right away.
        loop {
            match unsafe { event_gen.GetEvent(no_wait_flag) } {
                Ok(ev) => {
                    let ev_type = unsafe { ev.GetType() }?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_pending += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        self.drain_single_output(out_packets)?;
                    }
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(err) => return Err(err.into()),
            }
        }

        Ok(())
    }

    fn drain_outputs(&mut self, out_packets: &mut Vec<EncodedVideoPacket>) -> Result<()> {
        loop {
            let sample_opt = if self.provider_allocates_output {
                None
            } else {
                let sample = unsafe { MFCreateSample() }?;
                let out_info = unsafe { self.encoder.GetOutputStreamInfo(0) }?;
                let size = out_info.cbSize.max(self.width * self.height);
                let buf = unsafe { MFCreateMemoryBuffer(size) }?;
                unsafe { sample.AddBuffer(&buf)? };
                Some(sample)
            };

            let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            let proc_res = unsafe { self.encoder.ProcessOutput(0, &mut output_buffers, &mut status) };
            let out_sample = unsafe { ManuallyDrop::take(&mut output_buffers[0].pSample) };
            let _out_events = unsafe { ManuallyDrop::take(&mut output_buffers[0].pEvents) };

            match proc_res {
                Ok(()) => {
                    if let Some(sample) = out_sample {
                        if let Some(pkt) = sample_to_packet(&sample)? {
                            out_packets.push(pkt);
                        }
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if self.sps_pps.is_none() {
                        self.sps_pps = read_sequence_header(&self.encoder);
                    }
                    continue;
                }
                Err(err) => return Err(err).context("ProcessOutput failed"),
            }
        }
        Ok(())
    }

    fn drain_single_output(&mut self, out_packets: &mut Vec<EncodedVideoPacket>) -> Result<()> {
        let sample_opt = if self.provider_allocates_output {
            None
        } else {
            let sample = unsafe { MFCreateSample() }?;
            let out_info = unsafe { self.encoder.GetOutputStreamInfo(0) }?;
            let size = out_info.cbSize.max(self.width * self.height);
            let buf = unsafe { MFCreateMemoryBuffer(size) }?;
            unsafe { sample.AddBuffer(&buf)? };
            Some(sample)
        };

        let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample_opt),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;

        let proc_res = unsafe { self.encoder.ProcessOutput(0, &mut output_buffers, &mut status) };
        let out_sample = unsafe { ManuallyDrop::take(&mut output_buffers[0].pSample) };
        let _out_events = unsafe { ManuallyDrop::take(&mut output_buffers[0].pEvents) };

        match proc_res {
            Ok(()) => {
                if let Some(sample) = out_sample {
                    if let Some(pkt) = sample_to_packet(&sample)? {
                        out_packets.push(pkt);
                    }
                }
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {}
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if self.sps_pps.is_none() {
                    self.sps_pps = read_sequence_header(&self.encoder);
                }
            }
            Err(err) => return Err(err).context("Async ProcessOutput failed"),
        }
        Ok(())
    }

    fn make_d3d11_sample(
        &self,
        nv12_tex: &ID3D11Texture2D,
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<IMFSample> {
        let unk: IUnknown = nv12_tex.cast()?;
        let media_buf =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &unk, 0, false) }
                .context("MFCreateDXGISurfaceBuffer failed")?;
        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&media_buf)?;
            sample.SetSampleTime(pts_hns)?;
            sample.SetSampleDuration(duration_hns)?;
        }
        Ok(sample)
    }

    fn make_cpu_nv12_sample(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        d3d_device: &ID3D11Device,
        d3d_ctx: &ID3D11DeviceContext,
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<IMFSample> {
        if self.cpu_staging.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging_opt = None;
            unsafe { d3d_device.CreateTexture2D(&desc, None, Some(&mut staging_opt)) }
                .context("CreateTexture2D (NV12 CPU staging) failed")?;
            self.cpu_staging = staging_opt;
        }

        let staging = self.cpu_staging.as_ref().unwrap();
        unsafe { d3d_ctx.CopyResource(staging, nv12_tex) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { d3d_ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .context("Map staging NV12 texture failed")?;

        let w = self.width as usize;
        let h = self.height as usize;
        let y_size = w * h;
        let uv_size = w * (h / 2);
        let total_size = y_size + uv_size;

        let buf = unsafe { MFCreateMemoryBuffer(total_size as u32) }?;
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        let lock_res = unsafe { buf.Lock(&mut dst_ptr, None, None) };
        if lock_res.is_ok() && !dst_ptr.is_null() {
            let src_ptr = mapped.pData as *const u8;
            let row_pitch = mapped.RowPitch as usize;

            unsafe {
                // Copy Y plane
                for row in 0..h {
                    std::ptr::copy_nonoverlapping(src_ptr.add(row * row_pitch), dst_ptr.add(row * w), w);
                }
                // Copy interleaved UV plane
                let src_uv = src_ptr.add(h * row_pitch);
                let dst_uv = dst_ptr.add(y_size);
                for row in 0..(h / 2) {
                    std::ptr::copy_nonoverlapping(src_uv.add(row * row_pitch), dst_uv.add(row * w), w);
                }
                let _ = buf.Unlock();
                let _ = buf.SetCurrentLength(total_size as u32);
            }
        }

        unsafe { d3d_ctx.Unmap(staging, 0) };
        lock_res?;

        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts_hns)?;
            sample.SetSampleDuration(duration_hns)?;
        }
        Ok(sample)
    }
}

fn sample_to_packet(sample: &IMFSample) -> Result<Option<EncodedVideoPacket>> {
    let buf = unsafe { sample.ConvertToContiguousBuffer() }?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut cur_len: u32 = 0;

    unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }?;
    let data = if !ptr.is_null() && cur_len > 0 {
        unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec()
    } else {
        Vec::new()
    };
    let _ = unsafe { buf.Unlock() };

    if data.is_empty() {
        return Ok(None);
    }

    let pts_hns = unsafe { sample.GetSampleTime() }.unwrap_or(0);
    let duration_hns = unsafe { sample.GetSampleDuration() }.unwrap_or(0);
    let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
    let is_keyframe = clean_point || contains_idr_nalu(&data);

    Ok(Some(EncodedVideoPacket {
        data,
        pts_hns,
        duration_hns,
        is_keyframe,
    }))
}

fn read_sequence_header(encoder: &IMFTransform) -> Option<Vec<u8>> {
    let out_type = unsafe { encoder.GetOutputCurrentType(0) }.ok()?;
    let size = unsafe { out_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.ok()?;
    if size == 0 {
        return None;
    }
    let mut blob = vec![0u8; size as usize];
    unsafe { out_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None) }.ok()?;
    Some(blob)
}

fn get_friendly_name(activate: &IMFActivate) -> String {
    let mut buf = [0u16; 128];
    let mut len = 0u32;
    if unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)) }.is_ok()
    {
        let end = (len as usize).min(buf.len());
        let name = String::from_utf16_lossy(&buf[..end])
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if !name.is_empty() {
            return name;
        }
    }
    "H.264 Encoder".to_string()
}
