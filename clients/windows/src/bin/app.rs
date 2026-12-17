//! `freefall-app`: Freefall for Windows with a window, a notification-area
//! icon, confirmations, the companion and push to talk (src/win/app.rs).
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    std::process::exit(freefall_windows::win::app::run());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("freefall-app runs on Windows only");
}
