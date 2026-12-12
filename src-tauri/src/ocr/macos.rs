//! macOS text recognition with Apple's Vision framework.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AnyThread;
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString};
use objc2_vision::{
    VNComputeStageMain, VNImageOption, VNImageRequestHandler, VNRecognizedTextObservation,
    VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
};

use super::{Level, OcrLine, OCR_LANGUAGES};
use crate::capture::PlatformImage;

pub fn available_languages() -> Vec<String> {
    OCR_LANGUAGES.iter().map(|(code, _)| (*code).to_string()).collect()
}

fn format_vision_error(err: &NSError) -> String {
    let desc = err.localizedDescription().to_string();
    let domain = err.domain().to_string();
    let code = err.code();
    let reason = err.localizedFailureReason().map(|r| r.to_string());
    crate::clog!("vision error: domain={domain} code={code} desc={desc:?} reason={reason:?}");
    format!("文字识别失败：{desc}（{domain} #{code}）")
}

pub fn recognize_with_options(
    image: &PlatformImage,
    languages: &[String],
    level: Level,
    cpu_only: bool,
) -> Result<Vec<OcrLine>, String> {
    if CGImage::width(Some(image)) <= 2 || CGImage::height(Some(image)) <= 2 {
        return Ok(Vec::new());
    }
    objc2::rc::autoreleasepool(|_| recognize_inner(image, languages, level, cpu_only))
}

fn pin_to_cpu(request: &VNRequest) {
    let mut pinned = false;
    if let Some(stage) = unsafe { VNComputeStageMain } {
        if let Ok(map) = unsafe { request.supportedComputeStageDevicesAndReturnError() } {
            if let Some(devices) = map.objectForKey(stage) {
                for i in 0..devices.count() {
                    let dev = devices.objectAtIndex(i);
                    let cls = unsafe { &*Retained::as_ptr(&dev).cast::<AnyObject>() }
                        .class()
                        .name()
                        .to_string_lossy();
                    if cls.contains("CPU") {
                        unsafe { request.setComputeDevice_forComputeStage(Some(&*dev), stage) };
                        pinned = true;
                        break;
                    }
                }
            }
        }
    }
    if !pinned {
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
    lines.sort_by(|a, b| {
        a.y.partial_cmp(&b.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });
    Ok(lines)
}

pub fn prewarm(languages: Vec<String>) {
    let spawned = std::thread::Builder::new().name("ocr-prewarm".into()).spawn(move || {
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

fn top_candidate(obs: &VNRecognizedTextObservation) -> Option<OcrLine> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::lines_to_text;

    #[test]
    fn tiny_cgimage_returns_empty_without_vision_error() {
        let rgba = vec![255u8; 2 * 64 * 4];
        let image = crate::capture::rgba_to_image(&rgba, 2, 64).unwrap();
        let lines = recognize_with_options(&image, &["zh-Hans".into(), "en-US".into()], Level::Accurate, true).unwrap();
        assert!(lines.is_empty());
    }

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
