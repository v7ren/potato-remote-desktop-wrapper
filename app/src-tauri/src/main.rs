#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod acp;
mod admin;
mod agent;
mod approve;
mod apollo;
mod autostart;
mod clipboard;
mod commands;
mod control;
mod files;
mod guests;
mod input;
mod instance;
mod keys;
mod mcp;
mod moonlight;
mod net;
mod overlay;
mod perms;
mod presence;
mod privacy;
mod quality;
mod screens;
mod store;
mod tray;
mod updater;

use commands::*;
use std::sync::Arc;
use tauri::Manager;

/// The one place the app's Tauri context is generated: on macOS it embeds Info.plist under a fixed symbol name,
/// so a second generate_context! (e.g. for the toolbar) would not link.
pub fn context() -> tauri::Context {
    tauri::generate_context!()
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--overlay") {
        return overlay::run(); // the stream toolbar process
    }
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        return mcp::run(std::env::args().any(|a| a == "--self")); // an MCP server for AI agents on this computer; talks to the running Solinear (--self: only this computer, for Agent mode)
    }
    if std::env::args().nth(1).as_deref() == Some("sign") {
        std::process::exit(updater::sign_cli(&std::env::args().skip(2).collect::<Vec<_>>())); // release signing, no app
    }
    if instance::ask_running_to_show() {
        return; // already running (maybe elevated, in the tray): it shows its window, no second UAC prompt
    }
    // hosting needs admin (see admin.rs); nothing is running yet, so there's nothing to clean up
    let hosting = store::load().get("host").and_then(|v| v.as_bool()).unwrap_or(false);
    if hosting && !admin::is_admin() && admin::relaunch_elevated() {
        return;
    }
    let Some(lock) = instance::claim() else { return };
    // started only now: an elevated relaunch above must not leave a second helper on the same state dir
    let login_server = store::load().get("login_server").and_then(|v| v.as_str()).map(String::from);
    let net: Arc<dyn net::Net> = match net::Helper::start(login_server.as_deref()) {
        Ok(h) => Arc::new(h),
        Err(e) => Arc::new(net::Stub(e)),
    };
    perms::heal_after_update(); // before hosting starts, so macOS asks this build afresh
    let app = App::new(net);
    let exit = app.clone();
    let setup = app.clone();
    let background = std::env::args().any(|a| a == "--background"); // started at login: straight to the tray
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(app)
        .setup(move |a| {
            let _ = setup.handle.set(a.handle().clone());
            let h = a.handle().clone();
            instance::serve(lock, move || tray::show_window(&h));
            setup.publish_control();
            let switches = tray::build(a.handle(), setup.clone(), setup.is_host())?;
            let _ = setup.tray.set(switches);
            if background {
                if let Some(w) = a.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            Ok(())
        })
        .on_window_event(|w, e| {
            // closing the window keeps Solinear running in the tray (hosting, start at login); Quit is in the tray
            if let tauri::WindowEvent::CloseRequested { api, .. } = e {
                if w.label() == "main" {
                    api.prevent_close();
                    let _ = w.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            state, sign_in, switch_account, set_hosting, hosts, wake, host_action, settings, save_settings, advanced, save_advanced, play, set_autostart, session, disconnect,
            update_check, update_install, update_progress, set_ai, set_agent_mode, approve_state, approve_set, approve_enrol, approve_remove, approve_decide, open_link, guests, guest_add, guest_remove, guest_answer, guest_end, choose_inbox, send_files, pick_and_send, allow
        ])
        .build(context())
        .expect("failed to build Solinear")
        .run(move |_, e| {
            if let tauri::RunEvent::Exit = e {
                exit.shutdown();
            }
        });
}
