use std::mem::ManuallyDrop;

use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};

use crate::capture::{enumerate_monitors, MonitorInfo};

/// Number of NV12 textures kept in the GPU ring pool so the async hardware
/// H.264 encoder can read one surface while the video processor writes the next.
const NV12_POOL_SIZE: usize = 4;

/// DXGI Desktop Duplication + D3D11 Video Processor capturer.
/// Performs scaling and BGRA -> NV12 color conversion entirely on the GPU.
pub struct DxgiCapturer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    video_context: ID3D11VideoContext,
    video_processor: ID3D11VideoProcessor,
    output1: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    bgra_cache: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    pool_idx: usize,
    has_frame: bool,
    pub src_width: u32,
    pub src_height: u32,
    pub dst_width: u32,
    pub dst_height: u32,
}

impl DxgiCapturer {
    pub fn new(monitor_index: usize, dst_width: u32, dst_height: u32, fps: u32) -> Result<Self> {
        let monitors = enumerate_monitors();
        if monitors.is_empty() {
            return Err(anyhow!("No display outputs found"));
        }
        let target: MonitorInfo = monitors
            .get(monitor_index)
            .cloned()
            .unwrap_or_else(|| monitors[0].clone());

        let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }
            .context("CreateDXGIFactory1 failed")?;
        let adapter1 = unsafe { factory.EnumAdapters1(target.adapter_index) }
            .context("EnumAdapters1 failed")?;
        let adapter: IDXGIAdapter = adapter1.cast().context("Cast IDXGIAdapter failed")?;
        let output = unsafe { adapter1.EnumOutputs(target.output_index) }
            .context("EnumOutputs failed")?;
        let output1: IDXGIOutput1 = output.cast().context("Cast IDXGIOutput1 failed")?;

        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;

        // Important Win32 rule: when passing an explicit adapter, DriverType MUST be D3D_DRIVER_TYPE_UNKNOWN.
        unsafe {
            D3D11CreateDevice(
                Some(&adapter),
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
        }
        .context("D3D11CreateDevice failed")?;

        let device = device_opt.ok_or_else(|| anyhow!("D3D11 device was null"))?;
        let context = context_opt.ok_or_else(|| anyhow!("D3D11 context was null"))?;

        // Protect immediate context for safe sharing with Media Foundation hardware MFTs.
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let duplication = unsafe { output1.DuplicateOutput(&device) }
            .context("IDXGIOutput1::DuplicateOutput failed (ensure another app isn't blocking DXGI)")?;

        let desc = unsafe { output.GetDesc() }.context("GetDesc failed")?;
        let src_width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1) as u32;
        let src_height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1) as u32;

        // Keep persistent BGRA copy of the latest frame so static desktops encode smoothly.
        let bgra_desc = D3D11_TEXTURE2D_DESC {
            Width: src_width,
            Height: src_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut bgra_cache_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&bgra_desc, None, Some(&mut bgra_cache_opt)) }
            .context("CreateTexture2D (BGRA cache) failed")?;
        let bgra_cache = bgra_cache_opt.ok_or_else(|| anyhow!("BGRA cache texture was null"))?;

        // Set up D3D11 Video Processor for GPU scaling + BGRA -> NV12 (BT.709).
        let video_device: ID3D11VideoDevice = device
            .cast()
            .context("GPU does not support ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .context("GPU does not support ID3D11VideoContext")?;

        let vp_content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
            OutputWidth: dst_width,
            OutputHeight: dst_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };

        let enumerator: ID3D11VideoProcessorEnumerator =
            unsafe { video_device.CreateVideoProcessorEnumerator(&vp_content) }
                .context("CreateVideoProcessorEnumerator failed")?;
        let video_processor: ID3D11VideoProcessor =
            unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
                .context("CreateVideoProcessor failed")?;

        // Configure source/destination rectangles and BT.709 color space.
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_width as i32,
            bottom: src_height as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_width as i32,
            bottom: dst_height as i32,
        };
        // Full-range RGB input (0..255)
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        // BT.709 YCbCr matrix (bit 2 = 1) + limited nominal range 16..235 (bits 4..5 = 1)
        let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4),
        };

        unsafe {
            video_context.VideoProcessorSetStreamSourceRect(&video_processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&video_processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&video_processor, true, Some(&dst_rect));
            video_context.VideoProcessorSetStreamColorSpace(&video_processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&video_processor, &out_cs);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&video_processor, 0, false);
        }

        // Input view for BGRA cache texture.
        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view_opt: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            video_device.CreateVideoProcessorInputView(
                &bgra_cache,
                &enumerator,
                &in_view_desc,
                Some(&mut input_view_opt),
            )
        }
        .context("CreateVideoProcessorInputView failed")?;
        let input_view = input_view_opt.ok_or_else(|| anyhow!("Video processor input view was null"))?;

        // NV12 output texture pool (ring buffer).
        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_width,
            Height: dst_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let mut nv12_pool = Vec::with_capacity(NV12_POOL_SIZE);
        for _ in 0..NV12_POOL_SIZE {
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&nv12_desc, None, Some(&mut tex_opt)) }
                .context("CreateTexture2D (NV12) failed")?;
            let tex = tex_opt.ok_or_else(|| anyhow!("NV12 texture was null"))?;

            let mut view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &tex,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut view_opt),
                )
            }
            .context("CreateVideoProcessorOutputView failed")?;
            let view = view_opt.ok_or_else(|| anyhow!("NV12 output view was null"))?;
            nv12_pool.push((tex, view));
        }

        Ok(Self {
            device,
            context,
            video_context,
            video_processor,
            output1,
            duplication: Some(duplication),
            bgra_cache,
            input_view,
            nv12_pool,
            pool_idx: 0,
            has_frame: false,
            src_width,
            src_height,
            dst_width,
            dst_height,
        })
    }

    fn recreate_duplication(&mut self) {
        self.duplication = None;
        match unsafe { self.output1.DuplicateOutput(&self.device) } {
            Ok(dup) => {
                log::info!("DXGI Desktop Duplication re-acquired");
                self.duplication = Some(dup);
            }
            Err(err) => {
                log::warn!("Failed to re-acquire DXGI duplication: {}", err);
            }
        }
    }

    /// Captures the next desktop frame (or reuses the last cached frame on timeout)
    /// and converts/scales it on the GPU into an NV12 texture from the ring pool.
    pub fn capture_next_nv12(&mut self, timeout_ms: u32) -> Result<Option<ID3D11Texture2D>> {
        if self.duplication.is_none() {
            self.recreate_duplication();
            if self.duplication.is_none() {
                if !self.has_frame {
                    return Ok(None);
                }
            }
        }

        let mut need_recreate = false;
        if let Some(dup) = &self.duplication {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource_opt = None;

            match unsafe { dup.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource_opt) } {
                Ok(()) => {
                    if let Some(resource) = resource_opt {
                        if let Ok(desktop_tex) = resource.cast::<ID3D11Texture2D>() {
                            unsafe {
                                self.context.CopyResource(&self.bgra_cache, &desktop_tex);
                            }
                            self.has_frame = true;
                        }
                    }
                    let _ = unsafe { dup.ReleaseFrame() };
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    // Desktop didn't change; reuse bgra_cache below if we have at least one frame.
                }
                Err(err)
                    if err.code() == DXGI_ERROR_ACCESS_LOST
                        || err.code() == DXGI_ERROR_INVALID_CALL =>
                {
                    log::warn!("DXGI duplication access lost ({}), re-acquiring...", err);
                    need_recreate = true;
                }
                Err(err) => {
                    log::warn!("AcquireNextFrame error: {}", err);
                }
            }
        }

        if need_recreate {
            self.recreate_duplication();
        }

        if !self.has_frame {
            return Ok(None);
        }

        let (nv12_tex, out_view) = &self.nv12_pool[self.pool_idx];
        self.pool_idx = (self.pool_idx + 1) % self.nv12_pool.len();

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        };

        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.video_processor, out_view, 0, &[stream.clone()])
        };
        unsafe {
            ManuallyDrop::drop(&mut stream.pInputSurface);
        }
        blt_res.context("VideoProcessorBlt (BGRA -> NV12) failed")?;

        Ok(Some(nv12_tex.clone()))
    }
}
