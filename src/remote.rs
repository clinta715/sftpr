//! SSH/SFTP backend. All network work runs on a Tokio runtime and reports to
//! the UI through an `Event` channel.

use crate::config::{config_dir, home_dir, write_private, Site};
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
use russh_sftp::client::{fs::Metadata, RawSftpSession, SftpSession};
use russh_sftp::protocol::{OpenFlags, Packet, StatusCode};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::runtime::Handle as RtHandle;
use tokio::sync::oneshot;

/// Safety net for pathological trees; symlink cycles are caught separately.
const MAX_TRANSFER_DEPTH: usize = 256;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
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
        }),
        home,
    ))
}

pub fn spawn_list(
    rt: &RtHandle,
    tx: Sender<Event>,
    conn: u64,
    remote: Arc<Remote>,
    path: String,
    follow_symlinks: bool,
) {
    rt.spawn(async move {
        let result = list_remote(&remote.sftp, &path, follow_symlinks).await;
        let _ = tx.send(Event::Listed {
            conn,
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
                    path,
                    text: String::new(),
                    truncated: false,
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
                        path,
                        text: String::new(),
                        truncated: false,
                        result: Err(format!("{e}")),
                    });
                    return;
                }
            }
        }
        let _ = tx.send(Event::RemoteText {
            conn,
            path,
            text: String::from_utf8_lossy(&data).into_owned(),
            truncated,
            result: Ok(()),
        });
    });
}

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
        let result = run_op(&remote.sftp, op).await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::OpDone {
            conn,
            verb: verb.into(),
            result,
        });
    });
}

async fn run_op(sftp: &SftpSession, op: Op) -> Result<()> {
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
        Op::Write(path, data) => {
            let mut file = sftp
                .create(&path)
                .await
                .map_err(|e| anyhow!("opening {path}: {e}"))?;
            file.write_all(&data).await?;
            file.shutdown().await?;
            Ok(())
        }
    }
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
) {
    rt.spawn(async move {
        let mut jobs = Vec::new();
        let mut visited = HashSet::new();
        for path in remote_paths {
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
                &mut visited,
                0,
            )
            .await
            {
                let _ = tx.send(Event::Toast(format!("Download failed to queue: {e:#}")));
            }
        }
        if !jobs.is_empty() {
            let _ = tx.send(Event::Enqueue(jobs));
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
    visited: &'a mut HashSet<String>,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_TRANSFER_DEPTH {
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
            let _ = tx.send(Event::Enqueue(jobs));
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileDetails {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub regular: bool,
}

#[derive(Debug)]
pub struct TransferConflict {
    pub source: FileDetails,
    pub destination: FileDetails,
}

impl std::fmt::Display for TransferConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Destination already exists")
    }
}

impl std::error::Error for TransferConflict {}

fn local_details(meta: std::fs::Metadata) -> FileDetails {
    FileDetails {
        size: meta.len(),
        modified: meta.modified().ok(),
        regular: meta.is_file(),
    }
}

fn remote_details(meta: Metadata) -> FileDetails {
    FileDetails {
        size: meta.len(),
        modified: meta.modified().ok(),
        regular: meta.file_type().is_file(),
    }
}

async fn destination_details(job: &Job) -> Result<FileDetails> {
    Ok(match job.direction {
        Direction::Download => local_details(tokio::fs::symlink_metadata(&job.local_path).await?),
        Direction::Upload => {
            remote_details(job.remote.sftp.symlink_metadata(&job.remote_path).await?)
        }
    })
}

pub fn new_resume_id() -> Option<[u8; 16]> {
    let mut id = [0; 16];
    getrandom::getrandom(&mut id).ok().map(|_| id)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    local_path: Vec<u8>,
    remote_path: String,
    upload: bool,
    host: String,
    port: u16,
    user: String,
    source: FileDetails,
    offset: u64,
}

impl Checkpoint {
    fn new(staged: &Job, source: FileDetails, offset: u64) -> Self {
        Self {
            local_path: staged.local_path.as_os_str().as_encoded_bytes().to_vec(),
            remote_path: staged.remote_path.clone(),
            upload: staged.direction == Direction::Upload,
            host: staged.host.clone(),
            port: staged.remote.port,
            user: staged.user.clone(),
            source,
            offset,
        }
    }

    fn belongs_to(&self, staged: &Job) -> bool {
        self.local_path == staged.local_path.as_os_str().as_encoded_bytes()
            && self.remote_path == staged.remote_path
            && self.upload == (staged.direction == Direction::Upload)
            && self.host == staged.host
            && self.port == staged.remote.port
            && self.user == staged.user
    }
}

fn staging_job(job: &Job) -> Result<(Job, PathBuf)> {
    let id = job.resume_id.context("could not allocate a transfer ID")?;
    let token = format!("{:032x}", u128::from_le_bytes(id));
    let stage_name = format!(".sftpr-{token}.part");
    let mut staged = job.clone();
    match job.direction {
        Direction::Download => {
            staged.local_path.set_file_name(&stage_name);
        }
        Direction::Upload => {
            staged.remote_path = remote_join(&remote_parent(&job.remote_path), &stage_name);
        }
    }
    Ok((
        staged,
        config_dir().join("resume").join(format!("{token}.json")),
    ))
}

async fn load_checkpoint(path: &Path) -> Result<Option<Checkpoint>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).context("reading transfer checkpoint")?,
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

async fn save_checkpoint(path: &Path, checkpoint: &Checkpoint) -> Result<()> {
    let path = path.to_path_buf();
    let data = serde_json::to_vec(checkpoint)?;
    tokio::task::spawn_blocking(move || write_private(&path, &data)).await?
}

#[cfg(test)]
pub async fn stage_download_for_test(job: &Job, confirmed: &[u8]) -> PathBuf {
    let (staged, path) = staging_job(job).unwrap();
    tokio::fs::write(&staged.local_path, confirmed)
        .await
        .unwrap();
    let source = source_details(job).await.unwrap();
    save_checkpoint(
        &path,
        &Checkpoint::new(&staged, source, confirmed.len() as u64),
    )
    .await
    .unwrap();
    staged.local_path
}

async fn existing_destination(job: &Job) -> Result<Option<FileDetails>> {
    use russh_sftp::client::error::Error;
    match destination_details(job).await {
        Ok(details) => Ok(Some(details)),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                || matches!(err.downcast_ref::<Error>(), Some(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

async fn remove_staged(staged: &Job, checkpoint_path: &Path) {
    let removed = match staged.direction {
        Direction::Download => tokio::fs::remove_file(&staged.local_path).await.is_ok(),
        Direction::Upload => staged
            .remote
            .sftp
            .remove_file(&staged.remote_path)
            .await
            .is_ok(),
    };
    if removed || matches!(existing_destination(staged).await, Ok(None)) {
        let _ = tokio::fs::remove_file(checkpoint_path).await;
    }
}

pub fn discard_partial(rt: &RtHandle, job: Job) {
    rt.spawn(async move {
        if let Ok((staged, path)) = staging_job(&job) {
            if let Ok(Some(checkpoint)) = load_checkpoint(&path).await {
                if checkpoint.belongs_to(&staged) {
                    remove_staged(&staged, &path).await;
                }
            }
        }
    });
}

pub fn spawn_transfer(
    rt: &RtHandle,
    tx: Sender<Event>,
    id: u64,
    job: Job,
    cancel: Arc<AtomicBool>,
    replacement: Option<FileDetails>,
) {
    rt.spawn(async move {
        let result = run_transfer(&job, id, &tx, &cancel, replacement).await;
        let event = match result {
            Err(error) if error.is::<TransferConflict>() => Event::TransferConflict {
                id,
                conflict: error
                    .downcast::<TransferConflict>()
                    .expect("checked error type"),
            },
            result => Event::Finished {
                id,
                result: result.map_err(|e| format!("{e:#}")),
            },
        };
        let _ = tx.send(event);
    });
}

async fn run_transfer(
    job: &Job,
    id: u64,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
    replacement: Option<FileDetails>,
) -> Result<()> {
    let (staged, path) = staging_job(job)?;
    let saved = load_checkpoint(&path).await?;
    if saved
        .as_ref()
        .is_some_and(|record| !record.belongs_to(&staged))
    {
        bail!("Transfer checkpoint belongs to another destination or server");
    }
    let mut owned = saved.is_some();
    let result = async {
        check_cancelled(cancel)?;
        let source = source_details(job).await?;
        let _ = tx.send(Event::TransferSize {
            id,
            size: source.size,
        });
        let destination = existing_destination(job).await?;
        let expected = match (replacement, destination) {
            (Some(expected), Some(actual)) if actual == expected && actual.regular => {
                Some(expected)
            }
            (Some(_), _) => {
                bail!("Destination changed since the conflict was shown. Retry to review it again.")
            }
            (None, Some(actual)) if !job.overwrite || !actual.regular => {
                return Err(TransferConflict {
                    source,
                    destination: actual,
                }
                .into());
            }
            (None, actual) => actual,
        };
        let partial = if owned {
            existing_destination(&staged).await?
        } else {
            None
        };
        if partial.is_some_and(|file| !file.regular) {
            owned = false;
            bail!("The staged transfer is no longer a regular file");
        }
        let offset = match (saved, partial) {
            (Some(record), Some(file))
                if source.modified.is_some()
                    && record.source == source
                    && record.offset <= file.size
                    && file.size <= source.size =>
            {
                record.offset
            }
            _ => 0,
        };
        let checkpoint = Checkpoint::new(&staged, source, offset);
        if partial.is_none() {
            owned = false;
            if existing_destination(&staged).await?.is_some() {
                bail!("Temporary transfer path already exists");
            }
        }
        if offset == 0 {
            save_checkpoint(&path, &checkpoint).await?;
        }
        let mut copy = TransferCopy {
            id,
            tx,
            cancel,
            path: &path,
            checkpoint,
        };
        match job.direction {
            Direction::Download => {
                let mut remote = job.remote.sftp.open(&job.remote_path).await?;
                let mut local = tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(partial.is_none())
                    .truncate(partial.is_some() && offset == 0)
                    .open(&staged.local_path)
                    .await?;
                owned = true;
                copy.stream(&mut remote, &mut local).await?;
            }
            Direction::Upload => {
                let mut local = tokio::fs::File::open(&job.local_path).await?;
                let mut flags = OpenFlags::WRITE;
                if partial.is_none() {
                    flags |= OpenFlags::CREATE | OpenFlags::EXCLUDE;
                } else if offset == 0 {
                    flags |= OpenFlags::TRUNCATE;
                }
                let mut remote = job
                    .remote
                    .sftp
                    .open_with_flags(&staged.remote_path, flags)
                    .await?;
                owned = true;
                copy.stream(&mut local, &mut remote).await?;
                remote.shutdown().await?;
            }
        }
        if source_details(job).await? != source {
            bail!("Source changed during transfer. Retry to start again.");
        }
        check_cancelled(cancel)?;
        if let Some(expected) = expected {
            if existing_destination(job).await? != Some(expected) {
                bail!("Destination changed during transfer. Retry to review it again.");
            }
            match job.direction {
                Direction::Download => {
                    tokio::fs::rename(&staged.local_path, &job.local_path).await?
                }
                Direction::Upload => {
                    replace_remote(job, &staged.remote_path, expected, cancel).await?
                }
            }
        } else {
            publish_new(job, &staged, source, cancel).await?;
        }
        Ok(())
    }
    .await;

    let should_clean = result.is_ok()
        || cancel.load(Ordering::Relaxed)
        || result.as_ref().is_err_and(|err| {
            !err.is::<TransferConflict>() && !is_transient_error(&format!("{err:#}"))
        });
    if should_clean {
        if owned {
            remove_staged(&staged, &path).await;
        } else {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
    result
}

fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    Ok(())
}

async fn source_details(job: &Job) -> Result<FileDetails> {
    let source = match job.direction {
        Direction::Download => remote_details(job.remote.sftp.metadata(&job.remote_path).await?),
        Direction::Upload => local_details(tokio::fs::metadata(&job.local_path).await?),
    };
    if !source.regular {
        bail!("Transfer source must be a regular file");
    }
    Ok(source)
}

async fn publish_new(
    job: &Job,
    staged: &Job,
    source: FileDetails,
    cancel: &AtomicBool,
) -> Result<()> {
    if let Some(destination) = existing_destination(job).await? {
        return Err(TransferConflict {
            source,
            destination,
        }
        .into());
    }
    check_cancelled(cancel)?;
    let result = match job.direction {
        Direction::Download => tokio::fs::hard_link(&staged.local_path, &job.local_path)
            .await
            .map_err(anyhow::Error::from),
        Direction::Upload => {
            async {
                // SFTP v3 rename must refuse an existing target. Prefer hardlink when available.
                if !job
                    .remote
                    .sftp
                    .hardlink(&staged.remote_path, &job.remote_path)
                    .await?
                {
                    job.remote
                        .sftp
                        .rename(&staged.remote_path, &job.remote_path)
                        .await?;
                }
                Ok(())
            }
            .await
        }
    };
    if result.is_err() {
        if let Some(destination) = existing_destination(job).await? {
            return Err(TransferConflict {
                source,
                destination,
            }
            .into());
        }
    }
    result.context("publishing the completed transfer")
}

struct TransferCopy<'a> {
    id: u64,
    tx: &'a Sender<Event>,
    cancel: &'a AtomicBool,
    path: &'a Path,
    checkpoint: Checkpoint,
}

impl TransferCopy<'_> {
    async fn stream(
        &mut self,
        source: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin),
        destination: &mut (impl tokio::io::AsyncWrite + tokio::io::AsyncSeek + Unpin),
    ) -> Result<()> {
        const INTERVAL: u64 = 4 * 1024 * 1024;
        let mut done = self.checkpoint.offset;
        if done != 0 {
            source.seek(SeekFrom::Start(done)).await?;
            destination.seek(SeekFrom::Start(done)).await?;
            let _ = self.tx.send(Event::Progress {
                id: self.id,
                done,
                speed: 0.0,
            });
        }
        let mut buf = vec![0; 64 * 1024];
        let mut last = Instant::now();
        let mut last_done = done;
        loop {
            check_cancelled(self.cancel)?;
            let n = source.read(&mut buf).await?;
            done += n as u64;
            if done > self.checkpoint.source.size {
                bail!("Source grew during transfer. Retry to start again.");
            }
            if n == 0 && done != self.checkpoint.source.size {
                bail!("Source shrank during transfer. Retry to start again.");
            }
            destination.write_all(&buf[..n]).await?;
            if n == 0 || done - self.checkpoint.offset >= INTERVAL {
                destination.flush().await?;
                self.checkpoint.offset = done;
                save_checkpoint(self.path, &self.checkpoint).await?;
            }
            report(self.tx, self.id, done, &mut last_done, &mut last);
            if n == 0 {
                return Ok(());
            }
        }
    }
}

async fn replace_remote(
    job: &Job,
    staged_path: &str,
    expected: FileDetails,
    cancel: &AtomicBool,
) -> Result<()> {
    use russh_sftp::client::error::Error;
    let failure = match job.remote.sftp.rename(staged_path, &job.remote_path).await {
        Ok(()) => return Ok(()),
        Err(err @ Error::Status(_)) => err,
        Err(err) => return Err(err).context("renaming the staged upload"),
    };
    let channel = job.remote.session.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    let raw = RawSftpSession::new(channel.into_stream());
    let version = raw.init().await?;
    if destination_details(job).await? != expected {
        bail!("Destination changed since the conflict was shown. Retry to review it again.");
    }
    let extension = "posix-rename@openssh.com";
    if !version
        .extensions
        .get(extension)
        .is_some_and(|value| value == "1")
    {
        return Err(failure).context("server does not support renaming over the existing file");
    }
    let mut payload = Vec::new();
    for path in [staged_path, &job.remote_path] {
        payload.extend_from_slice(&u32::try_from(path.len())?.to_be_bytes());
        payload.extend_from_slice(path.as_bytes());
    }
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    match raw.extended(extension, payload).await? {
        Packet::Status(status) if status.status_code == StatusCode::Ok => Ok(()),
        Packet::Status(status) => bail!(
            "SFTP replacement failed: {}: {}",
            status.status_code,
            status.error_message
        ),
        _ => bail!("Unexpected SFTP response to replacement request"),
    }
}

pub fn is_transient_error(message: &str) -> bool {
    let msg = message.to_lowercase();
    [
        "timeout",
        "timed out",
        "eof",
        "connection reset",
        "broken pipe",
        "refused",
        "unreachable",
        "no route",
        "temporarily unavailable",
        "channel",
        "session is not active",
        "transport",
        "recverror",
        "recv error",
        "senderror",
        "closed",
    ]
    .iter()
    .any(|k| msg.contains(k))
}

fn report(tx: &Sender<Event>, id: u64, done: u64, last_done: &mut u64, last: &mut Instant) {
    if last.elapsed() >= Duration::from_millis(150) {
        let speed = (done.saturating_sub(*last_done)) as f64 / last.elapsed().as_secs_f64();
        let _ = tx.send(Event::Progress { id, done, speed });
        *last = Instant::now();
        *last_done = done;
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

    #[test]
    fn resumes_confirmed_prefix_on_a_new_connection_and_restarts_changed_source() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = crate::test_support::start().await;
            let (tx, rx) = std::sync::mpsc::channel();
            let cancel = AtomicBool::new(false);
            let (mut remote, _) = connect(&tx, 1, &server.site, Arc::new(AtomicBool::new(false))).await.unwrap();
            let local = server.root.join("local");
            std::fs::create_dir(&local).unwrap();
            let data = b"first part and remaining bytes";
            let prefix = 11;
            for (direction, changed) in [
                (Direction::Download, false),
                (Direction::Upload, false),
                (Direction::Upload, true),
                (Direction::Download, true),
            ] {
                let local_path = local.join("payload");
                let remote_file = server.root.join("payload");
                let mut job = Job {
                    conn: 1,
                    direction,
                    remote_path: "/payload".into(),
                    local_path: local_path.clone(),
                    size: data.len() as u64,
                    overwrite: false,
                    site_name: server.site.name.clone(),
                    host: server.site.host.clone(),
                    user: server.site.user.clone(),
                    batch_id: 1,
                    batch_label: "test".into(),
                    resume_id: new_resume_id(),
                    remote: remote.clone(),
                };
                let (source, target) = match direction {
                    Direction::Download => (&remote_file, &local_path),
                    Direction::Upload => (&local_path, &remote_file),
                };
                std::fs::write(source, data).unwrap();
                let (staged, path) = staging_job(&job).unwrap();
                let stage_file = match direction {
                    Direction::Download => staged.local_path.clone(),
                    Direction::Upload => server.root.join(base_name(&staged.remote_path)),
                };
                // Include unconfirmed bytes beyond the checkpoint. They must be overwritten.
                let mut partial = data[..prefix].to_vec();
                partial.extend_from_slice(b"bad");
                std::fs::write(&stage_file, partial).unwrap();
                save_checkpoint(
                    &path,
                    &Checkpoint::new(&staged, source_details(&job).await.unwrap(), prefix as u64),
                ).await.unwrap();

                remote.disconnect_for_test().await;
                let err = run_transfer(&job, 1, &tx, &cancel, None).await.unwrap_err();
                assert!(is_transient_error(&format!("{err:#}")), "{err:#}");
                assert!(path.exists() && stage_file.exists() && !target.exists());
                (remote, _) = connect(&tx, 1, &server.site, Arc::new(AtomicBool::new(false))).await.unwrap();
                job.remote = remote.clone();
                let expected: &[u8] = if changed {
                    let changed_data = b"changed source";
                    std::fs::write(source, changed_data).unwrap();
                    changed_data
                } else {
                    data
                };
                run_transfer(&job, 1, &tx, &cancel, None).await.unwrap();
                assert_eq!(std::fs::read(target).unwrap(), expected);
                assert_eq!(rx.try_iter().any(|event| matches!(event, Event::Progress { done, .. } if done == prefix as u64)), !changed);
                assert!(!path.exists() && !stage_file.exists());
                std::fs::remove_file(source).unwrap();
                std::fs::remove_file(target).unwrap();
            }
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
            let (tx, _rx) = std::sync::mpsc::channel();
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
                &remote.sftp,
                Op::Rename(remote_file, remote_join(&dir, "renamed.bin")),
            )
            .await
            .expect("rename");
            run_op(&remote.sftp, Op::Delete(vec![dir.clone()]))
                .await
                .expect("delete");
            assert!(remote.sftp.metadata(&dir).await.is_err());
            let _ = std::fs::remove_file(&local_src);
            let _ = std::fs::remove_file(&local_dst);
        });
    }
}
