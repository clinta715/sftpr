//! Persistent configuration: saved sites, preferences, and import of the
//! Python client's config (`~/.sftp_client/connections.json`).

use crate::fernet::Fernet;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{env, fs};

#[derive(Clone, Default)]
pub struct Bookmark {
    pub name: String,
    pub path: String,
    pub remote: bool,
}

#[derive(Clone, Default)]
pub struct Site {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub key_path: String,
    pub use_agent: bool,
    pub jump: Option<JumpHost>,
    pub remote_dir: String,
    pub local_dir: String,
    pub connection_type: String,
    pub ssh_commands: String,
    pub follow_symlinks: bool,
    pub bookmarks: Vec<Bookmark>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct JumpHost {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub key_path: String,
    pub use_agent: bool,
}

impl Site {
    pub fn title(&self) -> &str {
        if self.name.is_empty() {
            &self.host
        } else {
            &self.name
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolbarItem {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_true")]
    pub visible: bool,
}

fn default_true() -> bool {
    true
}

pub fn default_toolbar() -> Vec<ToolbarItem> {
    [
        "refresh",
        "upload",
        "download",
        "new_folder",
        "delete",
        "rename",
        "view",
    ]
    .iter()
    .map(|id| ToolbarItem {
        id: id.to_string(),
        visible: true,
    })
    .collect()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default = "default_concurrent")]
    pub max_concurrent: usize,
    #[serde(default)]
    pub show_hidden: bool,
    #[serde(default = "default_true")]
    pub local_pane_visible: bool,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub clear_completed: bool,
    #[serde(default = "default_true")]
    pub clear_completed_downloads: bool,
    #[serde(default = "default_true")]
    pub confirm_exit: bool,
    #[serde(default = "default_true")]
    pub focus_transfers: bool,
    #[serde(default)]
    pub follow_symlinks: bool,
    #[serde(default)]
    pub preview_visible: bool,
    #[serde(default = "default_tree_position")]
    pub tree_position: String,
    #[serde(default)]
    pub local_tree_visible: bool,
    #[serde(default)]
    pub remote_tree_visible: bool,
    #[serde(default = "default_session_restore")]
    pub session_restore: String,
    #[serde(default)]
    pub default_local_directory: String,
    #[serde(default)]
    pub default_remote_directory: String,
    #[serde(default = "default_toolbar")]
    pub toolbar: Vec<ToolbarItem>,
    #[serde(default)]
    pub hidden_menu: Vec<String>,
    #[serde(default)]
    pub sort_column: usize,
    #[serde(default = "default_true")]
    pub sort_ascending: bool,
}

fn default_concurrent() -> usize {
    4
}

fn default_tree_position() -> String {
    "above".into()
}

fn default_session_restore() -> String {
    "ask".into()
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            max_concurrent: default_concurrent(),
            show_hidden: false,
            local_pane_visible: true,
            overwrite: false,
            clear_completed: false,
            clear_completed_downloads: true,
            confirm_exit: true,
            focus_transfers: true,
            follow_symlinks: false,
            preview_visible: false,
            tree_position: default_tree_position(),
            local_tree_visible: false,
            remote_tree_visible: false,
            session_restore: default_session_restore(),
            default_local_directory: String::new(),
            default_remote_directory: String::new(),
            toolbar: default_toolbar(),
            hidden_menu: Vec::new(),
            sort_column: 0,
            sort_ascending: true,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct StoredFile {
    #[serde(default = "version")]
    version: u32,
    #[serde(default)]
    sites: Vec<StoredSite>,
    #[serde(default)]
    prefs: Prefs,
}

fn version() -> u32 {
    1
}

#[derive(Serialize, Deserialize)]
struct StoredSite {
    #[serde(default)]
    name: String,
    #[serde(default)]
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    user: String,
    #[serde(default)]
    password_enc: String,
    #[serde(default)]
    key_path: String,
    #[serde(default)]
    use_agent: bool,
    #[serde(default)]
    jump: Option<JumpHost>,
    #[serde(default)]
    remote_dir: String,
    #[serde(default)]
    local_dir: String,
    #[serde(default)]
    connection_type: String,
    #[serde(default)]
    ssh_commands: String,
    #[serde(default)]
    follow_symlinks: bool,
    #[serde(default)]
    bookmarks: Vec<StoredBookmark>,
}

#[derive(Serialize, Deserialize)]
struct StoredBookmark {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default = "default_true")]
    remote: bool,
}

fn default_port() -> u16 {
    22
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_dir() -> PathBuf {
    if cfg!(windows) {
        env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(home_dir)
            .join("sftpr")
    } else if cfg!(target_os = "macos") {
        home_dir().join("Library/Application Support/sftpr")
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"))
            .join("sftpr")
    }
}

fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

fn key_path() -> PathBuf {
    config_dir().join("fernet.key")
}

/// Paths used by the Python client, for one-time import.
fn python_paths() -> (PathBuf, PathBuf) {
    if cfg!(windows) {
        let dir = env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(home_dir)
            .join("sftp_client");
        (dir.join("connections.json"), dir.join("key.bin"))
    } else {
        (
            home_dir().join(".sftp_client/connections.json"),
            home_dir().join(".sftp_client_key"),
        )
    }
}

fn read_key(path: &Path) -> Result<String> {
    let key =
        fs::read_to_string(path).with_context(|| format!("reading key {}", path.display()))?;
    let key = key.trim().to_string();
    if Fernet::new(&key).is_none() {
        return Err(anyhow!("invalid Fernet key in {}", path.display()));
    }
    Ok(key)
}

fn load_key() -> Result<String> {
    // Only a missing key is replaced. An unreadable or invalid key must not be
    // overwritten: that would silently destroy every saved password.
    if !key_path().exists() {
        let key = Fernet::generate_key();
        write_private(&key_path(), key.as_bytes())?;
        return Ok(key);
    }
    read_key(&key_path())
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_private_with<F>(path: &Path, data: &[u8], replace: F) -> Result<()>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid path {}", path.display()))?;
    let pid = std::process::id();
    let (tmp, mut file) = loop {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{name}.tmp.{pid}.{seq}"));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    };
    let result = (|| -> Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        replace(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    // std::fs::rename uses rename(2) on Unix and MoveFileExW(MOVEFILE_REPLACE_EXISTING)
    // (with a FileRenameInfoEx POSIX-replace fallback) on Windows, so replacement leaves
    // the original file intact if renaming fails.
    write_private_with(path, data, |tmp, dst| fs::rename(tmp, dst))
}

fn decrypt(key: &str, token: &str) -> Option<String> {
    let f = Fernet::new(key)?;
    f.decrypt(token)
        .ok()
        .and_then(|v| String::from_utf8(v).ok())
}

pub fn encrypt(key: &str, plain: &str) -> String {
    Fernet::new(key)
        .map(|f| f.encrypt(plain.as_bytes()))
        .unwrap_or_default()
}

/// Load the Rust client's config, importing the Python client's sites on first run.
pub fn load() -> (Vec<Site>, Prefs, Vec<String>) {
    let mut warnings = Vec::new();
    let path = config_path();
    if !path.exists() {
        match import_python(&mut warnings) {
            Some((sites, prefs)) => {
                if !sites.is_empty() {
                    warnings.push(format!(
                        "Imported {} site(s) from the Python client",
                        sites.len()
                    ));
                }
                return (sites, prefs, warnings);
            }
            None => return (Vec::new(), Prefs::default(), warnings),
        }
    }

    if !key_path().exists() {
        warnings.push(
            "Encryption key file was missing; a new key was created and saved passwords were cleared."
                .into(),
        );
    }
    let key = match load_key() {
        Ok(k) => k,
        Err(e) => {
            warnings.push(format!("Config key unavailable: {e}"));
            return (Vec::new(), Prefs::default(), warnings);
        }
    };
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            warnings.push(format!("Could not read {}: {e}", path.display()));
            return (Vec::new(), Prefs::default(), warnings);
        }
    };
    let stored: StoredFile = match serde_json::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            // Keep the unreadable file instead of letting the next save
            // silently overwrite it with empty defaults.
            let backup = path.with_extension("json.corrupt");
            if !backup.exists() {
                let _ = fs::rename(&path, &backup);
            }
            warnings.push(format!(
                "Config is not valid JSON: {e} (kept a copy at {})",
                backup.display()
            ));
            return (Vec::new(), Prefs::default(), warnings);
        }
    };
    let mut failed = 0usize;
    let sites = stored
        .sites
        .into_iter()
        .map(|s| {
            let password = if s.password_enc.is_empty() {
                String::new()
            } else {
                match decrypt(&key, &s.password_enc) {
                    Some(p) => p,
                    None => {
                        failed += 1;
                        String::new()
                    }
                }
            };
            Site {
                name: s.name,
                host: s.host,
                port: if s.port == 0 { 22 } else { s.port },
                user: s.user,
                password,
                key_path: s.key_path,
                use_agent: s.use_agent,
                jump: s.jump,
                remote_dir: s.remote_dir,
                local_dir: s.local_dir,
                connection_type: s.connection_type,
                ssh_commands: s.ssh_commands,
                follow_symlinks: s.follow_symlinks,
                bookmarks: s
                    .bookmarks
                    .into_iter()
                    .map(|b| Bookmark {
                        name: b.name,
                        path: b.path,
                        remote: b.remote,
                    })
                    .collect(),
            }
        })
        .collect();
    if failed > 0 {
        warnings.push(format!(
            "Could not decrypt {failed} saved password(s); re-enter them in the site editor."
        ));
    }
    (sites, stored.prefs, warnings)
}

pub fn save(sites: &[Site], prefs: &Prefs) -> Result<()> {
    let key = load_key()?;
    let stored = StoredFile {
        version: 1,
        sites: sites
            .iter()
            .map(|s| StoredSite {
                name: s.name.clone(),
                host: s.host.clone(),
                port: s.port,
                user: s.user.clone(),
                password_enc: if s.password.is_empty() {
                    String::new()
                } else {
                    encrypt(&key, &s.password)
                },
                key_path: s.key_path.clone(),
                use_agent: s.use_agent,
                jump: s.jump.clone(),
                remote_dir: s.remote_dir.clone(),
                local_dir: s.local_dir.clone(),
                connection_type: s.connection_type.clone(),
                ssh_commands: s.ssh_commands.clone(),
                follow_symlinks: s.follow_symlinks,
                bookmarks: s
                    .bookmarks
                    .iter()
                    .map(|b| StoredBookmark {
                        name: b.name.clone(),
                        path: b.path.clone(),
                        remote: b.remote,
                    })
                    .collect(),
            })
            .collect(),
        prefs: prefs.clone(),
    };
    let path = config_path();
    write_private(&path, serde_json::to_string_pretty(&stored)?.as_bytes())?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PyBookmark {
    Dict {
        #[serde(default)]
        name: String,
        #[serde(default)]
        path: String,
        #[serde(default)]
        is_remote: Option<bool>,
    },
    Plain(String),
}

fn import_python(warnings: &mut Vec<String>) -> Option<(Vec<Site>, Prefs)> {
    let (data_path, key_file) = python_paths();
    let text = fs::read_to_string(&data_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let key = read_key(&key_file).ok();
    let obj = |k: &str| {
        value
            .get(k)
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default()
    };

    let hostnames = obj("hostnames");
    if hostnames.is_empty() {
        return None;
    }
    let usernames = obj("usernames");
    let passwords = obj("passwords");
    let ports = obj("ports");
    let keys = obj("key");
    let remote_dirs = obj("initial_remote_dir");
    let local_dirs = obj("initial_local_dir");
    let nicknames = obj("nicknames");
    let types = obj("connection_type");
    let commands = obj("ssh_commands");
    let follow = obj("follow_symlinks");
    let bookmarks = obj("bookmarks");
    let get = |m: &serde_json::Map<String, serde_json::Value>, k: &str| {
        m.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let get_bool = |m: &serde_json::Map<String, serde_json::Value>, k: &str| {
        m.get(k).and_then(|v| v.as_bool()).unwrap_or(false)
    };

    let sites = hostnames
        .keys()
        .map(|alias| {
            let password = passwords
                .get(alias)
                .and_then(|v| v.as_str())
                .and_then(|token| {
                    if token.is_empty() {
                        None
                    } else {
                        key.as_deref().and_then(|k| decrypt(k, token))
                    }
                })
                .unwrap_or_default();
            let site_bookmarks = bookmarks
                .get(alias)
                .and_then(|v| serde_json::from_value::<Vec<PyBookmark>>(v.clone()).ok())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|b| match b {
                    PyBookmark::Dict {
                        name,
                        path,
                        is_remote,
                    } => {
                        if path.is_empty() {
                            return None;
                        }
                        Some(Bookmark {
                            name: if name.is_empty() {
                                path.rsplit('/').next().unwrap_or(&path).to_string()
                            } else {
                                name
                            },
                            path,
                            remote: is_remote.unwrap_or(true),
                        })
                    }
                    PyBookmark::Plain(path) => Some(Bookmark {
                        name: path.rsplit('/').next().unwrap_or(&path).to_string(),
                        path,
                        remote: true,
                    }),
                })
                .collect();
            Site {
                name: {
                    let n = get(&nicknames, alias);
                    if n.is_empty() {
                        alias.clone()
                    } else {
                        n
                    }
                },
                host: get(&hostnames, alias),
                port: ports
                    .get(alias)
                    .and_then(|v| v.as_u64())
                    .filter(|p| *p > 0 && *p < 65536)
                    .unwrap_or(22) as u16,
                user: get(&usernames, alias),
                password,
                key_path: get(&keys, alias),
                use_agent: false,
                jump: None,
                remote_dir: get(&remote_dirs, alias),
                local_dir: get(&local_dirs, alias),
                connection_type: {
                    let t = get(&types, alias);
                    if t.is_empty() {
                        "SFTP Browser".into()
                    } else {
                        t
                    }
                },
                ssh_commands: get(&commands, alias),
                follow_symlinks: get_bool(&follow, alias),
                bookmarks: site_bookmarks,
            }
        })
        .collect();
    if key.is_none() && !passwords.is_empty() {
        warnings.push("Python encryption key was unreadable; imported passwords are empty".into());
    }
    Some((sites, Prefs::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_config_is_backed_up() {
        let _guard = crate::test_support::lock();
        let dir = std::env::temp_dir().join(format!("sftpr-corrupt-{}", std::process::id()));
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        fs::create_dir_all(config_dir()).unwrap();
        fs::write(config_path(), b"{ not json").unwrap();

        let (sites, _, warnings) = load();
        assert!(sites.is_empty());
        assert!(warnings.iter().any(|w| w.contains("not valid JSON")));
        assert_eq!(
            fs::read(config_dir().join("config.json.corrupt")).unwrap(),
            b"{ not json"
        );
        assert!(!config_path().exists());

        match old_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_key_is_not_replaced() {
        let _guard = crate::test_support::lock();
        let dir = std::env::temp_dir().join(format!("sftpr-key-{}", std::process::id()));
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        fs::create_dir_all(config_dir()).unwrap();
        fs::write(key_path(), b"not-a-fernet-key").unwrap();
        assert!(load_key().is_err());
        assert_eq!(fs::read(key_path()).unwrap(), b"not-a-fernet-key");
        match old_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn write_private_replaces_atomically_with_0600() {
        let _guard = crate::test_support::lock();
        let dir = std::env::temp_dir().join(format!("sftpr-wp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("secret.json");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // No temp file is left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn write_private_preserves_existing_file_when_replace_fails() {
        let _guard = crate::test_support::lock();
        let dir = std::env::temp_dir().join(format!("sftpr-wp-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("secret.json");
        write_private(&path, b"original").unwrap();

        let err = write_private_with(&path, b"replacement", |_, _| {
            Err(std::io::Error::other("injected rename failure"))
        });
        assert!(err.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_replaces_existing_config_without_leaving_temp_files() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let first = vec![Site {
            name: "first".into(),
            host: "one.example".into(),
            port: 22,
            user: "alice".into(),
            password: "secret".into(),
            ..Default::default()
        }];
        let second = vec![Site {
            name: "second".into(),
            host: "two.example".into(),
            port: 2222,
            user: "bob".into(),
            password: "updated".into(),
            ..Default::default()
        }];
        save(&first, &Prefs::default()).unwrap();
        save(&second, &Prefs::default()).unwrap();

        let (loaded, _, warnings) = load();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "second");
        assert_eq!(loaded[0].host, "two.example");
        assert_eq!(loaded[0].port, 2222);
        assert_eq!(loaded[0].password, "updated");

        let names: Vec<String> = fs::read_dir(config_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.contains(".tmp")),
            "unexpected temp files in config dir: {names:?}"
        );
    }

    #[test]
    fn fernet_roundtrip() {
        let key = Fernet::generate_key();
        let token = encrypt(&key, "hunter2");
        assert_eq!(decrypt(&key, &token).as_deref(), Some("hunter2"));
        assert!(Fernet::new(&key).is_some());
    }

    /// Verifies the Python client's connections.json/key are imported.
    #[test]
    fn imports_python_config() {
        let _guard = crate::test_support::lock();
        let home = std::env::temp_dir().join(format!("sftpr-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join(".sftp_client")).unwrap();
        let key = Fernet::generate_key();
        let token = Fernet::new(&key).unwrap().encrypt(b"hunter2");
        let data = serde_json::json!({
            "hostnames": {"mysite": "example.org"},
            "usernames": {"mysite": "alice"},
            "passwords": {"mysite": token},
            "ports": {"mysite": 2222},
            "key": {"mysite": ""},
            "initial_remote_dir": {"mysite": "/srv"},
            "initial_local_dir": {"mysite": "/tmp"},
            "nicknames": {"mysite": "My Site"},
            "connection_type": {"mysite": "SSH Terminal"},
            "ssh_commands": {"mysite": "cd /tmp"},
            "follow_symlinks": {"mysite": true},
            "bookmarks": {"mysite": [
                {"name": "etc", "path": "/etc", "is_remote": true},
                "/var"
            ]}
        });
        fs::write(home.join(".sftp_client_key"), &key).unwrap();
        fs::write(
            home.join(".sftp_client/connections.json"),
            serde_json::to_string(&data).unwrap(),
        )
        .unwrap();

        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));

        let (sites, _, _) = load();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name, "My Site");
        assert_eq!(sites[0].host, "example.org");
        assert_eq!(sites[0].user, "alice");
        assert_eq!(sites[0].password, "hunter2");
        assert_eq!(sites[0].port, 2222);
        assert_eq!(sites[0].remote_dir, "/srv");
        assert_eq!(sites[0].connection_type, "SSH Terminal");
        assert_eq!(sites[0].ssh_commands, "cd /tmp");
        assert!(sites[0].follow_symlinks);
        assert_eq!(sites[0].bookmarks.len(), 2);
        assert_eq!(sites[0].bookmarks[0].path, "/etc");
        assert_eq!(sites[0].bookmarks[1].path, "/var");

        match old_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        match old_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = fs::remove_dir_all(home);
    }
}
