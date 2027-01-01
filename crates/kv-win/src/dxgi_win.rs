#![cfg(windows)]

//! Windows DXGI Desktop Duplication (`IDXGIOutput1::DuplicateOutput`) persistent
//! shadow-buffer capture and event-driven visual settle (`AcquireNextFrame` +
//! `GetFrameDirtyRects`).
//!
//! On hybrid Optimus laptops (e.g., Intel Arc iGPU driving the panel + NVIDIA dGPU
//! running local LLM inference), the D3D11 device is created on the exact adapter
//! owning the target display output, consuming **0.00 MiB** of discrete GPU VRAM.
//! Automatically falls back to Win32 GDI in Session 0, on UAC/lock-screen
//! `DXGI_ERROR_ACCESS_LOST`, rotated outputs, multi-monitor spanning crops, or
//! whenever `DIVE_WIN_NO_DXGI=1` is set.

use crate::capture_win::clamped_window_rect;
use crate::hud_win::current_hud_screen_rect;
use crate::windows_win::id_to_hwnd;
use kv_core::types::{
    event_settle_enabled, filter_and_union_dirty_rects, VisualSettleOutcome, WindowInfo,
    EVENT_SETTLE_MIN_DIRTY_AREA,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_SINGLETHREADED,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
};

/// Partial dirty-rect `CopySubresourceRegion` threshold (40% of desktop area).
const PARTIAL_DIRTY_AREA_PCT: u64 = 40;
/// After fatal Session-0 / unsupported failure, wait before retrying DXGI init.
const FAIL_BACKOFF: Duration = Duration::from_secs(30);

static DXGI_MANAGER: OnceLock<Mutex<DxgiManager>> = OnceLock::new();
static DXGI_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
static NEXT_WATCH_TOKEN: AtomicU64 = AtomicU64::new(1);

pub fn dxgi_enabled() -> bool {
    !DXGI_UNSUPPORTED.load(Ordering::Relaxed)
        && std::env::var("DIVE_WIN_NO_DXGI").as_deref() != Ok("1")
}

struct ReleaseFrameGuard<'a> {
    dupl: &'a IDXGIOutputDuplication,
}

impl Drop for ReleaseFrameGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
    }
}

struct OutputDuplicator {
    desktop_rect: [i32; 4], // [left, top, right, bottom] in virtual screen coordinates
    width: u32,
    height: u32,
    _device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    shadow_bgra: Vec<u8>,
    shadow_valid: bool,
    last_used: Instant,
    move_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    dirty_buf: Vec<RECT>,
}

enum PumpOutcome {
    Timeout,
    CursorOnly,
    Updated {
        /// Screen-space `[l, t, r, b]` rects for every dirty/moved region in this frame.
        screen_rects: Vec<[i32; 4]>,
    },
    AccessLost,
}

struct DxgiManager {
    outputs: HashMap<[i32; 4], OutputDuplicator>,
    last_init_fail: Option<Instant>,
    watches: HashMap<u64, ([i32; 4], Instant)>,
}

// Safety: D3D11_CREATE_DEVICE_SINGLETHREADED objects and IDXGIOutputDuplication are
// exclusively accessed while holding the global `DXGI_MANAGER` Mutex.
unsafe impl Send for DxgiManager {}

impl DxgiManager {
    fn new() -> Self {
        Self {
            outputs: HashMap::new(),
            last_init_fail: None,
            watches: HashMap::new(),
        }
    }

    fn find_cached_key_containing(&self, rect: [i32; 4]) -> Option<[i32; 4]> {
        self.outputs.keys().copied().find(|&dr| {
            rect[0] >= dr[0] && rect[1] >= dr[1] && rect[2] <= dr[2] && rect[3] <= dr[3]
        })
    }

    fn ensure_duplicator_for_rect(&mut self, rect: [i32; 4]) -> Option<[i32; 4]> {
        if let Some(key) = self.find_cached_key_containing(rect) {
            return Some(key);
        }
        if let Some(t) = self.last_init_fail {
            if t.elapsed() < FAIL_BACKOFF {
                return None;
            }
        }
        match self.create_duplicator_for_rect(rect) {
            Some(dup) => {
                let key = dup.desktop_rect;
                self.outputs.insert(key, dup);
                self.last_init_fail = None;
                Some(key)
            }
            None => {
                self.last_init_fail = Some(Instant::now());
                None
            }
        }
    }

    fn create_duplicator_for_rect(&self, rect: [i32; 4]) -> Option<OutputDuplicator> {
        unsafe {
            let prev_dpi =
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let res = self.create_duplicator_for_rect_inner(rect);
            if !prev_dpi.is_invalid() {
                let _ = SetThreadDpiAwarenessContext(prev_dpi);
            }
            res
        }
    }

    fn create_duplicator_for_rect_inner(&self, rect: [i32; 4]) -> Option<OutputDuplicator> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut adapter_idx = 0u32;
            loop {
                let adapter = match factory.EnumAdapters1(adapter_idx) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                adapter_idx += 1;

                let mut out_idx = 0u32;
                loop {
                    let output = match adapter.EnumOutputs(out_idx) {
                        Ok(o) => o,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(_) => break,
                    };
                    out_idx += 1;

                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    if !desc.AttachedToDesktop.as_bool()
                        || desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                    {
                        continue;
                    }
                    let dr = [
                        desc.DesktopCoordinates.left,
                        desc.DesktopCoordinates.top,
                        desc.DesktopCoordinates.right,
                        desc.DesktopCoordinates.bottom,
                    ];
                    if rect[0] < dr[0] || rect[1] < dr[1] || rect[2] > dr[2] || rect[3] > dr[3] {
                        continue;
                    }
                    let width = (dr[2] - dr[0]).max(0) as u32;
                    let height = (dr[3] - dr[1]).max(0) as u32;
                    if width == 0 || height == 0 {
                        continue;
                    }

                    let adapter_base: IDXGIAdapter = adapter.cast().ok()?;
                    let mut device: Option<ID3D11Device> = None;
                    let mut ctx: Option<ID3D11DeviceContext> = None;
                    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
                    if D3D11CreateDevice(
                        Some(&adapter_base),
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED,
                        Some(&feature_levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut ctx),
                    )
                    .is_err()
                    {
                        continue;
                    }
                    let (Some(device), Some(ctx)) = (device, ctx) else {
                        continue;
                    };
                    let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                        continue;
                    };
                    let dupl = match output1.DuplicateOutput(&device) {
                        Ok(d) => d,
                        Err(_) => {
                            return None;
                        }
                    };
                    let stg_desc = D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging: Option<ID3D11Texture2D> = None;
                    if device
                        .CreateTexture2D(&stg_desc, None, Some(&mut staging))
                        .is_err()
                    {
                        return None;
                    }
                    let staging = staging?;
                    let byte_len = (width as usize)
                        .checked_mul(height as usize)?
                        .checked_mul(4)?;
                    tracing::debug!(
                        target: "kv_win::dxgi",
                        desktop_rect = ?dr,
                        width,
                        height,
                        adapter_idx,
                        out_idx,
                        "DXGI desktop duplicator attached"
                    );
                    return Some(OutputDuplicator {
                        desktop_rect: dr,
                        width,
                        height,
                        _device: device,
                        ctx,
                        dupl,
                        staging,
                        shadow_bgra: vec![0u8; byte_len],
                        shadow_valid: false,
                        last_used: Instant::now(),
                        move_buf: Vec::with_capacity(64),
                        dirty_buf: Vec::with_capacity(128),
                    });
                }
            }
            tracing::debug!(
                target: "kv_win::dxgi",
                rect = ?rect,
                "DXGI desktop duplicator unavailable for rect; falling back to GDI"
            );
            None
        }
    }
}

impl OutputDuplicator {
    fn pump_frame(&mut self, timeout_ms: u32) -> PumpOutcome {
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(e) = self
                .dupl
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            {
                let code = e.code();
                if code == DXGI_ERROR_WAIT_TIMEOUT {
                    return PumpOutcome::Timeout;
                }
                if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_SESSION_DISCONNECTED {
                    return PumpOutcome::AccessLost;
                }
                return PumpOutcome::AccessLost;
            }
            let _release_guard = ReleaseFrameGuard { dupl: &self.dupl };

            // Cursor-only metadata update with no desktop pixel change.
            if frame_info.LastPresentTime == 0 && self.shadow_valid {
                return PumpOutcome::CursorOnly;
            }

            let Some(res) = resource else {
                return PumpOutcome::AccessLost;
            };
            let Ok(desktop_tex) = res.cast::<ID3D11Texture2D>() else {
                return PumpOutcome::AccessLost;
            };

            let mut move_count = 0usize;
            let mut dirty_count = 0usize;
            if frame_info.TotalMetadataBufferSize > 0 {
                let mut req_bytes = 0u32;
                let max_moves = (frame_info.TotalMetadataBufferSize as usize)
                    / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>().max(1);
                if self.move_buf.len() < max_moves.max(1) {
                    self.move_buf
                        .resize(max_moves.max(1), DXGI_OUTDUPL_MOVE_RECT::default());
                }
                if self
                    .dupl
                    .GetFrameMoveRects(
                        (self.move_buf.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>())
                            as u32,
                        self.move_buf.as_mut_ptr(),
                        &mut req_bytes,
                    )
                    .is_ok()
                {
                    move_count =
                        (req_bytes as usize) / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                }

                let mut dirty_req_bytes = 0u32;
                let max_dirty = (frame_info.TotalMetadataBufferSize as usize)
                    / std::mem::size_of::<RECT>().max(1);
                if self.dirty_buf.len() < max_dirty.max(1) {
                    self.dirty_buf.resize(max_dirty.max(1), RECT::default());
                }
                if self
                    .dupl
                    .GetFrameDirtyRects(
                        (self.dirty_buf.len() * std::mem::size_of::<RECT>()) as u32,
                        self.dirty_buf.as_mut_ptr(),
                        &mut dirty_req_bytes,
                    )
                    .is_ok()
                {
                    dirty_count = (dirty_req_bytes as usize) / std::mem::size_of::<RECT>();
                }
            }

            let ox = self.desktop_rect[0];
            let oy = self.desktop_rect[1];
            let mut screen_rects = Vec::with_capacity(dirty_count + move_count);
            let mut local_union: Option<[u32; 4]> = None;

            for m in &self.move_buf[..move_count] {
                let l = m.DestinationRect.left.clamp(0, self.width as i32);
                let t = m.DestinationRect.top.clamp(0, self.height as i32);
                let r = m.DestinationRect.right.clamp(l, self.width as i32);
                let b = m.DestinationRect.bottom.clamp(t, self.height as i32);
                if r > l && b > t {
                    screen_rects.push([ox + l, oy + t, ox + r, oy + b]);
                }
            }
            for d in &self.dirty_buf[..dirty_count] {
                let l = d.left.clamp(0, self.width as i32);
                let t = d.top.clamp(0, self.height as i32);
                let r = d.right.clamp(l, self.width as i32);
                let b = d.bottom.clamp(t, self.height as i32);
                if r > l && b > t {
                    screen_rects.push([ox + l, oy + t, ox + r, oy + b]);
                    local_union = Some(match local_union {
                        None => [l as u32, t as u32, r as u32, b as u32],
                        Some(u) => [
                            u[0].min(l as u32),
                            u[1].min(t as u32),
                            u[2].max(r as u32),
                            u[3].max(b as u32),
                        ],
                    });
                }
            }

            let do_partial = if self.shadow_valid && move_count == 0 {
                if let Some([ux1, uy1, ux2, uy2]) = local_union {
                    let area = (ux2 - ux1) as u64 * (uy2 - uy1) as u64;
                    let total = (self.width as u64) * (self.height as u64);
                    area > 0 && area * 100 <= total * PARTIAL_DIRTY_AREA_PCT
                } else {
                    false
                }
            } else {
                false
            };

            let copy_box = if do_partial {
                local_union.unwrap_or([0, 0, self.width, self.height])
            } else {
                [0, 0, self.width, self.height]
            };

            if do_partial {
                let bx = D3D11_BOX {
                    left: copy_box[0],
                    top: copy_box[1],
                    front: 0,
                    right: copy_box[2],
                    bottom: copy_box[3],
                    back: 1,
                };
                self.ctx.CopySubresourceRegion(
                    &self.staging,
                    0,
                    copy_box[0],
                    copy_box[1],
                    0,
                    &desktop_tex,
                    0,
                    Some(&bx),
                );
            } else {
                self.ctx.CopyResource(&self.staging, &desktop_tex);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if self
                .ctx
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .is_err()
            {
                return PumpOutcome::AccessLost;
            }
            let src_pitch = mapped.RowPitch as usize;
            let dst_pitch = (self.width as usize) * 4;
            let x_byte_off = (copy_box[0] as usize) * 4;
            let copy_row_bytes = ((copy_box[2] - copy_box[0]) as usize) * 4;
            let src_base = mapped.pData as *const u8;
            if !src_base.is_null() && src_pitch >= x_byte_off + copy_row_bytes {
                for y in (copy_box[1] as usize)..(copy_box[3] as usize) {
                    let src_ptr = src_base.add(y * src_pitch + x_byte_off);
                    let src_slice = std::slice::from_raw_parts(src_ptr, copy_row_bytes);
                    let dst_off = y * dst_pitch + x_byte_off;
                    self.shadow_bgra[dst_off..dst_off + copy_row_bytes].copy_from_slice(src_slice);
                }
                self.shadow_valid = true;
            }
            self.ctx.Unmap(&self.staging, 0);

            if screen_rects.is_empty() && frame_info.LastPresentTime != 0 {
                screen_rects.push(self.desktop_rect);
            }
            PumpOutcome::Updated { screen_rects }
        }
    }

    fn crop_bgra_scaled(
        &self,
        sx: i32,
        sy: i32,
        sw: i32,
        sh: i32,
        dst_w: i32,
        dst_h: i32,
    ) -> Vec<u8> {
        let rx = (sx - self.desktop_rect[0]).max(0) as usize;
        let ry = (sy - self.desktop_rect[1]).max(0) as usize;
        let sw_u = sw as usize;
        let sh_u = sh as usize;
        let dw_u = dst_w as usize;
        let dh_u = dst_h as usize;
        let src_stride = (self.width as usize) * 4;
        let mut out = vec![0u8; dw_u * dh_u * 4];

        if dw_u == sw_u && dh_u == sh_u {
            let row_bytes = dw_u * 4;
            for y in 0..dh_u {
                let s_off = (ry + y) * src_stride + rx * 4;
                let d_off = y * row_bytes;
                out[d_off..d_off + row_bytes]
                    .copy_from_slice(&self.shadow_bgra[s_off..s_off + row_bytes]);
            }
            return out;
        }

        // Fast fixed-point bilinear downscale directly from persistent CPU shadow BGRA.
        let x_step = ((sw_u as u64) << 16) / (dw_u as u64);
        let y_step = ((sh_u as u64) << 16) / (dh_u as u64);
        let max_sx = sw_u.saturating_sub(1);
        let max_sy = sh_u.saturating_sub(1);
        for dy in 0..dh_u {
            let fy = (dy as u64) * y_step + (y_step >> 1);
            let sy0 = ((fy >> 16) as usize).min(max_sy);
            let sy1 = (sy0 + 1).min(max_sy);
            let wy = ((fy & 0xFFFF) >> 8) as u32;
            let iwy = 256 - wy;
            let row0 = (ry + sy0) * src_stride;
            let row1 = (ry + sy1) * src_stride;
            let dst_row = dy * dw_u * 4;
            for dx in 0..dw_u {
                let fx = (dx as u64) * x_step + (x_step >> 1);
                let sx0 = ((fx >> 16) as usize).min(max_sx);
                let sx1 = (sx0 + 1).min(max_sx);
                let wx = ((fx & 0xFFFF) >> 8) as u32;
                let iwx = 256 - wx;
                let p00 = row0 + (rx + sx0) * 4;
                let p01 = row0 + (rx + sx1) * 4;
                let p10 = row1 + (rx + sx0) * 4;
                let p11 = row1 + (rx + sx1) * 4;
                let d_off = dst_row + dx * 4;
                let w00 = iwx * iwy;
                let w01 = wx * iwy;
                let w10 = iwx * wy;
                let w11 = wx * wy;
                for c in 0..3 {
                    let v = self.shadow_bgra[p00 + c] as u32 * w00
                        + self.shadow_bgra[p01 + c] as u32 * w01
                        + self.shadow_bgra[p10 + c] as u32 * w10
                        + self.shadow_bgra[p11 + c] as u32 * w11;
                    out[d_off + c] = (v >> 16) as u8;
                }
                out[d_off + 3] = 255;
            }
        }
        out
    }

    fn crop_luma(&self, sx: i32, sy: i32, sw: i32, sh: i32, gw: i32, gh: i32) -> Vec<u8> {
        let rx = (sx - self.desktop_rect[0]).max(0) as usize;
        let ry = (sy - self.desktop_rect[1]).max(0) as usize;
        let sw_u = sw as usize;
        let sh_u = sh as usize;
        let gw_u = gw as usize;
        let gh_u = gh as usize;
        let src_stride = (self.width as usize) * 4;
        let mut luma = Vec::with_capacity(gw_u * gh_u);
        for gy in 0..gh_u {
            let sy_off = ry + ((gy * sh_u) + sh_u / 2) / gh_u;
            let row = sy_off.min(self.height as usize - 1) * src_stride;
            for gx in 0..gw_u {
                let sx_off = rx + ((gx * sw_u) + sw_u / 2) / gw_u;
                let off = row + sx_off.min(self.width as usize - 1) * 4;
                let b = self.shadow_bgra[off] as u32;
                let g = self.shadow_bgra[off + 1] as u32;
                let r = self.shadow_bgra[off + 2] as u32;
                luma.push(((77 * r + 150 * g + 29 * b) >> 8) as u8);
            }
        }
        luma
    }
}

/// Drop all cached DXGI staging textures and full-screen CPU shadow buffers immediately
/// (e.g. under low physical RAM pressure or GDI fallback) to free 8-33 MiB per monitor.
pub fn release_all_duplicators() {
    if let Some(cell) = DXGI_MANAGER.get() {
        if let Ok(mut mgr) = cell.lock() {
            mgr.outputs.clear();
            mgr.watches.clear();
        }
    }
}

fn evict_idle_duplicators_locked(mgr: &mut DxgiManager, active_key: Option<[i32; 4]>) {
    let max_idle = if crate::win_system::is_low_memory_pressure() {
        Duration::from_secs(10)
    } else {
        Duration::from_secs(45)
    };
    mgr.outputs.retain(|k, dup| {
        active_key.is_some_and(|ak| ak == *k) || dup.last_used.elapsed() < max_idle
    });
}

fn ensure_synced_and_run<T>(
    rect: [i32; 4],
    wait_after_hud_toggle: bool,
    f: impl FnOnce(&OutputDuplicator) -> T,
) -> Option<T> {
    if !dxgi_enabled() {
        return None;
    }
    let mgr_cell = DXGI_MANAGER.get_or_init(|| Mutex::new(DxgiManager::new()));
    let mut mgr = mgr_cell.lock().ok()?;

    for attempt in 0..2 {
        let key = mgr.ensure_duplicator_for_rect(rect)?;
        evict_idle_duplicators_locked(&mut mgr, Some(key));
        let access_lost = {
            let dup = mgr.outputs.get_mut(&key)?;
            dup.last_used = Instant::now();
            let initial_timeout = if !dup.shadow_valid {
                80
            } else if wait_after_hud_toggle {
                25
            } else {
                0
            };
            let mut lost = false;
            match dup.pump_frame(initial_timeout) {
                PumpOutcome::AccessLost => lost = true,
                PumpOutcome::Updated { .. } | PumpOutcome::CursorOnly => {
                    if let PumpOutcome::AccessLost = dup.pump_frame(0) {
                        lost = true;
                    }
                }
                PumpOutcome::Timeout => {}
            }
            lost
        };
        if access_lost {
            mgr.outputs.remove(&key);
            if attempt == 0 {
                continue;
            }
            return None;
        }
        let dup = mgr.outputs.get(&key)?;
        if !dup.shadow_valid {
            return None;
        }
        return Some(f(dup));
    }
    None
}

/// Capture `(sx, sy, sw, sh)` scaled to `(dst_w, dst_h)` in BGRA via DXGI Desktop Duplication.
/// Returns `None` when DXGI is unavailable/unsupported so the caller falls back cleanly to GDI.
#[allow(clippy::too_many_arguments)]
pub fn capture_region_bgra_scaled(
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    dst_w: i32,
    dst_h: i32,
    wait_after_hud_toggle: bool,
) -> Option<Vec<u8>> {
    if sw <= 0 || sh <= 0 || dst_w <= 0 || dst_h <= 0 {
        return None;
    }
    let rect = [sx, sy, sx + sw, sy + sh];
    ensure_synced_and_run(rect, wait_after_hud_toggle, |dup| {
        dup.crop_bgra_scaled(sx, sy, sw, sh, dst_w, dst_h)
    })
}

/// Sample a downscaled `(gw, gh)` BT.601 grayscale grid via DXGI Desktop Duplication.
#[allow(clippy::too_many_arguments)]
pub fn sample_region_luma(
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    gw: i32,
    gh: i32,
    wait_after_hud_toggle: bool,
) -> Option<Vec<u8>> {
    if sw <= 0 || sh <= 0 || gw <= 0 || gh <= 0 {
        return None;
    }
    let rect = [sx, sy, sx + sw, sy + sh];
    ensure_synced_and_run(rect, wait_after_hud_toggle, |dup| {
        dup.crop_luma(sx, sy, sw, sh, gw, gh)
    })
}

fn resolve_target_rect(target: Option<&WindowInfo>) -> Option<[i32; 4]> {
    if let Some(w) = target {
        if let Some(hwnd) = id_to_hwnd(&w.id) {
            if let Some(r) = clamped_window_rect(hwnd) {
                return Some(r);
            }
        }
        if let Some(bs) = w.bounds.as_deref() {
            let nums: Vec<i32> = bs
                .split(',')
                .filter_map(|p| p.trim().parse::<i32>().ok())
                .collect();
            if nums.len() == 4 && nums[2] > nums[0] && nums[3] > nums[1] {
                return Some([nums[0], nums[1], nums[2], nums[3]]);
            }
        }
    }
    None
}

/// Arm DXGI frame watch BEFORE injecting input: ensures duplicator is initialized and drains
/// any stale pre-action desktop frame so `wait_for_visual_settle_sync` catches even 3 ms paints.
pub fn begin_visual_watch_sync(target: Option<&WindowInfo>) -> Option<u64> {
    if !event_settle_enabled() || !dxgi_enabled() {
        return None;
    }
    let target_rect = resolve_target_rect(target)?;
    let mgr_cell = DXGI_MANAGER.get_or_init(|| Mutex::new(DxgiManager::new()));
    let mut mgr = mgr_cell.lock().ok()?;
    let key = mgr.ensure_duplicator_for_rect(target_rect)?;
    let access_lost = {
        let dup = mgr.outputs.get_mut(&key)?;
        let mut lost = false;
        for _ in 0..3 {
            match dup.pump_frame(0) {
                PumpOutcome::Timeout => break,
                PumpOutcome::AccessLost => {
                    lost = true;
                    break;
                }
                PumpOutcome::Updated { .. } | PumpOutcome::CursorOnly => {}
            }
        }
        lost
    };
    if access_lost {
        mgr.outputs.remove(&key);
        return None;
    }
    let tok = NEXT_WATCH_TOKEN.fetch_add(1, Ordering::Relaxed);
    if mgr.watches.len() > 32 {
        mgr.watches.clear();
    }
    mgr.watches.insert(tok, (target_rect, Instant::now()));
    Some(tok)
}

/// Wait for `target` to finish painting using `IDXGIOutputDuplication::AcquireNextFrame` and
/// per-rectangle `GetFrameDirtyRects` filtering (`area >= 64 px²` and HUD exclusion applied
/// BEFORE union so blinking text carets and HUD pills never corrupt settle detection).
pub fn wait_for_visual_settle_sync(
    target: Option<&WindowInfo>,
    watch_token: u64,
    quiet_ms: u64,
    max_wait_ms: u64,
    no_change_timeout_ms: u64,
) -> Option<VisualSettleOutcome> {
    if !event_settle_enabled() || !dxgi_enabled() {
        return None;
    }
    let mgr_cell = DXGI_MANAGER.get_or_init(|| Mutex::new(DxgiManager::new()));
    let mut mgr = mgr_cell.lock().ok()?;
    let (target_rect, _armed_at) = mgr
        .watches
        .remove(&watch_token)
        .or_else(|| resolve_target_rect(target).map(|r| (r, Instant::now())))?;
    let key = mgr.ensure_duplicator_for_rect(target_rect)?;

    // Anchor settle deadlines to `wait_start` (immediately AFTER input completes),
    // not pre-input `begin_visual_watch`: multi-step input (`click` ~95 ms, `drag`
    // ~250 ms) must never starve the post-input paint-detection window.
    let wait_start = Instant::now();
    let max_deadline = wait_start + Duration::from_millis(max_wait_ms.max(quiet_ms));
    let no_change_deadline = wait_start + Duration::from_millis(no_change_timeout_ms.max(1));
    let quiet_dur = Duration::from_millis(quiet_ms.max(1));
    let hud_exclude = current_hud_screen_rect();

    let mut first_change_at: Option<Instant> = None;
    let mut last_change_at: Option<Instant> = None;
    let mut change_events: u32 = 0;

    // Drain any frames already presented while the input action was executing.
    for _ in 0..4 {
        let outcome = {
            let dup = mgr.outputs.get_mut(&key)?;
            dup.pump_frame(0)
        };
        match outcome {
            PumpOutcome::AccessLost => {
                mgr.outputs.remove(&key);
                return None;
            }
            PumpOutcome::Timeout => break,
            PumpOutcome::CursorOnly => {}
            PumpOutcome::Updated { screen_rects } => {
                if filter_and_union_dirty_rects(
                    &screen_rects,
                    target_rect,
                    hud_exclude,
                    EVENT_SETTLE_MIN_DIRTY_AREA,
                )
                .is_some()
                {
                    let now = Instant::now();
                    if first_change_at.is_none() {
                        first_change_at = Some(now);
                    }
                    last_change_at = Some(now);
                    change_events = change_events.saturating_add(1);
                }
            }
        }
    }

    loop {
        let now = Instant::now();
        let next_deadline = match (first_change_at, last_change_at) {
            (Some(t_first), Some(t_last)) => {
                if now >= max_deadline {
                    let out = VisualSettleOutcome::Capped {
                        first_change_ms: t_first.saturating_duration_since(wait_start).as_millis() as u64,
                        elapsed_ms: now.saturating_duration_since(wait_start).as_millis() as u64,
                        change_events,
                    };
                    tracing::debug!(target: "kv_win::dxgi", outcome = ?out, "DXGI visual settle");
                    return Some(out);
                }
                let quiet_done = t_last + quiet_dur;
                if now >= quiet_done {
                    let out = VisualSettleOutcome::Settled {
                        first_change_ms: t_first.saturating_duration_since(wait_start).as_millis() as u64,
                        settled_ms: now.saturating_duration_since(wait_start).as_millis() as u64,
                        change_events,
                    };
                    tracing::debug!(target: "kv_win::dxgi", outcome = ?out, "DXGI visual settle");
                    return Some(out);
                }
                quiet_done.min(max_deadline)
            }
            _ => {
                if now >= no_change_deadline {
                    let out = VisualSettleOutcome::NoChange {
                        elapsed_ms: now.saturating_duration_since(wait_start).as_millis() as u64,
                    };
                    tracing::debug!(target: "kv_win::dxgi", outcome = ?out, "DXGI visual settle");
                    return Some(out);
                }
                no_change_deadline
            }
        };

        let rem_ms = next_deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, 50) as u32;

        let outcome = {
            let dup = mgr.outputs.get_mut(&key)?;
            dup.pump_frame(rem_ms)
        };
        match outcome {
            PumpOutcome::AccessLost => {
                mgr.outputs.remove(&key);
                return None;
            }
            PumpOutcome::Timeout | PumpOutcome::CursorOnly => {}
            PumpOutcome::Updated { screen_rects } => {
                if filter_and_union_dirty_rects(
                    &screen_rects,
                    target_rect,
                    hud_exclude,
                    EVENT_SETTLE_MIN_DIRTY_AREA,
                )
                .is_some()
                {
                    let hit_at = Instant::now();
                    if first_change_at.is_none() {
                        first_change_at = Some(hit_at);
                    }
                    last_change_at = Some(hit_at);
                    change_events = change_events.saturating_add(1);
                }
            }
        }
    }
}
