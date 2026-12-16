#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod autostart;
mod capture;
mod cli;
mod core;
mod event;
mod gemini;
mod hotkey;
mod hud;
mod install;
mod key;
mod logger;
mod outcome;
mod paste;
mod persist;
mod settings;
mod sound;
mod store;
mod win;

use event::Event;
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::Duration;
use win::overlay::{self, Tone};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::{PCWSTR, w};

/// The app's name: data folders, install folder, credential and Run entry.
pub const NAME: &str = env!("CARGO_PKG_NAME");
/// Held for the life of the process: one instance per session.
pub const INSTANCE_MUTEX: PCWSTR = w!("Local\\dictap-7c1e0d2a");

/// Roaming: settings and history.
fn data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from);
    base.join(NAME)
}

/// Local: log and audio.
fn local_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from);
    base.join(NAME)
}

fn main() {
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if cli::wants_cli(&args) {
            std::process::exit(cli::run(&args[1..]));
        }
        if cli::wants_top_help(&args) {
            cli::print_top_help();
            return;
        }
    }
    if install::handle_args() {
        return;
    }
    // SAFETY: process-wide setting made before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // Before taking the mutex: installing starts the installed copy, which needs it.
    if install::offer() {
        return;
    }
    // SAFETY: named mutex kept for the life of the process; the handle is intentionally leaked.
    let mutex = unsafe { CreateMutexW(None, false, INSTANCE_MUTEX) };
    // SAFETY: plain query, made immediately after the create call and before anything that
    // could overwrite the thread's last error.
    let last_error = unsafe { GetLastError() };
    if mutex.is_err() {
        // Not the same as "another copy is running": we can't tell, so don't start a second.
        overlay::show("Couldn't start", Tone::Error, Some(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_secs(5));
        return;
    }
    if last_error == ERROR_ALREADY_EXISTS {
        win::ipc::signal_existing(win::app::Page::from_args());
        return;
    }

    let dir = data_dir();
    let local = local_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::create_dir_all(&local);
    logger::init(&local.join(format!("{NAME}.log")));
    log::info!("{NAME} {} starting", env!("CARGO_PKG_VERSION"));
    std::panic::set_hook(Box::new(|info| {
        log::error!("panic: {info}");
        log::logger().flush();
    }));

    let db = dir.join(format!("{NAME}.db"));
    let store = match store::Store::open(&db) {
        Ok(s) => s,
        Err(e) => {
            log::error!("history database: {e}");
            overlay::show(
                "Couldn't open history database",
                Tone::Error,
                Some(Duration::from_secs(5)),
            );
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
    };

    let (tx, rx) = channel::<Event>();
    let paths = core::Paths {
        settings: dir.join("settings.json"),
        spool: local.join("spool"),
        failed: local.join("failed"),
    };
    let settings_path = paths.settings.clone();
    // Core first, so the hook uses the saved chord from the start.
    let core = core::Core::new(paths, store, tx.clone());
    let (dirs, retry) = core.history_audio();
    win::app::init(settings_path, db, dirs, retry);
    let ipc = {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("ipc".into())
            .spawn(move || {
                if let Err(e) = win::ipc::run(tx.clone()) {
                    log::error!("ipc thread: {e}");
                }
                let _ = tx.send(Event::Quit);
            })
            .expect("spawn ipc thread")
    };
    drop(tx);
    core.run(rx);
    win::ipc::quit();
    let _ = ipc.join();
    log::info!("{NAME} exiting");
    log::logger().flush();
}
