//! macOS pure native AppKit floating pinned-image windows ("贴图 / 盯图").

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezierPath, NSButton, NSCellImagePosition,
    NSColor, NSControl, NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSFont,
    NSFontWeightMedium, NSImage, NSImageScaling, NSImageSymbolConfiguration, NSImageSymbolScale, NSImageView, NSMenu,
    NSMenuItem, NSResponder, NSStatusWindowLevel, NSTextAlignment, NSTextField, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
use objc2_foundation::{NSObject, NSString};
use tauri::{AppHandle, Manager};

use super::{
    clamp_opacity, clamp_zoom, copy_pin, fit_initial_rect, folded_size, info, logical_base_size, ocr_pin, save_pin,
    with_store, zoom_frame_around, PinData, PinInfo, ACT_CLOSE, ACT_CLOSE_ALL, ACT_COPY, ACT_FLIP_H, ACT_FOLD,
    ACT_OCR, ACT_OPACITY_BASE, ACT_PASSTHROUGH, ACT_ROTATE, ACT_SAVE, ACT_SHADOW, ACT_TRANSLATE, ACT_ZOOM_BASE,
    BAR_BTN, BAR_GAP, BAR_MARGIN, BAR_PAD, MIN_SHORT_EDGE, NEXT_PIN, RESIZE_HIT,
};
use crate::capture;
use crate::clipboard;
use crate::clog;
use crate::geo::{cg_rect, Rect};
use crate::mem::PixelBuf;
use crate::overlay;
use crate::tray;
use crate::AppState;

struct NativePin {
    window: Retained<CutingPinWindow>,
    view: Retained<CutingPinView>,
}

thread_local! {
    static PIN_WINDOWS: RefCell<HashMap<String, NativePin>> = RefCell::new(HashMap::new());
}

// ------------------------------------------------------ native AppKit classes

define_class!(
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CutingPinWindow"]
    struct CutingPinWindow;

    impl CutingPinWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            true
        }
    }
);

impl CutingPinWindow {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>();
        let win: Retained<Self> = unsafe {
            msg_send![
                super(this.set_ivars(())),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        unsafe { win.setReleasedWhenClosed(false) };
        win
    }
}

struct ChromeIvars {
    hovered: Cell<bool>,
    folded: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CutingPinChromeView"]
    #[ivars = ChromeIvars]
    struct PinChromeView;

    impl PinChromeView {
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            false
        }

        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _point: CGPoint) -> *mut NSView {
            std::ptr::null_mut()
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: CGRect) {
            let bounds = self.bounds();
            let hovered = self.ivars().hovered.get();
            let folded = self.ivars().folded.get();

            if folded {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.231, 0.510, 0.965, 1.0).setStroke();
                let path = NSBezierPath::bezierPathWithRect(cg_rect(1.0, 1.0, bounds.size.width - 2.0, bounds.size.height - 2.0));
                path.setLineWidth(2.0);
                path.stroke();
            } else if hovered {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.231, 0.510, 0.965, 1.0).setStroke();
                let path = NSBezierPath::bezierPathWithRect(cg_rect(0.75, 0.75, bounds.size.width - 1.5, bounds.size.height - 1.5));
                path.setLineWidth(1.5);
                path.stroke();
            } else {
                NSColor::colorWithWhite_alpha(1.0, 0.28).setStroke();
                let inner = NSBezierPath::bezierPathWithRect(cg_rect(1.5, 1.5, bounds.size.width - 3.0, bounds.size.height - 3.0));
                inner.setLineWidth(1.0);
                inner.stroke();
                NSColor::colorWithWhite_alpha(0.0, 0.26).setStroke();
                let outer = NSBezierPath::bezierPathWithRect(cg_rect(0.5, 0.5, bounds.size.width - 1.0, bounds.size.height - 1.0));
                outer.setLineWidth(1.0);
                outer.stroke();
            }

            if hovered && !folded && bounds.size.width >= 64.0 && bounds.size.height >= 48.0 {
                let x = bounds.size.width - 4.0;
                let y = 4.0;
                NSColor::colorWithWhite_alpha(0.0, 0.55).setStroke();
                let shadow = NSBezierPath::bezierPath();
                shadow.moveToPoint(CGPoint::new(x - 8.5, y + 0.5));
                shadow.lineToPoint(CGPoint::new(x - 0.5, y + 0.5));
                shadow.lineToPoint(CGPoint::new(x - 0.5, y + 8.5));
                shadow.setLineWidth(3.2);
                shadow.stroke();

                NSColor::colorWithWhite_alpha(1.0, 0.95).setStroke();
                let grip = NSBezierPath::bezierPath();
                grip.moveToPoint(CGPoint::new(x - 8.0, y + 1.0));
                grip.lineToPoint(CGPoint::new(x - 1.0, y + 1.0));
                grip.lineToPoint(CGPoint::new(x - 1.0, y + 8.0));
                grip.setLineWidth(1.8);
                grip.stroke();
            }
        }
    }
);

impl PinChromeView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(ChromeIvars {
            hovered: Cell::new(false),
            folded: Cell::new(false),
        });
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        view
    }
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CutingPinPillView"]
    struct PinPillView;

    impl PinPillView {
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            false
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: CGRect) {
            let b = self.bounds();
            let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(b, 7.0, 7.0);
            NSColor::colorWithSRGBRed_green_blue_alpha(0.067, 0.094, 0.153, 0.84).setFill();
            path.fill();
            NSColor::colorWithWhite_alpha(1.0, 0.16).setStroke();
            let stroke = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                cg_rect(0.5, 0.5, (b.size.width - 1.0).max(0.0), (b.size.height - 1.0).max(0.0)),
                6.5,
                6.5,
            );
            stroke.setLineWidth(1.0);
            stroke.stroke();
        }
    }
);

impl PinPillView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

struct PinViewIvars {
    label: String,
    app: AppHandle,
    image_view: Retained<NSImageView>,
    chrome: Retained<PinChromeView>,
    bar: Retained<PinPillView>,
    hud_box: Retained<PinPillView>,
    hud_label: Retained<NSTextField>,
    bar_buttons: RefCell<Vec<Retained<NSButton>>>,
    tracking_area: RefCell<Option<Retained<NSTrackingArea>>>,
    hovered: Cell<bool>,
    folded: Cell<bool>,
    hud_seq: Cell<u64>,
    busy_text: RefCell<Option<String>>,
    move_start: Cell<Option<CGPoint>>,
    resize_drag: Cell<Option<(f64, f64, f64, f64)>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CutingPinView"]
    #[ivars = PinViewIvars]
    struct CutingPinView;

    impl CutingPinView {
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            false
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
            if let Some(old) = self.ivars().tracking_area.borrow_mut().take() {
                self.removeTrackingArea(&old);
            }
            let opts = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect;
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    self.bounds(),
                    opts,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
            *self.ivars().tracking_area.borrow_mut() = Some(area);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.set_hovered(true);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.set_hovered(false);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let iv = self.ivars();
            if let Some(win) = self.window() {
                win.makeKeyWindow();
            }
            if event.clickCount() == 2 {
                iv.move_start.set(None);
                iv.resize_drag.set(None);
                if iv.folded.get() {
                    let _ = toggle_fold(&iv.app, &iv.label);
                } else {
                    close(&iv.app, &iv.label);
                }
                return;
            }
            let local = self.convertPoint_fromView(event.locationInWindow(), None);
            let b = self.bounds();
            let in_resize = !iv.folded.get()
                && b.size.width >= 64.0
                && b.size.height >= 48.0
                && local.x >= b.size.width - RESIZE_HIT
                && local.y <= RESIZE_HIT;
            if in_resize {
                let mouse = NSEvent::mouseLocation();
                iv.resize_drag.set(Some((mouse.x, mouse.y, b.size.width, b.size.height)));
                iv.move_start.set(None);
            } else {
                iv.resize_drag.set(None);
                iv.move_start.set(Some(NSEvent::mouseLocation()));
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let iv = self.ivars();
            if let Some((sx, sy, sw, sh)) = iv.resize_drag.get() {
                let m = NSEvent::mouseLocation();
                let dx = m.x - sx;
                let dy = sy - m.y;
                let aspect = sw / sh.max(1.0);
                let target_w = if dx.abs() >= dy.abs() { sw + dx } else { (sh + dy) * aspect };
                if let Some(info) = resize_to_width(&iv.app, &iv.label, target_w.max(MIN_SHORT_EDGE)) {
                    self.flash_hud(&format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                }
                return;
            }
            if let Some(start) = iv.move_start.get() {
                let m = NSEvent::mouseLocation();
                if (m.x - start.x).abs() + (m.y - start.y).abs() > 3.0 {
                    iv.move_start.set(None);
                    if let Some(win) = self.window() {
                        win.performWindowDragWithEvent(event);
                    }
                }
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            let iv = self.ivars();
            iv.move_start.set(None);
            iv.resize_drag.set(None);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            if let Some(mtm) = MainThreadMarker::new() {
                let iv = self.ivars();
                if let Some(menu) = build_context_menu(mtm, &iv.app, &iv.label, self) {
                    NSMenu::popUpContextMenu_withEvent_forView(&menu, event, self);
                }
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let raw = event.scrollingDeltaY();
            if raw == 0.0 {
                return;
            }
            let dy = if event.hasPreciseScrollingDeltas() { raw } else { raw * 14.0 };
            let iv = self.ivars();
            let mods = event.modifierFlags();
            if mods.contains(NSEventModifierFlags::Option) || mods.contains(NSEventModifierFlags::Shift) {
                let delta = (dy / 420.0).clamp(-0.08, 0.08);
                if let Some(info) = set_opacity(&iv.app, &iv.label, delta, true) {
                    self.flash_hud(&format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
                }
                return;
            }
            if iv.folded.get() {
                return;
            }
            let factor = (dy.clamp(-120.0, 120.0) * 0.0028).exp();
            let b = self.bounds();
            let local = self.convertPoint_fromView(event.locationInWindow(), None);
            let rx = if b.size.width > 0.0 { (local.x / b.size.width).clamp(0.0, 1.0) } else { 0.5 };
            let ry = if b.size.height > 0.0 { (1.0 - local.y / b.size.height).clamp(0.0, 1.0) } else { 0.5 };
            if let Some(info) = set_zoom(&iv.app, &iv.label, factor, true, rx, ry) {
                self.flash_hud(&format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let iv = self.ivars();
            let mods = event.modifierFlags();
            let cmd = mods.contains(NSEventModifierFlags::Command) || mods.contains(NSEventModifierFlags::Control);
            let code = event.keyCode();
            if code == 53 {
                close(&iv.app, &iv.label);
                return;
            }
            let ch = event.charactersIgnoringModifiers().map(|s| s.to_string()).unwrap_or_default();
            match ch.as_str() {
                "w" | "W" if cmd => close(&iv.app, &iv.label),
                "c" | "C" if cmd => self.dispatch_action(ACT_COPY),
                "s" | "S" if cmd => self.dispatch_action(ACT_SAVE),
                "=" | "+" => {
                    if let Some(info) = set_zoom(&iv.app, &iv.label, 1.1, true, 0.5, 0.5) {
                        self.flash_hud(&format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                    }
                }
                "-" | "_" => {
                    if let Some(info) = set_zoom(&iv.app, &iv.label, 1.0 / 1.1, true, 0.5, 0.5) {
                        self.flash_hud(&format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                    }
                }
                "0" => {
                    if let Some(info) = set_zoom(&iv.app, &iv.label, 1.0, false, 0.5, 0.5) {
                        self.flash_hud(&format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                    }
                }
                "[" if !cmd => {
                    if let Some(info) = set_opacity(&iv.app, &iv.label, -0.1, true) {
                        self.flash_hud(&format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
                    }
                }
                "]" if !cmd => {
                    if let Some(info) = set_opacity(&iv.app, &iv.label, 0.1, true) {
                        self.flash_hud(&format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
                    }
                }
                "r" | "R" if !cmd => self.dispatch_action(ACT_ROTATE),
                "h" | "H" if !cmd => self.dispatch_action(ACT_FLIP_H),
                " " if !cmd => self.dispatch_action(ACT_FOLD),
                _ => {}
            }
        }

        #[unsafe(method(handlePinAction:))]
        fn handle_pin_action(&self, sender: &AnyObject) {
            let tag = if let Some(ctrl) = sender.downcast_ref::<NSControl>() {
                ctrl.tag()
            } else if let Some(item) = sender.downcast_ref::<NSMenuItem>() {
                item.tag()
            } else {
                return;
            };
            self.dispatch_action(tag);
        }
    }
);

impl CutingPinView {
    fn new(mtm: MainThreadMarker, app: AppHandle, label: String, frame: CGRect) -> Retained<Self> {
        let image_view = NSImageView::initWithFrame(NSImageView::alloc(mtm), frame);
        image_view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        image_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);

        let chrome = PinChromeView::new(mtm, frame);
        let bar = PinPillView::new(mtm, cg_rect(0.0, 0.0, 60.0, BAR_BTN + BAR_PAD * 2.0));
        bar.setHidden(true);

        let hud_box = PinPillView::new(mtm, cg_rect(0.0, 0.0, 80.0, 24.0));
        hud_box.setHidden(true);
        let hud_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        hud_label.setTextColor(Some(&NSColor::whiteColor()));
        hud_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        hud_label.setAlignment(NSTextAlignment::Center);
        hud_box.addSubview(&hud_label);

        let this = mtm.alloc::<Self>().set_ivars(PinViewIvars {
            label,
            app,
            image_view: image_view.clone(),
            chrome: chrome.clone(),
            bar: bar.clone(),
            hud_box: hud_box.clone(),
            hud_label,
            bar_buttons: RefCell::new(Vec::new()),
            tracking_area: RefCell::new(None),
            hovered: Cell::new(false),
            folded: Cell::new(false),
            hud_seq: Cell::new(0),
            busy_text: RefCell::new(None),
            move_start: Cell::new(None),
            resize_drag: Cell::new(None),
        });
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        view.addSubview(&image_view);
        view.addSubview(&chrome);
        view.addSubview(&bar);
        view.addSubview(&hud_box);
        view.rebuild_bar(mtm);
        view
    }

    fn set_hovered(&self, hovered: bool) {
        let iv = self.ivars();
        if iv.hovered.get() == hovered {
            return;
        }
        iv.hovered.set(hovered);
        iv.chrome.ivars().hovered.set(hovered);
        iv.bar.setHidden(!hovered);
        iv.chrome.setNeedsDisplay(true);
    }

    fn sync_layout(&self, mtm: MainThreadMarker, folded: bool) {
        let iv = self.ivars();
        let b = self.bounds();
        iv.image_view.setFrame(b);
        iv.chrome.setFrame(b);
        iv.folded.set(folded);
        iv.chrome.ivars().folded.set(folded);
        self.rebuild_bar(mtm);
        self.layout_hud();
        iv.chrome.setNeedsDisplay(true);
    }

    fn rebuild_bar(&self, mtm: MainThreadMarker) {
        let iv = self.ivars();
        let b = self.bounds();
        let folded = iv.folded.get();

        for old in iv.bar_buttons.borrow_mut().drain(..) {
            old.removeFromSuperview();
        }

        let specs: &[(&str, &str, isize)] = if folded {
            &[
                ("arrow.up.left.and.arrow.down.right", "展开原图 (Space / 双击)", ACT_FOLD),
                ("xmark", "关闭贴图 (Esc)", ACT_CLOSE),
            ]
        } else if b.size.width >= 180.0 {
            &[
                ("doc.on.doc", "复制图片 (⌘C)", ACT_COPY),
                ("square.and.arrow.down", "保存为 PNG (⌘S)", ACT_SAVE),
                ("text.viewfinder", "提取文字 (OCR)", ACT_OCR),
                ("rotate.right", "顺时针旋转 90° (R)", ACT_ROTATE),
                ("arrow.down.right.and.arrow.up.left", "收起为缩略图 (Space)", ACT_FOLD),
                ("xmark", "关闭贴图 (Esc / 双击)", ACT_CLOSE),
            ]
        } else if b.size.width >= 110.0 {
            &[
                ("doc.on.doc", "复制图片 (⌘C)", ACT_COPY),
                ("arrow.down.right.and.arrow.up.left", "收起为缩略图 (Space)", ACT_FOLD),
                ("xmark", "关闭贴图 (Esc / 双击)", ACT_CLOSE),
            ]
        } else {
            &[
                ("doc.on.doc", "复制图片 (⌘C)", ACT_COPY),
                ("xmark", "关闭贴图 (Esc / 双击)", ACT_CLOSE),
            ]
        };

        let n = specs.len() as f64;
        let bar_w = BAR_PAD * 2.0 + n * BAR_BTN + (n - 1.0).max(0.0) * BAR_GAP;
        let bar_h = BAR_BTN + BAR_PAD * 2.0;
        let bx = (b.size.width - bar_w - BAR_MARGIN).max(2.0);
        let by = (b.size.height - bar_h - BAR_MARGIN).max(2.0);
        iv.bar.setFrame(cg_rect(bx, by, bar_w, bar_h));

        let sym_cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight_scale(
            12.0,
            unsafe { NSFontWeightMedium },
            NSImageSymbolScale::Medium,
        );
        let target: &AnyObject = self;
        let mut created = Vec::with_capacity(specs.len());
        for (idx, &(symbol, tip, tag)) in specs.iter().enumerate() {
            let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(symbol), None)
                .and_then(|i| i.imageWithSymbolConfiguration(&sym_cfg))
                .unwrap_or_else(|| NSImage::initWithSize(NSImage::alloc(), CGSize::new(14.0, 14.0)));
            let btn = unsafe {
                NSButton::buttonWithImage_target_action(&img, Some(target), Some(sel!(handlePinAction:)), mtm)
            };
            btn.setBordered(false);
            btn.setImagePosition(NSCellImagePosition::ImageOnly);
            btn.setContentTintColor(Some(&NSColor::colorWithWhite_alpha(1.0, 0.94)));
            btn.setToolTip(Some(&NSString::from_str(tip)));
            btn.setTag(tag);
            let x = BAR_PAD + idx as f64 * (BAR_BTN + BAR_GAP);
            btn.setFrame(cg_rect(x, BAR_PAD, BAR_BTN, BAR_BTN));
            iv.bar.addSubview(&btn);
            created.push(btn);
        }
        *iv.bar_buttons.borrow_mut() = created;
        iv.bar.setNeedsDisplay(true);
    }

    fn layout_hud(&self) {
        let iv = self.ivars();
        if iv.hud_box.isHidden() {
            return;
        }
        let b = self.bounds();
        iv.hud_label.sizeToFit();
        let text_sz = iv.hud_label.frame().size;
        let pill_w = (text_sz.width + 18.0).min((b.size.width - 12.0).max(40.0));
        let pill_h = 24.0;
        let x = ((b.size.width - pill_w) / 2.0).max(4.0);
        let y = 8.0_f64.min((b.size.height - pill_h - 4.0).max(2.0));
        iv.hud_box.setFrame(cg_rect(x, y, pill_w, pill_h));
        iv.hud_label.setFrame(cg_rect(6.0, (pill_h - text_sz.height) / 2.0 - 0.5, (pill_w - 12.0).max(1.0), text_sz.height + 1.0));
        iv.hud_box.setNeedsDisplay(true);
    }

    fn flash_hud(&self, text: &str, ms: u64) {
        let iv = self.ivars();
        let seq = iv.hud_seq.get().wrapping_add(1);
        iv.hud_seq.set(seq);
        iv.hud_label.setStringValue(&NSString::from_str(text));
        iv.hud_box.setHidden(false);
        self.layout_hud();

        let app = iv.app.clone();
        let label = iv.label.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            let h = app.clone();
            let _ = app.run_on_main_thread(move || {
                let _ = h;
                PIN_WINDOWS.with(|m| {
                    if let Some(native) = m.borrow().get(&label) {
                        let iv = native.view.ivars();
                        if iv.hud_seq.get() == seq && iv.busy_text.borrow().is_none() {
                            iv.hud_box.setHidden(true);
                        }
                    }
                });
            });
        });
    }

    fn set_busy_hud(&self, text: Option<&str>) {
        let iv = self.ivars();
        *iv.busy_text.borrow_mut() = text.map(str::to_string);
        if let Some(t) = text {
            iv.hud_seq.set(iv.hud_seq.get().wrapping_add(1));
            iv.hud_label.setStringValue(&NSString::from_str(t));
            iv.hud_box.setHidden(false);
            self.layout_hud();
        } else {
            iv.hud_box.setHidden(true);
        }
    }

    fn dispatch_action(&self, tag: isize) {
        let iv = self.ivars();
        let app = iv.app.clone();
        let label = iv.label.clone();
        match tag {
            ACT_COPY => {
                if let Err(e) = copy_pin(&app, &label) {
                    self.flash_hud(&e, 1800);
                }
            }
            ACT_SAVE => {
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = save_pin(&app, &label).await {
                        show_toast(&app, &label, &e, 1800);
                    }
                });
            }
            ACT_OCR | ACT_TRANSLATE => {
                let act = if tag == ACT_TRANSLATE { "translate" } else { "ocr" };
                tauri::async_runtime::spawn(async move {
                    let _ = ocr_pin(&app, &label, act).await;
                });
            }
            ACT_ROTATE => { let _ = rotate_cw(&app, &label); }
            ACT_FLIP_H => { let _ = flip_horizontal(&app, &label); }
            ACT_SHADOW => { let _ = toggle_shadow(&app, &label); }
            ACT_FOLD => { let _ = toggle_fold(&app, &label); }
            ACT_PASSTHROUGH => { let _ = set_click_through(&app, &label, true); }
            ACT_CLOSE => close(&app, &label),
            ACT_CLOSE_ALL => close_all(&app),
            t if (ACT_ZOOM_BASE..ACT_OPACITY_BASE).contains(&t) => {
                let pct = (t - ACT_ZOOM_BASE) as f64;
                if let Some(info) = set_zoom(&app, &label, pct / 100.0, false, 0.5, 0.5) {
                    self.flash_hud(&format!("{}%", (info.zoom * 100.0).round() as i32), 1100);
                }
            }
            t if t >= ACT_OPACITY_BASE => {
                let pct = (t - ACT_OPACITY_BASE) as f64;
                if let Some(info) = set_opacity(&app, &label, pct / 100.0, false) {
                    self.flash_hud(&format!("透明度 {}%", (info.opacity * 100.0).round() as i32), 1100);
                }
            }
            _ => {}
        }
    }
}

fn make_menu_item(
    mtm: MainThreadMarker,
    title: &str,
    key: &str,
    tag: isize,
    checked: Option<bool>,
    target: &AnyObject,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(sel!(handlePinAction:)),
            &NSString::from_str(key),
        )
    };
    unsafe { item.setTarget(Some(target)) };
    item.setTag(tag);
    if let Some(on) = checked {
        item.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff });
    }
    item
}

fn build_context_menu(
    mtm: MainThreadMarker,
    app: &AppHandle,
    label: &str,
    target: &CutingPinView,
) -> Option<Retained<NSMenu>> {
    let (info, total) = with_store(app, |store| {
        let entry = store.entries.get(label)?;
        Some((entry.info(), store.entries.len()))
    })?;
    let tgt: &AnyObject = target;
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));

    menu.addItem(&make_menu_item(mtm, "复制图片", "c", ACT_COPY, None, tgt));
    menu.addItem(&make_menu_item(mtm, "保存为 PNG…", "s", ACT_SAVE, None, tgt));
    menu.addItem(&make_menu_item(mtm, "提取文字 (OCR)", "", ACT_OCR, None, tgt));
    menu.addItem(&make_menu_item(mtm, "翻译文字", "", ACT_TRANSLATE, None, tgt));
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    let z_pct = (info.zoom * 100.0).round() as i32;
    let zoom_parent = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(&format!("缩放 ({z_pct}%)")),
            None,
            &NSString::from_str(""),
        )
    };
    let zoom_sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
    for (pct, title, key) in [
        (50, "50%", ""),
        (75, "75%", ""),
        (100, "实际大小 (100%)", "0"),
        (150, "150%", ""),
        (200, "200%", ""),
    ] {
        zoom_sub.addItem(&make_menu_item(mtm, title, key, ACT_ZOOM_BASE + pct, Some((z_pct - pct as i32).abs() <= 2), tgt));
    }
    menu.addItem(&zoom_parent);
    menu.setSubmenu_forItem(Some(&zoom_sub), &zoom_parent);

    let o_pct = (info.opacity * 100.0).round() as i32;
    let op_parent = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(&format!("透明度 ({o_pct}%)")),
            None,
            &NSString::from_str(""),
        )
    };
    let op_sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
    for pct in [100, 80, 60, 40, 20] {
        op_sub.addItem(&make_menu_item(
            mtm,
            &format!("{pct}%"),
            "",
            ACT_OPACITY_BASE + pct,
            Some((o_pct - pct as i32).abs() <= 5),
            tgt,
        ));
    }
    menu.addItem(&op_parent);
    menu.setSubmenu_forItem(Some(&op_sub), &op_parent);

    menu.addItem(&make_menu_item(mtm, "顺时针旋转 90°", "r", ACT_ROTATE, None, tgt));
    menu.addItem(&make_menu_item(mtm, "水平翻转", "h", ACT_FLIP_H, Some(info.flipped_h), tgt));
    menu.addItem(&make_menu_item(mtm, "窗口阴影", "", ACT_SHADOW, Some(info.shadow), tgt));
    let fold_title = if info.folded { "展开原图" } else { "收起为缩略图" };
    menu.addItem(&make_menu_item(mtm, fold_title, "", ACT_FOLD, None, tgt));
    menu.addItem(&make_menu_item(mtm, "鼠标穿透（可从菜单栏恢复）", "", ACT_PASSTHROUGH, None, tgt));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&make_menu_item(mtm, "关闭贴图", "", ACT_CLOSE, None, tgt));
    if total > 1 {
        menu.addItem(&make_menu_item(mtm, &format!("关闭全部贴图 ({total})"), "", ACT_CLOSE_ALL, None, tgt));
    }
    Some(menu)
}

// ------------------------------------------------------------ AppKit helpers

fn from_ns_rect(r: CGRect) -> Rect {
    let main = CGDisplayBounds(CGMainDisplayID());
    let top = main.origin.y + main.size.height - (r.origin.y + r.size.height);
    Rect::new(r.origin.x, top, r.size.width, r.size.height)
}

fn configure_pin_window(ns: &NSWindow, shadow: bool, opacity: f64, click_through: bool) {
    ns.setLevel(NSStatusWindowLevel);
    ns.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    ns.setAnimationBehavior(NSWindowAnimationBehavior::None);
    ns.setOpaque(false);
    ns.setBackgroundColor(Some(&NSColor::clearColor()));
    ns.setHasShadow(shadow);
    ns.setAlphaValue(opacity);
    ns.setIgnoresMouseEvents(click_through);
}

fn set_pin_image(label: &str, rgba: Arc<PixelBuf>, pw: u32, ph: u32, dw: f64, dh: f64) -> Result<(), String> {
    let cg = capture::rgba_buf_to_image_alpha(rgba, pw, ph).ok_or("无法构建贴图图像")?;
    let image = NSImage::initWithCGImage_size(NSImage::alloc(), &cg, CGSize::new(dw.max(1.0), dh.max(1.0)));
    PIN_WINDOWS.with(|m| {
        if let Some(native) = m.borrow().get(label) {
            native.view.ivars().image_view.setImage(Some(&image));
            native.window.invalidateShadow();
        }
    });
    Ok(())
}

fn apply_frame(label: &str, rect: &Rect, folded: bool) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    PIN_WINDOWS.with(|m| {
        if let Some(native) = m.borrow().get(label) {
            native.window.setFrame_display(overlay::to_ns_rect(rect), true);
            native.view.sync_layout(mtm, folded);
            native.window.invalidateShadow();
        }
    });
}

pub(crate) fn show_toast(app: &AppHandle, label: &str, text: &str, ms: u64) {
    let label = label.to_string();
    let text = text.to_string();
    run_on_main(app, move || {
        PIN_WINDOWS.with(|m| {
            if let Some(native) = m.borrow().get(&label) {
                native.view.flash_hud(&text, ms);
            }
        });
    });
}

pub(crate) fn show_busy(app: &AppHandle, label: &str, text: Option<&str>) {
    let label = label.to_string();
    let text = text.map(str::to_string);
    run_on_main(app, move || {
        PIN_WINDOWS.with(|m| {
            if let Some(native) = m.borrow().get(&label) {
                native.view.set_busy_hud(text.as_deref());
            }
        });
    });
}

fn monitor_under_mouse() -> Rect {
    let monitors = capture::active_displays();
    let (mx, my) = overlay::mouse_cg();
    monitors
        .iter()
        .find(|m| m.rect.contains(mx, my))
        .or_else(|| monitors.iter().find(|m| m.is_main))
        .or_else(|| monitors.first())
        .map(|m| m.rect)
        .unwrap_or_else(|| Rect::new(0.0, 0.0, 1440.0, 900.0))
}

pub(crate) fn run_on_main(app: &AppHandle, f: impl FnOnce() + Send + 'static) {
    if MainThreadMarker::new().is_some() {
        f();
    } else {
        let _ = app.run_on_main_thread(f);
    }
}

pub(crate) fn current_rect(label: &str) -> Option<Rect> {
    PIN_WINDOWS.with(|m| m.borrow().get(label).map(|n| from_ns_rect(n.window.frame())))
}

// ------------------------------------------------------------------ lifecycle

pub fn create_pin(
    app: &AppHandle,
    rgba: PixelBuf,
    width: u32,
    height: u32,
    scale: f64,
    rect: Rect,
    zoom: f64,
) -> Result<PinInfo, String> {
    let mtm = MainThreadMarker::new().ok_or("create_pin 必须在主线程调用")?;
    if width == 0 || height == 0 || rgba.len() < width as usize * height as usize * 4 {
        return Err("贴图像素无效".to_string());
    }
    let id = NEXT_PIN.fetch_add(1, Ordering::Relaxed);
    let label = format!("pin-{id}");
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let (bw, bh) = logical_base_size(width, height, scale, 0);
    let zoom = clamp_zoom(zoom, bw, bh);
    let display_w = (bw * zoom).round().max(1.0);
    let display_h = (bh * zoom).round().max(1.0);
    let target = Rect::new(rect.x, rect.y, display_w, display_h);

    let ns_frame = overlay::to_ns_rect(&target);
    let window = CutingPinWindow::new(mtm, ns_frame);
    configure_pin_window(&window, true, 1.0, false);

    let content_rect = cg_rect(0.0, 0.0, target.w, target.h);
    let view = CutingPinView::new(mtm, app.clone(), label.clone(), content_rect);
    window.setContentView(Some(&view));
    let _ = window.makeFirstResponder(Some(&view));

    let rgba = Arc::new(rgba);
    let cg = capture::rgba_buf_to_image_alpha(rgba.clone(), width, height).ok_or("无法构建贴图图像")?;
    let image = NSImage::initWithCGImage_size(NSImage::alloc(), &cg, CGSize::new(target.w, target.h));
    view.ivars().image_view.setImage(Some(&image));

    PIN_WINDOWS.with(|m| {
        m.borrow_mut().insert(label.clone(), NativePin { window: window.clone(), view: view.clone() });
    });

    let entry = PinData {
        label: label.clone(),
        width,
        height,
        rgba,
        scale,
        zoom,
        opacity: 1.0,
        rotation: 0,
        flipped_h: false,
        shadow: true,
        folded: false,
        unfolded_rect: None,
        click_through: false,
    };
    let info = entry.info();
    with_store(app, |store| {
        store.entries.insert(label.clone(), entry);
        if store.all_hidden {
            store.all_hidden = false;
            PIN_WINDOWS.with(|m| {
                for (other, native) in m.borrow().iter() {
                    if other != &label {
                        native.window.orderFrontRegardless();
                    }
                }
            });
        }
    });

    if !app.state::<AppState>().selftest {
        let application = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        application.activateIgnoringOtherApps(true);
        application.activate();
        window.orderFrontRegardless();
        window.makeKeyWindow();
    } else {
        window.orderFrontRegardless();
    }
    window.invalidateShadow();

    let _ = tray::refresh(app);
    clog!(
        "pin created (native): {label} ({width}x{height} px, scale {scale:.2}, display {:.0}x{:.0} @ ({:.0},{:.0}))",
        target.w,
        target.h,
        target.x,
        target.y
    );
    Ok(info)
}

pub fn create_fitted_pin(app: &AppHandle, rgba: PixelBuf, width: u32, height: u32, scale: f64) -> Result<PinInfo, String> {
    let monitor = monitor_under_mouse();
    let existing = with_store(app, |s| s.entries.len());
    let (bw, bh) = logical_base_size(width, height, scale, 0);
    let (rect, zoom) = fit_initial_rect(bw, bh, monitor, existing);
    create_pin(app, rgba, width, height, scale, rect, zoom)
}

pub fn pin_clipboard(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        if overlay::is_active(&handle) {
            overlay::cancel(&handle);
        }
        match clipboard::read_image() {
            Ok(img) => {
                if let Err(e) = create_fitted_pin(&handle, img.rgba, img.width, img.height, img.scale) {
                    clog!("pin clipboard failed: {e}");
                    overlay::alert(&handle, "贴图失败", e);
                }
            }
            Err(e) => {
                clog!("pin clipboard: {e}");
                overlay::alert(&handle, "无法贴图", e);
            }
        }
    });
}

fn destroy_native_window(native: NativePin) {
    let iv = native.view.ivars();
    iv.image_view.setImage(None);
    if let Some(area) = iv.tracking_area.borrow_mut().take() {
        native.view.removeTrackingArea(&area);
    }
    native.window.orderOut(None);
    native.window.setContentView(None);
    native.window.close();
}

pub fn close(app: &AppHandle, label: &str) {
    let handle = app.clone();
    let label = label.to_string();
    run_on_main(app, move || {
        clog!("pin closed: {label}");
        let removed = with_store(&handle, |store| {
            let removed = store.entries.remove(&label).is_some();
            if removed && store.entries.is_empty() {
                store.all_hidden = false;
            }
            removed
        });
        PIN_WINDOWS.with(|m| {
            if let Some(native) = m.borrow_mut().remove(&label) {
                destroy_native_window(native);
            }
        });
        if removed {
            let _ = tray::refresh(&handle);
        }
    });
}

pub fn close_all(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        let count = with_store(&handle, |store| {
            store.all_hidden = false;
            let n = store.entries.len();
            store.entries.clear();
            n
        });
        let natives: Vec<NativePin> = PIN_WINDOWS.with(|m| m.borrow_mut().drain().map(|(_, v)| v).collect());
        if count == 0 && natives.is_empty() {
            return;
        }
        clog!("closing all {} pin(s)", count.max(natives.len()));
        for native in natives {
            destroy_native_window(native);
        }
        let _ = tray::refresh(&handle);
    });
}

pub fn toggle_all_visible(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        let Some(hide) = with_store(&handle, |store| {
            if store.entries.is_empty() {
                return None;
            }
            store.all_hidden = !store.all_hidden;
            Some(store.all_hidden)
        }) else {
            return;
        };
        PIN_WINDOWS.with(|m| {
            for native in m.borrow().values() {
                if hide {
                    native.window.orderOut(None);
                } else {
                    native.window.orderFrontRegardless();
                }
            }
        });
        let _ = tray::refresh(&handle);
    });
}

pub fn unlock_all_click_through(app: &AppHandle) {
    let handle = app.clone();
    run_on_main(app, move || {
        let labels: Vec<String> = with_store(&handle, |store| {
            let mut out = Vec::new();
            for entry in store.entries.values_mut() {
                if entry.click_through {
                    entry.click_through = false;
                    out.push(entry.label.clone());
                }
            }
            out
        });
        PIN_WINDOWS.with(|m| {
            let map = m.borrow();
            for label in &labels {
                if let Some(native) = map.get(label) {
                    native.window.setIgnoresMouseEvents(false);
                    native.view.flash_hud("已恢复交互", 1400);
                }
            }
        });
        let _ = tray::refresh(&handle);
    });
}

// ------------------------------------------------------------ interactions

pub fn set_zoom(app: &AppHandle, label: &str, value: f64, relative: bool, anchor_rx: f64, anchor_ry: f64) -> Option<PinInfo> {
    let cur = current_rect(label)?;
    let (info, next_rect) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        if entry.folded {
            if relative {
                return Some((entry.info(), None));
            }
            entry.folded = false;
            entry.unfolded_rect = None;
        }
        let (bw, bh) = entry.base_logical_size();
        let target_zoom = if relative { entry.zoom * value } else { value };
        entry.zoom = clamp_zoom(target_zoom, bw, bh);
        let (nw, nh) = ((bw * entry.zoom).round().max(1.0), (bh * entry.zoom).round().max(1.0));
        let next = zoom_frame_around(cur, nw, nh, (anchor_rx, anchor_ry));
        Some((entry.info(), Some(next)))
    })?;
    if let Some(next_rect) = next_rect {
        apply_frame(label, &next_rect, info.folded);
    }
    Some(info)
}

pub fn resize_to_width(app: &AppHandle, label: &str, target_w: f64) -> Option<PinInfo> {
    if !target_w.is_finite() || target_w <= 0.0 {
        return None;
    }
    let cur = current_rect(label)?;
    let (info, next_rect) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        if entry.folded {
            return Some((entry.info(), None));
        }
        let (bw, bh) = entry.base_logical_size();
        entry.zoom = clamp_zoom(target_w / bw, bw, bh);
        let (nw, nh) = ((bw * entry.zoom).round().max(1.0), (bh * entry.zoom).round().max(1.0));
        Some((entry.info(), Some(Rect::new(cur.x, cur.y, nw, nh))))
    })?;
    if let Some(next_rect) = next_rect {
        apply_frame(label, &next_rect, info.folded);
    }
    Some(info)
}

pub fn set_opacity(app: &AppHandle, label: &str, value: f64, relative: bool) -> Option<PinInfo> {
    let info = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        let next = if relative { entry.opacity + value } else { value };
        entry.opacity = clamp_opacity(next);
        Some(entry.info())
    })?;
    PIN_WINDOWS.with(|m| {
        if let Some(native) = m.borrow().get(label) {
            native.window.setAlphaValue(info.opacity);
        }
    });
    Some(info)
}

pub fn rotate_cw(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let cur = current_rect(label)?;
    let (info, next_rect, pw, ph, rgba) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.rotation = (entry.rotation + 1) % 4;
        let (bw, bh) = entry.base_logical_size();
        entry.zoom = clamp_zoom(entry.zoom, bw, bh);
        let (nw, nh) = entry.display_size();
        let next = zoom_frame_around(cur, nw.round().max(1.0), nh.round().max(1.0), (0.5, 0.5));
        let (pw, ph, rgba) = entry.transformed_rgba();
        Some((entry.info(), next, pw, ph, rgba))
    })?;
    let _ = set_pin_image(label, rgba, pw, ph, next_rect.w, next_rect.h);
    apply_frame(label, &next_rect, info.folded);
    Some(info)
}

pub fn flip_horizontal(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let (info, pw, ph, rgba, dw, dh) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.flipped_h = !entry.flipped_h;
        let (dw, dh) = entry.display_size();
        let (pw, ph, rgba) = entry.transformed_rgba();
        Some((entry.info(), pw, ph, rgba, dw, dh))
    })?;
    let _ = set_pin_image(label, rgba, pw, ph, dw, dh);
    Some(info)
}

pub fn toggle_shadow(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let info = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.shadow = !entry.shadow;
        Some(entry.info())
    })?;
    PIN_WINDOWS.with(|m| {
        if let Some(native) = m.borrow().get(label) {
            native.window.setHasShadow(info.shadow);
            native.window.invalidateShadow();
        }
    });
    Some(info)
}

pub fn toggle_fold(app: &AppHandle, label: &str) -> Option<PinInfo> {
    let cur = current_rect(label)?;
    let (info, next_rect) = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        if entry.folded {
            entry.folded = false;
            let (bw, bh) = entry.base_logical_size();
            let (nw, nh) = ((bw * entry.zoom).round().max(1.0), (bh * entry.zoom).round().max(1.0));
            let next = if let Some(prev) = entry.unfolded_rect.take() {
                Rect::new(cur.x, cur.y, nw.max(prev.w.min(nw)), nh.max(prev.h.min(nh)))
            } else {
                Rect::new(cur.x, cur.y, nw, nh)
            };
            Some((entry.info(), next))
        } else {
            entry.folded = true;
            entry.unfolded_rect = Some(cur);
            let (bw, bh) = entry.base_logical_size();
            let (fw, fh) = folded_size(bw, bh);
            Some((entry.info(), Rect::new(cur.x, cur.y, fw, fh)))
        }
    })?;
    apply_frame(label, &next_rect, info.folded);
    Some(info)
}

pub fn set_click_through(app: &AppHandle, label: &str, enabled: bool) -> Option<PinInfo> {
    let info = with_store(app, |store| {
        let entry = store.entries.get_mut(label)?;
        entry.click_through = enabled;
        Some(entry.info())
    })?;
    PIN_WINDOWS.with(|m| {
        if let Some(native) = m.borrow().get(label) {
            native.window.setIgnoresMouseEvents(enabled);
            if enabled {
                native.view.set_hovered(false);
                native.view.flash_hud("已开启穿透（可在菜单栏恢复）", 1600);
            }
        }
    });
    let _ = tray::refresh(app);
    Some(info)
}

// ------------------------------------------------------------ self-test hook

pub(crate) fn pin_report(app: &AppHandle, label: &str) -> serde_json::Value {
    use serde_json::json;
    PIN_WINDOWS.with(|m| {
        let map = m.borrow();
        let Some(native) = map.get(label) else {
            return json!({ "error": "no pin window" });
        };
        let rect = from_ns_rect(native.window.frame());
        let iv = native.view.ivars();
        let has_image = iv.image_view.image().is_some()
            && unsafe { iv.image_view.superview() }.is_some();
        let bar_buttons = iv.bar_buttons.borrow().len();
        json!({
            "label": label,
            "native": true,
            "rect": { "x": rect.x, "y": rect.y, "w": rect.w, "h": rect.h },
            "visible": native.window.isVisible(),
            "alpha": native.window.alphaValue(),
            "shadow": native.window.hasShadow(),
            "ignoresMouseEvents": native.window.ignoresMouseEvents(),
            "hasImageView": has_image,
            "barButtonCount": bar_buttons,
            "info": info(app, label),
        })
    })
}
