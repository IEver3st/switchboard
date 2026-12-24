#![windows_subsystem = "windows"]

//! Switchboard: one binary, two processes.
//!
//! - `switchboard` / `switchboard --background`: tray icon, global hotkey and
//!   the capture engine. Single instance; a second launch opens the window.
//! - `switchboard --ui`: the window, started on demand and exited on close.
//! - `switchboard --media-host`: video decoding for the window, started by
//!   it on demand and exited when the window no longer needs it.
//! - `switchboard --mcp`: a Model Context Protocol server on stdin and
//!   stdout, started and closed by an AI app.

mod auto;
mod diagnostics;
mod ffmpeg_setup;
mod guide;
mod library_index;
mod listen;
mod media_client;
mod media_host;
mod mcp;
mod migrate;
mod packs;
mod pipe;
mod preview_surface;
mod protocol;
mod scene;
mod service;
mod settings;
mod shell;
mod glow;
mod toast;
mod transcribe;
mod tray;
mod ui;
mod update;
mod voice;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::w;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The Electron app's updater runs new versions as `<exe> --updated /S`.
    if args.iter().any(|a| a == "--updated") {
        return migrate::install_from_electron_update();
    }
    if args.first().map(String::as_str) == Some("--uninstall") {
        return migrate::uninstall();
    }
    if args.first().map(String::as_str) == Some("--migrate-from-electron") {
        migrate::migrate_from_electron();
        if migrate::sandboxed() {
            return Ok(());
        }
    }
    if args.iter().any(|a| a == "--ui") {
        start_log("ui");
        return ui::run();
    }
    if args.first().map(String::as_str) == Some("--media-host") {
        start_log("media");
        return media_host::run();
    }
    if args.first().map(String::as_str) == Some(voice::HELPER_ARG) {
        start_log("voice");
        return voice::helper(args.get(1).map_or(voice::DEFAULT_PHRASE, |p| p), args.get(2).map_or("", |d| d));
    }
    if args.first().map(String::as_str) == Some(mcp::ARG) {
        start_log("mcp");
        return mcp::run();
    }
    if args.first().map(String::as_str) == Some("--review-shot") {
        let num = |i: usize, d: f32| args.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
        let out = std::path::PathBuf::from(args.get(1).cloned().unwrap_or_else(|| "review.png".into()));
        let page = args.get(5).cloned().unwrap_or_else(|| "clips".into());
        return ui::review_shot(&out, num(2, 1080.0), num(3, 720.0), num(4, 1.0), &page, num(6, 0.0));
    }
    let background = args.iter().any(|a| a == "--background");
    let after_update = args.iter().any(|a| a == "--after-update");
    let recovery = service::Recovery::from_args(&args);
    let wait_previous = after_update || recovery.is_some();

    let mut _mutex = unsafe { CreateMutexW(None, false, w!("Local\\SwitchboardNative")) }?;
    let mut waited = 0;
    while wait_previous && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS && waited < 100 {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(_mutex);
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
        waited += 1;
        _mutex = unsafe { CreateMutexW(None, false, w!("Local\\SwitchboardNative")) }?;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if !background
            && let Ok(mut conn) = pipe::connect() {
                let _ = pipe::send(&mut conn.writer, &protocol::Request::OpenUi);
            }
        return Ok(());
    }
    start_log("service");
    switchboard_log::log!("Switchboard {} started ({})", env!("CARGO_PKG_VERSION"), protocol::BUILD);
    update::cleanup_previous();
    if recovery.is_none()
        && !update::is_dev_build()
        && let Some((_, staged)) = update::staged()
        && update::install(&staged, !background).is_ok()
    {
        return Ok(());
    }
    tray::run(!background, recovery.unwrap_or_default())
}

fn start_log(role: &str) {
    switchboard_log::init(role);
    switchboard_log::install_crash_handlers();
}
