#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod events;
mod fernet;
mod history;
mod local;
mod logging;
mod openssh;
mod remote;
mod session;
mod terminal;
mod ui;

#[cfg(test)]
mod test_support;

fn main() {
    std::panic::set_hook(Box::new(|info| {
        logging::write(&format!("panic: {info}"));
        eprintln!("{info}");
    }));

    if let Err(err) = ui::rune_window::run() {
        eprintln!("sftpr: {err}");
        std::process::exit(1);
    }
}
