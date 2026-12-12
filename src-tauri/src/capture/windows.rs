//! Windows screen capture via GDI `BitBlt` + `CreateDIBSection`, display
//! enumeration with Per-Monitor V2 DPI scaling, and DWM visual window bounds.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetDC, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CAPTUREBLT, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFOEXW, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, GWL_EXSTYLE, MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
};

use super::{swizzle_rows, Frame, IRect};
use crate::clog;
use crate::geo::{MonitorInfo, Rect, WinRect};
use crate::mem::PixelBuf;

/// Platform image on Windows: zero-copy `Arc<PixelBuf>` RGBA8 buffer.
#[derive(Clone)]
pub struct PlatformImage {
    pub rgba: Arc<PixelBuf>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub struct SendImage(#[allow(dead_code)] PlatformImage);

impl SendImage {
    pub fn new(image: PlatformImage) -> Self {
        Self(image)
    }

    #[allow(dead_code)]
    pub fn get(&self) -> PlatformImage {
        self.0.clone()
    }
}

pub(super) fn crop_platform_image(frame: &Frame, r: &IRect) -> Option<PlatformImage> {
    if r.w <= 0 || r.h <= 0 {
        return None;
    }
    let cropped = frame.crop_rgba(r);
    rgba_buf_to_image(Arc::new(cropped), r.w as u32, r.h as u32)
}

pub fn rgba_buf_to_image(rgba: Arc<PixelBuf>, width: u32, height: u32) -> Option<PlatformImage> {
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if expected == 0 || rgba.len() < expected {
        return None;
    }
    Some(PlatformImage { rgba, width, height })
}

pub fn rgba_buf_to_image_alpha(rgba: Arc<PixelBuf>, width: u32, height: u32) -> Option<PlatformImage> {
    rgba_buf_to_image(rgba, width, height)
}

pub fn rgba_to_image(rgba: &[u8], width: u32, height: u32) -> Option<PlatformImage> {
    rgba_buf_to_image(Arc::new(PixelBuf::from_slice(rgba)), width, height)
}

/// Windows does not gate screen capture behind a macOS-style TCC permission.
pub fn screen_capture_allowed() -> bool {
    true
}

#[allow(dead_code)]
pub fn request_screen_capture_access() {}

pub fn invalidate_capture_cache() {
    let mut cache = crate::util::lock(&MONITOR_CACHE);
    cache.clear();
}

// ------------------------------------------------------ display geometry

#[derive(Clone, Debug)]
pub(crate) struct PhysMonitor {
    pub id: u32,
    pub phys_x: i32,
    pub phys_y: i32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub scale: f64,
    pub rect: Rect,
    pub is_main: bool,
}

impl PhysMonitor {
    pub fn info(&self) -> MonitorInfo {
        MonitorInfo {
            id: self.id,
            rect: self.rect,
            scale: self.scale,
            pixel_width: self.phys_w.max(1) as u32,
            pixel_height: self.phys_h.max(1) as u32,
            is_main: self.is_main,
        }
    }

    pub fn contains_phys(&self, px: i32, py: i32) -> bool {
        px >= self.phys_x
            && py >= self.phys_y
            && px < self.phys_x + self.phys_w
            && py < self.phys_y + self.phys_h
    }
}

static MONITOR_CACHE: Mutex<Vec<PhysMonitor>> = Mutex::new(Vec::new());

struct RawMonitor {
    id: u32,
    phys_x: i32,
    phys_y: i32,
    phys_w: i32,
    phys_h: i32,
    scale: f64,
    is_main: bool,
}

fn stable_monitor_id(name_utf16: &[u16], fallback_x: i32, fallback_y: i32) -> u32 {
    let len = name_utf16.iter().position(|&c| c == 0).unwrap_or(name_utf16.len());
    let mut hasher = DefaultHasher::new();
    if len > 0 {
        name_utf16[..len].hash(&mut hasher);
    } else {
        fallback_x.hash(&mut hasher);
        fallback_y.hash(&mut hasher);
    }
    let h = hasher.finish() as u32;
    if h == 0 { 1 } else { h }
}

unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<RawMonitor>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _) }.as_bool() {
        let rc = info.monitorInfo.rcMonitor;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let scale = if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x >= 48
        {
            dpi_x as f64 / 96.0
        } else {
            1.0
        };
        let is_main = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
        let id = stable_monitor_id(&info.szDevice, rc.left, rc.top);
        list.push(RawMonitor {
            id,
            phys_x: rc.left,
            phys_y: rc.top,
            phys_w: w,
            phys_h: h,
            scale,
            is_main,
        });
    }
    BOOL(1)
}

fn enumerate_phys_monitors() -> Vec<PhysMonitor> {
    let mut raw: Vec<RawMonitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_proc),
            LPARAM(&mut raw as *mut Vec<RawMonitor> as isize),
        );
    }
    if raw.is_empty() {
        return Vec::new();
    }
    // Primary monitor first, then left-to-right / top-to-bottom.
    raw.sort_by(|a, b| {
        b.is_main
            .cmp(&a.is_main)
            .then(a.phys_x.cmp(&b.phys_x))
            .then(a.phys_y.cmp(&b.phys_y))
    });
    // Ensure unique IDs even if two virtual monitors share a device name.
    let mut used_ids: Vec<u32> = Vec::with_capacity(raw.len());
    for m in &mut raw {
        while used_ids.contains(&m.id) || m.id == 0 {
            m.id = m.id.wrapping_add(1).max(1);
        }
        used_ids.push(m.id);
    }

    let first_scale = raw[0].scale;
    let uniform_scale = raw.iter().all(|m| (m.scale - first_scale).abs() < 0.01);

    let mut out: Vec<PhysMonitor> = Vec::with_capacity(raw.len());
    if uniform_scale {
        for m in raw {
            let rect = Rect::new(
                m.phys_x as f64 / m.scale,
                m.phys_y as f64 / m.scale,
                m.phys_w as f64 / m.scale,
                m.phys_h as f64 / m.scale,
            );
            out.push(PhysMonitor {
                id: m.id,
                phys_x: m.phys_x,
                phys_y: m.phys_y,
                phys_w: m.phys_w,
                phys_h: m.phys_h,
                scale: m.scale,
                rect,
                is_main: m.is_main,
            });
        }
    } else {
        // Mixed-DPI layout: place primary monitor at (0, 0), then snap each
        // touching neighbour along shared physical edges so cross-monitor
        // logical selections remain seamless without gaps or overlaps.
        let mut remaining: Vec<RawMonitor> = raw;
        let first = remaining.remove(0);
        out.push(PhysMonitor {
            id: first.id,
            phys_x: first.phys_x,
            phys_y: first.phys_y,
            phys_w: first.phys_w,
            phys_h: first.phys_h,
            scale: first.scale,
            rect: Rect::new(0.0, 0.0, first.phys_w as f64 / first.scale, first.phys_h as f64 / first.scale),
            is_main: first.is_main,
        });
        while !remaining.is_empty() {
            let mut placed_idx = None;
            let mut placed_rect = Rect::default();
            'outer: for (idx, cand) in remaining.iter().enumerate() {
                let lw = cand.phys_w as f64 / cand.scale;
                let lh = cand.phys_h as f64 / cand.scale;
                for anchor in &out {
                    let a_right = anchor.phys_x + anchor.phys_w;
                    let a_bottom = anchor.phys_y + anchor.phys_h;
                    let c_right = cand.phys_x + cand.phys_w;
                    let c_bottom = cand.phys_y + cand.phys_h;
                    // Touching on anchor's right edge
                    if (cand.phys_x - a_right).abs() <= 2 {
                        let y = anchor.rect.y + (cand.phys_y - anchor.phys_y) as f64 / anchor.scale;
                        placed_idx = Some(idx);
                        placed_rect = Rect::new(anchor.rect.right(), y, lw, lh);
                        break 'outer;
                    }
                    // Touching on anchor's left edge
                    if (c_right - anchor.phys_x).abs() <= 2 {
                        let y = anchor.rect.y + (cand.phys_y - anchor.phys_y) as f64 / anchor.scale;
                        placed_idx = Some(idx);
                        placed_rect = Rect::new(anchor.rect.x - lw, y, lw, lh);
                        break 'outer;
                    }
                    // Touching on anchor's bottom edge
                    if (cand.phys_y - a_bottom).abs() <= 2 {
                        let x = anchor.rect.x + (cand.phys_x - anchor.phys_x) as f64 / anchor.scale;
                        placed_idx = Some(idx);
                        placed_rect = Rect::new(x, anchor.rect.bottom(), lw, lh);
                        break 'outer;
                    }
                    // Touching on anchor's top edge
                    if (c_bottom - anchor.phys_y).abs() <= 2 {
                        let x = anchor.rect.x + (cand.phys_x - anchor.phys_x) as f64 / anchor.scale;
                        placed_idx = Some(idx);
                        placed_rect = Rect::new(x, anchor.rect.y - lh, lw, lh);
                        break 'outer;
                    }
                }
            }
            let (idx, rect) = match placed_idx {
                Some(i) => (i, placed_rect),
                None => {
                    let c = &remaining[0];
                    (
                        0,
                        Rect::new(
                            c.phys_x as f64 / first_scale,
                            c.phys_y as f64 / first_scale,
                            c.phys_w as f64 / c.scale,
                            c.phys_h as f64 / c.scale,
                        ),
                    )
                }
            };
            let m = remaining.remove(idx);
            out.push(PhysMonitor {
                id: m.id,
                phys_x: m.phys_x,
                phys_y: m.phys_y,
                phys_w: m.phys_w,
                phys_h: m.phys_h,
                scale: m.scale,
                rect,
                is_main: m.is_main,
            });
        }
    }

    *crate::util::lock(&MONITOR_CACHE) = out.clone();
    out
}

pub(crate) fn cached_phys_monitors() -> Vec<PhysMonitor> {
    let cached = crate::util::lock(&MONITOR_CACHE).clone();
    if cached.is_empty() {
        enumerate_phys_monitors()
    } else {
        cached
    }
}

pub fn active_displays() -> Vec<MonitorInfo> {
    enumerate_phys_monitors().into_iter().map(|m| m.info()).collect()
}

pub(crate) fn monitor_phys_rect(monitor_id: u32) -> Option<(i32, i32, i32, i32, f64)> {
    let list = cached_phys_monitors();
    list.into_iter()
        .find(|m| m.id == monitor_id)
        .map(|m| (m.phys_x, m.phys_y, m.phys_w, m.phys_h, m.scale))
}

/// Convert a global logical `Rect` into Windows physical virtual-screen pixels
/// `(x, y, w, h, scale)` anchored to the monitor containing its center.
pub(crate) fn logical_rect_to_phys(rect: &Rect) -> (i32, i32, i32, i32, f64) {
    let list = cached_phys_monitors();
    let (cx, cy) = rect.center();
    let mon = list
        .iter()
        .find(|m| m.rect.contains(cx, cy))
        .or_else(|| list.iter().find(|m| m.rect.intersection(rect).is_some()))
        .or_else(|| list.first());
    if let Some(m) = mon {
        let px = m.phys_x + ((rect.x - m.rect.x) * m.scale).round() as i32;
        let py = m.phys_y + ((rect.y - m.rect.y) * m.scale).round() as i32;
        let pw = (rect.w * m.scale).round().max(1.0) as i32;
        let ph = (rect.h * m.scale).round().max(1.0) as i32;
        (px, py, pw, ph, m.scale)
    } else {
        (
            rect.x.round() as i32,
            rect.y.round() as i32,
            rect.w.round().max(1.0) as i32,
            rect.h.round().max(1.0) as i32,
            1.0,
        )
    }
}

/// Inverse of `logical_rect_to_phys`: map a Windows physical rect back to our
/// global logical coordinate space.
pub(crate) fn phys_rect_to_logical(x: i32, y: i32, w: i32, h: i32) -> Rect {
    let list = cached_phys_monitors();
    let (cx, cy) = (x + w / 2, y + h / 2);
    let mon = list
        .iter()
        .find(|m| m.contains_phys(cx, cy))
        .or_else(|| list.first());
    if let Some(m) = mon {
        Rect::new(
            m.rect.x + (x - m.phys_x) as f64 / m.scale,
            m.rect.y + (y - m.phys_y) as f64 / m.scale,
            w as f64 / m.scale,
            h as f64 / m.scale,
        )
    } else {
        Rect::new(x as f64, y as f64, w as f64, h as f64)
    }
}

/// Convert a Windows physical cursor point (`GetCursorPos`) into global logical
/// coordinates.
pub(crate) fn phys_point_to_logical(px: i32, py: i32) -> (f64, f64) {
    let list = cached_phys_monitors();
    let mon = list
        .iter()
        .find(|m| m.contains_phys(px, py))
        .or_else(|| list.first());
    if let Some(m) = mon {
        (
            m.rect.x + (px - m.phys_x) as f64 / m.scale,
            m.rect.y + (py - m.phys_y) as f64 / m.scale,
        )
    } else {
        (px as f64, py as f64)
    }
}

// ------------------------------------------------------ GDI BitBlt capture

fn bitblt_region(phys_x: i32, phys_y: i32, w: i32, h: i32) -> Result<(usize, usize, PixelBuf), String> {
    if w <= 0 || h <= 0 {
        return Err(format!("无效的截屏区域：{w}x{h}"));
    }
    let (wu, hu) = (w as usize, h as usize);
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err("无法获取屏幕设备上下文 (GetDC)".to_string());
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return Err("无法创建内存设备上下文 (CreateCompatibleDC)".to_string());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let hbmp = match hbmp {
            Ok(b) if !b.is_invalid() && !bits.is_null() => b,
            _ => {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                return Err("无法分配截屏位图 (CreateDIBSection)".to_string());
            }
        };

        let old = SelectObject(mem_dc, hbmp.into());
        // `SRCCOPY | CAPTUREBLT` captures layered/pinned windows too, while
        // automatically excluding any window marked with `WDA_EXCLUDEFROMCAPTURE`.
        let blt_ok = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), phys_x, phys_y, SRCCOPY | CAPTUREBLT);

        let result = if blt_ok.is_ok() {
            let byte_len = wu * hu * 4;
            let src = std::slice::from_raw_parts(bits.cast::<u8>(), byte_len);
            let mut rgba = PixelBuf::zeroed(byte_len);
            swizzle_rows::<2, 1, 0>(src, &mut rgba, wu, hu, wu * 4);
            Ok((wu, hu, rgba))
        } else {
            Err("截屏 BitBlt 失败".to_string())
        };

        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        result
    }
}

// ------------------------------------------------------ DWM window enumeration

struct PhysWin {
    id: u32,
    pid: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

struct EnumCtx {
    own_pid: u32,
    out: Vec<PhysWin>,
}

const SKIP_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "ApplicationFrameInputSinkWindow",
    "EdgeUiInputTopWndClass",
];

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == ctx.own_pid {
            return BOOL(1);
        }
        // Skip UWP suspended / off-desktop cloaked windows.
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return BOOL(1);
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }

        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, &mut class_buf) as usize;
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len]);
            if SKIP_CLASSES.iter().any(|&c| c == class_name) {
                return BOOL(1);
            }
        }

        let mut rc = RECT::default();
        let got_dwm = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rc as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        if !got_dwm && GetWindowRect(hwnd, &mut rc).is_err() {
            return BOOL(1);
        }
        if rc.right - rc.left < 8 || rc.bottom - rc.top < 8 {
            return BOOL(1);
        }
        ctx.out.push(PhysWin {
            id: (hwnd.0 as usize & 0xFFFF_FFFF) as u32,
            pid: pid as i32,
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        });
    }
    BOOL(1)
}

fn phys_window_list(own_pid: i32) -> Vec<PhysWin> {
    let mut ctx = EnumCtx {
        own_pid: own_pid.max(0) as u32,
        out: Vec::with_capacity(64),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_window_proc), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    ctx.out
}

pub fn capture_all(monitors: &[MonitorInfo], own_pid: i32, _exclude_ids: &[u32]) -> Result<Vec<Frame>, String> {
    let t0 = crate::util::now_ms();
    let phys_list = enumerate_phys_monitors();
    let windows = phys_window_list(own_pid);

    let mut frames = Vec::with_capacity(monitors.len());
    for m in monitors {
        let Some(pm) = phys_list.iter().find(|p| p.id == m.id) else {
            clog!("display {} not found in current monitor list, skipping", m.id);
            continue;
        };
        let t = crate::util::now_ms();
        let (width, height, rgba) = bitblt_region(pm.phys_x, pm.phys_y, pm.phys_w, pm.phys_h)?;
        clog!("display {} captured in {} ms ({}x{})", m.id, crate::util::now_ms() - t, width, height);

        let m_right = pm.phys_x + pm.phys_w;
        let m_bottom = pm.phys_y + pm.phys_h;
        let local_windows: Vec<WinRect> = windows
            .iter()
            .filter_map(|w| {
                let x0 = w.left.max(pm.phys_x);
                let y0 = w.top.max(pm.phys_y);
                let x1 = w.right.min(m_right);
                let y1 = w.bottom.min(m_bottom);
                if x1 <= x0 || y1 <= y0 {
                    return None;
                }
                Some(WinRect {
                    id: w.id,
                    layer: 0,
                    pid: w.pid,
                    rect: Rect::new(
                        (x0 - pm.phys_x) as f64 / pm.scale,
                        (y0 - pm.phys_y) as f64 / pm.scale,
                        (x1 - x0) as f64 / pm.scale,
                        (y1 - y0) as f64 / pm.scale,
                    ),
                })
            })
            .collect();

        let rgba_arc = Arc::new(rgba);
        let image = SendImage::new(PlatformImage {
            rgba: rgba_arc.clone(),
            width: width as u32,
            height: height as u32,
        });
        frames.push(Frame {
            monitor: pm.info(),
            width,
            height,
            rgba: rgba_arc,
            windows: local_windows,
            image,
        });
    }
    clog!("captured {} display(s) in {} ms", frames.len(), crate::util::now_ms() - t0);
    Ok(frames)
}

/// Repeated region capturer for manual-scroll long screenshots.
pub struct RegionCapturer {
    phys_x: i32,
    phys_y: i32,
    w: i32,
    h: i32,
}

impl RegionCapturer {
    fn build(monitor: &MonitorInfo, region: &IRect) -> Result<Self, String> {
        let (mx, my, _, _, _) = monitor_phys_rect(monitor.id)
            .ok_or_else(|| format!("显示器 {} 不可截取", monitor.id))?;
        Ok(Self {
            phys_x: mx + region.x,
            phys_y: my + region.y,
            w: region.w.max(1),
            h: region.h.max(1),
        })
    }

    pub fn new_region(monitor: &MonitorInfo, region: &IRect, _exclude: &[u32]) -> Result<Self, String> {
        Self::build(monitor, region)
    }

    pub fn new_full(monitor: &MonitorInfo, region: &IRect, _exclude: &[u32]) -> Result<Self, String> {
        Self::build(monitor, region)
    }

    pub fn capture(&self) -> Result<(usize, usize, PixelBuf), String> {
        bitblt_region(self.phys_x, self.phys_y, self.w, self.h)
    }
}
