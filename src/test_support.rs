//! Self-contained SSH/SFTP server used by the integration tests.
//!
//! It serves a temporary directory over SFTP and echoes shell input, so the
//! tests do not need an external sshd, keys in `~/.ssh`, or network access.

use crate::config::Site;
use russh::keys::known_hosts::learn_known_hosts_path;
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, Status, StatusCode, Version,
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

static LOCK: Mutex<()> = Mutex::new(());
static COUNTER: AtomicU64 = AtomicU64::new(1);

/// Serialises tests that mutate process environment (HOME).
pub fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Temporary HOME/XDG_CONFIG_HOME for tests that touch config or history files.
pub struct TempEnv {
    dir: PathBuf,
    old_home: Option<std::ffi::OsString>,
    old_xdg: Option<std::ffi::OsString>,
}

impl TempEnv {
    pub fn new() -> Self {
        let tag = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sftpr-env-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("HOME", dir.join("home"));
        std::env::set_var("XDG_CONFIG_HOME", dir.join("config"));
        Self {
            dir,
            old_home,
            old_xdg,
        }
    }
}

impl Drop for TempEnv {
    fn drop(&mut self) {
        match &self.old_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        match &self.old_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub struct TestServer {
    pub root: PathBuf,
    pub site: Site,
    home: PathBuf,
    old_home: Option<std::ffi::OsString>,
    shutdown: russh::server::RunningServerHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        match &self.old_home {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
        self.shutdown.shutdown("test finished".into());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.root);
        if let Some(base) = self.home.parent() {
            let _ = std::fs::remove_dir_all(base);
        }
    }
}

pub async fn start() -> TestServer {
    let tag = COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("sftpr-test-{}-{tag}", std::process::id()));
    let root = base.join("root");
    let home = base.join("home");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let (info_tx, info_rx) = std::sync::mpsc::channel();
    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
    let thread_root = root.clone();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("host key");
            let public = key.public_key().clone();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind");
            let port = listener.local_addr().unwrap().port();
            let config = Arc::new(russh::server::Config {
                keys: vec![key],
                auth_rejection_time: Duration::from_millis(10),
                auth_rejection_time_initial: Some(Duration::ZERO),
                ..Default::default()
            });
            let mut server = TestSshServer { root: thread_root };
            let running = server.run_on_socket(config, &listener);
            let handle = running.handle();
            info_tx.send((port, public)).unwrap();
            shutdown_tx.send(handle).unwrap();
            let _ = running.await;
        });
    });
    let (port, public) = info_rx.recv().expect("server info");
    let shutdown = shutdown_rx.recv().expect("server handle");

    learn_known_hosts_path("127.0.0.1", port, &public, home.join(".ssh/known_hosts"))
        .expect("known_hosts");
    let old_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &home);

    TestServer {
        root,
        site: Site {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port,
            user: "test".into(),
            password: "test".into(),
            ..Default::default()
        },
        home,
        old_home,
        shutdown,
        thread: Some(thread),
    }
}

struct TestSshServer {
    root: PathBuf,
}

impl russh::server::Server for TestSshServer {
    type Handler = SshSession;

    fn new_client(&mut self, _: Option<SocketAddr>) -> Self::Handler {
        SshSession {
            root: self.root.clone(),
            channels: HashMap::new(),
        }
    }
}

struct SshSession {
    root: PathBuf,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Handler for SshSession {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        if password == "test" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        verified: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let trusted =
            russh::keys::PublicKey::read_openssh_file(self.root.join(".test-authorized-key"));
        Ok(match trusted {
            Ok(key) if key.key_data() == verified.public_key.key_data() => Auth::Accept,
            _ => Auth::reject(),
        })
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _origin: &str,
        _origin_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let allowed_port = std::fs::read_to_string(self.root.join(".test-forward-port"))
            .ok()
            .and_then(|value| value.parse::<u16>().ok());
        let Some(port) =
            allowed_port.filter(|&allowed| u32::from(allowed) == port && host == "127.0.0.1")
        else {
            return Ok(());
        };
        let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        reply.accept().await;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
        });
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = session.close(channel);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let Some(channel) = self.channels.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;
        let handler = FsSession {
            root: self.root.clone(),
            handles: HashMap::new(),
            next_handle: 0,
            fail_read: HashSet::new(),
            fail_write: HashSet::new(),
        };
        russh_sftp::server::run(channel.into_stream(), handler).await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel_id: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.channels.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;
        let mut stream = channel.into_stream();
        tokio::spawn(async move {
            let _ = stream.write_all(b"test shell ready\r\n").await;
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        let _ = stream.write_all(&buf[..n]).await;
                        if String::from_utf8_lossy(&buf[..n]).contains("ECHO_MARK") {
                            let _ = stream.write_all(b"\r\nECHO_MARK_OK\r\n").await;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(())
    }
}

enum FsHandle {
    File(std::fs::File),
    Dir(Vec<(String, std::fs::Metadata)>, usize),
}

struct FsSession {
    root: PathBuf,
    handles: HashMap<String, FsHandle>,
    next_handle: u64,
    /// Handles whose reads/writes fail, for transfer-failure tests.
    fail_read: HashSet<String>,
    fail_write: HashSet<String>,
}

impl FsSession {
    fn local(&self, remote: &str) -> Result<PathBuf, StatusCode> {
        let mut out = self.root.clone();
        for component in Path::new(remote).components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => out.push(name),
                Component::ParentDir => {
                    if !out.pop() || !out.starts_with(&self.root) {
                        return Err(StatusCode::PermissionDenied);
                    }
                }
                Component::Prefix(_) => return Err(StatusCode::NoSuchFile),
            }
        }
        Ok(out)
    }

    fn handle(&mut self, id: u32) -> String {
        self.next_handle += 1;
        let handle = format!("h{}", self.next_handle);
        let _ = id;
        handle
    }

    fn file(&mut self, handle: &str) -> Result<&mut std::fs::File, StatusCode> {
        match self.handles.get_mut(handle) {
            Some(FsHandle::File(file)) => Ok(file),
            _ => Err(StatusCode::Failure),
        }
    }
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".into(),
        language_tag: "en-US".into(),
    }
}

fn map_err(error: std::io::Error) -> StatusCode {
    match error.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        std::io::ErrorKind::AlreadyExists => StatusCode::Failure,
        _ => StatusCode::Failure,
    }
}

fn attrs(meta: &std::fs::Metadata) -> FileAttributes {
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::MetadataExt;
        meta.mode()
    };
    #[cfg(not(unix))]
    let mode = if meta.is_dir() { 0o040755 } else { 0o100644 };
    FileAttributes {
        size: Some(meta.len()),
        permissions: Some(mode),
        mtime: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as u32),
        ..Default::default()
    }
}

/// Normalise an SFTP path, clamping `..` at the root.
fn norm(path: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::RootDir => parts.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            Component::Prefix(_) => {}
        }
    }
    format!("/{}", parts.join("/"))
}

impl russh_sftp::server::Handler for FsSession {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        Ok(Name {
            id,
            files: vec![File::dummy(norm(&path))],
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let meta = std::fs::metadata(self.local(&path)?).map_err(map_err)?;
        Ok(Attrs {
            id,
            attrs: attrs(&meta),
        })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let meta = std::fs::symlink_metadata(self.local(&path)?).map_err(map_err)?;
        Ok(Attrs {
            id,
            attrs: attrs(&meta),
        })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        let meta = self.file(&handle)?.metadata().map_err(map_err)?;
        Ok(Attrs {
            id,
            attrs: attrs(&meta),
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: russh_sftp::protocol::OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let local = self.local(&filename)?;
        let options: std::fs::OpenOptions = pflags.into();
        let file = options.open(local).map_err(map_err)?;
        let handle = self.handle(id);
        if filename.contains("failread") {
            self.fail_read.insert(handle.clone());
        }
        if filename.contains("failwrite") {
            self.fail_write.insert(handle.clone());
        }
        self.handles.insert(handle.clone(), FsHandle::File(file));
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        self.handles.remove(&handle);
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        if self.fail_read.contains(&handle) {
            return Err(StatusCode::Failure);
        }
        let file = self.file(&handle)?;
        file.seek(SeekFrom::Start(offset)).map_err(map_err)?;
        let mut data = vec![0u8; len as usize];
        let n = file.read(&mut data).map_err(map_err)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        data.truncate(n);
        Ok(Data { id, data })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        if self.fail_write.contains(&handle) {
            return Err(StatusCode::Failure);
        }
        let file = self.file(&handle)?;
        file.seek(SeekFrom::Start(offset)).map_err(map_err)?;
        file.write_all(&data).map_err(map_err)?;
        Ok(ok(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        std::fs::create_dir(self.local(&path)?).map_err(map_err)?;
        Ok(ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        std::fs::remove_dir(self.local(&path)?).map_err(map_err)?;
        Ok(ok(id))
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        std::fs::remove_file(self.local(&filename)?).map_err(map_err)?;
        Ok(ok(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, Self::Error> {
        std::fs::rename(self.local(&oldpath)?, self.local(&newpath)?).map_err(map_err)?;
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let local = self.local(&path)?;
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(local).map_err(map_err)? {
            let entry = entry.map_err(map_err)?;
            let meta = entry.metadata().map_err(map_err)?;
            entries.push((entry.file_name().to_string_lossy().into_owned(), meta));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let handle = self.handle(id);
        self.handles
            .insert(handle.clone(), FsHandle::Dir(entries, 0));
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        let Some(FsHandle::Dir(entries, pos)) = self.handles.get_mut(&handle) else {
            return Err(StatusCode::Failure);
        };
        if *pos >= entries.len() {
            return Err(StatusCode::Eof);
        }
        let files = entries[*pos..]
            .iter()
            .map(|(name, meta)| File::new(name.clone(), attrs(meta)))
            .collect();
        *pos = entries.len();
        Ok(Name { id, files })
    }

    async fn setstat(
        &mut self,
        id: u32,
        _path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        Ok(ok(id))
    }
}
