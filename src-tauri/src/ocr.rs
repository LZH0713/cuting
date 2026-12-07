//! Text recognition with Apple's Vision framework: on-device, free, and good
//! at mixed Chinese/English screenshots.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AnyThread;
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString};
use objc2_vision::{
    VNComputeStageMain, VNImageOption, VNImageRequestHandler, VNRecognizedTextObservation,
    VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
};

/// One recognized line. The box is normalized to the image (0..1) with the
/// origin at the top-left, matching what the frontend draws.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrLine {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Recognition languages to try first, in priority order.
pub const OCR_LANGUAGES: &[(&str, &str)] = &[
    ("zh-Hans", "简体中文"),
    ("zh-Hant", "繁體中文"),
    ("en-US", "英语"),
    ("ja-JP", "日语"),
    ("ko-KR", "韩语"),
];

/// Recognition quality level. Accurate is the default; fast trades accuracy
/// for a small model that never touches the ANE program the accurate level
/// needs. Measured on this machine (macOS 27.2.1, ANECompilerService wedged
/// after the update): accurate stalls ~30 s on a fresh process, fast runs in
/// ~30-50 ms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Accurate,
    Fast,
}

// ------------------------------------------------------------------- health
//
// A Vision pipeline that hung once tends to hang again for a while (the ANE
// compiler service gets wedged after an OS update, then recovers). Requests
// can't be cancelled — `performRequests` just never returns and its worker
// thread is stranded — so instead of letting retries pile up stranded
// threads, remember the hang and let callers route around it.

/// How long after a hang accurate recognition is considered unsafe.
const COOLDOWN_MS: u64 = 60_000;

static LAST_HANG_MS: AtomicU64 = AtomicU64::new(0);

/// Record that an accurate request hung past the caller's give-up deadline.
pub fn mark_hang() {
    LAST_HANG_MS.store(crate::util::now_ms() as u64, Ordering::Relaxed);
}

/// True while a recent hang or session failure makes the in-process Vision
/// pipeline likely to stall or fail again.
pub fn cooling_down() -> bool {
    let last = LAST_HANG_MS.load(Ordering::Relaxed);
    last != 0 && (crate::util::now_ms() as u64).saturating_sub(last) < COOLDOWN_MS
}

/// Format a Vision `NSError` with its domain, code, and description so failures
/// are actionable in both the UI and `app.log`.
fn format_vision_error(err: &NSError) -> String {
    let desc = err.localizedDescription().to_string();
    let domain = err.domain().to_string();
    let code = err.code();
    let reason = err.localizedFailureReason().map(|r| r.to_string());
    crate::clog!(
        "vision error: domain={domain} code={code} desc={desc:?} reason={reason:?}"
    );
    format!("文字识别失败：{desc}（{domain} #{code}）")
}

/// Recognize text in `image` at `level` with explicit CPU/default compute
/// selection. CPU-bound and synchronous; run it on a blocking thread.
///
/// Running `Accurate` with `cpu_only = true` avoids Apple Neural Engine
/// (`ANECompilerService`) compilation stalls and Metal/GPU context eviction in
/// long-running menu-bar processes, while keeping full CJK/Latin accuracy and
/// matching or beating ANE latency on single screenshot crops.
pub fn recognize_with_options(
    image: &CGImage,
    languages: &[String],
    level: Level,
    cpu_only: bool,
) -> Result<Vec<OcrLine>, String> {
    // Vision rejects images whose width or height is <= 2 px with Code=13.
    // No readable text fits in a 2 px strip, so return empty cleanly.
    if CGImage::width(Some(image)) <= 2 || CGImage::height(Some(image)) <= 2 {
        return Ok(Vec::new());
    }
    // Vision autoreleases heavily, and blocking-pool threads have no autorelease
    // pool of their own: without one every request would leak until the thread dies.
    objc2::rc::autoreleasepool(|_| recognize_inner(image, languages, level, cpu_only))
}

/// Pin a Vision request to the CPU compute device via the macOS 14+
/// `setComputeDevice:forComputeStage:` API, falling back to `setUsesCPUOnly`.
fn pin_to_cpu(request: &VNRequest) {
    let mut pinned = false;
    // SAFETY: `VNComputeStageMain` is an immutable framework string constant.
    if let Some(stage) = unsafe { VNComputeStageMain } {
        // SAFETY: plain query on a live `VNRequest`.
        if let Ok(map) = unsafe { request.supportedComputeStageDevicesAndReturnError() } {
            if let Some(devices) = map.objectForKey(stage) {
                for i in 0..devices.count() {
                    let dev = devices.objectAtIndex(i);
                    // SAFETY: every Objective-C protocol object is a valid `AnyObject`.
                    let cls = unsafe { &*Retained::as_ptr(&dev).cast::<AnyObject>() }
                        .class()
                        .name()
                        .to_string_lossy();
                    if cls.contains("CPU") {
                        // SAFETY: `dev` came directly from `supportedComputeStageDevices`.
                        unsafe { request.setComputeDevice_forComputeStage(Some(&*dev), stage) };
                        pinned = true;
                        break;
                    }
                }
            }
        }
    }
    if !pinned {
        // SAFETY: fallback property setter on a newly created `VNRequest`.
        #[allow(deprecated)]
        unsafe {
            request.setUsesCPUOnly(true);
        }
    }
}

fn recognize_inner(
    image: &CGImage,
    languages: &[String],
    level: Level,
    cpu_only: bool,
) -> Result<Vec<OcrLine>, String> {
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(match level {
        Level::Accurate => VNRequestTextRecognitionLevel::Accurate,
        Level::Fast => VNRequestTextRecognitionLevel::Fast,
    });
    if cpu_only {
        pin_to_cpu(&request);
    }
    if languages.is_empty() {
        request.setAutomaticallyDetectsLanguage(true);
    } else {
        let langs: Vec<Retained<NSString>> = languages.iter().map(|l| NSString::from_str(l)).collect();
        request.setRecognitionLanguages(&NSArray::from_retained_slice(&langs));
    }
    request.setUsesLanguageCorrection(true);

    let options: Retained<NSDictionary<VNImageOption, objc2::runtime::AnyObject>> = NSDictionary::new();
    // SAFETY: `alloc` is paired with `init`; `image` outlives the call.
    let handler = unsafe { VNImageRequestHandler::initWithCGImage_options(VNImageRequestHandler::alloc(), image, &options) };
    let as_request: &VNRequest = &request;
    handler
        .performRequests_error(&NSArray::from_slice(&[as_request]))
        .map_err(|e| format_vision_error(&e))?;

    let observations = request.results().map(|r| r.to_vec()).unwrap_or_default();
    let mut lines: Vec<OcrLine> = observations
        .into_iter()
        .filter_map(|obs| top_candidate(&obs))
        .collect();
    lines.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal).then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal)));
    Ok(lines)
}

/// Warm the accurate CPU pipeline once in the background so the user's first
/// screenshot is snappy. Never panics, never errors outward.
pub fn prewarm(languages: Vec<String>) {
    let spawned = std::thread::Builder::new().name("ocr-prewarm".into()).spawn(move || {
        // Any small image works: the point is loading the model, not the text.
        let (w, h) = (128usize, 32usize);
        let mut rgba = vec![255u8; w * h * 4];
        for row in 8..16 {
            for x in (0..w).step_by(2) {
                let at = (row * w + x) * 4;
                rgba[at..at + 3].fill(0);
            }
        }
        let Some(image) = crate::capture::rgba_to_image(&rgba, w as u32, h as u32) else {
            crate::clog!("ocr prewarm: could not build the warm-up image");
            return;
        };
        objc2::rc::autoreleasepool(|_| {
            let started = crate::util::now_ms();
            match recognize_inner(&image, &languages, Level::Accurate, true) {
                Ok(_) => crate::clog!("ocr prewarm: pipeline ready in {} ms", crate::util::now_ms() - started),
                Err(e) => crate::clog!("ocr prewarm failed: {e}"),
            }
        });
    });
    if spawned.is_err() {
        crate::clog!("ocr prewarm: could not spawn the warm-up thread");
    }
}

// ------------------------------------------------------ isolated subprocess
//
// In long-running macOS menu-bar apps (especially across sleep/wake cycles),
// Apple's process-global Vision/CoreRecognition session can become permanently
// poisoned (`The operation couldn't be completed` / `CRImageReaderError`) until
// the process restarts. Running `--ocr-helper` in a short-lived child process
// starts a fresh Vision session and recovers full Accurate CJK/Latin OCR
// without restarting Cuting.

/// Hard ceiling on helper RGBA payload (256 MiB, well above a 6K display).
const MAX_HELPER_BYTES: usize = 256 * 1024 * 1024;
const MAX_HELPER_LANGS_BYTES: usize = 16 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct HelperResponse {
    ok: bool,
    #[serde(default)]
    lines: Vec<OcrLine>,
    #[serde(default)]
    error: Option<String>,
}

fn write_helper_request(
    mut out: impl Write,
    rgba: &[u8],
    width: u32,
    height: u32,
    languages: &[String],
) -> Result<(), String> {
    let langs_json = serde_json::to_vec(languages).map_err(|e| format!("序列化识别语言失败：{e}"))?;
    out.write_all(&width.to_le_bytes()).map_err(|e| format!("发送识别图像失败：{e}"))?;
    out.write_all(&height.to_le_bytes()).map_err(|e| format!("发送识别图像失败：{e}"))?;
    out.write_all(&(langs_json.len() as u32).to_le_bytes())
        .map_err(|e| format!("发送识别图像失败：{e}"))?;
    out.write_all(&langs_json).map_err(|e| format!("发送识别图像失败：{e}"))?;
    out.write_all(rgba).map_err(|e| format!("发送识别图像失败：{e}"))?;
    out.flush().map_err(|e| format!("发送识别图像失败：{e}"))?;
    Ok(())
}

fn read_helper_request(mut input: impl Read) -> Result<(u32, u32, Vec<String>, Vec<u8>), String> {
    let mut header = [0u8; 12];
    input.read_exact(&mut header).map_err(|e| format!("读取识别请求头失败：{e}"))?;
    let width = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let height = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let langs_len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if langs_len > MAX_HELPER_LANGS_BYTES {
        return Err("识别语言参数过大".to_string());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("识别图像尺寸溢出")?;
    if expected == 0 || expected > MAX_HELPER_BYTES {
        return Err(format!("识别图像尺寸异常：{width}x{height}"));
    }
    let mut langs_buf = vec![0u8; langs_len];
    input.read_exact(&mut langs_buf).map_err(|e| format!("读取识别语言失败：{e}"))?;
    let languages: Vec<String> = serde_json::from_slice(&langs_buf).map_err(|e| format!("解析识别语言失败：{e}"))?;
    let mut rgba = vec![0u8; expected];
    input.read_exact(&mut rgba).map_err(|e| format!("读取识别像素失败：{e}"))?;
    Ok((width, height, languages, rgba))
}

/// Entry point for `cuting --ocr-helper` (invoked before Tauri/AppKit init).
pub fn run_helper_io(input: impl Read, mut output: impl Write) -> i32 {
    let outcome: Result<Vec<OcrLine>, String> = (|| {
        let (width, height, languages, rgba) = read_helper_request(input)?;
        if width <= 2 || height <= 2 {
            return Ok(Vec::new());
        }
        let image = crate::capture::rgba_to_image(&rgba, width, height).ok_or("无法构建识别图像")?;
        recognize_with_options(&image, &languages, Level::Accurate, true)
            .or_else(|_| recognize_with_options(&image, &languages, Level::Accurate, false))
    })();
    let (code, resp) = match outcome {
        Ok(lines) => (0, HelperResponse { ok: true, lines, error: None }),
        Err(err) => (1, HelperResponse { ok: false, lines: Vec::new(), error: Some(err) }),
    };
    let _ = serde_json::to_writer(&mut output, &resp);
    let _ = output.flush();
    code
}

/// Run Accurate Vision OCR in a fresh `--ocr-helper` child process with a hard
/// timeout. Synchronous; call from `spawn_blocking`.
pub fn recognize_via_helper(
    rgba: &[u8],
    width: u32,
    height: u32,
    languages: &[String],
    timeout: Duration,
) -> Result<Vec<OcrLine>, String> {
    if width <= 2 || height <= 2 {
        return Ok(Vec::new());
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let mut child = Command::new(exe)
        .arg("--ocr-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动独立识别进程失败：{e}"))?;

    let stdin = child.stdin.take().ok_or("无法写入独立识别进程")?;
    let mut stdout = child.stdout.take().ok_or("无法读取独立识别进程输出")?;

    // Drain stdout on a helper thread so the child can never block writing a
    // large JSON payload while we wait or write stdin.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = stdout.read_to_end(&mut buf);
        res.map(|_| buf)
    });

    // Write stdin on a thread as well, in case the child exits early and the
    // pipe buffer fills before `try_wait` checks timeout.
    let expected = (width as usize) * (height as usize) * 4;
    let payload_rgba = rgba.get(..expected).ok_or("识别像素数据不完整")?.to_vec();
    let payload_langs = languages.to_vec();
    let writer = std::thread::spawn(move || write_helper_request(stdin, &payload_rgba, width, height, &payload_langs));

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = writer.join();
                    let _ = reader.join();
                    return Err("独立识别进程超时".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待独立识别进程失败：{e}"));
            }
        }
    }

    let write_res = writer.join().unwrap_or_else(|_| Err("写入独立识别进程异常".to_string()));
    let stdout_bytes = reader
        .join()
        .map_err(|_| "读取独立识别进程异常".to_string())?
        .map_err(|e| format!("读取独立识别进程失败：{e}"))?;

    if let Ok(resp) = serde_json::from_slice::<HelperResponse>(&stdout_bytes) {
        if resp.ok {
            return Ok(resp.lines);
        }
        return Err(resp.error.unwrap_or_else(|| "独立识别进程返回未知错误".to_string()));
    }
    write_res?;
    Err("独立识别进程返回了无法解析的结果".to_string())
}

fn top_candidate(obs: &VNRecognizedTextObservation) -> Option<OcrLine> {
    // SAFETY: plain getters on a Vision observation.
    let (text, box_) = unsafe {
        let text = obs.topCandidates(1).firstObject()?;
        (text.string().to_string(), obs.boundingBox())
    };
    Some(OcrLine {
        text,
        x: box_.origin.x,
        y: 1.0 - (box_.origin.y + box_.size.height),
        w: box_.size.width,
        h: box_.size.height,
    })
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF
    )
}

/// Two lines sit in the same visual row when their centers are closer than 60%
/// of the taller line's height.
fn same_row(a: &OcrLine, b: &OcrLine) -> bool {
    let (ca, cb) = (a.y + a.h / 2.0, b.y + b.h / 2.0);
    (ca - cb).abs() <= a.h.max(b.h) * 0.6
}

/// Join lines into text: a line break between rows, and between neighbors in
/// one row a space unless both sides are CJK (Chinese doesn't use spaces).
pub fn lines_to_text(lines: &[OcrLine]) -> String {
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            let prev = &lines[i - 1];
            if !same_row(prev, line) {
                out.push('\n');
            } else {
                let no_space = prev.text.chars().last().is_some_and(is_cjk) && line.text.chars().next().is_some_and(is_cjk);
                if !no_space {
                    out.push(' ');
                }
            }
        }
        out.push_str(&line.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x: f64, y: f64) -> OcrLine {
        OcrLine { text: text.to_string(), x, y, w: 0.1, h: 0.05 }
    }

    #[test]
    fn rows_and_cjk_spacing() {
        let lines = vec![
            line("Hello", 0.0, 0.0),
            line("world", 0.2, 0.0),
            line("你好", 0.0, 0.1),
            line("世界", 0.2, 0.1),
            line("混合mix", 0.4, 0.1),
        ];
        assert_eq!(lines_to_text(&lines), "Hello world\n你好世界混合mix");
    }

    #[test]
    fn slightly_offset_lines_stay_in_one_row() {
        let a = OcrLine { text: "a".into(), x: 0.0, y: 0.100, w: 0.1, h: 0.040 };
        let b = OcrLine { text: "b".into(), x: 0.2, y: 0.105, w: 0.1, h: 0.040 };
        assert!(same_row(&a, &b));
        let c = OcrLine { text: "c".into(), x: 0.2, y: 0.150, w: 0.1, h: 0.040 };
        assert!(!same_row(&a, &c));
    }

    #[test]
    fn helper_protocol_round_trips_and_handles_tiny_images() {
        let mut wire = Vec::new();
        let rgba = vec![255u8; 2 * 10 * 4];
        let langs = vec!["zh-Hans".to_string(), "en-US".to_string()];
        write_helper_request(&mut wire, &rgba, 2, 10, &langs).unwrap();
        let (w, h, decoded_langs, decoded_rgba) = read_helper_request(wire.as_slice()).unwrap();
        assert_eq!((w, h), (2, 10));
        assert_eq!(decoded_langs, langs);
        assert_eq!(decoded_rgba, rgba);

        // <= 2 px dimension returns an empty result cleanly instead of Vision error #13.
        let mut out = Vec::new();
        assert_eq!(run_helper_io(wire.as_slice(), &mut out), 0);
        let resp: HelperResponse = serde_json::from_slice(&out).unwrap();
        assert!(resp.ok);
        assert!(resp.lines.is_empty());
    }

    #[test]
    fn tiny_cgimage_returns_empty_without_vision_error() {
        let rgba = vec![255u8; 2 * 64 * 4];
        let image = crate::capture::rgba_to_image(&rgba, 2, 64).unwrap();
        let lines = recognize_with_options(&image, &["zh-Hans".into(), "en-US".into()], Level::Accurate, true).unwrap();
        assert!(lines.is_empty());
    }

    /// End-to-end through the real Vision framework. Needs the fixture from
    /// `scripts/make-ocr-fixture.swift`; run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs scripts/make-ocr-fixture.swift to run first"]
    fn vision_recognizes_fixture() {
        let bytes = std::fs::read("target/ocr-fixture.png").expect("fixture; run scripts/make-ocr-fixture.swift");
        let (_, _, rgba) = crate::capture::decode_png(&bytes).unwrap();
        let image = crate::capture::rgba_to_image(&rgba, 900, 220).unwrap();
        let langs = vec!["zh-Hans".to_string(), "en-US".to_string()];
        let lines = recognize_with_options(&image, &langs, Level::Accurate, true).expect("recognition");
        let text = lines_to_text(&lines);
        assert!(text.contains("Hello"), "english missing in: {text:?}");
        assert!(text.contains("你好"), "chinese missing in: {text:?}");
        assert!(text.contains("12345"), "digits missing in: {text:?}");
    }
}
