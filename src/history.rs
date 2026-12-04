//! Completed-transfer history, newest first, capped at 1000 entries.

use crate::config::{config_dir, write_private};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const MAX_ENTRIES: usize = 1000;

#[derive(Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub timestamp: String,
    pub epoch: f64,
    pub source_path: String,
    pub destination_path: String,
    pub direction: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub username: String,
    pub file_size: u64,
    pub status: String,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
}

fn path() -> std::path::PathBuf {
    config_dir().join("history.json")
}

pub fn load() -> Vec<HistoryEntry> {
    fs::read_to_string(path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// One finished transfer as the history file records it, from the job it ran.
pub fn entry(
    job: &crate::remote::Job,
    status: &str,
    error: Option<String>,
    duration: Option<f64>,
) -> HistoryEntry {
    use crate::remote::Direction;
    let now = chrono::Local::now();
    HistoryEntry {
        timestamp: now.to_rfc3339(),
        epoch: now.timestamp() as f64,
        source_path: match job.direction {
            Direction::Download => job.remote_path.clone(),
            Direction::Upload => job.local_path.to_string_lossy().into_owned(),
        },
        destination_path: match job.direction {
            Direction::Download => job.local_path.to_string_lossy().into_owned(),
            Direction::Upload => job.remote_path.clone(),
        },
        direction: match job.direction {
            Direction::Download => "download".into(),
            Direction::Upload => "upload".into(),
        },
        hostname: job.host.clone(),
        username: job.user.clone(),
        file_size: job.size,
        status: status.into(),
        error_message: error,
        duration,
    }
}

#[cfg(test)]
pub fn log(entry: HistoryEntry) {
    log_many(std::slice::from_ref(&entry));
}

/// Persist a batch of entries (oldest first) with one read and one write.
pub fn log_many(entries: &[HistoryEntry]) {
    if entries.is_empty() {
        return;
    }
    let mut stored = load();
    for entry in entries {
        stored.insert(0, entry.clone());
    }
    stored.truncate(MAX_ENTRIES);
    if let Ok(text) = serde_json::to_string_pretty(&stored) {
        let _ = write_private(&path(), text.as_bytes());
    }
}

pub fn clear() {
    let _ = write_private(&path(), b"[]");
}

pub fn export(output: &Path, format: &str) -> Result<usize> {
    let entries = load();
    let text = match format {
        "json" => serde_json::to_string_pretty(&entries)?,
        "csv" => {
            let mut out =
                String::from("timestamp,direction,source,destination,hostname,size,status,error\n");
            for e in &entries {
                let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{}\n",
                    quote(&e.timestamp),
                    quote(&e.direction),
                    quote(&e.source_path),
                    quote(&e.destination_path),
                    quote(&e.hostname),
                    e.file_size,
                    quote(&e.status),
                    quote(e.error_message.as_deref().unwrap_or("")),
                ));
            }
            out
        }
        _ => {
            let mut out = String::new();
            for e in &entries {
                out.push_str(&format!(
                    "{} | {} | {} -> {} | {}",
                    e.timestamp, e.direction, e.source_path, e.destination_path, e.status
                ));
                if e.file_size > 0 {
                    out.push_str(&format!(" | {} bytes", e.file_size));
                }
                if let Some(err) = &e.error_message {
                    out.push_str(&format!(" | ERROR: {err}"));
                }
                out.push('\n');
            }
            out
        }
    };
    fs::write(output, text).with_context(|| format!("writing {}", output.display()))?;
    Ok(entries.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_many_keeps_newest_first() {
        let _guard = crate::test_support::lock();
        let dir = std::env::temp_dir().join(format!("sftpr-hist-many-{}", std::process::id()));
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        clear();
        let entry = |path: &str| HistoryEntry {
            timestamp: "2026-01-01T00:00:00+00:00".into(),
            epoch: 0.0,
            source_path: path.into(),
            destination_path: "/b".into(),
            direction: "upload".into(),
            hostname: "h".into(),
            username: "u".into(),
            file_size: 1,
            status: "success".into(),
            error_message: None,
            duration: None,
        };
        log_many(&[entry("/first"), entry("/second")]);
        let entries = load();
        assert_eq!(entries[0].source_path, "/second");
        assert_eq!(entries[1].source_path, "/first");
        match old_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_roundtrip() {
        let _guard = crate::test_support::lock();
        let dir = std::env::temp_dir().join(format!("sftpr-hist-{}", std::process::id()));
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        clear();
        log(HistoryEntry {
            timestamp: "2026-01-01T00:00:00+00:00".into(),
            epoch: 0.0,
            source_path: "/a".into(),
            destination_path: "/b".into(),
            direction: "upload".into(),
            hostname: "h".into(),
            username: "u".into(),
            file_size: 12,
            status: "success".into(),
            error_message: None,
            duration: Some(1.0),
        });
        let entries = load();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source_path, "/a");
        let json = dir.join("out.json");
        assert_eq!(export(&json, "json").unwrap(), 1);
        assert!(std::fs::read_to_string(&json).unwrap().contains("\"/b\""));
        let csv = dir.join("out.csv");
        assert_eq!(export(&csv, "csv").unwrap(), 1);
        assert!(std::fs::read_to_string(&csv)
            .unwrap()
            .contains("\"upload\""));
        let txt = dir.join("out.txt");
        assert_eq!(export(&txt, "txt").unwrap(), 1);
        assert!(std::fs::read_to_string(&txt).unwrap().contains("/a -> /b"));
        match old_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
