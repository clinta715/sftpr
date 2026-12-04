//! Checkpointed transfer execution and destination publication.

use super::{remote_join, remote_parent, Direction, Job, Remote};
use crate::config::{config_dir, write_private};
use crate::events::Event;
use anyhow::{anyhow, bail, Context, Result};
use russh_sftp::client::{fs::Metadata, RawSftpSession};
use russh_sftp::protocol::{OpenFlags, Packet, StatusCode};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::runtime::Handle as RtHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileDetails {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub regular: bool,
}

#[derive(Debug)]
pub struct TransferConflict {
    /// The file being transferred. The conflict sheet describes only the destination.
    #[allow(dead_code)]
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

pub(super) fn remote_details(meta: Metadata) -> FileDetails {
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
            Err(TransferError::Conflict(conflict)) => Event::TransferConflict { id, conflict },
            Err(TransferError::Failed(failure)) => Event::Finished {
                id,
                result: Err(failure),
            },
            Ok(()) => Event::Finished { id, result: Ok(()) },
        };
        let _ = tx.send(event);
    });
}

pub(super) async fn run_transfer(
    job: &Job,
    id: u64,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
    replacement: Option<FileDetails>,
) -> Result<(), TransferError> {
    let (staged, path) = staging_job(job)?;
    let saved = load_checkpoint(&path).await?;
    if saved
        .as_ref()
        .is_some_and(|record| !record.belongs_to(&staged))
    {
        return Err(anyhow!("Transfer checkpoint belongs to another destination or server").into());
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
                    replace_remote(
                        &job.remote,
                        &job.remote_path,
                        &staged.remote_path,
                        expected,
                        cancel,
                    )
                    .await?
                }
            }
        } else {
            publish_new(job, &staged, source, cancel).await?;
        }
        Ok(())
    }
    .await;

    let result = result.map_err(|error| {
        if cancel.load(Ordering::Relaxed) {
            TransferError::Failed(TransferFailure::Cancelled)
        } else {
            TransferError::from(error)
        }
    });
    let should_clean = matches!(
        &result,
        Ok(())
            | Err(TransferError::Failed(
                TransferFailure::Cancelled | TransferFailure::Permanent(_)
            ))
    );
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
            if n != 0 && done == self.checkpoint.source.size {
                let _ = self.tx.send(Event::Progress {
                    id: self.id,
                    done,
                    speed: 0.0,
                });
            }
            if n == 0 || done - self.checkpoint.offset >= INTERVAL {
                destination.flush().await?;
                self.checkpoint.offset = done;
                save_checkpoint(self.path, &self.checkpoint).await?;
            }
            if n == 0 {
                return Ok(());
            }
            if done < self.checkpoint.source.size {
                report(self.tx, self.id, done, &mut last_done, &mut last);
            }
        }
    }
}

pub(super) async fn replace_remote(
    remote: &Remote,
    path: &str,
    staged_path: &str,
    expected: FileDetails,
    cancel: &AtomicBool,
) -> Result<()> {
    use russh_sftp::client::error::Error;
    if remote_details(remote.sftp.symlink_metadata(path).await?) != expected {
        bail!("Destination changed before replacement.");
    }
    check_cancelled(cancel)?;
    let failure = match remote.sftp.rename(staged_path, path).await {
        Ok(()) => return Ok(()),
        Err(err @ Error::Status(_)) => err,
        Err(err) => return Err(err).context("renaming the staged upload"),
    };
    let channel = remote.session.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    let raw = RawSftpSession::new(channel.into_stream());
    let version = raw.init().await?;
    if remote_details(remote.sftp.symlink_metadata(path).await?) != expected {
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
    for path in [staged_path, path] {
        payload.extend_from_slice(&u32::try_from(path.len())?.to_be_bytes());
        payload.extend_from_slice(path.as_bytes());
    }
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    match raw.extended(extension, payload).await? {
        Packet::Status(status) if status.status_code == StatusCode::Ok => Ok(()),
        Packet::Status(status) => Err(Error::Status(status)).context("SFTP replacement failed"),
        _ => bail!("Unexpected SFTP response to replacement request"),
    }
}

#[derive(Debug)]
pub enum TransferFailure {
    Cancelled,
    Retryable(String),
    Permanent(String),
}

impl TransferFailure {
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Retryable(message) | Self::Permanent(message) => message,
        }
    }
}

#[derive(Debug)]
pub(super) enum TransferError {
    Conflict(TransferConflict),
    Failed(TransferFailure),
}

impl From<anyhow::Error> for TransferError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<TransferConflict>() {
            Ok(conflict) => Self::Conflict(conflict),
            Err(error) => Self::Failed(if error.chain().any(retryable_cause) {
                TransferFailure::Retryable(format!("{error:#}"))
            } else {
                TransferFailure::Permanent(format!("{error:#}"))
            }),
        }
    }
}

fn retryable_cause(error: &(dyn std::error::Error + 'static)) -> bool {
    use russh_sftp::client::error::Error as SftpError;
    use std::io::ErrorKind;
    if let Some(error) = error.downcast_ref::<std::io::Error>() {
        return matches!(
            error.kind(),
            ErrorKind::TimedOut
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionRefused
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
                | ErrorKind::HostUnreachable
                | ErrorKind::NetworkUnreachable
        ) || error.get_ref().is_some_and(|inner| retryable_cause(inner));
    }
    if let Some(error) = error.downcast_ref::<SftpError>() {
        return match error {
            SftpError::Timeout => true,
            SftpError::Status(status) => matches!(
                status.status_code,
                StatusCode::NoConnection | StatusCode::ConnectionLost
            ),
            // russh-sftp flattens transport errors into these internal messages.
            SftpError::UnexpectedBehavior(message) => {
                matches!(message.as_str(), "session closed" | "sender dropped")
                    || message.starts_with("SendError: ")
                    || message.starts_with("RecvError: ")
            }
            _ => false,
        };
    }
    if let Some(russh::Error::IO(inner)) = error.downcast_ref::<russh::Error>() {
        return retryable_cause(inner);
    }
    matches!(
        error.downcast_ref::<russh::Error>(),
        Some(
            russh::Error::Disconnect
                | russh::Error::HUP
                | russh::Error::SendError
                | russh::Error::ConnectionTimeout
                | russh::Error::KeepaliveTimeout
                | russh::Error::InactivityTimeout
        )
    )
}

fn report(tx: &Sender<Event>, id: u64, done: u64, last_done: &mut u64, last: &mut Instant) {
    if last.elapsed() >= Duration::from_millis(150) {
        let speed = (done.saturating_sub(*last_done)) as f64 / last.elapsed().as_secs_f64();
        let _ = tx.send(Event::Progress { id, done, speed });
        *last = Instant::now();
        *last_done = done;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{base_name, connect};
    use super::*;

    #[test]
    fn separates_transport_failures_from_server_error_text() {
        use russh_sftp::{client::error::Error, protocol::Status};
        let denied = Error::Status(Status {
            id: 1,
            status_code: StatusCode::PermissionDenied,
            error_message: "channel closed".into(),
            language_tag: String::new(),
        });
        assert!(matches!(
            TransferError::from(anyhow::Error::new(denied)),
            TransferError::Failed(TransferFailure::Permanent(_))
        ));
        let closed = Error::UnexpectedBehavior("session closed".into());
        let wrapped =
            anyhow::Error::new(std::io::Error::from(closed)).context("reading staged file");
        assert!(matches!(
            TransferError::from(wrapped),
            TransferError::Failed(TransferFailure::Retryable(_))
        ));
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
                assert!(matches!(err, TransferError::Failed(TransferFailure::Retryable(_))), "{err:?}");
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
}
