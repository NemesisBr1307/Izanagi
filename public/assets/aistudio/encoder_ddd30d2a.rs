use std::ffi::c_void;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

#[repr(C)]
struct MfEncoderConfig {
    out_width: u32,
    out_height: u32,
    fps: u32,
    bitrate_bps: u32,
    low_latency_preset: u8,
    hw_only: u8,
    crop_ultrawide_16_9: u8,
}

#[repr(C)]
struct MfEncoderInfo {
    is_hardware: u8,
    encoder_name: [u8; 128],
}

extern "C" {
    fn mf_h264_create(
        d3d11_device_ptr: *mut c_void,
        d3d11_context_ptr: *mut c_void,
        in_w: u32,
        in_h: u32,
        cfg: *const MfEncoderConfig,
        out_info: *mut MfEncoderInfo,
        err_buf: *mut u8,
        err_cap: u32,
    ) -> *mut c_void;

    fn mf_h264_encode_d3d11(
        handle: *mut c_void,
        src_bgra_tex_ptr: *mut c_void,
        src_w: u32,
        src_h: u32,
        pts_100ns: i64,
        force_keyframe: u8,
        out_buf: *mut u8,
        out_cap: u32,
        out_len: *mut u32,
        out_is_keyframe: *mut u8,
        err_buf: *mut u8,
        err_cap: u32,
    ) -> i32;

    fn mf_h264_poll_output(
        handle: *mut c_void,
        out_buf: *mut u8,
        out_cap: u32,
        out_len: *mut u32,
        out_is_keyframe: *mut u8,
        err_buf: *mut u8,
        err_cap: u32,
    ) -> i32;

    fn mf_h264_update_bitrate(handle: *mut c_void, bitrate_bps: u32) -> i32;

    fn mf_h264_destroy(handle: *mut c_void);

    fn mf_cursor_overlay_create(
        d3d11_device_ptr: *mut c_void,
        d3d11_context_ptr: *mut c_void,
    ) -> *mut c_void;

    fn mf_cursor_overlay_update_shape(
        handle: *mut c_void,
        bgra_data: *const u8,
        width: u32,
        height: u32,
    ) -> i32;

    fn mf_cursor_overlay_draw(
        handle: *mut c_void,
        target_bgra_tex_ptr: *mut c_void,
        x: i32,
        y: i32,
    ) -> i32;

    fn mf_cursor_overlay_destroy(handle: *mut c_void);
}

pub(super) struct MfCursorOverlayHandle {
    ptr: *mut c_void,
}

impl MfCursorOverlayHandle {
    pub(super) fn create(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Option<Self> {
        let ptr = unsafe { mf_cursor_overlay_create(device.as_raw(), context.as_raw()) };
        if ptr.is_null() {
            None
        } else {
            Some(Self { ptr })
        }
    }

    pub(super) fn update_shape(&mut self, bgra: &[u8], w: u32, h: u32) -> bool {
        if self.ptr.is_null()
            || w == 0
            || h == 0
            || bgra.len() < (w as usize).saturating_mul(h as usize).saturating_mul(4)
        {
            return false;
        }
        unsafe { mf_cursor_overlay_update_shape(self.ptr, bgra.as_ptr(), w, h) == 0 }
    }

    pub(super) fn draw(&mut self, target: &ID3D11Texture2D, x: i32, y: i32) -> bool {
        if self.ptr.is_null() {
            return false;
        }
        unsafe { mf_cursor_overlay_draw(self.ptr, target.as_raw(), x, y) == 0 }
    }
}

impl Drop for MfCursorOverlayHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                mf_cursor_overlay_destroy(self.ptr);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

fn c_buf_to_string(buf: &[u8]) -> String {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).trim().to_string()
}

pub(super) struct MfH264Handle {
    ptr: *mut c_void,
    pub(super) is_hardware: bool,
    pub(super) encoder_name: String,
    pub(super) out_w: u32,
    pub(super) out_h: u32,
}

impl MfH264Handle {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn create(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
        fps: u32,
        bitrate_bps: u32,
        low_latency: bool,
        hw_only: bool,
        crop_ultrawide_16_9: bool,
    ) -> Result<Self, String> {
        let cfg = MfEncoderConfig {
            out_width: out_w,
            out_height: out_h,
            fps: fps.max(1),
            bitrate_bps: bitrate_bps.clamp(500_000, 50_000_000),
            low_latency_preset: if low_latency { 1 } else { 0 },
            hw_only: if hw_only { 1 } else { 0 },
            crop_ultrawide_16_9: if crop_ultrawide_16_9 { 1 } else { 0 },
        };
        let mut info = MfEncoderInfo {
            is_hardware: 0,
            encoder_name: [0u8; 128],
        };
        let mut err_buf = [0u8; 512];
        let ptr = unsafe {
            mf_h264_create(
                device.as_raw(),
                context.as_raw(),
                in_w,
                in_h,
                &cfg,
                &mut info,
                err_buf.as_mut_ptr(),
                err_buf.len() as u32,
            )
        };
        if ptr.is_null() {
            let msg = c_buf_to_string(&err_buf);
            return Err(if msg.is_empty() {
                "Falha ao criar encoder H.264 Media Foundation".to_string()
            } else {
                msg
            });
        }
        let encoder_name = c_buf_to_string(&info.encoder_name);
        Ok(Self {
            ptr,
            is_hardware: info.is_hardware != 0,
            encoder_name: if encoder_name.is_empty() {
                "Media Foundation H.264".to_string()
            } else {
                encoder_name
            },
            out_w,
            out_h,
        })
    }

    pub(super) fn encode_d3d11(
        &mut self,
        tex: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        pts_100ns: i64,
        force_keyframe: bool,
        out_buf: &mut [u8],
    ) -> Result<Option<(usize, bool)>, String> {
        let mut out_len: u32 = 0;
        let mut is_key: u8 = 0;
        let mut err_buf = [0u8; 512];
        let res = unsafe {
            mf_h264_encode_d3d11(
                self.ptr,
                tex.as_raw(),
                src_w,
                src_h,
                pts_100ns,
                if force_keyframe { 1 } else { 0 },
                out_buf.as_mut_ptr(),
                out_buf.len() as u32,
                &mut out_len,
                &mut is_key,
                err_buf.as_mut_ptr(),
                err_buf.len() as u32,
            )
        };
        if res < 0 {
            let msg = c_buf_to_string(&err_buf);
            return Err(if msg.is_empty() {
                "Falha no encode H.264".to_string()
            } else {
                msg
            });
        }
        if res == 0 || out_len == 0 {
            return Ok(None);
        }
        Ok(Some((out_len as usize, is_key != 0)))
    }

    pub(super) fn poll_output(&mut self, out_buf: &mut [u8]) -> Result<Option<(usize, bool)>, String> {
        let mut out_len: u32 = 0;
        let mut is_key: u8 = 0;
        let mut err_buf = [0u8; 512];
        let res = unsafe {
            mf_h264_poll_output(
                self.ptr,
                out_buf.as_mut_ptr(),
                out_buf.len() as u32,
                &mut out_len,
                &mut is_key,
                err_buf.as_mut_ptr(),
                err_buf.len() as u32,
            )
        };
        if res < 0 {
            let msg = c_buf_to_string(&err_buf);
            return Err(if msg.is_empty() {
                "Falha ao drenar saída H.264".to_string()
            } else {
                msg
            });
        }
        if res == 0 || out_len == 0 {
            return Ok(None);
        }
        Ok(Some((out_len as usize, is_key != 0)))
    }

    pub(super) fn update_bitrate(&mut self, bitrate_bps: u32) {
        unsafe {
            let _ = mf_h264_update_bitrate(self.ptr, bitrate_bps.clamp(500_000, 50_000_000));
        }
    }
}

impl Drop for MfH264Handle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                mf_h264_destroy(self.ptr);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

pub(super) fn compute_target_encode_size(src_w: i32, src_h: i32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = src_w.max(16) as u32;
    let sh = src_h.max(16) as u32;
    if max_w == 0 || max_h == 0 {
        return ((sw & !1).max(16), (sh & !1).max(16));
    }
    let scale = (max_w as f64 / sw as f64)
        .min(max_h as f64 / sh as f64)
        .min(1.0);
    let ow = (((sw as f64) * scale).round() as u32).max(16) & !1;
    let oh = (((sh as f64) * scale).round() as u32).max(16) & !1;
    (ow.max(16), oh.max(16))
}

pub(super) struct TimerPeriodGuard;
impl TimerPeriodGuard {
    pub(super) fn enter() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}
impl Drop for TimerPeriodGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}
