//! SSH/SFTP backend. All network work runs on a Tokio runtime and reports to
//! the UI through an `Event` channel.

mod transfer;
pub use transfer::{
    discard_partial, new_resume_id, spawn_transfer, FileDetails, TransferConflict, TransferFailure,
};

#[cfg(test)]
pub use transfer::stage_download_for_test;

use crate::config::{home_dir, write_private, Site};
use crate::events::Event;
use crate::logging;

/// Authentication specifically failed (as opposed to network/host-key errors).
#[derive(Debug)]
pub struct AuthFailure(pub String);

impl std::fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuthFailure {}
use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, AuthResult, Handle};
use russh::keys::agent::{
    client::{AgentClient, AgentStream},
    AgentIdentity,
};
use russh::keys::PublicKeyOrCertificate;
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey};
use russh_sftp::client::{fs::Metadata, SftpSession};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
#[cfg(test)]
use std::time::Instant;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle as RtHandle;
use tokio::sync::oneshot;

/// Safety net for pathological trees; symlink cycles are caught separately.
const MAX_TRANSFER_DEPTH: usize = 256;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    /// A regular file, as opposed to a symlink or another kind of node. Listings set it, and
    /// every row is drawn as a folder or a file until one tells the two apart.
    #[allow(dead_code)]
    pub is_file: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
}

#[derive(Clone)]
pub struct Job {
    pub conn: u64,
    pub direction: Direction,
    pub remote_path: String,
    pub local_path: PathBuf,
    pub size: u64,
    pub overwrite: bool,
    pub site_name: String,
    pub host: String,
    pub user: String,
    pub batch_id: u64,
    /// What a batch was queued as. The queue panel lists single files and never the batch.
    #[allow(dead_code)]
    pub batch_label: String,
    pub resume_id: Option<[u8; 16]>,
    pub remote: Arc<Remote>,
}

impl Job {
    pub fn display_name(&self) -> String {
        match self.direction {
            Direction::Download => base_name(&self.remote_path),
            Direction::Upload => self
                .local_path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }
}

pub enum Op {
    Mkdir(String),
    Rename(String, String),
    Delete(Vec<String>),
    Write(String, Vec<u8>),
}

pub struct Remote {
    pub sftp: Arc<SftpSession>,
    session: SshConnection,
    port: u16,
    jump: Option<(String, u16, String)>,
}

impl Remote {
    pub fn same_route(&self, other: &Self) -> bool {
        self.port == other.port && self.jump == other.jump
    }
}

#[cfg(test)]
impl Remote {
    pub async fn disconnect_for_test(&self) {
        self.session
            .disconnect(russh::Disconnect::ByApplication, "test interruption", "")
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.session.is_closed() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(self.session.is_closed());
    }
}

pub struct HostHandler {
    tx: Sender<Event>,
    conn: u64,
    host: String,
    port: u16,
    /// True while a host-key prompt is waiting on the user; the connection
    /// timeout must not count that time.
    prompting: Arc<AtomicBool>,
}

impl client::Handler for HostHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let pubkey: PublicKey = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(cert) => {
                PublicKey::new(cert.public_key().clone(), "")
            }
        };
        let fingerprint = pubkey.fingerprint(HashAlg::Sha256).to_string();

        match keys::check_known_hosts(&self.host, self.port, &pubkey) {
            Ok(true) => Ok(true),
            known => {
                let changed = matches!(known, Err(keys::Error::KeyChanged { .. }));
                let (reply, answer) = oneshot::channel();
                self.prompting.store(true, Ordering::SeqCst);
                if self
                    .tx
                    .send(Event::HostKeyPrompt {
                        conn: self.conn,
                        host: self.host.clone(),
                        port: self.port,
                        fingerprint,
                        changed,
                        reply,
                    })
                    .is_err()
                {
                    self.prompting.store(false, Ordering::SeqCst);
                    return Ok(false);
                }
                let answer = answer.await;
                self.prompting.store(false, Ordering::SeqCst);
                match answer {
                    Ok(true) => {
                        if changed {
                            forget_host(&self.host, self.port);
                        }
                        Ok(learn_host_key(&self.host, self.port, &pubkey).is_ok())
                    }
                    _ => Ok(false),
                }
            }
        }
    }
}

fn known_hosts_path() -> PathBuf {
    home_dir().join(".ssh/known_hosts")
}

fn learn_host_key(host: &str, port: u16, key: &PublicKey) -> Result<()> {
    let dir = home_dir().join(".ssh");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    keys::known_hosts::learn_known_hosts(host, port, key).map_err(|e| anyhow!("{e}"))
}

/// Drop any known_hosts line for this host so a deliberately accepted,
/// changed key can be recorded. Only called after the user confirms.
fn forget_host(host: &str, port: u16) {
    let path = known_hosts_path();
    let needle = if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            let first = line.split_whitespace().next().unwrap_or("");
            !first.split(',').any(|h| h == needle)
        })
        .collect();
    let _ = write_private(&path, format!("{}\n", kept.join("\n")).as_bytes());
}

pub fn spawn_connect(rt: &RtHandle, tx: Sender<Event>, conn: u64, site: Site) {
    let tx = tx.clone();
    rt.spawn(async move {
        let prompting = Arc::new(AtomicBool::new(false));
        let attempt = connect(&tx, conn, &site, prompting.clone());
        let result = await_with_prompt_pause(attempt, Duration::from_secs(45), &prompting).await;
        match result {
            Some(Ok((remote, home))) => {
                let _ = tx.send(Event::Connected { conn, remote, home });
            }
            Some(Err(e)) => {
                if e.downcast_ref::<AuthFailure>().is_some() {
                    let _ = tx.send(Event::AuthRequired {
                        conn,
                        host: site.host.clone(),
                        user: site.user.clone(),
                    });
                } else {
                    let _ = tx.send(Event::ConnectFailed {
                        conn,
                        err: format!("{e:#}"),
                    });
                }
            }
            None => {
                let _ = tx.send(Event::ConnectFailed {
                    conn,
                    err: "Connection timed out after 45 seconds".into(),
                });
            }
        }
    });
}

/// Run `fut` with a deadline that restarts whenever a host-key prompt is
/// waiting on the user, so prompt time never counts against the timeout.
async fn await_with_prompt_pause<T>(
    fut: impl std::future::Future<Output = T>,
    budget: Duration,
    prompting: &AtomicBool,
) -> Option<T> {
    let mut fut = Box::pin(fut);
    loop {
        let timer = tokio::time::sleep(budget);
        tokio::pin!(timer);
        tokio::select! {
            result = &mut fut => return Some(result),
            _ = &mut timer => {
                if !prompting.load(Ordering::SeqCst) {
                    return None;
                }
            }
        }
    }
}

pub struct SshConnection {
    session: Handle<HostHandler>,
    _jump: Option<Handle<HostHandler>>,
}

impl std::ops::Deref for SshConnection {
    type Target = Handle<HostHandler>;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

/// Connect and authenticate. Used by both the SFTP client and terminals.
pub async fn open_session(
    tx: &Sender<Event>,
    id: u64,
    site: &Site,
    prompting: Arc<AtomicBool>,
) -> Result<SshConnection> {
    let jump = if let Some(jump) = &site.jump {
        let proxy = Site {
            host: jump.host.clone(),
            port: jump.port,
            user: jump.user.clone(),
            key_path: jump.key_path.clone(),
            use_agent: jump.use_agent,
            ..Site::default()
        };
        Some(
            connect_endpoint(tx, id, &proxy, prompting.clone(), None)
                .await
                .map_err(|err| {
                    anyhow!("Jump host {}:{} failed: {err:#}", proxy.host, proxy.port)
                })?,
        )
    } else {
        None
    };
    let session = connect_endpoint(tx, id, site, prompting, jump.as_ref()).await?;
    Ok(SshConnection {
        session,
        _jump: jump,
    })
}

async fn connect_endpoint(
    tx: &Sender<Event>,
    id: u64,
    site: &Site,
    prompting: Arc<AtomicBool>,
    jump: Option<&Handle<HostHandler>>,
) -> Result<Handle<HostHandler>> {
    if site.host.trim().is_empty() {
        bail!("No hostname configured");
    }
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        inactivity_timeout: Some(Duration::from_secs(3600)),
        ..Default::default()
    });
    let handler = HostHandler {
        tx: tx.clone(),
        conn: id,
        host: site.host.clone(),
        port: site.port,
        prompting,
    };
    let mut session = match jump {
        Some(jump) => {
            let channel = jump
                .channel_open_direct_tcpip(&site.host, site.port.into(), "127.0.0.1", 0)
                .await
                .with_context(|| {
                    format!("Opening jump-host channel to {}:{}", site.host, site.port)
                })?;
            client::connect_stream(config, channel.into_stream(), handler).await
        }
        None => client::connect(config, (site.host.as_str(), site.port), handler).await,
    }
    .with_context(|| format!("SSH connection to {}:{} failed", site.host, site.port))?;

    let mut authenticated = false;
    if !site.key_path.trim().is_empty() {
        let key_path = site.key_path.trim();
        let key_path = match key_path.strip_prefix("~/") {
            Some(rest) => home_dir().join(rest),
            None => std::path::PathBuf::from(key_path),
        };
        match keys::load_secret_key(&key_path, None) {
            Ok(key) => {
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), Some(HashAlg::Sha256));
                authenticated = matches!(
                    session.authenticate_publickey(&site.user, key).await?,
                    AuthResult::Success
                );
            }
            Err(e) => {
                // A missing/encrypted key must not prevent password fallback.
                logging::write(&format!(
                    "key load failed for {}: {e}; trying password",
                    site.key_path
                ));
            }
        }
    }
    if !authenticated && site.use_agent {
        authenticated = authenticate_agent(&mut session, &site.user)
            .await
            .unwrap_or_else(|err| {
                logging::write(&format!(
                    "SSH agent authentication failed for {}: {err:#}",
                    site.host
                ));
                false
            });
    }
    if !authenticated && !site.password.is_empty() {
        authenticated = matches!(
            session
                .authenticate_password(&site.user, &site.password)
                .await?,
            AuthResult::Success
        );
    }
    if !authenticated && !site.password.is_empty() {
        // Servers that expose PAM logins often only offer keyboard-interactive.
        let mut response = session
            .authenticate_keyboard_interactive_start(&site.user, None)
            .await?;
        loop {
            match response {
                client::KeyboardInteractiveAuthResponse::Success => {
                    authenticated = true;
                    break;
                }
                client::KeyboardInteractiveAuthResponse::Failure { .. } => break,
                client::KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                    response = session
                        .authenticate_keyboard_interactive_respond(
                            prompts.iter().map(|_| site.password.clone()).collect(),
                        )
                        .await?;
                }
            }
        }
    }
    if !authenticated {
        return Err(anyhow::Error::new(AuthFailure(
            "Authentication failed (check the configured key, agent or password)".into(),
        )));
    }
    Ok(session)
}

type LocalAgent = AgentClient<Box<dyn AgentStream + Send + Unpin>>;

#[cfg(unix)]
async fn local_agent() -> Result<LocalAgent> {
    Ok(AgentClient::connect_env().await?.dynamic())
}

#[cfg(windows)]
async fn local_agent() -> Result<LocalAgent> {
    if let Some(path) = std::env::var_os("SSH_AUTH_SOCK") {
        return Ok(AgentClient::connect_named_pipe(path).await?.dynamic());
    }
    match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
        Ok(agent) => Ok(agent.dynamic()),
        Err(_) => Ok(AgentClient::connect_pageant().await?.dynamic()),
    }
}

async fn authenticate_agent(session: &mut Handle<HostHandler>, user: &str) -> Result<bool> {
    let (mut agent, identities) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut agent = local_agent().await?;
        if let Some(binding) = session.agent_session_binding() {
            // Older agents can reject this extension and still sign unrestricted keys.
            let _ = agent.bind_session(binding, false).await;
        }
        let identities = agent.request_identities().await?;
        Ok::<_, anyhow::Error>((agent, identities))
    })
    .await??;
    let rsa = session.best_supported_rsa_hash().await?.flatten();
    for identity in identities {
        let result = match identity {
            AgentIdentity::PublicKey { key, .. } => {
                session
                    .authenticate_publickey_with(user, key, rsa, &mut agent)
                    .await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                session
                    .authenticate_certificate_with(user, certificate, rsa, &mut agent)
                    .await
            }
        };
        if matches!(result, Ok(AuthResult::Success)) {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn connect(
    tx: &Sender<Event>,
    conn: u64,
    site: &Site,
    prompting: Arc<AtomicBool>,
) -> Result<(Arc<Remote>, String)> {
    let session = open_session(tx, conn, site, prompting).await?;
    let channel = session
        .channel_open_session()
        .await
        .context("opening SSH channel")?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .context("starting SFTP subsystem")?;
    let sftp = SftpSession::new_with_config(
        channel.into_stream(),
        russh_sftp::client::Config {
            // Slow links can easily exceed the 10 second default for a 64 KiB
            // chunk. Cap pipelining too: a handful of transfers sharing one
            // session should not flood a small SFTP server.
            request_timeout_secs: 60,
            max_concurrent_reads: 8,
            max_concurrent_writes: 8,
            ..Default::default()
        },
    )
    .await
    .map_err(|e| anyhow!("SFTP handshake failed: {e}"))?;
    let home = sftp
        .canonicalize(".")
        .await
        .unwrap_or_else(|_| "/".to_string());

    Ok((
        Arc::new(Remote {
            sftp: Arc::new(sftp),
            session,
            port: site.port,
            jump: site
                .jump
                .as_ref()
                .map(|jump| (jump.host.clone(), jump.port, jump.user.clone())),
        }),
        home,
    ))
}

pub fn spawn_list(
    rt: &RtHandle,
    tx: Sender<Event>,
    conn: u64,
    request: u64,
    remote: Arc<Remote>,
    path: String,
    follow_symlinks: bool,
) {
    rt.spawn(async move {
        let result = list_remote(&remote.sftp, &path, follow_symlinks).await;
        let _ = tx.send(Event::Listed {
            conn,
            request,
            path,
            result: result.map_err(|e| e.to_string()),
        });
    });
}

pub async fn list_remote(
    sftp: &SftpSession,
    path: &str,
    follow_symlinks: bool,
) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in sftp
        .read_dir(path)
        .await
        .map_err(|e| anyhow!("listing {path}: {e}"))?
    {
        let mut meta = entry.metadata();
        if follow_symlinks && meta.is_symlink() {
            if let Ok(m) = sftp.metadata(entry.path()).await {
                meta = m;
            }
        }
        entries.push(Entry {
            name: entry.file_name(),
            is_dir: meta.is_dir(),
            is_file: meta.file_type().is_file(),
            size: meta.len(),
            modified: meta.modified().ok(),
        });
    }
    sort_entries(&mut entries);
    Ok(entries)
}

pub fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

/// List the sub-folders of a remote folder one level down, for a directory tree.
/// The Rune window has no tree, so nothing starts this yet.
#[allow(dead_code)]
pub fn spawn_tree_list(
    rt: &RtHandle,
    tx: Sender<Event>,
    conn: u64,
    remote: Arc<Remote>,
    path: String,
) {
    rt.spawn(async move {
        let result = async {
            let mut dirs = Vec::new();
            for entry in remote
                .sftp
                .read_dir(&path)
                .await
                .map_err(|e| anyhow!("{e}"))?
            {
                let mut meta = entry.metadata();
                if meta.is_symlink() {
                    if let Ok(m) = remote.sftp.metadata(entry.path()).await {
                        meta = m;
                    }
                }
                if meta.is_dir() {
                    dirs.push(entry.file_name());
                }
            }
            dirs.sort_by_key(|d| d.to_lowercase());
            Ok::<_, anyhow::Error>(dirs)
        }
        .await;
        let _ = tx.send(Event::TreeListed {
            conn,
            path,
            result: result.map_err(|e| format!("{e:#}")),
        });
    });
}

pub fn spawn_preview_text(
    rt: &RtHandle,
    tx: Sender<Event>,
    conn: u64,
    editor_request: Option<u64>,
    remote: Arc<Remote>,
    path: String,
    max_bytes: usize,
) {
    rt.spawn(async move {
        let mut file = match remote.sftp.open(&path).await {
            Ok(f) => f,
            Err(e) => {
                let _ = tx.send(Event::RemoteText {
                    conn,
                    editor_request,
                    path,
                    text: String::new(),
                    truncated: false,
                    binary: false,
                    result: Err(format!("{e}")),
                });
                return;
            }
        };
        let mut data: Vec<u8> = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        let mut truncated = false;
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let room = max_bytes.saturating_sub(data.len());
                    if n > room {
                        data.extend_from_slice(&buf[..room]);
                        truncated = true;
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                }
                Err(e) => {
                    let _ = tx.send(Event::RemoteText {
                        conn,
                        editor_request,
                        path,
                        text: String::new(),
                        truncated: false,
                        binary: false,
                        result: Err(format!("{e}")),
                    });
                    return;
                }
            }
        }
        let _ = tx.send(Event::RemoteText {
            conn,
            editor_request,
            path,
            binary: data.contains(&0) || std::str::from_utf8(&data).is_err(),
            text: String::from_utf8_lossy(&data).into_owned(),
            truncated,
            result: Ok(()),
        });
    });
}

/// Read a whole remote file (up to `max_bytes`) for an image preview.
/// The Rune window previews text only, so nothing starts this yet.
#[allow(dead_code)]
pub fn spawn_preview_blob(
    rt: &RtHandle,
    tx: Sender<Event>,
    conn: u64,
    remote: Arc<Remote>,
    path: String,
    max_bytes: u64,
) {
    rt.spawn(async move {
        let result = async {
            let meta = remote
                .sftp
                .metadata(&path)
                .await
                .map_err(|e| anyhow!("{e}"))?;
            if meta.len() > max_bytes {
                anyhow::bail!("file is {} (limit {})", meta.len(), max_bytes);
            }
            remote.sftp.read(&path).await.map_err(|e| anyhow!("{e}"))
        }
        .await;
        let (data, result) = match result {
            Ok(data) => (data, Ok(())),
            Err(e) => (Vec::new(), Err(format!("{e:#}"))),
        };
        let _ = tx.send(Event::RemoteBlob {
            conn,
            path,
            data,
            result,
        });
    });
}

pub fn spawn_op(rt: &RtHandle, tx: Sender<Event>, conn: u64, remote: Arc<Remote>, op: Op) {
    rt.spawn(async move {
        let verb = match &op {
            Op::Mkdir(_) => "Create folder",
            Op::Rename(_, _) => "Rename",
            Op::Delete(_) => "Delete",
            Op::Write(_, _) => "Save",
        };
        let result = run_op(&remote, op).await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::OpDone {
            conn,
            verb: verb.into(),
            result,
        });
    });
}

async fn run_op(remote: &Remote, op: Op) -> Result<()> {
    let sftp = &remote.sftp;
    match op {
        Op::Mkdir(path) => sftp
            .create_dir(&path)
            .await
            .map_err(|e| anyhow!("creating {path}: {e}")),
        Op::Rename(old, new) => sftp
            .rename(&old, &new)
            .await
            .map_err(|e| anyhow!("renaming {old}: {e}")),
        Op::Delete(paths) => {
            for path in paths {
                remove_remote(sftp, &path).await?;
            }
            Ok(())
        }
        Op::Write(path, data) => save_remote_file(remote, &path, &data).await,
    }
}

async fn save_remote_file(remote: &Remote, path: &str, data: &[u8]) -> Result<()> {
    use russh_sftp::protocol::{FileAttributes, OpenFlags};
    let sftp = &remote.sftp;
    let original = sftp.symlink_metadata(path).await?;
    let expected = transfer::remote_details(original.clone());
    if !expected.regular {
        bail!("Remote editing requires a regular file.");
    }
    let token = new_resume_id().context("allocating a temporary name")?;
    let staged = remote_join(
        &remote_parent(path),
        &format!(".sftpr-edit-{:032x}.tmp", u128::from_le_bytes(token)),
    );
    let mut file = sftp
        .open_with_flags_and_attributes(
            &staged,
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            FileAttributes {
                permissions: Some(0o600),
                ..FileAttributes::empty()
            },
        )
        .await
        .context("creating temporary edit file")?;
    let result = async {
        file.write_all(data).await?;
        let staged_meta = file.metadata().await?;
        if original.uid.is_some() && original.uid != staged_meta.uid
            || original.gid.is_some() && original.gid != staged_meta.gid
        {
            bail!("The edit would change file ownership.");
        }
        if let Some(mode) = original.permissions.map(|mode| mode & 0o777) {
            if staged_meta.permissions.map(|mode| mode & 0o777) != Some(mode) {
                file.set_metadata(FileAttributes {
                    permissions: Some(mode),
                    ..FileAttributes::empty()
                })
                .await
                .context("preserving file permissions")?;
            }
        }
        file.shutdown().await?;
        transfer::replace_remote(remote, path, &staged, expected, &AtomicBool::new(false)).await
    }
    .await;
    drop(file);
    if result.is_err() {
        let _ = sftp.remove_file(&staged).await;
    }
    result
}

fn remove_remote<'a>(
    sftp: &'a SftpSession,
    path: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        let meta = sftp
            .symlink_metadata(path)
            .await
            .map_err(|e| anyhow!("stat {path}: {e}"))?;
        if meta.is_dir() && !meta.is_symlink() {
            let mut children = Vec::new();
            for entry in sftp
                .read_dir(path)
                .await
                .map_err(|e| anyhow!("listing {path}: {e}"))?
            {
                children.push(entry.path());
            }
            for child in children {
                remove_remote(sftp, &child).await?;
            }
            sftp.remove_dir(path)
                .await
                .map_err(|e| anyhow!("removing folder {path}: {e}"))
        } else {
            sftp.remove_file(path)
                .await
                .map_err(|e| anyhow!("removing {path}: {e}"))
        }
    })
}

/// Remote-supplied names must be one normal path component, otherwise a
/// hostile server could make a download write outside the chosen directory.
pub fn is_safe_name(name: &str) -> bool {
    let path = Path::new(name);
    if cfg!(windows) && name.contains(':') {
        return false;
    }
    path.file_name().is_some_and(|file| file == name) && path.components().count() == 1
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_download(
    rt: &RtHandle,
    tx: Sender<Event>,
    conn: u64,
    remote: Arc<Remote>,
    remote_paths: Vec<String>,
    local_dir: PathBuf,
    overwrite: bool,
    follow: bool,
    site_name: String,
    host: String,
    user: String,
    batch_id: u64,
    batch_label: String,
    cancelled: Arc<AtomicBool>,
) {
    rt.spawn(async move {
        let mut jobs = Vec::new();
        let mut visited = HashSet::new();
        for path in remote_paths {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let name = base_name(&path);
            if !is_safe_name(&name) {
                let _ = tx.send(Event::Toast(format!("Skipping unsafe remote name: {path}")));
                continue;
            }
            let target = local_dir.join(name);
            if let Err(e) = collect_download(
                &remote.sftp,
                &path,
                &target,
                &mut jobs,
                conn,
                &remote,
                overwrite,
                follow,
                &site_name,
                &host,
                &user,
                batch_id,
                &batch_label,
                &cancelled,
                &mut visited,
                0,
            )
            .await
            {
                let _ = tx.send(Event::Toast(format!("Download failed to queue: {e:#}")));
            }
        }
        if !jobs.is_empty() {
            let _ = tx.send(Event::Enqueue { jobs, cancelled });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn collect_download<'a>(
    sftp: &'a SftpSession,
    remote_path: &'a str,
    local_path: &'a Path,
    jobs: &'a mut Vec<Job>,
    conn: u64,
    remote: &'a Arc<Remote>,
    overwrite: bool,
    follow: bool,
    site_name: &'a str,
    host: &'a str,
    user: &'a str,
    batch_id: u64,
    batch_label: &'a str,
    cancelled: &'a AtomicBool,
    visited: &'a mut HashSet<String>,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_TRANSFER_DEPTH || cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let meta: Metadata = if follow {
            sftp.metadata(remote_path).await
        } else {
            sftp.symlink_metadata(remote_path).await
        }
        .map_err(|e| anyhow!("stat {remote_path}: {e}"))?;
        if !follow && meta.is_symlink() {
            // shortcut: without follow-symlinks, symlinked entries are skipped.
            return Ok(());
        }
        if meta.is_dir() {
            if follow {
                let key = sftp
                    .canonicalize(remote_path)
                    .await
                    .unwrap_or_else(|_| remote_path.to_string());
                if !visited.insert(key) {
                    return Ok(());
                }
            }
            if cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            tokio::fs::create_dir_all(local_path).await?;
            let mut children = Vec::new();
            for entry in sftp
                .read_dir(remote_path)
                .await
                .map_err(|e| anyhow!("listing {remote_path}: {e}"))?
            {
                children.push((entry.file_name(), entry.path()));
            }
            for (name, path) in children {
                if !is_safe_name(&name) {
                    continue;
                }
                collect_download(
                    sftp,
                    &path,
                    &local_path.join(name),
                    jobs,
                    conn,
                    remote,
                    overwrite,
                    follow,
                    site_name,
                    host,
                    user,
                    batch_id,
                    batch_label,
                    cancelled,
                    visited,
                    depth + 1,
                )
                .await?;
            }
        } else {
            jobs.push(Job {
                conn,
                direction: Direction::Download,
                remote_path: remote_path.to_string(),
                local_path: local_path.to_path_buf(),
                size: meta.len(),
                overwrite,
                site_name: site_name.to_string(),
                host: host.to_string(),
                user: user.to_string(),
                batch_id,
                batch_label: batch_label.to_string(),
                resume_id: None,
                remote: remote.clone(),
            });
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_upload(
    rt: &RtHandle,
    tx: Sender<Event>,
    conn: u64,
    remote: Arc<Remote>,
    local_paths: Vec<PathBuf>,
    remote_dir: String,
    overwrite: bool,
    follow: bool,
    site_name: String,
    host: String,
    user: String,
    batch_id: u64,
    batch_label: String,
    cancelled: Arc<AtomicBool>,
) {
    rt.spawn(async move {
        let (files, dirs) = tokio::task::spawn_blocking(move || {
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            let mut visited = HashSet::new();
            for path in local_paths {
                let Some(name) = path.file_name() else {
                    continue;
                };
                walk_upload(
                    &path,
                    &remote_join(&remote_dir, &name.to_string_lossy()),
                    &mut files,
                    &mut dirs,
                    follow,
                    &mut visited,
                    0,
                );
            }
            (files, dirs)
        })
        .await
        .unwrap_or_default();
        // Create remote folders before any file opens them. Parent-first order
        // comes from the preorder walk. Already-existing folders just fail and
        // are intentionally ignored.
        for dir in dirs {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let _ = remote.sftp.create_dir(&dir).await;
        }
        let jobs: Vec<Job> = files
            .into_iter()
            .map(|f| Job {
                conn,
                direction: Direction::Upload,
                remote_path: f.remote,
                local_path: f.local,
                size: f.size,
                overwrite,
                site_name: site_name.clone(),
                host: host.clone(),
                user: user.clone(),
                batch_id,
                batch_label: batch_label.clone(),
                resume_id: None,
                remote: remote.clone(),
            })
            .collect();
        if !jobs.is_empty() {
            let _ = tx.send(Event::Enqueue { jobs, cancelled });
        }
    });
}

struct UploadFile {
    local: PathBuf,
    remote: String,
    size: u64,
}

fn walk_upload(
    local_path: &Path,
    remote_path: &str,
    files: &mut Vec<UploadFile>,
    dirs: &mut Vec<String>,
    follow: bool,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) {
    if depth > MAX_TRANSFER_DEPTH {
        return;
    }
    let meta = if follow {
        std::fs::metadata(local_path)
    } else {
        std::fs::symlink_metadata(local_path)
    };
    let Ok(meta) = meta else {
        return;
    };
    if !follow && meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        if follow {
            let key =
                std::fs::canonicalize(local_path).unwrap_or_else(|_| local_path.to_path_buf());
            if !visited.insert(key) {
                return;
            }
        }
        dirs.push(remote_path.to_string());
        let Ok(read) = std::fs::read_dir(local_path) else {
            return;
        };
        for entry in read.flatten() {
            walk_upload(
                &entry.path(),
                &remote_join(remote_path, &entry.file_name().to_string_lossy()),
                files,
                dirs,
                follow,
                visited,
                depth + 1,
            );
        }
    } else {
        files.push(UploadFile {
            local: local_path.to_path_buf(),
            remote: remote_path.to_string(),
            size: meta.len(),
        });
    }
}

pub fn base_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_string()
}

pub fn remote_join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

pub fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => trimmed[..i].to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::transfer::run_transfer;
    use super::*;

    #[test]
    fn prompt_pauses_connect_timeout() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let prompting = Arc::new(AtomicBool::new(false));
            let flag = prompting.clone();
            let (done, waited) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                flag.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(240)).await;
                flag.store(false, Ordering::SeqCst);
                let _ = done.send(());
            });
            let fut = async move {
                let _ = waited.await;
                7
            };
            let out = await_with_prompt_pause(fut, Duration::from_millis(100), &prompting).await;
            assert_eq!(out, Some(7), "prompt time must not consume the budget");
        });
    }

    #[test]
    fn timeout_fires_without_prompt() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let prompting = AtomicBool::new(false);
            let fut = std::future::pending::<()>();
            let out = await_with_prompt_pause(fut, Duration::from_millis(30), &prompting).await;
            assert!(out.is_none());
        });
    }

    #[cfg(unix)]
    #[test]
    fn upload_walk_stops_at_symlink_cycle() {
        let dir = std::env::temp_dir().join(format!("sftpr-cycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();

        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut visited = HashSet::new();
        walk_upload(&dir, "/root", &mut files, &mut dirs, true, &mut visited, 0);
        assert_eq!(files.len(), 1);
        assert!(dirs.len() < 20, "cycle not stopped: {} dirs", dirs.len());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_unsafe_remote_names() {
        assert!(is_safe_name("a.txt"));
        assert!(is_safe_name("..hidden"));
        assert!(!is_safe_name(""));
        assert!(!is_safe_name("."));
        assert!(!is_safe_name(".."));
        assert!(!is_safe_name("a/b"));
        assert!(!is_safe_name("a/"));
        assert!(!is_safe_name("/abs"));
    }

    #[test]
    fn joins_and_splits() {
        assert_eq!(remote_join("/", "a"), "/a");
        assert_eq!(remote_join("/home/x/", "a"), "/home/x/a");
        assert_eq!(remote_join("", "a"), "/a");
        assert_eq!(base_name("/a/b/"), "b");
        assert_eq!(base_name("b"), "b");
        assert_eq!(remote_parent("/a/b"), "/a");
        assert_eq!(remote_parent("/a"), "/");
        assert_eq!(remote_parent("/a/"), "/");
        assert_eq!(remote_parent("b"), "/");
    }

    #[test]
    fn walks_local_tree_for_upload() {
        let root = std::env::temp_dir().join(format!("sftpr-walk-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"hi").unwrap();
        std::fs::write(root.join("sub/b.txt"), b"bye").unwrap();
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut visited = HashSet::new();
        walk_upload(&root, "/dst", &mut files, &mut dirs, true, &mut visited, 0);
        assert_eq!(dirs, vec!["/dst", "/dst/sub"]);
        files.sort_by(|a, b| a.remote.cmp(&b.remote));
        let remotes: Vec<&str> = files.iter().map(|f| f.remote.as_str()).collect();
        assert_eq!(remotes, vec!["/dst/a.txt", "/dst/sub/b.txt"]);
        assert_eq!(files[0].size, 2);
        assert_eq!(files[0].local, root.join("a.txt"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sorts_dirs_first_case_insensitive() {
        let e = |name: &str, is_dir: bool| Entry {
            name: name.into(),
            is_dir,
            is_file: !is_dir,
            size: 0,
            modified: None,
        };
        let mut entries = vec![
            e("b.txt", false),
            e("Zed", true),
            e("a.txt", false),
            e("Alpha", true),
        ];
        sort_entries(&mut entries);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Zed", "a.txt", "b.txt"]);
    }

    #[test]
    fn password_fallback_when_key_file_is_missing() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = crate::test_support::start().await;
            let mut site = server.site.clone();
            site.key_path = "/definitely/not/a/key".into();
            let (tx, _rx) = std::sync::mpsc::channel();
            let (remote, _home) = connect(&tx, 1, &site, Arc::new(AtomicBool::new(false)))
                .await
                .expect("password fallback after key load failure");
            assert!(remote.sftp.metadata("/").await.is_ok());
        });
    }

    #[cfg(unix)]
    #[test]
    fn agent_authenticates_both_ends_of_a_jump_connection() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        struct RestoreSocket(Option<std::ffi::OsString>);
        impl Drop for RestoreSocket {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("SSH_AUTH_SOCK", value),
                    None => std::env::remove_var("SSH_AUTH_SOCK"),
                }
            }
        }
        let _socket = RestoreSocket(std::env::var_os("SSH_AUTH_SOCK"));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let jump = crate::test_support::start().await;
            let target = crate::test_support::start().await;
            std::fs::write(
                jump.root.join(".test-forward-port"),
                target.site.port.to_string(),
            )
            .unwrap();

            let socket = target.root.join("agent.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let streams = futures_util::stream::unfold(listener, |listener| async {
                let stream = listener.accept().await.map(|(stream, _)| stream);
                Some((stream, listener))
            });
            let server = tokio::spawn(russh::keys::agent::server::serve(Box::pin(streams), ()));
            let key = keys::PrivateKey::random(&mut rand::rng(), keys::Algorithm::Ed25519).unwrap();
            for root in [&jump.root, &target.root] {
                key.public_key()
                    .write_openssh_file(root.join(".test-authorized-key"))
                    .unwrap();
            }
            let mut agent = AgentClient::connect_uds(&socket).await.unwrap();
            agent.add_identity(&key, &[]).await.unwrap();
            std::env::set_var("SSH_AUTH_SOCK", &socket);

            // Verify that both hosts independently pass through the host-key prompt.
            std::fs::remove_file(home_dir().join(".ssh/known_hosts")).unwrap();
            let mut site = target.site.clone();
            site.password.clear();
            site.use_agent = true;
            let (tx, rx) = std::sync::mpsc::channel();
            let direct = connect(&tx, 1, &site, Arc::new(AtomicBool::new(false)));
            let accept = |ports: Vec<u16>| {
                let rx = &rx;
                async move {
                    for port in ports {
                        loop {
                            if let Ok(Event::HostKeyPrompt {
                                port: found, reply, ..
                            }) = rx.try_recv()
                            {
                                assert_eq!(found, port);
                                reply.send(true).unwrap();
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                }
            };
            let (direct, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(direct, accept(vec![target.site.port]))
            })
            .await
            .unwrap();
            assert!(direct.is_ok(), "{:?}", direct.err());

            std::fs::remove_file(home_dir().join(".ssh/known_hosts")).unwrap();
            site.jump = Some(crate::config::JumpHost {
                host: jump.site.host.clone(),
                port: jump.site.port,
                user: jump.site.user.clone(),
                key_path: String::new(),
                use_agent: true,
            });
            let (through_jump, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    connect(&tx, 1, &site, Arc::new(AtomicBool::new(false))),
                    accept(vec![jump.site.port, target.site.port])
                )
            })
            .await
            .unwrap();
            let (remote, _) = through_jump.unwrap();
            assert!(remote.sftp.metadata("/").await.unwrap().is_dir());
            crate::terminal::spawn_ssh_terminal(&RtHandle::current(), tx, 2, site);
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut output = String::new();
                loop {
                    match rx.try_recv() {
                        Ok(Event::TerminalOpened { input, .. }) => input.send(b"echo ECHO_MARK\r"),
                        Ok(Event::TerminalOutput { data, .. }) => {
                            output.push_str(&String::from_utf8_lossy(&data));
                            if output.contains("ECHO_MARK_OK") {
                                break;
                            }
                        }
                        Ok(Event::TerminalError { err, .. }) => panic!("{err}"),
                        _ => tokio::time::sleep(Duration::from_millis(5)).await,
                    }
                }
            })
            .await
            .unwrap();
            server.abort();
        });
    }

    /// Self-contained end-to-end SFTP test against the in-process server.
    #[test]
    fn sftp_roundtrip() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = crate::test_support::start().await;
            let (tx, rx) = std::sync::mpsc::channel();
            let (remote, home) = connect(&tx, 1, &server.site, Arc::new(AtomicBool::new(false)))
                .await
                .expect("connect");
            assert_eq!(home, "/");

            let dir = "/work".to_string();
            remote.sftp.create_dir(&dir).await.expect("mkdir");
            let remote_file = remote_join(&dir, "payload.bin");
            let data: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
            let local_src =
                std::env::temp_dir().join(format!("sftpr-e2e-{}.bin", std::process::id()));
            std::fs::write(&local_src, &data).unwrap();
            let local_dst =
                std::env::temp_dir().join(format!("sftpr-e2e-out-{}.bin", std::process::id()));

            let up = Job {
                conn: 1,
                direction: Direction::Upload,
                remote_path: remote_file.clone(),
                local_path: local_src.clone(),
                size: data.len() as u64,
                overwrite: false,
                site_name: "test".into(),
                host: "127.0.0.1".into(),
                user: "test".into(),
                batch_id: 1,
                batch_label: "test".into(),
                resume_id: new_resume_id(),
                remote: remote.clone(),
            };
            run_transfer(&up, 1, &tx, &AtomicBool::new(false), None)
                .await
                .expect("upload");
            assert_eq!(
                list_remote(&remote.sftp, &dir, true).await.unwrap()[0].name,
                "payload.bin"
            );
            assert_eq!(
                remote.sftp.metadata(&remote_file).await.unwrap().len(),
                data.len() as u64
            );

            let down = Job {
                conn: 1,
                direction: Direction::Download,
                remote_path: remote_file.clone(),
                local_path: local_dst.clone(),
                size: data.len() as u64,
                overwrite: false,
                site_name: "test".into(),
                host: "127.0.0.1".into(),
                user: "test".into(),
                batch_id: 1,
                batch_label: "test".into(),
                resume_id: new_resume_id(),
                remote: remote.clone(),
            };
            run_transfer(&down, 2, &tx, &AtomicBool::new(false), None)
                .await
                .expect("download");
            assert_eq!(std::fs::read(&local_dst).unwrap(), data);
            assert!(run_transfer(&down, 3, &tx, &AtomicBool::new(false), None)
                .await
                .is_err());

            run_op(
                &remote,
                Op::Rename(remote_file, remote_join(&dir, "renamed.bin")),
            )
            .await
            .expect("rename");
            run_op(&remote, Op::Delete(vec![dir.clone()]))
                .await
                .expect("delete");
            assert!(remote.sftp.metadata(&dir).await.is_err());
            let old_bytes = b"legacy \xe9 text";
            let editable = server.root.join("editable.txt");
            std::fs::write(&editable, old_bytes).unwrap();
            spawn_preview_text(
                &RtHandle::current(),
                tx.clone(),
                1,
                None,
                remote.clone(),
                "/editable.txt".into(),
                1024,
            );
            let event = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Ok(event @ Event::RemoteText { .. }) = rx.try_recv() {
                        break event;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert!(matches!(
                event,
                Event::RemoteText {
                    binary: true,
                    truncated: false,
                    result: Ok(()),
                    ..
                }
            ));

            run_op(
                &remote,
                Op::Write("/editable.txt".into(), b"new contents".to_vec()),
            )
            .await
            .unwrap();
            assert_eq!(std::fs::read(&editable).unwrap(), b"new contents");

            let failing_dir = server.root.join("failwrite");
            std::fs::create_dir(&failing_dir).unwrap();
            let failing_file = failing_dir.join("original.txt");
            std::fs::write(&failing_file, b"keep original").unwrap();
            assert!(run_op(
                &remote,
                Op::Write("/failwrite/original.txt".into(), b"replacement".to_vec())
            )
            .await
            .is_err());
            assert_eq!(std::fs::read(&failing_file).unwrap(), b"keep original");
            assert_eq!(std::fs::read_dir(failing_dir).unwrap().count(), 1);
            let _ = std::fs::remove_file(&local_src);
            let _ = std::fs::remove_file(&local_dst);
        });
    }
}
