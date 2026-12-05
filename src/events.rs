//! Events sent from background workers to the UI.

use crate::remote::{Job, Remote};
use crate::terminal::TermInput;
use std::sync::Arc;
use tokio::sync::oneshot;

pub enum Event {
    Toast(String),
    Connected {
        conn: u64,
        remote: Arc<Remote>,
        home: String,
    },
    ConnectFailed {
        conn: u64,
        err: String,
    },
    AuthRequired {
        conn: u64,
        host: String,
        user: String,
    },
    HostKeyPrompt {
        conn: u64,
        host: String,
        /// The port the key was presented on; the prompt does not show it yet.
        #[allow(dead_code)]
        port: u16,
        fingerprint: String,
        changed: bool,
        reply: oneshot::Sender<bool>,
    },
    Listed {
        conn: u64,
        request: u64,
        path: String,
        result: Result<Vec<crate::remote::Entry>, String>,
    },
    /// The sub-folders of a remote folder, for a directory tree the window does not have.
    #[allow(dead_code)]
    TreeListed {
        conn: u64,
        path: String,
        result: Result<Vec<String>, String>,
    },
    OpDone {
        conn: u64,
        verb: String,
        result: Result<(), String>,
    },
    RemoteText {
        conn: u64,
        editor_request: Option<u64>,
        path: String,
        text: String,
        binary: bool,
        truncated: bool,
        result: Result<(), String>,
    },
    /// A remote file's raw bytes, for an image preview the window does not have.
    #[allow(dead_code)]
    RemoteBlob {
        conn: u64,
        path: String,
        data: Vec<u8>,
        result: Result<(), String>,
    },
    Enqueue {
        jobs: Vec<Job>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    },
    TransferSize {
        id: u64,
        size: u64,
    },
    Progress {
        id: u64,
        done: u64,
        speed: f64,
    },
    TransferConflict {
        id: u64,
        conflict: crate::remote::TransferConflict,
    },
    Finished {
        id: u64,
        result: Result<(), crate::remote::TransferFailure>,
    },
    TerminalOpened {
        term: u64,
        input: TermInput,
    },
    TerminalOutput {
        term: u64,
        data: Vec<u8>,
    },
    TerminalClosed {
        term: u64,
        reason: String,
    },
    TerminalError {
        term: u64,
        err: String,
    },
}
