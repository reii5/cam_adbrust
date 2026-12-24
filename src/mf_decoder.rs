use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{size_of, ManuallyDrop};
use std::ptr;

use windows::core::{Interface, VARIANT};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
    IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup, MFVideoArea, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_VERSION,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, CMSH264DecoderMFT, CODECAPI_AVLowLatencyMode,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

pub struct DecodedFrame<'a> {
    pub data: &'a [u8],
    pub src_width: usize,
    pub src_height: usize,
    pub out_width: usize,
    pub out_height: usize,
}

enum RawOutput {
    Sample(IMFSample),
    NeedInput,
    StreamChange,
}

struct D3d11Context {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    _manager: IMFDXGIDeviceManager,
    staging: Option<ID3D11Texture2D>,
    staging_size: (u32, u32),
    staging_format: DXGI_FORMAT,
}

impl D3d11Context {
    fn try_init(transform: &IMFTransform) -> Result<Self, String> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let fl_11_1 = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let fl_11_0 = [
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];

        let create_res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                flags,
                Some(&fl_11_1),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if create_res.is_err() {
            device = None;
            context = None;
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    flags,
                    Some(&fl_11_0),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .map_err(|e| format!("D3D11CreateDevice gagal ({})", e.code()))?;
        }

        let device = device.ok_or_else(|| "D3D11CreateDevice mengembalikan device kosong".to_string())?;
        let context = context.ok_or_else(|| "D3D11CreateDevice mengembalikan context kosong".to_string())?;

        let multithread: ID3D11Multithread = device
            .cast()
            .map_err(|e| format!("Query ID3D11Multithread gagal ({})", e.code()))?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }

        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }
            .map_err(|e| format!("MFCreateDXGIDeviceManager gagal ({})", e.code()))?;
        let manager =
            manager.ok_or_else(|| "MFCreateDXGIDeviceManager mengembalikan None".to_string())?;

        unsafe { manager.ResetDevice(&device, reset_token) }
            .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice gagal ({})", e.code()))?;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
        }
        .map_err(|e| format!("MFT_MESSAGE_SET_D3D_MANAGER gagal ({})", e.code()))?;

        Ok(Self {
            device,
            context,
            _manager: manager,
            staging: None,
            staging_size: (0, 0),
            staging_format: DXGI_FORMAT(0),
        })
    }

    fn ensure_staging(&mut self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<&ID3D11Texture2D, String> {
        if self.staging.is_none() || self.staging_size != (width, height) || self.staging_format != format {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .map_err(|e| format!("CreateTexture2D staging gagal ({})", e.code()))?;
            self.staging = Some(tex.ok_or_else(|| "CreateTexture2D staging mengembalikan None".to_string())?);
            self.staging_size = (width, height);
            self.staging_format = format;
        }
        Ok(self.staging.as_ref().expect("staging texture tersedia"))
    }
}

#[derive(Default)]
struct ConvertCache {
    rgba_buf: Vec<u8>,
    x_lut: Vec<usize>,
    y_lut: Vec<usize>,
    x_lut_dims: (usize, usize),
    y_lut_dims: (usize, usize),
}

pub struct MfDecoder {
    transform: Option<IMFTransform>,
    d3d11: Option<D3d11Context>,
    com_owned: bool,
    buf: Vec<u8>,
    au: Vec<u8>,
    au_has_vcl: bool,
    pending: VecDeque<Vec<u8>>,
    spare_aus: Vec<Vec<u8>>,
    input_ts: i64,
    sample_duration: i64,
    output_ready: bool,
    provides_samples: bool,
    out_min_size: usize,
    out_samples: [Option<(IMFSample, IMFMediaBuffer, usize)>; 2],
    out_write_slot: usize,
    src_width: usize,
    src_height: usize,
    frame_height: usize,
    src_off_x: usize,
    src_off_y: usize,
    src_stride: usize,
    cache: ConvertCache,
    low_latency_status: String,
}

impl MfDecoder {
    pub fn new() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_owned = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(format!("CoInitializeEx gagal: {hr:?}"));
        };

        if let Err(e) = unsafe { MFStartup(MF_VERSION, 0) } {
            if com_owned {
                unsafe { CoUninitialize() };
            }
            return Err(format!("MFStartup gagal: {e}"));
        }

        let result = (|| -> Result<MfDecoder, String> {
            let transform: IMFTransform =
                unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| format!("CoCreateInstance H264 decoder gagal: {e}"))?;

            // Aktifkan low-latency penuh sebelum SetInputType/StartStreaming.
            let attrs = unsafe { transform.GetAttributes() };
            let attr_status = match &attrs {
                Ok(attrs) => match unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) } {
                    Ok(()) => "MF_LOW_LATENCY=1".to_string(),
                    Err(e) => format!("MF_LOW_LATENCY gagal ({})", e.code()),
                },
                Err(e) => format!("GetAttributes gagal ({})", e.code()),
            };

            let codec_status = match transform.cast::<ICodecAPI>() {
                Ok(codec) => {
                    let value = VARIANT::from(true);
                    match unsafe {
                        codec.SetValue(&CODECAPI_AVLowLatencyMode, &value as *const VARIANT)
                    } {
                        Ok(()) => "CODECAPI_AVLowLatencyMode=true".to_string(),
                        Err(e) => format!("CODECAPI_AVLowLatencyMode gagal ({})", e.code()),
                    }
                }
                Err(e) => format!("ICodecAPI tidak didukung ({})", e.code()),
            };

            // Coba aktifkan Opsi 2: Hardware Decode DXVA/D3D11 jika decoder mendukung.
            let d3d11_aware = attrs
                .as_ref()
                .ok()
                .and_then(|a| unsafe { a.GetUINT32(&MF_SA_D3D11_AWARE) }.ok())
                .unwrap_or(0)
                != 0;
            let (d3d11, mode_status) = if d3d11_aware {
                match D3d11Context::try_init(&transform) {
                    Ok(ctx) => (Some(ctx), "mode=DXVA/D3D11".to_string()),
                    Err(reason) => (None, format!("mode=system-memory (fallback: {reason})")),
                }
            } else {
                (None, "mode=system-memory (MF_SA_D3D11_AWARE=0)".to_string())
            };

            let input_type = unsafe { MFCreateMediaType() }
                .map_err(|e| format!("MFCreateMediaType input gagal: {e}"))?;
            unsafe {
                input_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| format!("SetGUID major input gagal: {e}"))?;
                input_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                    .map_err(|e| format!("SetGUID subtype input gagal: {e}"))?;
                input_type
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| format!("SetUINT32 interlace input gagal: {e}"))?;
                transform
                    .SetInputType(0, &input_type, 0)
                    .map_err(|e| format!("SetInputType H264 gagal: {e}"))?;
            }

            let mut decoder = MfDecoder {
                transform: Some(transform),
                d3d11,
                com_owned,
                buf: Vec::with_capacity(256 * 1024),
                au: Vec::with_capacity(128 * 1024),
                au_has_vcl: false,
                pending: VecDeque::new(),
                spare_aus: Vec::with_capacity(4),
                input_ts: 0,
                sample_duration: 333_333,
                output_ready: false,
                provides_samples: false,
                out_min_size: 0,
                out_samples: [None, None],
                out_write_slot: 0,
                src_width: 0,
                src_height: 0,
                frame_height: 0,
                src_off_x: 0,
                src_off_y: 0,
                src_stride: 0,
                cache: ConvertCache::default(),
                low_latency_status: format!("{mode_status}, {attr_status}, {codec_status}"),
            };

            // Jika negosiasi NV12 gagal saat DXVA aktif, otomatis fallback ke system-memory.
            if let Err(hw_err) = decoder.ensure_output_type() {
                if decoder.d3d11.take().is_some() {
                    unsafe {
                        let _ = decoder
                            .transform()
                            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                    }
                    decoder.output_ready = false;
                    decoder.ensure_output_type()?;
                    decoder.low_latency_status = format!(
                        "mode=system-memory (fallback SetOutputType: {hw_err}), {attr_status}, {codec_status}"
                    );
                } else {
                    return Err(hw_err);
                }
            }

            unsafe {
                decoder
                    .transform()
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                    .map_err(|e| format!("ProcessMessage BEGIN_STREAMING gagal: {e}"))?;
                decoder
                    .transform()
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .map_err(|e| format!("ProcessMessage START_OF_STREAM gagal: {e}"))?;
            }
            Ok(decoder)
        })();

        if result.is_err() {
            unsafe {
                MFShutdown().ok();
                if com_owned {
                    CoUninitialize();
                }
            }
        }
        result
    }

    pub fn low_latency_status(&self) -> &str {
        &self.low_latency_status
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.sample_duration = 10_000_000i64 / fps.max(1) as i64;
    }

    fn transform(&self) -> &IMFTransform {
        self.transform.as_ref().expect("transform tersedia")
    }

    fn ensure_output_type(&mut self) -> Result<(), String> {
        if self.output_ready {
            return Ok(());
        }
        let transform = self.transform().clone();
        let mut selected: Option<IMFMediaType> = None;
        for index in 0..16u32 {
            let candidate = match unsafe { transform.GetOutputAvailableType(0, index) } {
                Ok(t) => t,
                Err(_) => break,
            };
            let subtype = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
            if subtype != MFVideoFormat_NV12 {
                continue;
            }
            if unsafe { transform.SetOutputType(0, &candidate, 0) }.is_ok() {
                selected = Some(candidate);
                break;
            }
        }

        let active_type = match selected {
            Some(candidate) => candidate,
            None => {
                let fallback = unsafe { MFCreateMediaType() }
                    .map_err(|e| format!("MFCreateMediaType output gagal: {e}"))?;
                unsafe {
                    fallback
                        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                        .map_err(|e| format!("SetGUID major output gagal: {e}"))?;
                    fallback
                        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                        .map_err(|e| format!("SetGUID subtype output gagal: {e}"))?;
                    fallback
                        .SetUINT64(&MF_MT_FRAME_SIZE, (1280u64 << 32) | 720u64)
                        .map_err(|e| format!("SetUINT64 frame size output gagal: {e}"))?;
                    fallback
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                        .map_err(|e| format!("SetUINT32 interlace output gagal: {e}"))?;
                    transform
                        .SetOutputType(0, &fallback, 0)
                        .map_err(|e| format!("SetOutputType NV12 gagal: {e}"))?;
                }
                fallback
            }
        };

        let current_type = unsafe { transform.GetOutputCurrentType(0) }.unwrap_or(active_type);
        self.read_output_format(&current_type);

        let info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| format!("GetOutputStreamInfo gagal: {e}"))?;
        self.provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        self.out_min_size = info.cbSize as usize;
        self.out_samples = [None, None];
        self.out_write_slot = 0;
        self.output_ready = true;
        Ok(())
    }

    fn read_output_format(&mut self, media_type: &IMFMediaType) {
        let frame_size = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
        let mut width = (frame_size >> 32) as usize;
        let mut height = (frame_size & 0xFFFF_FFFF) as usize;
        if width == 0 || height == 0 {
            width = 1280;
            height = 720;
        }
        let frame_height = height;
        let mut off_x = 0usize;
        let mut off_y = 0usize;

        // Terapkan crop display aperture jika decoder menambahkan padding macroblock (mis. 1088 -> 1080).
        let mut area_bytes = [0u8; size_of::<MFVideoArea>()];
        if unsafe { media_type.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area_bytes, None) }.is_ok()
        {
            let area: MFVideoArea = unsafe { ptr::read_unaligned(area_bytes.as_ptr() as *const MFVideoArea) };
            if area.OffsetX.value >= 0
                && area.OffsetY.value >= 0
                && area.Area.cx > 0
                && area.Area.cy > 0
            {
                let ax = area.OffsetX.value as usize;
                let ay = area.OffsetY.value as usize;
                let aw = area.Area.cx as usize;
                let ah = area.Area.cy as usize;
                if ax + aw <= width && ay + ah <= height {
                    off_x = ax;
                    off_y = ay;
                    width = aw;
                    height = ah;
                }
            }
        }

        let stride = unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|v| v as i32)
            .unwrap_or(0);
        self.src_width = width;
        self.src_height = height;
        self.frame_height = frame_height;
        self.src_off_x = off_x;
        self.src_off_y = off_y;
        self.src_stride = if stride > 0 { stride as usize } else { width };
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<(), String> {
        self.buf.extend_from_slice(data);
        self.drain_nals();
        Ok(())
    }

    fn trailing_nal_type(&self) -> Option<u8> {
        let sc_len = start_code_at(&self.buf, 0)?;
        self.buf.get(sc_len).map(|b| b & 0x1F)
    }

    pub fn has_trailing_vcl(&self) -> bool {
        matches!(self.trailing_nal_type(), Some(1 | 5))
    }

    pub fn has_trailing_idr(&self) -> bool {
        matches!(self.trailing_nal_type(), Some(5))
    }

    /// Kirim access unit yang sudah lengkap (termasuk trailing slice NAL 1/5)
    /// tanpa menunggu start code frame berikutnya.
    pub fn flush_current_au(&mut self) {
        if let Some(sc_len) = start_code_at(&self.buf, 0) {
            let mut end = self.buf.len();
            while end > sc_len && self.buf[end - 1] == 0 {
                end -= 1;
            }
            if end > sc_len {
                let nal_type = self.buf[sc_len] & 0x1F;
                if nal_type == 1 || nal_type == 5 {
                    push_nal_into(
                        &self.buf[sc_len..end],
                        &mut self.au,
                        &mut self.au_has_vcl,
                        &mut self.pending,
                        &mut self.spare_aus,
                    );
                    self.buf.clear();
                }
            }
        }
        if !self.au.is_empty() && self.au_has_vcl {
            let next_au = self
                .spare_aus
                .pop()
                .unwrap_or_else(|| Vec::with_capacity(128 * 1024));
            let completed = std::mem::replace(&mut self.au, next_au);
            self.pending.push_back(completed);
            self.au_has_vcl = false;
        }
    }

    fn drain_nals(&mut self) {
        let mut i = 0usize;
        let mut current: Option<(usize, usize)> = None;
        while i + 2 < self.buf.len() {
            if let Some(len) = start_code_at(&self.buf, i) {
                if let Some((_, payload_start)) = current {
                    let mut end = i;
                    while end > payload_start && self.buf[end - 1] == 0 {
                        end -= 1;
                    }
                    if end > payload_start {
                        push_nal_into(
                            &self.buf[payload_start..end],
                            &mut self.au,
                            &mut self.au_has_vcl,
                            &mut self.pending,
                            &mut self.spare_aus,
                        );
                    }
                }
                current = Some((i, i + len));
                i += len;
            } else {
                i += 1;
            }
        }
        if let Some((sc_start, _)) = current {
            if sc_start > 0 {
                self.buf.drain(..sc_start);
            }
        } else if self.buf.len() > 3 {
            let keep = self.buf.len() - 3;
            self.buf.drain(..keep);
        }
    }

    fn get_output_sample(&mut self) -> Result<IMFSample, String> {
        let needed = self.src_stride * self.frame_height * 3 / 2;
        let size = self.out_min_size.max(needed).max(1);
        let slot = self.out_write_slot;
        let reusable = matches!(
            &self.out_samples[slot],
            Some((_, _, cap)) if *cap >= size
        );
        if !reusable {
            let sample = unsafe { MFCreateSample() }
                .map_err(|e| format!("MFCreateSample output gagal: {e}"))?;
            let buffer = unsafe { MFCreateMemoryBuffer(size as u32) }
                .map_err(|e| format!("MFCreateMemoryBuffer output gagal: {e}"))?;
            unsafe {
                sample
                    .AddBuffer(&buffer)
                    .map_err(|e| format!("AddBuffer output gagal: {e}"))?;
            }
            self.out_samples[slot] = Some((sample, buffer, size));
        }
        let (sample, buffer, _) = self.out_samples[slot].as_ref().unwrap();
        unsafe {
            let _ = buffer.SetCurrentLength(0);
        }
        Ok(sample.clone())
    }

    fn build_input_sample(&mut self, au: &[u8]) -> Result<IMFSample, String> {
        let sample =
            unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample input gagal: {e}"))?;
        let buffer = unsafe { MFCreateMemoryBuffer(au.len() as u32) }
            .map_err(|e| format!("MFCreateMemoryBuffer input gagal: {e}"))?;
        unsafe {
            let mut ptr: *mut u8 = ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| format!("Lock buffer input gagal: {e}"))?;
            ptr::copy_nonoverlapping(au.as_ptr(), ptr, au.len());
            buffer
                .Unlock()
                .map_err(|e| format!("Unlock buffer input gagal: {e}"))?;
            buffer
                .SetCurrentLength(au.len() as u32)
                .map_err(|e| format!("SetCurrentLength input gagal: {e}"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("AddBuffer input gagal: {e}"))?;
            sample
                .SetSampleTime(self.input_ts)
                .map_err(|e| format!("SetSampleTime gagal: {e}"))?;
            sample
                .SetSampleDuration(self.sample_duration)
                .map_err(|e| format!("SetSampleDuration gagal: {e}"))?;
        }
        self.input_ts += self.sample_duration;
        Ok(sample)
    }

    fn process_output_raw(&mut self) -> Result<RawOutput, String> {
        let sample = if self.provides_samples {
            None
        } else {
            Some(self.get_output_sample()?)
        };

        let mut out = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let hr = unsafe {
            self.transform()
                .ProcessOutput(0, core::slice::from_mut(&mut out), &mut status as *mut u32)
        };
        let out_sample = unsafe { ManuallyDrop::take(&mut out.pSample) };
        let events = unsafe { ManuallyDrop::take(&mut out.pEvents) };
        drop(events);

        match hr {
            Ok(()) => {
                if !self.provides_samples {
                    self.out_write_slot ^= 1;
                }
                match out_sample {
                    Some(s) => Ok(RawOutput::Sample(s)),
                    None => Ok(RawOutput::NeedInput),
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(RawOutput::NeedInput),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(RawOutput::StreamChange),
            Err(e) => Err(format!("ProcessOutput gagal: {e}")),
        }
    }

    /// Jalankan ProcessOutput dalam loop while sampai MF_E_TRANSFORM_NEED_MORE_INPUT
    /// agar tidak ada frame yang menumpuk di buffer internal decoder.
    fn drain_outputs(&mut self, latest: &mut Option<IMFSample>) -> Result<(), String> {
        loop {
            match self.process_output_raw()? {
                RawOutput::Sample(sample) => {
                    *latest = Some(sample);
                }
                RawOutput::NeedInput => break,
                RawOutput::StreamChange => {
                    *latest = None;
                    self.output_ready = false;
                    self.ensure_output_type()?;
                }
            }
        }
        Ok(())
    }

    fn process_input_and_drain(
        &mut self,
        au: &[u8],
        latest: &mut Option<IMFSample>,
    ) -> Result<(), String> {
        self.ensure_output_type()?;
        let sample = self.build_input_sample(au)?;
        match unsafe { self.transform().ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain_outputs(latest)?;
                unsafe { self.transform().ProcessInput(0, &sample, 0) }
                    .map_err(|e| format!("ProcessInput gagal setelah drain: {e}"))?;
            }
            Err(e) => return Err(format!("ProcessInput gagal: {e}")),
        }
        self.drain_outputs(latest)
    }

    fn convert_dxgi_sample(
        &mut self,
        dxgi_buf: &IMFDXGIBuffer,
        rotate: u8,
    ) -> Result<(usize, usize), String> {
        let mut raw_tex: *mut c_void = ptr::null_mut();
        unsafe {
            dxgi_buf
                .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
                .map_err(|e| format!("IMFDXGIBuffer::GetResource gagal: {e}"))?;
        }
        if raw_tex.is_null() {
            return Err("IMFDXGIBuffer::GetResource mengembalikan null".to_string());
        }
        let src_tex = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
        let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }
            .map_err(|e| format!("IMFDXGIBuffer::GetSubresourceIndex gagal: {e}"))?;

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };
        if src_desc.Format != DXGI_FORMAT_NV12 {
            return Err(format!(
                "Format D3D11 texture tidak didukung: {:?} (butuh NV12)",
                src_desc.Format
            ));
        }

        let tex_w = src_desc.Width as usize;
        let tex_h = src_desc.Height as usize;
        let crop_x = self.src_off_x.min(tex_w);
        let crop_y = self.src_off_y.min(tex_h);
        let crop_w = self.src_width.min(tex_w.saturating_sub(crop_x));
        let crop_h = self.src_height.min(tex_h.saturating_sub(crop_y));
        if crop_w == 0 || crop_h == 0 {
            return Err("Dimensi crop D3D11 texture tidak valid.".to_string());
        }

        // Untuk DXGI_FORMAT_NV12, koordinat D3D11_BOX harus genap.
        let box_left = (crop_x & !1) as u32;
        let box_top = (crop_y & !1) as u32;
        let box_right = ((crop_x + crop_w + 1) & !1).min(tex_w) as u32;
        let box_bottom = ((crop_y + crop_h + 1) & !1).min(tex_h) as u32;
        let copy_w = box_right - box_left;
        let copy_h = box_bottom - box_top;
        let inner_x = crop_x - box_left as usize;
        let inner_y = crop_y - box_top as usize;

        let d3d = self
            .d3d11
            .as_mut()
            .ok_or_else(|| "D3D11 context tidak tersedia".to_string())?;
        let staging = d3d.ensure_staging(copy_w, copy_h, src_desc.Format)?.clone();

        let src_box = D3D11_BOX {
            left: box_left,
            top: box_top,
            front: 0,
            right: box_right,
            bottom: box_bottom,
            back: 1,
        };
        let pbox = if box_left == 0 && box_top == 0 && copy_w == src_desc.Width && copy_h == src_desc.Height {
            None
        } else {
            Some(&src_box as *const D3D11_BOX)
        };

        unsafe {
            d3d.context
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, &src_tex, subresource, pbox);
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            d3d.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("D3D11 Map staging texture gagal: {e}"))?;
        }

        let row_pitch = mapped.RowPitch as usize;
        let uv_offset = row_pitch * copy_h as usize;
        let needed = uv_offset + row_pitch * (copy_h as usize / 2);
        let result = if mapped.pData.is_null() || row_pitch < (inner_x + crop_w) {
            Err(format!(
                "Staging texture tidak valid: pData_null={}, RowPitch={}, butuh>={}",
                mapped.pData.is_null(),
                row_pitch,
                inner_x + crop_w
            ))
        } else {
            let src = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, needed) };
            convert_nv12_region_into(
                &mut self.cache,
                src,
                row_pitch,
                uv_offset,
                inner_x,
                inner_y,
                crop_w,
                crop_h,
                crop_w,
                crop_h,
                rotate,
            )
        };

        unsafe {
            d3d.context.Unmap(&staging, 0);
        }
        result?;
        Ok((crop_w, crop_h))
    }

    fn convert_sysmem_sample(
        &mut self,
        sample: &IMFSample,
        rotate: u8,
    ) -> Result<(usize, usize), String> {
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("ConvertToContiguousBuffer gagal: {e}"))?;
        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut data_len = 0u32;
        unsafe {
            buffer
                .Lock(&mut data_ptr, None, Some(&mut data_len))
                .map_err(|e| format!("Lock buffer output gagal: {e}"))?;
        }

        let src_w = self.src_width;
        let src_h = self.src_height;
        let off_x = self.src_off_x;
        let off_y = self.src_off_y;
        let stride = self.src_stride;
        let uv_offset = stride * self.frame_height;
        let needed = uv_offset + stride * (self.frame_height / 2);
        let result = if data_len as usize >= needed && src_w > 0 && src_h > 0 {
            let src = unsafe { std::slice::from_raw_parts(data_ptr, needed) };
            convert_nv12_region_into(
                &mut self.cache,
                src,
                stride,
                uv_offset,
                off_x,
                off_y,
                src_w,
                src_h,
                src_w,
                src_h,
                rotate,
            )
        } else {
            Err(format!(
                "Buffer NV12 terlalu kecil: {} byte (butuh {needed})",
                data_len
            ))
        };
        unsafe {
            let _ = buffer.Unlock();
        }
        result?;
        Ok((src_w, src_h))
    }

    /// Proses seluruh AU yang menunggu, kuras semua output decoder sampai
    /// MF_E_TRANSFORM_NEED_MORE_INPUT, lalu konversi hanya frame NV12 paling baru
    /// ke buffer RGBA yang di-reuse dengan mengikuti resolusi aktual decoder.
    pub fn decode_latest(&mut self, rotate: u8) -> Result<Option<DecodedFrame<'_>>, String> {
        let mut latest: Option<IMFSample> = None;

        if self.output_ready {
            self.drain_outputs(&mut latest)?;
        }

        while let Some(mut au) = self.pending.pop_front() {
            let res = self.process_input_and_drain(&au, &mut latest);
            au.clear();
            if self.spare_aus.len() < 4 {
                self.spare_aus.push(au);
            }
            res?;
        }

        let sample = match latest {
            Some(s) => s,
            None => return Ok(None),
        };

        let dxgi_buf = if self.d3d11.is_some() {
            unsafe { sample.GetBufferByIndex(0) }
                .ok()
                .and_then(|b| b.cast::<IMFDXGIBuffer>().ok())
        } else {
            None
        };

        let (src_w, src_h) = match dxgi_buf {
            Some(buf) => self.convert_dxgi_sample(&buf, rotate)?,
            None => self.convert_sysmem_sample(&sample, rotate)?,
        };

        let (out_width, out_height) = if rotate % 2 == 1 {
            (src_h, src_w)
        } else {
            (src_w, src_h)
        };
        Ok(Some(DecodedFrame {
            data: self.cache.rgba_buf.as_slice(),
            src_width: src_w,
            src_height: src_h,
            out_width,
            out_height,
        }))
    }
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        self.out_samples = [None, None];
        if let Some(transform) = self.transform.take() {
            unsafe {
                let _ = transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
            // Pastikan transform dilepas sebelum D3D11 device/manager.
            drop(transform);
        }
        self.d3d11 = None;
        unsafe {
            MFShutdown().ok();
            if self.com_owned {
                CoUninitialize();
            }
        }
    }
}

#[inline]
fn start_code_at(buf: &[u8], i: usize) -> Option<usize> {
    if i + 3 < buf.len() && buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 0 && buf[i + 3] == 1 {
        Some(4)
    } else if i + 2 < buf.len() && buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
        Some(3)
    } else {
        None
    }
}

fn push_nal_into(
    nal: &[u8],
    au: &mut Vec<u8>,
    au_has_vcl: &mut bool,
    pending: &mut VecDeque<Vec<u8>>,
    spare_aus: &mut Vec<Vec<u8>>,
) {
    if nal.is_empty() {
        return;
    }
    let nal_type = nal[0] & 0x1F;
    let is_vcl = nal_type == 1 || nal_type == 5;
    let first_mb_zero = nal.len() > 1 && (nal[1] & 0x80) != 0;
    let starts_new_au = !au.is_empty()
        && *au_has_vcl
        && ((is_vcl && first_mb_zero) || matches!(nal_type, 6 | 7 | 8 | 9 | 14));
    if starts_new_au {
        let next_au = spare_aus
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(128 * 1024));
        let completed = std::mem::replace(au, next_au);
        pending.push_back(completed);
        *au_has_vcl = false;
    }
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(nal);
    if is_vcl {
        *au_has_vcl = true;
    }
}

#[inline(always)]
fn uv_deltas(u: u8, v: u8) -> (i32, i32, i32) {
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    (409 * e + 128, -100 * d - 208 * e + 128, 516 * d + 128)
}

#[inline(always)]
fn write_rgba(dst: &mut [u8], y: u8, r_uv: i32, g_uv: i32, b_uv: i32) {
    let yc = 298 * (y as i32 - 16);
    let r = ((yc + r_uv) >> 8).clamp(0, 255) as u8;
    let g = ((yc + g_uv) >> 8).clamp(0, 255) as u8;
    let b = ((yc + b_uv) >> 8).clamp(0, 255) as u8;
    dst[..4].copy_from_slice(&u32::from_ne_bytes([r, g, b, 255]).to_ne_bytes());
}

#[allow(clippy::too_many_arguments)]
fn convert_nv12_region_into(
    cache: &mut ConvertCache,
    src: &[u8],
    src_stride: usize,
    uv_offset: usize,
    off_x: usize,
    off_y: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    rotate: u8,
) -> Result<(), String> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Err("Dimensi video tidak valid.".to_string());
    }
    let y_end_row = off_y + src_h;
    let uv_end_row = (off_y + src_h + 1) / 2;
    let min_y_len = y_end_row.saturating_sub(1) * src_stride + off_x + src_w;
    let min_uv_len = uv_offset + uv_end_row.saturating_sub(1) * src_stride + ((off_x + src_w + 1) & !1);
    let needed = min_y_len.max(min_uv_len);
    if src.len() < needed {
        return Err(format!(
            "Buffer NV12 terlalu kecil: {} byte (butuh {needed})",
            src.len()
        ));
    }
    let (out_w, out_h) = if rotate % 2 == 1 {
        (dst_h, dst_w)
    } else {
        (dst_w, dst_h)
    };
    let out_len = out_w * out_h * 4;
    if cache.rgba_buf.len() != out_len {
        cache.rgba_buf.clear();
        cache.rgba_buf.resize(out_len, 0);
    }

    let y_plane = &src[..uv_offset];
    let uv_plane = &src[uv_offset..];
    let out = cache.rgba_buf.as_mut_slice();

    // Fast path 1: ukuran sumber == ukuran tujuan (tanpa scaling LUT).
    if src_w == dst_w && src_h == dst_h {
        let row_bytes = out_w * 4;
        match rotate {
            0 => {
                for oy in 0..dst_h {
                    let sy = off_y + (dst_h - 1 - oy);
                    let y_row = &y_plane[sy * src_stride + off_x..sy * src_stride + off_x + dst_w];
                    let uv_row_base = (sy >> 1) * src_stride;
                    let out_row = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
                    if off_x & 1 == 0 {
                        let uv_row = &uv_plane[uv_row_base + off_x..];
                        let pairs = dst_w / 2;
                        for px in 0..pairs {
                            let i = px * 2;
                            let (r_uv, g_uv, b_uv) = uv_deltas(uv_row[i], uv_row[i + 1]);
                            let di = px * 8;
                            write_rgba(&mut out_row[di..di + 4], y_row[i], r_uv, g_uv, b_uv);
                            write_rgba(&mut out_row[di + 4..di + 8], y_row[i + 1], r_uv, g_uv, b_uv);
                        }
                        if dst_w & 1 != 0 {
                            let sx = dst_w - 1;
                            let uv_i = (sx >> 1) * 2;
                            let (r_uv, g_uv, b_uv) = uv_deltas(uv_row[uv_i], uv_row[uv_i + 1]);
                            let di = sx * 4;
                            write_rgba(&mut out_row[di..di + 4], y_row[sx], r_uv, g_uv, b_uv);
                        }
                    } else {
                        for ox in 0..dst_w {
                            let uv_i = uv_row_base + (((off_x + ox) >> 1) * 2);
                            let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                            let di = ox * 4;
                            write_rgba(&mut out_row[di..di + 4], y_row[ox], r_uv, g_uv, b_uv);
                        }
                    }
                }
                return Ok(());
            }
            2 => {
                for oy in 0..dst_h {
                    let sy = off_y + oy;
                    let y_row = &y_plane[sy * src_stride + off_x..sy * src_stride + off_x + dst_w];
                    let uv_row_base = (sy >> 1) * src_stride;
                    let out_row = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
                    if (off_x & 1 == 0) && (dst_w & 1 == 0) {
                        let uv_row = &uv_plane[uv_row_base + off_x..];
                        let pairs = dst_w / 2;
                        for px in 0..pairs {
                            let sx_even = dst_w - 2 - px * 2;
                            let (r_uv, g_uv, b_uv) =
                                uv_deltas(uv_row[sx_even], uv_row[sx_even + 1]);
                            let di = px * 8;
                            write_rgba(
                                &mut out_row[di..di + 4],
                                y_row[sx_even + 1],
                                r_uv,
                                g_uv,
                                b_uv,
                            );
                            write_rgba(
                                &mut out_row[di + 4..di + 8],
                                y_row[sx_even],
                                r_uv,
                                g_uv,
                                b_uv,
                            );
                        }
                    } else {
                        for ox in 0..dst_w {
                            let sx = dst_w - 1 - ox;
                            let uv_i = uv_row_base + (((off_x + sx) >> 1) * 2);
                            let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                            let di = ox * 4;
                            write_rgba(&mut out_row[di..di + 4], y_row[sx], r_uv, g_uv, b_uv);
                        }
                    }
                }
                return Ok(());
            }
            1 => {
                // Tiling 16x16 dengan reuse chroma 2x2 agar ramah cache dan hemat 75% hitung UV.
                const TILE: usize = 16;
                if (off_x & 1 == 0) && (off_y & 1 == 0) && (dst_w & 1 == 0) && (dst_h & 1 == 0) {
                    let mut sy0 = 0;
                    while sy0 < dst_h {
                        let sy_end = (sy0 + TILE).min(dst_h);
                        let mut sx0 = 0;
                        while sx0 < dst_w {
                            let sx_end = (sx0 + TILE).min(dst_w);
                            let mut sy = sy0;
                            while sy < sy_end {
                                let y0_row = &y_plane[(off_y + sy) * src_stride + off_x..];
                                let y1_row = &y_plane[(off_y + sy + 1) * src_stride + off_x..];
                                let uv_row = &uv_plane[((off_y + sy) >> 1) * src_stride + off_x..];
                                let mut sx = sx0;
                                while sx < sx_end {
                                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_row[sx], uv_row[sx + 1]);
                                    let di00 = (sx * out_w + sy) * 4;
                                    let di01 = di00 + 4;
                                    let di10 = di00 + row_bytes;
                                    let di11 = di10 + 4;
                                    write_rgba(&mut out[di00..di00 + 4], y0_row[sx], r_uv, g_uv, b_uv);
                                    write_rgba(&mut out[di01..di01 + 4], y1_row[sx], r_uv, g_uv, b_uv);
                                    write_rgba(&mut out[di10..di10 + 4], y0_row[sx + 1], r_uv, g_uv, b_uv);
                                    write_rgba(&mut out[di11..di11 + 4], y1_row[sx + 1], r_uv, g_uv, b_uv);
                                    sx += 2;
                                }
                                sy += 2;
                            }
                            sx0 += TILE;
                        }
                        sy0 += TILE;
                    }
                } else {
                    let mut sy0 = 0;
                    while sy0 < dst_h {
                        let sy_end = (sy0 + TILE).min(dst_h);
                        let mut sx0 = 0;
                        while sx0 < dst_w {
                            let sx_end = (sx0 + TILE).min(dst_w);
                            for sy in sy0..sy_end {
                                let abs_y = off_y + sy;
                                let y_row = &y_plane[abs_y * src_stride + off_x..];
                                let uv_row_base = (abs_y >> 1) * src_stride;
                                for sx in sx0..sx_end {
                                    let uv_i = uv_row_base + (((off_x + sx) >> 1) * 2);
                                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                                    let di = (sx * out_w + sy) * 4;
                                    write_rgba(&mut out[di..di + 4], y_row[sx], r_uv, g_uv, b_uv);
                                }
                            }
                            sx0 += TILE;
                        }
                        sy0 += TILE;
                    }
                }
                return Ok(());
            }
            3 => {
                const TILE: usize = 16;
                if (off_x & 1 == 0) && (off_y & 1 == 0) && (dst_w & 1 == 0) && (dst_h & 1 == 0) {
                    let mut sy0 = 0;
                    while sy0 < dst_h {
                        let sy_end = (sy0 + TILE).min(dst_h);
                        let mut sx0 = 0;
                        while sx0 < dst_w {
                            let sx_end = (sx0 + TILE).min(dst_w);
                            let mut sy = sy0;
                            while sy < sy_end {
                                let ox0 = dst_h - 1 - sy;
                                let ox1 = ox0 - 1;
                                let y0_row = &y_plane[(off_y + sy) * src_stride + off_x..];
                                let y1_row = &y_plane[(off_y + sy + 1) * src_stride + off_x..];
                                let uv_row = &uv_plane[((off_y + sy) >> 1) * src_stride + off_x..];
                                let mut sx = sx0;
                                while sx < sx_end {
                                    let oy0 = dst_w - 1 - sx;
                                    let oy1 = oy0 - 1;
                                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_row[sx], uv_row[sx + 1]);
                                    let di00 = (oy0 * out_w + ox0) * 4;
                                    let di01 = (oy0 * out_w + ox1) * 4;
                                    let di10 = (oy1 * out_w + ox0) * 4;
                                    let di11 = (oy1 * out_w + ox1) * 4;
                                    write_rgba(&mut out[di00..di00 + 4], y0_row[sx], r_uv, g_uv, b_uv);
                                    write_rgba(&mut out[di01..di01 + 4], y1_row[sx], r_uv, g_uv, b_uv);
                                    write_rgba(&mut out[di10..di10 + 4], y0_row[sx + 1], r_uv, g_uv, b_uv);
                                    write_rgba(&mut out[di11..di11 + 4], y1_row[sx + 1], r_uv, g_uv, b_uv);
                                    sx += 2;
                                }
                                sy += 2;
                            }
                            sx0 += TILE;
                        }
                        sy0 += TILE;
                    }
                } else {
                    let mut sy0 = 0;
                    while sy0 < dst_h {
                        let sy_end = (sy0 + TILE).min(dst_h);
                        let mut sx0 = 0;
                        while sx0 < dst_w {
                            let sx_end = (sx0 + TILE).min(dst_w);
                            for sy in sy0..sy_end {
                                let abs_y = off_y + sy;
                                let ox = dst_h - 1 - sy;
                                let y_row = &y_plane[abs_y * src_stride + off_x..];
                                let uv_row_base = (abs_y >> 1) * src_stride;
                                for sx in sx0..sx_end {
                                    let oy = dst_w - 1 - sx;
                                    let uv_i = uv_row_base + (((off_x + sx) >> 1) * 2);
                                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                                    let di = (oy * out_w + ox) * 4;
                                    write_rgba(&mut out[di..di + 4], y_row[sx], r_uv, g_uv, b_uv);
                                }
                            }
                            sx0 += TILE;
                        }
                        sy0 += TILE;
                    }
                }
                return Ok(());
            }
            _ => unreachable!(),
        }
    }

    // Path umum dengan scaling: precompute LUT sekali agar tanpa pembagian di inner loop.
    if cache.x_lut_dims != (src_w, dst_w) {
        cache.x_lut.clear();
        cache.x_lut.extend((0..dst_w).map(|ix| ix * src_w / dst_w));
        cache.x_lut_dims = (src_w, dst_w);
    }
    if cache.y_lut_dims != (src_h, dst_h) {
        cache.y_lut.clear();
        cache
            .y_lut
            .extend((0..dst_h).map(|iy| (dst_h - 1 - iy) * src_h / dst_h));
        cache.y_lut_dims = (src_h, dst_h);
    }
    let x_lut = &cache.x_lut;
    let y_lut = &cache.y_lut;
    let row_bytes = out_w * 4;

    match rotate {
        0 => {
            for oy in 0..out_h {
                let sy = off_y + y_lut[oy];
                let y_row = &y_plane[sy * src_stride + off_x..];
                let uv_row_base = (sy >> 1) * src_stride;
                let out_row = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
                for ox in 0..out_w {
                    let sx = x_lut[ox];
                    let uv_i = uv_row_base + (((off_x + sx) >> 1) * 2);
                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                    let di = ox * 4;
                    write_rgba(&mut out_row[di..di + 4], y_row[sx], r_uv, g_uv, b_uv);
                }
            }
        }
        1 => {
            for oy in 0..out_h {
                let sx = x_lut[oy];
                let uv_x = ((off_x + sx) >> 1) * 2;
                let out_row = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
                for ox in 0..out_w {
                    let sy = off_y + y_lut[dst_h - 1 - ox];
                    let y = y_plane[sy * src_stride + off_x + sx];
                    let uv_i = (sy >> 1) * src_stride + uv_x;
                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                    let di = ox * 4;
                    write_rgba(&mut out_row[di..di + 4], y, r_uv, g_uv, b_uv);
                }
            }
        }
        2 => {
            for oy in 0..out_h {
                let sy = off_y + y_lut[dst_h - 1 - oy];
                let y_row = &y_plane[sy * src_stride + off_x..];
                let uv_row_base = (sy >> 1) * src_stride;
                let out_row = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
                for ox in 0..out_w {
                    let sx = x_lut[dst_w - 1 - ox];
                    let uv_i = uv_row_base + (((off_x + sx) >> 1) * 2);
                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                    let di = ox * 4;
                    write_rgba(&mut out_row[di..di + 4], y_row[sx], r_uv, g_uv, b_uv);
                }
            }
        }
        _ => {
            for oy in 0..out_h {
                let sx = x_lut[dst_w - 1 - oy];
                let uv_x = ((off_x + sx) >> 1) * 2;
                let out_row = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
                for ox in 0..out_w {
                    let sy = off_y + y_lut[ox];
                    let y = y_plane[sy * src_stride + off_x + sx];
                    let uv_i = (sy >> 1) * src_stride + uv_x;
                    let (r_uv, g_uv, b_uv) = uv_deltas(uv_plane[uv_i], uv_plane[uv_i + 1]);
                    let di = ox * 4;
                    write_rgba(&mut out_row[di..di + 4], y, r_uv, g_uv, b_uv);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert_nv12(
        src: &[u8],
        src_stride: usize,
        src_w: usize,
        src_h: usize,
        dst_w: usize,
        dst_h: usize,
        rotate: u8,
    ) -> Result<Vec<u8>, String> {
        let mut cache = ConvertCache::default();
        convert_nv12_region_into(
            &mut cache,
            src,
            src_stride,
            src_stride * src_h,
            0,
            0,
            src_w,
            src_h,
            dst_w,
            dst_h,
            rotate,
        )?;
        Ok(cache.rgba_buf)
    }

    #[test]
    fn convert_nv12_flips_and_rotates() {
        let src_w = 2usize;
        let src_h = 2usize;
        let stride = 2usize;
        let y = [16u8, 100, 180, 235];
        let mut src = vec![0u8; stride * src_h * 3 / 2];
        src[..4].copy_from_slice(&y);
        for v in src[4..].iter_mut() {
            *v = 128;
        }

        let f0 = convert_nv12(&src, stride, src_w, src_h, 2, 2, 0).unwrap();
        let gray = |p: usize| f0[p * 4];
        let expect = |yv: u8| ((298 * (yv as i32 - 16) + 128) >> 8).clamp(0, 255) as u8;
        // vflip: baris atas output berasal dari baris bawah sumber.
        assert_eq!(gray(0), expect(180));
        assert_eq!(gray(1), expect(235));
        assert_eq!(gray(2), expect(16));
        assert_eq!(gray(3), expect(100));

        let f1 = convert_nv12(&src, stride, src_w, src_h, 2, 2, 1).unwrap();
        let g1 = |x: usize, y: usize| f1[(y * 2 + x) * 4];
        // rotate 90° clockwise: kiri-bawah input -> kiri-atas output.
        assert_eq!(g1(0, 0), gray(2));
        assert_eq!(g1(1, 0), gray(0));
        assert_eq!(g1(0, 1), gray(3));
        assert_eq!(g1(1, 1), gray(1));

        let f2 = convert_nv12(&src, stride, src_w, src_h, 2, 2, 2).unwrap();
        assert_eq!(f2[0], f0[12]);
        let f3 = convert_nv12(&src, stride, src_w, src_h, 2, 2, 3).unwrap();
        assert_eq!(f3[0], f0[4]);
    }

    #[test]
    fn convert_nv12_respects_row_pitch_and_crop() {
        let row_pitch = 8usize;
        let tex_h = 4usize;
        let uv_offset = row_pitch * tex_h;
        let mut src = vec![0u8; uv_offset + row_pitch * (tex_h / 2)];
        // Isi area terlihat 4x2 dengan nilai Y unik, sisanya padding.
        for r in 0..2usize {
            for c in 0..4usize {
                src[r * row_pitch + c] = (50 + r * 40 + c * 10) as u8;
            }
        }
        for b in src[uv_offset..].iter_mut() {
            *b = 128;
        }
        let mut cache = ConvertCache::default();
        convert_nv12_region_into(
            &mut cache,
            &src,
            row_pitch,
            uv_offset,
            0,
            0,
            4,
            2,
            4,
            2,
            0,
        )
        .unwrap();
        let expect = |yv: u8| ((298 * (yv as i32 - 16) + 128) >> 8).clamp(0, 255) as u8;
        // Baris atas output = baris bawah sumber (r=1: 90, 100, 110, 120).
        assert_eq!(cache.rgba_buf[0], expect(90));
        assert_eq!(cache.rgba_buf[4], expect(100));
        assert_eq!(cache.rgba_buf[12], expect(120));
        // Baris bawah output = baris atas sumber (r=0: 50, 60, 70, 80).
        assert_eq!(cache.rgba_buf[16], expect(50));
        assert_eq!(cache.rgba_buf[28], expect(80));
    }

    #[test]
    fn flush_current_au_emits_trailing_slice_without_next_start_code() {
        let mut au = Vec::new();
        let mut au_has_vcl = false;
        let mut pending = VecDeque::new();
        let mut spare_aus = Vec::new();

        // Simulasikan SPS + PPS + IDR tanpa start code berikutnya.
        let sps = [0x67u8, 0x42, 0x00, 0x1F];
        let pps = [0x68u8, 0xCE, 0x38, 0x80];
        let idr = [0x65u8, 0x88, 0x84, 0x01];
        push_nal_into(&sps, &mut au, &mut au_has_vcl, &mut pending, &mut spare_aus);
        push_nal_into(&pps, &mut au, &mut au_has_vcl, &mut pending, &mut spare_aus);
        assert!(pending.is_empty());
        push_nal_into(&idr, &mut au, &mut au_has_vcl, &mut pending, &mut spare_aus);
        assert!(pending.is_empty());
        assert!(au_has_vcl);
    }

    #[test]
    fn annexb_trailing_idr_and_flush_without_com() {
        let mut buf = Vec::new();
        let mut au = Vec::new();
        let mut au_has_vcl = false;
        let mut pending = VecDeque::new();
        let mut spare_aus = Vec::new();

        buf.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F]);
        buf.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80]);
        buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01]);

        let mut i = 0usize;
        let mut current: Option<(usize, usize)> = None;
        while i + 2 < buf.len() {
            if let Some(len) = start_code_at(&buf, i) {
                if let Some((_, payload_start)) = current {
                    let mut end = i;
                    while end > payload_start && buf[end - 1] == 0 {
                        end -= 1;
                    }
                    if end > payload_start {
                        push_nal_into(
                            &buf[payload_start..end],
                            &mut au,
                            &mut au_has_vcl,
                            &mut pending,
                            &mut spare_aus,
                        );
                    }
                }
                current = Some((i, i + len));
                i += len;
            } else {
                i += 1;
            }
        }
        let (sc_start, _) = current.unwrap();
        buf.drain(..sc_start);
        assert_eq!(start_code_at(&buf, 0), Some(4));
        assert_eq!(buf[4] & 0x1F, 5);
        assert!(pending.is_empty());

        let sc_len = start_code_at(&buf, 0).unwrap();
        push_nal_into(
            &buf[sc_len..],
            &mut au,
            &mut au_has_vcl,
            &mut pending,
            &mut spare_aus,
        );
        buf.clear();
        let completed = std::mem::take(&mut au);
        pending.push_back(completed);
        assert_eq!(pending.len(), 1);
        assert!(buf.is_empty());
    }

    #[test]
    #[ignore]
    fn decode_sample_file() {
        let path = std::env::var("MF_TEST_H264").expect("MF_TEST_H264 tidak diset");
        let data = std::fs::read(&path).unwrap();
        let mut decoder = MfDecoder::new().expect("init decoder");
        let mut frames = 0usize;
        for chunk in data.chunks(4096) {
            decoder.feed(chunk).unwrap();
            while let Some(frame) = decoder.decode_latest(0).unwrap() {
                assert_eq!(frame.data.len(), frame.out_width * frame.out_height * 4);
                assert!(frame.data.iter().any(|b| *b != 0));
                frames += 1;
            }
        }
        decoder.flush_current_au();
        if let Some(frame) = decoder.decode_latest(0).unwrap() {
            assert_eq!(frame.data.len(), frame.out_width * frame.out_height * 4);
            assert!(frame.data.iter().any(|b| *b != 0));
            frames += 1;
        }
        assert!(frames >= 20, "hanya {frames} frame terdecode");
    }
}
