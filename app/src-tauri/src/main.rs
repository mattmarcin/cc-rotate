#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod login_flow;
mod tray;
mod watcher;

use ccr_core::paths::in_build_folder;
use tauri::{AppHandle, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

const MINIMIZED_ARG: &str = "--minimized";
const META_AUTOSTART_INITIALIZED: &str = "app_autostart_initialized";
/// The executable start at login was last pointed at by `sync_autostart`.
pub(crate) const META_AUTOSTART_PATH: &str = "app_autostart_path";

pub fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app)
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![MINIMIZED_ARG]),
        ))
        .manage(login_flow::Logins::default())
        .invoke_handler(tauri::generate_handler![
            commands::snapshot,
            commands::series,
            commands::costs,
            commands::project_usage,
            commands::swaps,
            commands::events,
            commands::usage_history,
            commands::swap_now,
            commands::check_usage,
            commands::set_paused,
            commands::remove_account,
            commands::rename_account,
            commands::set_order,
            commands::set_weekly_limit,
            commands::set_weekly_cap,
            commands::set_use_expiring,
            commands::set_keep_running,
            commands::doctor,
            commands::other_profiles,
            commands::set_setting,
            commands::app_info,
            commands::autostart_enabled,
            commands::set_autostart,
            commands::desktop_proxy,
            commands::set_desktop_proxy,
            login_flow::open_login_page,
            login_flow::start_login,
            login_flow::submit_login_code,
            login_flow::cancel_login,
        ])
        .setup(|app| {
            tray::create(app.handle())?;
            watcher::start(app.handle().clone());
            sync_autostart(app.handle());
            if !std::env::args().any(|a| a == MINIMIZED_ARG) {
                show_main(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the app in the tray so notifications keep working.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building cc-rotate")
        .run(|app, event| match event {
            RunEvent::Ready => set_dock_icon(),
            RunEvent::Exit => login_flow::stop_all(app),
            _ => {}
        });
}

/// The Dock icon on macOS. The app runs as a plain executable, not an app bundle, so macOS has
/// no bundle icon to show and would show the generic executable's; Tauri sets the icon itself
/// only in development builds. This does what Tauri does there, with the same image.
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::AllocAnyThread;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{MainThreadMarker, NSData};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(include_bytes!("../icons/icon.png"));
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    unsafe { app.setApplicationIconImage(Some(&image)) };
}

#[cfg(not(target_os = "macos"))]
fn set_dock_icon() {}

/// The app is the only source of notifications, so it starts at login unless the user turned
/// that off. The first launch of an installed copy enables it; later launches respect the user's
/// toggle, and while it is on, point it at a copy at a new path, so it follows the copy an
/// install puts in place. Only a new path rewrites it: on Linux and macOS the desktop's own
/// switches leave the entry in place, and writing it again would undo them. A copy run from a
/// Cargo build folder leaves it alone: login would start a build the next build replaces, and an
/// install could not update it.
fn sync_autostart(app: &AppHandle) {
    let Some(exe) = autostart_exe() else {
        return;
    };
    if cfg!(debug_assertions) || in_build_folder(&exe) {
        return;
    }
    let Ok((store, _)) = ccr_core::open(None) else {
        return;
    };
    let launcher = app.autolaunch();
    let path = exe.display().to_string();
    let initialized = store
        .meta(META_AUTOSTART_INITIALIZED)
        .ok()
        .flatten()
        .is_some();
    let registered = store.meta(META_AUTOSTART_PATH).ok().flatten();
    let write = if !initialized {
        true
    } else {
        registered.as_deref() != Some(path.as_str()) && launcher.is_enabled().unwrap_or(false)
    };
    if write && launcher.enable().is_ok() {
        let _ = store.set_meta(META_AUTOSTART_PATH, &path);
    }
    let _ = store.set_meta(META_AUTOSTART_INITIALIZED, "1");
}

/// This executable with links resolved, as the plugin registers it on macOS.
pub(crate) fn autostart_exe() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.canonicalize().unwrap_or(exe))
}
