//! macOS full-screen selection overlay: AppKit window lifecycle, native
//! `NSImageView` frozen backdrop, and native magnifier.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSAutoresizingMaskOptions, NSColor, NSCursor, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSFont, NSImage, NSImageScaling, NSImageView, NSRunningApplication,
    NSScreenSaverWindowLevel, NSTextAlignment, NSTextField, NSView, NSWindow, NSWindowAnimationBehavior,
    NSWindowCollectionBehavior, NSWindowOrderingMode, NSWorkspace,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayChangeSummaryFlags, CGDisplayRegisterReconfigurationCallback,
    CGMainDisplayID,
};
use objc2_foundation::{NSNumber, NSObjectNSKeyValueCoding, NSProcessInfo, NSString};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use super::{
    alert, is_active, monitor_id_from_label, overlay_label, payload_for, result_frame, zoom_at_cursor, Mode, Session,
    StartPayload, HIDDEN_OVERLAY_SIZE, MAG_CSS, MAG_LABEL_CSS, NEXT_SESSION, OVERLAY_RECYCLE_DELAY, RESULT_LABEL,
    RESULT_SIZE, SETTINGS_LABEL,
};
use crate::capture::{self, Frame};
use crate::clog;
use crate::geo::{cg_rect, MonitorInfo, Rect};
use crate::util::lock;
use crate::AppState;

/// PID of the frontmost app before the capture began.
pub type PreviousFocus = i32;

static MAG_LAST_UPDATE: AtomicU64 = AtomicU64::new(0);
static RECYCLE_SEQ: AtomicU64 = AtomicU64::new(0);
static CAPTURING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static FROZEN_VIEWS: RefCell<HashMap<String, Retained<NSImageView>>> = RefCell::new(HashMap::new());
    static MAG_VIEWS: RefCell<HashMap<String, Retained<NSImageView>>> = RefCell::new(HashMap::new());
    static MAG_LABELS: RefCell<HashMap<String, Retained<NSTextField>>> = RefCell::new(HashMap::new());
    static EVENT_MONITOR: RefCell<Option<Retained<AnyObject>>> = RefCell::new(None);
    static ESC_MONITOR: RefCell<Option<Retained<AnyObject>>> = RefCell::new(None);
}

fn on_main(app: &AppHandle, f: impl FnOnce() + Send + 'static) {
    if MainThreadMarker::new().is_some() {
        f();
    } else {
        let _ = app.run_on_main_thread(f);
    }
}

/// Flip a global CoreGraphics rect (y down, origin = main display top-left)
/// into AppKit screen coordinates (y up, origin = main display bottom-left).
pub(crate) fn to_ns_rect(rect: &Rect) -> CGRect {
    let main = CGDisplayBounds(CGMainDisplayID());
    cg_rect(rect.x, main.origin.y + main.size.height - rect.bottom(), rect.w, rect.h)
}

/// Mouse position in global CoreGraphics coordinates.
pub(crate) fn mouse_cg() -> (f64, f64) {
    let p = NSEvent::mouseLocation();
    let main = CGDisplayBounds(CGMainDisplayID());
    (p.x, main.origin.y + main.size.height - p.y)
}

pub(crate) fn ns_window(window: &WebviewWindow) -> Option<Retained<NSWindow>> {
    let ptr = window.ns_window().ok()? as *mut NSWindow;
    if ptr.is_null() {
        return None;
    }
    unsafe { Retained::retain(ptr) }
}

pub(crate) fn webview_ns_view(ns: &NSWindow) -> Option<Retained<NSView>> {
    ns.contentView()?
        .subviews()
        .into_iter()
        .find(|view| view.class().name().to_string_lossy().contains("WebView"))
}

pub(crate) fn ns_window_of(app: &AppHandle, monitor_id: u32) -> Option<Retained<NSWindow>> {
    ns_window(&app.get_webview_window(&overlay_label(monitor_id))?)
}

// ---------------------------------------------------------------- capture flow

pub fn start(app: &AppHandle, mode: Mode) {
    let handle = app.clone();
    on_main(app, move || start_on_main(&handle, mode));
}

fn own_windows_to_exclude(app: &AppHandle, mtm: MainThreadMarker) -> Vec<u32> {
    let mut ids = Vec::new();
    for w in app.webview_windows().values() {
        if let Some(ns) = ns_window(w) {
            if ns.isVisible() {
                ids.push(ns.windowNumber() as u32);
            }
        }
    }
    let application = NSApplication::sharedApplication(mtm);
    for w in application.windows().iter() {
        if !w.isVisible() {
            continue;
        }
        let class = w.class().name().to_string_lossy();
        if class.contains("Alert") || class.contains("SavePanel") || class.contains("OpenPanel") {
            let num = w.windowNumber() as u32;
            if !ids.contains(&num) {
                ids.push(num);
            }
        }
    }
    ids
}

fn start_on_main(app: &AppHandle, mode: Mode) {
    if is_active(app) {
        clog!("cancel capture (hotkey pressed while a capture is active)");
        cancel(app);
        return;
    }
    if CAPTURING.swap(true, Ordering::SeqCst) {
        clog!("capture already in flight, ignoring");
        return;
    }
    RECYCLE_SEQ.fetch_add(1, Ordering::Relaxed);
    if !capture::screen_capture_allowed() {
        clog!("screen recording permission is missing; opening the authorization flow");
        CAPTURING.store(false, Ordering::SeqCst);
        capture::request_screen_capture_access();
        permission_dialog(app);
        return;
    }
    let monitors = capture::active_displays();
    if monitors.is_empty() {
        CAPTURING.store(false, Ordering::SeqCst);
        clog!("no active displays, aborting capture");
        return;
    }
    let previous_focus = frontmost_app_pid();
    let exclude_ids = MainThreadMarker::new().map_or_else(Vec::new, |mtm| own_windows_to_exclude(app, mtm));
    let own_pid = std::process::id() as i32;
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let captured =
            tauri::async_runtime::spawn_blocking(move || capture::capture_all(&monitors, own_pid, &exclude_ids)).await;
        let result = captured.unwrap_or_else(|e| Err(format!("抓屏任务异常：{e}")));
        let handle2 = handle.clone();
        let _ = handle.run_on_main_thread(move || finish_start(&handle2, mode, result, previous_focus));
    });
}

fn finish_start(app: &AppHandle, mode: Mode, result: Result<Vec<Frame>, String>, previous_focus: Option<PreviousFocus>) {
    CAPTURING.store(false, Ordering::SeqCst);
    match result {
        Ok(frames) if !frames.is_empty() => present(app, mode, frames, previous_focus),
        Err(e) => {
            clog!("capture failed: {e}");
            activate_previous(previous_focus);
            alert(app, "截图失败", e);
        }
        Ok(_) => clog!("capture returned no displays"),
    }
}

pub(crate) fn present(app: &AppHandle, mode: Mode, frames: Vec<Frame>, previous_focus: Option<PreviousFocus>) {
    present_inner(app, mode, frames, previous_focus, true)
}

fn present_inner(app: &AppHandle, mode: Mode, frames: Vec<Frame>, previous_focus: Option<PreviousFocus>, activate: bool) {
    RECYCLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let session_id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let mut ready: Vec<(String, StartPayload)> = Vec::with_capacity(frames.len());
    for frame in &frames {
        match ensure_overlay_window(app, &frame.monitor) {
            Ok(window) => {
                if let Err(e) = prepare_overlay(&window, frame) {
                    clog!("overlay for display {}: {e}", frame.monitor.id);
                    continue;
                }
                ready.push((window.label().to_string(), payload_for(session_id, mode, frame)));
            }
            Err(e) => clog!("overlay for display {}: {e}", frame.monitor.id),
        }
    }
    if ready.is_empty() {
        alert(app, "截图失败", "无法显示截图覆盖层，请查看日志后重试".to_string());
        return;
    }
    let state = app.state::<AppState>();
    *lock(&state.session) = Some(Session { id: session_id, mode, frames, desktop: None, previous_focus });
    for (label, payload) in ready {
        let _ = app.emit_to(&label, "capture-start", payload);
    }
    if activate {
        show_overlays(app);
    } else {
        show_without_activation(app);
    }
    install_magnifier(app);
}

fn show_without_activation(app: &AppHandle) {
    let monitors: Vec<u32> = lock(&app.state::<AppState>().session)
        .as_ref()
        .map(|s| s.frames.iter().map(|f| f.monitor.id).collect())
        .unwrap_or_default();
    for id in monitors {
        if let Some(window) = ns_window_of(app, id) {
            window.orderFrontRegardless();
        }
    }
}

fn show_overlays(app: &AppHandle) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let monitors: Vec<(u32, Rect)> = lock(&app.state::<AppState>().session)
        .as_ref()
        .map(|s| s.frames.iter().map(|f| (f.monitor.id, f.monitor.rect)).collect())
        .unwrap_or_default();
    if monitors.is_empty() {
        return;
    }
    let application = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    application.activateIgnoringOtherApps(true);
    application.activate();

    let (mx, my) = mouse_cg();
    let mut key = None;
    for (id, rect) in &monitors {
        if rect.contains(mx, my) {
            key = Some(*id);
        }
        if let Some(window) = ns_window_of(app, *id) {
            window.orderFrontRegardless();
        }
    }
    set_overlay_cursor_rects(app, false);
    NSCursor::crosshairCursor().set();
    if let Some(window) = key.or_else(|| monitors.first().map(|m| m.0)).and_then(|id| ns_window_of(app, id)) {
        window.makeKeyWindow();
    }
}

fn set_overlay_cursor_rects(app: &AppHandle, enabled: bool) {
    for (label, window) in app.webview_windows() {
        if monitor_id_from_label(&label).is_some() {
            if let Some(ns) = ns_window(&window) {
                if enabled {
                    ns.enableCursorRects();
                    ns.resetCursorRects();
                } else {
                    ns.disableCursorRects();
                }
            }
        }
    }
}

fn shrink_hidden_overlay(ns: &NSWindow, label: &str) {
    let origin = ns.frame().origin;
    let tiny = cg_rect(origin.x, origin.y, HIDDEN_OVERLAY_SIZE, HIDDEN_OVERLAY_SIZE);
    ns.setFrame_display(tiny, true);
    let bounds = ns
        .contentView()
        .map(|c| c.bounds())
        .unwrap_or_else(|| cg_rect(0.0, 0.0, HIDDEN_OVERLAY_SIZE, HIDDEN_OVERLAY_SIZE));
    if let Some(webview) = webview_ns_view(ns) {
        webview.setFrame(bounds);
    }
    FROZEN_VIEWS.with(|views| {
        if let Some(view) = views.borrow().get(label) {
            view.setFrame(bounds);
        }
    });
}

fn destroy_all_overlays(app: &AppHandle) -> usize {
    let mut destroyed = 0;
    for (label, window) in app.webview_windows() {
        if monitor_id_from_label(&label).is_some() {
            FROZEN_VIEWS.with(|v| { v.borrow_mut().remove(&label); });
            MAG_VIEWS.with(|v| { v.borrow_mut().remove(&label); });
            MAG_LABELS.with(|v| { v.borrow_mut().remove(&label); });
            if let Some(ns) = ns_window(&window) {
                ns.orderOut(None);
            }
            let _ = window.destroy();
            destroyed += 1;
        }
    }
    destroyed
}

fn schedule_overlay_recycle(app: &AppHandle) {
    if app.state::<AppState>().selftest {
        return;
    }
    let seq = RECYCLE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(OVERLAY_RECYCLE_DELAY).await;
        if RECYCLE_SEQ.load(Ordering::Relaxed) != seq {
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let h_destroy = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            let recycled = if RECYCLE_SEQ.load(Ordering::Relaxed) == seq
                && !is_active(&h_destroy)
                && !CAPTURING.load(Ordering::SeqCst)
            {
                let n = destroy_all_overlays(&h_destroy);
                if n > 0 {
                    clog!("idle recycle: released {n} overlay window(s)");
                }
                n > 0
            } else {
                false
            };
            let _ = tx.send(recycled);
        });
        if !rx.await.unwrap_or(false) {
            return;
        }
        crate::util::release_unused_memory();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if RECYCLE_SEQ.load(Ordering::Relaxed) != seq {
            return;
        }
        let h_warm = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            if RECYCLE_SEQ.load(Ordering::Relaxed) == seq
                && !is_active(&h_warm)
                && !CAPTURING.load(Ordering::SeqCst)
            {
                prewarm(&h_warm);
            }
        });
    });
}

fn hide_overlays(app: &AppHandle) {
    let mut had_overlay = false;
    for (label, window) in app.webview_windows() {
        if monitor_id_from_label(&label).is_some() {
            had_overlay = true;
            let _ = app.emit_to(&label, "capture-end", ());
            FROZEN_VIEWS.with(|views| {
                if let Some(view) = views.borrow().get(&label) {
                    view.setImage(None);
                }
            });
            if let Some(ns) = ns_window(&window) {
                ns.enableCursorRects();
                ns.orderOut(None);
                shrink_hidden_overlay(&ns, &label);
            }
        }
    }
    remove_magnifier_mt(app);
    remove_esc_monitor();
    if !app.state::<AppState>().selftest {
        NSCursor::arrowCursor().set();
    }
    if had_overlay {
        schedule_overlay_recycle(app);
    }
}

pub fn end_session(app: &AppHandle) -> Option<PreviousFocus> {
    let handle = app.clone();
    on_main(app, move || hide_overlays(&handle));
    lock(&app.state::<AppState>().session).take().and_then(|s| s.previous_focus)
}

pub fn restore(app: &AppHandle, prev: Option<PreviousFocus>) {
    on_main(app, move || activate_previous(prev));
}

pub fn cancel(app: &AppHandle) {
    let previous = end_session(app);
    restore(app, previous);
}

fn activate_previous(pid: Option<PreviousFocus>) {
    if let Some(app) = pid.and_then(NSRunningApplication::runningApplicationWithProcessIdentifier) {
        app.activateWithOptions(NSApplicationActivationOptions(0));
    }
}

fn frontmost_app_pid() -> Option<PreviousFocus> {
    if MainThreadMarker::new().is_none() {
        return None;
    }
    let pid = NSWorkspace::sharedWorkspace().frontmostApplication()?.processIdentifier();
    (pid != std::process::id() as i32).then_some(pid)
}

static PERMISSION_FLOW: AtomicBool = AtomicBool::new(false);

fn permission_dialog(app: &AppHandle) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    if PERMISSION_FLOW.swap(true, Ordering::SeqCst) {
        clog!("the permission flow is already open; not opening another one");
        return;
    }
    clog!("showing the permission dialog and opening System Settings on request");
    let handle = app.clone();
    app.dialog()
        .message("Cuting 需要「屏幕录制」权限才能截图。\n\n点击「打开系统设置」后，在列表中打开 Cuting；\n授权成功后 Cuting 会自动重启并进入截图。")
        .title("需要屏幕录制权限")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom("打开系统设置".into(), "稍后".into()))
        .show(move |ok| {
            if ok {
                open_screen_settings();
            }
            watch_permission(handle.clone(), ok);
        });
}

fn watch_permission(app: AppHandle, watch: bool) {
    if !watch {
        PERMISSION_FLOW.store(false, Ordering::SeqCst);
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..600 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if capture::screen_capture_allowed() {
                clog!("screen recording permission granted; offering a restart");
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || offer_restart(&handle));
                return;
            }
        }
        PERMISSION_FLOW.store(false, Ordering::SeqCst);
    });
}

fn offer_restart(app: &AppHandle) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    let handle = app.clone();
    app.dialog()
        .message("屏幕录制权限已获取。\n\n重启 Cuting 后生效，现在重启吗？")
        .title("授权成功")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom("立即重启".into(), "稍后自行重启".into()))
        .show(move |yes| {
            PERMISSION_FLOW.store(false, Ordering::SeqCst);
            if yes {
                relaunch(&handle);
            }
        });
}

fn relaunch(app: &AppHandle) {
    let exe = std::env::current_exe().ok();
    let bundle = exe
        .as_ref()
        .and_then(|p| p.ancestors().nth(2).map(std::path::Path::to_path_buf))
        .filter(|p| p.extension().is_some_and(|e| e == "app"));
    if let Some(bundle) = bundle {
        let _ = std::process::Command::new("open").arg(bundle).spawn();
    } else if let Some(exe) = exe {
        let _ = std::process::Command::new(exe).spawn();
    }
    app.exit(0);
}

pub fn open_screen_settings() {
    let _ = std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        .spawn();
}

// ------------------------------------------------------------ overlay windows

pub fn prewarm(app: &AppHandle) {
    let monitors = capture::active_displays();
    if monitors.is_empty() {
        clog!("prewarm: no active displays right now");
        return;
    }
    for monitor in monitors {
        if let Err(e) = ensure_overlay_window(app, &monitor) {
            clog!("{e}");
        }
    }
}

static RECONFIG_APP: OnceLock<AppHandle> = OnceLock::new();
static RECONFIG_SEQ: AtomicU64 = AtomicU64::new(0);

fn sync_overlays(app: &AppHandle) {
    if is_active(app) {
        return;
    }
    let monitors = capture::active_displays();
    let active_ids: Vec<u32> = monitors.iter().map(|m| m.id).collect();
    for monitor in &monitors {
        if let Err(e) = ensure_overlay_window(app, monitor) {
            clog!("{e}");
        }
    }
    if active_ids.is_empty() {
        return;
    }
    for (label, window) in app.webview_windows() {
        if let Some(id) = monitor_id_from_label(&label) {
            if !active_ids.contains(&id) {
                clog!("removing overlay window {label} for disconnected display");
                FROZEN_VIEWS.with(|v| { v.borrow_mut().remove(&label); });
                MAG_VIEWS.with(|v| { v.borrow_mut().remove(&label); });
                MAG_LABELS.with(|v| { v.borrow_mut().remove(&label); });
                if let Some(ns) = ns_window(&window) {
                    ns.orderOut(None);
                }
                let _ = window.destroy();
            }
        }
    }
}

extern "C-unwind" fn display_reconfigured(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    _user_info: *mut std::ffi::c_void,
) {
    capture::invalidate_capture_cache();
    if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
        return;
    }
    let Some(app) = RECONFIG_APP.get() else { return };
    let seq = RECONFIG_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let handle = app.clone();
    let flags = flags.0;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        if RECONFIG_SEQ.load(Ordering::Relaxed) != seq {
            return;
        }
        let handle2 = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            clog!("display change (flags {flags:#x}): syncing overlay windows");
            sync_overlays(&handle2);
        });
    });
}

pub fn install_display_reconfiguration(app: &AppHandle) {
    let _ = RECONFIG_APP.set(app.clone());
    unsafe {
        CGDisplayRegisterReconfigurationCallback(Some(display_reconfigured), std::ptr::null_mut());
    }
}

fn ensure_overlay_window(app: &AppHandle, monitor: &MonitorInfo) -> Result<WebviewWindow, String> {
    let label = overlay_label(monitor.id);
    if let Some(window) = app.get_webview_window(&label) {
        return Ok(window);
    }
    clog!("creating overlay window {label}");
    let window = WebviewWindowBuilder::new(app, &label, WebviewUrl::App("index.html".into()))
        .title("Cuting")
        .inner_size(HIDDEN_OVERLAY_SIZE, HIDDEN_OVERLAY_SIZE)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .accept_first_mouse(true)
        .build()
        .map_err(|e| format!("创建覆盖层窗口失败：{e}"))?;
    if let Some(ns) = ns_window(&window) {
        configure_overlay(&ns);
        let parked = Rect::new(monitor.rect.x, monitor.rect.y, HIDDEN_OVERLAY_SIZE, HIDDEN_OVERLAY_SIZE);
        ns.setFrame_display(to_ns_rect(&parked), false);
    }
    Ok(window)
}

fn configure_overlay(ns: &NSWindow) {
    ns.setLevel(NSScreenSaverWindowLevel);
    ns.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    ns.setAnimationBehavior(NSWindowAnimationBehavior::None);
    ns.setHasShadow(false);
    ns.setIgnoresMouseEvents(false);
}

fn prepare_overlay(window: &WebviewWindow, frame: &Frame) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("prepare_overlay must run on the main thread")?;
    let ns = ns_window(window).ok_or("覆盖层窗口尚未就绪")?;
    configure_overlay(&ns);
    let target = to_ns_rect(&frame.monitor.rect);
    ns.setFrame_display(target, true);

    let webview = webview_ns_view(&ns).ok_or("覆盖层的网页视图尚未就绪")?;
    let view = frozen_view(mtm, &ns, &webview, window.label());
    let bounds = ns
        .contentView()
        .map(|c| c.bounds())
        .unwrap_or_else(|| cg_rect(0.0, 0.0, target.size.width, target.size.height));
    webview.setFrame(bounds);
    view.setFrame(bounds);
    let image = NSImage::initWithCGImage_size(
        NSImage::alloc(),
        &frame.cg_image(),
        CGSize::new(frame.monitor.rect.w, frame.monitor.rect.h),
    );
    view.setImage(Some(&image));
    ensure_magnifier(mtm, &ns, &webview, window.label());
    let ns_frame = ns.frame();
    let web_frame = webview.frame();
    clog!(
        "overlay {} ready: display {}x{}@({},{}) px={}x{} scale={} win={}x{}@({},{}) web={}x{}",
        window.label(),
        frame.monitor.rect.w,
        frame.monitor.rect.h,
        frame.monitor.rect.x,
        frame.monitor.rect.y,
        frame.width,
        frame.height,
        frame.scale(),
        ns_frame.size.width,
        ns_frame.size.height,
        ns_frame.origin.x,
        ns_frame.origin.y,
        web_frame.size.width,
        web_frame.size.height,
    );
    Ok(())
}

fn frozen_view(mtm: MainThreadMarker, ns: &NSWindow, webview: &NSView, key: &str) -> Retained<NSImageView> {
    if let Some(view) = FROZEN_VIEWS.with(|views| views.borrow().get(key).cloned()) {
        return view;
    }
    let parent = unsafe { webview.superview() }
        .or_else(|| ns.contentView())
        .expect("window has a content view");
    let view = NSImageView::initWithFrame(NSImageView::alloc(mtm), parent.bounds());
    view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
    view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    parent.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, Some(webview));
    FROZEN_VIEWS.with(|views| views.borrow_mut().insert(key.to_string(), view.clone()));
    view
}

// ----------------------------------------------------------------- magnifier

fn ensure_magnifier(mtm: MainThreadMarker, ns: &NSWindow, webview: &NSView, key: &str) {
    let parent = unsafe { webview.superview() }
        .or_else(|| ns.contentView())
        .expect("window has a content view");
    let view = match MAG_VIEWS.with(|views| views.borrow().get(key).cloned()) {
        Some(view) => view,
        None => {
            let view = NSImageView::initWithFrame(NSImageView::alloc(mtm), cg_rect(0.0, 0.0, MAG_CSS, MAG_CSS));
            view.setAutoresizingMask(NSAutoresizingMaskOptions::empty());
            view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
            view.setHidden(true);
            parent.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Above, Some(webview));
            MAG_VIEWS.with(|views| views.borrow_mut().insert(key.to_string(), view.clone()));
            view
        }
    };
    if MAG_LABELS.with(|labels| labels.borrow().get(key).is_none()) {
        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFrame(cg_rect(0.0, 0.0, MAG_CSS, MAG_LABEL_CSS));
        label.setAutoresizingMask(NSAutoresizingMaskOptions::empty());
        label.setDrawsBackground(true);
        label.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(0.07, 0.88)));
        label.setTextColor(Some(&NSColor::whiteColor()));
        label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        label.setAlignment(NSTextAlignment::Center);
        label.setHidden(true);
        parent.addSubview_positioned_relativeTo(&label, NSWindowOrderingMode::Above, Some(&view));
        MAG_LABELS.with(|labels| labels.borrow_mut().insert(key.to_string(), label));
    }
}

pub fn set_magnifier_phase(app: &AppHandle, select: bool) {
    app.state::<AppState>().magnifier_on.store(select, Ordering::Relaxed);
    let handle = app.clone();
    on_main(app, move || {
        let selftest = handle.state::<AppState>().selftest;
        if select {
            if !selftest {
                set_overlay_cursor_rects(&handle, false);
                NSCursor::crosshairCursor().set();
            }
        } else {
            hide_magnifiers();
            if !selftest {
                set_overlay_cursor_rects(&handle, true);
            }
        }
    });
}

fn hide_magnifiers() {
    MAG_VIEWS.with(|views| {
        for view in views.borrow().values() {
            if !view.isHidden() {
                view.setHidden(true);
            }
        }
    });
    MAG_LABELS.with(|labels| {
        for label in labels.borrow().values() {
            if !label.isHidden() {
                label.setHidden(true);
            }
        }
    });
}

fn install_magnifier(app: &AppHandle) {
    if EVENT_MONITOR.with(|m| m.borrow().is_some()) {
        return;
    }
    app.state::<AppState>().magnifier_on.store(true, Ordering::Relaxed);
    let handle = app.clone();
    let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event.as_ref() };
        magnifier_track(&handle, event);
        event as *const NSEvent as *mut NSEvent
    });
    let mask = NSEventMask::MouseMoved | NSEventMask::LeftMouseDragged;
    let token = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) };
    EVENT_MONITOR.with(|m| *m.borrow_mut() = token);
    install_esc_monitor(app);
}

fn install_esc_monitor(app: &AppHandle) {
    if ESC_MONITOR.with(|m| m.borrow().is_some()) {
        return;
    }
    let handle = app.clone();
    let state_handle = app.clone();
    let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event.as_ref() };
        if event.r#type() == NSEventType::KeyDown
            && event.keyCode() == 53
            && state_handle.state::<AppState>().magnifier_on.load(Ordering::Relaxed)
        {
            clog!("esc rescue: canceling a session from the native monitor");
            cancel(&handle);
            return std::ptr::null_mut();
        }
        event as *const NSEvent as *mut NSEvent
    });
    let token = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) };
    ESC_MONITOR.with(|m| *m.borrow_mut() = token);
}

fn remove_esc_monitor() {
    ESC_MONITOR.with(|m| {
        if let Some(token) = m.borrow_mut().take() {
            unsafe { NSEvent::removeMonitor(&token) };
        }
    });
}

fn remove_magnifier_mt(app: &AppHandle) {
    EVENT_MONITOR.with(|m| {
        if let Some(token) = m.borrow_mut().take() {
            unsafe { NSEvent::removeMonitor(&token) };
        }
    });
    hide_magnifiers();
    MAG_VIEWS.with(|views| {
        for view in views.borrow().values() {
            view.setImage(None);
        }
    });
    app.state::<AppState>().magnifier_on.store(false, Ordering::Relaxed);
}

fn event_cg(event: &NSEvent) -> Option<(f64, f64)> {
    let Some(mtm) = MainThreadMarker::new() else { return None };
    let in_window = event.locationInWindow();
    let on_screen = event.window(mtm)?.convertPointToScreen(in_window);
    let main = CGDisplayBounds(CGMainDisplayID());
    Some((on_screen.x, main.origin.y + main.size.height - on_screen.y))
}

fn magnifier_track(app: &AppHandle, event: &NSEvent) {
    if !app.state::<AppState>().magnifier_on.load(Ordering::Relaxed) {
        hide_magnifiers();
        return;
    }
    let Some((gx, gy)) = event_cg(event) else {
        hide_magnifiers();
        return;
    };
    let now = crate::util::now_ms() as u64;
    if now.saturating_sub(MAG_LAST_UPDATE.load(Ordering::Relaxed)) < 30 {
        return;
    }
    MAG_LAST_UPDATE.store(now, Ordering::Relaxed);
    let state = app.state::<AppState>();
    let zoomed = {
        let session = lock(&state.session);
        session.as_ref().and_then(|s| zoom_at_cursor(gx, gy, s))
    };
    let Some(zoomed) = zoomed else {
        hide_magnifiers();
        return;
    };
    let label_key = overlay_label(zoomed.monitor_id);
    let view = MAG_VIEWS.with(|views| views.borrow().get(&label_key).cloned());
    let label = MAG_LABELS.with(|labels| labels.borrow().get(&label_key).cloned());
    let (Some(view), Some(label)) = (view, label) else { return };
    MAG_VIEWS.with(|views| {
        for (key, other) in views.borrow().iter() {
            let want_hidden = key != &label_key;
            if other.isHidden() != want_hidden {
                other.setHidden(want_hidden);
            }
        }
    });
    MAG_LABELS.with(|labels| {
        for (key, other) in labels.borrow().iter() {
            let want_hidden = key != &label_key;
            if other.isHidden() != want_hidden {
                other.setHidden(want_hidden);
            }
        }
    });
    let Some(image) = capture::rgba_to_image(&zoomed.pixels, zoomed.side, zoomed.side) else { return };
    let ns_image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, CGSize::new(MAG_CSS, MAG_CSS));
    view.setImage(Some(&ns_image));

    let (w, h) = (zoomed.monitor_rect.w, zoomed.monitor_rect.h);
    let (css_x, css_y) = (gx - zoomed.monitor_rect.x, gy - zoomed.monitor_rect.y);
    let stack = MAG_CSS + MAG_LABEL_CSS;
    let mut left = css_x + 18.0;
    let mut top = css_y + 18.0;
    if left + MAG_CSS > w - 4.0 {
        left = css_x - MAG_CSS - 18.0;
    }
    if top + stack > h - 4.0 {
        top = css_y - stack - 18.0;
    }
    left = left.clamp(4.0, (w - MAG_CSS - 4.0).max(4.0));
    top = top.clamp(4.0, (h - stack - 4.0).max(4.0));
    let magnifier_y = h - top - MAG_CSS;
    view.setFrameOrigin(CGPoint { x: left, y: magnifier_y });
    label.setFrameOrigin(CGPoint { x: left, y: magnifier_y - MAG_LABEL_CSS });
    let [r, g, b] = zoomed.picked;
    label.setStringValue(&NSString::from_str(&format!(
        "#{r:02X}{g:02X}{b:02X}   {}, {}",
        css_x.round() as i32,
        css_y.round() as i32
    )));
    if view.isHidden() {
        view.setHidden(false);
    }
    if label.isHidden() {
        label.setHidden(false);
    }
    if !state.selftest {
        NSCursor::crosshairCursor().set();
    }
}

// -------------------------------------------------------------- other windows

fn ensure_result_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    if let Some(window) = app.get_webview_window(RESULT_LABEL) {
        return Ok(window);
    }
    WebviewWindowBuilder::new(app, RESULT_LABEL, WebviewUrl::App("index.html".into()))
        .title("Cuting")
        .inner_size(RESULT_SIZE.0, RESULT_SIZE.1)
        .min_inner_size(420.0, 300.0)
        .always_on_top(true)
        .resizable(true)
        .visible(false)
        .build()
        .map_err(|e| format!("创建结果窗口失败：{e}"))
}

pub fn show_result(app: &AppHandle, payload: serde_json::Value, anchor: Option<(u32, Rect)>) {
    *lock(&app.state::<AppState>().pending_result) = Some(payload);
    let handle = app.clone();
    on_main(app, move || {
        let window = match ensure_result_window(&handle) {
            Ok(window) => window,
            Err(e) => {
                clog!("{e}");
                return;
            }
        };
        if let Some(ns) = ns_window(&window) {
            ns.setFrame_display(to_ns_rect(&result_frame(anchor)), false);
        }
        if !handle.state::<AppState>().selftest {
            if let Err(e) = window.show() {
                clog!("show result window: {e}");
            }
            let _ = window.set_focus();
        }
        let _ = handle.emit_to(RESULT_LABEL, "show-result", ());
    });
}

pub fn show_settings(app: &AppHandle) {
    let handle = app.clone();
    on_main(app, move || {
        let window = match handle.get_webview_window(SETTINGS_LABEL) {
            Some(window) => window,
            None => match WebviewWindowBuilder::new(&handle, SETTINGS_LABEL, WebviewUrl::App("index.html".into()))
                .title("Cuting 设置")
                .inner_size(600.0, 660.0)
                .min_inner_size(480.0, 420.0)
                .center()
                .visible(false)
                .build()
            {
                Ok(window) => window,
                Err(e) => {
                    clog!("创建设置窗口失败：{e}");
                    return;
                }
            },
        };
        let _ = window.unminimize();
        if !handle.state::<AppState>().selftest {
            if let Err(e) = window.show() {
                clog!("show settings window: {e}");
            }
            let _ = window.set_focus();
        }
    });
}

// ------------------------------------------------------------ self-test hooks

pub(crate) fn present_for_test(app: &AppHandle, mode: Mode, frames: Vec<Frame>) {
    present_inner(app, mode, frames, None, false);
}

pub(crate) fn overlay_report(app: &AppHandle, monitor_id: u32) -> serde_json::Value {
    use serde_json::json;
    let rect_json = |r: CGRect| json!({ "x": r.origin.x, "y": r.origin.y, "w": r.size.width, "h": r.size.height });
    let Some(window) = ns_window_of(app, monitor_id) else {
        return json!({ "error": "no overlay window" });
    };
    let key = overlay_label(monitor_id);
    let subviews: Vec<serde_json::Value> = window
        .contentView()
        .map(|content| {
            content
                .subviews()
                .iter()
                .map(|view| {
                    let class = view.class().name().to_string_lossy().into_owned();
                    let mut entry = json!({
                        "class": class,
                        "frame": rect_json(view.frame()),
                        "hidden": view.isHidden(),
                        "autoresizing": view.autoresizingMask().0,
                    });
                    if let Some(image_view) = view.downcast_ref::<NSImageView>() {
                        entry["image"] = image_view
                            .image()
                            .map(|image| {
                                let size = image.size();
                                let (pw, ph) = image
                                    .representations()
                                    .firstObject()
                                    .map(|rep| (rep.pixelsWide(), rep.pixelsHigh()))
                                    .unwrap_or((0, 0));
                                json!({ "size": [size.width, size.height], "pixels": [pw, ph] })
                            })
                            .unwrap_or(serde_json::Value::Null);
                    }
                    if class.contains("WebView") {
                        let draws_background = objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
                            view.valueForKey(&NSString::from_str("drawsBackground"))
                                .and_then(|value| value.downcast::<NSNumber>().ok())
                                .map(|number| number.boolValue())
                        }))
                        .ok();
                        entry["drawsBackground"] = json!(draws_background);
                    }
                    entry
                })
                .collect()
        })
        .unwrap_or_default();
    let magnifier = MAG_VIEWS.with(|views| {
        views.borrow().get(&key).map(|view| {
            let attached = unsafe { view.superview() }.is_some();
            json!({ "hidden": view.isHidden(), "attached": attached, "frame": rect_json(view.frame()) })
        })
    });
    let magnifier_label = MAG_LABELS.with(|labels| {
        labels.borrow().get(&key).map(|label| {
            json!({
                "hidden": label.isHidden(),
                "attached": unsafe { label.superview() }.is_some(),
                "frame": rect_json(label.frame()),
                "text": label.stringValue().to_string(),
            })
        })
    });
    json!({
        "frame": rect_json(window.frame()),
        "visible": window.isVisible(),
        "key": window.isKeyWindow(),
        "app_active": MainThreadMarker::new().is_some_and(|mtm| NSApplication::sharedApplication(mtm).isActive()),
        "opaque": window.isOpaque(),
        "background_alpha": window.backgroundColor().alphaComponent(),
        "subviews": subviews,
        "magnifier": magnifier,
        "magnifier_label": magnifier_label,
    })
}

pub(crate) fn post_mouse(app: &AppHandle, monitor_id: u32, kind: &str, x: f64, y: f64) -> Result<(), String> {
    let Some(mtm) = MainThreadMarker::new() else {
        return Err("post_mouse must run on the main thread".to_string());
    };
    let window = ns_window_of(app, monitor_id).ok_or("no overlay window")?;
    let event_type = match kind {
        "move" => NSEventType::MouseMoved,
        "down" => NSEventType::LeftMouseDown,
        "drag" => NSEventType::LeftMouseDragged,
        "up" => NSEventType::LeftMouseUp,
        _ => return Err(format!("unknown mouse event kind {kind}")),
    };
    let content_height = window.contentView().map_or(0.0, |content| content.frame().size.height);
    let location = CGPoint::new(x, content_height - y);
    let click_count: isize = if matches!(kind, "down" | "up") { 1 } else { 0 };
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        event_type,
        location,
        NSEventModifierFlags::empty(),
        NSProcessInfo::processInfo().systemUptime(),
        window.windowNumber(),
        None,
        0,
        click_count,
        0.0,
    )
    .ok_or("could not create the mouse event")?;
    NSApplication::sharedApplication(mtm).sendEvent(&event);
    Ok(())
}
