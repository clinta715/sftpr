//! Local filesystem listing for the local pane.

use crate::remote::Entry;
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};

    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(windows)]
pub fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let from: Vec<u16> = from.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain([0]).collect();
    // Both buffers are null-terminated and remain alive for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn rename_no_replace(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

pub fn list_local(
    path: &Path,
    show_hidden: bool,
    follow: bool,
    require_unicode_name: bool,
) -> anyhow::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(path)? {
        let Ok(item) = item else { continue };
        let filename = item.file_name();
        if require_unicode_name && filename.to_str().is_none() {
            continue;
        }
        let name = filename.to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let meta = if follow {
            std::fs::metadata(item.path())
        } else {
            std::fs::symlink_metadata(item.path())
        };
        let Ok(meta) = meta else {
            continue;
        };
        entries.push(Entry {
            name,
            is_dir: meta.is_dir(),
            is_file: meta.is_file(),
            size: meta.len(),
            modified: meta.modified().ok(),
        });
    }
    Ok(entries)
}

/// Order a listing: folders first, then the chosen column (0 name, 1 size, 2 modified).
pub fn sort_entries(entries: &mut [Entry], col: usize, asc: bool) {
    entries.sort_by(|a, b| {
        let dir = b.is_dir.cmp(&a.is_dir);
        let order = match col {
            1 => a.size.cmp(&b.size),
            2 => a.modified.cmp(&b.modified),
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        };
        dir.then(if asc { order } else { order.reverse() })
    });
}

/// The first `limit` bytes of a local file as text, whether it looks binary, and whether there was more.
pub fn read_preview_limited(path: &Path, limit: usize) -> anyhow::Result<(String, bool, bool)> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut buf)?;
    let truncated = buf.len() > limit;
    buf.truncate(limit);
    let invalid_utf8 = match std::str::from_utf8(&buf) {
        Ok(_) => false,
        // A valid UTF-8 codepoint split at the truncation boundary is not binary.
        Err(err) => !(truncated && err.error_len().is_none()),
    };
    let binary = buf.contains(&0) || invalid_utf8;
    Ok((
        String::from_utf8_lossy(&buf).into_owned(),
        binary,
        truncated,
    ))
}

/// List the sub-folders of a local folder, for a directory tree the window does not have.
#[allow(dead_code)]
pub fn list_local_dirs(
    path: &Path,
    show_hidden: bool,
    follow: bool,
) -> anyhow::Result<Vec<String>> {
    let mut dirs = Vec::new();
    for item in std::fs::read_dir(path)? {
        let Ok(item) = item else { continue };
        let name = item.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let meta = if follow {
            std::fs::metadata(item.path())
        } else {
            std::fs::symlink_metadata(item.path())
        };
        if meta.map(|m| m.is_dir()).unwrap_or(false) {
            dirs.push(name);
        }
    }
    dirs.sort_by_key(|d| d.to_lowercase());
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn entry(name: &str, is_dir: bool, size: u64) -> Entry {
        Entry {
            name: name.into(),
            is_dir,
            is_file: !is_dir,
            size,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(size)),
        }
    }

    #[test]
    fn folders_come_first_and_the_column_orders_the_rest() {
        let mut rows = vec![
            entry("b.txt", false, 20),
            entry("dir", true, 0),
            entry("a.txt", false, 10),
        ];
        sort_entries(&mut rows, 0, true);
        let names: Vec<&str> = rows.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["dir", "a.txt", "b.txt"]);

        sort_entries(&mut rows, 1, false);
        let names: Vec<&str> = rows.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["dir", "b.txt", "a.txt"],
            "folders stay first, sizes descend"
        );
    }

    #[test]
    fn a_limited_read_stops_at_the_limit() {
        let path = std::env::temp_dir().join(format!("sftpr-read-{}.txt", std::process::id()));
        std::fs::write(&path, "hello world").unwrap();
        let (text, _binary, truncated) = read_preview_limited(&path, 5).unwrap();
        assert_eq!(text, "hello");
        assert!(truncated, "and says so");
        let (text, _binary, truncated) = read_preview_limited(&path, 64).unwrap();
        assert_eq!(text, "hello world");
        assert!(!truncated);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn preview_detects_non_utf8_binary_without_misclassifying_truncated_utf8() {
        let dir = std::env::temp_dir();
        let bin_path = dir.join(format!("sftpr-bin-{}.dat", std::process::id()));
        std::fs::write(&bin_path, [0xff, 0xfe, 0xfd]).unwrap();
        let (_text, binary, truncated) = read_preview_limited(&bin_path, 64).unwrap();
        assert!(binary, "invalid UTF-8 bytes are flagged as binary");
        assert!(!truncated);
        let _ = std::fs::remove_file(&bin_path);

        let utf8_path = dir.join(format!("sftpr-utf8-{}.txt", std::process::id()));
        std::fs::write(&utf8_path, "aé").unwrap(); // 'a' (1 byte) + 'é' (2 bytes)
        let (_text, binary, truncated) = read_preview_limited(&utf8_path, 2).unwrap();
        assert!(
            !binary,
            "UTF-8 split at the truncation boundary is still text"
        );
        assert!(truncated);
        let _ = std::fs::remove_file(&utf8_path);
    }
}
