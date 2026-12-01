//! macOS screen capture through ScreenCaptureKit, plus display and window geometry.
//!
//! Why ScreenCaptureKit instead of the older `CGWindowListCreateImage`: Apple
//! deprecated the old API and macOS Sequoia keeps nagging the user to re-approve
//! apps that still use it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapInfo, CGColorSpace, CGDataProvider, CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode,
    CGDisplayIsMain, CGDisplayMode, CGError, CGGetActiveDisplayList, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess,
    CGWindowListCopyWindowInfo, CGWindowListOption, CGColorRenderingIntent, kCGColorSpaceSRGB, kCGNullWindowID,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSString};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCWindow,
};

use crate::clog;
use crate::geo::{cg_rect, MonitorInfo, Rect, WinRect};
use crate::mem::PixelBuf;

/// `kCVPixelFormatType_32BGRA` ('BGRA'): the layout ScreenCaptureKit hands us.
const PIXEL_FORMAT_BGRA: u32 = 0x4247_5241;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// A `CGImage` that may cross threads. CGImage is immutable, so this is safe;
/// the type system just can't tell.
pub struct SendImage(*mut CGImage);

// SAFETY: CGImage is immutable and safe to read from any thread.
unsafe impl Send for SendImage {}
// SAFETY: as above; `get` only retains and never mutates.
unsafe impl Sync for SendImage {}

impl SendImage {
    pub fn new(image: CFRetained<CGImage>) -> Self {
        Self(CFRetained::into_raw(image).as_ptr())
    }

    /// A +1 reference to the captured image, independent of `self`.
    ///
    /// Must retain: `from_raw` would take over `self`'s own reference, so every
    /// call would release the image once too often.
    pub fn get(&self) -> CFRetained<CGImage> {
        let ptr = std::ptr::NonNull::new(self.0).expect("owned CGImage reference");
        // SAFETY: `self.0` is kept alive by `self` until drop, and CFRetain
        // returns a new +1 reference.
        unsafe { CFRetained::retain(ptr) }
    }
}

impl Clone for SendImage {
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

impl Drop for SendImage {
    fn drop(&mut self) {
        let ptr = std::ptr::NonNull::new(self.0).expect("owned CGImage reference");
        // SAFETY: releases the +1 reference created in `new`.
        drop(unsafe { CFRetained::from_raw(ptr) });
    }
}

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
    image: SendImage,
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

    /// Crop straight from the captured image (no re-encoding, color space kept).
    pub fn crop_image(&self, r: &IRect) -> Option<CFRetained<CGImage>> {
        let rect = cg_rect(r.x as f64, r.y as f64, r.w as f64, r.h as f64);
        CGImage::with_image_in_rect(Some(&self.image.get()), rect)
    }

    /// The captured image itself, for callers that crop elsewhere.
    pub fn cg_image(&self) -> CFRetained<CGImage> {
        self.image.get()
    }
}

pub fn screen_capture_allowed() -> bool {
    CGPreflightScreenCaptureAccess()
}

pub fn request_screen_capture_access() {
    CGRequestScreenCaptureAccess();
}

/// Active displays in the order CoreGraphics lists them (the main one first).
pub fn active_displays() -> Vec<MonitorInfo> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: the array and count pointer are valid for this call.
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) } != CGError(0) {
        clog!("CGGetActiveDisplayList failed");
        return Vec::new();
    }
    ids[..(count as usize).min(ids.len())].iter().map(|&id| monitor_info(id)).collect()
}

/// Swap `(pw, ph)` when `CGDisplayBounds` is rotated (90°/270°) relative to
/// the unrotated pixel dimensions reported by `CGDisplayMode`.
fn align_pixel_dims(bounds_w: f64, bounds_h: f64, pw: u32, ph: u32) -> (u32, u32) {
    if pw > 0 && ph > 0 && pw != ph && bounds_w != bounds_h && (bounds_w > bounds_h) != (pw > ph) {
        (ph, pw)
    } else {
        (pw, ph)
    }
}

fn monitor_info(id: CGDirectDisplayID) -> MonitorInfo {
    let bounds = CGDisplayBounds(id);
    let mode = CGDisplayCopyDisplayMode(id);
    // Pixels per point from the display mode. On HiDPI modes the pixel size is
    // the real framebuffer, so the ratio is the backing scale factor.
    let (pw, ph, scale) = mode.as_deref().map_or((0, 0, 1.0), |m| {
        let (raw_pw, raw_ph) = (CGDisplayMode::pixel_width(Some(m)) as u32, CGDisplayMode::pixel_height(Some(m)) as u32);
        let (pw, ph) = align_pixel_dims(bounds.size.width, bounds.size.height, raw_pw, raw_ph);
        let w = CGDisplayMode::width(Some(m));
        let logical_w = if w > 0 && (bounds.size.width > bounds.size.height) == (raw_pw > raw_ph) {
            w as f64
        } else {
            bounds.size.width.max(1.0)
        };
        (pw, ph, pw as f64 / logical_w)
    });
    MonitorInfo {
        id,
        rect: Rect::from_cg(bounds),
        scale: if scale > 0.0 { scale } else { 1.0 },
        pixel_width: pw,
        pixel_height: ph,
        is_main: CGDisplayIsMain(id),
    }
}

fn dict_number(dict: &NSDictionary, key: &str) -> Option<f64> {
    let value = dict.objectForKey(&NSString::from_str(key))?;
    value.downcast::<NSNumber>().ok().map(|n| n.doubleValue())
}

/// On-screen windows in z-order (front first), global logical coordinates.
///
/// Bounds need no Screen Recording permission; only window titles do, and we
/// never read those.
fn window_list(own_pid: i32) -> Vec<WinRect> {
    let options = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
        clog!("CGWindowListCopyWindowInfo returned nothing");
        return Vec::new();
    };
    // SAFETY: CFArray and NSArray are toll-free bridged. `list` is a +1
    // reference from the Copy function; retain it again so `windows` owns a
    // balanced reference instead of stealing `list`'s (double-release).
    let windows: Retained<NSArray> = unsafe {
        let ptr = CFRetained::as_ptr(&list).cast::<NSArray>().as_ptr();
        Retained::retain(ptr)
    }
    .expect("non-null list");

    let mut out = Vec::new();
    for i in 0..windows.count() {
        let Ok(dict) = windows.objectAtIndex(i).downcast::<NSDictionary>() else { continue };
        let layer = dict_number(&dict, "kCGWindowLayer").unwrap_or(-1.0) as i32;
        let pid = dict_number(&dict, "kCGWindowOwnerPID").unwrap_or(-1.0) as i32;
        // Negative layers are the desktop; our own windows are the overlay itself.
        if layer < 0 || pid == own_pid {
            continue;
        }
        let Some(bounds) = dict.objectForKey(&NSString::from_str("kCGWindowBounds")) else { continue };
        let Ok(bounds) = bounds.downcast::<NSDictionary>() else { continue };
        let (Some(x), Some(y), Some(w), Some(h)) = (
            dict_number(&bounds, "X"),
            dict_number(&bounds, "Y"),
            dict_number(&bounds, "Width"),
            dict_number(&bounds, "Height"),
        ) else {
            continue;
        };
        if w < 2.0 || h < 2.0 {
            continue;
        }
        out.push(WinRect {
            id: dict_number(&dict, "kCGWindowNumber").unwrap_or(0.0) as u32,
            layer,
            pid,
            rect: Rect::new(x, y, w, h),
        });
    }
    out
}

/// Human text for an NSError pointer that may be null.
///
/// # Safety
/// `error` must be null or a live NSError.
unsafe fn error_text(error: *mut NSError) -> String {
    if error.is_null() {
        return "未知错误".to_string();
    }
    // SAFETY: caller guarantees `error` is a live NSError.
    let e = unsafe { &*error };
    format!("{}（代码 {}）", e.localizedDescription().to_string(), e.code())
}

fn wait_ptr(name: &str, rx: mpsc::Receiver<Result<usize, String>>) -> Result<usize, String> {
    rx.recv_timeout(CAPTURE_TIMEOUT).map_err(|_| format!("{name}超时"))?
}

fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let result = if content.is_null() {
            // SAFETY: the only pointer read is `error`, valid during the callback.
            Err(unsafe { error_text(error) })
        } else {
            // SAFETY: retain before this thread's autorelease pool drains.
            let retained = unsafe { Retained::retain(content) }.expect("live object");
            Ok(Retained::into_raw(retained) as usize)
        };
        let _ = tx.send(result);
    });
    // SAFETY: the block is alive for the whole call; the handler only touches
    // its arguments. Desktop/off-screen windows cannot appear in our own
    // exclusion list and enumerating them adds ~200 ms of WindowServer work.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true,
            true,
            &block,
        )
    }
    let ptr = wait_ptr("获取屏幕内容", rx)?;
    // SAFETY: the pointer is the +1 reference retained in the handler.
    Ok(unsafe { Retained::from_raw(ptr as *mut SCShareableContent) }.expect("non-null content"))
}

/// Pick the `SCWindow`s matching `exclude_ids` for a ScreenCaptureKit filter.
///
/// Only transient/UI windows owned by us (overlays, scroll ring, result,
/// settings) should be left out — pinned images (`pin-*`) intentionally stay
/// visible in subsequent screenshots, matching what the user sees on screen.
fn excluded_windows(content: &SCShareableContent, exclude_ids: &[u32]) -> Retained<NSArray<SCWindow>> {
    if exclude_ids.is_empty() {
        return NSArray::new();
    }
    // SAFETY: plain getters on `content`.
    let windows = unsafe { content.windows() };
    let mut picked: Vec<Retained<SCWindow>> = Vec::new();
    for i in 0..windows.count() {
        // SAFETY: plain getters on a window from `content`.
        let window = unsafe {
            let window = windows.objectAtIndex(i);
            if exclude_ids.contains(&window.windowID()) {
                Some(window)
            } else {
                None
            }
        };
        if let Some(window) = window {
            picked.push(window);
        }
    }
    let refs: Vec<&SCWindow> = picked.iter().map(|w| &**w).collect();
    NSArray::from_slice(&refs)
}

fn capture_display(
    display: &SCDisplay,
    monitor: &MonitorInfo,
    excluded: &NSArray<SCWindow>,
) -> Result<CFRetained<CGImage>, String> {
    // SAFETY: `alloc` is paired with `init`; both objects outlive the call.
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), display, excluded)
    };
    // SAFETY: `new` is a plain Objective-C class method on a non-main-thread-only class.
    let config = unsafe { SCStreamConfiguration::new() };
    // Width/height are the output size in pixels. Asking for the native
    // framebuffer keeps Retina sharpness (`scalesToFit = false` never upscales).
    // SAFETY: plain setters on a freshly created object; the static is a live constant.
    unsafe {
        config.setWidth(monitor.pixel_width.max(1) as usize);
        config.setHeight(monitor.pixel_height.max(1) as usize);
        configure_capture(&config);
    }
    shot(&filter, &config)
}

/// The configuration shared by every capture: cursor-free, sRGB, opaque, best
/// resolution. Width/height (and the region) are set by the caller.
fn configure_capture(config: &SCStreamConfiguration) {
    // SAFETY: plain setters on a live `SCStreamConfiguration`.
    unsafe {
        config.setShowsCursor(false);
        config.setPixelFormat(PIXEL_FORMAT_BGRA);
        // Convert from the display's color space (often Display P3) to sRGB so
        // the saved PNG looks the same everywhere.
        config.setColorSpaceName(kCGColorSpaceSRGB);
        config.setCaptureResolution(SCCaptureResolutionType::Best);
        config.setScalesToFit(false);
        config.setShouldBeOpaque(true);
    }
}

/// One screenshot through `SCScreenshotManager`, bridged to a synchronous call.
fn shot(filter: &SCContentFilter, config: &SCStreamConfiguration) -> Result<CFRetained<CGImage>, String> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        let result = if image.is_null() {
            // SAFETY: the only pointer read is `error`, valid during the callback.
            Err(unsafe { error_text(error) })
        } else {
            let non_null = std::ptr::NonNull::new(image).expect("non-null image");
            // SAFETY: retain before this thread's autorelease pool drains; the
            // callback hands us an autoreleased reference, not a +1.
            let retained = unsafe { CFRetained::retain(non_null) };
            Ok(CFRetained::into_raw(retained).as_ptr() as usize)
        };
        let _ = tx.send(result);
    });
    // SAFETY: as in `shareable_content`.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(filter, config, Some(&block))
    }
    let ptr = wait_ptr("截取屏幕", rx)?;
    let non_null = std::ptr::NonNull::new(ptr as *mut CGImage).expect("non-null image");
    // SAFETY: the pointer is the +1 reference retained in the handler.
    Ok(unsafe { CFRetained::from_raw(non_null) })
}

/// A per-session capture setup for the scroll capture: everything
/// ScreenCaptureKit needs (shareable content, filter, configuration) is built
/// once and each tick only runs the shot. On a 300 ms cadence the old
/// one-shot path re-enumerated all shareable content every tick — the most
/// expensive call in the chain — and rebuilt filter and config around it.
///
/// Holds Objective-C objects, so it is not `Send`: it must live on the thread
/// that captures (the scroll loop's own thread, which is exactly the point).
pub struct RegionCapturer {
    region: IRect,
    /// `true` = capture the whole display and crop, the geometry-correct
    /// fallback for when `sourceRect` disagrees with reality.
    full: bool,
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
}

impl RegionCapturer {
    /// Find the display and build the (optionally window-excluding) filter.
    fn build(monitor: &MonitorInfo, exclude: &[u32]) -> Result<(Retained<SCDisplay>, Retained<SCContentFilter>), String> {
        let content = shareable_content()?;
        // SAFETY: plain getters on the content returned by ScreenCaptureKit.
        let displays = unsafe { content.displays() };
        let display = unsafe {
            (0..displays.count()).map(|i| displays.objectAtIndex(i)).find(|d| d.displayID() == monitor.id)
        }
        .ok_or_else(|| format!("显示器 {} 不可截取", monitor.id))?;
        // SAFETY: plain getter on `content`.
        let windows = unsafe { content.windows() };
        let excluded: Retained<NSArray<SCWindow>> = if exclude.is_empty() {
            NSArray::new()
        } else {
            let mut picked: Vec<Retained<SCWindow>> = Vec::new();
            // SAFETY: plain getters on `content`.
            for i in 0..windows.count() {
                // SAFETY: plain getters on a window from `content`.
                let window = unsafe {
                    let window = windows.objectAtIndex(i);
                    if exclude.contains(&window.windowID()) {
                        Some(window)
                    } else {
                        None
                    }
                };
                if let Some(window) = window {
                    picked.push(window);
                }
            }
            let refs: Vec<&SCWindow> = picked.iter().map(|w| &**w).collect();
            NSArray::from_slice(&refs)
        };
        // SAFETY: `alloc` is paired with `init`; both objects outlive the call.
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &excluded)
        };
        // The filter keeps the display alive; the returned handle is for the
        // full-display variant's config (and keeps a +1 for the caller).
        Ok((display, filter))
    }

    /// Region capture through `sourceRect`, with our own on-screen windows
    /// (`exclude`, the scroll outline and control panel) left out.
    pub fn new_region(monitor: &MonitorInfo, region: &IRect, exclude: &[u32]) -> Result<Self, String> {
        let (_display, filter) = Self::build(monitor, exclude)?;
        // SAFETY: `new` is a plain Objective-C class method.
        let config = unsafe { SCStreamConfiguration::new() };
        let scale = monitor.scale.max(1.0);
        // SAFETY: plain setters on a freshly created object.
        unsafe {
            // `sourceRect` is in points, relative to the display's origin;
            // the output size is the region's pixel size, so no resampling.
            config.setSourceRect(cg_rect(
                region.x as f64 / scale,
                region.y as f64 / scale,
                region.w as f64 / scale,
                region.h as f64 / scale,
            ));
            config.setWidth(region.w.max(1) as usize);
            config.setHeight(region.h.max(1) as usize);
            configure_capture(&config);
        }
        Ok(Self { region: *region, full: false, filter, config })
    }

    /// Whole-display capture cropped to `region`. Slower per tick, but its
    /// geometry matches the frozen frames exactly.
    pub fn new_full(monitor: &MonitorInfo, region: &IRect) -> Result<Self, String> {
        let (_display, filter) = Self::build(monitor, &[])?;
        // SAFETY: `new` is a plain Objective-C class method.
        let config = unsafe { SCStreamConfiguration::new() };
        // SAFETY: plain setters on a freshly created object.
        unsafe {
            config.setWidth(monitor.pixel_width.max(1) as usize);
            config.setHeight(monitor.pixel_height.max(1) as usize);
            configure_capture(&config);
        }
        Ok(Self { region: *region, full: true, filter, config })
    }

    /// One shot, cropped to the region.
    ///
    /// Must run off the main thread: it blocks while ScreenCaptureKit calls.
    pub fn capture(&self) -> Result<(usize, usize, PixelBuf), String> {
        objc2::rc::autoreleasepool(|_| {
            let image = shot(&self.filter, &self.config)?;
            let region = &self.region;
            if self.full {
                image_to_rgba_region(&image, region)
            } else {
                let (width, height, rgba) = image_to_rgba(&image)?;
                if (width, height) != (region.w as usize, region.h as usize) {
                    // ScreenCaptureKit may adjust the rect; resample is worse
                    // than a skipped tick, so surface it and let the caller
                    // drop the frame.
                    return Err(format!("区域截图返回 {width}x{height}，期望 {}x{}", region.w, region.h));
                }
                Ok((width, height, rgba))
            }
        })
    }
}

/// Capture the whole display and crop `region` (display-local physical
/// pixels) out of it — a one-shot helper for the scroll session's sourceRect
/// sanity check. The steady-state loop uses [`RegionCapturer`].
///
/// Must run off the main thread: it blocks while ScreenCaptureKit calls back.
pub fn capture_full_region_rgba(monitor: &MonitorInfo, region: &IRect) -> Result<(usize, usize, PixelBuf), String> {
    objc2::rc::autoreleasepool(|_| {
        let (display, _filter) = RegionCapturer::build(monitor, &[])?;
        let image = capture_display(&display, monitor, &NSArray::new())?;
        image_to_rgba_region(&image, region)
    })
}

/// Copy a 32-bit CGImage into a plain RGBA8 buffer.
///
/// Channel positions are specialized via const generics so LLVM emits NEON
/// vector instructions instead of scalar runtime-indexed loads.
fn swizzle_rows<const R: usize, const G: usize, const B: usize>(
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

fn image_to_rgba_rect(image: &CGImage, x: usize, y: usize, rw: usize, rh: usize) -> Result<PixelBuf, String> {
    let (w, h) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    let bpp = CGImage::bits_per_pixel(Some(image));
    if w == 0 || h == 0 || bpp != 32 {
        return Err(format!("不支持的截图格式：{bpp} 位，{w}x{h}"));
    }
    if rw == 0 || rh == 0 || x + rw > w || y + rh > h {
        return Err(format!("区域 {rw}x{rh}+{x}+{y} 超出显示器 {w}x{h}"));
    }
    let bpr = CGImage::bytes_per_row(Some(image));
    let provider = CGImage::data_provider(Some(image)).ok_or("截图没有像素数据")?;
    let data = CGDataProvider::data(Some(&provider)).ok_or("读取截图像素失败")?;
    let len = data.len();
    if len < bpr.saturating_mul(h - 1).saturating_add(w * 4) {
        return Err("截图像素数据不完整".to_string());
    }
    // SAFETY: `byte_ptr` is valid for `len` bytes; checked above to cover every row.
    let src = unsafe { std::slice::from_raw_parts(data.byte_ptr(), len) };
    let start = y * bpr + x * 4;
    let region_src = &src[start..];

    let first = |info: CGImageAlphaInfo| {
        matches!(info.0, v if v == CGImageAlphaInfo::PremultipliedFirst.0 || v == CGImageAlphaInfo::First.0 || v == CGImageAlphaInfo::NoneSkipFirst.0)
    };
    let little = matches!(
        CGImage::byte_order_info(Some(image)).0,
        v if v == CGImageByteOrderInfo::Order32Little.0 || v == CGImageByteOrderInfo::OrderDefault.0
    );

    let mut out = PixelBuf::zeroed(rw * rh * 4);
    match (little, first(CGImage::alpha_info(Some(image)))) {
        (true, true) => swizzle_rows::<2, 1, 0>(region_src, &mut out, rw, rh, bpr),
        (true, false) => swizzle_rows::<0, 1, 2>(region_src, &mut out, rw, rh, bpr),
        (false, true) => swizzle_rows::<1, 2, 3>(region_src, &mut out, rw, rh, bpr),
        (false, false) => swizzle_rows::<3, 2, 1>(region_src, &mut out, rw, rh, bpr),
    }
    Ok(out)
}

fn image_to_rgba(image: &CGImage) -> Result<(usize, usize, PixelBuf), String> {
    let (w, h) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    let out = image_to_rgba_rect(image, 0, 0, w, h)?;
    Ok((w, h, out))
}

/// Convert only `region` directly from a full-display `CGImage` into RGBA8,
/// avoiding allocating and swizzling the pixels outside the region.
fn image_to_rgba_region(image: &CGImage, region: &IRect) -> Result<(usize, usize, PixelBuf), String> {
    if region.x < 0 || region.y < 0 || region.w <= 0 || region.h <= 0 {
        return Err(format!("无效的区域 {:?}", region));
    }
    let (rw, rh) = (region.w as usize, region.h as usize);
    let out = image_to_rgba_rect(image, region.x as usize, region.y as usize, rw, rh)?;
    Ok((rw, rh, out))
}

/// Bumped on display reconfiguration so the capture worker refreshes its cached
/// `SCContentFilter` handles on the next shot.
static DISPLAY_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Drop cached ScreenCaptureKit display filters on the next capture.
pub fn invalidate_capture_cache() {
    DISPLAY_EPOCH.fetch_add(1, Ordering::Relaxed);
}

struct FilterCache {
    epoch: u64,
    /// Display ID -> empty-exclusion `SCContentFilter` for that display.
    filters: HashMap<u32, Retained<SCContentFilter>>,
}

struct PendingShot {
    monitor: MonitorInfo,
    started_ms: u128,
    rx: mpsc::Receiver<Result<usize, String>>,
    // Keep Objective-C objects alive until the completion handler finishes.
    _filter: Retained<SCContentFilter>,
    _config: Retained<SCStreamConfiguration>,
    _block: RcBlock<dyn Fn(*mut CGImage, *mut NSError)>,
}

fn start_shot(monitor: &MonitorInfo, filter: Retained<SCContentFilter>) -> PendingShot {
    // SAFETY: `new` is a plain Objective-C class method on a non-main-thread-only class.
    let config = unsafe { SCStreamConfiguration::new() };
    // SAFETY: plain setters on a freshly created object.
    unsafe {
        config.setWidth(monitor.pixel_width.max(1) as usize);
        config.setHeight(monitor.pixel_height.max(1) as usize);
        configure_capture(&config);
    }
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        let result = if image.is_null() {
            // SAFETY: the only pointer read is `error`, valid during the callback.
            Err(unsafe { error_text(error) })
        } else {
            let non_null = std::ptr::NonNull::new(image).expect("non-null image");
            // SAFETY: retain before this thread's autorelease pool drains; the
            // callback hands us an autoreleased reference, not a +1.
            let retained = unsafe { CFRetained::retain(non_null) };
            Ok(CFRetained::into_raw(retained).as_ptr() as usize)
        };
        let _ = tx.send(result);
    });
    let started_ms = crate::util::now_ms();
    // SAFETY: `filter`, `config`, and `block` stay alive inside `PendingShot`
    // until `finish_shots` receives the callback result.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(&filter, &config, Some(&block))
    }
    PendingShot {
        monitor: monitor.clone(),
        started_ms,
        rx,
        _filter: filter,
        _config: config,
        _block: block,
    }
}

fn finish_shots(pending: Vec<PendingShot>) -> Result<Vec<(MonitorInfo, SendImage, u128)>, String> {
    let mut out = Vec::with_capacity(pending.len());
    for shot in pending {
        let ptr = wait_ptr("截取屏幕", shot.rx)?;
        let non_null = std::ptr::NonNull::new(ptr as *mut CGImage).expect("non-null image");
        // SAFETY: the pointer is the +1 reference retained in the handler.
        let image = unsafe { CFRetained::from_raw(non_null) };
        out.push((shot.monitor, SendImage::new(image), shot.started_ms));
    }
    Ok(out)
}

struct CaptureReq {
    monitors: Vec<MonitorInfo>,
    own_pid: i32,
    exclude_ids: Vec<u32>,
    reply: mpsc::Sender<Result<Vec<Frame>, String>>,
}

static CAPTURE_WORKER: OnceLock<mpsc::Sender<CaptureReq>> = OnceLock::new();

/// Capture every display once, as the hotkey path does.
///
/// Runs on a dedicated worker thread so empty-exclusion `SCContentFilter`
/// handles (which are not `Send`) can be reused across shots whenever none of
/// our excluded windows are on screen — eliminating the ~200 ms
/// `SCShareableContent` enumeration on the hot path. When `exclude_ids` is
/// non-empty, or when the cache is cold / invalidated / errors, a fresh
/// enumeration runs automatically.
pub fn capture_all(monitors: &[MonitorInfo], own_pid: i32, exclude_ids: &[u32]) -> Result<Vec<Frame>, String> {
    let tx = CAPTURE_WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<CaptureReq>();
        std::thread::Builder::new()
            .name("capture-worker".into())
            .spawn(move || {
                let mut cache: Option<FilterCache> = None;
                while let Ok(req) = rx.recv() {
                    let t0 = crate::util::now_ms();
                    // Worker threads have no autorelease pool of their own;
                    // draining per capture keeps ScreenCaptureKit temporaries bounded.
                    let result = objc2::rc::autoreleasepool(|_| {
                        capture_all_inner(&req.monitors, req.own_pid, &req.exclude_ids, t0, &mut cache)
                    });
                    let _ = req.reply.send(result);
                }
            })
            .expect("spawn capture worker");
        tx
    });
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(CaptureReq {
        monitors: monitors.to_vec(),
        own_pid,
        exclude_ids: exclude_ids.to_vec(),
        reply: reply_tx,
    })
    .map_err(|_| "抓屏工作线程不可用".to_string())?;
    reply_rx.recv().map_err(|_| "抓屏任务中断".to_string())?
}

fn capture_all_inner(
    monitors: &[MonitorInfo],
    own_pid: i32,
    exclude_ids: &[u32],
    t0: u128,
    cache: &mut Option<FilterCache>,
) -> Result<Vec<Frame>, String> {
    let epoch = DISPLAY_EPOCH.load(Ordering::Relaxed);
    let mut cache_hit = false;

    // Fast path: when no own windows need exclusion and cached filters cover
    // every active monitor at the current display epoch, shoot straight away.
    let raw_images = if exclude_ids.is_empty() {
        let cached_filters = cache
            .as_ref()
            .filter(|c| c.epoch == epoch && monitors.iter().all(|m| c.filters.contains_key(&m.id)))
            .map(|c| {
                monitors
                    .iter()
                    .map(|m| (m, c.filters[&m.id].clone()))
                    .collect::<Vec<_>>()
            });
        if let Some(pairs) = cached_filters {
            let pending: Vec<PendingShot> = pairs.into_iter().map(|(m, f)| start_shot(m, f)).collect();
            match finish_shots(pending) {
                Ok(images) => {
                    cache_hit = true;
                    Some(images)
                }
                Err(e) => {
                    clog!("capture cache shot failed ({e}); refreshing shareable content");
                    *cache = None;
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let raw_images = match raw_images {
        Some(images) => images,
        None => {
            let content = shareable_content()?;
            // SAFETY: plain getters on the content returned by ScreenCaptureKit.
            let displays = unsafe { content.displays() };
            if displays.count() == 0 {
                // Typical cause: permission granted to an older build of the app, or
                // granted seconds ago and the change needs a relaunch.
                return Err("没有可截取的屏幕：如果刚授权过，请退出并重新打开 Cuting 后重试".to_string());
            }
            // Refresh the empty-exclusion cache for all current displays so
            // subsequent idle-state hotkeys can skip `shareable_content()`.
            let empty = NSArray::<SCWindow>::new();
            let mut next_filters = HashMap::with_capacity(displays.count());
            for i in 0..displays.count() {
                // SAFETY: plain getter + alloc/init on live `SCDisplay`.
                unsafe {
                    let display = displays.objectAtIndex(i);
                    let id = display.displayID();
                    let filter = SCContentFilter::initWithDisplay_excludingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &empty,
                    );
                    next_filters.insert(id, filter);
                }
            }
            // One shared exclusion list when any excluded own window is on screen.
            let excluded = if !exclude_ids.is_empty() { excluded_windows(&content, exclude_ids) } else { empty };
            let need_custom = excluded.count() > 0;
            let mut pending = Vec::with_capacity(monitors.len());
            for monitor in monitors {
                let filter = if !need_custom {
                    next_filters.get(&monitor.id).cloned()
                } else {
                    // SAFETY: objectAtIndex/displayID/alloc/init on live displays.
                    unsafe {
                        (0..displays.count())
                            .map(|i| displays.objectAtIndex(i))
                            .find(|d| d.displayID() == monitor.id)
                            .map(|d| {
                                SCContentFilter::initWithDisplay_excludingWindows(
                                    SCContentFilter::alloc(),
                                    &d,
                                    &excluded,
                                )
                            })
                    }
                };
                let Some(filter) = filter else {
                    clog!("display {} is not shareable, skipping", monitor.id);
                    continue;
                };
                pending.push(start_shot(monitor, filter));
            }
            *cache = Some(FilterCache { epoch, filters: next_filters });
            finish_shots(pending)?
        }
    };

    // Ask for windows right after the GPU frames finish, overlapped with pixel
    // conversion for both single- and multi-display captures.
    let (shots, windows) = std::thread::scope(|scope| {
        let handles: Vec<_> = raw_images
            .into_iter()
            .map(|(monitor, image, t)| {
                scope.spawn(move || -> Result<(MonitorInfo, SendImage, usize, usize, PixelBuf), String> {
                    let cg = image.get();
                    let (width, height, rgba) = image_to_rgba(&cg)?;
                    if (width, height) != (monitor.pixel_width as usize, monitor.pixel_height as usize) {
                        clog!(
                            "display {} captured at {width}x{height}, display mode says {}x{}",
                            monitor.id, monitor.pixel_width, monitor.pixel_height
                        );
                    }
                    clog!("display {} captured in {} ms", monitor.id, crate::util::now_ms() - t);
                    Ok((monitor, image, width, height, rgba))
                })
            })
            .collect();
        let windows = window_list(own_pid);
        let mut shots = Vec::with_capacity(handles.len());
        for h in handles {
            shots.push(h.join().map_err(|_| "像素转换线程异常".to_string())??);
        }
        Ok::<_, String>((shots, windows))
    })?;

    let frames: Vec<Frame> = shots
        .into_iter()
        .map(|(monitor, image, width, height, rgba)| {
            let local = windows
                .iter()
                .filter_map(|w| {
                    let r = w.rect.intersection(&monitor.rect)?;
                    Some(WinRect {
                        id: w.id,
                        layer: w.layer,
                        pid: w.pid,
                        rect: Rect::new(r.x - monitor.rect.x, r.y - monitor.rect.y, r.w, r.h),
                    })
                })
                .collect();
            Frame {
                monitor,
                width,
                height,
                rgba: Arc::new(rgba),
                windows: local,
                image,
            }
        })
        .collect();
    clog!(
        "captured {} display(s) in {} ms ({})",
        frames.len(),
        crate::util::now_ms() - t0,
        if cache_hit { "cached" } else { "fresh" }
    );
    Ok(frames)
}

/// Encode RGBA8 pixels as PNG. `pixels_per_point` is written as the PNG pixel
/// density so Retina screenshots keep their on-screen size when placed into
/// documents (chat apps ignore it and paste at pixel size, which is also fine).
pub fn encode_png(rgba: &[u8], width: u32, height: u32, pixels_per_point: f64) -> Result<Vec<u8>, String> {
    let estimated = (width as usize).saturating_mul(height as usize) / 2;
    let mut out = Vec::with_capacity(estimated.clamp(4096, 16 * 1024 * 1024));
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    let per_meter = (pixels_per_point * 72.0 / 0.0254).round() as u32;
    if per_meter > 0 {
        encoder.set_pixel_dims(Some(png::PixelDimensions { xppu: per_meter, yppu: per_meter, unit: png::Unit::Meter }));
    }
    let mut writer = encoder.write_header().map_err(|e| format!("PNG 编码失败：{e}"))?;
    writer.write_image_data(rgba).map_err(|e| format!("PNG 编码失败：{e}"))?;
    drop(writer);
    Ok(out)
}

unsafe extern "C-unwind" fn release_pixel_buf(
    info: *mut std::ffi::c_void,
    _data: std::ptr::NonNull<std::ffi::c_void>,
    _size: usize,
) {
    if !info.is_null() {
        // SAFETY: `info` came from `Arc::into_raw` when creating this `CGDataProvider`.
        drop(unsafe { Arc::from_raw(info.cast::<PixelBuf>()) });
    }
}

/// Zero-copy `CGImage` backed directly by an `Arc<PixelBuf>` (`mmap` for large
/// images): avoids copying multi-megabyte pixels into `CFData` / `xzone malloc`
/// and immediately unmaps pages when both the `CGImage` and Rust owners drop.
pub fn rgba_buf_to_image(rgba: Arc<PixelBuf>, width: u32, height: u32) -> Option<CFRetained<CGImage>> {
    rgba_buf_to_image_with_alpha(rgba, width, height, CGImageAlphaInfo::PremultipliedLast)
}

/// Zero-copy `CGImage` with straight alpha (`CGImageAlphaInfo::Last`),
/// preserving partial transparency for clipboard PNGs and pins.
pub fn rgba_buf_to_image_alpha(rgba: Arc<PixelBuf>, width: u32, height: u32) -> Option<CFRetained<CGImage>> {
    rgba_buf_to_image_with_alpha(rgba, width, height, CGImageAlphaInfo::Last)
}

fn rgba_buf_to_image_with_alpha(
    rgba: Arc<PixelBuf>,
    width: u32,
    height: u32,
    alpha: CGImageAlphaInfo,
) -> Option<CFRetained<CGImage>> {
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if expected == 0 || rgba.len() < expected {
        return None;
    }
    let color_space = CGColorSpace::new_device_rgb()?;
    let ptr = rgba.as_ptr();
    let info_ptr = Arc::into_raw(rgba) as *mut std::ffi::c_void;
    // SAFETY: `ptr` points into the heap/mmap backing owned by `Arc<PixelBuf>`
    // kept alive by `info_ptr` until `release_pixel_buf` runs.
    let provider = unsafe {
        CGDataProvider::with_data(info_ptr, ptr.cast(), expected, Some(release_pixel_buf))
    };
    let Some(provider) = provider else {
        // Provider creation failed: reclaim our Arc reference immediately.
        drop(unsafe { Arc::from_raw(info_ptr.cast::<PixelBuf>()) });
        return None;
    };
    let info = CGBitmapInfo(alpha.0 | CGImageByteOrderInfo::OrderDefault.0);
    // SAFETY: provider holds the buffer for `expected` bytes matching `width * height * 4`.
    unsafe {
        CGImage::new(
            width as usize,
            height as usize,
            8,
            32,
            width as usize * 4,
            Some(&color_space),
            info,
            Some(&provider),
            std::ptr::null(),
            true,
            CGColorRenderingIntent(0),
        )
    }
}

/// Build a CGImage from plain RGBA8 pixels (used by tests and small previews).
pub fn rgba_to_image(rgba: &[u8], width: u32, height: u32) -> Option<CFRetained<CGImage>> {
    rgba_buf_to_image(Arc::new(PixelBuf::from_slice(rgba)), width, height)
}

/// Decode a PNG file into RGBA8 (`PixelBuf`, bypassing `xzone malloc` for large
/// layers such as full-screen annotations or clipboard PNGs).
///
/// Every caller feeds it PNGs this app or macOS encoded, so the strict
/// 8-bit-per-channel paths cover reality; anything exotic is refused rather
/// than half-converted.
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
///
/// An opaque layer (the mosaic tool pastes real pixels in) simply replaces the
/// crop, which is what "drawn on top" should mean there too.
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
        // The base is opaque, so the result stays opaque.
    }
    Ok(out)
}

/// Shrink RGBA8 by an integer factor with box averaging (for previews).
pub fn downscale_rgba(rgba: &[u8], width: u32, height: u32, factor: u32) -> (u32, u32, Vec<u8>) {
    if factor <= 1 {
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
///
/// `side_px` is the output size in physical pixels and must be a multiple of
/// the patch side. `(cx, cy)` must be at least `half` pixels away from every
/// edge of the frame.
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
    // Inverting keeps the marks visible on any background.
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
/// span displays (the macOS-native behaviour). Regions that belong to no
/// display — the gap between two screens — are filled dark. Frames are
/// resampled to the highest scale; single-scale setups pay nothing.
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
    // Gaps between displays: a dark shade reads as "desktop behind the mask".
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
                // Nearest-neighbour resample row: crisp for the backdrop.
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
                rect: Rect::new(w.rect.x + f.monitor.rect.x - union.x, w.rect.y + f.monitor.rect.y - union.y, w.rect.w, w.rect.h),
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
mod tests {
    use objc2_core_foundation::{CFGetRetainCount, CFType};

    use super::*;

    /// Retain count of the frame's image, measured the same way every time.
    fn retain_count(frame: &Frame) -> isize {
        let image = frame.cg_image();
        // SAFETY: any CF type can be viewed as the type-erased CFType.
        let cf = unsafe { CFRetained::cast_unchecked::<CFType>(image) };
        CFGetRetainCount(Some(&cf)) as isize
    }

    /// Every accessor must hand out its own reference: a `get` that reuses the
    /// owner's would release the image once per call and free it under us.
    #[test]
    fn image_accessors_keep_the_reference_count_flat() {
        let frame = test_frame(8, 8, 8.0, 8.0);
        let before = retain_count(&frame);
        for _ in 0..50 {
            drop(frame.cg_image());
            drop(frame.crop_image(&IRect { x: 1, y: 1, w: 2, h: 2 }));
            let clone = frame.clone();
            drop(clone.crop_image(&IRect { x: 0, y: 0, w: 4, h: 4 }));
            drop(clone);
        }
        assert_eq!(retain_count(&frame), before);
        // The image is still alive and intact.
        assert_eq!(CGImage::width(Some(&frame.cg_image())), 8);
    }

    #[test]
    fn magnifier_zooms_and_marks_the_center_pixel() {
        // 3x3 frame with a distinct colour per pixel; zoomed 3x → 9x9.
        let rgba: Vec<u8> = (0..9 * 4).map(|i| i as u8).collect();
        let out = render_magnifier(&rgba, 3, 1, 1, 1, 9).unwrap();
        assert_eq!(out.len(), 9 * 9 * 4);
        let px = |x: usize, y: usize| &out[(y * 9 + x) * 4..(y * 9 + x) * 4 + 3];
        // Each source pixel is a 3x3 block; corners keep their colours.
        assert_eq!(px(0, 0), &[0, 1, 2]);
        assert_eq!(px(8, 8), &[32, 33, 34]);
        // The picked pixel (center block, 3..6) is untouched inside its outline.
        assert_eq!(px(4, 4), &[16, 17, 18]);
        // Its outline inverts the colour: (16,17,18) → (239,238,237).
        assert_eq!(px(4, 3), &[239, 238, 237]);
        // Crosshair lines invert what they cross: above the block lies pixel
        // (1,0) = (4,5,6) → (251,250,249).
        assert_eq!(px(4, 0), &[251, 250, 249]);
        // Off-frame requests are refused rather than read out of bounds.
        assert!(render_magnifier(&rgba, 3, 0, 1, 1, 9).is_none());
        assert!(render_magnifier(&rgba, 3, 1, 1, 1, 8).is_none());
    }

    fn test_frame(w: usize, h: usize, logical_w: f64, logical_h: f64) -> Frame {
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

    #[test]
    fn logical_rect_maps_to_pixels() {
        let frame = test_frame(200, 100, 100.0, 50.0);
        let px = frame.to_pixels(&Rect::new(5.0, 5.0, 10.0, 10.0)).unwrap();
        assert_eq!(px, IRect { x: 10, y: 10, w: 20, h: 20 });
        // Selections running past the edge are clamped to the frame.
        let px = frame.to_pixels(&Rect::new(90.0, 40.0, 500.0, 500.0)).unwrap();
        assert_eq!(px, IRect { x: 180, y: 80, w: 20, h: 20 });
        assert_eq!(frame.to_pixels(&Rect::new(200.0, 0.0, 10.0, 10.0)), None);
        // Crop reads the right rows: pixel (x=199, y=1) is index 1*200+199.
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
        // Top-left 2x2 block, channel 0: 0, 4, 16, 20 → mean 10.
        assert_eq!(out[0], 10);
    }

    #[test]
    fn annotation_composite_blends_by_alpha() {
        let base = [10, 20, 30, 255, 200, 150, 100, 255, 1, 2, 3, 255];
        // One fully transparent pixel (base shows through), one opaque
        // (annotation replaces), then a half-transparent one below.
        let over = [0, 0, 0, 0, 255, 0, 0, 255, 90, 90, 90, 128];
        // Length mismatch is an error, not a panic.
        assert!(composite_overlay(&base, &over[..4]).is_err());
        let out = composite_overlay(&base, &over).unwrap();
        assert_eq!(&out[0..4], &[10, 20, 30, 255]); // transparent keeps the base
        assert_eq!(&out[4..8], &[255, 0, 0, 255]); // opaque replaces it
        // 90·128/255 + 1·127/255 + rounding ≈ 45.
        assert_eq!(out[8], ((90 * 128 + 1 * 127 + 127) / 255) as u8);
        assert_eq!(out[11], 255);
    }

    #[test]
    fn align_pixel_dims_handles_rotation_and_edge_cases() {
        // Landscape display with landscape mode pixels: unchanged.
        assert_eq!(align_pixel_dims(1920.0, 1080.0, 3840, 2160), (3840, 2160));
        // Portrait rotated display (bounds 1080x1920) where CGDisplayMode still reports 3840x2160: swapped.
        assert_eq!(align_pixel_dims(1080.0, 1920.0, 3840, 2160), (2160, 3840));
        // Portrait rotated display where CGDisplayMode already reports 2160x3840: unchanged.
        assert_eq!(align_pixel_dims(1080.0, 1920.0, 2160, 3840), (2160, 3840));
        // Square and zero dims: unchanged.
        assert_eq!(align_pixel_dims(1000.0, 1000.0, 2000, 2000), (2000, 2000));
        assert_eq!(align_pixel_dims(1080.0, 1920.0, 0, 0), (0, 0));
    }

    #[test]
    fn swizzle_rows_handles_all_orders_and_padded_stride() {
        // 2x2 image with 12-byte stride (4 bytes padding per row).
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

        // Left display: 2x Retina at (0, 0), logical 4x4 -> 8x8 px (red).
        let m1 = MonitorInfo {
            id: 1,
            rect: Rect::new(0.0, 0.0, 4.0, 4.0),
            scale: 2.0,
            pixel_width: 8,
            pixel_height: 8,
            is_main: true,
        };
        let f1 = Frame::from_rgba(m1, 8, 8, [200, 10, 20, 255].repeat(64));
        // Right display: 1x at (6, 0), logical 4x4 -> 4x4 px (blue), leaving a 2pt (4px) gap.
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
        assert_eq!(px(0, 0), &[200, 10, 20, 255]); // display 1
        assert_eq!(px(9, 4), &[26, 26, 26, 255]);  // gap between displays
        assert_eq!(px(15, 7), &[10, 20, 220, 255]); // display 2 upscaled 2x
    }

    #[test]
    fn zero_copy_cgimage_releases_pixel_buf_on_drop() {
        let buf = Arc::new(PixelBuf::zeroed(512 * 1024));
        assert_eq!(Arc::strong_count(&buf), 1);
        let img = rgba_buf_to_image_alpha(buf.clone(), 512, 256).expect("valid CGImage");
        assert_eq!(Arc::strong_count(&buf), 2);
        drop(img);
        assert_eq!(Arc::strong_count(&buf), 1);
    }

    #[test]
    fn image_to_rgba_region_matches_full_crop_and_rejects_oob() {
        let frame = test_frame(16, 12, 8.0, 6.0);
        let region = IRect { x: 3, y: 2, w: 7, h: 5 };
        let (w, h, cropped) = image_to_rgba_region(&frame.cg_image(), &region).unwrap();
        assert_eq!((w, h), (7, 5));
        let mut expected = frame.crop_rgba(&region);
        // `image_to_rgba_region` outputs opaque pixels (alpha = 255), matching `image_to_rgba`.
        for px in expected.chunks_exact_mut(4) {
            px[3] = 255;
        }
        assert_eq!(cropped, expected);
        assert!(image_to_rgba_region(&frame.cg_image(), &IRect { x: 10, y: 0, w: 7, h: 4 }).is_err());
        assert!(image_to_rgba_region(&frame.cg_image(), &IRect { x: -1, y: 0, w: 4, h: 4 }).is_err());
    }
}
