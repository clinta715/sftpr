#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod config;
mod events;
mod fernet;
mod history;
mod logging;
mod openssh;
mod remote;
mod session;
mod terminal;

#[cfg(test)]
mod test_support;

use eframe::egui;

fn main() -> eframe::Result<()> {
    std::panic::set_hook(Box::new(|info| {
        logging::write(&format!("panic: {info}"));
        eprintln!("{info}");
    }));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 840.0])
            .with_min_inner_size([900.0, 560.0])
            .with_title("sftpr"),
        ..Default::default()
    };
    eframe::run_native(
        "sftpr",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
