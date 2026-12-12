//! Menu bar icon: left click takes a screenshot, right click opens the menu.

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

use crate::overlay::{self, Mode};
use crate::util::lock;
use crate::AppState;

#[cfg(target_os = "macos")]
const TRAY_ICON: &[u8] = include_bytes!("../icons/tray.png");
#[cfg(not(target_os = "macos"))]
const TRAY_ICON: &[u8] = include_bytes!("../icons/32x32.png");

fn tray_image() -> tauri::image::Image<'static> {
    tauri::image::Image::from_bytes(TRAY_ICON).expect("tray icon is a valid PNG")
}

fn menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let hotkeys = lock(&app.state::<AppState>().settings).hotkeys.clone();
    fn acc(s: &str) -> Option<&str> {
        (!s.trim().is_empty()).then_some(s)
    }
    let shot = MenuItem::with_id(app, "shot", "截图", true, acc(&hotkeys.shot))?;
    let ocr = MenuItem::with_id(app, "ocr", "截图提取文字", true, acc(&hotkeys.ocr))?;
    let translate = MenuItem::with_id(app, "translate", "截图翻译", true, acc(&hotkeys.translate))?;
    let pin_clip = MenuItem::with_id(app, "pin-clipboard", "从剪贴板贴图", true, acc(&hotkeys.pin))?;
    let settings = MenuItem::with_id(app, "settings", "设置…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出 Cuting", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;

    let (pin_count, all_hidden, any_passthrough) = crate::pin::summary(app);
    if pin_count > 0 {
        let toggle_label = if all_hidden {
            format!("显示全部贴图 ({pin_count})")
        } else {
            format!("隐藏全部贴图 ({pin_count})")
        };
        let toggle = MenuItem::with_id(app, "pins-toggle-visible", toggle_label, true, None::<&str>)?;
        let close_all = MenuItem::with_id(app, "pins-close-all", format!("关闭全部贴图 ({pin_count})"), true, None::<&str>)?;
        let sep_pins = PredefinedMenuItem::separator(app)?;
        if any_passthrough {
            let unlock = MenuItem::with_id(app, "pins-unlock-passthrough", "取消全部贴图穿透", true, None::<&str>)?;
            return Menu::with_items(
                app,
                &[&shot, &ocr, &translate, &pin_clip, &sep_pins, &toggle, &unlock, &close_all, &sep1, &settings, &sep2, &quit],
            );
        }
        return Menu::with_items(
            app,
            &[&shot, &ocr, &translate, &pin_clip, &sep_pins, &toggle, &close_all, &sep1, &settings, &sep2, &quit],
        );
    }

    Menu::with_items(app, &[&shot, &ocr, &translate, &pin_clip, &sep1, &settings, &sep2, &quit])
}

pub fn create(app: &mut tauri::App) -> tauri::Result<()> {
    let builder = TrayIconBuilder::with_id("main")
        .icon(tray_image())
        .tooltip("Cuting 截图")
        .show_menu_on_left_click(false)
        .menu(&menu(app.handle())?)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "shot" => overlay::start(app, Mode::Shot),
            "ocr" => overlay::start(app, Mode::Ocr),
            "translate" => overlay::start(app, Mode::Translate),
            "pin-clipboard" => crate::pin::pin_clipboard(app),
            "pins-toggle-visible" => crate::pin::toggle_all_visible(app),
            "pins-unlock-passthrough" => crate::pin::unlock_all_click_through(app),
            "pins-close-all" => crate::pin::close_all(app),
            "settings" => overlay::show_settings(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                overlay::start(tray.app_handle(), Mode::Shot);
            }
        });
    #[cfg(target_os = "macos")]
    let builder = builder.icon_as_template(true);
    builder.build(app)?;
    Ok(())
}

/// Rebuild the menu so the accelerator labels follow the settings.
pub fn refresh(app: &AppHandle) -> tauri::Result<()> {
    if let Some(tray) = app.tray_by_id("main") {
        tray.set_menu(Some(menu(app)?))?;
    }
    Ok(())
}
