//! The full-screen selection overlay: shared session state, coordinate
//! helpers, hotkeys, and window placement. Native platform glue lives in
//! `macos.rs` and `windows.rs`.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

use std::sync::atomic::AtomicU64;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

use crate::capture::{self, Frame};
use crate::geo::{Rect, WinRect};
use crate::util::lock;
use crate::AppState;

pub const RESULT_LABEL: &str = "result";
pub const SETTINGS_LABEL: &str = "settings";
pub(crate) const RESULT_SIZE: (f64, f64) = (600.0, 540.0);

/// Size of prewarmed / parked hidden overlay windows (keeps the WebView
/// process warm without holding full-screen compositor tile buffers).
pub(crate) const HIDDEN_OVERLAY_SIZE: f64 = 16.0;
pub(crate) const OVERLAY_RECYCLE_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

/// Native magnifier size in logical pixels.
pub(crate) const MAG_CSS: f64 = 126.0;
/// Height of the colour readout under the magnifier.
pub(crate) const MAG_LABEL_CSS: f64 = 17.0;
/// Half of the patch side in physical pixels (side = 2 * MAG_HALF + 1).
pub(crate) const MAG_HALF: i32 = 10;

pub(crate) static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    Shot,
    Ocr,
    Translate,
}

impl Mode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Shot => "截图",
            Self::Ocr => "提取文字",
            Self::Translate => "截图翻译",
        }
    }
}

pub struct Session {
    pub id: u64,
    pub mode: Mode,
    /// One frozen frame per display, for that display's overlay and payload.
    pub frames: Vec<Frame>,
    /// Composited multi-display frame, built lazily only if a crop actually
    /// spans displays.
    pub desktop: Option<Frame>,
    /// Platform handle (PID on macOS, HWND as isize on Windows) to hand focus
    /// back to when the capture ends.
    pub previous_focus: Option<PreviousFocus>,
}

pub(crate) fn overlay_label(monitor_id: u32) -> String {
    format!("overlay-{monitor_id}")
}

pub fn monitor_id_from_label(label: &str) -> Option<u32> {
    label.strip_prefix("overlay-")?.parse().ok()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartPayload {
    pub session_id: u64,
    /// This overlay's window label; pages echo it when reporting selections.
    pub label: String,
    /// This display's global origin (CSS, y down from the main display's
    /// top-left): display-local + origin = desktop coordinates.
    pub x: f64,
    pub y: f64,
    pub monitor_id: u32,
    pub mode: Mode,
    /// Physical pixels per CSS pixel.
    pub scale: f64,
    pub width: f64,
    pub height: f64,
    /// Windows in z-order (front first), local to this monitor.
    pub windows: Vec<WinRect>,
}

pub(crate) fn payload_for(session_id: u64, mode: Mode, frame: &Frame) -> StartPayload {
    StartPayload {
        session_id,
        label: overlay_label(frame.monitor.id),
        x: frame.monitor.rect.x,
        y: frame.monitor.rect.y,
        monitor_id: frame.monitor.id,
        mode,
        scale: frame.scale(),
        width: frame.monitor.rect.w,
        height: frame.monitor.rect.h,
        windows: frame.windows.clone(),
    }
}

/// What an overlay window needs to know. Offered on demand because an event
/// fired before a freshly created page finished loading would be lost.
pub fn start_payload(app: &AppHandle, monitor_id: u32) -> Option<StartPayload> {
    let state = app.state::<AppState>();
    let session = lock(&state.session);
    let session = session.as_ref()?;
    let frame = session.frames.iter().find(|f| f.monitor.id == monitor_id)?;
    Some(payload_for(session.id, session.mode, frame))
}

pub fn is_active(app: &AppHandle) -> bool {
    lock(&app.state::<AppState>().session).is_some()
}

/// A cheap clone of the frozen frame for `monitor_id` in the active session.
pub fn frame(app: &AppHandle, monitor_id: u32) -> Option<Frame> {
    lock(&app.state::<AppState>().session)
        .as_ref()?
        .frames
        .iter()
        .find(|f| f.monitor.id == monitor_id)
        .cloned()
}

/// A cheap clone of the composited desktop (every display in one frame).
pub fn desktop_frame(app: &AppHandle) -> Option<Frame> {
    let state = app.state::<AppState>();
    let (session_id, frames) = {
        let guard = lock(&state.session);
        let session = guard.as_ref()?;
        if let Some(desktop) = &session.desktop {
            return Some(desktop.clone());
        }
        (session.id, session.frames.clone())
    };
    let desktop = capture::union_frame(&frames)?;
    let mut guard = lock(&state.session);
    if let Some(session) = guard.as_mut() {
        if session.id == session_id {
            session.desktop = Some(desktop.clone());
        }
    }
    Some(desktop)
}

/// Convert a display-local selection into desktop coordinates.
pub fn desktop_rect(app: &AppHandle, label: &str, local: &Rect) -> Option<Rect> {
    let monitor_id = monitor_id_from_label(label)?;
    let frame = frame(app, monitor_id)?;
    Some(Rect::new(local.x + frame.monitor.rect.x, local.y + frame.monitor.rect.y, local.w, local.h))
}

/// Relay a page's selection rectangle to every overlay page.
pub fn broadcast_selection(app: &AppHandle, rect: Option<Rect>, active: &str) {
    let _ = app.emit("selection-update", serde_json::json!({ "rect": rect, "active": active }));
}

/// Id of the capture on screen.
pub fn session_id(app: &AppHandle) -> Option<u64> {
    lock(&app.state::<AppState>().session).as_ref().map(|s| s.id)
}

pub(crate) fn alert(app: &AppHandle, title: &str, message: String) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    app.dialog().message(message).title(title).kind(MessageDialogKind::Error).show(|_| {});
}

/// Bind the global hotkeys from the current settings, replacing old bindings.
pub fn register_hotkeys(app: &AppHandle) -> Result<(), String> {
    let settings = lock(&app.state::<AppState>().settings).clone();
    app.global_shortcut().unregister_all().map_err(|e| format!("重置快捷键失败：{e}"))?;
    let bindings = [
        (Mode::Shot, settings.hotkeys.shot),
        (Mode::Ocr, settings.hotkeys.ocr),
        (Mode::Translate, settings.hotkeys.translate),
    ];
    let mut failures = Vec::new();
    for (mode, combo) in bindings {
        if combo.trim().is_empty() {
            continue;
        }
        let registered = app
            .global_shortcut()
            .on_shortcut(combo.as_str(), move |app, _shortcut, event| {
                if event.state() == ShortcutState::Pressed {
                    start(app, mode);
                }
            })
            .map_err(|e| e.to_string());
        if let Err(e) = registered {
            failures.push(format!("{}「{combo}」：{e}", mode.label()));
        }
    }
    let pin_combo = settings.hotkeys.pin;
    if !pin_combo.trim().is_empty() {
        let registered = app
            .global_shortcut()
            .on_shortcut(pin_combo.as_str(), move |app, _shortcut, event| {
                if event.state() == ShortcutState::Pressed {
                    crate::pin::pin_clipboard(app);
                }
            })
            .map_err(|e| e.to_string());
        if let Err(e) = registered {
            failures.push(format!("剪贴板贴图「{pin_combo}」：{e}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("快捷键已被其他应用占用，对应功能无法使用：\n{}", failures.join("\n")))
    }
}

pub(crate) struct Zoomed {
    pub monitor_id: u32,
    pub monitor_rect: Rect,
    /// Output pixels; a square of `side * side * 4` bytes (RGBA8).
    pub pixels: Vec<u8>,
    pub side: u32,
    /// RGB of the pixel under the cursor.
    pub picked: [u8; 3],
    #[allow(dead_code)]
    pub scale: f64,
}

/// Read what the magnifier should show. Pure pixel work, kept separate from
/// native UI updates so the session lock is not held across them.
pub(crate) fn zoom_at_cursor(gx: f64, gy: f64, session: &Session) -> Option<Zoomed> {
    let frame = session.frames.iter().find(|f| f.monitor.rect.contains(gx, gy))?;
    let s = frame.scale();
    let (w, h) = (frame.width as i32, frame.height as i32);
    if w <= MAG_HALF * 2 || h <= MAG_HALF * 2 {
        return None;
    }
    let clamp_px = |v: f64, max: i32| (v.round() as i32).clamp(0, max - 1);
    let (px, py) = (
        clamp_px((gx - frame.monitor.rect.x) * s, w),
        clamp_px((gy - frame.monitor.rect.y) * s, h),
    );
    let half = MAG_HALF as usize;
    let patch = half * 2 + 1;
    let (cx, cy) = (
        px.clamp(MAG_HALF, w - MAG_HALF - 1) as usize,
        py.clamp(MAG_HALF, h - MAG_HALF - 1) as usize,
    );
    let side = (((MAG_CSS * s).round() as usize) / patch).max(1) * patch;
    let pixels = capture::render_magnifier(&frame.rgba, frame.width, cx, cy, half, side)?;
    let at = (py as usize * frame.width + px as usize) * 4;
    Some(Zoomed {
        monitor_id: frame.monitor.id,
        monitor_rect: frame.monitor.rect,
        pixels,
        side: side as u32,
        picked: [frame.rgba[at], frame.rgba[at + 1], frame.rgba[at + 2]],
        scale: s,
    })
}

/// Place the result window just below the selection, above it when there is
/// no room, always fully inside the monitor.
pub(crate) fn result_frame(anchor: Option<(u32, Rect)>) -> Rect {
    let (w, h) = RESULT_SIZE;
    let monitors = capture::active_displays();
    let Some((anchor_id, sel)) = anchor else {
        return monitors
            .first()
            .map(|m| Rect::new(m.rect.center().0 - w / 2.0, m.rect.center().1 - h / 2.0, w, h))
            .unwrap_or(Rect::new(100.0, 100.0, w, h));
    };
    let Some(monitor) = monitors.iter().find(|m| m.id == anchor_id).or_else(|| monitors.first()) else {
        return Rect::new(sel.x, sel.y, w, h);
    };
    let r = monitor.rect;
    let x = sel.x.clamp(r.x + 8.0, (r.right() - w - 8.0).max(r.x + 8.0));
    let y = if sel.bottom() + 8.0 + h <= r.bottom() {
        sel.bottom() + 8.0
    } else if sel.y - 8.0 - h >= r.y {
        sel.y - 8.0 - h
    } else {
        sel.y.clamp(r.y + 8.0, (r.bottom() - h - 8.0).max(r.y + 8.0))
    };
    Rect::new(x, y, w, h)
}
