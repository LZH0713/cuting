//! On-device, offline text recognition: Apple Vision on macOS and
//! `Windows.Media.Ocr` on Windows.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{available_languages, prewarm, recognize_with_options};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{available_languages, prewarm, recognize_with_options};

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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

/// Recognition quality level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Accurate,
    Fast,
}

// ------------------------------------------------------------------- health

const COOLDOWN_MS: u64 = 60_000;
static LAST_HANG_MS: AtomicU64 = AtomicU64::new(0);

/// Record that an accurate request hung past the caller's give-up deadline.
pub fn mark_hang() {
    LAST_HANG_MS.store(crate::util::now_ms() as u64, Ordering::Relaxed);
}

/// True while a recent hang or session failure makes the in-process OCR
/// pipeline likely to stall or fail again.
pub fn cooling_down() -> bool {
    let last = LAST_HANG_MS.load(Ordering::Relaxed);
    last != 0 && (crate::util::now_ms() as u64).saturating_sub(last) < COOLDOWN_MS
}

// ------------------------------------------------------ isolated subprocess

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

/// Entry point for `cuting --ocr-helper` (invoked before GUI init).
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

/// Run Accurate OCR in a fresh `--ocr-helper` child process with a hard timeout.
/// Synchronous; call from `spawn_blocking`.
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
    let mut cmd = Command::new(exe);
    cmd.arg("--ocr-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("启动独立识别进程失败：{e}"))?;

    let stdin = child.stdin.take().ok_or("无法写入独立识别进程")?;
    let mut stdout = child.stdout.take().ok_or("无法读取独立识别进程输出")?;

    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = stdout.read_to_end(&mut buf);
        res.map(|_| buf)
    });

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

pub(crate) fn is_cjk(c: char) -> bool {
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
                let no_space = prev.text.chars().last().is_some_and(is_cjk)
                    && line.text.chars().next().is_some_and(is_cjk);
                if !no_space {
                    out.push(' ');
                }
            }
        }
        out.push_str(&line.text);
    }
    out
}

/// Join per-word OCR tokens within one visual line (used by Windows OCR, which
/// emits each CJK character as an individual `OcrWord` and would otherwise
/// insert spaces between every Chinese character).
#[allow(dead_code)]
pub(crate) fn join_ocr_words(words: &[String]) -> String {
    let mut out = String::new();
    for w in words {
        let w = w.trim();
        if w.is_empty() {
            continue;
        }
        if let (Some(prev), Some(next)) = (out.chars().last(), w.chars().next()) {
            let no_space = (is_cjk(prev) && is_cjk(next))
                || matches!(next, ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '%' | '，' | '。' | '；' | '：' | '！' | '？' | '、' | '）' | '】' | '》')
                || matches!(prev, '(' | '[' | '{' | '（' | '【' | '《');
            if !no_space {
                out.push(' ');
            }
        }
        out.push_str(w);
    }
    out
}

/// Resolve the first preferred Cuting OCR language tag (e.g. `"zh-Hans"`,
/// `"en-US"`) against the OS's installed BCP-47 recognizer tags (e.g.
/// `"zh-Hans-CN"`, `"en-US"`).
#[allow(dead_code)]
pub(crate) fn match_ocr_language<'a>(preferred: &[String], available: &'a [String]) -> Option<&'a str> {
    let aliases = |pref: &str| -> &'static [&'static str] {
        match pref {
            "zh-Hans" => &["zh-hans-cn", "zh-hans", "zh-cn", "zh-sg", "zh-hans-sg"],
            "zh-Hant" => &["zh-hant-tw", "zh-hant-hk", "zh-hant", "zh-tw", "zh-hk"],
            "en-US" => &["en-us", "en-gb", "en"],
            "ja-JP" => &["ja-jp", "ja"],
            "ko-KR" => &["ko-kr", "ko"],
            _ => &[],
        }
    };
    for pref in preferred {
        let low = pref.to_ascii_lowercase();
        if let Some(hit) = available.iter().find(|a| a.to_ascii_lowercase() == low) {
            return Some(hit.as_str());
        }
        for alias in aliases(pref) {
            if let Some(hit) = available.iter().find(|a| a.to_ascii_lowercase() == *alias) {
                return Some(hit.as_str());
            }
        }
        let primary = low.split('-').next().unwrap_or(&low);
        if let Some(hit) = available.iter().find(|a| {
            let al = a.to_ascii_lowercase();
            al == primary || al.starts_with(&format!("{primary}-"))
        }) {
            return Some(hit.as_str());
        }
    }
    None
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
    fn join_ocr_words_collapses_cjk_spaces_and_keeps_latin_spaces() {
        let words: Vec<String> = ["你", "好", "世", "界", "Hello", "world", "123", "！"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(join_ocr_words(&words), "你好世界 Hello world 123！");
    }

    #[test]
    fn match_ocr_language_maps_cuting_tags_to_windows_tags() {
        let avail: Vec<String> = ["en-US", "zh-Hans-CN", "ja"].into_iter().map(String::from).collect();
        assert_eq!(match_ocr_language(&["zh-Hans".into(), "en-US".into()], &avail), Some("zh-Hans-CN"));
        assert_eq!(match_ocr_language(&["ja-JP".into()], &avail), Some("ja"));
        assert_eq!(match_ocr_language(&["ko-KR".into(), "en-US".into()], &avail), Some("en-US"));
        assert_eq!(match_ocr_language(&["ko-KR".into()], &avail), None);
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

        let mut out = Vec::new();
        assert_eq!(run_helper_io(wire.as_slice(), &mut out), 0);
        let resp: HelperResponse = serde_json::from_slice(&out).unwrap();
        assert!(resp.ok);
        assert!(resp.lines.is_empty());
    }
}
