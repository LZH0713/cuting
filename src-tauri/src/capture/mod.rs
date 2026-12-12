//! Cross-platform screen capture abstractions, pixel utilities, and PNG
//! encoding/decoding. Platform implementations live in `macos.rs` and
//! `windows.rs`.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

use std::sync::Arc;

use crate::geo::{MonitorInfo, Rect, WinRect};
use crate::mem::PixelBuf;

/// Rectangle in physical pixels, inside a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// One frozen display: the pixels, plus what was on top of them.
#[derive(Clone)]
pub struct Frame {
    pub monitor: MonitorInfo,
    /// Physical pixel size; `rgba` is top-down with a stride of `width * 4`.
    pub width: usize,
    pub height: usize,
    pub rgba: Arc<PixelBuf>,
    /// On-screen windows in z-order (front first), local to this monitor.
    pub windows: Vec<WinRect>,
    #[allow(dead_code)]
    pub(crate) image: SendImage,
}

impl Frame {
    /// A frame from pixels we already have (tests, previews).
    pub fn from_rgba(monitor: MonitorInfo, width: usize, height: usize, rgba: impl Into<PixelBuf>) -> Self {
        let rgba = Arc::new(rgba.into());
        let image = rgba_buf_to_image(rgba.clone(), width as u32, height as u32).expect("valid RGBA buffer");
        Self {
            monitor,
            width,
            height,
            rgba,
            windows: Vec::new(),
            image: SendImage::new(image),
        }
    }

    pub fn scale(&self) -> f64 {
        self.width as f64 / self.monitor.rect.w.max(1.0)
    }

    /// Convert a monitor-local logical rect into a clamped physical-pixel rect.
    pub fn to_pixels(&self, sel: &Rect) -> Option<IRect> {
        let s = self.scale();
        let (w, h) = (self.width as f64, self.height as f64);
        let x0 = (sel.x * s).round().clamp(0.0, w);
        let y0 = (sel.y * s).round().clamp(0.0, h);
        let x1 = (sel.right() * s).round().clamp(0.0, w);
        let y1 = (sel.bottom() * s).round().clamp(0.0, h);
        let r = IRect { x: x0 as i32, y: y0 as i32, w: (x1 - x0) as i32, h: (y1 - y0) as i32 };
        (r.w >= 1 && r.h >= 1).then_some(r)
    }

    pub fn crop_rgba(&self, r: &IRect) -> PixelBuf {
        let mut out = PixelBuf::zeroed((r.w * r.h * 4) as usize);
        let stride = self.width * 4;
        for row in 0..r.h as usize {
            let src = (r.y as usize + row) * stride + r.x as usize * 4;
            let dst = row * r.w as usize * 4;
            out[dst..dst + r.w as usize * 4].copy_from_slice(&self.rgba[src..src + r.w as usize * 4]);
        }
        out
    }

    /// Crop straight from the captured image (no re-encoding, color space kept on macOS).
    pub fn crop_image(&self, r: &IRect) -> Option<PlatformImage> {
        crop_platform_image(self, r)
    }

    /// The captured platform image itself, for callers that use it directly.
    #[cfg(target_os = "macos")]
    pub fn cg_image(&self) -> PlatformImage {
        self.image.get()
    }
}

/// Copy a 32-bit pixel buffer into a plain RGBA8 buffer with alpha forced to 255.
///
/// Channel positions are specialized via const generics so LLVM emits SIMD
/// vector instructions instead of scalar runtime-indexed loads.
pub(crate) fn swizzle_rows<const R: usize, const G: usize, const B: usize>(
    src: &[u8],
    dst: &mut [u8],
    w: usize,
    h: usize,
    bpr: usize,
) {
    let row_bytes = w * 4;
    for y in 0..h {
        let row = &src[y * bpr..y * bpr + row_bytes];
        let out_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        for (s, d) in row.chunks_exact(4).zip(out_row.chunks_exact_mut(4)) {
            d[0] = s[R];
            d[1] = s[G];
            d[2] = s[B];
            d[3] = 255;
        }
    }
}

/// Encode RGBA8 pixels as PNG. `pixels_per_point` is written as the PNG pixel
/// density so HiDPI screenshots keep their on-screen size when placed into
/// documents (chat apps ignore it and paste at pixel size, which is also fine).
pub fn encode_png(rgba: &[u8], width: u32, height: u32, pixels_per_point: f64) -> Result<Vec<u8>, String> {
    let estimated = (width as usize).saturating_mul(height as usize) / 2;
    let mut out = Vec::with_capacity(estimated.clamp(4096, 16 * 1024 * 1024));
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    #[cfg(target_os = "windows")]
    let base_dpi = 96.0;
    #[cfg(not(target_os = "windows"))]
    let base_dpi = 72.0;
    let per_meter = (pixels_per_point * base_dpi / 0.0254).round() as u32;
    if per_meter > 0 {
        encoder.set_pixel_dims(Some(png::PixelDimensions { xppu: per_meter, yppu: per_meter, unit: png::Unit::Meter }));
    }
    let mut writer = encoder.write_header().map_err(|e| format!("PNG 编码失败：{e}"))?;
    writer.write_image_data(rgba).map_err(|e| format!("PNG 编码失败：{e}"))?;
    drop(writer);
    Ok(out)
}

/// Decode a PNG file into RGBA8 (`PixelBuf`, backed by OS virtual pages for
/// large layers such as full-screen annotations or clipboard PNGs).
pub fn decode_png(bytes: &[u8]) -> Result<(u32, u32, PixelBuf), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().map_err(|e| format!("PNG 解码失败：{e}"))?;
    let mut buf = PixelBuf::zeroed(reader.output_buffer_size().unwrap_or(0));
    let info = reader.next_frame(&mut buf).map_err(|e| format!("PNG 解码失败：{e}"))?;
    let (w, h) = (info.width, info.height);
    let len = w as usize * h as usize * 4;
    let rgba = match (info.color_type, info.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => {
            buf.truncate(len);
            buf
        }
        (png::ColorType::Rgb, png::BitDepth::Eight) => {
            let mut out = PixelBuf::zeroed(len);
            for (src, dst) in buf[..w as usize * h as usize * 3]
                .chunks_exact(3)
                .zip(out.chunks_exact_mut(4))
            {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = 255;
            }
            out
        }
        (png::ColorType::Grayscale, png::BitDepth::Eight) => {
            let mut out = PixelBuf::zeroed(len);
            for (&g, dst) in buf[..w as usize * h as usize].iter().zip(out.chunks_exact_mut(4)) {
                dst.copy_from_slice(&[g, g, g, 255]);
            }
            out
        }
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => {
            let mut out = PixelBuf::zeroed(len);
            for (src, dst) in buf[..w as usize * h as usize * 2]
                .chunks_exact(2)
                .zip(out.chunks_exact_mut(4))
            {
                dst.copy_from_slice(&[src[0], src[0], src[0], src[1]]);
            }
            out
        }
        _ => return Err(format!("不支持的 PNG 格式：{:?} / {:?}", info.color_type, info.bit_depth)),
    };
    Ok((w, h, rgba))
}

/// Alpha-composite a transparent annotation layer over an opaque screenshot
/// crop (both RGBA8, identical dimensions), with straight src-over maths:
/// out = over·a + base·(1−a). The web layer renders the annotations, so the
/// pixels the user drew are exactly the pixels that get copied or saved.
pub fn composite_overlay(base: &[u8], over: &[u8]) -> Result<PixelBuf, String> {
    if base.len() != over.len() {
        return Err(format!("标注图层与截图尺寸不匹配（{} vs {} 字节）", over.len(), base.len()));
    }
    let mut out = PixelBuf::from_slice(base);
    for (dst, src) in out.chunks_exact_mut(4).zip(over.chunks_exact(4)) {
        let a = src[3] as u32;
        if a == 0 {
            continue;
        }
        if a == 255 {
            dst.copy_from_slice(src);
            continue;
        }
        for c in 0..3 {
            let blended = src[c] as u32 * a + dst[c] as u32 * (255 - a) + 127;
            dst[c] = (blended / 255) as u8;
        }
    }
    Ok(out)
}

/// Shrink RGBA8 by an integer factor with box averaging (for previews).
pub fn downscale_rgba(rgba: &[u8], width: u32, height: u32, factor: u32) -> (u32, u32, Vec<u8>) {
    if factor <= 1 || width < factor || height < factor {
        return (width, height, rgba.to_vec());
    }
    let (fw, fh) = (width / factor, height / factor);
    let mut out = Vec::with_capacity((fw * fh * 4) as usize);
    for y in 0..fh {
        for x in 0..fw {
            let mut sum = [0u32; 4];
            for dy in 0..factor {
                let row = ((y * factor + dy) * width) as usize;
                for dx in 0..factor {
                    let i = (row + (x * factor + dx) as usize) * 4;
                    for c in 0..4 {
                        sum[c] += rgba[i + c] as u32;
                    }
                }
            }
            let n = factor * factor;
            out.extend(sum.map(|v| (v / n) as u8));
        }
    }
    (fw, fh, out)
}

/// Nearest-neighbour zoom of the `(2 * half + 1)`-pixel patch around
/// `(cx, cy)`, for the magnifier. Inverted-colour crosshair lines stop at the
/// picked pixel and a one-pixel box marks it, so it stays fully visible.
pub fn render_magnifier(
    rgba: &[u8],
    width: usize,
    cx: usize,
    cy: usize,
    half: usize,
    side_px: usize,
) -> Option<Vec<u8>> {
    let patch = half * 2 + 1;
    if side_px % patch != 0 || cx < half || cy < half {
        return None;
    }
    let block = side_px / patch;
    let mut out = vec![0u8; side_px * side_px * 4];
    for by in 0..patch {
        for bx in 0..patch {
            let src = ((cy - half + by) * width + (cx - half + bx)) * 4;
            for ry in 0..block {
                let row = ((by * block + ry) * side_px + bx * block) * 4;
                for rx in 0..block {
                    let dst = row + rx * 4;
                    out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
                }
            }
        }
    }
    let mut invert = |x: usize, y: usize| {
        let i = (y * side_px + x) * 4;
        out[i] = 255 - out[i];
        out[i + 1] = 255 - out[i + 1];
        out[i + 2] = 255 - out[i + 2];
    };
    let mid = half * block + block / 2;
    let (x0, x1) = (half * block, (half + 1) * block - 1);
    for i in 0..side_px {
        if !(x0..=x1).contains(&i) {
            invert(mid, i);
            invert(i, mid);
        }
        invert(i, x0);
        invert(i, x1);
        invert(x0, i);
        invert(x1, i);
    }
    Some(out)
}

/// One frame covering the bounding box of every display, so a selection can
/// span displays. Regions that belong to no display — the gap between two
/// screens — are filled dark. Frames are resampled to the highest scale;
/// single-scale setups pay nothing.
pub fn union_frame(frames: &[Frame]) -> Option<Frame> {
    if frames.len() == 1 {
        return Some(frames[0].clone());
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut max_scale = f64::MIN;
    for frame in frames {
        x0 = x0.min(frame.monitor.rect.x);
        y0 = y0.min(frame.monitor.rect.y);
        x1 = x1.max(frame.monitor.rect.right());
        y1 = y1.max(frame.monitor.rect.bottom());
        max_scale = max_scale.max(frame.scale());
    }
    if frames.is_empty() || !(x1 > x0 && y1 > y0) || max_scale <= 0.0 {
        return None;
    }
    let union = Rect::new(x0, y0, x1 - x0, y1 - y0);
    let width = (union.w * max_scale).round() as usize;
    let height = (union.h * max_scale).round() as usize;
    let mut rgba = PixelBuf::zeroed(width * height * 4);
    for chunk in rgba.chunks_exact_mut(4) {
        chunk.copy_from_slice(&[26, 26, 26, 255]);
    }
    for frame in frames {
        let factor = max_scale / frame.scale();
        let inv_factor = 1.0 / factor;
        let (fw, fh) = (frame.width, frame.height);
        let (w, h) = ((fw as f64 * factor).round() as usize, (fh as f64 * factor).round() as usize);
        let ox = ((frame.monitor.rect.x - union.x) * max_scale).round() as usize;
        let oy = ((frame.monitor.rect.y - union.y) * max_scale).round() as usize;
        let rows = h.min(height.saturating_sub(oy));
        let cols = w.min(width.saturating_sub(ox));
        for row in 0..rows {
            let dst_start = ((oy + row) * width + ox) * 4;
            let len = cols * 4;
            if factor == 1.0 {
                let src_start = row * fw * 4;
                rgba[dst_start..dst_start + len].copy_from_slice(&frame.rgba[src_start..src_start + len]);
            } else {
                let sy = ((row as f64 * inv_factor) as usize).min(fh - 1);
                let src_row = sy * fw;
                for (dx, slot) in rgba[dst_start..dst_start + len].chunks_exact_mut(4).enumerate() {
                    let sx = ((dx as f64 * inv_factor) as usize).min(fw - 1);
                    let src = (src_row + sx) * 4;
                    slot.copy_from_slice(&frame.rgba[src..src + 4]);
                }
            }
        }
    }
    let windows: Vec<WinRect> = frames
        .iter()
        .flat_map(|f| {
            f.windows.iter().map(|w| WinRect {
                id: w.id,
                layer: w.layer,
                pid: w.pid,
                rect: Rect::new(
                    w.rect.x + f.monitor.rect.x - union.x,
                    w.rect.y + f.monitor.rect.y - union.y,
                    w.rect.w,
                    w.rect.h,
                ),
            })
        })
        .collect();
    let monitor = MonitorInfo {
        id: 0,
        rect: union,
        scale: max_scale,
        pixel_width: width as u32,
        pixel_height: height as u32,
        is_main: true,
    };
    let mut frame = Frame::from_rgba(monitor, width, height, rgba);
    frame.windows = windows;
    Some(frame)
}

#[cfg(test)]
pub(crate) fn test_frame(w: usize, h: usize, logical_w: f64, logical_h: f64) -> Frame {
    let monitor = MonitorInfo {
        id: 1,
        rect: Rect::new(10.0, 20.0, logical_w, logical_h),
        scale: w as f64 / logical_w,
        pixel_width: w as u32,
        pixel_height: h as u32,
        is_main: true,
    };
    Frame::from_rgba(monitor, w, h, (0..w * h * 4).map(|i| i as u8).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnifier_zooms_and_marks_the_center_pixel() {
        let rgba: Vec<u8> = (0..9 * 4).map(|i| i as u8).collect();
        let out = render_magnifier(&rgba, 3, 1, 1, 1, 9).unwrap();
        assert_eq!(out.len(), 9 * 9 * 4);
        let px = |x: usize, y: usize| &out[(y * 9 + x) * 4..(y * 9 + x) * 4 + 3];
        assert_eq!(px(0, 0), &[0, 1, 2]);
        assert_eq!(px(8, 8), &[32, 33, 34]);
        assert_eq!(px(4, 4), &[16, 17, 18]);
        assert_eq!(px(4, 3), &[239, 238, 237]);
        assert_eq!(px(4, 0), &[251, 250, 249]);
        assert!(render_magnifier(&rgba, 3, 0, 1, 1, 9).is_none());
        assert!(render_magnifier(&rgba, 3, 1, 1, 1, 8).is_none());
    }

    #[test]
    fn logical_rect_maps_to_pixels() {
        let frame = test_frame(200, 100, 100.0, 50.0);
        let px = frame.to_pixels(&Rect::new(5.0, 5.0, 10.0, 10.0)).unwrap();
        assert_eq!(px, IRect { x: 10, y: 10, w: 20, h: 20 });
        let px = frame.to_pixels(&Rect::new(90.0, 40.0, 500.0, 500.0)).unwrap();
        assert_eq!(px, IRect { x: 180, y: 80, w: 20, h: 20 });
        assert_eq!(frame.to_pixels(&Rect::new(200.0, 0.0, 10.0, 10.0)), None);
        let crop = frame.crop_rgba(&IRect { x: 199, y: 1, w: 1, h: 1 });
        let i = ((1 * 200 + 199) * 4) as u8;
        assert_eq!(crop, vec![i, i.wrapping_add(1), i.wrapping_add(2), i.wrapping_add(3)]);
    }

    #[test]
    fn png_round_trip_keeps_pixels() {
        let rgba: Vec<u8> = (0..16 * 16 * 4).map(|i| (i * 7 % 251) as u8).collect();
        let png = encode_png(&rgba, 16, 16, 2.0).unwrap();
        let (w, h, back) = decode_png(&png).unwrap();
        assert_eq!((w, h), (16, 16));
        assert_eq!(back, rgba);
    }

    #[test]
    fn downscale_averages_blocks() {
        let rgba: Vec<u8> = (0..4 * 2 * 4).map(|i| i as u8).collect();
        let (w, h, out) = downscale_rgba(&rgba, 4, 2, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(out[0], 10);
    }

    #[test]
    fn annotation_composite_blends_by_alpha() {
        let base = [10, 20, 30, 255, 200, 150, 100, 255, 1, 2, 3, 255];
        let over = [0, 0, 0, 0, 255, 0, 0, 255, 90, 90, 90, 128];
        assert!(composite_overlay(&base, &over[..4]).is_err());
        let out = composite_overlay(&base, &over).unwrap();
        assert_eq!(&out[0..4], &[10, 20, 30, 255]);
        assert_eq!(&out[4..8], &[255, 0, 0, 255]);
        assert_eq!(out[8], ((90 * 128 + 1 * 127 + 127) / 255) as u8);
        assert_eq!(out[11], 255);
    }

    #[test]
    fn swizzle_rows_handles_all_orders_and_padded_stride() {
        let src = [
            10, 20, 30, 40, 50, 60, 70, 80, 99, 99, 99, 99,
            11, 22, 33, 44, 55, 66, 77, 88, 99, 99, 99, 99,
        ];
        let mut out = vec![0u8; 2 * 2 * 4];
        swizzle_rows::<2, 1, 0>(&src, &mut out, 2, 2, 12);
        assert_eq!(
            out,
            vec![
                30, 20, 10, 255, 70, 60, 50, 255,
                33, 22, 11, 255, 77, 66, 55, 255,
            ]
        );
        swizzle_rows::<0, 1, 2>(&src, &mut out, 2, 2, 12);
        assert_eq!(&out[0..4], &[10, 20, 30, 255]);
        swizzle_rows::<1, 2, 3>(&src, &mut out, 2, 2, 12);
        assert_eq!(&out[0..4], &[20, 30, 40, 255]);
        swizzle_rows::<3, 2, 1>(&src, &mut out, 2, 2, 12);
        assert_eq!(&out[0..4], &[40, 30, 20, 255]);
    }

    #[test]
    fn union_frame_zero_copy_single_and_composites_mixed_scale() {
        let single = test_frame(16, 12, 8.0, 6.0);
        let u = union_frame(std::slice::from_ref(&single)).unwrap();
        assert!(Arc::ptr_eq(&single.rgba, &u.rgba));
        assert_eq!((u.width, u.height), (16, 12));

        let m1 = MonitorInfo {
            id: 1,
            rect: Rect::new(0.0, 0.0, 4.0, 4.0),
            scale: 2.0,
            pixel_width: 8,
            pixel_height: 8,
            is_main: true,
        };
        let f1 = Frame::from_rgba(m1, 8, 8, [200, 10, 20, 255].repeat(64));
        let m2 = MonitorInfo {
            id: 2,
            rect: Rect::new(6.0, 0.0, 4.0, 4.0),
            scale: 1.0,
            pixel_width: 4,
            pixel_height: 4,
            is_main: false,
        };
        let f2 = Frame::from_rgba(m2, 4, 4, [10, 20, 220, 255].repeat(16));
        let u2 = union_frame(&[f1, f2]).unwrap();
        assert_eq!((u2.width, u2.height), (20, 8));
        let px = |x: usize, y: usize| &u2.rgba[(y * u2.width + x) * 4..(y * u2.width + x) * 4 + 4];
        assert_eq!(px(0, 0), &[200, 10, 20, 255]);
        assert_eq!(px(9, 4), &[26, 26, 26, 255]);
        assert_eq!(px(15, 7), &[10, 20, 220, 255]);
    }
}
