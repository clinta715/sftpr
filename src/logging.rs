//! Minimal file log, kept next to the config (`logs/sftpr.log`).

use crate::config::config_dir;
use std::fs::OpenOptions;
use std::io::Write;

pub fn write(message: &str) {
    let dir = config_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("sftpr.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{} {message}", chrono::Local::now().to_rfc3339());
    }
}
