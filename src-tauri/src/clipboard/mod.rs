//! System clipboard access for images, preserving logical screen size across
//! HiDPI / Retina displays.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{read_image, write_image};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{read_image, write_image};

use crate::mem::PixelBuf;

/// An image read from the system clipboard: RGBA8 pixels plus logical scale.
pub struct ClipboardImage {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub rgba: PixelBuf,
}

pub(crate) const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "tif", "heic", "heif", "ico", "icns",
];

/// Infer HiDPI scale from pixel size vs logical size.
pub(crate) fn inferred_scale(px_w: u32, px_h: u32, pt_w: f64, pt_h: f64) -> f64 {
    if px_w == 0 || px_h == 0 || pt_w < 1.0 || pt_h < 1.0 {
        return 1.0;
    }
    let sx = px_w as f64 / pt_w;
    let sy = px_h as f64 / pt_h;
    if (0.5..=4.0).contains(&sx) && (sx - sy).abs() < 0.15 {
        sx
    } else {
        1.0
    }
}

/// Read logical DPI scale from a PNG's `pHYs` chunk relative to `base_dpi`
/// (96 DPI on Windows, 72 DPI on macOS).
#[allow(dead_code)]
pub(crate) fn scale_from_png_phys(bytes: &[u8], base_dpi: f64) -> f64 {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let Ok(reader) = decoder.read_info() else { return 1.0 };
    let Some(dims) = reader.info().pixel_dims else { return 1.0 };
    if dims.unit != png::Unit::Meter || dims.xppu == 0 || dims.yppu == 0 {
        return 1.0;
    }
    let dpi_x = dims.xppu as f64 * 0.0254;
    let dpi_y = dims.yppu as f64 * 0.0254;
    let sx = dpi_x / base_dpi;
    let sy = dpi_y / base_dpi;
    if (0.75..=4.0).contains(&sx) && (sx - sy).abs() < 0.15 {
        sx
    } else {
        1.0
    }
}

/// Encode RGBA8 pixels into a standard Windows `CF_DIB` payload
/// (`BITMAPINFOHEADER` + bottom-up 32-bit BGRA), writing `biXPelsPerMeter` /
/// `biYPelsPerMeter` from `scale` (relative to 96 DPI) so Word/Office paste at
/// logical screen size.
#[allow(dead_code)]
pub(crate) fn encode_dib_bgra(rgba: &[u8], width: u32, height: u32, scale: f64) -> Result<Vec<u8>, String> {
    let (w, h) = (width as usize, height as usize);
    let pixel_bytes = w.checked_mul(h).and_then(|n| n.checked_mul(4)).ok_or("图片尺寸溢出")?;
    if pixel_bytes == 0 || rgba.len() < pixel_bytes {
        return Err("剪贴板图像像素无效".to_string());
    }
    let pels_per_meter = ((scale.clamp(0.5, 4.0) * 96.0) / 0.0254).round() as i32;
    let header_len = 40usize;
    let mut out = Vec::with_capacity(header_len + pixel_bytes);
    // BITMAPINFOHEADER (40 bytes, little-endian)
    out.extend_from_slice(&(header_len as u32).to_le_bytes()); // biSize
    out.extend_from_slice(&(width as i32).to_le_bytes());      // biWidth
    out.extend_from_slice(&(height as i32).to_le_bytes());     // biHeight (>0 = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes());                // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes());               // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes());                // biCompression = BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());// biSizeImage
    out.extend_from_slice(&pels_per_meter.to_le_bytes());      // biXPelsPerMeter
    out.extend_from_slice(&pels_per_meter.to_le_bytes());      // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes());                // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes());                // biClrImportant

    // Bottom-up BGRA rows
    for y in (0..h).rev() {
        let row = &rgba[y * w * 4..(y + 1) * w * 4];
        for px in row.chunks_exact(4) {
            out.push(px[2]); // B
            out.push(px[1]); // G
            out.push(px[0]); // R
            out.push(px[3]); // A
        }
    }
    Ok(out)
}

/// Decode a Windows `CF_DIB` / `CF_DIBV5` memory block into top-down RGBA8 +
/// inferred scale (relative to 96 DPI). Supports 32bpp (`BI_RGB` / `BI_BITFIELDS`)
/// and 24bpp (`BI_RGB`), both bottom-up and top-down.
#[allow(dead_code)]
pub(crate) fn decode_dib_to_rgba(bytes: &[u8]) -> Result<ClipboardImage, String> {
    if bytes.len() < 40 {
        return Err("剪贴板 DIB 数据过短".to_string());
    }
    let u32_le = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
    let i32_le = |off: usize| i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
    let u16_le = |off: usize| u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap());

    let header_size = u32_le(0) as usize;
    if header_size < 40 || header_size > bytes.len() {
        return Err(format!("不支持的 DIB 头大小：{header_size}"));
    }
    let width = i32_le(4);
    let raw_height = i32_le(8);
    let bit_count = u16_le(14);
    let compression = u32_le(16);
    let x_ppm = i32_le(24);
    let y_ppm = i32_le(28);
    let clr_used = u32_le(32) as usize;

    if width <= 0 || raw_height == 0 {
        return Err("剪贴板 DIB 尺寸无效".to_string());
    }
    let top_down = raw_height < 0;
    let w = width as usize;
    let h = raw_height.unsigned_abs() as usize;

    // BI_RGB = 0, BI_BITFIELDS = 3. When header_size == 40 and BI_BITFIELDS,
    // 3 DWORD color masks follow the header before pixel data.
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    if compression != BI_RGB && !(compression == BI_BITFIELDS && bit_count == 32) {
        return Err(format!("不支持的 DIB 压缩格式：{compression} ({bit_count}bpp)"));
    }

    let mut pixel_offset = header_size;
    let mut masks = (0x00FF_0000u32, 0x0000_FF00u32, 0x0000_00FFu32, 0xFF00_0000u32);
    if compression == BI_BITFIELDS {
        if header_size == 40 {
            if bytes.len() < 40 + 12 {
                return Err("DIB 掩码数据不完整".to_string());
            }
            masks = (u32_le(40), u32_le(44), u32_le(48), 0);
            pixel_offset += 12;
        } else if header_size >= 56 {
            // BITMAPV4HEADER / BITMAPV5HEADER carry RGBA masks at offset 40..56.
            masks = (u32_le(40), u32_le(44), u32_le(48), u32_le(52));
        }
    }
    if clr_used > 0 && bit_count <= 8 {
        pixel_offset = pixel_offset.saturating_add(clr_used * 4);
    }

    let src_stride = ((w * bit_count as usize + 31) / 32) * 4;
    let needed = pixel_offset.saturating_add(src_stride.saturating_mul(h));
    if bytes.len() < needed {
        return Err("剪贴板 DIB 像素数据不完整".to_string());
    }
    let src = &bytes[pixel_offset..];
    let mut rgba = PixelBuf::zeroed(w * h * 4);

    match bit_count {
        32 => {
            let (rm, gm, bm, am) = masks;
            let standard_bgra = rm == 0x00FF_0000 && gm == 0x0000_FF00 && bm == 0x0000_00FF;
            let mut any_nonzero_alpha = false;
            for dy in 0..h {
                let sy = if top_down { dy } else { h - 1 - dy };
                let srow = &src[sy * src_stride..sy * src_stride + w * 4];
                let drow = &mut rgba[dy * w * 4..(dy + 1) * w * 4];
                if standard_bgra {
                    for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = s[3];
                        if s[3] != 0 {
                            any_nonzero_alpha = true;
                        }
                    }
                } else {
                    let rs = rm.trailing_zeros();
                    let gs = gm.trailing_zeros();
                    let bs = bm.trailing_zeros();
                    let as_ = am.trailing_zeros();
                    for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                        let px = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                        d[0] = if rm != 0 { ((px & rm) >> rs) as u8 } else { 0 };
                        d[1] = if gm != 0 { ((px & gm) >> gs) as u8 } else { 0 };
                        d[2] = if bm != 0 { ((px & bm) >> bs) as u8 } else { 0 };
                        let a = if am != 0 { ((px & am) >> as_) as u8 } else { 255 };
                        d[3] = a;
                        if a != 0 {
                            any_nonzero_alpha = true;
                        }
                    }
                }
            }
            // Many Windows apps put 32bpp RGBX (alpha = 0 everywhere) on CF_DIB.
            // Treat an all-zero alpha channel as opaque so pinned images aren't invisible.
            if !any_nonzero_alpha {
                for px in rgba.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        24 => {
            for dy in 0..h {
                let sy = if top_down { dy } else { h - 1 - dy };
                let srow = &src[sy * src_stride..sy * src_stride + w * 3];
                let drow = &mut rgba[dy * w * 4..(dy + 1) * w * 4];
                for (s, d) in srow.chunks_exact(3).zip(drow.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        }
        _ => return Err(format!("不支持的剪贴板色深：{bit_count} 位")),
    }

    let scale = if x_ppm > 0 && y_ppm > 0 {
        let sx = (x_ppm as f64 * 0.0254) / 96.0;
        let sy = (y_ppm as f64 * 0.0254) / 96.0;
        if (0.75..=4.0).contains(&sx) && (sx - sy).abs() < 0.15 { sx } else { 1.0 }
    } else {
        1.0
    };

    Ok(ClipboardImage { width: w as u32, height: h as u32, scale, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inferred_scale_preserves_retina_and_rejects_nonsense() {
        assert!((inferred_scale(800, 600, 400.0, 300.0) - 2.0).abs() < 1e-6);
        assert!((inferred_scale(400, 300, 400.0, 300.0) - 1.0).abs() < 1e-6);
        assert!((inferred_scale(800, 600, 0.0, 300.0) - 1.0).abs() < 1e-6);
        assert!((inferred_scale(800, 600, 400.0, 600.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn dib_round_trip_preserves_pixels_and_dpi_scale() {
        // 3x2 RGBA image with distinct pixels (odd width tests stride handling too).
        let rgba = vec![
            10, 20, 30, 255,   40, 50, 60, 200,   70, 80, 90, 255,
            100, 110, 120, 128, 130, 140, 150, 255, 160, 170, 180, 255,
        ];
        let dib = encode_dib_bgra(&rgba, 3, 2, 1.5).unwrap();
        let decoded = decode_dib_to_rgba(&dib).unwrap();
        assert_eq!((decoded.width, decoded.height), (3, 2));
        assert!((decoded.scale - 1.5).abs() < 0.02, "scale was {}", decoded.scale);
        assert_eq!(decoded.rgba, rgba);
    }

    #[test]
    fn dib_treats_all_zero_alpha_rgbx_as_opaque() {
        let mut dib = encode_dib_bgra(&[12, 34, 56, 0, 78, 90, 12, 0], 2, 1, 1.0).unwrap();
        // Zero out alpha bytes in the encoded DIB to simulate GDI RGBX apps.
        dib[43] = 0;
        dib[47] = 0;
        let decoded = decode_dib_to_rgba(&dib).unwrap();
        assert_eq!(decoded.rgba, vec![12, 34, 56, 255, 78, 90, 12, 255]);
    }

    #[test]
    fn dib_decodes_24bpp_padded_rows() {
        // 1x2 24bpp bottom-up DIB: each row is 3 bytes padded to 4 bytes.
        let mut dib = vec![0u8; 40 + 8];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        // Bottom row (y=1): BGR = (3, 2, 1) -> RGB = (1, 2, 3)
        dib[40..43].copy_from_slice(&[3, 2, 1]);
        // Top row (y=0): BGR = (6, 5, 4) -> RGB = (4, 5, 6)
        dib[44..47].copy_from_slice(&[6, 5, 4]);
        let decoded = decode_dib_to_rgba(&dib).unwrap();
        assert_eq!(decoded.rgba, vec![4, 5, 6, 255, 1, 2, 3, 255]);
    }
}
