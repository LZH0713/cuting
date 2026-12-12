//! Manual-scroll long screenshot: the user picks a region, scrolls the page
//! themselves, and this module keeps capturing the region and stitching every
//! new row into one tall image.
//!
//! Why manual scrolling: driving the target app with synthetic wheel events
//! needs the Accessibility permission, and several apps ignore such events
//! anyway. Positional scrolling works everywhere, so the only thing we do is
//! watch for new content every `TICK` milliseconds and extend the canvas.
//!
//! Threads: one background thread captures (ScreenCaptureKit calls must stay
//! off the main thread, same as `capture_all`); window and AppKit work hops to
//! the main thread via `run_on_main_thread`. The job lives in
//! `AppState.scroll`, guarded by its mutex; `stop` ends the loop from anywhere.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
#[cfg(target_os = "macos")]
use objc2::MainThreadMarker;
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSScreenSaverWindowLevel, NSWindow, NSWindowCollectionBehavior};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::capture::{self, IRect};
use crate::clog;
use crate::geo::{MonitorInfo, Rect};
use crate::mem::PixelBuf;
use crate::util::{file_stamp, lock, now_ms};
use crate::AppState;

pub const OUTLINE_LABEL: &str = "scroll-outline";
pub const PANEL_LABEL: &str = "scroll-panel";
/// The self test's auto-scrolling driver window (see `ensure_driver_window`).
pub const DRIVER_LABEL: &str = "scroll-driver";

/// How often to look for new content. Fast enough that a normal wheel/trackpad
/// scroll never outruns the overlap the stitcher needs, and short enough that
/// a scrolling page with a fixed rhythm (every ~1 s) can never stay
/// phase-locked with the ticks: consecutive identical frames — the settle
/// trigger — then appear within a few hundred milliseconds of any pause.
/// (ScreenCaptureKit state is cached per session, so a tick is cheap.)
const TICK: Duration = Duration::from_millis(150);
/// PNG height cap: beyond this, tools and chat apps start choking on the image.
const MAX_HEIGHT_PX: usize = 20_000;
/// Consecutive failed captures before we give up (the display went away, or
/// the session was invalidated system-wide).
const MAX_MISSES: u32 = 40;
/// A scroll session that has found no new content for this long ends itself,
/// so a forgotten panel doesn't capture the screen forever.
const IDLE_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// Width of the live preview image in the control panel (2x sharp at ~240 pt).
const PREVIEW_WIDTH: u32 = 480;
/// Minimum gap between panel preview updates.
const PREVIEW_THROTTLE_MS: u64 = 300;
const PANEL_WIDTH: f64 = 268.0;
const PANEL_MIN_HEIGHT: f64 = 380.0;
const PANEL_MAX_HEIGHT: f64 = 640.0;

// ------------------------------------------------------------------ stitching

/// The growing image: `rgba` is top-down with stride `width * 4`.
pub struct Stitched {
    pub width: usize,
    pub height: usize,
    pub rgba: PixelBuf,
}

impl Stitched {
    /// Append the new rows of `frame` (height `frame_h`) below the canvas.
    /// `offset` is how far the content scrolled down, i.e. frame rows
    /// `[height - offset .. frame_h)` are the new content.
    fn append(&mut self, frame: &[u8], frame_h: usize, offset: usize) {
        let w = self.width;
        let old_h = self.height;
        let new_rows = frame_h + offset - old_h;
        let src = (old_h - offset) * w * 4;
        self.rgba.extend_from_slice(&frame[src..]);
        self.height = old_h + new_rows;
    }
}

pub mod stitch {
    //! Pure pixel matching, unit-tested without ScreenCaptureKit.

    /// Rows of the reference strip taken from the canvas. Long enough to be
    /// distinctive, short enough to survive a fast scroll.
    const STRIP_MAX: usize = 24;
    /// Column subsampling: every Nth physical pixel participates.
    const COL_STEP: usize = 4;
    /// A candidate counts as a match below this mean absolute difference
    /// (0–255 grayscale units).
    const MEAN_DIFF_MAX: i64 = 10;
    /// Minimum mean absolute deviation (times 2, so `3` means 1.5 grayscale
    /// units) for a strip to count as textured instead of solid padding.
    const FLAT_DEV_2X: i64 = 3;
    /// Row-step while walking up for a textured strip.
    const WALK_STEP: usize = 16;
    /// Minimum / maximum walk-up range from the canvas bottom.
    const WALK_MIN: usize = 400;
    const WALK_MAX: usize = 2400;
    /// Gap between the primary and the verification strip (one UI row).
    const VERIFY_OFFSET: usize = 160;
    /// Maximum primary candidates to cross-check per anchor.
    const MAX_VERIFY_CANDIDATES: usize = 16;

    #[inline]
    fn gray_of(px: &[u8]) -> u8 {
        ((px[0] as u16 * 3 + px[1] as u16 * 4 + px[2] as u16) >> 3) as u8
    }

    /// Fill `out` with pair-blurred, column-subsampled grayscale samples from
    /// `buf` starting at row `y0`, and return the strip's total absolute
    /// deviation from its mean (`0` when flat).
    fn sample_strip(buf: &[u8], width: usize, y0: usize, pairs: usize, ncols: usize, out: &mut [u8]) -> i64 {
        for (k, row) in out.chunks_exact_mut(ncols).enumerate() {
            let r0 = (y0 + k * 2) * width;
            let r1 = (y0 + k * 2 + 1) * width;
            for (c, slot) in row.iter_mut().enumerate() {
                let col = c * COL_STEP;
                let g0 = gray_of(&buf[(r0 + col) * 4..]) as u16;
                let g1 = gray_of(&buf[(r1 + col) * 4..]) as u16;
                *slot = ((g0 + g1) >> 1) as u8;
            }
        }
        let samples = (pairs * ncols) as i64;
        let sum: i64 = out.iter().map(|&v| v as i64).sum();
        let mean = sum / samples;
        let dev: i64 = out.iter().map(|&v| (v as i64 - mean).abs()).sum();
        if dev * 2 < samples * FLAT_DEV_2X {
            0
        } else {
            dev
        }
    }

    /// SAD between `strip_px` and `frame_blur` starting at row `s`, aborting
    /// early once `sad >= limit`.
    fn strip_sad(strip_px: &[u8], frame_blur: &[u8], s: usize, ncols: usize, limit: i64) -> i64 {
        let mut sad = 0i64;
        for (k, srow) in strip_px.chunks_exact(ncols).enumerate() {
            let base = (s + k * 2) * ncols;
            let frow = &frame_blur[base..base + ncols];
            let row_sad: u32 = frow
                .iter()
                .zip(srow.iter())
                .map(|(&f, &r)| f.abs_diff(r) as u32)
                .sum();
            sad += row_sad as i64;
            if sad >= limit {
                break;
            }
        }
        sad
    }

    /// Where does `frame` continue `stitched`?
    ///
    /// Returns how far the content scrolled down (`d`): frame row `i` shows
    /// canvas row `d + i`, so `frame[height - d ..]` is the new content to
    /// append (empty when `d + frame_h <= height`, i.e. everything was already
    /// on the canvas). `None` means no confident match — the user scrolled
    /// more than a frame in one tick, or the content jumped.
    ///
    /// Two real-world quirks shape the algorithm:
    ///
    /// * macOS settles a scroll gesture at *fractional* pixels, where every
    ///   rendered row blends its neighbours and a row-exact comparison misses
    ///   by one row everywhere. Rows are therefore compared in pairs
    ///   (vertically box-blurred), with the blur grid moving with each
    ///   candidate so the search keeps 1 px granularity.
    /// * The canvas's bottom rows are often *solid padding* or a fixed/repeated
    ///   UI band. The strip therefore starts at the canvas bottom and walks
    ///   upward until it finds a textured anchor whose candidates pass
    ///   two-strip verification, rather than giving up on the first flat or
    ///   aliasing band.

    /// `scroll_offset_scored` plus the best candidate's mean difference, for
    /// diagnostics: a value near the gate means "almost matched", a huge one
    /// means the pixels don't line up at all (wrong geometry, or the content
    /// never scrolled between the two frames).
    pub fn scroll_offset_scored(
        stitched: &[u8],
        stitched_h: usize,
        frame: &[u8],
        frame_h: usize,
        width: usize,
    ) -> (Option<usize>, f64) {
        let strip = STRIP_MAX.min(stitched_h).min(frame_h) & !1; // even: row pairs
        if strip < 4 || width == 0 {
            return (None, f64::INFINITY);
        }
        // A buffer shorter than its declared geometry is an inconsistent state
        // (the pixels were taken out but the height stayed) — refuse to match
        // rather than index into it.
        if stitched.len() < stitched_h * width * 4 || frame.len() < frame_h * width * 4 {
            return (None, f64::INFINITY);
        }
        let pairs = strip / 2;
        let ncols = (width + COL_STEP - 1) / COL_STEP;
        let samples = (pairs * ncols) as i64;
        let gate = MEAN_DIFF_MAX * samples;

        // Precompute pair-blurred grayscale values for `frame` once into a
        // contiguous `u8` table so every candidate search does linear memory
        // reads that auto-vectorize cleanly instead of strided RGBA lookups.
        let mut frame_blur = vec![0u8; (frame_h - 1) * ncols];
        let mut prev_gray = vec![0u8; ncols];
        for (c, slot) in prev_gray.iter_mut().enumerate() {
            *slot = gray_of(&frame[c * COL_STEP * 4..]);
        }
        for r in 0..(frame_h - 1) {
            let next_row = (r + 1) * width;
            let dst = &mut frame_blur[r * ncols..(r + 1) * ncols];
            for (c, (prev, out)) in prev_gray.iter_mut().zip(dst.iter_mut()).enumerate() {
                let g = gray_of(&frame[(next_row + c * COL_STEP) * 4..]);
                *out = ((*prev as u16 + g as u16) >> 1) as u8;
                *prev = g;
            }
        }

        // Reusable strip buffers across anchor walks.
        let mut strip_px = vec![0u8; pairs * ncols];
        let mut verify_px = vec![0u8; pairs * ncols];
        let mut candidates: Vec<(i64, usize)> = Vec::new();

        // Walk the strip anchor up from the bottom until it holds texture and
        // passes unambiguous two-strip verification.
        let mut best_overall = f64::INFINITY;
        let mut fallback_ambiguous: Option<(i64, usize, f64)> = None;
        let mut verified_matches: Vec<(i64, usize, i64)> = Vec::new();
        let mut y0 = stitched_h.saturating_sub(strip);
        let max_walk = frame_h.saturating_sub(strip + 32).clamp(WALK_MIN, WALK_MAX);
        let floor = stitched_h.saturating_sub(max_walk).min(y0);
        loop {
            let dev = sample_strip(stitched, width, y0, pairs, ncols, &mut strip_px);
            if dev > 0 {
                // Require the match error to be strictly smaller than matching
                // a flat solid strip (`sad ≈ dev`), so a sparse border or single
                // line of text never passes against blank background.
                let effective_gate = gate.min((dev * 2) / 3);
                if effective_gate > 0 {
                    candidates.clear();
                    for s in 0..=(frame_h.saturating_sub(strip)) {
                        // d == 0 ("frame is the canvas's continuation, nothing
                        // new") must stay a candidate: the caller filters it,
                        // and excluding it here would let periodic content win
                        // with a wrong, non-zero offset on identical frames.
                        let Some(d) = y0.checked_sub(s) else { continue };
                        let sad = strip_sad(&strip_px, &frame_blur, s, ncols, effective_gate);
                        if sad < effective_gate {
                            candidates.push((sad, d));
                        }
                    }
                    if !candidates.is_empty() {
                        candidates.sort_unstable();
                        best_overall = best_overall.min(candidates[0].0 as f64 / samples as f64);
                        let unique_near_tie = candidates.iter().all(|&(sad, d)| {
                            d.abs_diff(candidates[0].1) <= 4 || sad > candidates[0].0 + samples
                        });

                        verified_matches.clear();
                        for &(sad, d) in candidates.iter().take(MAX_VERIFY_CANDIDATES) {
                            let s = y0 - d;
                            // Pick a verification anchor: prefer one UI row
                            // above, falling back to below (when `y0` walked
                            // up) or the farthest non-overlapping strip above.
                            let verify_pair = if s >= VERIFY_OFFSET && y0 >= VERIFY_OFFSET {
                                Some((y0 - VERIFY_OFFSET, s - VERIFY_OFFSET))
                            } else if y0 + VERIFY_OFFSET + strip <= stitched_h
                                && s + VERIFY_OFFSET + strip <= frame_h
                            {
                                Some((y0 + VERIFY_OFFSET, s + VERIFY_OFFSET))
                            } else {
                                let span = s.min(y0);
                                (span >= strip).then_some((y0 - span, s - span))
                            };
                            let verify_sad = match verify_pair {
                                Some((y0v, sv)) => {
                                    let vdev = sample_strip(stitched, width, y0v, pairs, ncols, &mut verify_px);
                                    if vdev == 0 {
                                        // Verification strip is flat: safe only
                                        // if the primary match has no near-ties.
                                        unique_near_tie.then_some(0)
                                    } else {
                                        let vgate = gate.min((vdev * 2) / 3);
                                        if vgate > 0 {
                                            let vsad = strip_sad(&verify_px, &frame_blur, sv, ncols, vgate);
                                            (vsad < vgate).then_some(vsad)
                                        } else {
                                            None
                                        }
                                    }
                                }
                                None => unique_near_tie.then_some(0),
                            };
                            if let Some(vsad) = verify_sad {
                                verified_matches.push((sad + vsad, d, sad));
                            }
                        }

                        if !verified_matches.is_empty() {
                            verified_matches.sort_unstable();
                            let (best_tot, best_d, best_sad) = verified_matches[0];
                            let score = best_sad as f64 / samples as f64;
                            let ambiguous = verified_matches.iter().any(|&(tot, d, _)| {
                                d.abs_diff(best_d) > 4 && tot <= best_tot + samples
                            });
                            if !ambiguous {
                                return (Some(best_d), score);
                            }
                            if fallback_ambiguous.map_or(true, |(prev_tot, _, _)| best_tot < prev_tot) {
                                fallback_ambiguous = Some((best_tot, best_d, score));
                            }
                        }
                    }
                }
            }
            if y0 <= floor {
                return match fallback_ambiguous {
                    Some((_, d, score)) => (Some(d), score),
                    None => (None, best_overall),
                };
            }
            y0 = y0.saturating_sub(WALK_STEP).max(floor);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::mem::PixelBuf;
        use crate::scroll::Stitched;

        fn scroll_offset(stitched: &[u8], sh: usize, frame: &[u8], fh: usize, w: usize) -> Option<usize> {
            scroll_offset_scored(stitched, sh, frame, fh, w).0
        }

        const W: usize = 40;
        /// Tall enough that the 24-row reference strip stays visible in a
        /// frame scrolled by up to ~20 px (`H - STRIP_MAX > d`).
        const H: usize = 60;

        /// Deterministic textured content: `page(x, y)` for any canvas row.
        fn page(x: usize, y: usize) -> [u8; 4] {
            let v = |k: usize| ((x * 31 + y * 17 + k * 57) % 251) as u8;
            [v(0), v(1), v(2), 255]
        }

        /// A frame showing canvas rows `[d .. d + H)`, with the bottom `d`
        /// rows replaced by flat filler (new content the canvas never saw).
        fn frame_at(d: usize) -> Vec<u8> {
            let mut out = Vec::with_capacity(W * H * 4);
            for y in 0..H {
                for x in 0..W {
                    let px = if y + d >= H { [250, 250, 250, 255] } else { page(x, y + d) };
                    out.extend_from_slice(&px);
                }
            }
            out
        }

        fn canvas() -> Vec<u8> {
            let mut out = Vec::with_capacity(W * H * 4);
            for y in 0..H {
                for x in 0..W {
                    out.extend_from_slice(&page(x, y));
                }
            }
            out
        }

        #[test]
        fn detects_the_scrolled_distance() {
            for d in [1usize, 3, 7, 15] {
                let frame = frame_at(d);
                assert_eq!(scroll_offset(&canvas(), H, &frame, H, W), Some(d), "scroll {d}");
            }
        }

        #[test]
        fn identical_frames_mean_no_scroll() {
            assert_eq!(scroll_offset(&canvas(), H, &canvas(), H, W), Some(0));
        }

        /// A frame rendered while a smooth-scroll animation settles: the
        /// content stops between pixel rows, so every rendered row blends its
        /// neighbours (`3:1` here). On smooth content the pair-blurred
        /// comparison must still find the offset.
        #[test]
        fn half_pixel_settle_still_matches() {
            // Smooth content: blends of neighbouring rows stay close to the
            // rows themselves, like real UI.
            let soft = |x: usize, y: usize| -> [u8; 4] {
                let v = ((x * 3 + y * 5 + 11) % 199) as u8;
                let g = ((v as usize * 3) % 199) as u8;
                let b = ((v as usize * 7) % 199) as u8;
                [v, g, b, 255]
            };
            let canvas_of = |f: &dyn Fn(usize, usize) -> [u8; 4]| {
                let mut out = Vec::with_capacity(W * H * 4);
                for y in 0..H {
                    for x in 0..W {
                        out.extend_from_slice(&f(x, y));
                    }
                }
                out
            };
            let stitched = canvas_of(&|x, y| soft(x, y));
            let d = 8;
            let mut frame = Vec::with_capacity(W * H * 4);
            for y in 0..H {
                for x in 0..W {
                    let a = soft(x, y + d);
                    let b = soft(x, y + d + 1);
                    frame.extend_from_slice(&[
                        (a[0] as u16 * 3 / 4 + b[0] as u16 / 4) as u8,
                        (a[1] as u16 * 3 / 4 + b[1] as u16 / 4) as u8,
                        (a[2] as u16 * 3 / 4 + b[2] as u16 / 4) as u8,
                        255,
                    ]);
                }
            }
            assert_eq!(scroll_offset(&stitched, H, &frame, H, W), Some(d), "half-pixel settle");
        }

        /// List-style UI: each row is a text band over long solid padding, so
        /// the canvas's bottom strip lands in flat padding. The matcher must
        /// walk up to the textured band instead of giving up (this exact case
        /// ended real sessions with zero growth).
        #[test]
        fn flat_bottom_walks_up_to_texture() {
            // Page rows 0..36 textured, 36.. solid padding.
            let page = |x: usize, y: usize| -> [u8; 4] {
                if y >= 36 {
                    [250, 250, 250, 255]
                } else {
                    // Same texture as `page` above, spelled out because a
                    // closure can't recurse.
                    let v = |k: usize| ((x * 31 + y * 17 + k * 57) % 251) as u8;
                    [v(0), v(1), v(2), 255]
                }
            };
            let canvas_of = |off: usize| {
                let mut out = Vec::with_capacity(W * H * 4);
                for y in off..off + H {
                    for x in 0..W {
                        out.extend_from_slice(&page(x, y));
                    }
                }
                out
            };
            let stitched = canvas_of(0);
            for d in [2usize, 6, 12] {
                let frame = canvas_of(d);
                assert_eq!(scroll_offset(&stitched, H, &frame, H, W), Some(d), "flat bottom, scroll {d}");
            }
        }

        #[test]
        fn flat_strips_are_refused() {
            // A uniform canvas: every strip is featureless, so no offset is
            // trustworthy in the first place.
            let flat = vec![128u8; W * H * 4];
            assert_eq!(scroll_offset(&flat, H, &flat, H, W), None);
        }

        #[test]
        fn unrelated_content_does_not_match() {
            // Every row differs from the canvas: nothing lines up.
            let other: Vec<u8> = (0..W * H)
                .flat_map(|i| {
                    let i = i as u32;
                    [(i * 7 % 251) as u8, (i * 13 % 249) as u8, (i * 29 % 243) as u8, 255]
                })
                .collect();
            assert_eq!(scroll_offset(&canvas(), H, &other, H, W), None);
        }

        #[test]
        fn tiny_inputs_are_rejected() {
            let one = vec![0u8; 4];
            assert_eq!(scroll_offset(&one, 1, &one, 1, 1), None);
        }

        #[test]
        fn buffer_shorter_than_geometry_is_rejected() {
            // A finisher that took the pixels but left the geometry (or any
            // other inconsistent state) must be refused, not indexed into —
            // the empty-canvas case panicked the matcher (crash 2026-11-29).
            let frame = canvas();
            assert_eq!(scroll_offset(&[], H, &frame, H, W), None);
            assert_eq!(scroll_offset(&frame, H, &[], H, W), None);
            // A truncated-but-nonempty buffer is the same story.
            assert_eq!(scroll_offset(&frame[..W * (H / 2) * 4], H, &frame, H, W), None);
        }

        #[test]
        fn append_continues_the_canvas() {
            let mut stitched = Stitched { width: W, height: H, rgba: PixelBuf::from_vec(canvas()) };
            let d = 6;
            // A frame fully made of page content: appending its tail extends
            // the canvas with the rows the canvas has never seen.
            let mut frame = Vec::with_capacity(W * H * 4);
            for y in 0..H {
                for x in 0..W {
                    frame.extend_from_slice(&page(x, y + d));
                }
            }
            stitched.append(&frame, H, d);
            assert_eq!(stitched.height, H + d);
            // Canvas row H (first new row) must equal page row H.
            let at = |row: usize, x: usize| &stitched.rgba[(row * W + x) * 4..(row * W + x) * 4 + 4];
            assert_eq!(at(H, 3), &page(3, H));
            assert_eq!(at(H + d - 1, 0), &page(0, H + d - 1));
        }

        #[test]
        fn deep_flat_bottom_over_400px_walks_up_on_tall_frame() {
            let w = 120;
            let h = 1000;
            let page = |x: usize, y: usize| -> [u8; 4] {
                if y >= 500 {
                    [250, 250, 250, 255]
                } else {
                    let v = |k: usize| ((x * 31 + y * 17 + k * 57) % 251) as u8;
                    [v(0), v(1), v(2), 255]
                }
            };
            let render = |off: usize| {
                let mut out = Vec::with_capacity(w * h * 4);
                for y in off..off + h {
                    for x in 0..w {
                        out.extend_from_slice(&page(x, y));
                    }
                }
                out
            };
            let stitched = render(0);
            let frame = render(200);
            assert_eq!(scroll_offset(&stitched, h, &frame, h, w), Some(200));
        }

        #[test]
        fn sparse_dividers_and_repeated_rows_do_not_abort_matching() {
            let w = 160;
            let h = 900;
            let d = 240;
            // Unique content in 0..550, then blank padding with identical
            // 2 px gray dividers every 80 px (so bottom anchors match at
            // multiple offsets and must verify or walk up to real content).
            let page = |x: usize, y: usize| -> [u8; 4] {
                if y < 550 {
                    let v = |k: usize| ((x * 29 + y * 19 + k * 53) % 251) as u8;
                    [v(0), v(1), v(2), 255]
                } else if y % 80 < 2 {
                    [160, 160, 160, 255]
                } else {
                    [250, 250, 250, 255]
                }
            };
            let render = |off: usize| {
                let mut out = Vec::with_capacity(w * h * 4);
                for y in off..off + h {
                    for x in 0..w {
                        out.extend_from_slice(&page(x, y));
                    }
                }
                out
            };
            let stitched = render(0);
            let frame = render(d);
            assert_eq!(scroll_offset(&stitched, h, &frame, h, w), Some(d));
        }
    }
}

// ------------------------------------------------------------------- the job

/// One running scroll capture. Shared between the capture thread, the IPC
/// commands and the AppState slot.
pub struct Job {
    pub monitor: MonitorInfo,
    /// Display-local physical pixels.
    pub region_px: IRect,
    /// Global logical rect, for the outline window.
    pub region: Rect,
    pub scale: f64,
    pub stop: AtomicBool,
    /// Signals the capture loop's exit: a finisher (`save`/`copy`) waits for
    /// it before taking the canvas out, so the loop can't be mid-tick reading
    /// an emptied buffer. The sender lives on the loop thread; its drop (also
    /// when the thread panics) closes the channel and releases the waiter.
    pub loop_done: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    pub frames: AtomicU32,
    /// Last time the canvas grew (ms epoch, `util::now_ms`).
    pub last_growth: AtomicU64,
    pub image: Mutex<Stitched>,
    /// The downscaled preview rendered so far — new canvas rows are appended
    /// incrementally instead of rescaling the whole (potentially huge) image
    /// on every stitch.
    pub preview: Mutex<PreviewCache>,
    /// Last `scroll-progress` emission (ms epoch), for the 500 ms throttle.
    pub last_emit: AtomicU64,
    /// `CUTING_SCROLL_DEBUG=<dir>`: settle frames and strips land here for
    /// offline diffing of a misbehaving stitch.
    pub debug_dir: Option<std::path::PathBuf>,
    pub dumps: AtomicU32,
    /// Self test only: pre-generated frames the loop plays back instead of
    /// capturing the screen, so the stitch + finish pipeline runs without
    /// screen-recording permission and fully deterministically.
    pub test_frames: Option<Arc<Vec<(usize, usize, Vec<u8>)>>>,
    pub test_idx: AtomicU32,
    /// The app/window that was frontmost before the screenshot started; focus
    /// goes back there once the panel closes.
    pub previous_focus: Option<crate::overlay::PreviousFocus>,
}

/// The panel preview, kept in sync incrementally (`mmap`-backed for tall previews).
#[derive(Default)]
pub struct PreviewCache {
    factor: u32,
    width: u32,
    height: u32,
    rgba: PixelBuf,
}

pub fn is_active(app: &AppHandle) -> bool {
    lock(&app.state::<AppState>().scroll).is_some()
}

fn take_job(app: &AppHandle) -> Option<Arc<Job>> {
    lock(&app.state::<AppState>().scroll).take()
}

/// Begin a scroll capture from the live screenshot session: take the region's
/// pixels as the first frame, close the session, put up the floating windows
/// and start the capture loop.
///
/// Called from the overlay page, so the selection is display-local CSS.
pub fn start(
    app: &AppHandle,
    label: &str,
    rect: &Rect,
    test_frames: Option<Arc<Vec<(usize, usize, Vec<u8>)>>>,
) -> Result<(), String> {
    if is_active(app) {
        return Err("已有长截图正在进行".into());
    }
    let monitor_id = crate::overlay::monitor_id_from_label(label).ok_or("不是截图覆盖层窗口")?;
    let frame = crate::overlay::frame(app, monitor_id).ok_or("截图会话已结束，请重新截图")?;
    let global = crate::overlay::desktop_rect(app, label, rect).ok_or("截图会话已结束，请重新截图")?;
    if !frame.monitor.rect.contains_rect(&global) {
        return Err("长截图暂不支持跨显示器选区，请在单个屏幕内框选".into());
    }
    let region_px = frame.to_pixels(rect).ok_or("选区太小，请重新框选")?;
    let first = frame.crop_rgba(&region_px);
    let monitor = frame.monitor.clone();
    let scale = frame.scale();
    let previous = crate::overlay::end_session(app);

    let job = Arc::new(Job {
        monitor,
        region_px,
        region: global,
        scale,
        stop: AtomicBool::new(false),
        loop_done: Mutex::new(None),
        frames: AtomicU32::new(1),
        last_growth: AtomicU64::new(now_ms() as u64),
        image: Mutex::new(Stitched {
            width: region_px.w as usize,
            height: region_px.h as usize,
            rgba: first,
        }),
        preview: Mutex::new(PreviewCache::default()),
        last_emit: AtomicU64::new(0),
        debug_dir: std::env::var_os("CUTING_SCROLL_DEBUG").map(std::path::PathBuf::from),
        dumps: AtomicU32::new(0),
        test_frames: test_frames,
        test_idx: AtomicU32::new(0),
        previous_focus: previous,
    });
    *lock(&app.state::<AppState>().scroll) = Some(job.clone());

    // Windows go up on the main thread; send their window numbers back to the
    // capture thread so ScreenCaptureKit always excludes them from tick 1.
    let (win_tx, win_rx) = std::sync::mpsc::channel();
    let handle = app.clone();
    let for_windows = job.clone();
    let _ = app.run_on_main_thread(move || {
        let ids = match ensure_windows(&handle, &for_windows.region, &for_windows.monitor.rect) {
            Ok(ids) => ids,
            Err(e) => {
                clog!("scroll windows: {e}");
                Vec::new()
            }
        };
        let _ = win_tx.send(ids);
        emit_progress(&handle, &for_windows, true);
    });
    clog!("scroll capture started: region {:?} px on display {}", job.region_px, job.monitor.id);
    spawn_loop(app.clone(), job, win_rx);
    Ok(())
}

/// Hand the finished canvas out of a stopped job: take the pixels and leave
/// the geometry zeroed, so a reader outside the loop (an in-flight panel poll
/// still holding the job Arc) sees a consistent empty canvas instead of a
/// stale height over an empty buffer — the stitcher and the preview
/// downscaler would both index out of bounds on that.
fn take_canvas(job: &Job) -> (usize, usize, PixelBuf, f64) {
    let mut image = lock(&job.image);
    let out = (image.width, image.height, std::mem::take(&mut image.rgba), job.scale);
    image.width = 0;
    image.height = 0;
    out
}

/// Finish and hand the tall image to the save dialog. The panel stays visible
/// ("正在保存…") until the encoding is done — a tall stitch takes seconds, and
/// an instant blank would read as a dead click.
pub async fn save(app: &AppHandle) -> Result<(), String> {
    let job = stop(app, true).ok_or("没有进行中的长截图")?;
    // The loop has been waited out, so nothing else writes the canvas: take
    // ownership instead of cloning up to a couple hundred megabytes.
    let (width, height, rgba, scale) = take_canvas(&job);
    clog!("scroll save: {}x{} px", width, height);
    let png = tauri::async_runtime::spawn_blocking(move || {
        capture::encode_png(&rgba, width as u32, height as u32, scale)
    })
        .await
        .map_err(|e| e.to_string())??;
    teardown(app);
    crate::commands::spawn_save_dialog(app, png, format!("长截图 {}.png", file_stamp()), job.previous_focus);
    Ok(())
}

/// Finish and copy the tall image to the clipboard.
pub fn copy(app: &AppHandle) -> Result<(usize, usize), String> {
    let job = stop(app, true).ok_or("没有进行中的长截图")?;
    let (width, height, rgba, scale) = take_canvas(&job);
    clog!("scroll copy: {}x{} px", width, height);
    let _ = app.run_on_main_thread(move || {
        let Some(image) = capture::rgba_buf_to_image(Arc::new(rgba), width as u32, height as u32) else {
            clog!("scroll copy: could not build the image");
            return;
        };
        if let Err(e) = crate::clipboard::write_image(&image, width as f64 / scale, height as f64 / scale) {
            clog!("scroll copy: clipboard failed: {e}");
        }
    });
    teardown(app);
    Ok((width, height))
}

/// Finish and pin the stitched image as a floating window on the desktop.
pub fn pin(app: &AppHandle) -> Result<(), String> {
    let job = stop(app, true).ok_or("没有进行中的长截图")?;
    let (width, height, rgba, scale) = take_canvas(&job);
    clog!("scroll pin: {}x{} px", width, height);
    teardown(app);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Err(e) = crate::pin::create_fitted_pin(&handle, rgba, width as u32, height as u32, scale) {
            clog!("scroll pin failed: {e}");
            crate::overlay::alert(&handle, "贴图失败", e);
        }
    });
    Ok(())
}

/// Stop without producing anything.
pub fn cancel(app: &AppHandle) {
    cancel_inner(app, true);
}

/// The capture thread's own exits (missed captures, idle timeout) land here:
/// it must not wait on itself, and nothing reads the canvas after its `break`,
/// so no wait is needed.
fn cancel_inner(app: &AppHandle, wait: bool) {
    if let Some(job) = stop(app, wait) {
        clog!("scroll capture cancelled ({} frame(s))", job.frames.load(Ordering::Relaxed));
        teardown(app);
    }
}

/// Stop the loop and return the job so the caller can still read its canvas.
/// The floating windows stay up: `teardown` removes them once the finisher has
/// something to show (dialog, clipboard). Safe to call from any thread; returns
/// `None` when nothing is running (or another caller already took it).
///
/// With `wait`, block until the capture thread has left its loop, so it can no
/// longer read the canvas after this returns. Must be `false` on the capture
/// thread itself (that would wait for its own exit); its own exits (misses,
/// idle) `break` right after and never touch the canvas again.
fn stop(app: &AppHandle, wait: bool) -> Option<Arc<Job>> {
    let job = take_job(app)?;
    job.stop.store(true, Ordering::Relaxed);
    if wait {
        // Flipping the flag only stops the *next* tick: one may already be in
        // flight, and its settle check reads the canvas. Taking the pixels
        // while that runs empties the buffer under a stale height and panics
        // the stitcher (crash 2026-11-26 and 2026-11-29). The exit signal is
        // sent after the loop's last canvas access, so waiting for it closes
        // the race; a panicked loop drops the sender instead.
        let done = lock(&job.loop_done).take();
        if let Some(done) = done {
            let _ = done.recv();
        }
    }
    Some(job)
}

/// Take the floating windows down and destroy them so their WebContent
/// processes don't stay resident after a long screenshot finishes.
fn teardown(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        for label in [OUTLINE_LABEL, PANEL_LABEL] {
            if let Some(window) = handle.get_webview_window(label) {
                #[cfg(target_os = "macos")]
                if let Some(ns) = crate::overlay::ns_window(&window) {
                    ns.orderOut(None);
                }
                #[cfg(target_os = "windows")]
                let _ = window.hide();
                let _ = window.destroy();
            }
        }
    });
    let _ = app.emit("scroll-progress", serde_json::Value::Null);
    // Once the tall canvas buffer has been dropped (after clipboard/PNG encode),
    // return freed empty large pages to macOS instead of waiting for lazy reclaim.
    tauri::async_runtime::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        crate::util::release_unused_memory();
    });
}

/// Match `frame` against the current canvas and (when `dump_debug` is true)
/// capture the canvas's bottom strip for offline debugging.
fn match_frame(job: &Job, frame: &[u8], w: usize, frame_h: usize, dump_debug: bool) -> (Option<usize>, f64, usize) {
    let image = lock(&job.image);
    let height = image.height;
    let (found, best_mean) = stitch::scroll_offset_scored(&image.rgba, height, frame, frame_h, w);
    let strip_rows = 24.min(height);
    let mut strip = Vec::new();
    if dump_debug && job.debug_dir.is_some() {
        clog!(
            "scroll: settle match: best mean diff {best_mean:.2} (gate 10.00), d = {found:?}, height {height}"
        );
        strip = Vec::with_capacity(w * strip_rows * 4);
        for row in (height - strip_rows)..height {
            let src = row * w * 4;
            strip.extend_from_slice(&image.rgba[src..src + w * 4]);
        }
    }
    drop(image);
    if dump_debug {
        dump_debug_frame(job, frame, &strip, w, frame_h, strip_rows);
    }
    (found, best_mean, height)
}

/// Append `frame` at `offset` onto `job.image` and notify listeners. Returns
/// `true` if the canvas reached `MAX_HEIGHT_PX` and triggered auto-save.
fn commit_frame(app: &AppHandle, job: &Job, frame: &[u8], frame_h: usize, offset: usize, force_emit: bool) -> bool {
    let mut image = lock(&job.image);
    if offset == 0 || offset + frame_h <= image.height {
        return false;
    }
    let old_h = image.height;
    image.append(frame, frame_h, offset);
    let height = image.height;
    let new_rows = height - old_h;
    drop(image);
    job.frames.fetch_add(1, Ordering::Relaxed);
    job.last_growth.store(now_ms() as u64, Ordering::Relaxed);
    clog!("scroll: +{new_rows} px → {height} px");
    emit_progress(app, job, force_emit);
    if height >= MAX_HEIGHT_PX {
        clog!("scroll capture hit the {MAX_HEIGHT_PX}px cap, saving");
        job.stop.store(true, Ordering::Relaxed);
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = save(&handle).await {
                clog!("scroll auto-save failed: {e}");
            }
        });
        return true;
    }
    false
}

/// Bridge state kept during continuous scrolling: holds the latest moving
/// frame that still overlapped `stitched` cleanly, so a fast gesture that
/// outruns one frame height before settling doesn't strand the canvas.
struct BridgeFrame {
    frame: Arc<PixelBuf>,
    offset: usize,
    new_rows: usize,
    stall_ticks: u32,
}

/// The capture loop: watch the region, stitch whatever is new, report. Runs on
/// its own thread because every ScreenCaptureKit call blocks — and because
/// that thread owns the cached `RegionCapturer` (its Objective-C objects are
/// not `Send`).
fn spawn_loop(app: AppHandle, job: Arc<Job>, win_rx: std::sync::mpsc::Receiver<Vec<u32>>) {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    // Published before the thread starts, so `stop` can wait on it without a
    // race.
    *lock(&job.loop_done) = Some(done_rx);
    std::thread::spawn(move || {
        let mut misses = 0u32;
        let mut ticks = 0u32;
        let mut exclude: Option<Vec<u32>> = None;
        // ScreenCaptureKit state is expensive: enumerate shareable content,
        // build the filter and configuration exactly once per session.
        let mut capturer: Option<capture::RegionCapturer> = None;
        let mut full_fallback = false;
        let mut validated = false;
        // True once the current static screen has already been matched against
        // the canvas — avoids rescanning every 150 ms while the user pauses.
        let mut matched_anchor = false;
        let mut last_frame: Option<Arc<PixelBuf>> = None;
        let mut bridge: Option<BridgeFrame> = None;
        while !job.stop.load(Ordering::Relaxed) {
            std::thread::sleep(TICK);
            if job.stop.load(Ordering::Relaxed) {
                break;
            }
            let mut frame_result: Result<(usize, usize, PixelBuf), String> = Err("capture not built".into());
            if let Some(tf) = &job.test_frames {
                // Play back the self test's frames instead of the screen.
                let i = (job.test_idx.fetch_add(1, Ordering::Relaxed) as usize).min(tf.len().saturating_sub(1));
                let (tw, th, ref data) = tf[i];
                frame_result = Ok((tw, th, PixelBuf::from_slice(data)));
            } else {
                if capturer.is_none() {
                    let ex = exclude.get_or_insert_with(|| {
                        win_rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default()
                    });
                    let built = if full_fallback {
                        capture::RegionCapturer::new_full(&job.monitor, &job.region_px, ex)
                    } else {
                        capture::RegionCapturer::new_region(&job.monitor, &job.region_px, ex)
                    };
                    match built {
                        Ok(c) => capturer = Some(c),
                        Err(e) => frame_result = Err(e),
                    }
                }
                if let Some(c) = &capturer {
                    frame_result = c.capture();
                }
            }
            match frame_result {
                Ok((mut w, mut frame_h, mut frame)) => {
                    misses = 0;
                    // Sanity check once per session: the region captured via
                    // `sourceRect` must agree with a full-display capture
                    // cropped to the region (with the same excluded windows).
                    // If the shortcut's rect semantics don't match ours, keep
                    // the full capturer before wrong pixels reach the stitcher.
                    if !validated && job.test_frames.is_none() {
                        validated = true;
                        let ex = exclude.as_deref().unwrap_or(&[]);
                        clog!("scroll: excluding {} own window(s) from capture", ex.len());
                        if let Ok(full_capturer) = capture::RegionCapturer::new_full(&job.monitor, &job.region_px, ex) {
                            if let Ok((fw, fh, full)) = full_capturer.capture() {
                                if sampled_diff_fraction(&frame, &full) > 0.05 {
                                    clog!("scroll: sourceRect capture disagrees with the full capture; falling back");
                                    full_fallback = true;
                                    capturer = Some(full_capturer);
                                    frame = full;
                                    w = fw;
                                    frame_h = fh;
                                }
                            }
                        }
                    }
                    let frame = Arc::new(frame);
                    // Prefer matching once scrolling settles (crispest pixels),
                    // while tracking mid-gesture frames so continuous scrolls
                    // commit before losing overlap and subtle UI animations
                    // (blinking cursors, spinners) don't block stitching.
                    let (settled, diff_frac) = match last_frame.as_ref() {
                        Some(prev) => {
                            let f = sampled_diff_fraction(prev, &frame);
                            (f <= 0.002, f)
                        }
                        None => (false, 1.0),
                    };
                    ticks += 1;
                    if ticks % 10 == 0 {
                        clog!("scroll: tick {ticks} @{} ms: frame diff {diff_frac:.4}", (now_ms() as u64) % 100000);
                    }
                    // First ticks: dump regardless of settle, so a
                    // misbehaving session can be inspected frame by frame.
                    if ticks <= 4 {
                        let strip_rows = 24.min(job.image.lock().map(|i| i.height).unwrap_or(0));
                        dump_debug_frame(&job, &frame, &[0u8; 0], w, frame_h, strip_rows);
                    }
                    let mut hit_cap = false;
                    if !settled {
                        matched_anchor = false;
                        let (mut found, _, mut stitched_h) = match_frame(&job, &frame, w, frame_h, false);
                        if found.is_none() {
                            if let Some(b) = bridge.take() {
                                hit_cap = commit_frame(&app, &job, &b.frame, frame_h, b.offset, false);
                                if !hit_cap {
                                    (found, _, stitched_h) = match_frame(&job, &frame, w, frame_h, false);
                                }
                            }
                        }
                        if !hit_cap {
                            if let Some(offset) = found {
                                if offset > 0 && offset + frame_h > stitched_h {
                                    let new_rows = offset + frame_h - stitched_h;
                                    let stall = match &bridge {
                                        Some(prev) if prev.new_rows.abs_diff(new_rows) <= 2 => prev.stall_ticks + 1,
                                        _ => 1,
                                    };
                                    if new_rows >= (frame_h * 2) / 5 || stall >= 4 {
                                        hit_cap = commit_frame(&app, &job, &frame, frame_h, offset, stall >= 4);
                                        bridge = None;
                                    } else {
                                        bridge = Some(BridgeFrame {
                                            frame: frame.clone(),
                                            offset,
                                            new_rows,
                                            stall_ticks: stall,
                                        });
                                    }
                                } else {
                                    bridge = None;
                                }
                            }
                        }
                        last_frame = Some(frame);
                    } else if !matched_anchor {
                        let (mut found, _, mut stitched_h) = match_frame(&job, &frame, w, frame_h, true);
                        if found.is_none() {
                            if let Some(b) = bridge.take() {
                                hit_cap = commit_frame(&app, &job, &b.frame, frame_h, b.offset, false);
                                if !hit_cap {
                                    (found, _, stitched_h) = match_frame(&job, &frame, w, frame_h, true);
                                }
                            }
                        }
                        bridge = None;
                        if !hit_cap {
                            if let Some(offset) = found {
                                if offset > 0 && offset + frame_h > stitched_h {
                                    hit_cap = commit_frame(&app, &job, &frame, frame_h, offset, true);
                                }
                            }
                        }
                        matched_anchor = true;
                        last_frame = Some(frame);
                    }
                    if hit_cap {
                        break;
                    }
                }
                Err(e) => {
                    misses += 1;
                    if misses <= 3 || misses % 10 == 0 {
                        clog!("scroll capture tick failed ({misses}): {e}");
                    }
                    // A stale capturer (invalidated session) keeps failing;
                    // rebuilding gives the next tick a fresh chance.
                    capturer = None;
                    if misses >= MAX_MISSES {
                        clog!("scroll capture gave up after {misses} failed ticks");
                        cancel_inner(&app, false);
                        break;
                    }
                }
            }
            if (now_ms() as u64) - job.last_growth.load(Ordering::Relaxed) > IDLE_TIMEOUT_MS {
                clog!("scroll capture idle for 10 minutes, cancelling");
                cancel_inner(&app, false);
                break;
            }
        }
        // Every canvas access is behind us: release a finisher parked in
        // `stop`. If the thread panics instead, the dropped sender closes the
        // channel and the waiter's `recv` returns on its own.
        let _ = done_tx.send(());
    });
}

/// Fraction of sampled pixels that differ meaningfully between two same-sized
/// buffers. Cheap spot check, not a full comparison.
fn sampled_diff_fraction(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.len() < 4 {
        return 1.0;
    }
    let mut checked = 0usize;
    let mut differing = 0usize;
    let stride = 4 * 397; // prime stride so sampling doesn't alias to rows
    let mut i = 0;
    while i + 4 <= a.len() {
        let diff = a[i..i + 4].iter().zip(&b[i..i + 4]).filter(|(x, y)| x.abs_diff(**y) > 24).count();
        checked += 1;
        if diff > 0 {
            differing += 1;
        }
        i += stride;
    }
    if checked == 0 {
        return 1.0;
    }
    differing as f64 / checked as f64
}

/// With `CUTING_SCROLL_DEBUG=<dir>` set, write the settled frame and the
/// canvas's bottom strip (first few per session), so a misbehaving stitch can
/// be diffed offline: the strip must appear somewhere inside the frame.
///
/// `strip` is extracted by the caller while it holds the canvas lock — this
/// function must not touch `job.image` (the caller already holds it).
fn dump_debug_frame(job: &Job, frame: &[u8], strip: &[u8], w: usize, frame_h: usize, strip_h: usize) {
    let Some(dir) = &job.debug_dir else { return };
    let n = job.dumps.fetch_add(1, Ordering::Relaxed);
    if n >= 6 {
        return;
    }
    let write = |name: String, rgba: &[u8], height: usize| match capture::encode_png(rgba, w as u32, height as u32, 1.0) {
        Ok(png) => {
            if let Err(e) = std::fs::write(dir.join(name), png) {
                clog!("scroll debug dump failed: {e}");
            }
        }
        Err(e) => clog!("scroll debug encode failed: {e}"),
    };
    write(format!("dump{n}-frame.png"), frame, frame_h);
    if !strip.is_empty() {
        write(format!("dump{n}-strip.png"), strip, strip_h);
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub width_px: usize,
    pub height_px: usize,
    pub frames: u32,
    /// Small live preview of the stitched image so far (data URL).
    pub preview: String,
}

/// The current state, for a freshly loaded panel page (events fired before the
/// page finished loading would be lost — same pull+push pattern as overlays).
pub fn progress(app: &AppHandle) -> Option<Progress> {
    let job = lock(&app.state::<AppState>().scroll).clone()?;
    Some(progress_of(&job))
}

fn progress_of(job: &Job) -> Progress {
    let image = lock(&job.image);
    let factor = (((image.width as u32) + PREVIEW_WIDTH - 1) / PREVIEW_WIDTH).max(1);
    let (pw, ph, png) = {
        let mut cache = lock(&job.preview);
        let target_w = image.width as u32 / factor;
        if cache.factor != factor || cache.width != target_w {
            // First render (or a size change, which can't happen mid-session).
            let (w, h, rgba) = capture::downscale_rgba(&image.rgba, image.width as u32, image.height as u32, factor);
            *cache = PreviewCache { factor, width: w, height: h, rgba: PixelBuf::from_vec(rgba) };
        } else {
            // Incremental: old scaled rows never change, so only the rows
            // below the cache line get downscaled — a fresh 150 px jump costs
            // ~12 scaled rows instead of a full pass over a huge canvas.
            let to = image.height as usize / factor as usize;
            if to > cache.height as usize {
                let (cw, sh, from, ch) = (cache.width as usize, image.height as usize, cache.height as usize, factor as usize);
                let mut rows = Vec::with_capacity((to - from) * cw * 4);
                append_scaled_rows(&mut rows, cw, &image.rgba, image.width as usize, sh, from, to, ch);
                cache.rgba.extend_from_slice(&rows);
                cache.height = to as u32;
            }
        }
        let png = capture::encode_png(&cache.rgba, cache.width, cache.height, 1.0).unwrap_or_default();
        (cache.width, cache.height, png)
    };
    let (w_px, h_px, frames) = (image.width, image.height, job.frames.load(Ordering::Relaxed));
    drop(image);
    let _ = (pw, ph);
    Progress {
        width_px: w_px,
        height_px: h_px,
        frames,
        preview: format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)),
    }
}

/// Box-downscale canvas rows `[from * factor, to * factor)` and append them to
/// `out` (which already holds `from` scaled rows), one scaled row per
/// `factor` source rows.
fn append_scaled_rows(
    out: &mut Vec<u8>,
    out_w: usize,
    src: &[u8],
    src_w: usize,
    src_h: usize,
    from: usize,
    to: usize,
    factor: usize,
) {
    for y in from..to {
        let y0 = y * factor;
        let y1 = (y0 + factor).min(src_h);
        let rows = (y1 - y0) as u32;
        for x in 0..out_w {
            let x0 = x * factor;
            let mut sum = [0u32; 4];
            for sy in y0..y1 {
                let base = (sy * src_w + x0) * 4;
                for dx in 0..factor {
                    let i = base + dx * 4;
                    for c in 0..4 {
                        sum[c] += src[i + c] as u32;
                    }
                }
            }
            let n = rows * factor as u32;
            out.extend(sum.map(|v| (v / n) as u8));
        }
    }
}

fn emit_progress(app: &AppHandle, job: &Job, force: bool) {
    // Throttle: scrolling fast produces many small appends; the panel needs
    // ~2–3 updates per second, while settled commits always flush immediately.
    let now = now_ms() as u64;
    let last = job.last_emit.load(Ordering::Relaxed);
    if !force && last != 0 && now - last < PREVIEW_THROTTLE_MS {
        return;
    }
    job.last_emit.store(now, Ordering::Relaxed);
    let _ = app.emit("scroll-progress", progress_of(job));
}

// ------------------------------------------------------------- floating windows

pub(crate) fn ensure_window(app: &AppHandle, label: &str) -> Result<WebviewWindow, String> {
    if let Some(window) = app.get_webview_window(label) {
        return Ok(window);
    }
    WebviewWindowBuilder::new(app, label, WebviewUrl::App("index.html".into()))
        .incognito(true)
        .title("Cuting 长截图")
        .decorations(false)
        .transparent(true)
        .no_redirection_bitmap(true)
        .shadow(label == PANEL_LABEL)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .accept_first_mouse(true)
        .build()
        .map_err(|e| format!("创建长截图窗口失败：{e}"))
}

#[cfg(target_os = "macos")]
pub(crate) fn configure(level_window: &NSWindow, pass_through: bool, shadow: bool) {
    level_window.setLevel(NSScreenSaverWindowLevel);
    level_window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    level_window.setAnimationBehavior(objc2_app_kit::NSWindowAnimationBehavior::None);
    level_window.setHasShadow(shadow);
    level_window.setIgnoresMouseEvents(pass_through);
}

/// Start a native window drag for the scroll control panel header.
pub fn start_panel_drag(window: &WebviewWindow) {
    #[cfg(target_os = "macos")]
    {
        let Some(mtm) = MainThreadMarker::new() else { return };
        if objc2_app_kit::NSEvent::pressedMouseButtons() & 1 == 0 {
            return;
        }
        let Some(ns) = crate::overlay::ns_window(window) else { return };
        let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
        let win_num = ns.windowNumber();
        let event = app
            .currentEvent()
            .filter(|e| {
                matches!(
                    e.r#type(),
                    objc2_app_kit::NSEventType::LeftMouseDown | objc2_app_kit::NSEventType::LeftMouseDragged
                ) && e.windowNumber() == win_num
            })
            .or_else(|| {
                let loc = ns.convertPointFromScreen(objc2_app_kit::NSEvent::mouseLocation());
                objc2_app_kit::NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    objc2_app_kit::NSEventType::LeftMouseDown,
                    loc,
                    objc2_app_kit::NSEventModifierFlags::empty(),
                    objc2_foundation::NSProcessInfo::processInfo().systemUptime(),
                    win_num,
                    None,
                    0,
                    1,
                    1.0,
                )
            });
        if let Some(event) = event {
            ns.performWindowDragWithEvent(&event);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window.start_dragging();
    }
}

/// Where the tall live-preview sidebar goes: parked beside the capture region
/// matching its height (clamped to a comfortable range), falling back to the
/// right edge of the monitor for full-width selections (capture excludes the
/// panel so captured pixels stay clean).
pub(crate) fn panel_frame(region: &Rect, monitor: &Rect) -> Rect {
    let w = PANEL_WIDTH.min((monitor.w - 24.0).max(200.0));
    let max_h = (monitor.h - 48.0).max(260.0).min(PANEL_MAX_HEIGHT);
    let min_h = PANEL_MIN_HEIGHT.min(max_h);
    let h = region.h.clamp(min_h, max_h);
    let margin = 12.0;
    let x = if region.right() + margin + w <= monitor.right() - 8.0 {
        region.right() + margin
    } else if region.x - margin - w >= monitor.x + 8.0 {
        region.x - margin - w
    } else {
        (monitor.right() - w - 12.0).max(monitor.x + 8.0)
    };
    let y = region.y.clamp(monitor.y + 12.0, (monitor.bottom() - h - 12.0).max(monitor.y + 12.0));
    Rect::new(x, y, w, h)
}

/// The self test's scroll driver: a window parked exactly over the capture
/// region whose page scrolls itself, standing in for "the user scrolls some
/// other app". Its content is the pixels under test.
pub(crate) fn ensure_driver_window(app: &AppHandle, rect: &Rect) -> Result<WebviewWindow, String> {
    let window = ensure_window(app, DRIVER_LABEL)?;
    #[cfg(target_os = "macos")]
    if let Some(ns) = crate::overlay::ns_window(&window) {
        configure(&ns, false, false);
        ns.setFrame_display(crate::overlay::to_ns_rect(rect), false);
        ns.orderFrontRegardless();
    }
    #[cfg(target_os = "windows")]
    {
        crate::overlay::position_window_logical(&window, rect, true, false);
    }
    Ok(window)
}

#[cfg(target_os = "macos")]
fn ensure_windows(app: &AppHandle, region: &Rect, monitor_rect: &Rect) -> Result<Vec<u32>, String> {
    MainThreadMarker::new().ok_or("ensure_windows must run on the main thread")?;
    let mut ids = Vec::with_capacity(2);
    let outline = ensure_window(app, OUTLINE_LABEL)?;
    if let Some(ns) = crate::overlay::ns_window(&outline) {
        configure(&ns, true, false);
        let ring = Rect::new(region.x - 6.0, region.y - 6.0, region.w + 12.0, region.h + 12.0);
        ns.setFrame_display(crate::overlay::to_ns_rect(&ring), false);
        ns.orderFrontRegardless();
        ids.push(ns.windowNumber() as u32);
    }
    let panel = ensure_window(app, PANEL_LABEL)?;
    if let Some(ns) = crate::overlay::ns_window(&panel) {
        configure(&ns, false, true);
        ns.setFrame_display(crate::overlay::to_ns_rect(&panel_frame(region, monitor_rect)), false);
        ns.orderFrontRegardless();
        ns.invalidateShadow();
        ns.makeKeyWindow();
        ids.push(ns.windowNumber() as u32);
    }
    Ok(ids)
}

#[cfg(target_os = "windows")]
fn ensure_windows(app: &AppHandle, region: &Rect, monitor_rect: &Rect) -> Result<Vec<u32>, String> {
    let outline = ensure_window(app, OUTLINE_LABEL)?;
    let _ = outline.set_ignore_cursor_events(true);
    crate::overlay::exclude_window_from_capture(&outline, true);
    let ring = Rect::new(region.x - 6.0, region.y - 6.0, region.w + 12.0, region.h + 12.0);
    crate::overlay::position_window_logical(&outline, &ring, true, false);

    let panel = ensure_window(app, PANEL_LABEL)?;
    crate::overlay::exclude_window_from_capture(&panel, true);
    let pf = panel_frame(region, monitor_rect);
    crate::overlay::position_window_logical(&panel, &pf, true, true);
    // Excluded via `WDA_EXCLUDEFROMCAPTURE` at the Win32 compositor level.
    Ok(Vec::new())
}

#[cfg(test)]
mod panel_tests {
    use super::*;

    #[test]
    fn panel_frame_parks_beside_region_and_matches_height() {
        let mon = Rect::new(0.0, 0.0, 1512.0, 982.0);
        // Normal center-left region -> parks to the right, matching height 500pt.
        let r = panel_frame(&Rect::new(200.0, 150.0, 700.0, 500.0), &mon);
        assert_eq!(r, Rect::new(912.0, 150.0, PANEL_WIDTH, 500.0));
        // Region near right edge -> flips to the left.
        let l = panel_frame(&Rect::new(750.0, 100.0, 700.0, 420.0), &mon);
        assert_eq!(l, Rect::new(750.0 - 12.0 - PANEL_WIDTH, 100.0, PANEL_WIDTH, 420.0));
        // Full-width region -> docks cleanly inside right edge of monitor.
        let full = panel_frame(&Rect::new(20.0, 40.0, 1470.0, 800.0), &mon);
        assert_eq!(full.w, PANEL_WIDTH);
        assert_eq!(full.h, PANEL_MAX_HEIGHT);
        assert!(full.right() <= mon.right() - 8.0);
        // Short region -> still gets at least PANEL_MIN_HEIGHT for readable preview.
        let short = panel_frame(&Rect::new(200.0, 300.0, 600.0, 180.0), &mon);
        assert_eq!(short.h, PANEL_MIN_HEIGHT);
    }
}
