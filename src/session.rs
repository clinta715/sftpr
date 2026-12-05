//! Persisted transfer queue and open-session list.

use crate::config::{config_dir, write_private};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Clone, Serialize, Deserialize)]
pub struct PendingJob {
    pub site_name: String,
    pub direction: String,
    pub remote_path: String,
    pub local_path: String,
    pub size: u64,
    pub overwrite: bool,
    #[serde(default)]
    pub batch_id: Option<u64>,
    #[serde(default)]
    pub resume_id: Option<[u8; 16]>,
}

fn queue_path() -> std::path::PathBuf {
    config_dir().join("queue.json")
}

pub fn save_queue(jobs: &[PendingJob]) -> Result<()> {
    if jobs.is_empty() {
        return match fs::remove_file(queue_path()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        };
    }
    write_private(
        &queue_path(),
        serde_json::to_string_pretty(jobs)?.as_bytes(),
    )
}

pub fn load_queue() -> Vec<PendingJob> {
    fs::read_to_string(queue_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedSession {
    #[serde(default)]
    pub site_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub remote_dir: String,
    #[serde(default)]
    pub local_dir: String,
}

fn sessions_path() -> std::path::PathBuf {
    config_dir().join("sessions.json")
}

pub fn save_sessions(sessions: &[SavedSession]) -> Result<()> {
    if sessions.is_empty() {
        let _ = fs::remove_file(sessions_path());
        return Ok(());
    }
    write_private(
        &sessions_path(),
        serde_json::to_string_pretty(sessions)?.as_bytes(),
    )
}

pub fn load_sessions() -> Vec<SavedSession> {
    fs::read_to_string(sessions_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn clear_sessions() {
    let _ = fs::remove_file(sessions_path());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_and_session_roundtrip() {
        let _guard = crate::test_support::lock();
        let dir = std::env::temp_dir().join(format!("sftpr-sess-{}", std::process::id()));
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        save_queue(&[PendingJob {
            site_name: "s".into(),
            direction: "download".into(),
            remote_path: "/r".into(),
            local_path: "/l".into(),
            size: 1,
            overwrite: false,
            batch_id: Some(5),
            resume_id: Some([7; 16]),
        }])
        .unwrap();
        let jobs = load_queue();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].remote_path, "/r");
        assert_eq!(jobs[0].batch_id, Some(5));
        assert_eq!(jobs[0].resume_id, Some([7; 16]));
        save_sessions(&[SavedSession {
            site_name: "s".into(),
            title: "t".into(),
            remote_dir: "/r".into(),
            local_dir: "/l".into(),
        }])
        .unwrap();
        assert_eq!(load_sessions()[0].title, "t");
        clear_sessions();
        assert!(load_sessions().is_empty());
        save_queue(&[]).unwrap();
        assert!(load_queue().is_empty());
        match old_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
