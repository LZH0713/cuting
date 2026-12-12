//! Windows full-screen selection overlay:
//! - Pure Win32 `CutingBackdropWnd` holds the frozen `HBITMAP` directly behind
//!   each transparent WebView2 overlay (zero IPC pixel transfer, crisp 1:1
//!   physical pixels, zero flicker).
//! - Pure Win32 `CutingMagnifierWnd` floats above the WebView2 with
//!   `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` and tracks `GetCursorPos` at ~60Hz
//!   only during `select` phase (zero global hooks, zero AV false positives).
//! - Hidden `CutingDisplayWatchWnd` reacts to `WM_DISPLAYCHANGE`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Once, OnceLock};

use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect, InvalidateRect, SelectObject,
    SetBkMode, SetTextColor, StretchDIBits, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_MEDIUM, HBITMAP, HBRUSH,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, KillTimer, LoadCursorW, RegisterClassW, SetForegroundWindow, SetTimer,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, ASFW_ANY,
    GWLP_USERDATA, HWND_TOP, HWND_TOPMOST, IDC_CROSS, MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    WINDOW_EX_STYLE, WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCDESTROY, WM_PAINT,
    WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};

use super::{
    alert, is_active, monitor_id_from_label, overlay_label, payload_for, result_frame,
    zoom_at_cursor, Mode, Session, StartPayload, HIDDEN_OVERLAY_SIZE, MAG_CSS, MAG_LABEL_CSS,
    NEXT_SESSION, OVERLAY_RECYCLE_DELAY, RESULT_LABEL, RESULT_SIZE, SETTINGS_LABEL,
};
use crate::capture::{self, Frame};
use crate::clog;
use crate::geo::{MonitorInfo, Rect};
use crate::util::lock;
use crate::AppState;

/// Raw Win32 `HWND` value of the foreground window before capture began.
pub type PreviousFocus = isize;

static RECYCLE_SEQ: AtomicU64 = AtomicU64::new(0);
static CAPTURING: AtomicBool = AtomicBool::new(false);
static CLASSES_ONCE: Once = Once::new();
static RECONFIG_APP: OnceLock<AppHandle> = OnceLock::new();
static RECONFIG_SEQ: AtomicU64 = AtomicU64::new(0);

const MAG_TIMER_ID: usize = 1;
const MAG_TICK_MS: u32 = 16;

struct BackdropState {
    bitmap: HBITMAP,
    width: i32,
    height: i32,
}

impl BackdropState {
    fn clear_bitmap(&mut self) {
        if !self.bitmap.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.bitmap.into());
            }
            self.bitmap = HBITMAP::default();
            self.width = 0;
            self.height = 0;
        }
    }
}

impl Drop for BackdropState {
    fn drop(&mut self) {
        self.clear_bitmap();
    }
}

struct MagnifierState {
    app: AppHandle,
    last_cursor: Option<(i32, i32)>,
    pixels_bgra: Vec<u8>,
    side: i32,
    mag_px: i32,
    label_px: i32,
    label_text: String,
    scale: f64,
    timer_running: bool,
}

thread_local! {
    static BACKDROPS: RefCell<HashMap<u32, HWND>> = RefCell::new(HashMap::new());
    static MAG_HWND: RefCell<Option<HWND>> = RefCell::new(None);
    static WATCH_HWND: RefCell<Option<HWND>> = RefCell::new(None);
}

fn on_main(app: &AppHandle, f: impl FnOnce() + Send + 'static) {
    let _ = app.run_on_main_thread(f);
}

pub(crate) fn mouse_logical() -> (f64, f64) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        capture::phys_point_to_logical(pt.x, pt.y)
    } else {
        (0.0, 0.0)
    }
}

pub(crate) fn exclude_window_from_capture(window: &WebviewWindow, exclude: bool) {
    if let Ok(hwnd) = window.hwnd() {
        let affinity = if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd, affinity);
            if exclude {
                let _ = DwmFlush();
            }
        }
    }
}

pub(crate) fn position_window_logical(window: &WebviewWindow, rect: &Rect, topmost: bool, activate: bool) {
    let Ok(hwnd) = window.hwnd() else { return };
    let (px, py, pw, ph, _) = capture::logical_rect_to_phys(rect);
    let insert_after = if topmost { HWND_TOPMOST } else { HWND_TOP };
    let mut flags = SWP_SHOWWINDOW;
    if !activate {
        flags |= SWP_NOACTIVATE;
    }
    unsafe {
        let _ = SetWindowPos(hwnd, Some(insert_after), px, py, pw, ph, flags);
        if activate {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
    }
}

// --------------------------------------------------------- Win32 helper classes

fn register_window_classes() {
    CLASSES_ONCE.call_once(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cross = LoadCursorW(None, IDC_CROSS).unwrap_or_default();

        let backdrop_wc = WNDCLASSW {
            lpfnWndProc: Some(backdrop_wnd_proc),
            hInstance: hinst.into(),
            hCursor: cross,
            hbrBackground: HBRUSH::default(),
            lpszClassName: w!("CutingBackdropWnd"),
            ..Default::default()
        };
        RegisterClassW(&backdrop_wc);

        let mag_wc = WNDCLASSW {
            lpfnWndProc: Some(magnifier_wnd_proc),
            hInstance: hinst.into(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: w!("CutingMagnifierWnd"),
            ..Default::default()
        };
        RegisterClassW(&mag_wc);

        let watch_wc = WNDCLASSW {
            lpfnWndProc: Some(display_watch_proc),
            hInstance: hinst.into(),
            lpszClassName: w!("CutingDisplayWatchWnd"),
            ..Default::default()
        };
        RegisterClassW(&watch_wc);
    });
}

fn create_bgra_bitmap(rgba: &[u8], w: i32, h: i32) -> Option<HBITMAP> {
    if w <= 0 || h <= 0 || rgba.len() < (w as usize) * (h as usize) * 4 {
        return None;
    }
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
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
        let len = (w as usize) * (h as usize) * 4;
        let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), len);
        for (s, d) in rgba[..len].chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        Some(hbmp)
    }
}

unsafe extern "system" fn backdrop_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const BackdropState;
            if !ptr.is_null() {
                let st = &*ptr;
                if !st.bitmap.is_invalid() && st.width > 0 && st.height > 0 {
                    let mem_dc = CreateCompatibleDC(Some(hdc));
                    if !mem_dc.is_invalid() {
                        let old = SelectObject(mem_dc, st.bitmap.into());
                        let _ = BitBlt(hdc, 0, 0, st.width, st.height, Some(mem_dc), 0, 0, SRCCOPY);
                        let _ = SelectObject(mem_dc, old);
                        let _ = DeleteDC(mem_dc);
                    }
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        WM_NCDESTROY => unsafe {
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut BackdropState;
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn ensure_backdrop_hwnd(monitor_id: u32) -> Result<HWND, String> {
    register_window_classes();
    if let Some(hwnd) = BACKDROPS.with(|m| m.borrow().get(&monitor_id).copied()) {
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Ok(hwnd);
        }
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        // Click-through passive frozen backdrop: never steals focus or mouse input.
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
        let hwnd = CreateWindowExW(
            ex_style,
            w!("CutingBackdropWnd"),
            w!("Cuting Backdrop"),
            WS_POPUP,
            0,
            0,
            16,
            16,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .map_err(|e| format!("创建截图底图窗口失败：{e}"))?;
        let state = Box::new(BackdropState {
            bitmap: HBITMAP::default(),
            width: 0,
            height: 0,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        BACKDROPS.with(|m| {
            m.borrow_mut().insert(monitor_id, hwnd);
        });
        Ok(hwnd)
    }
}

fn update_backdrop_frame(monitor_id: u32, frame: &Frame) -> Result<HWND, String> {
    let hwnd = ensure_backdrop_hwnd(monitor_id)?;
    let bmp = create_bgra_bitmap(&frame.rgba, frame.width as i32, frame.height as i32)
        .ok_or("创建冻结画面位图失败")?;
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BackdropState;
        if !ptr.is_null() {
            let st = &mut *ptr;
            st.clear_bitmap();
            st.bitmap = bmp;
            st.width = frame.width as i32;
            st.height = frame.height as i32;
        } else {
            let _ = DeleteObject(bmp.into());
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    Ok(hwnd)
}

fn hide_and_clear_backdrops() {
    BACKDROPS.with(|m| {
        for &hwnd in m.borrow().values() {
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BackdropState;
                    if !ptr.is_null() {
                        (*ptr).clear_bitmap();
                    }
                }
            }
        }
    });
}

fn destroy_backdrop(monitor_id: u32) {
    BACKDROPS.with(|m| {
        if let Some(hwnd) = m.borrow_mut().remove(&monitor_id) {
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    });
}

// ------------------------------------------------------ native magnifier window

fn ensure_magnifier_hwnd(app: &AppHandle) -> Option<HWND> {
    register_window_classes();
    if let Some(hwnd) = MAG_HWND.with(|m| *m.borrow()) {
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Some(hwnd);
        }
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
        let hwnd = CreateWindowExW(
            ex_style,
            w!("CutingMagnifierWnd"),
            w!("Cuting Magnifier"),
            WS_POPUP,
            0,
            0,
            126,
            143,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        let state = Box::new(MagnifierState {
            app: app.clone(),
            last_cursor: None,
            pixels_bgra: Vec::new(),
            side: 0,
            mag_px: 126,
            label_px: 17,
            label_text: String::new(),
            scale: 1.0,
            timer_running: false,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        MAG_HWND.with(|m| *m.borrow_mut() = Some(hwnd));
        Some(hwnd)
    }
}

unsafe extern "system" fn magnifier_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wparam.0 == MAG_TIMER_ID => {
            magnifier_tick(hwnd);
            LRESULT(0)
        }
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const MagnifierState;
            if !ptr.is_null() {
                let st = &*ptr;
                paint_magnifier(hdc, st);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        WM_NCDESTROY => unsafe {
            let _ = KillTimer(Some(hwnd), MAG_TIMER_ID);
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut MagnifierState;
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn paint_magnifier(hdc: windows::Win32::Graphics::Gdi::HDC, st: &MagnifierState) {
    let w = st.mag_px.max(1);
    let h = (st.mag_px + st.label_px).max(1);

    // Double buffer to avoid flicker.
    let mem_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
    if mem_dc.is_invalid() {
        return;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let Ok(buf_bmp) = (unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }) else {
        unsafe { let _ = DeleteDC(mem_dc); }
        return;
    };
    let old_bmp = unsafe { SelectObject(mem_dc, buf_bmp.into()) };

    // 1. Zoomed pixel patch at top (`0..mag_px`).
    if st.side > 0 && st.pixels_bgra.len() >= (st.side as usize) * (st.side as usize) * 4 {
        let src_bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: st.side,
                biHeight: -st.side,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let _ = StretchDIBits(
                mem_dc,
                0,
                0,
                w,
                st.mag_px,
                0,
                0,
                st.side,
                st.side,
                Some(st.pixels_bgra.as_ptr().cast()),
                &src_bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
    }

    // 2. Dark colour readout bar below (`mag_px..h`).
    let label_rc = RECT { left: 0, top: st.mag_px, right: w, bottom: h };
    unsafe {
        let bg = CreateSolidBrush(COLORREF(0x0012_1212));
        let _ = FillRect(mem_dc, &label_rc, bg);
        let _ = DeleteObject(bg.into());

        let font_h = -((11.0 * st.scale).round().max(10.0) as i32);
        let font = CreateFontW(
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
        );
        let old_font = SelectObject(mem_dc, font.into());
        SetBkMode(mem_dc, TRANSPARENT);
        SetTextColor(mem_dc, COLORREF(0x00FF_FFFF));
        let mut wide: Vec<u16> = st.label_text.encode_utf16().collect();
        let mut text_rc = label_rc;
        let _ = DrawTextW(mem_dc, &mut wide, &mut text_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        let _ = SelectObject(mem_dc, old_font);
        let _ = DeleteObject(font.into());

        // Crisp 1 px border around the magnifier card.
        let border = CreateSolidBrush(COLORREF(0x0033_3333));
        let full_rc = RECT { left: 0, top: 0, right: w, bottom: h };
        let _ = FrameRect(mem_dc, &full_rc, border);
        let _ = DeleteObject(border.into());

        let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
        let _ = SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(buf_bmp.into());
        let _ = DeleteDC(mem_dc);
    }
}

fn magnifier_tick(hwnd: HWND) {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut MagnifierState;
    if ptr.is_null() {
        return;
    }

    // Read state without holding `&mut MagnifierState` across Win32 calls that
    // may synchronously invoke `magnifier_wnd_proc` (`ShowWindow`, `SetWindowPos`,
    // `UpdateWindow`, `cancel`).
    let (app, last_cursor) = unsafe {
        let st = &*ptr;
        (st.app.clone(), st.last_cursor)
    };

    if !app.state::<AppState>().magnifier_on.load(Ordering::Relaxed) || !is_active(&app) {
        hide_magnifier_hwnd(hwnd);
        return;
    }

    // Escape rescue while selecting (in case WebView2 did not receive keyboard focus).
    unsafe {
        if (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0 {
            let fg = GetForegroundWindow();
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
            if fg_pid == GetCurrentProcessId() {
                clog!("esc rescue: canceling a session from the native timer");
                cancel(&app);
                return;
            }
        }
    }

    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return;
    }
    if last_cursor == Some((pt.x, pt.y)) && unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return;
    }

    let (gx, gy) = capture::phys_point_to_logical(pt.x, pt.y);
    let zoomed = {
        let state = app.state::<AppState>();
        let session = lock(&state.session);
        session.as_ref().and_then(|s| zoom_at_cursor(gx, gy, s))
    };
    let Some(zoomed) = zoomed else {
        unsafe {
            (*ptr).last_cursor = Some((pt.x, pt.y));
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return;
    };

    let (w, h) = (zoomed.monitor_rect.w, zoomed.monitor_rect.h);
    let (css_x, css_y) = (gx - zoomed.monitor_rect.x, gy - zoomed.monitor_rect.y);
    let stack = MAG_CSS + MAG_LABEL_CSS;
    let mut left = css_x + 18.0;
    let mut top = css_y + 18.0;
    if left + MAG_CSS > w - 4.0 {
        left = css_x - MAG_CSS - 18.0;
    }
    if top + stack > h - 4.0 {
        top = css_y - stack - 18.0;
    }
    left = left.clamp(4.0, (w - MAG_CSS - 4.0).max(4.0));
    top = top.clamp(4.0, (h - stack - 4.0).max(4.0));

    let [r, g, b] = zoomed.picked;
    let label_text = format!(
        "#{r:02X}{g:02X}{b:02X}   {}, {}",
        css_x.round() as i32,
        css_y.round() as i32
    );
    let mag_px = (MAG_CSS * zoomed.scale).round().max(64.0) as i32;
    let label_px = (MAG_LABEL_CSS * zoomed.scale).round().max(16.0) as i32;
    let total_h = mag_px + label_px;

    // Update `MagnifierState` in a tight scope, then drop `&mut` before repainting.
    unsafe {
        let st = &mut *ptr;
        st.last_cursor = Some((pt.x, pt.y));
        st.pixels_bgra.resize(zoomed.pixels.len(), 255);
        for (s, d) in zoomed.pixels.chunks_exact(4).zip(st.pixels_bgra.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        st.side = zoomed.side as i32;
        st.scale = zoomed.scale;
        st.mag_px = mag_px;
        st.label_px = label_px;
        st.label_text = label_text;
    }

    let (phys_left, phys_top) = if let Some((mx, my, _, _, s)) = capture::monitor_phys_rect(zoomed.monitor_id) {
        (mx + (left * s).round() as i32, my + (top * s).round() as i32)
    } else {
        ((left * zoomed.scale).round() as i32, (top * zoomed.scale).round() as i32)
    };
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            phys_left,
            phys_top,
            mag_px,
            total_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(hwnd), None, false);
        let _ = UpdateWindow(hwnd);
    }
}

fn hide_magnifier_hwnd(hwnd: HWND) {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut MagnifierState;
    let was_running = if !ptr.is_null() {
        unsafe {
            let st = &mut *ptr;
            st.last_cursor = None;
            let running = st.timer_running;
            st.timer_running = false;
            running
        }
    } else {
        false
    };
    unsafe {
        if was_running {
            let _ = KillTimer(Some(hwnd), MAG_TIMER_ID);
        }
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn start_magnifier(app: &AppHandle) {
    app.state::<AppState>().magnifier_on.store(true, Ordering::Relaxed);
    if let Some(hwnd) = ensure_magnifier_hwnd(app) {
        let need_timer = unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MagnifierState;
            if !ptr.is_null() {
                let st = &mut *ptr;
                st.last_cursor = None;
                if !st.timer_running {
                    st.timer_running = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if need_timer {
            unsafe { SetTimer(Some(hwnd), MAG_TIMER_ID, MAG_TICK_MS, None); }
        }
        magnifier_tick(hwnd);
    }
}

fn stop_magnifier(app: &AppHandle) {
    app.state::<AppState>().magnifier_on.store(false, Ordering::Relaxed);
    MAG_HWND.with(|m| {
        if let Some(hwnd) = *m.borrow() {
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                hide_magnifier_hwnd(hwnd);
                unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MagnifierState;
                    if !ptr.is_null() {
                        (*ptr).pixels_bgra.clear();
                    }
                }
            }
        }
    });
}

pub fn set_magnifier_phase(app: &AppHandle, select: bool) {
    app.state::<AppState>().magnifier_on.store(select, Ordering::Relaxed);
    let handle = app.clone();
    on_main(app, move || {
        if select {
            start_magnifier(&handle);
        } else {
            MAG_HWND.with(|m| {
                if let Some(hwnd) = *m.borrow() {
                    if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                        hide_magnifier_hwnd(hwnd);
                    }
                }
            });
        }
    });
}

// ------------------------------------------------------ display change watcher

unsafe extern "system" fn display_watch_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DISPLAYCHANGE {
        capture::invalidate_capture_cache();
        if let Some(app) = RECONFIG_APP.get() {
            let seq = RECONFIG_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
            let handle = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(800));
                if RECONFIG_SEQ.load(Ordering::Relaxed) != seq {
                    return;
                }
                let h2 = handle.clone();
                let _ = handle.run_on_main_thread(move || {
                    clog!("WM_DISPLAYCHANGE: syncing overlay windows");
                    sync_overlays(&h2);
                });
            });
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub fn install_display_reconfiguration(app: &AppHandle) {
    let _ = RECONFIG_APP.set(app.clone());
    let handle = app.clone();
    on_main(app, move || {
        let _ = &handle;
        register_window_classes();
        WATCH_HWND.with(|slot| {
            if slot.borrow().is_some() {
                return;
            }
            unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                if let Ok(hwnd) = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("CutingDisplayWatchWnd"),
                    w!("Cuting Display Watcher"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) {
                    *slot.borrow_mut() = Some(hwnd);
                }
            }
        });
    });
}

// ---------------------------------------------------------------- capture flow

pub fn start(app: &AppHandle, mode: Mode) {
    let handle = app.clone();
    on_main(app, move || start_on_main(&handle, mode));
}

fn frontmost_hwnd() -> Option<PreviousFocus> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        Some(hwnd.0 as isize)
    }
}

fn activate_previous(prev: Option<PreviousFocus>) {
    let Some(raw) = prev else { return };
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn start_on_main(app: &AppHandle, mode: Mode) {
    if is_active(app) {
        clog!("cancel capture (hotkey pressed while a capture is active)");
        cancel(app);
        return;
    }
    if CAPTURING.swap(true, Ordering::SeqCst) {
        clog!("capture already in flight, ignoring");
        return;
    }
    RECYCLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let monitors = capture::active_displays();
    if monitors.is_empty() {
        CAPTURING.store(false, Ordering::SeqCst);
        clog!("no active displays, aborting capture");
        return;
    }
    let previous_focus = frontmost_hwnd();

    // Temporarily exclude visible Cuting UI windows (settings/result) from the
    // screenshot so they don't appear in the frozen frame (pins stay visible!).
    let mut temp_excluded: Vec<WebviewWindow> = Vec::new();
    for (label, w) in app.webview_windows() {
        if monitor_id_from_label(&label).is_none() && w.is_visible().unwrap_or(false) {
            exclude_window_from_capture(&w, true);
            temp_excluded.push(w);
        }
    }

    let own_pid = std::process::id() as i32;
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let captured =
            tauri::async_runtime::spawn_blocking(move || capture::capture_all(&monitors, own_pid, &[])).await;
        let result = captured.unwrap_or_else(|e| Err(format!("抓屏任务异常：{e}")));
        let handle2 = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            for w in temp_excluded {
                exclude_window_from_capture(&w, false);
            }
            finish_start(&handle2, mode, result, previous_focus);
        });
    });
}

fn finish_start(
    app: &AppHandle,
    mode: Mode,
    result: Result<Vec<Frame>, String>,
    previous_focus: Option<PreviousFocus>,
) {
    CAPTURING.store(false, Ordering::SeqCst);
    match result {
        Ok(frames) if !frames.is_empty() => present(app, mode, frames, previous_focus),
        Err(e) => {
            clog!("capture failed: {e}");
            activate_previous(previous_focus);
            alert(app, "截图失败", e);
        }
        Ok(_) => clog!("capture returned no displays"),
    }
}

pub(crate) fn present(app: &AppHandle, mode: Mode, frames: Vec<Frame>, previous_focus: Option<PreviousFocus>) {
    present_inner(app, mode, frames, previous_focus, true)
}

fn present_inner(
    app: &AppHandle,
    mode: Mode,
    frames: Vec<Frame>,
    previous_focus: Option<PreviousFocus>,
    activate: bool,
) {
    RECYCLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let session_id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let mut ready: Vec<(u32, String, StartPayload)> = Vec::with_capacity(frames.len());
    for frame in &frames {
        match ensure_overlay_window(app, &frame.monitor) {
            Ok(window) => {
                if let Err(e) = prepare_overlay(&window, frame) {
                    clog!("overlay for display {}: {e}", frame.monitor.id);
                    continue;
                }
                ready.push((frame.monitor.id, window.label().to_string(), payload_for(session_id, mode, frame)));
            }
            Err(e) => clog!("overlay for display {}: {e}", frame.monitor.id),
        }
    }
    if ready.is_empty() {
        alert(app, "截图失败", "无法显示截图覆盖层，请查看日志后重试".to_string());
        return;
    }
    let state = app.state::<AppState>();
    *lock(&state.session) = Some(Session { id: session_id, mode, frames, desktop: None, previous_focus });
    for (_, label, payload) in &ready {
        let _ = app.emit_to(label, "capture-start", payload.clone());
    }
    show_overlays(app, activate);
    start_magnifier(app);
}

fn show_overlays(app: &AppHandle, activate: bool) {
    let monitors: Vec<(u32, Rect)> = lock(&app.state::<AppState>().session)
        .as_ref()
        .map(|s| s.frames.iter().map(|f| (f.monitor.id, f.monitor.rect)).collect())
        .unwrap_or_default();
    if monitors.is_empty() {
        return;
    }
    let (mx, my) = mouse_logical();
    let mut key_id = None;
    for (id, rect) in &monitors {
        if rect.contains(mx, my) {
            key_id = Some(*id);
        }
        let Some(window) = app.get_webview_window(&overlay_label(*id)) else { continue };
        let Ok(ov_hwnd) = window.hwnd() else { continue };
        let (px, py, pw, ph) = capture::monitor_phys_rect(*id)
            .map(|(x, y, w, h, _)| (x, y, w, h))
            .unwrap_or_else(|| {
                let (x, y, w, h, _) = capture::logical_rect_to_phys(rect);
                (x, y, w, h)
            });
        unsafe {
            // Place overlay topmost first, then park its frozen backdrop
            // directly underneath it in Z-order so the transparent WebView2
            // composites seamlessly over the frozen screenshot.
            let _ = SetWindowPos(ov_hwnd, Some(HWND_TOPMOST), px, py, pw, ph, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            if let Some(bg_hwnd) = BACKDROPS.with(|m| m.borrow().get(id).copied()) {
                let _ = SetWindowPos(bg_hwnd, Some(ov_hwnd), px, py, pw, ph, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                let _ = UpdateWindow(bg_hwnd);
            }
        }
    }
    if activate {
        let target_id = key_id.or_else(|| monitors.first().map(|m| m.0));
        if let Some(window) = target_id.and_then(|id| app.get_webview_window(&overlay_label(id))) {
            if let Ok(ov_hwnd) = window.hwnd() {
                unsafe {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let _ = SetForegroundWindow(ov_hwnd);
                    let _ = SetFocus(Some(ov_hwnd));
                }
            }
        }
    }
}

fn hide_overlays(app: &AppHandle) {
    let mut had_overlay = false;
    stop_magnifier(app);
    for (label, window) in app.webview_windows() {
        if monitor_id_from_label(&label).is_some() {
            had_overlay = true;
            let _ = app.emit_to(&label, "capture-end", ());
            if let Ok(hwnd) = window.hwnd() {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    let tiny = HIDDEN_OVERLAY_SIZE as i32;
                    let _ = SetWindowPos(hwnd, None, 0, 0, tiny, tiny, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
        }
    }
    hide_and_clear_backdrops();
    if had_overlay {
        schedule_overlay_recycle(app);
    }
}

fn destroy_all_overlays(app: &AppHandle) -> usize {
    let mut destroyed = 0;
    for (label, window) in app.webview_windows() {
        if let Some(id) = monitor_id_from_label(&label) {
            destroy_backdrop(id);
            let _ = window.hide();
            let _ = window.destroy();
            destroyed += 1;
        }
    }
    destroyed
}

fn schedule_overlay_recycle(app: &AppHandle) {
    if app.state::<AppState>().selftest {
        return;
    }
    let seq = RECYCLE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(OVERLAY_RECYCLE_DELAY).await;
        if RECYCLE_SEQ.load(Ordering::Relaxed) != seq {
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let h_destroy = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            let recycled = if RECYCLE_SEQ.load(Ordering::Relaxed) == seq
                && !is_active(&h_destroy)
                && !CAPTURING.load(Ordering::SeqCst)
            {
                let n = destroy_all_overlays(&h_destroy);
                if n > 0 {
                    clog!("idle recycle: released {n} overlay window(s)");
                }
                n > 0
            } else {
                false
            };
            let _ = tx.send(recycled);
        });
        if !rx.await.unwrap_or(false) {
            return;
        }
        crate::util::release_unused_memory();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if RECYCLE_SEQ.load(Ordering::Relaxed) != seq {
            return;
        }
        let h_warm = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            if RECYCLE_SEQ.load(Ordering::Relaxed) == seq
                && !is_active(&h_warm)
                && !CAPTURING.load(Ordering::SeqCst)
            {
                prewarm(&h_warm);
            }
        });
    });
}

pub fn end_session(app: &AppHandle) -> Option<PreviousFocus> {
    let handle = app.clone();
    on_main(app, move || hide_overlays(&handle));
    lock(&app.state::<AppState>().session).take().and_then(|s| s.previous_focus)
}

pub fn restore(app: &AppHandle, prev: Option<PreviousFocus>) {
    on_main(app, move || activate_previous(prev));
}

pub fn cancel(app: &AppHandle) {
    let previous = end_session(app);
    restore(app, previous);
}

pub fn open_screen_settings() {}

// ------------------------------------------------------------ overlay windows

pub fn prewarm(app: &AppHandle) {
    let monitors = capture::active_displays();
    if monitors.is_empty() {
        clog!("prewarm: no active displays right now");
        return;
    }
    for monitor in monitors {
        if let Err(e) = ensure_overlay_window(app, &monitor) {
            clog!("{e}");
        }
    }
}

fn sync_overlays(app: &AppHandle) {
    if is_active(app) {
        return;
    }
    let monitors = capture::active_displays();
    let active_ids: Vec<u32> = monitors.iter().map(|m| m.id).collect();
    for monitor in &monitors {
        if let Err(e) = ensure_overlay_window(app, monitor) {
            clog!("{e}");
        }
    }
    if active_ids.is_empty() {
        return;
    }
    for (label, window) in app.webview_windows() {
        if let Some(id) = monitor_id_from_label(&label) {
            if !active_ids.contains(&id) {
                clog!("removing overlay window {label} for disconnected display");
                destroy_backdrop(id);
                let _ = window.hide();
                let _ = window.destroy();
            }
        }
    }
}

fn ensure_overlay_window(app: &AppHandle, monitor: &MonitorInfo) -> Result<WebviewWindow, String> {
    let label = overlay_label(monitor.id);
    if let Some(window) = app.get_webview_window(&label) {
        return Ok(window);
    }
    clog!("creating overlay window {label}");
    let window = WebviewWindowBuilder::new(app, &label, WebviewUrl::App("index.html".into()))
        .title("Cuting")
        .inner_size(HIDDEN_OVERLAY_SIZE, HIDDEN_OVERLAY_SIZE)
        .decorations(false)
        .transparent(true)
        .no_redirection_bitmap(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .build()
        .map_err(|e| format!("创建覆盖层窗口失败：{e}"))?;
    if let (Ok(hwnd), Some((px, py, _, _, _))) = (window.hwnd(), capture::monitor_phys_rect(monitor.id)) {
        unsafe {
            let tiny = HIDDEN_OVERLAY_SIZE as i32;
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), px, py, tiny, tiny, SWP_NOACTIVATE);
        }
    }
    Ok(window)
}

fn prepare_overlay(window: &WebviewWindow, frame: &Frame) -> Result<(), String> {
    let _bg_hwnd = update_backdrop_frame(frame.monitor.id, frame)?;
    let hwnd = window.hwnd().map_err(|e| format!("覆盖层窗口句柄不可用：{e}"))?;
    let (px, py, pw, ph) = capture::monitor_phys_rect(frame.monitor.id)
        .map(|(x, y, w, h, _)| (x, y, w, h))
        .unwrap_or_else(|| {
            let (x, y, w, h, _) = capture::logical_rect_to_phys(&frame.monitor.rect);
            (x, y, w, h)
        });
    unsafe {
        // Ensure tool-window style so Alt+Tab never lists overlays.
        let ex = GetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE) as u32;
        let want = (ex | WS_EX_TOOLWINDOW.0) & !windows::Win32::UI::WindowsAndMessaging::WS_EX_APPWINDOW.0;
        if want != ex {
            SetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE, WINDOW_EX_STYLE(want).0 as isize);
        }
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), px, py, pw, ph, SWP_NOACTIVATE);
    }
    clog!(
        "overlay {} ready: display {}x{}@({},{}) phys={}x{}@({},{}) scale={}",
        window.label(),
        frame.monitor.rect.w,
        frame.monitor.rect.h,
        frame.monitor.rect.x,
        frame.monitor.rect.y,
        pw,
        ph,
        px,
        py,
        frame.scale(),
    );
    Ok(())
}

// -------------------------------------------------------------- other windows

fn ensure_result_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    if let Some(window) = app.get_webview_window(RESULT_LABEL) {
        return Ok(window);
    }
    WebviewWindowBuilder::new(app, RESULT_LABEL, WebviewUrl::App("index.html".into()))
        .title("Cuting")
        .inner_size(RESULT_SIZE.0, RESULT_SIZE.1)
        .min_inner_size(420.0, 300.0)
        .always_on_top(true)
        .resizable(true)
        .visible(false)
        .build()
        .map_err(|e| format!("创建结果窗口失败：{e}"))
}

pub fn show_result(app: &AppHandle, payload: serde_json::Value, anchor: Option<(u32, Rect)>) {
    *lock(&app.state::<AppState>().pending_result) = Some(payload);
    let handle = app.clone();
    on_main(app, move || {
        let window = match ensure_result_window(&handle) {
            Ok(window) => window,
            Err(e) => {
                clog!("{e}");
                return;
            }
        };
        let target = result_frame(anchor);
        if !handle.state::<AppState>().selftest {
            position_window_logical(&window, &target, true, true);
        } else if let Ok(hwnd) = window.hwnd() {
            let (px, py, pw, ph, _) = capture::logical_rect_to_phys(&target);
            unsafe {
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), px, py, pw, ph, SWP_NOACTIVATE);
            }
        }
        let _ = handle.emit_to(RESULT_LABEL, "show-result", ());
    });
}

pub fn show_settings(app: &AppHandle) {
    let handle = app.clone();
    on_main(app, move || {
        let window = match handle.get_webview_window(SETTINGS_LABEL) {
            Some(window) => window,
            None => match WebviewWindowBuilder::new(&handle, SETTINGS_LABEL, WebviewUrl::App("index.html".into()))
                .title("Cuting 设置")
                .inner_size(600.0, 660.0)
                .min_inner_size(480.0, 420.0)
                .center()
                .visible(false)
                .build()
            {
                Ok(window) => window,
                Err(e) => {
                    clog!("创建设置窗口失败：{e}");
                    return;
                }
            },
        };
        let _ = window.unminimize();
        if !handle.state::<AppState>().selftest {
            if let Err(e) = window.show() {
                clog!("show settings window: {e}");
            }
            if let Ok(hwnd) = window.hwnd() {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            let _ = window.set_focus();
        }
    });
}

// ------------------------------------------------------------ self-test hooks

pub(crate) fn present_for_test(app: &AppHandle, mode: Mode, frames: Vec<Frame>) {
    present_inner(app, mode, frames, None, false);
}

pub(crate) fn overlay_report(app: &AppHandle, monitor_id: u32) -> serde_json::Value {
    use serde_json::json;
    let Some(window) = app.get_webview_window(&overlay_label(monitor_id)) else {
        return json!({ "error": "no overlay window" });
    };
    let Ok(hwnd) = window.hwnd() else {
        return json!({ "error": "no HWND" });
    };
    let mut rc = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut rc) };
    let logical = capture::phys_rect_to_logical(rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top);
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let has_backdrop = BACKDROPS.with(|m| m.borrow().get(&monitor_id).is_some_and(|&h| unsafe { IsWindow(Some(h)) }.as_bool()));
    json!({
        "frame": { "x": logical.x, "y": logical.y, "w": logical.w, "h": logical.h },
        "visible": visible,
        "has_backdrop": has_backdrop,
    })
}

pub(crate) fn post_mouse(_app: &AppHandle, _monitor_id: u32, _kind: &str, _x: f64, _y: f64) -> Result<(), String> {
    Err("synthetic overlay mouse events are only implemented on macOS".to_string())
}
