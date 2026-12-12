//! macOS pasteboard access for images.
//!
//! Tauri's clipboard plugin writes images at one point per pixel, which makes
//! a Retina screenshot paste twice as large into apps that honour point sizes
//! (Notes, Pages, Word). We write an `NSImage` at the size it had on screen.

use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSImage, NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypePNG,
    NSPasteboardWriting,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSArray, NSDictionary, NSString, NSURL};

use super::{inferred_scale, ClipboardImage, IMAGE_EXTS};
use crate::capture::PlatformImage;

/// Put `image` on the general pasteboard, `width_pt × height_pt` points big.
/// Must run on the main thread: AppKit owns the pasteboard.
pub fn write_image(image: &PlatformImage, width_pt: f64, height_pt: f64) -> Result<(), String> {
    if MainThreadMarker::new().is_none() {
        return Err("剪贴板只能在主线程写入".to_string());
    }
    let image = NSImage::initWithCGImage_size(NSImage::alloc(), image, CGSize::new(width_pt, height_pt));
    let writer: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*image);
    let objects = NSArray::from_slice(&[writer]);
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    // `writeObjects` declares the formats the image provides (PNG, TIFF) itself.
    pasteboard.writeObjects(&objects).then_some(()).ok_or_else(|| "写入剪贴板失败".to_string())
}

/// Convert an `NSImage` into RGBA8 pixels plus logical pixels-per-point scale.
fn decode_ns_image(image: &NSImage) -> Result<ClipboardImage, String> {
    let size = image.size();
    let tiff = image.TIFFRepresentation().ok_or("剪贴板图片无法读取")?;
    let rep = NSBitmapImageRep::imageRepWithData(&tiff).ok_or("剪贴板图片格式不受支持")?;
    // SAFETY: plain method on a live bitmap representation with empty properties.
    let png = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }
        .ok_or("剪贴板图片编码失败")?;
    let (width, height, rgba) = {
        // SAFETY: `png` is a live immutable NSData for the duration of `decode_png`.
        let bytes = unsafe { png.as_bytes_unchecked() };
        crate::capture::decode_png(bytes)?
    };
    let scale = inferred_scale(width, height, size.width, size.height);
    Ok(ClipboardImage { width, height, scale, rgba })
}

/// Read an image from the general pasteboard (direct image data or a copied
/// image file from Finder). Must run on the main thread.
pub fn read_image() -> Result<ClipboardImage, String> {
    if MainThreadMarker::new().is_none() {
        return Err("剪贴板只能在主线程读取".to_string());
    }
    let pasteboard = NSPasteboard::generalPasteboard();

    // Check file URLs first: when a user copies a file in Finder, macOS also
    // puts the Finder file icon as an NSImage on the pasteboard.
    // SAFETY: `NSPasteboardTypeFileURL` is a standard AppKit pasteboard constant.
    let file_url_type = unsafe { NSPasteboardTypeFileURL };
    if let Some(url_str) = pasteboard.stringForType(file_url_type) {
        let path = NSURL::URLWithString(&url_str)
            .and_then(|u| u.path())
            .map(|p| p.to_string());
        if let Some(path) = path {
            let ext = std::path::Path::new(&path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !IMAGE_EXTS.contains(&ext.as_str()) {
                return Err("剪贴板里是普通文件，不是图片".to_string());
            }
            let ns_image = NSImage::initWithContentsOfFile(NSImage::alloc(), &NSString::from_str(&path))
                .ok_or_else(|| "无法读取剪贴板中的图片文件".to_string())?;
            return decode_ns_image(&ns_image);
        }
    }

    let ns_image = NSImage::initWithPasteboard(NSImage::alloc(), &pasteboard)
        .ok_or_else(|| "剪贴板里没有图片".to_string())?;
    let size = ns_image.size();

    // Fast path: when raw PNG bytes are already on the pasteboard, decode them
    // directly instead of round-tripping through TIFF.
    // SAFETY: `NSPasteboardTypePNG` is a standard AppKit pasteboard constant.
    let png_type = unsafe { NSPasteboardTypePNG };
    if let Some(data) = pasteboard.dataForType(png_type) {
        // SAFETY: `data` is a live immutable NSData for the duration of `decode_png`.
        let bytes = unsafe { data.as_bytes_unchecked() };
        if let Ok((width, height, rgba)) = crate::capture::decode_png(bytes) {
            let scale = inferred_scale(width, height, size.width, size.height);
            return Ok(ClipboardImage { width, height, scale, rgba });
        }
    }

    decode_ns_image(&ns_image)
}
