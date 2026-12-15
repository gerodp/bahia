pub mod config;
pub mod daemon;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[cfg(target_os = "macos")]
use tauri::RunEvent;
use tauri::image::Image;
use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use url::Url;

use crate::config::{DesktopConfig, NavigationAction, classify_navigation, classify_new_window};
use crate::daemon::{desk_answers, ensure_desk_running, open_external_url};

const MAIN_LABEL: &str = "main";
const MENU_SHOW: &str = "bahia.show";
const MENU_RELOAD: &str = "bahia.reload";
const MENU_BACK: &str = "bahia.back";
const MENU_FORWARD: &str = "bahia.forward";
const MENU_ZOOM_IN: &str = "bahia.zoom_in";
const MENU_ZOOM_OUT: &str = "bahia.zoom_out";
const MENU_ZOOM_RESET: &str = "bahia.zoom_reset";
const MENU_OPEN_BROWSER: &str = "bahia.open_browser";
const MENU_QUIT: &str = "bahia.quit";

static POPUP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct AppState {
    config: DesktopConfig,
    zoom: Mutex<f64>,
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn active_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.webview_windows()
        .into_values()
        .find(|w| w.is_focused().unwrap_or(false))
        .or_else(|| app.get_webview_window(MAIN_LABEL))
}

fn adjust_zoom(app: &AppHandle, delta: Option<f64>) {
    let state = app.state::<AppState>();
    let level = {
        let mut guard = state.zoom.lock().expect("zoom lock");
        match delta {
            Some(d) => *guard = (*guard + d).clamp(0.6, 2.0),
            None => *guard = 1.0,
        }
        *guard
    };
    if let Some(win) = active_window(app) {
        let _ = win.set_zoom(level);
    }
}

fn build_app_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    #[cfg(target_os = "macos")]
    let app_sub = SubmenuBuilder::new(app, "Bahia")
        .item(&PredefinedMenuItem::about(app, Some("About Bahia"), None)?)
        .separator()
        .item(&PredefinedMenuItem::hide(app, Some("Hide Bahia"))?)
        .item(&PredefinedMenuItem::hide_others(app, Some("Hide Others"))?)
        .item(&PredefinedMenuItem::show_all(app, Some("Show All"))?)
        .separator()
        .item(&MenuItemBuilder::with_id(MENU_OPEN_BROWSER, "Open in Browser").build(app)?)
        .separator()
        .item(
            &MenuItemBuilder::with_id(MENU_QUIT, "Quit Bahia")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?,
        )
        .build()?;

    #[cfg(not(target_os = "macos"))]
    let app_sub = SubmenuBuilder::new(app, "Bahia")
        .item(&MenuItemBuilder::with_id(MENU_OPEN_BROWSER, "Open in Browser").build(app)?)
        .separator()
        .item(
            &MenuItemBuilder::with_id(MENU_QUIT, "Quit Bahia")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?,
        )
        .build()?;

    let edit_sub = SubmenuBuilder::new(app, "Edit")
        .item(&PredefinedMenuItem::undo(app, None)?)
        .item(&PredefinedMenuItem::redo(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::cut(app, None)?)
        .item(&PredefinedMenuItem::copy(app, None)?)
        .item(&PredefinedMenuItem::paste(app, None)?)
        .item(&PredefinedMenuItem::select_all(app, None)?)
        .build()?;

    let view_sub = SubmenuBuilder::new(app, "View")
        .item(
            &MenuItemBuilder::with_id(MENU_RELOAD, "Reload")
                .accelerator("CmdOrCtrl+R")
                .build(app)?,
        )
        .separator()
        .item(
            &MenuItemBuilder::with_id(MENU_BACK, "Back")
                .accelerator("CmdOrCtrl+[")
                .build(app)?,
        )
        .item(
            &MenuItemBuilder::with_id(MENU_FORWARD, "Forward")
                .accelerator("CmdOrCtrl+]")
                .build(app)?,
        )
        .separator()
        .item(
            &MenuItemBuilder::with_id(MENU_ZOOM_RESET, "Actual Size")
                .accelerator("CmdOrCtrl+0")
                .build(app)?,
        )
        .item(
            &MenuItemBuilder::with_id(MENU_ZOOM_IN, "Zoom In")
                .accelerator("CmdOrCtrl+=")
                .build(app)?,
        )
        .item(
            &MenuItemBuilder::with_id(MENU_ZOOM_OUT, "Zoom Out")
                .accelerator("CmdOrCtrl+-")
                .build(app)?,
        )
        .separator()
        .item(&PredefinedMenuItem::fullscreen(app, Some("Toggle Full Screen"))?)
        .build()?;

    let window_sub = SubmenuBuilder::new(app, "Window")
        .item(&PredefinedMenuItem::minimize(app, None)?)
        .item(&PredefinedMenuItem::maximize(app, Some("Zoom"))?)
        .separator()
        .item(&PredefinedMenuItem::close_window(app, Some("Close Window"))?)
        .build()?;

    MenuBuilder::new(app)
        .items(&[&app_sub, &edit_sub, &view_sub, &window_sub])
        .build()
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let tray_menu = MenuBuilder::new(app)
        .item(&MenuItemBuilder::with_id(MENU_SHOW, "Open Bahia").build(app)?)
        .item(&MenuItemBuilder::with_id(MENU_RELOAD, "Reload").build(app)?)
        .item(&MenuItemBuilder::with_id(MENU_OPEN_BROWSER, "Open in Browser").build(app)?)
        .separator()
        .item(&MenuItemBuilder::with_id(MENU_QUIT, "Quit Window").build(app)?)
        .build()?;

    let icon = Image::from_bytes(include_bytes!("../icons/32x32.png"))?;

    TrayIconBuilder::new()
        .icon(icon)
        .tooltip("Bahia")
        .menu(&tray_menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

fn handle_menu_event(app: &AppHandle, id: &str) {
    match id {
        MENU_SHOW => show_main_window(app),
        MENU_RELOAD => {
            if let Some(win) = active_window(app) {
                let _ = win.eval("window.location.reload()");
            }
        }
        MENU_BACK => {
            if let Some(win) = active_window(app) {
                let _ = win.eval("window.history.back()");
            }
        }
        MENU_FORWARD => {
            if let Some(win) = active_window(app) {
                let _ = win.eval("window.history.forward()");
            }
        }
        MENU_ZOOM_IN => adjust_zoom(app, Some(0.1)),
        MENU_ZOOM_OUT => adjust_zoom(app, Some(-0.1)),
        MENU_ZOOM_RESET => adjust_zoom(app, None),
        MENU_OPEN_BROWSER => {
            let state = app.state::<AppState>();
            open_external_url(&state.config.desk_url());
        }
        MENU_QUIT => app.exit(0),
        _ => {}
    }
}

/// Normalize xterm's font family to Menlo (matching Chrome on macOS) even when attached to a
/// daemon serving pre-restart embedded assets, keeping the exact same DOM renderer and default
/// subpixel font smoothing as Chrome.
#[cfg(target_os = "macos")]
const WEBKIT_TERMINAL_INIT_SCRIPT: &str = r#"
(() => {
  let rawTerminal = window.Terminal;
  const wrap = (Orig) => {
    if (typeof Orig !== "function" || Orig.__bahiaWrapped) return Orig;
    function BahiaTerminal(opts) {
      if (opts && typeof opts.fontFamily === "string" && opts.fontFamily.startsWith("ui-monospace,")) {
        opts = Object.assign({}, opts, {
          fontFamily: "Menlo, ui-monospace, SFMono-Regular, Consolas, monospace",
        });
      }
      return new Orig(opts);
    }
    BahiaTerminal.prototype = Orig.prototype;
    Object.setPrototypeOf(BahiaTerminal, Orig);
    BahiaTerminal.__bahiaWrapped = true;
    return BahiaTerminal;
  };
  try {
    Object.defineProperty(window, "Terminal", {
      configurable: true,
      get() { return rawTerminal; },
      set(val) { rawTerminal = wrap(val); },
    });
  } catch (_) {}
})();
"#;

fn spawn_managed_window(
    app: &AppHandle,
    label: &str,
    title: &str,
    url: WebviewUrl,
    port: u16,
    width: f64,
    height: f64,
) -> tauri::Result<WebviewWindow> {
    let nav_port = port;
    let popup_app = app.clone();
    let popup_port = port;

    let builder = WebviewWindowBuilder::new(app, label, url)
        .title(title)
        .inner_size(width, height)
        .min_inner_size(760.0, 520.0)
        .center()
        .resizable(true);
    #[cfg(target_os = "macos")]
    let builder = builder.initialization_script(WEBKIT_TERMINAL_INIT_SCRIPT);
    let builder = builder
        .on_navigation(move |target| match classify_navigation(target, nav_port) {
            NavigationAction::AllowInWebview => true,
            NavigationAction::OpenInSystemBrowser(ext) => {
                open_external_url(&ext);
                false
            }
            NavigationAction::OpenSecondaryWindow(_) | NavigationAction::Block => false,
        })
        .on_new_window(
            move |target, _features| match classify_new_window(&target, popup_port) {
                NavigationAction::OpenSecondaryWindow(same_origin) => {
                    let next = POPUP_COUNTER.fetch_add(1, Ordering::Relaxed);
                    let win_label = format!("desk-popup-{next}");
                    let app_clone = popup_app.clone();
                    let target_url = same_origin.clone();
                    let _ = popup_app.run_on_main_thread(move || {
                        let _ = spawn_managed_window(
                            &app_clone,
                            &win_label,
                            "bahia",
                            WebviewUrl::External(target_url),
                            popup_port,
                            1160.0,
                            820.0,
                        );
                    });
                    NewWindowResponse::Deny
                }
                NavigationAction::OpenInSystemBrowser(ext) => {
                    open_external_url(&ext);
                    NewWindowResponse::Deny
                }
                NavigationAction::AllowInWebview => NewWindowResponse::Allow,
                NavigationAction::Block => NewWindowResponse::Deny,
            },
        );

    builder.build()
}

fn escape_js_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn show_splash_error(window: &WebviewWindow, message: &str) {
    let msg = escape_js_string(message);
    let script = format!(
        "(() => {{\
           const s = document.getElementById('spinner'); if (s) s.classList.add('hidden');\
           const h = document.getElementById('heading'); if (h) h.textContent = 'Could not start bahia';\
           const p = document.getElementById('status'); if (p) p.textContent = 'Fix the issue below and reopen Bahia.';\
           const e = document.getElementById('error'); if (e) {{ e.textContent = {msg}; e.classList.remove('hidden'); }}\
         }})();"
    );
    let _ = window.eval(&script);
}

fn navigate_window(window: &WebviewWindow, url: &Url) {
    let _ = window.navigate(url.clone());
}

pub fn run() {
    let cfg = DesktopConfig::from_process();
    let shared_cfg = Arc::new(cfg.clone());

    let app = tauri::Builder::default()
        .manage(AppState {
            config: cfg.clone(),
            zoom: Mutex::new(1.0),
        })
        .on_menu_event(|app, event| {
            handle_menu_event(app, event.id().as_ref());
        })
        .setup(move |app| {
            let handle = app.handle();
            let menu = build_app_menu(handle)?;
            app.set_menu(menu)?;
            setup_tray(handle)?;

            let port = shared_cfg.port;
            let desk_url = shared_cfg.desk_url();
            let already_up = desk_answers(port, Duration::from_millis(400));
            let initial_url = if already_up {
                WebviewUrl::External(desk_url.clone())
            } else {
                WebviewUrl::App("index.html".into())
            };

            let main_window = spawn_managed_window(handle, MAIN_LABEL, "bahia", initial_url, port, 1440.0, 900.0)?;

            // On macOS, clicking the red close button hides the window so running sessions stay intact.
            let win_for_close = main_window.clone();
            main_window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    #[cfg(target_os = "macos")]
                    {
                        api.prevent_close();
                        let _ = win_for_close.hide();
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = (&api, &win_for_close);
                    }
                }
            });

            if !already_up {
                let bg_cfg = (*shared_cfg).clone();
                let bg_win = main_window.clone();
                thread::spawn(move || match ensure_desk_running(&bg_cfg, Duration::from_secs(30)) {
                    Ok(()) => navigate_window(&bg_win, &desk_url),
                    Err(err) => show_splash_error(&bg_win, &err),
                });
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Bahia desktop app");

    app.run(|app_handle, event| {
        #[cfg(target_os = "macos")]
        if let RunEvent::Reopen { .. } = event {
            show_main_window(app_handle);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app_handle, event);
    });
}
