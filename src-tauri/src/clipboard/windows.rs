//! Windows clipboard access for images: writes both `"PNG"` (with `pHYs` DPI
//! chunk + alpha) and `CF_DIB` (with `biXPelsPerMeter` DPI for universal Win32
//! compatibility), and reads `CF_HDROP` image files (PNG or WIC), `"PNG"`,
//! `CF_DIBV5`, and `CF_DIB`.

use std::path::Path;
use std::time::Duration;

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

use super::{
    decode_dib_to_rgba, encode_dib_bgra, inferred_scale, scale_from_png_phys, ClipboardImage,
    IMAGE_EXTS,
};
use crate::capture::PlatformImage;
use crate::mem::PixelBuf;

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Result<Self, String> {
        for attempt in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            if attempt < 9 {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        Err("剪贴板正被其他程序占用，请稍后重试".to_string())
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn png_clipboard_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("PNG")) }
}

fn set_clipboard_bytes(format: u32, data: &[u8]) -> Result<(), String> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, data.len())
            .map_err(|e| format!("分配剪贴板内存失败：{e}"))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return Err("锁定剪贴板内存失败".to_string());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(format, Some(HANDLE(hmem.0))).is_err() {
            let _ = GlobalFree(Some(hmem));
            return Err(format!("写入剪贴板格式 {format} 失败"));
        }
    }
    Ok(())
}

fn get_clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    unsafe {
        let handle = GetClipboardData(format).ok()?;
        let hmem = HGLOBAL(handle.0);
        let size = GlobalSize(hmem);
        if size == 0 {
            return None;
        }
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), size);
        let vec = slice.to_vec();
        let _ = GlobalUnlock(hmem);
        Some(vec)
    }
}

/// Put `image` on the Windows clipboard in both `"PNG"` and `CF_DIB` formats,
/// carrying logical DPI metadata so HiDPI screenshots paste at screen size.
pub fn write_image(image: &PlatformImage, width_pt: f64, height_pt: f64) -> Result<(), String> {
    let scale = inferred_scale(image.width, image.height, width_pt, height_pt);
    let png = crate::capture::encode_png(&image.rgba, image.width, image.height, scale)?;
    let dib = encode_dib_bgra(&image.rgba, image.width, image.height, scale)?;

    let _guard = ClipboardGuard::open()?;
    unsafe {
        EmptyClipboard().map_err(|e| format!("清空剪贴板失败：{e}"))?;
    }
    let png_fmt = png_clipboard_format();
    if png_fmt != 0 {
        let _ = set_clipboard_bytes(png_fmt, &png);
    }
    set_clipboard_bytes(u32::from(CF_DIB.0), &dib)?;
    Ok(())
}

/// Decode an image file via Windows Imaging Component (JPG, BMP, GIF, WEBP,
/// TIFF, ICO, etc.) into RGBA8.
fn decode_file_with_wic(path: &Path) -> Result<ClipboardImage, String> {
    struct ComInit(bool);
    impl Drop for ComInit {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _com = ComInit(hr.is_ok());

    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("初始化 Windows 图像解码器失败：{e}"))?;
        let wide = HSTRING::from(path.as_os_str());
        let decoder = factory
            .CreateDecoderFromFilename(
                &wide,
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(|e| format!("无法解码图片文件：{e}"))?;
        let frame = decoder.GetFrame(0).map_err(|e| format!("读取图片帧失败：{e}"))?;
        let mut w = 0u32;
        let mut h = 0u32;
        frame.GetSize(&mut w, &mut h).map_err(|e| format!("读取图片尺寸失败：{e}"))?;
        if w == 0 || h == 0 {
            return Err("图片尺寸无效".to_string());
        }
        let mut dpi_x = 96.0f64;
        let mut dpi_y = 96.0f64;
        let _ = frame.GetResolution(&mut dpi_x, &mut dpi_y);
        let scale = if dpi_x > 0.0 && dpi_y > 0.0 {
            let sx = dpi_x / 96.0;
            let sy = dpi_y / 96.0;
            if (0.75..=4.0).contains(&sx) && (sx - sy).abs() < 0.15 { sx } else { 1.0 }
        } else {
            1.0
        };

        let converter = factory
            .CreateFormatConverter()
            .map_err(|e| format!("创建像素格式转换器失败：{e}"))?;
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| format!("转换图片格式失败：{e}"))?;

        let stride = w.checked_mul(4).ok_or("图片尺寸溢出")?;
        let len = (stride as usize).checked_mul(h as usize).ok_or("图片尺寸溢出")?;
        let mut rgba = PixelBuf::zeroed(len);
        converter
            .CopyPixels(std::ptr::null(), stride, &mut rgba)
            .map_err(|e| format!("复制图片像素失败：{e}"))?;
        Ok(ClipboardImage { width: w, height: h, scale, rgba })
    }
}

fn read_first_hdrop_path() -> Option<String> {
    unsafe {
        let handle = GetClipboardData(u32::from(CF_HDROP.0)).ok()?;
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        if count == 0 {
            return None;
        }
        let len = DragQueryFileW(hdrop, 0, None) as usize;
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u16; len + 1];
        let written = DragQueryFileW(hdrop, 0, Some(&mut buf)) as usize;
        if written == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..written]))
    }
}

/// Read an image from the Windows clipboard: copied Explorer image file,
/// registered `"PNG"`, `CF_DIBV5`, or `CF_DIB`.
pub fn read_image() -> Result<ClipboardImage, String> {
    let _guard = ClipboardGuard::open()?;

    // 1. Copied file in Explorer (`CF_HDROP`).
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_HDROP.0)) }.is_ok() {
        if let Some(path_str) = read_first_hdrop_path() {
            let path = Path::new(&path_str);
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !IMAGE_EXTS.contains(&ext.as_str()) {
                return Err("剪贴板里是普通文件，不是图片".to_string());
            }
            if ext == "png" {
                let bytes = std::fs::read(path).map_err(|e| format!("无法读取剪贴板中的图片文件：{e}"))?;
                let (width, height, rgba) = crate::capture::decode_png(&bytes)?;
                let scale = scale_from_png_phys(&bytes, 96.0);
                return Ok(ClipboardImage { width, height, scale, rgba });
            }
            return decode_file_with_wic(path);
        }
    }

    // 2. Direct `"PNG"` format (preserves alpha & DPI pHYs).
    let png_fmt = png_clipboard_format();
    if png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt) }.is_ok() {
        if let Some(bytes) = get_clipboard_bytes(png_fmt) {
            if let Ok((width, height, rgba)) = crate::capture::decode_png(&bytes) {
                let scale = scale_from_png_phys(&bytes, 96.0);
                return Ok(ClipboardImage { width, height, scale, rgba });
            }
        }
    }

    // 3. `CF_DIBV5` or `CF_DIB`.
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_DIBV5.0)) }.is_ok() {
        if let Some(bytes) = get_clipboard_bytes(u32::from(CF_DIBV5.0)) {
            if let Ok(img) = decode_dib_to_rgba(&bytes) {
                return Ok(img);
            }
        }
    }
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_DIB.0)) }.is_ok() {
        if let Some(bytes) = get_clipboard_bytes(u32::from(CF_DIB.0)) {
            return decode_dib_to_rgba(&bytes);
        }
    }

    Err("剪贴板里没有图片".to_string())
}
