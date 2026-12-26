//! The desktop app. `--tray` starts it without showing the window.

#![windows_subsystem = "windows"]

fn main() {
    let hidden = std::env::args().any(|argument| argument == "--tray");
    if let Err(e) = dualnet::app::run(hidden) {
        dualnet::system::log(&format!("stopped: {e}"));
    }
}
