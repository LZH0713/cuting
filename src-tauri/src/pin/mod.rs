//! Pure native floating pinned-image windows ("贴图 / 盯图"), shared state and
//! pixel math. Native AppKit (`macos.rs`) and Win32 (`windows.rs`) renderers
//! run with zero WebView overhead per pin.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::capture;
use crate::clipboard;
use crate::clog;
use crate::geo::Rect;
use crate::mem::PixelBuf;
use crate::util::{file_stamp, lock};
use crate::AppState;

pub(crate) const MIN_ZOOM: f64 = 0.1;
pub(crate) const MAX_ZOOM: f64 = 6.0;
pub(crate) const MIN_SHORT_EDGE: f64 = 28.0;
pub(crate) const MIN_LONG_EDGE: f64 = 48.0;
pub(crate) const MAX_EDGE: f64 = 4096.0;
pub(crate) const MIN_OPACITY: f64 = 0.15;
pub(crate) const FOLD_BOX: f64 = 96.0;
pub(crate) const FOLD_MIN_EDGE: f64 = 40.0;

pub(crate) const RESIZE_HIT: f64 = 18.0;
pub(crate) const BAR_BTN: f64 = 24.0;
pub(crate) const BAR_GAP: f64 = 2.0;
pub(crate) const BAR_PAD: f64 = 3.0;
pub(crate) const BAR_MARGIN: f64 = 6.0;

// Shared tags for floating action buttons and native context menus.
pub(crate) const ACT_COPY: isize = 1;
pub(crate) const ACT_SAVE: isize = 2;
pub(crate) const ACT_OCR: isize = 3;
pub(crate) const ACT_TRANSLATE: isize = 4;
pub(crate) const ACT_ROTATE: isize = 5;
pub(crate) const ACT_FLIP_H: isize = 6;
pub(crate) const ACT_SHADOW: isize = 7;
pub(crate) const ACT_FOLD: isize = 8;
pub(crate) const ACT_PASSTHROUGH: isize = 9;
pub(crate) const ACT_CLOSE: isize = 10;
pub(crate) const ACT_CLOSE_ALL: isize = 11;
pub(crate) const ACT_ZOOM_BASE: isize = 1000;
pub(crate) const ACT_OPACITY_BASE: isize = 2000;

pub(crate) static NEXT_PIN: AtomicU64 = AtomicU64::new(1);

/// Persistent state for one live pinned window.
pub struct PinData {
    pub label: String,
    /// Original unrotated RGBA8 pixels.
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<PixelBuf>,
    /// Physical pixels per logical point (e.g. 2.0 on Retina / 1.5 at 150% DPI).
    pub scale: f64,
    /// Current zoom factor (1.0 = original logical size).
    pub zoom: f64,
    /// Window alpha in `[MIN_OPACITY, 1.0]`.
    pub opacity: f64,
    /// Clockwise 90° steps: 0, 1, 2, 3.
    pub rotation: u8,
    pub flipped_h: bool,
    pub shadow: bool,
    pub folded: bool,
    /// Window rect right before folding, restored on unfold.
    pub unfolded_rect: Option<Rect>,
    pub click_through: bool,
}

impl PinData {
    pub fn base_logical_size(&self) -> (f64, f64) {
        logical_base_size(self.width, self.height, self.scale, self.rotation)
    }

    pub fn display_size(&self) -> (f64, f64) {
        let (bw, bh) = self.base_logical_size();
        if self.folded {
            folded_size(bw, bh)
        } else {
            (bw * self.zoom, bh * self.zoom)
        }
    }

    pub fn info(&self) -> PinInfo {
        let (dw, dh) = self.display_size();
        let (pw, ph) = if self.rotation % 2 == 1 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        PinInfo {
            label: self.label.clone(),
            width_px: pw,
            height_px: ph,
            display_w: dw,
            display_h: dh,
            zoom: self.zoom,
            opacity: self.opacity,
            rotation: self.rotation,
            flipped_h: self.flipped_h,
            shadow: self.shadow,
            folded: self.folded,
            click_through: self.click_through,
        }
    }

    /// Current pixels after rotation/flip. Zero-copy when unrotated and unflipped!
    pub fn transformed_rgba(&self) -> (u32, u32, Arc<PixelBuf>) {
        if self.rotation % 4 == 0 && !self.flipped_h {
            return (self.width, self.height, self.rgba.clone());
        }
        let (w, h, buf) = transform_rgba(&self.rgba, self.width, self.height, self.rotation, self.flipped_h);
        (w, h, Arc::new(buf))
    }
}

#[derive(Default)]
pub struct Store {
    pub entries: HashMap<String, PinData>,
    pub all_hidden: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PinInfo {
    pub label: String,
    pub width_px: u32,
    pub height_px: u32,
    pub display_w: f64,
    pub display_h: f64,
    pub zoom: f64,
    pub opacity: f64,
    pub rotation: u8,
    pub flipped_h: bool,
    pub shadow: bool,
    pub folded: bool,
    pub click_through: bool,
}

// --------------------------------------------------------------- pure helpers

pub fn logical_base_size(width: u32, height: u32, scale: f64, rotation: u8) -> (f64, f64) {
    let s = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let (pw, ph) = if rotation % 2 == 1 { (height, width) } else { (width, height) };
    ((pw as f64 / s).max(1.0), (ph as f64 / s).max(1.0))
}

pub fn clamp_zoom(zoom: f64, base_w: f64, base_h: f64) -> f64 {
    if !zoom.is_finite() || zoom <= 0.0 {
        return 1.0;
    }
    let bw = base_w.max(1.0);
    let bh = base_h.max(1.0);
    let min_by_short = MIN_SHORT_EDGE / bw.min(bh);
    let min_by_long = MIN_LONG_EDGE / bw.max(bh);
    let lo = MIN_ZOOM.max(min_by_short.min(1.0)).max(min_by_long.min(1.0));
    let max_by_edge = MAX_EDGE / bw.max(bh);
    let hi = MAX_ZOOM.min(max_by_edge).max(lo);
    zoom.clamp(lo, hi)
}

pub fn clamp_opacity(opacity: f64) -> f64 {
    if !opacity.is_finite() {
        return 1.0;
    }
    opacity.clamp(MIN_OPACITY, 1.0)
}

pub fn folded_size(base_w: f64, base_h: f64) -> (f64, f64) {
    let bw = base_w.max(1.0);
    let bh = base_h.max(1.0);
    let scale = (FOLD_BOX / bw.max(bh)).min(1.0);
    let mut w = (bw * scale).round();
    let mut h = (bh * scale).round();
    if w < FOLD_MIN_EDGE && h < FOLD_MIN_EDGE {
        let up = FOLD_MIN_EDGE / w.max(h).max(1.0);
        w = (w * up).round();
        h = (h * up).round();
    }
    (w.max(MIN_SHORT_EDGE), h.max(MIN_SHORT_EDGE))
}

pub fn zoom_frame_around(current: Rect, new_w: f64, new_h: f64, anchor_rel: (f64, f64)) -> Rect {
    let rx = anchor_rel.0.clamp(0.0, 1.0);
    let ry = anchor_rel.1.clamp(0.0, 1.0);
    let anchor_x = current.x + current.w * rx;
    let anchor_y = current.y + current.h * ry;
    Rect::new(anchor_x - new_w * rx, anchor_y - new_h * ry, new_w, new_h)
}

pub fn fit_initial_rect(base_w: f64, base_h: f64, monitor: Rect, existing_count: usize) -> (Rect, f64) {
    let bw = base_w.max(1.0);
    let bh = base_h.max(1.0);
    let max_w = (monitor.w * 0.8).max(120.0);
    let max_h = (monitor.h * 0.8).max(120.0);
    let fit = (max_w / bw).min(max_h / bh).min(1.0);
    let zoom = clamp_zoom(fit, bw, bh);
    let w = (bw * zoom).round().max(1.0);
    let h = (bh * zoom).round().max(1.0);
    let step = (existing_count % 8) as f64 * 24.0;
    let cx = monitor.x + (monitor.w - w) / 2.0 + step;
    let cy = monitor.y + (monitor.h - h) / 2.0 + step;
    let x = cx.clamp(monitor.x + 8.0, (monitor.right() - w - 8.0).max(monitor.x + 8.0));
    let y = cy.clamp(monitor.y + 8.0, (monitor.bottom() - h - 8.0).max(monitor.y + 8.0));
    (Rect::new(x, y, w, h), zoom)
}

/// Lossless pixel rotation (clockwise `rotation * 90°`) followed by optional
/// horizontal flip.
pub fn transform_rgba(rgba: &[u8], w: u32, h: u32, rotation: u8, flipped_h: bool) -> (u32, u32, PixelBuf) {
    let rot = rotation % 4;
    let (w_us, h_us) = (w as usize, h as usize);
    if w_us == 0 || h_us == 0 || rgba.len() < w_us * h_us * 4 {
        return (w, h, PixelBuf::from_slice(rgba));
    }
    if rot == 0 && !flipped_h {
        return (w, h, PixelBuf::from_slice(rgba));
    }
    let (out_w, out_h) = if rot % 2 == 1 { (h_us, w_us) } else { (w_us, h_us) };
    let mut out = PixelBuf::zeroed(out_w * out_h * 4);
    for sy in 0..h_us {
        for sx in 0..w_us {
            let (mut dx, dy) = match rot {
                0 => (sx, sy),
                1 => (h_us - 1 - sy, sx),
                2 => (w_us - 1 - sx, h_us - 1 - sy),
                _ => (sy, w_us - 1 - sx),
            };
            if flipped_h {
                dx = out_w - 1 - dx;
            }
            let src = (sy * w_us + sx) * 4;
            let dst = (dy * out_w + dx) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    (out_w as u32, out_h as u32, out)
}

pub(crate) fn with_store<R>(app: &AppHandle, f: impl FnOnce(&mut Store) -> R) -> R {
    let state = app.state::<AppState>();
    let mut store = lock(&state.pins);
    f(&mut store)
}

/// Tray menu summary: `(count, all_hidden, any_click_through)`.
pub fn summary(app: &AppHandle) -> (usize, bool, bool) {
    with_store(app, |store| {
        let count = store.entries.len();
        let any_ct = store.entries.values().any(|p| p.click_through);
        (count, store.all_hidden, any_ct)
    })
}

pub fn info(app: &AppHandle, label: &str) -> Option<PinInfo> {
    with_store(app, |store| store.entries.get(label).map(PinData::info))
}

pub fn copy_pin(app: &AppHandle, label: &str) -> Result<(), String> {
    let (pw, ph, scale, rgba) = with_store(app, |store| {
        let entry = store.entries.get(label).ok_or("贴图不存在")?;
        let (pw, ph, rgba) = entry.transformed_rgba();
        Ok::<_, String>((pw, ph, entry.scale, rgba))
    })?;
    let image = capture::rgba_buf_to_image_alpha(rgba, pw, ph).ok_or("无法生成剪贴板图片")?;
    clipboard::write_image(&image, pw as f64 / scale, ph as f64 / scale)?;
    show_toast(app, label, "已复制", 1200);
    clog!("pin copied: {label} ({pw}x{ph} px)");
    Ok(())
}

pub async fn save_pin(app: &AppHandle, label: &str) -> Result<(), String> {
    let (pw, ph, scale, rgba) = with_store(app, |store| {
        let entry = store.entries.get(label).ok_or("贴图不存在")?;
        let (pw, ph, rgba) = entry.transformed_rgba();
        Ok::<_, String>((pw, ph, entry.scale, rgba))
    })?;
    let png = tauri::async_runtime::spawn_blocking(move || capture::encode_png(&rgba, pw, ph, scale))
        .await
        .map_err(|e| e.to_string())??;
    crate::commands::spawn_save_dialog(app, png, format!("贴图 {}.png", file_stamp()), None);
    Ok(())
}

pub async fn ocr_pin(app: &AppHandle, label: &str, action: &str) -> Result<(), String> {
    let (pw, ph, rgba) = with_store(app, |store| {
        let entry = store.entries.get(label).ok_or("贴图不存在")?;
        Ok::<_, String>(entry.transformed_rgba())
    })?;
    let anchor = {
        let lbl = label.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        run_on_main(app, move || {
            let _ = tx.send(current_rect(&lbl));
        });
        rx.recv().ok().flatten().map(|r| {
            let monitors = capture::active_displays();
            let (cx, cy) = r.center();
            let id = monitors
                .iter()
                .find(|m| m.rect.contains(cx, cy))
                .or_else(|| monitors.first())
                .map(|m| m.id)
                .unwrap_or(0);
            (id, r)
        })
    };
    let mode = if action == "translate" { "translate" } else { "ocr" };
    show_busy(app, label, Some("正在识别…"));
    let label_owned = label.to_string();
    let app_slow = app.clone();
    let res = crate::commands::ocr_rgba_and_show(app, rgba, pw, ph, mode, anchor, move || {
        show_busy(&app_slow, &label_owned, Some("系统识别服务响应缓慢…"));
    })
    .await;
    show_busy(app, label, None);
    if let Err(ref e) = res {
        show_toast(app, label, e, 2200);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_rgba_rotates_and_flips_losslessly() {
        let orig: Vec<u8> = (0..6u8).flat_map(|i| [i * 10, i * 20, i * 30, 255]).collect();
        let (w1, h1, r1) = transform_rgba(&orig, 2, 3, 1, false);
        assert_eq!((w1, h1), (3, 2));
        assert_eq!(&r1[0..4], &[40, 80, 120, 255]);
        assert_eq!(&r1[8..12], &[0, 0, 0, 255]);

        let mut cur = PixelBuf::from_slice(&orig);
        let (mut cw, mut ch) = (2, 3);
        for _ in 0..4 {
            let (nw, nh, next) = transform_rgba(&cur, cw, ch, 1, false);
            cw = nw;
            ch = nh;
            cur = next;
        }
        assert_eq!((cw, ch), (2, 3));
        assert_eq!(cur, orig);

        let (wf, hf, rf) = transform_rgba(&orig, 2, 3, 0, true);
        assert_eq!((wf, hf), (2, 3));
        assert_eq!(&rf[0..4], &[10, 20, 30, 255]);
        assert_eq!(&rf[4..8], &[0, 0, 0, 255]);
        let (_, _, rf2) = transform_rgba(&rf, wf, hf, 0, true);
        assert_eq!(rf2, orig);
    }

    #[test]
    fn zoom_and_opacity_clamping_keep_windows_usable() {
        assert_eq!(clamp_opacity(0.0), MIN_OPACITY);
        assert_eq!(clamp_opacity(1.5), 1.0);
        assert_eq!(clamp_opacity(f64::NAN), 1.0);

        let lo = clamp_zoom(0.01, 400.0, 200.0);
        assert!((lo * 200.0 - MIN_SHORT_EDGE).abs() < 1e-6);
        assert!((clamp_zoom(10.0, 400.0, 200.0) - MAX_ZOOM).abs() < 1e-6);
        assert!((clamp_zoom(3.0, 4000.0, 3000.0) * 4000.0 - MAX_EDGE).abs() < 1e-6);
        assert!((clamp_zoom(1.0, 20.0, 10.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn zoom_frame_around_keeps_anchor_stationary() {
        let r = Rect::new(100.0, 200.0, 200.0, 100.0);
        let c = zoom_frame_around(r, 400.0, 200.0, (0.5, 0.5));
        assert_eq!(c, Rect::new(0.0, 150.0, 400.0, 200.0));
        let tl = zoom_frame_around(r, 400.0, 200.0, (0.0, 0.0));
        assert_eq!(tl, Rect::new(100.0, 200.0, 400.0, 200.0));
        let p = zoom_frame_around(r, 300.0, 150.0, (0.25, 0.75));
        assert!((p.x + p.w * 0.25 - 150.0).abs() < 1e-6);
        assert!((p.y + p.h * 0.75 - 275.0).abs() < 1e-6);
    }

    #[test]
    fn fit_initial_rect_scales_large_images_and_cascades() {
        let mon = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let (r0, z0) = fit_initial_rect(200.0, 100.0, mon, 0);
        assert!((z0 - 1.0).abs() < 1e-6);
        assert_eq!(r0, Rect::new(400.0, 350.0, 200.0, 100.0));
        let (r1, _) = fit_initial_rect(200.0, 100.0, mon, 1);
        assert_eq!(r1, Rect::new(424.0, 374.0, 200.0, 100.0));
        let (rt, zt) = fit_initial_rect(400.0, 4000.0, mon, 0);
        assert!(rt.h <= 640.5);
        assert!((zt - 0.16).abs() < 1e-6);
    }

    #[test]
    fn folded_size_preserves_aspect_inside_box() {
        let (w, h) = folded_size(800.0, 400.0);
        assert_eq!((w, h), (96.0, 48.0));
        let (w2, h2) = folded_size(400.0, 800.0);
        assert_eq!((w2, h2), (48.0, 96.0));
    }
}
