//! Windows on-device offline text recognition via WinRT `Windows.Media.Ocr`.

use windows::core::{Interface, HSTRING};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::Buffer;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::IBufferByteAccess;

use super::{join_ocr_words, match_ocr_language, Level, OcrLine};
use crate::capture::PlatformImage;

struct ComGuard(bool);

impl ComGuard {
    fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // `S_OK` / `S_FALSE` must be paired with `CoUninitialize`; `RPC_E_CHANGED_MODE`
        // means the thread is already initialized as STA, which WinRT also supports.
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// BCP-47 language tags currently installed for Windows OCR (e.g. `zh-Hans-CN`, `en-US`).
pub fn available_languages() -> Vec<String> {
    let _com = ComGuard::init_mta();
    let Ok(list) = OcrEngine::AvailableRecognizerLanguages() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(len) = list.Size() {
        for i in 0..len {
            if let Ok(lang) = list.GetAt(i) {
                if let Ok(tag) = lang.LanguageTag() {
                    out.push(tag.to_string());
                }
            }
        }
    }
    out
}

fn create_engine(languages: &[String]) -> Result<OcrEngine, String> {
    let avail = available_languages();
    if let Some(tag) = match_ocr_language(languages, &avail) {
        if let Ok(lang) = Language::CreateLanguage(&HSTRING::from(tag)) {
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                return Ok(engine);
            }
        }
    }
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }
    if let Some(first) = avail.first() {
        if let Ok(lang) = Language::CreateLanguage(&HSTRING::from(first.as_str())) {
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                return Ok(engine);
            }
        }
    }
    Err("系统未安装 Windows 文字识别语言包。请在 Windows「设置 → 时间和语言 → 语言和区域」中添加简体中文或英语语言包后重试。".to_string())
}

/// Build a premultiplied BGRA8 WinRT `SoftwareBitmap`, optionally padding tiny
/// crops with white margins so `Windows.Media.Ocr` detects small single lines.
fn build_software_bitmap(
    rgba: &[u8],
    width: u32,
    height: u32,
    pad_x: u32,
    pad_y: u32,
) -> Result<SoftwareBitmap, String> {
    let out_w = width + pad_x * 2;
    let out_h = height + pad_y * 2;
    let byte_len = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("识别图像尺寸溢出")?;

    let buffer = Buffer::Create(byte_len as u32).map_err(|e| format!("创建识别缓冲区失败：{e}"))?;
    buffer.SetLength(byte_len as u32).map_err(|e| format!("设置识别缓冲区长度失败：{e}"))?;

    let access: IBufferByteAccess = buffer.cast().map_err(|e| format!("访问识别缓冲区失败：{e}"))?;
    unsafe {
        let raw_ptr = access.Buffer().map_err(|e| format!("获取识别缓冲区指针失败：{e}"))?;
        let dst = std::slice::from_raw_parts_mut(raw_ptr, byte_len);
        // White opaque background for any padded border (and transparent PNG regions).
        dst.fill(255);
        let src_w = width as usize;
        let dst_w = out_w as usize;
        let px_off = pad_x as usize;
        let py_off = pad_y as usize;
        for y in 0..height as usize {
            let srow = &rgba[y * src_w * 4..(y + 1) * src_w * 4];
            let drow = &mut dst[((y + py_off) * dst_w + px_off) * 4..((y + py_off) * dst_w + px_off + src_w) * 4];
            for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                let a = s[3] as u32;
                if a == 255 {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                } else {
                    // Composite straight-alpha pixels onto white background so
                    // transparent clipboard PNGs stay crisp for OCR.
                    let blend = |c: u8| ((c as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
                    d[0] = blend(s[2]);
                    d[1] = blend(s[1]);
                    d[2] = blend(s[0]);
                    d[3] = 255;
                }
            }
        }
    }

    SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        out_w as i32,
        out_h as i32,
        BitmapAlphaMode::Premultiplied,
    )
    .map_err(|e| format!("构建识别位图失败：{e}"))
}

pub fn recognize_with_options(
    image: &PlatformImage,
    languages: &[String],
    _level: Level,
    _cpu_only: bool,
) -> Result<Vec<OcrLine>, String> {
    if image.width <= 2 || image.height <= 2 {
        return Ok(Vec::new());
    }
    let _com = ComGuard::init_mta();
    let engine = create_engine(languages)?;
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(10_000).max(64);

    // Downscale only if exceeding Windows OCR's maximum dimension.
    let (work_w, work_h, owned_scaled);
    let pixels: &[u8] = if image.width > max_dim || image.height > max_dim {
        let factor = ((image.width.max(image.height) + max_dim - 1) / max_dim).max(2);
        let (sw, sh, scaled) = crate::capture::downscale_rgba(&image.rgba, image.width, image.height, factor);
        work_w = sw;
        work_h = sh;
        owned_scaled = scaled;
        &owned_scaled
    } else {
        work_w = image.width;
        work_h = image.height;
        &image.rgba
    };

    // Windows OCR occasionally misses tightly cropped single lines < 48 px.
    let pad_x = if work_w < 48 { (48 - work_w).div_ceil(2).max(8) } else { 0 };
    let pad_y = if work_h < 48 { (48 - work_h).div_ceil(2).max(8) } else { 0 };

    let bitmap = build_software_bitmap(pixels, work_w, work_h, pad_x, pad_y)?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| format!("启动文字识别失败：{e}"))?
        .join()
        .map_err(|e| format!("文字识别失败：{e}"))?;

    let ocr_lines = result.Lines().map_err(|e| format!("读取识别结果失败：{e}"))?;
    let count = ocr_lines.Size().unwrap_or(0);
    let mut lines = Vec::with_capacity(count as usize);
    let fw = work_w as f64;
    let fh = work_h as f64;

    for i in 0..count {
        let Ok(ocr_line) = ocr_lines.GetAt(i) else { continue };
        let Ok(words) = ocr_line.Words() else { continue };
        let word_count = words.Size().unwrap_or(0);
        if word_count == 0 {
            continue;
        }
        let mut word_texts = Vec::with_capacity(word_count as usize);
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for j in 0..word_count {
            let Ok(word) = words.GetAt(j) else { continue };
            if let Ok(t) = word.Text() {
                word_texts.push(t.to_string());
            }
            if let Ok(rect) = word.BoundingRect() {
                let rx0 = f64::from(rect.X) - pad_x as f64;
                let ry0 = f64::from(rect.Y) - pad_y as f64;
                let rx1 = rx0 + f64::from(rect.Width);
                let ry1 = ry0 + f64::from(rect.Height);
                min_x = min_x.min(rx0);
                min_y = min_y.min(ry0);
                max_x = max_x.max(rx1);
                max_y = max_y.max(ry1);
            }
        }
        let text = join_ocr_words(&word_texts);
        if text.is_empty() {
            continue;
        }
        let x = (min_x / fw).clamp(0.0, 1.0);
        let y = (min_y / fh).clamp(0.0, 1.0);
        let w = ((max_x - min_x) / fw).clamp(0.0, 1.0 - x);
        let h = ((max_y - min_y) / fh).clamp(0.0, 1.0 - y);
        lines.push(OcrLine { text, x, y, w, h });
    }

    lines.sort_by(|a, b| {
        a.y.partial_cmp(&b.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });
    Ok(lines)
}

pub fn prewarm(languages: Vec<String>) {
    let _ = std::thread::Builder::new().name("ocr-prewarm".into()).spawn(move || {
        let started = crate::util::now_ms();
        let avail = available_languages();
        crate::clog!("windows ocr available languages: {:?}", avail);
        let _com = ComGuard::init_mta();
        match create_engine(&languages) {
            Ok(engine) => {
                let lang = engine
                    .RecognizerLanguage()
                    .and_then(|l| l.LanguageTag())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                crate::clog!(
                    "ocr prewarm: Windows.Media.Ocr ({lang}) ready in {} ms",
                    crate::util::now_ms() - started
                );
            }
            Err(e) => crate::clog!("ocr prewarm: {e}"),
        }
    });
}
