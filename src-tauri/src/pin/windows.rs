//! Windows pure native Win32 floating pinned-image windows ("贴图 / 盯图").
//!
//! Zero WebView2 overhead per pin: each pin is a borderless `WS_POPUP` layered
//! window rendering its cached 32-bit BGRA `HBITMAP` + native hover border,
//! floating pill action bar, resize chevron grip, transient HUD toast, and
//! native Win32 context menu. Closing a pin destroys its `HWND`/`HBITMAP` and
//! releases its `VirtualAlloc` pixel pages immediately.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Once};

use tauri::{AppHandle, Manager};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMNCRP_ENABLED,
    DWMWA_NCRENDERING_POLICY,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, GdiFlush, InvalidateRect, LineTo, MoveToEx, SelectObject,
    SetBkMode, SetStretchBltMode, SetTextColor, StretchBlt, UpdateWindow, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_MEDIUM,
    HALFTONE, HBITMAP, HBRUSH, HDC, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::Ime::{ImmAssociateContext, HIMC};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_CONTROL, VK_ESCAPE, VK_MENU, VK_OEM_4, VK_OEM_6, VK_OEM_MINUS, VK_OEM_PLUS, VK_SHIFT,
    VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, GetClientRect, GetCursorPos, GetWindowLongPtrW, GetWindowRect,
    IsWindow, IsWindowVisible, LoadCursorW, RegisterClassW, SendMessageW, SetCursor,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TrackPopupMenuEx, ASFW_ANY, CS_DBLCLKS, GWLP_USERDATA, GWL_EXSTYLE, HTCAPTION, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, IDC_SIZENWSE, LWA_ALPHA, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCDESTROY, WM_NCLBUTTONDOWN, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::{
    clamp_opacity, clamp_zoom, copy_pin, fit_initial_rect, folded_size, info, logical_base_size,
    ocr_pin, save_pin, with_store, zoom_frame_around, PinData, PinInfo, ACT_CLOSE, ACT_CLOSE_ALL,
    ACT_COPY, ACT_FLIP_H, ACT_FOLD, ACT_OCR, ACT_OPACITY_BASE, ACT_PASSTHROUGH, ACT_ROTATE,
    ACT_SAVE, ACT_SHADOW, ACT_TRANSLATE, ACT_ZOOM_BASE, BAR_BTN, BAR_GAP, BAR_MARGIN, BAR_PAD,
    MIN_SHORT_EDGE, NEXT_PIN, RESIZE_HIT,
};
use crate::capture;
use crate::clipboard;
use crate::clog;
use crate::geo::Rect;
use crate::mem::PixelBuf;
use crate::overlay;
use crate::tray;
use crate::AppState;

static PIN_CLASS_ONCE: Once = Once::new();

thread_local! {
    static PIN_WINDOWS: RefCell<HashMap<String, HWND>> = RefCell::new(HashMap::new());
}

#[derive(Clone, Copy)]
enum BarIcon {
    Copy,
    Save,
    Ocr,
    Rotate,
    Fold,
    Unfold,
    Close,
}

struct BarButton {
    rect: RECT,
    icon: BarIcon,
    tag: isize,
}

struct WinPinState {
    label: String,
    app: AppHandle,
    bitmap: HBITMAP,
    bmp_w: i32,
    bmp_h: i32,
    hovered: bool,
    folded: bool,
    shadow: bool,
    opacity: f64,
    click_through: bool,
    tracking_mouse: bool,
    hovered_btn: Option<usize>,
    bar_rect: RECT,
    bar_buttons: Vec<BarButton>,
    hud_text: Option<String>,
    hud_seq: u64,
    busy_text: Option<String>,
    move_start: Option<POINT>,
    /// `(start_cursor_x, start_cursor_y, start_logical_w, start_logical_h, scale)`
    resize_drag: Option<(i32, i32, f64, f64, f64)>,
}

impl WinPinState {
    fn clear_bitmap(&mut self) {
        if !self.bitmap.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.bitmap.into());
            }
            self.bitmap = HBITMAP::default();
            self.bmp_w = 0;
            self.bmp_h = 0;
        }
    }

    fn rebuild_bar(&mut self, cw: i32, ch: i32, scale: f64) {
        self.bar_buttons.clear();
        let logical_w = cw as f64 / scale.max(1.0);
        let specs: &[(BarIcon, isize)] = if self.folded {
            &[(BarIcon::Unfold, ACT_FOLD), (BarIcon::Close, ACT_CLOSE)]
        } else if logical_w >= 180.0 {
            &[
                (BarIcon::Copy, ACT_COPY),
                (BarIcon::Save, ACT_SAVE),
                (BarIcon::Ocr, ACT_OCR),
                (BarIcon::Rotate, ACT_ROTATE),
                (BarIcon::Fold, ACT_FOLD),
                (BarIcon::Close, ACT_CLOSE),
            ]
        } else if logical_w >= 110.0 {
            &[
                (BarIcon::Copy, ACT_COPY),
                (BarIcon::Fold, ACT_FOLD),
                (BarIcon::Close, ACT_CLOSE),
            ]
        } else {
            &[(BarIcon::Copy, ACT_COPY), (BarIcon::Close, ACT_CLOSE)]
        };

        let btn = (BAR_BTN * scale).round() as i32;
        let gap = (BAR_GAP * scale).round() as i32;
        let pad = (BAR_PAD * scale).round() as i32;
        let margin = (BAR_MARGIN * scale).round() as i32;
        let n = specs.len() as i32;
        let bar_w = pad * 2 + n * btn + (n - 1).max(0) * gap;
        let bar_h = btn + pad * 2;
        let bx = (cw - bar_w - margin).max(2);
        let by = margin.min((ch - bar_h - 2).max(2));
        self.bar_rect = RECT { left: bx, top: by, right: bx + bar_w, bottom: by + bar_h };

        for (i, &(icon, tag)) in specs.iter().enumerate() {
            let x = bx + pad + i as i32 * (btn + gap);
            let y = by + pad;
            self.bar_buttons.push(BarButton {
                rect: RECT { left: x, top: y, right: x + btn, bottom: y + btn },
                icon,
                tag,
            });
        }
        if let Some(idx) = self.hovered_btn {
            if idx >= self.bar_buttons.len() {
                self.hovered_btn = None;
            }
        }
    }

    fn hit_bar_button(&self, x: i32, y: i32) -> Option<usize> {
        if !self.hovered {
            return None;
        }
        self.bar_buttons.iter().position(|b| {
            x >= b.rect.left && x < b.rect.right && y >= b.rect.top && y < b.rect.bottom
        })
    }

    fn in_resize_corner(&self, cw: i32, ch: i32, scale: f64, x: i32, y: i32) -> bool {
        if self.folded {
            return false;
        }
        let lw = cw as f64 / scale.max(1.0);
        let lh = ch as f64 / scale.max(1.0);
        if lw < 64.0 || lh < 48.0 {
            return false;
        }
        let hit = (RESIZE_HIT * scale).round() as i32;
        x >= cw - hit && y >= ch - hit
    }
}

impl Drop for WinPinState {
    fn drop(&mut self) {
        self.clear_bitmap();
    }
}

fn window_scale(hwnd: HWND) -> f64 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 48 { dpi as f64 / 96.0 } else { 1.0 }
}

fn register_pin_class() {
    PIN_CLASS_ONCE.call_once(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(pin_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: w!("CutingPinWnd"),
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
}

/// Build a 32-bit top-down BGRA DIBSection from RGBA8 pixels, compositing any
/// partial transparency onto a subtle checkerboard so transparent PNG pins stay
/// readable on every desktop wallpaper.
fn create_pin_bitmap(rgba: &[u8], w: u32, h: u32) -> Option<HBITMAP> {
    let (wu, hu) = (w as usize, h as usize);
    let len = wu.checked_mul(hu)?.checked_mul(4)?;
    if len == 0 || rgba.len() < len {
        return None;
    }
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if hbmp.is_invalid() || bits.is_null() {
            return None;
        }
        let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), len);
        for y in 0..hu {
            let row_off = y * wu * 4;
            for x in 0..wu {
                let i = row_off + x * 4;
                let a = rgba[i + 3] as u32;
                if a == 255 {
                    dst[i] = rgba[i + 2];
                    dst[i + 1] = rgba[i + 1];
                    dst[i + 2] = rgba[i];
                    dst[i + 3] = 255;
                } else {
                    let bg = if ((x / 8) + (y / 8)) % 2 == 0 { 244u32 } else { 222u32 };
                    let blend = |c: u8| ((c as u32 * a + bg * (255 - a) + 127) / 255) as u8;
                    dst[i] = blend(rgba[i + 2]);
                    dst[i + 1] = blend(rgba[i + 1]);
                    dst[i + 2] = blend(rgba[i]);
                    dst[i + 3] = 255;
                }
            }
        }
        Some(hbmp)
    }
}

fn apply_shadow(hwnd: HWND, enabled: bool) {
    unsafe {
        let policy = if enabled { DWMNCRP_ENABLED } else { DWMNCRP_DISABLED };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &policy as *const _ as *const _,
            std::mem::size_of_val(&policy) as u32,
        );
        let margins = if enabled {
            MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 1 }
        } else {
            MARGINS::default()
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

fn apply_opacity(hwnd: HWND, opacity: f64) {
    let alpha = (opacity.clamp(0.15, 1.0) * 255.0).round() as u8;
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
    }
}

fn apply_click_through(hwnd: HWND, enabled: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let next = if enabled {
            ex | WS_EX_TRANSPARENT.0
        } else {
            ex & !WS_EX_TRANSPARENT.0
        };
        if next != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next as isize);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

// ------------------------------------------------------ offscreen software UI

/// Alpha-blend a filled rounded rectangle directly into a top-down 32-bit BGRA
/// pixel buffer (anti-aliased corners + optional 1 px subtle stroke).
fn blend_rounded_pill(
    buf: &mut [u8],
    bw: i32,
    bh: i32,
    rc: RECT,
    radius: f32,
    fill_rgba: [u8; 4],
    stroke_rgba: Option<[u8; 4]>,
) {
    let x0 = rc.left.max(0);
    let y0 = rc.top.max(0);
    let x1 = rc.right.min(bw);
    let y1 = rc.bottom.min(bh);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let w = (rc.right - rc.left) as f32;
    let h = (rc.bottom - rc.top) as f32;
    let r = radius.min(w * 0.5).min(h * 0.5).max(1.0);
    let cx = rc.left as f32 + w * 0.5;
    let cy = rc.top as f32 + h * 0.5;
    let hx = w * 0.5 - r;
    let hy = h * 0.5 - r;

    for y in y0..y1 {
        let py = (y as f32 + 0.5 - cy).abs() - hy;
        for x in x0..x1 {
            let px = (x as f32 + 0.5 - cx).abs() - hx;
            let qx = px.max(0.0);
            let qy = py.max(0.0);
            let dist = (qx * qx + qy * qy).sqrt() + px.max(py).min(0.0) - r;
            if dist >= 0.75 {
                continue;
            }
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            let idx = (y as usize * bw as usize + x as usize) * 4;

            let blend_px = |dst: &mut [u8], col: [u8; 4], alpha_f: f32| {
                let a = (col[3] as f32 * alpha_f).round().clamp(0.0, 255.0) as u32;
                if a == 0 {
                    return;
                }
                let inv = 255 - a;
                dst[0] = ((col[2] as u32 * a + dst[0] as u32 * inv + 127) / 255) as u8; // B
                dst[1] = ((col[1] as u32 * a + dst[1] as u32 * inv + 127) / 255) as u8; // G
                dst[2] = ((col[0] as u32 * a + dst[2] as u32 * inv + 127) / 255) as u8; // R
                dst[3] = 255;
            };

            blend_px(&mut buf[idx..idx + 4], fill_rgba, cov);
            if let Some(stroke) = stroke_rgba {
                if dist > -1.2 {
                    let s_cov = cov * (1.2 + dist).clamp(0.0, 1.0);
                    blend_px(&mut buf[idx..idx + 4], stroke, s_cov);
                }
            }
        }
    }
}

fn blend_border_rect(buf: &mut [u8], bw: i32, bh: i32, inset: i32, thickness: i32, rgba: [u8; 4]) {
    let a = rgba[3] as u32;
    if a == 0 || bw <= 0 || bh <= 0 {
        return;
    }
    let inv = 255 - a;
    let mut put = |x: i32, y: i32| {
        if x < 0 || y < 0 || x >= bw || y >= bh {
            return;
        }
        let idx = (y as usize * bw as usize + x as usize) * 4;
        buf[idx] = ((rgba[2] as u32 * a + buf[idx] as u32 * inv + 127) / 255) as u8;
        buf[idx + 1] = ((rgba[1] as u32 * a + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
        buf[idx + 2] = ((rgba[0] as u32 * a + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
        buf[idx + 3] = 255;
    };
    for t in 0..thickness {
        let l = inset + t;
        let r = bw - 1 - inset - t;
        let top = inset + t;
        let bot = bh - 1 - inset - t;
        if l > r || top > bot {
            break;
        }
        for x in l..=r {
            put(x, top);
            put(x, bot);
        }
        for y in (top + 1)..bot {
            put(l, y);
            put(r, y);
        }
    }
}

unsafe fn draw_bar_icon(hdc: HDC, rc: RECT, icon: BarIcon, scale: f64) {
    let cx = (rc.left + rc.right) / 2;
    let cy = (rc.top + rc.bottom) / 2;
    let r = (5.0 * scale).round().max(4.0) as i32;
    let pen_w = (1.5 * scale).round().max(1.0) as i32;
    let pen = unsafe { CreatePen(PS_SOLID, pen_w, COLORREF(0x00F0_F0F0)) };
    let old = unsafe { SelectObject(hdc, pen.into()) };

    let line = |x0: i32, y0: i32, x1: i32, y1: i32| unsafe {
        let _ = MoveToEx(hdc, x0, y0, None);
        let _ = LineTo(hdc, x1, y1);
    };
    let box_rect = |l: i32, t: i32, ri: i32, b: i32| {
        line(l, t, ri, t);
        line(ri, t, ri, b);
        line(ri, b, l, b);
        line(l, b, l, t);
    };

    match icon {
        BarIcon::Copy => {
            let d = (2.0 * scale).round().max(1.0) as i32;
            box_rect(cx - r + d, cy - r + d, cx + r, cy + r);
            line(cx - r, cy + r - d, cx - r, cy - r);
            line(cx - r, cy - r, cx + r - d, cy - r);
        }
        BarIcon::Save => {
            let a = (3.0 * scale).round().max(2.0) as i32;
            line(cx, cy - r, cx, cy + r - a);
            line(cx - a, cy + r - a * 2, cx, cy + r - a);
            line(cx + a, cy + r - a * 2, cx, cy + r - a);
            line(cx - r, cy + r - a, cx - r, cy + r);
            line(cx - r, cy + r, cx + r, cy + r);
            line(cx + r, cy + r, cx + r, cy + r - a);
        }
        BarIcon::Ocr => {
            let c = (3.0 * scale).round().max(2.0) as i32;
            // Corner brackets
            line(cx - r, cy - r + c, cx - r, cy - r);
            line(cx - r, cy - r, cx - r + c, cy - r);
            line(cx + r - c, cy - r, cx + r, cy - r);
            line(cx + r, cy - r, cx + r, cy - r + c);
            line(cx - r, cy + r - c, cx - r, cy + r);
            line(cx - r, cy + r, cx - r + c, cy + r);
            line(cx + r - c, cy + r, cx + r, cy + r);
            line(cx + r, cy + r, cx + r, cy + r - c);
            // Text lines
            let inner = (r - c).max(2);
            line(cx - inner, cy - (2.0 * scale).round() as i32, cx + inner, cy - (2.0 * scale).round() as i32);
            line(cx - inner, cy + (2.0 * scale).round() as i32, cx + inner - 1, cy + (2.0 * scale).round() as i32);
        }
        BarIcon::Rotate => {
            // Open clockwise square-ish arc + arrowhead
            line(cx + r, cy, cx + r, cy + r);
            line(cx + r, cy + r, cx - r, cy + r);
            line(cx - r, cy + r, cx - r, cy - r);
            line(cx - r, cy - r, cx + r, cy - r);
            let a = (3.0 * scale).round().max(2.0) as i32;
            line(cx + r - a, cy - r - a / 2, cx + r, cy - r);
            line(cx + r - a, cy - r + a, cx + r, cy - r);
        }
        BarIcon::Fold => {
            // Two inward-pointing arrows
            let a = (3.0 * scale).round().max(2.0) as i32;
            line(cx - r, cy - r, cx - 1, cy - 1);
            line(cx - 1 - a, cy - 1, cx - 1, cy - 1);
            line(cx - 1, cy - 1 - a, cx - 1, cy - 1);
            line(cx + r, cy + r, cx + 1, cy + 1);
            line(cx + 1 + a, cy + 1, cx + 1, cy + 1);
            line(cx + 1, cy + 1 + a, cx + 1, cy + 1);
        }
        BarIcon::Unfold => {
            // Two outward-pointing arrows
            let a = (3.0 * scale).round().max(2.0) as i32;
            line(cx - 1, cy - 1, cx - r, cy - r);
            line(cx - r, cy - r, cx - r + a, cy - r);
            line(cx - r, cy - r, cx - r, cy - r + a);
            line(cx + 1, cy + 1, cx + r, cy + r);
            line(cx + r, cy + r, cx + r - a, cy + r);
            line(cx + r, cy + r, cx + r, cy + r - a);
        }
        BarIcon::Close => {
            let d = (r - 1).max(3);
            line(cx - d, cy - d, cx + d, cy + d);
            line(cx + d, cy - d, cx - d, cy + d);
        }
    }

    unsafe {
        let _ = SelectObject(hdc, old);
        let _ = DeleteObject(pen.into());
    }
}

unsafe fn paint_pin(hwnd: HWND, hdc: HDC, st: &WinPinState) {
    let mut client = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        return;
    }
    let cw = (client.right - client.left).max(1);
    let ch = (client.bottom - client.top).max(1);
    let scale = window_scale(hwnd);

    let mem_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
    if mem_dc.is_invalid() {
        return;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: cw,
            biHeight: -ch,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let Ok(back_bmp) = (unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }) else {
        unsafe { let _ = DeleteDC(mem_dc); }
        return;
    };
    let old_back = unsafe { SelectObject(mem_dc, back_bmp.into()) };

    // 1. Pinned image scaled cleanly with HALFTONE.
    if !st.bitmap.is_invalid() && st.bmp_w > 0 && st.bmp_h > 0 {
        let src_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
        if !src_dc.is_invalid() {
            let old_src = unsafe { SelectObject(src_dc, st.bitmap.into()) };
            unsafe {
                SetStretchBltMode(mem_dc, HALFTONE);
                let _ = StretchBlt(mem_dc, 0, 0, cw, ch, Some(src_dc), 0, 0, st.bmp_w, st.bmp_h, SRCCOPY);
                let _ = SelectObject(src_dc, old_src);
                let _ = DeleteDC(src_dc);
            }
        }
    }
    // Flush queued GDI StretchBlt before writing directly to DIBSection pixels.
    unsafe { let _ = GdiFlush(); }

    let buf_len = (cw as usize) * (ch as usize) * 4;
    let buf = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), buf_len) };

    // 2. Crisp border matching macOS chrome.
    let border_w = (1.5 * scale).round().max(1.0) as i32;
    if st.folded {
        blend_border_rect(buf, cw, ch, 0, (2.0 * scale).round().max(2.0) as i32, [59, 130, 246, 255]);
    } else if st.hovered {
        blend_border_rect(buf, cw, ch, 0, border_w, [59, 130, 246, 255]);
    } else {
        blend_border_rect(buf, cw, ch, 0, 1, [0, 0, 0, 68]);
        blend_border_rect(buf, cw, ch, 1, 1, [255, 255, 255, 72]);
    }

    // 3. Bottom-right resize chevron grip on hover.
    let lw = cw as f64 / scale.max(1.0);
    let lh = ch as f64 / scale.max(1.0);
    if st.hovered && !st.folded && lw >= 64.0 && lh >= 48.0 {
        let x = cw - (4.0 * scale).round() as i32;
        let y = ch - (4.0 * scale).round() as i32;
        let arm = (8.0 * scale).round().max(6.0) as i32;
        unsafe {
            let shadow_pen = CreatePen(PS_SOLID, (3.2 * scale).round().max(3.0) as i32, COLORREF(0x0022_2222));
            let old_p = SelectObject(mem_dc, shadow_pen.into());
            let _ = MoveToEx(mem_dc, x - arm, y, None);
            let _ = LineTo(mem_dc, x, y);
            let _ = LineTo(mem_dc, x, y - arm);
            let _ = SelectObject(mem_dc, old_p);
            let _ = DeleteObject(shadow_pen.into());

            let grip_pen = CreatePen(PS_SOLID, (1.8 * scale).round().max(2.0) as i32, COLORREF(0x00F5_F5F5));
            let old_p2 = SelectObject(mem_dc, grip_pen.into());
            let _ = MoveToEx(mem_dc, x - arm, y - 1, None);
            let _ = LineTo(mem_dc, x - 1, y - 1);
            let _ = LineTo(mem_dc, x - 1, y - arm);
            let _ = SelectObject(mem_dc, old_p2);
            let _ = DeleteObject(grip_pen.into());
            let _ = GdiFlush();
        }
    }

    // 4. Floating action bar on hover.
    if st.hovered && !st.bar_buttons.is_empty() {
        blend_rounded_pill(
            buf,
            cw,
            ch,
            st.bar_rect,
            (7.0 * scale) as f32,
            [17, 24, 39, 218],
            Some([255, 255, 255, 42]),
        );
        if let Some(idx) = st.hovered_btn {
            if let Some(btn) = st.bar_buttons.get(idx) {
                blend_rounded_pill(
                    buf,
                    cw,
                    ch,
                    btn.rect,
                    (5.0 * scale) as f32,
                    [255, 255, 255, 48],
                    None,
                );
            }
        }
        for btn in &st.bar_buttons {
            unsafe { draw_bar_icon(mem_dc, btn.rect, btn.icon, scale) };
        }
        unsafe { let _ = GdiFlush(); }
    }

    // 5. Transient HUD toast / busy indicator at bottom-center.
    let active_hud = st.busy_text.as_deref().or(st.hud_text.as_deref());
    if let Some(text) = active_hud {
        let font_h = -((12.0 * scale).round().max(11.0) as i32);
        let font = unsafe {
            CreateFontW(
                font_h,
                0,
                0,
                0,
                FW_MEDIUM.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                w!("Segoe UI"),
            )
        };
        let old_font = unsafe { SelectObject(mem_dc, font.into()) };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut measure = RECT::default();
        unsafe {
            let _ = DrawTextW(
                mem_dc,
                &mut wide,
                &mut measure,
                DT_SINGLELINE | windows::Win32::Graphics::Gdi::DT_CALCRECT,
            );
        }
        let pad_x = (18.0 * scale).round() as i32;
        let pill_w = (measure.right - measure.left + pad_x).min((cw - (12.0 * scale).round() as i32).max(40));
        let pill_h = (24.0 * scale).round().max(20.0) as i32;
        let px = ((cw - pill_w) / 2).max(4);
        let py = (ch - pill_h - (8.0 * scale).round() as i32).max(2);
        let pill_rc = RECT { left: px, top: py, right: px + pill_w, bottom: py + pill_h };

        blend_rounded_pill(
            buf,
            cw,
            ch,
            pill_rc,
            (7.0 * scale) as f32,
            [17, 24, 39, 224],
            Some([255, 255, 255, 42]),
        );

        unsafe {
            SetBkMode(mem_dc, TRANSPARENT);
            SetTextColor(mem_dc, COLORREF(0x00FF_FFFF));
            let mut text_rc = pill_rc;
            let _ = DrawTextW(mem_dc, &mut wide, &mut text_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            let _ = SelectObject(mem_dc, old_font);
            let _ = DeleteObject(font.into());
        }
    }

    unsafe {
        let _ = BitBlt(hdc, 0, 0, cw, ch, Some(mem_dc), 0, 0, SRCCOPY);
        let _ = SelectObject(mem_dc, old_back);
        let _ = DeleteObject(back_bmp.into());
        let _ = DeleteDC(mem_dc);
    }
}

// ------------------------------------------------------------ Win32 WndProc

fn loword_i32(lp: LPARAM) -> i32 {
    (lp.0 as u16) as i16 as i32
}

fn hiword_i32(lp: LPARAM) -> i32 {
    ((lp.0 >> 16) as u16) as i16 as i32
}

fn wheel_delta(wp: WPARAM) -> i16 {
    ((wp.0 >> 16) as u16) as i16
}

fn key_down(vk: i32) -> bool {
    (unsafe { GetKeyState(vk) } as u16 & 0x8000) != 0
}

fn repaint(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
        let _ = UpdateWindow(hwnd);
    }
}

fn dispatch_action(app: &AppHandle, label: &str, tag: isize) {
    let app = app.clone();
    let label = label.to_string();
    match tag {
        ACT_COPY => {
            if let Err(e) = copy_pin(&app, &label) {
                show_toast(&app, &label, &e, 1800);
            }
        }
        ACT_SAVE => {
            tauri::async_runtime::spawn(async move {
                if let Err(e) = save_pin(&app, &label).await {
                    show_toast(&app, &label, &e, 1800);
                }
            });
        }
        ACT_OCR | ACT_TRANSLATE => {
            let act = if tag == ACT_TRANSLATE { "translate" } else { "ocr" };
            tauri::async_runtime::spawn(async move {
                let _ = ocr_pin(&app, &label, act).await;
            });
        }
        ACT_ROTATE => { let _ = rotate_cw(&app, &label); }
        ACT_FLIP_H => { let _ = flip_horizontal(&app, &label); }
        ACT_SHADOW => { let _ = toggle_shadow(&app, &label); }
        ACT_FOLD => { let _ = toggle_fold(&app, &label); }
        ACT_PASSTHROUGH => { let _ = set_click_through(&app, &label, true); }
        ACT_CLOSE => close(&app, &label),
        ACT_CLOSE_ALL => close_all(&app),
        t if (ACT_ZOOM_BASE..ACT_OPACITY_BASE).contains(&t) => {
            let pct = (t - ACT_ZOOM_BASE) as f64;
            if let Some(info) = set_zoom(&app, &label, pct / 100.0, false, 0.5, 0.5) {
                show_toast(&app, &label, &format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
            }
        }
        t if t >= ACT_OPACITY_BASE => {
            let pct = (t - ACT_OPACITY_BASE) as f64;
            if let Some(info) = set_opacity(&app, &label, pct / 100.0, false) {
                show_toast(&app, &label, &format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
            }
        }
        _ => {}
    }
}

fn show_context_menu(hwnd: HWND, app: &AppHandle, label: &str) {
    let Some((info, total)) = with_store(app, |store| {
        let entry = store.entries.get(label)?;
        Some((entry.info(), store.entries.len()))
    }) else {
        return;
    };

    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let add = |m, title: &str, id: isize, checked: Option<bool>| {
            let mut flags = MF_STRING;
            if let Some(on) = checked {
                flags |= if on { MF_CHECKED } else { MF_UNCHECKED };
            }
            let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = AppendMenuW(m, flags, id as usize, windows::core::PCWSTR(wide.as_ptr()));
        };
        let sep = |m| {
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        };

        add(menu, "复制图片\tCtrl+C", ACT_COPY, None);
        add(menu, "保存为 PNG…\tCtrl+S", ACT_SAVE, None);
        add(menu, "提取文字 (OCR)", ACT_OCR, None);
        add(menu, "翻译文字", ACT_TRANSLATE, None);
        sep(menu);

        let z_pct = (info.zoom * 100.0).round() as i32;
        if let Ok(zoom_sub) = CreatePopupMenu() {
            for (pct, title) in [
                (50, "50%"),
                (75, "75%"),
                (100, "实际大小 (100%)\t0"),
                (150, "150%"),
                (200, "200%"),
            ] {
                add(zoom_sub, title, ACT_ZOOM_BASE + pct, Some((z_pct - pct as i32).abs() <= 2));
            }
            let title: Vec<u16> = format!("缩放 ({z_pct}%)").encode_utf16().chain(std::iter::once(0)).collect();
            let _ = AppendMenuW(menu, MF_POPUP, zoom_sub.0 as usize, windows::core::PCWSTR(title.as_ptr()));
        }

        let o_pct = (info.opacity * 100.0).round() as i32;
        if let Ok(op_sub) = CreatePopupMenu() {
            for pct in [100, 80, 60, 40, 20] {
                add(op_sub, &format!("{pct}%"), ACT_OPACITY_BASE + pct, Some((o_pct - pct as i32).abs() <= 5));
            }
            let title: Vec<u16> = format!("透明度 ({o_pct}%)").encode_utf16().chain(std::iter::once(0)).collect();
            let _ = AppendMenuW(menu, MF_POPUP, op_sub.0 as usize, windows::core::PCWSTR(title.as_ptr()));
        }

        add(menu, "顺时针旋转 90°\tR", ACT_ROTATE, None);
        add(menu, "水平翻转\tH", ACT_FLIP_H, Some(info.flipped_h));
        add(menu, "窗口阴影", ACT_SHADOW, Some(info.shadow));
        add(menu, if info.folded { "展开原图\tSpace" } else { "收起为缩略图\tSpace" }, ACT_FOLD, None);
        add(menu, "鼠标穿透（可从托盘恢复）", ACT_PASSTHROUGH, None);
        sep(menu);
        add(menu, "关闭贴图\tEsc", ACT_CLOSE, None);
        if total > 1 {
            add(menu, &format!("关闭全部贴图 ({total})"), ACT_CLOSE_ALL, None);
        }

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        if cmd.0 != 0 {
            dispatch_action(app, label, cmd.0 as isize);
        }
    }
}

unsafe extern "system" fn pin_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WinPinState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            let mut rc = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
                unsafe {
                    (*ptr).rebuild_bar(rc.right - rc.left, rc.bottom - rc.top, window_scale(hwnd));
                }
            }
            repaint(hwnd);
            LRESULT(0)
        }
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_pin(hwnd, hdc, &*ptr);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let mut rc = RECT::default();
            if unsafe { GetCursorPos(&mut pt) }.is_ok() && unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok() {
                let lx = pt.x - rc.left;
                let ly = pt.y - rc.top;
                let cw = rc.right - rc.left;
                let ch = rc.bottom - rc.top;
                let scale = window_scale(hwnd);
                let cursor_id = unsafe {
                    let st = &*ptr;
                    if st.hit_bar_button(lx, ly).is_some() {
                        IDC_HAND
                    } else if st.in_resize_corner(cw, ch, scale, lx, ly) {
                        IDC_SIZENWSE
                    } else {
                        IDC_ARROW
                    }
                };
                if let Ok(cur) = unsafe { LoadCursorW(None, cursor_id) } {
                    unsafe { SetCursor(Some(cur)) };
                    return LRESULT(1);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEMOVE => {
            let lx = loword_i32(lparam);
            let ly = hiword_i32(lparam);

            let (need_track, need_repaint, resize_drag, move_start, app, label) = unsafe {
                let st = &mut *ptr;
                let need_track = !st.tracking_mouse;
                st.tracking_mouse = true;
                let mut need_repaint = false;
                if !st.hovered {
                    st.hovered = true;
                    need_repaint = true;
                }
                let hit = st.hit_bar_button(lx, ly);
                if st.hovered_btn != hit {
                    st.hovered_btn = hit;
                    need_repaint = true;
                }
                (
                    need_track,
                    need_repaint,
                    st.resize_drag,
                    st.move_start,
                    st.app.clone(),
                    st.label.clone(),
                )
            };

            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { let _ = TrackMouseEvent(&mut tme); }
            }
            if need_repaint {
                repaint(hwnd);
            }

            if let Some((sx, sy, sw, sh, scale)) = resize_drag {
                let mut cur = POINT::default();
                if unsafe { GetCursorPos(&mut cur) }.is_ok() {
                    let dx = (cur.x - sx) as f64 / scale.max(1.0);
                    let dy = (cur.y - sy) as f64 / scale.max(1.0);
                    let aspect = sw / sh.max(1.0);
                    let target_w = if dx.abs() >= dy.abs() { sw + dx } else { (sh + dy) * aspect };
                    if let Some(info) = resize_to_width(&app, &label, target_w.max(MIN_SHORT_EDGE)) {
                        show_toast(&app, &label, &format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                    }
                }
                return LRESULT(0);
            }

            if let Some(start) = move_start {
                let mut cur = POINT::default();
                if unsafe { GetCursorPos(&mut cur) }.is_ok()
                    && ((cur.x - start.x).abs() + (cur.y - start.y).abs()) > 3
                {
                    unsafe {
                        (*ptr).move_start = None;
                        let _ = ReleaseCapture();
                        SendMessageW(hwnd, WM_NCLBUTTONDOWN, Some(WPARAM(HTCAPTION as usize)), Some(LPARAM(0)));
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            unsafe {
                let st = &mut *ptr;
                st.tracking_mouse = false;
                st.hovered = false;
                st.hovered_btn = None;
            }
            repaint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let (app, label, folded) = unsafe {
                let st = &mut *ptr;
                st.move_start = None;
                st.resize_drag = None;
                (st.app.clone(), st.label.clone(), st.folded)
            };
            if folded {
                let _ = toggle_fold(&app, &label);
            } else {
                close(&app, &label);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(Some(hwnd));
            }
            let lx = loword_i32(lparam);
            let ly = hiword_i32(lparam);

            let bar_hit = unsafe {
                let st = &*ptr;
                st.hit_bar_button(lx, ly).map(|idx| (st.bar_buttons[idx].tag, st.app.clone(), st.label.clone()))
            };
            if let Some((tag, app, label)) = bar_hit {
                dispatch_action(&app, &label, tag);
                return LRESULT(0);
            }

            let mut rc = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut rc) };
            let cw = rc.right - rc.left;
            let ch = rc.bottom - rc.top;
            let scale = window_scale(hwnd);
            let mut cur = POINT::default();
            let _ = unsafe { GetCursorPos(&mut cur) };

            unsafe {
                let st = &mut *ptr;
                if st.in_resize_corner(cw, ch, scale, lx, ly) {
                    st.resize_drag = Some((cur.x, cur.y, cw as f64 / scale, ch as f64 / scale, scale));
                    st.move_start = None;
                } else {
                    st.resize_drag = None;
                    st.move_start = Some(cur);
                }
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            unsafe {
                let st = &mut *ptr;
                st.move_start = None;
                st.resize_drag = None;
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (app, label) = unsafe { ((*ptr).app.clone(), (*ptr).label.clone()) };
            show_context_menu(hwnd, &app, &label);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = wheel_delta(wparam) as f64;
            if delta == 0.0 {
                return LRESULT(0);
            }
            let (app, label, folded) = unsafe { ((*ptr).app.clone(), (*ptr).label.clone(), (*ptr).folded) };
            let steps = delta / 120.0;
            if key_down(VK_SHIFT.0 as i32) || key_down(VK_MENU.0 as i32) {
                let op_delta = (steps * 0.08).clamp(-0.12, 0.12);
                if let Some(info) = set_opacity(&app, &label, op_delta, true) {
                    show_toast(&app, &label, &format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
                }
                return LRESULT(0);
            }
            if folded {
                return LRESULT(0);
            }
            let factor = (steps * 0.1).exp();
            let mut rc = RECT::default();
            let mut pt = POINT::default();
            let (rx, ry) = if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok()
                && unsafe { GetCursorPos(&mut pt) }.is_ok()
                && rc.right > rc.left
                && rc.bottom > rc.top
            {
                (
                    ((pt.x - rc.left) as f64 / (rc.right - rc.left) as f64).clamp(0.0, 1.0),
                    ((pt.y - rc.top) as f64 / (rc.bottom - rc.top) as f64).clamp(0.0, 1.0),
                )
            } else {
                (0.5, 0.5)
            };
            if let Some(info) = set_zoom(&app, &label, factor, true, rx, ry) {
                show_toast(&app, &label, &format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let (app, label) = unsafe { ((*ptr).app.clone(), (*ptr).label.clone()) };
            let vk = wparam.0 as u16;
            let ctrl = key_down(VK_CONTROL.0 as i32);
            match vk {
                v if v == VK_ESCAPE.0 => close(&app, &label),
                0x57 /* W */ if ctrl => close(&app, &label),
                0x43 /* C */ if ctrl => dispatch_action(&app, &label, ACT_COPY),
                0x53 /* S */ if ctrl => dispatch_action(&app, &label, ACT_SAVE),
                v if v == VK_OEM_PLUS.0 || v == 0x6B /* VK_ADD */ => {
                    if let Some(info) = set_zoom(&app, &label, 1.1, true, 0.5, 0.5) {
                        show_toast(&app, &label, &format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                    }
                }
                v if v == VK_OEM_MINUS.0 || v == 0x6D /* VK_SUBTRACT */ => {
                    if let Some(info) = set_zoom(&app, &label, 1.0 / 1.1, true, 0.5, 0.5) {
                        show_toast(&app, &label, &format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                    }
                }
                0x30 /* 0 */ | 0x60 /* NUMPAD0 */ => {
                    if let Some(info) = set_zoom(&app, &label, 1.0, false, 0.5, 0.5) {
                        show_toast(&app, &label, &format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                    }
                }
                v if v == VK_OEM_4.0 && !ctrl /* [ */ => {
                    if let Some(info) = set_opacity(&app, &label, -0.1, true) {
                        show_toast(&app, &label, &format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
                    }
                }
                v if v == VK_OEM_6.0 && !ctrl /* ] */ => {
                    if let Some(info) = set_opacity(&app, &label, 0.1, true) {
                        show_toast(&app, &label, &format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
                    }
                }
                0x52 /* R */ if !ctrl => dispatch_action(&app, &label, ACT_ROTATE),
                0x48 /* H */ if !ctrl => dispatch_action(&app, &label, ACT_FLIP_H),
                v if v == VK_SPACE.0 && !ctrl => dispatch_action(&app, &label, ACT_FOLD),
                _ => {}
            }
            LRESULT(0)
        }
        WM_NCDESTROY => unsafe {
            let old = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut WinPinState;
            if !old.is_null() {
                drop(Box::from_raw(old));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ------------------------------------------------------------ Win32 helpers

fn get_pin_hwnd(label: &str) -> Option<HWND> {
    PIN_WINDOWS.with(|m| {
        m.borrow()
            .get(label)
            .copied()
            .filter(|&h| unsafe { IsWindow(Some(h)) }.as_bool())
    })
}

fn set_pin_image(label: &str, rgba: Arc<PixelBuf>, pw: u32, ph: u32) -> Result<(), String> {
    let bmp = create_pin_bitmap(&rgba, pw, ph).ok_or("无法构建贴图图像")?;
    if let Some(hwnd) = get_pin_hwnd(label) {
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
            if !ptr.is_null() {
                let st = &mut *ptr;
                st.clear_bitmap();
                st.bitmap = bmp;
                st.bmp_w = pw as i32;
                st.bmp_h = ph as i32;
                repaint(hwnd);
                return Ok(());
            }
            let _ = DeleteObject(bmp.into());
        }
    } else {
        unsafe { let _ = DeleteObject(bmp.into()); }
    }
    Ok(())
}

fn apply_frame(label: &str, rect: &Rect, folded: bool) {
    let Some(hwnd) = get_pin_hwnd(label) else { return };
    let (px, py, pw, ph, scale) = capture::logical_rect_to_phys(rect);
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
        if !ptr.is_null() {
            let st = &mut *ptr;
            st.folded = folded;
            st.rebuild_bar(pw, ph, scale);
        }
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), px, py, pw, ph, SWP_NOACTIVATE);
        repaint(hwnd);
    }
}

pub(crate) fn show_toast(app: &AppHandle, label: &str, text: &str, ms: u64) {
    let app_for_timer = app.clone();
    let label_owned = label.to_string();
    let text_owned = text.to_string();
    run_on_main(app, move || {
        let Some(hwnd) = get_pin_hwnd(&label_owned) else { return };
        let seq = unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
            if ptr.is_null() {
                return;
            }
            let st = &mut *ptr;
            st.hud_seq = st.hud_seq.wrapping_add(1);
            st.hud_text = Some(text_owned);
            st.hud_seq
        };
        repaint(hwnd);

        let label_clear = label_owned.clone();
        let app_clear = app_for_timer.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            let _ = app_clear.run_on_main_thread(move || {
                if let Some(hwnd) = get_pin_hwnd(&label_clear) {
                    unsafe {
                        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
                        if !ptr.is_null() {
                            let st = &mut *ptr;
                            if st.hud_seq == seq && st.busy_text.is_none() {
                                st.hud_text = None;
                                repaint(hwnd);
                            }
                        }
                    }
                }
            });
        });
    });
}

pub(crate) fn show_busy(app: &AppHandle, label: &str, text: Option<&str>) {
    let label = label.to_string();
    let text = text.map(str::to_string);
    run_on_main(app, move || {
        let Some(hwnd) = get_pin_hwnd(&label) else { return };
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
            if !ptr.is_null() {
                let st = &mut *ptr;
                st.busy_text = text;
                if st.busy_text.is_some() {
                    st.hud_seq = st.hud_seq.wrapping_add(1);
                }
                repaint(hwnd);
            }
        }
    });
}

fn monitor_under_mouse() -> Rect {
    let monitors = capture::active_displays();
    let (mx, my) = overlay::mouse_logical();
    monitors
        .iter()
        .find(|m| m.rect.contains(mx, my))
        .or_else(|| monitors.iter().find(|m| m.is_main))
        .or_else(|| monitors.first())
        .map(|m| m.rect)
        .unwrap_or_else(|| Rect::new(0.0, 0.0, 1440.0, 900.0))
}

pub(crate) fn run_on_main(app: &AppHandle, f: impl FnOnce() + Send + 'static) {
    let _ = app.run_on_main_thread(f);
}

pub(crate) fn current_rect(label: &str) -> Option<Rect> {
    let hwnd = get_pin_hwnd(label)?;
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc) }.ok()?;
    Some(capture::phys_rect_to_logical(rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top))
}

// ------------------------------------------------------------------ lifecycle

pub fn create_pin(
    app: &AppHandle,
    rgba: PixelBuf,
    width: u32,
    height: u32,
    scale: f64,
    rect: Rect,
    zoom: f64,
) -> Result<PinInfo, String> {
    register_pin_class();
    if width == 0 || height == 0 || rgba.len() < width as usize * height as usize * 4 {
        return Err("贴图像素无效".to_string());
    }
    let id = NEXT_PIN.fetch_add(1, Ordering::Relaxed);
    let label = format!("pin-{id}");
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let (bw, bh) = logical_base_size(width, height, scale, 0);
    let zoom = clamp_zoom(zoom, bw, bh);
    let display_w = (bw * zoom).round().max(1.0);
    let display_h = (bh * zoom).round().max(1.0);
    let target = Rect::new(rect.x, rect.y, display_w, display_h);

    let (px, py, pw, ph, win_scale) = capture::logical_rect_to_phys(&target);
    let bmp = create_pin_bitmap(&rgba, width, height).ok_or("无法构建贴图图像")?;

    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        CreateWindowExW(
            ex_style,
            w!("CutingPinWnd"),
            w!("Cuting Pin"),
            WS_POPUP,
            px,
            py,
            pw,
            ph,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .map_err(|e| {
            let _ = DeleteObject(bmp.into());
            format!("创建贴图窗口失败：{e}")
        })?
    };

    let mut state = Box::new(WinPinState {
        label: label.clone(),
        app: app.clone(),
        bitmap: bmp,
        bmp_w: width as i32,
        bmp_h: height as i32,
        hovered: false,
        folded: false,
        shadow: true,
        opacity: 1.0,
        click_through: false,
        tracking_mouse: false,
        hovered_btn: None,
        bar_rect: RECT::default(),
        bar_buttons: Vec::new(),
        hud_text: None,
        hud_seq: 0,
        busy_text: None,
        move_start: None,
        resize_drag: None,
    });
    state.rebuild_bar(pw, ph, win_scale);

    unsafe {
        // Pure image window: detach IME so single-key shortcuts (R/H/Space/[/])
        // are never intercepted by Chinese/CJK input method candidate windows.
        let _ = ImmAssociateContext(hwnd, HIMC::default());
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
    }
    apply_opacity(hwnd, 1.0);
    apply_shadow(hwnd, true);

    PIN_WINDOWS.with(|m| {
        m.borrow_mut().insert(label.clone(), hwnd);
    });

    let entry = PinData {
        label: label.clone(),
        width,
        height,
        rgba: Arc::new(rgba),
        scale,
        zoom,
        opacity: 1.0,
        rotation: 0,
        flipped_h: false,
        shadow: true,
        folded: false,
        unfolded_rect: None,
        click_through: false,
    };
    let info = entry.info();
    with_store(app, |store| {
        store.entries.insert(label.clone(), entry);
        if store.all_hidden {
            store.all_hidden = false;
            PIN_WINDOWS.with(|m| {
                for (other, &h) in m.borrow().iter() {
                    if other != &label && unsafe { IsWindow(Some(h)) }.as_bool() {
                        unsafe {
                            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                        }
                    }
                }
            });
        }
    });

    let selftest = app.state::<AppState>().selftest;
    unsafe {
        if !selftest {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), px, py, pw, ph, SWP_SHOWWINDOW);
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        } else {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), px, py, pw, ph, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }
    repaint(hwnd);

    let _ = tray::refresh(app);
    clog!(
        "pin created (native Win32): {label} ({width}x{height} px, scale {scale:.2}, display {:.0}x{:.0} @ ({:.0},{:.0}))",
        target.w,
        target.h,
        target.x,
        target.y
    );
    Ok(info)
}

pub fn create_fitted_pin(
    app: &AppHandle,
    rgba: PixelBuf,
    width: u32,
    height: u32,
    scale: f64,
) -> Result<PinInfo, String> {
    let monitor = monitor_under_mouse();
    let existing = with_store(app, |s| s.entries.len());
    let (bw, bh) = logical_base_size(width, height, scale, 0);
    let (rect, zoom) = fit_initial_rect(bw, bh, monitor, existing);
    create_pin(app, rgba, width, height, scale, rect, zoom)
}

pub fn pin_clipboard(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        if overlay::is_active(&handle) {
            overlay::cancel(&handle);
        }
        match clipboard::read_image() {
            Ok(img) => {
                if let Err(e) = create_fitted_pin(&handle, img.rgba, img.width, img.height, img.scale) {
                    clog!("pin clipboard failed: {e}");
                    overlay::alert(&handle, "贴图失败", e);
                }
            }
            Err(e) => {
                clog!("pin clipboard: {e}");
                overlay::alert(&handle, "无法贴图", e);
            }
        }
    });
}

pub fn close(app: &AppHandle, label: &str) {
    let handle = app.clone();
    let label = label.to_string();
    run_on_main(app, move || {
        clog!("pin closed: {label}");
        let removed = with_store(&handle, |store| {
            let removed = store.entries.remove(&label).is_some();
            if removed && store.entries.is_empty() {
                store.all_hidden = false;
            }
            removed
        });
        PIN_WINDOWS.with(|m| {
            if let Some(hwnd) = m.borrow_mut().remove(&label) {
                unsafe {
                    if IsWindow(Some(hwnd)).as_bool() {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
        });
        if removed {
            let _ = tray::refresh(&handle);
        }
    });
}

pub fn close_all(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        let count = with_store(&handle, |store| {
            store.all_hidden = false;
            let n = store.entries.len();
            store.entries.clear();
            n
        });
        let hwnds: Vec<HWND> = PIN_WINDOWS.with(|m| m.borrow_mut().drain().map(|(_, h)| h).collect());
        if count == 0 && hwnds.is_empty() {
            return;
        }
        clog!("closing all {} pin(s)", count.max(hwnds.len()));
        for hwnd in hwnds {
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        let _ = tray::refresh(&handle);
    });
}

pub fn toggle_all_visible(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        let Some(hide) = with_store(&handle, |store| {
            if store.entries.is_empty() {
                return None;
            }
            store.all_hidden = !store.all_hidden;
            Some(store.all_hidden)
        }) else {
            return;
        };
        PIN_WINDOWS.with(|m| {
            for &hwnd in m.borrow().values() {
                unsafe {
                    if IsWindow(Some(hwnd)).as_bool() {
                        if hide {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        } else {
                            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                        }
                    }
                }
            }
        });
        let _ = tray::refresh(&handle);
    });
}

pub fn unlock_all_click_through(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        let labels: Vec<String> = with_store(&handle, |store| {
            let mut out = Vec::new();
            for entry in store.entries.values_mut() {
                if entry.click_through {
                    entry.click_through = false;
                    out.push(entry.label.clone());
                }
            }
            out
        });
        for label in &labels {
            if let Some(hwnd) = get_pin_hwnd(label) {
                apply_click_through(hwnd, false);
                unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
                    if !ptr.is_null() {
                        (*ptr).click_through = false;
                    }
                }
                show_toast(&handle, label, "已恢复交互", 1400);
            }
        }
        let _ = tray::refresh(&handle);
    });
}

// ------------------------------------------------------------ interactions

pub fn set_zoom(
    app: &AppHandle,
    label: &str,
    value: f64,
    relative: bool,
    anchor_rx: f64,
    anchor_ry: f64,
) -> Option<PinInfo> {
    let cur = current_rect(label)?;
    let (info, next_rect) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        if entry.folded {
            if relative {
                return Some((entry.info(), None));
            }
            entry.folded = false;
            entry.unfolded_rect = None;
        }
        let (bw, bh) = entry.base_logical_size();
        let target_zoom = if relative { entry.zoom * value } else { value };
        entry.zoom = clamp_zoom(target_zoom, bw, bh);
        let (nw, nh) = ((bw * entry.zoom).round().max(1.0), (bh * entry.zoom).round().max(1.0));
        let next = zoom_frame_around(cur, nw, nh, (anchor_rx, anchor_ry));
        Some((entry.info(), Some(next)))
    })?;
    if let Some(next_rect) = next_rect {
        apply_frame(label, &next_rect, info.folded);
    }
    Some(info)
}

pub fn resize_to_width(app: &AppHandle, label: &str, target_w: f64) -> Option<PinInfo> {
    if !target_w.is_finite() || target_w <= 0.0 {
        return None;
    }
    let cur = current_rect(label)?;
    let (info, next_rect) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        if entry.folded {
            return Some((entry.info(), None));
        }
        let (bw, bh) = entry.base_logical_size();
        entry.zoom = clamp_zoom(target_w / bw, bw, bh);
        let (nw, nh) = ((bw * entry.zoom).round().max(1.0), (bh * entry.zoom).round().max(1.0));
        Some((entry.info(), Some(Rect::new(cur.x, cur.y, nw, nh))))
    })?;
    if let Some(next_rect) = next_rect {
        apply_frame(label, &next_rect, info.folded);
    }
    Some(info)
}

pub fn set_opacity(app: &AppHandle, label: &str, value: f64, relative: bool) -> Option<PinInfo> {
    let info = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        let next = if relative { entry.opacity + value } else { value };
        entry.opacity = clamp_opacity(next);
        Some(entry.info())
    })?;
    if let Some(hwnd) = get_pin_hwnd(label) {
        apply_opacity(hwnd, info.opacity);
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
            if !ptr.is_null() {
                (*ptr).opacity = info.opacity;
            }
        }
    }
    Some(info)
}

pub fn rotate_cw(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let cur = current_rect(label)?;
    let (info, next_rect, pw, ph, rgba) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.rotation = (entry.rotation + 1) % 4;
        let (bw, bh) = entry.base_logical_size();
        entry.zoom = clamp_zoom(entry.zoom, bw, bh);
        let (nw, nh) = entry.display_size();
        let next = zoom_frame_around(cur, nw.round().max(1.0), nh.round().max(1.0), (0.5, 0.5));
        let (pw, ph, rgba) = entry.transformed_rgba();
        Some((entry.info(), next, pw, ph, rgba))
    })?;
    let _ = set_pin_image(label, rgba, pw, ph);
    apply_frame(label, &next_rect, info.folded);
    Some(info)
}

pub fn flip_horizontal(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let (info, pw, ph, rgba) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.flipped_h = !entry.flipped_h;
        let (pw, ph, rgba) = entry.transformed_rgba();
        Some((entry.info(), pw, ph, rgba))
    })?;
    let _ = set_pin_image(label, rgba, pw, ph);
    Some(info)
}

pub fn toggle_shadow(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let info = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.shadow = !entry.shadow;
        Some(entry.info())
    })?;
    if let Some(hwnd) = get_pin_hwnd(label) {
        apply_shadow(hwnd, info.shadow);
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
            if !ptr.is_null() {
                (*ptr).shadow = info.shadow;
            }
        }
    }
    Some(info)
}

pub fn toggle_fold(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let cur = current_rect(label)?;
    let (info, next_rect) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        if entry.folded {
            entry.folded = false;
            let (bw, bh) = entry.base_logical_size();
            let (nw, nh) = ((bw * entry.zoom).round().max(1.0), (bh * entry.zoom).round().max(1.0));
            let next = if let Some(prev) = entry.unfolded_rect.take() {
                Rect::new(cur.x, cur.y, nw.max(prev.w.min(nw)), nh.max(prev.h.min(nh)))
            } else {
                Rect::new(cur.x, cur.y, nw, nh)
            };
            Some((entry.info(), next))
        } else {
            entry.folded = true;
            entry.unfolded_rect = Some(cur);
            let (bw, bh) = entry.base_logical_size();
            let (fw, fh) = folded_size(bw, bh);
            Some((entry.info(), Rect::new(cur.x, cur.y, fw, fh)))
        }
    })?;
    apply_frame(label, &next_rect, info.folded);
    Some(info)
}

pub fn set_click_through(app: &AppHandle, label: &str, enabled: bool) -> Option<PinInfo> {
    let info = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.click_through = enabled;
        Some(entry.info())
    })?;
    if let Some(hwnd) = get_pin_hwnd(label) {
        apply_click_through(hwnd, enabled);
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinPinState;
            if !ptr.is_null() {
                let st = &mut *ptr;
                st.click_through = enabled;
                if enabled {
                    st.hovered = false;
                    st.hovered_btn = None;
                }
            }
        }
        if enabled {
            show_toast(app, label, "已开启穿透（可在托盘恢复）", 1600);
        }
    }
    let _ = tray::refresh(app);
    Some(info)
}

// ------------------------------------------------------------ self-test hook

pub(crate) fn pin_report(app: &AppHandle, label: &str) -> serde_json::Value {
    use serde_json::json;
    let Some(hwnd) = get_pin_hwnd(label) else {
        return json!({ "error": "no pin window" });
    };
    let rect = current_rect(label).unwrap_or_default();
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let ignores_mouse = (ex & WS_EX_TRANSPARENT.0) != 0;
    let (alpha, shadow, has_img, bar_btns) = unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WinPinState;
        if ptr.is_null() {
            (1.0, false, false, 0)
        } else {
            let st = &*ptr;
            (st.opacity, st.shadow, !st.bitmap.is_invalid(), st.bar_buttons.len())
        }
    };
    json!({
        "label": label,
        "native": true,
        "rect": { "x": rect.x, "y": rect.y, "w": rect.w, "h": rect.h },
        "visible": visible,
        "alpha": alpha,
        "shadow": shadow,
        "ignoresMouseEvents": ignores_mouse,
        "hasImageView": has_img,
        "barButtonCount": bar_btns,
        "info": info(app, label),
    })
}
