//! egui front end: saved-site manager, SFTP connection tabs, terminals,
//! preview/editor panels, and the transfer queue.

use crate::config::{self, Bookmark, Prefs, Site};
use crate::events::{Event, Side};
use crate::history::{self, HistoryEntry};
use crate::logging;
use crate::remote::{self, Direction, Entry, Job, Op, Remote};
use crate::session::{self, PendingJob, SavedSession};
use crate::terminal::{self, LocalTerm, TermInput};
use eframe::egui::{self, Align, Layout, RichText, Vec2};
use egui_extras::{Column, TableBuilder};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

const TEXT_PREVIEW_LIMIT: usize = 100 * 1024;
const IMAGE_PREVIEW_LIMIT: u64 = 5 * 1024 * 1024;
const EDITOR_LIMIT: usize = 2 * 1024 * 1024;
const TERM_BUFFER_LIMIT: usize = 120_000;
const MAX_EVENTS_PER_FRAME: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    Sites,
    Conn(usize),
    Term(usize),
}

struct ConnTab {
    id: u64,
    site: Site,
    site_index: Option<usize>,
    site_name: String,
    host: String,
    user: String,
    title: String,
    account: String,
    remote: Option<Arc<Remote>>,
    connecting: bool,
    status: String,
    remote_path: String,
    remote_path_edit: String,
    remote_entries: Vec<Entry>,
    remote_sel: HashSet<String>,
    remote_loading: bool,
    local_path: String,
    local_path_edit: String,
    local_entries: Vec<Entry>,
    local_sel: HashSet<String>,
    local_filter: Option<String>,
    remote_filter: Option<String>,
    local_anchor: Option<String>,
    remote_anchor: Option<String>,
    focus: Side,
    sort_col: usize,
    sort_asc: bool,
    tree_local: TreeState,
    tree_remote: TreeState,
    preview: PreviewState,
    bookmarks: Vec<Bookmark>,
}

impl ConnTab {
    fn new(id: u64, site_index: Option<usize>, site: &Site, local_path: String) -> Self {
        let account = format!("{}@{}:{}", site.user, site.host, site.port);
        let start = site.remote_dir.trim().to_string();
        Self {
            id,
            site: site.clone(),
            site_index,
            site_name: site.name.clone(),
            host: site.host.clone(),
            user: site.user.clone(),
            title: site.title().to_string(),
            account,
            remote: None,
            connecting: true,
            status: "Connecting...".into(),
            remote_path: start.clone(),
            remote_path_edit: start,
            remote_entries: Vec::new(),
            remote_sel: HashSet::new(),
            remote_loading: false,
            local_path: local_path.clone(),
            local_path_edit: local_path,
            local_entries: Vec::new(),
            local_sel: HashSet::new(),
            local_filter: None,
            remote_filter: None,
            local_anchor: None,
            remote_anchor: None,
            focus: Side::Remote,
            sort_col: 0,
            sort_asc: true,
            tree_local: TreeState::default(),
            tree_remote: TreeState::default(),
            preview: PreviewState::default(),
            bookmarks: site.bookmarks.clone(),
        }
    }
}

#[derive(Default)]
struct TreeState {
    open: HashSet<String>,
    children: HashMap<String, Vec<String>>,
    loading: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TStatus {
    Queued,
    Active,
    Done,
    Failed,
    Cancelled,
    Conflict,
    Skipped,
}

#[derive(Clone, Copy)]
enum ConflictChoice {
    Skip,
    Replace,
    KeepBoth,
}

impl ConflictChoice {
    fn applies_to(self, transfer: &Transfer) -> bool {
        transfer
            .conflict
            .as_ref()
            .is_some_and(|conflict| match self {
                Self::Replace => conflict.destination.regular,
                Self::KeepBoth => !transfer.copy_requested,
                Self::Skip => true,
            })
    }
}

struct Transfer {
    id: u64,
    job: Job,
    status: TStatus,
    done: u64,
    speed: f64,
    error: Option<String>,
    cancel: Arc<AtomicBool>,
    started: Option<Instant>,
    retries: u8,
    conflict: Option<remote::TransferConflict>,
    replacement: Option<remote::FileDetails>,
    copy_requested: bool,
}

#[derive(Default)]
struct PreviewState {
    side: Side,
    path: String,
    name: String,
    text: String,
    truncated: bool,
    image_bytes: Option<Vec<u8>>,
    decoded: Option<egui::ColorImage>,
    texture: Option<egui::TextureHandle>,
    error: String,
    loading: bool,
    decoding: bool,
}

struct TermTab {
    id: u64,
    title: String,
    site: Site,
    local: bool,
    output: String,
    input: Option<TermInput>,
    local_term: Option<LocalTerm>,
    decoder: terminal::StreamDecoder,
    status: String,
    connected: bool,
}

impl TermTab {
    fn new(id: u64, site: Site) -> Self {
        Self {
            id,
            title: site.title().to_string(),
            site,
            local: false,
            output: String::new(),
            input: None,
            local_term: None,
            decoder: terminal::StreamDecoder::default(),
            status: "Connecting...".into(),
            connected: false,
        }
    }

    fn append(&mut self, data: &[u8]) {
        self.output.push_str(&self.decoder.push(data));
        if self.output.len() > TERM_BUFFER_LIMIT {
            let mut cut = self.output.len() - TERM_BUFFER_LIMIT;
            while cut < self.output.len() && !self.output.is_char_boundary(cut) {
                cut += 1;
            }
            self.output.drain(..cut);
        }
    }
}

struct SiteEditor {
    index: Option<usize>,
    draft: Site,
    error: String,
}

struct PasswordPrompt {
    target: u64,
    terminal: bool,
    host: String,
    user: String,
    password: String,
    save: bool,
}

struct PendingPassword {
    target: u64,
    site_name: String,
    password: String,
}

struct HostKeyUi {
    conn: u64,
    host: String,
    port: u16,
    fingerprint: String,
    changed: bool,
    reply: Option<oneshot::Sender<bool>>,
}

enum InputKind {
    NewFolder(Side),
    Rename(Side, String),
}

struct RestoreItem {
    checked: bool,
    session: SavedSession,
}

struct FileEditor {
    conn: u64,
    side: Side,
    path: String,
    text: String,
    dirty: bool,
    confirm_close: bool,
    error: String,
    loading: bool,
    truncated: bool,
    binary: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    Open,
    Upload,
    Download,
    Rename,
    Delete,
    NewFolder,
    Refresh,
    AddBookmark,
    Goto,
    View,
    CopyPath,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeMenu {
    Refresh,
    Download,
    Upload,
    Delete,
}

struct TableOut {
    clicked: Option<(String, u8)>,
    double: Option<String>,
    dragged: Option<String>,
    sorted: Option<usize>,
    menu: Option<(String, MenuAction, String)>,
}

enum Dialog {
    Delete {
        conn: u64,
        side: Side,
        paths: Vec<String>,
        label: String,
    },
    Input {
        conn: u64,
        kind: InputKind,
        value: String,
        error: String,
    },
    DeleteSite(usize),
    ImportOpenSsh {
        sites: Vec<(Site, bool)>,
        warnings: Vec<String>,
    },
    About,
    Shortcuts,
    Compare(FolderComparison),
    Settings,
    History,
    Restore(Vec<RestoreItem>),
    RenameTab(View, String),
    CloseConfirm,
}

struct FolderComparison {
    conn: u64,
    local_path: String,
    remote_path: String,
    remote: Arc<Remote>,
    state: ComparisonState,
}

enum ComparisonState {
    Loading(oneshot::Receiver<Result<Vec<ComparisonRow>, String>>),
    Ready(Vec<ComparisonRow>),
    Failed(String),
}

struct ComparisonRow {
    name: String,
    local: Option<Entry>,
    remote: Option<Entry>,
    difference: &'static str,
    selected: bool,
}

impl ComparisonRow {
    fn source(&self, direction: Direction) -> Option<&Entry> {
        let (source, target) = match direction {
            Direction::Upload => (&self.local, &self.remote),
            Direction::Download => (&self.remote, &self.local),
        };
        source
            .as_ref()
            .filter(|entry| entry.is_file && target.as_ref().is_none_or(|other| other.is_file))
    }
}

struct DragInfo {
    conn: u64,
    side: Side,
    names: Vec<String>,
}

pub struct App {
    rt: Runtime,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    sites: Vec<Site>,
    prefs: Prefs,
    conns: Vec<ConnTab>,
    terms: Vec<TermTab>,
    view: View,
    sites_sel: Option<usize>,
    editor: Option<SiteEditor>,
    dialog: Option<Dialog>,
    hostkey: Option<HostKeyUi>,
    password_prompt: Option<PasswordPrompt>,
    pending_password: Option<PendingPassword>,
    file_editor: Option<FileEditor>,
    transfers: Vec<Transfer>,
    next_conn: u64,
    next_transfer: u64,
    next_batch: u64,
    collapsed_batches: HashSet<u64>,
    batch_conflicts: HashMap<u64, ConflictChoice>,
    status: String,
    paused: bool,
    transfers_collapsed: bool,
    drag: Option<DragInfo>,
    hover_pane: Option<(u64, Side)>,
    restore_queue: Vec<PendingJob>,
    history_entries: Vec<HistoryEntry>,
    history_pending: Vec<HistoryEntry>,
    queue_dirty: bool,
    last_flush: Instant,
    export_path: String,
    export_format: String,
    allow_close: bool,
    pending_copy: Option<String>,
    accept_jobs: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let (sites, prefs, warnings) = config::load();
        if !config::exists() && !sites.is_empty() {
            let _ = config::save(&sites, &prefs);
        }
        let status = if warnings.is_empty() {
            "Ready".to_string()
        } else {
            warnings.join("  |  ")
        };
        let mut app = Self::build(sites, prefs, status);
        app.startup();
        app
    }

    fn build(sites: Vec<Site>, prefs: Prefs, status: String) -> Self {
        let rt = Runtime::new().expect("tokio runtime");
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            rt,
            tx,
            rx,
            sites,
            prefs,
            conns: Vec::new(),
            terms: Vec::new(),
            view: View::Sites,
            sites_sel: None,
            editor: None,
            dialog: None,
            hostkey: None,
            password_prompt: None,
            pending_password: None,
            file_editor: None,
            transfers: Vec::new(),
            next_conn: 1,
            next_transfer: 1,
            next_batch: 1,
            collapsed_batches: HashSet::new(),
            batch_conflicts: HashMap::new(),
            status,
            paused: false,
            transfers_collapsed: false,
            drag: None,
            hover_pane: None,
            restore_queue: Vec::new(),
            history_entries: Vec::new(),
            history_pending: Vec::new(),
            queue_dirty: false,
            last_flush: Instant::now(),
            export_path: config::home_dir()
                .join("transfer-history.json")
                .to_string_lossy()
                .into_owned(),
            export_format: "json".into(),
            allow_close: false,
            pending_copy: None,
            accept_jobs: true,
        }
    }

    /// Minimal app for headless UI tests: no config load, no session/queue restore.
    #[cfg(test)]
    pub(crate) fn test_instance() -> Self {
        Self::build(Vec::new(), Prefs::default(), "Ready".into())
    }

    fn startup(&mut self) {
        self.restore_queue = session::load_queue();
        // Remap saved IDs so all newly queued batches share one ID allocator.
        let mut batch_ids = HashMap::new();
        for job in &mut self.restore_queue {
            let id = job.batch_id.unwrap_or(self.next_batch);
            let batch_id = if job.batch_id.is_some() {
                *batch_ids.entry(id).or_insert_with(|| {
                    let next = self.next_batch;
                    self.next_batch += 1;
                    next
                })
            } else {
                self.next_batch += 1;
                id
            };
            job.batch_id = Some(batch_id);
        }
        let sessions = session::load_sessions();
        match self.prefs.session_restore.as_str() {
            "never" => session::clear_sessions(),
            "always" => self.restore_sessions(&sessions, &[]),
            _ => {
                if !sessions.is_empty() {
                    self.dialog = Some(Dialog::Restore(
                        sessions
                            .into_iter()
                            .map(|session| RestoreItem {
                                checked: true,
                                session,
                            })
                            .collect(),
                    ));
                }
            }
        }
        if !matches!(self.dialog, Some(Dialog::Restore(_))) {
            self.restore_queue_connections();
        }
    }

    fn persist(&mut self) {
        if let Err(e) = config::save(&self.sites, &self.prefs) {
            self.status = format!("Could not save config: {e:#}");
        }
    }

    fn save_state(&mut self) {
        self.flush_persistence();
        for tab in &self.conns {
            if let (Some(index), false) = (tab.site_index, tab.remote_path.is_empty()) {
                if let Some(site) = self.sites.get_mut(index) {
                    site.remote_dir = tab.remote_path.clone();
                    site.local_dir = tab.local_path.clone();
                }
            }
        }
        let sessions: Vec<SavedSession> = self
            .conns
            .iter()
            .filter(|c| !c.site_name.is_empty())
            .map(|c| SavedSession {
                site_name: c.site_name.clone(),
                title: c.title.clone(),
                remote_dir: c.remote_path.clone(),
                local_dir: c.local_path.clone(),
            })
            .collect();
        if let Err(e) = session::save_sessions(&sessions) {
            self.status = format!("Could not save sessions: {e:#}");
        }
        self.save_queue();
        self.persist();
    }

    /// Batch history and queue writes: transfers finish in bursts and each
    /// synchronous save costs milliseconds on the UI thread.
    fn flush_persistence(&mut self) {
        self.last_flush = Instant::now();
        if !self.history_pending.is_empty() {
            history::log_many(&self.history_pending);
            self.history_pending.clear();
        }
        if self.queue_dirty {
            self.save_queue();
        }
    }

    fn save_queue(&mut self) {
        let mut jobs: Vec<PendingJob> = self
            .transfers
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TStatus::Queued | TStatus::Active | TStatus::Conflict
                ) || (t.status == TStatus::Failed
                    && t.error.as_deref().is_some_and(remote::is_transient_error))
            })
            .map(|t| PendingJob {
                site_name: t.job.site_name.clone(),
                direction: match t.job.direction {
                    Direction::Download => "download".into(),
                    Direction::Upload => "upload".into(),
                },
                remote_path: t.job.remote_path.clone(),
                local_path: t.job.local_path.to_string_lossy().into_owned(),
                size: t.job.size,
                overwrite: t.job.overwrite,
                batch_id: Some(t.job.batch_id),
                resume_id: t.job.resume_id,
            })
            .collect();
        jobs.extend(self.restore_queue.iter().cloned());
        if let Err(e) = session::save_queue(&jobs) {
            self.status = format!("Could not save transfer queue: {e:#}");
        }
        self.queue_dirty = false;
    }

    fn conn_index(&self, id: u64) -> Option<usize> {
        self.conns.iter().position(|c| c.id == id)
    }

    fn term_index(&self, id: u64) -> Option<usize> {
        self.terms.iter().position(|t| t.id == id)
    }

    fn tab_exists(&self, id: u64) -> bool {
        self.conn_index(id).is_some() || self.term_index(id).is_some()
    }

    fn active_count(&self) -> usize {
        self.transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .count()
    }

    fn queued_count(&self) -> usize {
        self.transfers
            .iter()
            .filter(|t| matches!(t.status, TStatus::Queued | TStatus::Conflict))
            .count()
    }

    fn busy(&self) -> bool {
        self.conns.iter().any(|c| c.connecting || c.remote_loading)
            || self
                .transfers
                .iter()
                .any(|t| matches!(t.status, TStatus::Queued | TStatus::Active))
    }

    fn unfinished_transfers(&self) -> (usize, usize) {
        let active = self
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .count();
        let queued = self
            .transfers
            .iter()
            .filter(|t| matches!(t.status, TStatus::Queued | TStatus::Conflict))
            .count();
        (active, queued)
    }

    fn sessions_needing_exit_prompt(&self) -> usize {
        if self.prefs.session_restore == "ask" {
            self.conns.len()
        } else {
            0
        }
    }

    fn exit_confirmation_needed(&self) -> bool {
        if !self.prefs.confirm_exit {
            return false;
        }
        let (active, queued) = self.unfinished_transfers();
        active + queued > 0 || self.sessions_needing_exit_prompt() > 0
    }

    // ---------------------------------------------------------------- tabs

    fn open_site(&mut self, index: usize) {
        if self.sites[index].is_terminal() {
            self.open_terminal_site(index);
        } else {
            self.connect_site(index, None, None, None);
        }
    }

    fn connect_site(
        &mut self,
        index: usize,
        title: Option<String>,
        remote_dir: Option<String>,
        local_dir: Option<String>,
    ) -> u64 {
        let site = self.sites[index].clone();
        let id = self.next_conn;
        self.next_conn += 1;
        let local_path = local_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| expand_home(&site.local_dir));
        let local_path = if local_path.is_dir() {
            local_path
        } else {
            config::home_dir()
        };
        let mut tab = ConnTab::new(
            id,
            Some(index),
            &site,
            local_path.to_string_lossy().into_owned(),
        );
        tab.sort_col = self.prefs.sort_column;
        tab.sort_asc = self.prefs.sort_ascending;
        if let Some(title) = title {
            tab.title = title;
        }
        if let Some(remote) = remote_dir {
            tab.remote_path = remote.clone();
            tab.remote_path_edit = remote;
        }
        self.conns.push(tab);
        let idx = self.conns.len() - 1;
        self.view = View::Conn(idx);
        self.status = format!("Connecting to {}...", site.title());
        remote::spawn_connect(&self.rt.handle().clone(), self.tx.clone(), id, site);
        self.refresh_local(idx);
        self.load_local_tree_root(idx);
        id
    }

    fn open_terminal_site(&mut self, index: usize) {
        let site = self.sites[index].clone();
        let id = self.next_conn;
        self.next_conn += 1;
        self.terms.push(TermTab::new(id, site.clone()));
        let idx = self.terms.len() - 1;
        self.view = View::Term(idx);
        self.status = format!("Opening terminal to {}...", site.title());
        terminal::spawn_ssh_terminal(&self.rt.handle().clone(), self.tx.clone(), id, site);
    }

    fn open_local_terminal(&mut self) {
        let id = self.next_conn;
        self.next_conn += 1;
        let site = Site {
            name: "Local terminal".into(),
            ..Default::default()
        };
        let mut tab = TermTab::new(id, site);
        tab.local = true;
        tab.title = "Local terminal".into();
        match terminal::start_local(self.tx.clone(), id) {
            Ok(local) => {
                tab.local_term = Some(local);
                tab.status = "Connected".into();
                tab.connected = true;
                self.terms.push(tab);
                self.view = View::Term(self.terms.len() - 1);
            }
            Err(e) => self.status = format!("Local terminal: {e}"),
        }
    }

    fn close_tab(&mut self, view: View) {
        match view {
            View::Conn(index) => {
                if index >= self.conns.len() {
                    return;
                }
                let id = self.conns[index].id;
                if let Some(prompt) = self.hostkey.take_if(|p| p.conn == id) {
                    if let Some(reply) = prompt.reply {
                        let _ = reply.send(false);
                    }
                }
                if self.password_prompt.as_ref().map(|p| p.target) == Some(id) {
                    self.password_prompt = None;
                }
                if let Some(tab) = self.conns.get(index) {
                    if let (Some(site_index), false) = (tab.site_index, tab.remote_path.is_empty())
                    {
                        if let Some(site) = self.sites.get_mut(site_index) {
                            site.remote_dir = tab.remote_path.clone();
                            site.local_dir = tab.local_path.clone();
                        }
                    }
                }
                self.conns.remove(index);
                self.persist();
                self.view = match self.view {
                    View::Conn(i) if i == index => {
                        if !self.conns.is_empty() {
                            View::Conn(i.min(self.conns.len() - 1))
                        } else if !self.terms.is_empty() {
                            View::Term(0)
                        } else {
                            View::Sites
                        }
                    }
                    View::Conn(i) if i > index => View::Conn(i - 1),
                    other => other,
                };
            }
            View::Term(index) => {
                if index >= self.terms.len() {
                    return;
                }
                let id = self.terms[index].id;
                if let Some(prompt) = self.hostkey.take_if(|p| p.conn == id) {
                    if let Some(reply) = prompt.reply {
                        let _ = reply.send(false);
                    }
                }
                if self.password_prompt.as_ref().map(|p| p.target) == Some(id) {
                    self.password_prompt = None;
                }
                if let Some(tab) = self.terms.get(index) {
                    if let Some(input) = &tab.input {
                        input.close();
                    }
                }
                self.terms.remove(index);
                self.view = match self.view {
                    View::Term(i) if i == index => {
                        if !self.terms.is_empty() {
                            View::Term(i.min(self.terms.len() - 1))
                        } else if !self.conns.is_empty() {
                            View::Conn(0)
                        } else {
                            View::Sites
                        }
                    }
                    View::Term(i) if i > index => View::Term(i - 1),
                    other => other,
                };
            }
            View::Sites => {}
        }
    }

    fn close_other_tabs(&mut self, keep: View) {
        match keep {
            View::Conn(keep_idx) => {
                if keep_idx >= self.conns.len() {
                    return;
                }
                let keep = self.conns.remove(keep_idx);
                self.conns.clear();
                self.conns.push(keep);
                for tab in &self.terms {
                    if let Some(input) = &tab.input {
                        input.close();
                    }
                }
                self.terms.clear();
                self.view = View::Conn(0);
            }
            View::Term(keep_idx) => {
                if keep_idx >= self.terms.len() {
                    return;
                }
                let keep = self.terms.remove(keep_idx);
                self.terms.clear();
                self.terms.push(keep);
                for tab in &self.conns {
                    let _ = &tab.id;
                }
                self.conns.clear();
                self.view = View::Term(0);
            }
            View::Sites => {}
        }
    }

    // ------------------------------------------------------------- events

    /// Drain a bounded number of queued events; returns false when more remain.
    fn drain_events(&mut self) -> bool {
        let mut processed = 0usize;
        loop {
            if processed >= MAX_EVENTS_PER_FRAME {
                return false;
            }
            let Ok(ev) = self.rx.try_recv() else {
                return true;
            };
            processed += 1;
            match ev {
                Event::Toast(msg) => self.status = msg,
                Event::Connected { conn, remote, home } => {
                    let Some(idx) = self.conn_index(conn) else {
                        continue;
                    };
                    let tab = &mut self.conns[idx];
                    tab.remote = Some(remote.clone());
                    tab.connecting = false;
                    tab.status = "Connected".into();
                    let start = if tab.remote_path.is_empty() {
                        home
                    } else {
                        tab.remote_path.clone()
                    };
                    tab.remote_path = start.clone();
                    tab.remote_path_edit = start;
                    self.status = format!("Connected to {}", self.conns[idx].account);
                    logging::write(&format!("connected {}", self.conns[idx].account));
                    if let Some(pending) = self.pending_password.take() {
                        if pending.target == conn {
                            self.store_password(&pending.site_name, &pending.password);
                        }
                    }
                    self.refresh_remote(idx);
                    self.load_remote_tree_root(idx);
                    for t in &mut self.transfers {
                        if t.job.conn == conn && t.status != TStatus::Active {
                            t.job.remote = remote.clone();
                        }
                    }
                    self.attach_restored_jobs(idx);
                    self.pump();
                }
                Event::ConnectFailed { conn, err } => {
                    self.pending_password = None;
                    if self.hostkey.as_ref().map(|p| p.conn) == Some(conn) {
                        self.hostkey = None;
                    }
                    if let Some(idx) = self.conn_index(conn) {
                        let tab = &mut self.conns[idx];
                        tab.connecting = false;
                        tab.status = err.clone();
                        logging::write(&format!("connect failed: {err}"));
                        self.status = err;
                    }
                }
                Event::AuthRequired { conn, host, user } => {
                    if let Some(idx) = self.conn_index(conn) {
                        let tab = &mut self.conns[idx];
                        tab.connecting = false;
                        tab.status = "Authentication failed".into();
                        self.password_prompt = Some(PasswordPrompt {
                            target: conn,
                            terminal: false,
                            host,
                            user,
                            password: String::new(),
                            save: true,
                        });
                    } else if let Some(idx) = self.term_index(conn) {
                        let tab = &mut self.terms[idx];
                        tab.connected = false;
                        tab.status = "Authentication failed".into();
                        self.password_prompt = Some(PasswordPrompt {
                            target: conn,
                            terminal: true,
                            host,
                            user,
                            password: String::new(),
                            save: true,
                        });
                    }
                    self.status = "Authentication failed - enter the password again".into();
                }
                Event::HostKeyPrompt {
                    conn,
                    host,
                    port,
                    fingerprint,
                    changed,
                    reply,
                } => {
                    if !self.tab_exists(conn) {
                        let _ = reply.send(false);
                        continue;
                    }
                    self.hostkey = Some(HostKeyUi {
                        conn,
                        host,
                        port,
                        fingerprint,
                        changed,
                        reply: Some(reply),
                    });
                }
                Event::Listed { conn, path, result } => {
                    let Some(idx) = self.conn_index(conn) else {
                        continue;
                    };
                    let tab = &mut self.conns[idx];
                    if tab.remote_path != path {
                        continue;
                    }
                    tab.remote_loading = false;
                    match result {
                        Ok(mut entries) => {
                            if !self.prefs.show_hidden {
                                entries.retain(|e| !e.name.starts_with('.'));
                            }
                            sort_entries(&mut entries, tab.sort_col, tab.sort_asc);
                            retain_existing(&mut tab.remote_sel, &mut tab.remote_anchor, &entries);
                            tab.remote_entries = entries;
                        }
                        Err(e) => {
                            tab.status = e.clone();
                            self.status = e;
                        }
                    }
                }
                Event::TreeListed { conn, path, result } => {
                    let Some(idx) = self.conn_index(conn) else {
                        continue;
                    };
                    let tree = &mut self.conns[idx].tree_remote;
                    tree.loading.remove(&path);
                    match result {
                        Ok(mut children) => {
                            if !self.prefs.show_hidden {
                                children.retain(|c| !c.starts_with('.'));
                            }
                            tree.children.insert(path, children);
                        }
                        Err(e) => self.status = format!("Tree: {e}"),
                    }
                }
                Event::OpDone { conn, verb, result } => {
                    let Some(idx) = self.conn_index(conn) else {
                        continue;
                    };
                    match result {
                        Ok(()) => {
                            self.status = format!("{verb}: done");
                            if verb == "Save" {
                                if let Some(editor) = &mut self.file_editor {
                                    if editor.conn == conn {
                                        editor.dirty = false;
                                        editor.error.clear();
                                    }
                                }
                            }
                            self.refresh_remote(idx);
                            self.refresh_remote_tree(idx);
                        }
                        Err(e) => {
                            logging::write(&format!("{verb} failed: {e}"));
                            if verb == "Save" {
                                if let Some(editor) = &mut self.file_editor {
                                    if editor.conn == conn {
                                        editor.dirty = true;
                                        editor.error = e.clone();
                                    }
                                }
                            }
                            self.conns[idx].status = e.clone();
                            self.status = format!("{verb} failed: {e}");
                        }
                    }
                }
                Event::RemoteText {
                    conn,
                    path,
                    text,
                    truncated,
                    result,
                } => {
                    if let Some(editor) = &mut self.file_editor {
                        if editor.conn == conn && editor.path == path && editor.loading {
                            editor.loading = false;
                            match result {
                                Ok(()) => {
                                    editor.binary = text.as_bytes().contains(&0);
                                    editor.truncated = truncated;
                                    editor.text = text.clone();
                                    editor.dirty = false;
                                    if editor.truncated {
                                        editor.error = format!(
                                            "File is larger than {} and cannot be saved safely.",
                                            human_size(EDITOR_LIMIT as u64)
                                        );
                                    } else if editor.binary {
                                        editor.error = "Binary file: editing is read-only.".into();
                                    }
                                }
                                Err(e) => editor.error = e,
                            }
                            continue;
                        }
                    }
                    if let Some(idx) = self.conn_index(conn) {
                        let tab = &mut self.conns[idx];
                        if tab.preview.path == path {
                            tab.preview.loading = false;
                            match result {
                                Ok(()) => {
                                    tab.preview.text = text;
                                    tab.preview.truncated = truncated;
                                    tab.preview.image_bytes = None;
                                }
                                Err(e) => tab.preview.error = e,
                            }
                        }
                    }
                }
                Event::RemoteBlob {
                    conn,
                    path,
                    data,
                    result,
                } => {
                    if let Some(idx) = self.conn_index(conn) {
                        let tab = &mut self.conns[idx];
                        if tab.preview.path == path {
                            tab.preview.loading = false;
                            match result {
                                Ok(()) => {
                                    tab.preview.image_bytes = Some(data);
                                    tab.preview.text.clear();
                                    tab.preview.texture = None;
                                }
                                Err(e) => tab.preview.error = e,
                            }
                        }
                    }
                }
                Event::PreviewImage { conn, path, result } => {
                    if let Some(idx) = self.conn_index(conn) {
                        let tab = &mut self.conns[idx];
                        if tab.preview.path == path {
                            tab.preview.decoding = false;
                            tab.preview.loading = false;
                            match result {
                                Ok(image) => tab.preview.decoded = Some(image),
                                Err(e) => tab.preview.error = format!("Cannot decode image: {e}"),
                            }
                        }
                    }
                }
                Event::Enqueue(jobs) => {
                    if self.accept_jobs {
                        self.enqueue(jobs);
                    }
                }
                Event::TransferSize { id, size } => {
                    if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                        t.job.size = size;
                        self.queue_dirty = true;
                    }
                }
                Event::Progress { id, done, speed } => {
                    if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                        t.done = done;
                        t.speed = speed;
                    }
                }
                Event::Finished { id, result } => self.finish_transfer(id, result),
                Event::TransferConflict { id, conflict } => {
                    if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                        if t.cancel.load(Ordering::Relaxed) {
                            remote::discard_partial(self.rt.handle(), t.job.clone());
                            self.finish_transfer(id, Err("cancelled".into()));
                        } else {
                            t.status = TStatus::Conflict;
                            t.conflict = Some(conflict);
                            let choice = self.batch_conflicts.get(&t.job.batch_id).copied();
                            if let Some(choice) = choice.filter(|choice| choice.applies_to(t)) {
                                self.resolve_transfer_conflict(id, choice);
                            } else {
                                self.transfers_collapsed = false;
                                self.pump();
                            }
                        }
                    }
                }
                Event::TerminalOpened { term, input } => {
                    if let Some(tab) = self.terms.iter_mut().find(|t| t.id == term) {
                        tab.input = Some(input);
                        tab.status = "Connected".into();
                        tab.connected = true;
                    }
                    if let Some(pending) = self.pending_password.take() {
                        if pending.target == term {
                            self.store_password(&pending.site_name, &pending.password);
                        }
                    }
                }
                Event::TerminalOutput { term, data } => {
                    if let Some(tab) = self.terms.iter_mut().find(|t| t.id == term) {
                        tab.append(&data);
                        if let Some(input) = &tab.input {
                            for response in terminal::query_responses(&data) {
                                input.send(&response);
                            }
                        }
                        if !tab.connected {
                            tab.connected = true;
                            tab.status = "Connected".into();
                        }
                    }
                }
                Event::TerminalClosed { term, reason } => {
                    if let Some(tab) = self.terms.iter_mut().find(|t| t.id == term) {
                        tab.connected = false;
                        tab.status = reason.clone();
                        tab.input = None;
                        tab.append(format!("\n*** {reason} ***\n").as_bytes());
                    }
                }
                Event::TerminalError { term, err } => {
                    self.pending_password = None;
                    if let Some(tab) = self.terms.iter_mut().find(|t| t.id == term) {
                        tab.connected = false;
                        tab.status = err.clone();
                        tab.input = None;
                        tab.append(format!("\n*** {err} ***\n").as_bytes());
                        logging::write(&format!("terminal error: {err}"));
                        self.status = err;
                    }
                }
            }
        }
    }

    fn finish_transfer(&mut self, id: u64, result: Result<(), String>) {
        let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let cancelled = t.cancel.load(Ordering::Relaxed) && result.is_err();
        let transient = result
            .as_ref()
            .err()
            .is_some_and(|err| remote::is_transient_error(err));
        if transient && !cancelled && t.retries < 2 {
            t.status = TStatus::Queued;
            t.retries += 1;
            t.error = None;
            t.speed = 0.0;
            t.started = None;
            let conn = t.job.conn;
            let previous = t.job.remote.clone();
            if let Some(idx) = self.conn_index(conn) {
                match &self.conns[idx].remote {
                    Some(current) if Arc::ptr_eq(current, &previous) => self.reconnect(idx),
                    Some(current) => {
                        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                            t.job.remote = current.clone();
                        }
                    }
                    None => {}
                }
            }
            self.queue_dirty = true;
            self.pump();
            return;
        }
        let conn = t.job.conn;
        if let Some(current) = self
            .conns
            .iter()
            .find(|tab| tab.id == conn)
            .and_then(|tab| tab.remote.as_ref())
        {
            t.job.remote = current.clone();
        }
        let (conn, batch, entry) = {
            let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else {
                return;
            };
            t.status = match (&result, cancelled) {
                (_, true) => TStatus::Cancelled,
                _ if t.status == TStatus::Skipped => TStatus::Skipped,
                (Ok(()), _) => TStatus::Done,
                (Err(_), _) => TStatus::Failed,
            };
            if t.status == TStatus::Done {
                t.done = t.job.size;
            }
            t.error = result.err();
            t.replacement = None;
            t.conflict = None;
            let duration = t.started.map(|s| s.elapsed().as_secs_f64());
            let entry = HistoryEntry {
                timestamp: chrono::Local::now().to_rfc3339(),
                epoch: chrono::Local::now().timestamp() as f64,
                source_path: match t.job.direction {
                    Direction::Download => t.job.remote_path.clone(),
                    Direction::Upload => t.job.local_path.to_string_lossy().into_owned(),
                },
                destination_path: match t.job.direction {
                    Direction::Download => t.job.local_path.to_string_lossy().into_owned(),
                    Direction::Upload => t.job.remote_path.clone(),
                },
                direction: match t.job.direction {
                    Direction::Download => "download".into(),
                    Direction::Upload => "upload".into(),
                },
                hostname: t.job.host.clone(),
                username: t.job.user.clone(),
                file_size: t.job.size,
                status: history_status(t.status).into(),
                error_message: t.error.clone(),
                duration,
            };
            (t.job.conn, t.job.batch_id, entry)
        };
        if entry.status == "failed" {
            logging::write(&format!(
                "transfer failed: {} -> {}: {}",
                entry.source_path,
                entry.destination_path,
                entry.error_message.as_deref().unwrap_or("")
            ));
        }
        self.history_pending.push(entry);
        if self
            .transfers
            .iter()
            .any(|t| t.id == id && t.status == TStatus::Failed)
        {
            self.transfers_collapsed = false;
        }
        let error = self
            .transfers
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.error.clone());
        if let Some(e) = error {
            self.status = if cancelled {
                "Transfer cancelled".into()
            } else {
                format!("Transfer failed: {e}")
            };
        }
        if self.batch_conflicts.contains_key(&batch)
            && !self.transfers.iter().any(|t| {
                t.job.batch_id == batch
                    && matches!(
                        t.status,
                        TStatus::Queued | TStatus::Active | TStatus::Conflict
                    )
            })
        {
            self.batch_conflicts.remove(&batch);
        }
        self.pump();
        self.queue_dirty = true;
        let pending = self.transfers.iter().any(|t| {
            t.job.conn == conn
                && matches!(
                    t.status,
                    TStatus::Queued | TStatus::Active | TStatus::Conflict
                )
        });
        if !pending {
            if let Some(idx) = self.conn_index(conn) {
                self.refresh_local(idx);
                self.refresh_local_tree(idx);
                self.refresh_remote(idx);
                self.refresh_remote_tree(idx);
            }
        }
        let pending_any = self.transfers.iter().any(|t| {
            matches!(
                t.status,
                TStatus::Queued | TStatus::Active | TStatus::Conflict
            )
        });
        if !pending_any {
            // Batch finished: persist once instead of per file.
            self.flush_persistence();
            if self.prefs.clear_completed {
                self.transfers
                    .retain(|t| !matches!(t.status, TStatus::Done));
            }
        }
    }

    fn new_batch(&mut self, verb: &str, destination: &str) -> (u64, String) {
        let id = self.next_batch;
        self.next_batch += 1;
        (id, format!("{verb} → {destination}"))
    }

    fn enqueue(&mut self, jobs: Vec<Job>) {
        let had = self.transfers.iter().any(|t| {
            matches!(
                t.status,
                TStatus::Queued | TStatus::Active | TStatus::Conflict
            )
        });
        for mut job in jobs {
            job.resume_id = job.resume_id.or_else(remote::new_resume_id);
            let id = self.next_transfer;
            self.next_transfer += 1;
            self.transfers.push(Transfer {
                id,
                job,
                status: TStatus::Queued,
                done: 0,
                speed: 0.0,
                error: None,
                cancel: Arc::new(AtomicBool::new(false)),
                started: None,
                retries: 0,
                conflict: None,
                replacement: None,
                copy_requested: false,
            });
        }
        if self.prefs.focus_transfers && !had {
            self.transfers_collapsed = false;
        }
        self.save_queue();
        self.pump();
    }

    fn pump(&mut self) {
        if self.paused {
            return;
        }
        loop {
            if self.active_count() >= self.prefs.max_concurrent.max(1) {
                break;
            }
            let Some(index) = self.transfers.iter().position(|queued| {
                queued.status == TStatus::Queued
                    && self
                        .conn_index(queued.job.conn)
                        .is_none_or(|idx| self.conns[idx].remote.is_some())
                    && !self.transfers.iter().any(|active| {
                        active.status == TStatus::Active
                            && same_destination(&queued.job, &active.job)
                    })
            }) else {
                break;
            };
            let t = &mut self.transfers[index];
            t.status = TStatus::Active;
            t.started = Some(Instant::now());
            remote::spawn_transfer(
                self.rt.handle(),
                self.tx.clone(),
                t.id,
                t.job.clone(),
                t.cancel.clone(),
                t.replacement,
            );
        }
    }

    // --------------------------------------------------------- navigation

    fn navigate_local(&mut self, idx: usize, path: PathBuf) {
        let text = path.to_string_lossy().into_owned();
        let tab = &mut self.conns[idx];
        if tab.local_path != text {
            tab.local_filter = None;
        }
        tab.local_path = text.clone();
        tab.local_path_edit = text;
        tab.local_sel.clear();
        tab.local_anchor = None;
        self.refresh_local(idx);
    }

    fn refresh_local(&mut self, idx: usize) {
        let path = self.conns[idx].local_path.clone();
        let follow = self.conn_follow_symlinks(idx);
        match list_local(Path::new(&path), self.prefs.show_hidden, follow, false) {
            Ok(mut entries) => {
                let tab = &mut self.conns[idx];
                sort_entries(&mut entries, tab.sort_col, tab.sort_asc);
                retain_existing(&mut tab.local_sel, &mut tab.local_anchor, &entries);
                tab.local_entries = entries;
            }
            Err(e) => self.conns[idx].status = format!("Local: {e:#}"),
        }
    }

    fn navigate_remote(&mut self, idx: usize, path: String) {
        let tab = &mut self.conns[idx];
        if tab.remote_path != path {
            tab.remote_filter = None;
            tab.remote_entries.clear();
        }
        tab.remote_path = path.clone();
        tab.remote_path_edit = path.clone();
        tab.remote_sel.clear();
        tab.remote_anchor = None;
        self.refresh_remote(idx);
    }

    fn conn_follow_symlinks(&self, idx: usize) -> bool {
        self.prefs.follow_symlinks
            || self.conns[idx]
                .site_index
                .and_then(|i| self.sites.get(i))
                .map(|s| s.follow_symlinks)
                .unwrap_or(false)
    }

    fn refresh_remote(&mut self, idx: usize) {
        let (Some(remote), path, conn) = (
            self.conns[idx].remote.clone(),
            self.conns[idx].remote_path.clone(),
            self.conns[idx].id,
        ) else {
            return;
        };
        if path.is_empty() {
            return;
        }
        self.conns[idx].remote_loading = true;
        remote::spawn_list(
            &self.rt.handle().clone(),
            self.tx.clone(),
            conn,
            remote,
            path,
            self.conn_follow_symlinks(idx),
        );
    }

    fn load_local_tree_root(&mut self, idx: usize) {
        let root = tree_root(false);
        let follow = self.conn_follow_symlinks(idx);
        let tree = &mut self.conns[idx].tree_local;
        if !tree.children.contains_key(&root) {
            if let Ok(dirs) = list_local_dirs(Path::new(&root), self.prefs.show_hidden, follow) {
                tree.children.insert(root.clone(), dirs);
            }
        }
    }

    fn refresh_local_tree(&mut self, idx: usize) {
        self.conns[idx].tree_local.children.clear();
        self.load_local_tree_root(idx);
    }

    fn load_remote_tree_root(&mut self, idx: usize) {
        let root = tree_root(true);
        let (Some(remote), conn) = (self.conns[idx].remote.clone(), self.conns[idx].id) else {
            return;
        };
        let tree = &mut self.conns[idx].tree_remote;
        if !tree.children.contains_key(&root) && !tree.loading.contains(&root) {
            tree.loading.insert(root.clone());
            remote::spawn_tree_list(
                &self.rt.handle().clone(),
                self.tx.clone(),
                conn,
                remote,
                root,
            );
        }
    }

    fn load_remote_tree_path(&mut self, idx: usize, path: String) {
        let (Some(remote), conn) = (self.conns[idx].remote.clone(), self.conns[idx].id) else {
            return;
        };
        let tree = &mut self.conns[idx].tree_remote;
        if !tree.children.contains_key(&path) && !tree.loading.contains(&path) {
            tree.loading.insert(path.clone());
            remote::spawn_tree_list(
                &self.rt.handle().clone(),
                self.tx.clone(),
                conn,
                remote,
                path,
            );
        }
    }

    fn refresh_remote_tree(&mut self, idx: usize) {
        self.conns[idx].tree_remote.children.clear();
        self.load_remote_tree_root(idx);
        self.refresh_remote(idx);
    }

    // ------------------------------------------------------------- toolbar

    fn toolbar_action(&mut self, idx: usize, id: &str) {
        match id {
            "refresh" => match self.conns[idx].focus {
                Side::Local => self.refresh_local(idx),
                Side::Remote => self.refresh_remote(idx),
            },
            "upload" => self.upload_selection(idx),
            "download" => self.download_selection(idx),
            "new_folder" => {
                let side = self.conns[idx].focus;
                self.dialog = Some(Dialog::Input {
                    conn: self.conns[idx].id,
                    kind: InputKind::NewFolder(side),
                    value: "New folder".into(),
                    error: String::new(),
                });
            }
            "delete" => self.delete_selection(idx),
            "rename" => self.rename_selection(idx),
            "view" => self.view_selection(idx),
            _ => {}
        }
    }

    fn delete_selection(&mut self, idx: usize) {
        let side = self.conns[idx].focus;
        let names = selected_names(&self.conns[idx], side);
        if names.is_empty() {
            self.conns[idx].status = "Select a file first".into();
            return;
        }
        let paths = match side {
            Side::Local => names
                .iter()
                .map(|n| {
                    Path::new(&self.conns[idx].local_path)
                        .join(n)
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
            Side::Remote => names
                .iter()
                .map(|n| remote::remote_join(&self.conns[idx].remote_path, n))
                .collect(),
        };
        self.dialog = Some(Dialog::Delete {
            conn: self.conns[idx].id,
            side,
            paths,
            label: format!(
                "Delete {} {} item(s)?",
                names.len(),
                if side == Side::Local {
                    "local"
                } else {
                    "remote"
                }
            ),
        });
    }

    fn rename_selection(&mut self, idx: usize) {
        let side = self.conns[idx].focus;
        let names = selected_names(&self.conns[idx], side);
        if names.len() != 1 {
            self.conns[idx].status = "Rename needs exactly one item".into();
            return;
        }
        let (path, name) = match side {
            Side::Local => (
                Path::new(&self.conns[idx].local_path)
                    .join(&names[0])
                    .to_string_lossy()
                    .into_owned(),
                names[0].clone(),
            ),
            Side::Remote => (
                remote::remote_join(&self.conns[idx].remote_path, &names[0]),
                names[0].clone(),
            ),
        };
        self.dialog = Some(Dialog::Input {
            conn: self.conns[idx].id,
            kind: InputKind::Rename(side, path),
            value: name,
            error: String::new(),
        });
    }

    fn view_selection(&mut self, idx: usize) {
        let side = self.conns[idx].focus;
        let names = selected_names(&self.conns[idx], side);
        if names.len() != 1 {
            self.conns[idx].status = "View needs exactly one file".into();
            return;
        }
        if side == Side::Remote {
            let path = remote::remote_join(&self.conns[idx].remote_path, &names[0]);
            if self.conns[idx]
                .remote_entries
                .iter()
                .find(|e| e.name == names[0])
                .map(|e| e.is_dir)
                .unwrap_or(false)
            {
                self.conns[idx].status = "Cannot view a directory".into();
                return;
            }
            self.file_editor = Some(FileEditor {
                conn: self.conns[idx].id,
                side,
                path: path.clone(),
                text: String::new(),
                dirty: false,
                confirm_close: false,
                error: String::new(),
                loading: true,
                truncated: false,
                binary: false,
            });
            if let Some(remote) = self.conns[idx].remote.clone() {
                remote::spawn_preview_text(
                    &self.rt.handle().clone(),
                    self.tx.clone(),
                    self.conns[idx].id,
                    remote,
                    path,
                    EDITOR_LIMIT,
                );
            }
        } else {
            let path = Path::new(&self.conns[idx].local_path).join(&names[0]);
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let binary = text.as_bytes().contains(&0);
                    self.file_editor = Some(FileEditor {
                        conn: self.conns[idx].id,
                        side,
                        path: path.to_string_lossy().into_owned(),
                        text,
                        dirty: false,
                        confirm_close: false,
                        error: String::new(),
                        loading: false,
                        truncated: false,
                        binary,
                    });
                }
                Err(e) => self.conns[idx].status = format!("View: {e}"),
            }
        }
    }

    fn upload_selection(&mut self, idx: usize) {
        let Some(remote) = self.conns[idx].remote.clone() else {
            self.conns[idx].status = "Not connected".into();
            return;
        };
        let names = selected_names(&self.conns[idx], Side::Local);
        if names.is_empty() {
            self.conns[idx].status = "Select local files first".into();
            return;
        }
        self.start_upload(idx, remote, &names);
    }

    fn start_upload(&mut self, idx: usize, remote: Arc<Remote>, names: &[String]) {
        self.accept_jobs = true;
        let paths: Vec<PathBuf> = names
            .iter()
            .map(|n| Path::new(&self.conns[idx].local_path).join(n))
            .collect();
        self.upload_paths(idx, remote, paths);
    }

    fn upload_paths(&mut self, idx: usize, remote: Arc<Remote>, paths: Vec<PathBuf>) {
        let destination = self.conns[idx].remote_path.clone();
        let (batch_id, batch_label) = self.new_batch("Upload", &destination);
        let tab = &self.conns[idx];
        remote::spawn_upload(
            &self.rt.handle().clone(),
            self.tx.clone(),
            tab.id,
            remote,
            paths,
            tab.remote_path.clone(),
            self.prefs.overwrite,
            self.conn_follow_symlinks(idx),
            tab.site_name.clone(),
            tab.host.clone(),
            tab.user.clone(),
            batch_id,
            batch_label,
        );
    }

    fn download_selection(&mut self, idx: usize) {
        let Some(remote) = self.conns[idx].remote.clone() else {
            self.conns[idx].status = "Not connected".into();
            return;
        };
        let names = selected_names(&self.conns[idx], Side::Remote);
        if names.is_empty() {
            self.conns[idx].status = "Select remote files first".into();
            return;
        }
        self.start_download(idx, remote, &names);
    }

    fn start_download(&mut self, idx: usize, remote: Arc<Remote>, names: &[String]) {
        self.accept_jobs = true;
        let paths: Vec<String> = names
            .iter()
            .map(|n| remote::remote_join(&self.conns[idx].remote_path, n))
            .collect();
        self.download_paths(idx, remote, paths);
    }

    fn download_paths(&mut self, idx: usize, remote: Arc<Remote>, paths: Vec<String>) {
        let destination = self.conns[idx].local_path.clone();
        let (batch_id, batch_label) = self.new_batch("Download", &destination);
        let tab = &self.conns[idx];
        remote::spawn_download(
            &self.rt.handle().clone(),
            self.tx.clone(),
            tab.id,
            remote,
            paths,
            PathBuf::from(&tab.local_path),
            self.prefs.overwrite,
            self.conn_follow_symlinks(idx),
            tab.site_name.clone(),
            tab.host.clone(),
            tab.user.clone(),
            batch_id,
            batch_label,
        );
    }

    // ----------------------------------------------------------- bookmarks

    fn add_bookmark(&mut self, idx: usize, side: Side) {
        let (path, remote_side) = match side {
            Side::Local => (self.conns[idx].local_path.clone(), false),
            Side::Remote => (self.conns[idx].remote_path.clone(), true),
        };
        if path.is_empty() {
            return;
        }
        if self.conns[idx].bookmarks.iter().any(|b| b.path == path) {
            self.conns[idx].status = "Directory already bookmarked".into();
            return;
        }
        let name = if path == "/" {
            "/".to_string()
        } else {
            path.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(&path)
                .to_string()
        };
        let bookmark = Bookmark {
            name,
            path,
            remote: remote_side,
        };
        self.conns[idx].bookmarks.push(bookmark.clone());
        if let Some(site_index) = self.conns[idx].site_index {
            if let Some(site) = self.sites.get_mut(site_index) {
                if !site.bookmarks.iter().any(|b| b.path == bookmark.path) {
                    site.bookmarks.push(bookmark);
                }
            }
            self.persist();
        }
        self.status = "Bookmark added".into();
    }

    fn remove_bookmark(&mut self, idx: usize, path: &str) {
        self.conns[idx].bookmarks.retain(|b| b.path != path);
        if let Some(site_index) = self.conns[idx].site_index {
            if let Some(site) = self.sites.get_mut(site_index) {
                site.bookmarks.retain(|b| b.path != path);
            }
            self.persist();
        }
        self.status = "Bookmark removed".into();
    }

    fn store_password(&mut self, site_name: &str, password: &str) {
        if let Some(site) = self
            .sites
            .iter_mut()
            .find(|s| s.name == site_name || s.title() == site_name)
        {
            site.password = password.to_string();
            self.persist();
            self.status = "Password saved".into();
        }
    }

    // ------------------------------------------------------------- preview

    fn start_preview(&mut self, idx: usize, side: Side, name: &str) {
        if !self.prefs.preview_visible {
            return;
        }
        let (path, is_dir) = match side {
            Side::Local => {
                let path = Path::new(&self.conns[idx].local_path).join(name);
                let meta = std::fs::metadata(&path).ok();
                (
                    path.to_string_lossy().into_owned(),
                    meta.map(|m| m.is_dir()).unwrap_or(false),
                )
            }
            Side::Remote => (
                remote::remote_join(&self.conns[idx].remote_path, name),
                self.conns[idx]
                    .remote_entries
                    .iter()
                    .find(|e| e.name == name)
                    .map(|e| e.is_dir)
                    .unwrap_or(false),
            ),
        };
        if is_dir {
            return;
        }
        if !is_image(name) && !is_text(name) {
            let preview = &mut self.conns[idx].preview;
            preview.side = side;
            preview.path.clear();
            preview.name = name.to_string();
            preview.error = "No preview for this file type.".into();
            preview.loading = false;
            return;
        }
        let preview = &mut self.conns[idx].preview;
        preview.side = side;
        preview.path = path.clone();
        preview.name = name.to_string();
        preview.text.clear();
        preview.image_bytes = None;
        preview.decoded = None;
        preview.texture = None;
        preview.error.clear();
        preview.truncated = false;
        preview.loading = true;
        preview.decoding = false;

        if is_image(name) {
            match side {
                Side::Local => match std::fs::read(&path) {
                    Ok(bytes) if bytes.len() as u64 <= IMAGE_PREVIEW_LIMIT => {
                        preview.image_bytes = Some(bytes);
                        preview.loading = false;
                    }
                    Ok(_) => {
                        preview.error = "Image is too large to preview".into();
                        preview.loading = false;
                    }
                    Err(e) => {
                        preview.error = format!("{e}");
                        preview.loading = false;
                    }
                },
                Side::Remote => {
                    if let Some(remote) = self.conns[idx].remote.clone() {
                        remote::spawn_preview_blob(
                            &self.rt.handle().clone(),
                            self.tx.clone(),
                            self.conns[idx].id,
                            remote,
                            path,
                            IMAGE_PREVIEW_LIMIT,
                        );
                    }
                }
            }
        } else {
            match side {
                Side::Local => match read_text_limited(Path::new(&path), TEXT_PREVIEW_LIMIT) {
                    Ok((text, truncated)) => {
                        preview.text = text;
                        preview.truncated = truncated;
                        preview.loading = false;
                    }
                    Err(e) => {
                        preview.error = format!("{e}");
                        preview.loading = false;
                    }
                },
                Side::Remote => {
                    if let Some(remote) = self.conns[idx].remote.clone() {
                        remote::spawn_preview_text(
                            &self.rt.handle().clone(),
                            self.tx.clone(),
                            self.conns[idx].id,
                            remote,
                            path,
                            TEXT_PREVIEW_LIMIT,
                        );
                    }
                }
            }
        }
    }

    fn preview_ui(&mut self, ui: &mut egui::Ui, idx: usize) {
        // Decoding is CPU-heavy; hand the bytes to a worker once.
        let pending = self.conns[idx].preview.image_bytes.is_some()
            && self.conns[idx].preview.decoded.is_none()
            && !self.conns[idx].preview.decoding;
        if pending {
            if let Some(bytes) = self.conns[idx].preview.image_bytes.take() {
                self.conns[idx].preview.decoding = true;
                let conn = self.conns[idx].id;
                let path = self.conns[idx].preview.path.clone();
                let tx = self.tx.clone();
                self.rt.spawn_blocking(move || {
                    let result = decode_preview_image(&bytes);
                    let _ = tx.send(Event::PreviewImage { conn, path, result });
                });
            }
        }
        let name = self.conns[idx].preview.name.clone();
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Preview").strong());
            ui.label(RichText::new(&name).weak());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("x").clicked() {
                    close = true;
                }
            });
        });
        if close {
            self.prefs.preview_visible = false;
            self.persist();
        }
        let tab = &mut self.conns[idx];
        ui.separator();
        if !tab.preview.error.is_empty() {
            ui.colored_label(egui::Color32::RED, &tab.preview.error);
            return;
        }
        if tab.preview.path.is_empty() {
            ui.label(RichText::new("Select a file to preview.").small().weak());
            return;
        }
        if tab.preview.loading {
            ui.spinner();
            return;
        }
        if tab.preview.decoding && tab.preview.texture.is_none() {
            ui.spinner();
            return;
        }
        if let Some(image) = tab.preview.decoded.take() {
            tab.preview.texture = Some(ui.ctx().load_texture("preview", image, Default::default()));
        }
        if tab.preview.texture.is_some() {
            if let Some(texture) = &tab.preview.texture {
                let max = ui.available_width();
                let scale = (max / texture.size()[0] as f32).min(1.0);
                ui.image((
                    texture.id(),
                    Vec2::new(
                        texture.size()[0] as f32 * scale,
                        texture.size()[1] as f32 * scale,
                    ),
                ));
            }
            return;
        }
        egui::ScrollArea::both()
            .id_salt(("preview_scroll", idx))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(RichText::new(&tab.preview.text).monospace().size(11.0))
                        .wrap(),
                );
            });
        if tab.preview.truncated {
            ui.label(RichText::new("Preview truncated.").small().weak());
        }
    }

    // ---------------------------------------------------------------- tabs

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("New site").clicked() {
                        self.open_editor(None);
                        ui.close_menu();
                    }
                    if ui.button("Saved sites").clicked() {
                        self.view = View::Sites;
                        ui.close_menu();
                    }
                    if ui.button("Local terminal").clicked() {
                        self.open_local_terminal();
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        if self.exit_confirmation_needed() {
                            self.dialog = Some(Dialog::CloseConfirm);
                        } else {
                            self.request_close(ctx);
                        }
                        ui.close_menu();
                    }
                });
                ui.menu_button("View", |ui| {
                    let mut hidden = self.prefs.show_hidden;
                    if ui.checkbox(&mut hidden, "Show hidden files").changed() {
                        self.prefs.show_hidden = hidden;
                        self.persist();
                        for i in 0..self.conns.len() {
                            self.refresh_local(i);
                            self.conns[i].tree_local.children.clear();
                            self.conns[i].tree_local.open.clear();
                            self.load_local_tree_root(i);
                            if self.conns[i].remote.is_some() {
                                self.refresh_remote(i);
                                self.conns[i].tree_remote.children.clear();
                                self.load_remote_tree_root(i);
                            }
                        }
                    }
                    let mut preview = self.prefs.preview_visible;
                    if ui.checkbox(&mut preview, "Preview panel").changed() {
                        self.prefs.preview_visible = preview;
                        self.persist();
                        if preview {
                            if let View::Conn(idx) = self.view {
                                self.preview_current(idx);
                            }
                        }
                    }
                    let mut local_pane = self.prefs.local_pane_visible;
                    if ui.checkbox(&mut local_pane, "Show local pane").changed() {
                        self.prefs.local_pane_visible = local_pane;
                        self.persist();
                    }
                    ui.separator();
                    let mut local_tree = self.prefs.local_tree_visible;
                    if ui.checkbox(&mut local_tree, "Local tree").changed() {
                        self.prefs.local_tree_visible = local_tree;
                        self.persist();
                    }
                    let mut remote_tree = self.prefs.remote_tree_visible;
                    if ui.checkbox(&mut remote_tree, "Remote tree").changed() {
                        self.prefs.remote_tree_visible = remote_tree;
                        self.persist();
                        if remote_tree {
                            if let View::Conn(idx) = self.view {
                                self.load_remote_tree_root(idx);
                            }
                        }
                    }
                    let mut above = self.prefs.tree_position == "above";
                    if ui.checkbox(&mut above, "Tree above list").changed() {
                        self.prefs.tree_position = if above { "above" } else { "below" }.into();
                        self.persist();
                    }
                    ui.separator();
                    if ui.button("Settings...").clicked() {
                        self.dialog = Some(Dialog::Settings);
                        ui.close_menu();
                    }
                });
                ui.menu_button("Transfers", |ui| {
                    if ui.checkbox(&mut self.paused, "Pause queue").changed() && !self.paused {
                        self.pump();
                    }
                    if ui.button("History...").clicked() {
                        self.history_entries = history::load();
                        self.dialog = Some(Dialog::History);
                        ui.close_menu();
                    }
                    if ui.button("Clear finished").clicked() {
                        self.transfers.retain(|t| {
                            matches!(
                                t.status,
                                TStatus::Queued | TStatus::Active | TStatus::Conflict
                            )
                        });
                    }
                });
                ui.menu_button("Help", |ui| {
                    if ui.button("Keyboard shortcuts (F1)").clicked() {
                        self.dialog = Some(Dialog::Shortcuts);
                        ui.close_menu();
                    }
                    if ui.button("About sftpr").clicked() {
                        self.dialog = Some(Dialog::About);
                        ui.close_menu();
                    }
                });
            });

            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(self.view == View::Sites, "Sites")
                    .clicked()
                {
                    self.view = View::Sites;
                }
                let mut action: Option<(View, u8)> = None;
                let tab_menu = TabMenu::from_prefs(&self.prefs);
                for (i, tab) in self.conns.iter().enumerate() {
                    let view = View::Conn(i);
                    let resp = ui.selectable_label(self.view == view, &tab.title);
                    if resp.clicked() {
                        self.view = view;
                    }
                    if resp.double_clicked() {
                        action = Some((view, 1));
                    }
                    resp.context_menu(|ui| {
                        if tab_menu.rename && ui.button("Rename tab").clicked() {
                            action = Some((view, 1));
                            ui.close_menu();
                        }
                        if tab_menu.close && ui.button("Close tab").clicked() {
                            action = Some((view, 2));
                            ui.close_menu();
                        }
                        if tab_menu.close_others && ui.button("Close other tabs").clicked() {
                            action = Some((view, 3));
                            ui.close_menu();
                        }
                    });
                    if ui.small_button("x").on_hover_text("Close tab").clicked() {
                        action = Some((view, 2));
                    }
                }
                for (i, tab) in self.terms.iter().enumerate() {
                    let view = View::Term(i);
                    let resp = ui.selectable_label(self.view == view, format!("> {}", tab.title));
                    if resp.clicked() {
                        self.view = view;
                    }
                    if resp.double_clicked() {
                        action = Some((view, 1));
                    }
                    resp.context_menu(|ui| {
                        if tab_menu.rename && ui.button("Rename tab").clicked() {
                            action = Some((view, 1));
                            ui.close_menu();
                        }
                        if tab_menu.close && ui.button("Close tab").clicked() {
                            action = Some((view, 2));
                            ui.close_menu();
                        }
                        if tab_menu.close_others && ui.button("Close other tabs").clicked() {
                            action = Some((view, 3));
                            ui.close_menu();
                        }
                    });
                    if ui.small_button("x").on_hover_text("Close tab").clicked() {
                        action = Some((view, 2));
                    }
                }
                match action {
                    Some((view, 1)) => {
                        let title = match view {
                            View::Conn(i) => self.conns.get(i).map(|t| t.title.clone()),
                            View::Term(i) => self.terms.get(i).map(|t| t.title.clone()),
                            View::Sites => None,
                        };
                        if let Some(title) = title {
                            self.dialog = Some(Dialog::RenameTab(view, title));
                        }
                    }
                    Some((view, 2)) => self.close_tab(view),
                    Some((view, 3)) => self.close_other_tabs(view),
                    _ => {}
                }
            });
        });
    }

    // ------------------------------------------------------------- bottom

    fn bottom_panels(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.status).small());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| match self.view {
                    View::Conn(i) => {
                        let tab = &self.conns[i];
                        let path = match tab.focus {
                            Side::Local => tab.local_path.clone(),
                            Side::Remote => tab.remote_path.clone(),
                        };
                        if ui.small_button("copy path").on_hover_text(&path).clicked() {
                            ui.ctx().copy_text(path);
                        }
                        ui.label(RichText::new(format!("{}  {}", tab.account, tab.status)).small());
                    }
                    View::Term(i) => {
                        let tab = &self.terms[i];
                        ui.label(RichText::new(&tab.status).small());
                    }
                    View::Sites => {}
                });
            });
        });
        egui::TopBottomPanel::bottom("transfers")
            .resizable(true)
            .default_height(if self.transfers_collapsed {
                34.0
            } else {
                180.0
            })
            .min_height(34.0)
            .show(ctx, |ui| self.transfers_ui(ui));
    }

    fn transfers_ui(&mut self, ui: &mut egui::Ui) {
        let mut toggle = false;
        ui.horizontal(|ui| {
            let label = format!(
                "Transfers  ({} active, {} queued)",
                self.active_count(),
                self.queued_count()
            );
            if ui
                .selectable_label(!self.transfers_collapsed, label)
                .clicked()
            {
                toggle = true;
            }
            if ui
                .button(if self.paused { "Resume" } else { "Pause" })
                .clicked()
            {
                self.paused = !self.paused;
                if !self.paused {
                    self.pump();
                }
            }
            if ui.button("Stop all").clicked() {
                for t in &mut self.transfers {
                    match t.status {
                        TStatus::Queued | TStatus::Conflict => {
                            t.status = TStatus::Cancelled;
                            remote::discard_partial(self.rt.handle(), t.job.clone());
                            t.job.resume_id = remote::new_resume_id();
                        }
                        TStatus::Active => t.cancel.store(true, Ordering::Relaxed),
                        _ => {}
                    }
                }
                self.queue_dirty = true;
                self.batch_conflicts.clear();
                self.restore_queue.clear();
                self.accept_jobs = false;
                self.status = "Stopping transfers".into();
            }
            if ui.button("History").clicked() {
                self.flush_persistence();
                self.history_entries = history::load();
                self.dialog = Some(Dialog::History);
            }
            let mut concurrent = self.prefs.max_concurrent;
            ui.label("Concurrent:");
            if ui
                .add(egui::DragValue::new(&mut concurrent).range(1..=16))
                .changed()
            {
                self.prefs.max_concurrent = concurrent;
                self.persist();
                self.pump();
            }
            if ui
                .checkbox(&mut self.prefs.overwrite, "Overwrite existing files")
                .changed()
            {
                self.persist();
            }
        });
        if toggle {
            self.transfers_collapsed = !self.transfers_collapsed;
        }
        if self.transfers_collapsed {
            return;
        }
        self.overall_progress_ui(ui);
        if self.transfers.is_empty() {
            ui.label(RichText::new("No transfers yet.").small().weak());
            return;
        }
        let menu = TransferMenu::from_prefs(&self.prefs);
        let collapsed_batches = self.collapsed_batches.clone();
        let groups = transfer_groups(&self.transfers);
        let rows = transfer_rows(&groups, &collapsed_batches);
        let mut retry = None;
        let mut move_up = None;
        let mut cancel = None;
        let mut toggles = Vec::new();
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .show_rows(ui, TRANSFER_ROW_HEIGHT, rows.len(), |ui, range| {
                for &row in &rows[range] {
                    match row {
                        TransferRow::Group(group_index) => {
                            let group = &groups[group_index];
                            transfer_group_row(
                                ui,
                                &self.transfers,
                                group,
                                collapsed_batches.contains(&group.id),
                                &mut toggles,
                            );
                        }
                        TransferRow::Single(index) => transfer_row_ui(
                            ui,
                            &mut self.transfers[index],
                            menu,
                            false,
                            &mut retry,
                            &mut move_up,
                            &mut cancel,
                        ),
                        TransferRow::Child(index) => transfer_row_ui(
                            ui,
                            &mut self.transfers[index],
                            menu,
                            true,
                            &mut retry,
                            &mut move_up,
                            &mut cancel,
                        ),
                    }
                }
            });
        for id in toggles {
            if !self.collapsed_batches.insert(id) {
                self.collapsed_batches.remove(&id);
            }
        }
        if let Some(id) = cancel {
            if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                t.cancel.store(true, Ordering::Relaxed);
                if t.status == TStatus::Queued {
                    t.status = TStatus::Cancelled;
                    remote::discard_partial(self.rt.handle(), t.job.clone());
                    t.job.resume_id = remote::new_resume_id();
                    self.queue_dirty = true;
                }
            }
        }
        if let Some(id) = retry {
            self.retry_transfer(id);
            self.save_queue();
        }
        if let Some(id) = move_up {
            self.move_transfer_up(id);
        }
    }

    fn move_transfer_up(&mut self, id: u64) {
        let Some(pos) = self.transfers.iter().position(|t| t.id == id) else {
            return;
        };
        if let Some(prev) = (0..pos)
            .rev()
            .find(|&i| self.transfers[i].status == TStatus::Queued)
        {
            self.transfers.swap(pos, prev);
            self.save_queue();
        }
    }

    fn overall_progress_ui(&mut self, ui: &mut egui::Ui) {
        let total: u64 = self
            .transfers
            .iter()
            .filter(|t| t.job.size > 0)
            .map(|t| t.job.size)
            .sum();
        let done: u64 = self
            .transfers
            .iter()
            .map(|t| match t.status {
                TStatus::Done => t.job.size,
                _ => t.done.min(t.job.size),
            })
            .sum();
        let speed_sum: f64 = self
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .map(|t| t.speed)
            .sum();
        let frac = if total > 0 {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let eta = if speed_sum > 0.0 && total > done {
            format_eta((total - done) as f64 / speed_sum)
        } else {
            "--".into()
        };
        ui.add(
            egui::ProgressBar::new(frac)
                .desired_width(ui.available_width())
                .text(format!(
                    "Overall  {} / {}   {}   ETA {}",
                    human_size(done),
                    human_size(total),
                    speed(speed_sum),
                    eta
                )),
        );
        let files_done = self
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Done)
            .count();
        let files_active = self
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .count();
        let files_queued = self
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Queued)
            .count();
        let files_failed = self
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Failed)
            .count();
        let files_cancelled = self
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Cancelled)
            .count();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} done / {} file(s)",
                    files_done,
                    self.transfers.len()
                ))
                .small(),
            );
            ui.separator();
            ui.label(RichText::new(format!("{files_active} active")).small());
            ui.separator();
            ui.label(RichText::new(format!("{files_queued} queued")).small());
            if files_failed > 0 {
                ui.separator();
                ui.colored_label(
                    egui::Color32::RED,
                    RichText::new(format!("{files_failed} failed")).small(),
                );
            }
            if files_cancelled > 0 {
                ui.separator();
                ui.label(RichText::new(format!("{files_cancelled} cancelled")).small());
            }
        });
    }

    fn transfer_conflict_ui(&mut self, ctx: &egui::Context) {
        let Some(t) = self
            .transfers
            .iter()
            .find(|t| t.status == TStatus::Conflict)
        else {
            return;
        };
        let Some(conflict) = t.conflict.as_ref() else {
            return;
        };
        let destination = match t.job.direction {
            Direction::Download => t.job.local_path.display().to_string(),
            Direction::Upload => format!("{}:{}", t.job.host, t.job.remote_path),
        };
        let id = t.id;
        let batch = t.job.batch_id;
        let show_batch = !t.copy_requested
            && self.transfers.iter().any(|other| {
                other.id != id
                    && other.job.batch_id == batch
                    && matches!(
                        other.status,
                        TStatus::Queued | TStatus::Active | TStatus::Conflict
                    )
            });
        let checkbox_id = egui::Id::new(("apply_conflict_to_batch", id));
        let mut apply_to_batch = show_batch
            && ctx
                .data_mut(|data| data.get_temp::<bool>(checkbox_id))
                .unwrap_or(false);
        let mut choice = None;
        egui::Window::new("Transfer conflict")
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(format!("Destination already exists: {destination}"));
                for (label, details) in [
                    ("Source", conflict.source),
                    ("Destination", conflict.destination),
                ] {
                    let size = human_size(details.size);
                    let modified = fmt_time(details.modified);
                    ui.label(format!("{label}  {size}  {modified}"));
                }
                if !conflict.destination.regular {
                    ui.label("Replace is available only for regular files.");
                }
                if show_batch {
                    ui.checkbox(
                        &mut apply_to_batch,
                        "Apply to remaining conflicts in this batch",
                    );
                }
                ui.horizontal(|ui| {
                    if ui.button("Skip").clicked() {
                        choice = Some(ConflictChoice::Skip);
                    }
                    if ui
                        .add_enabled(conflict.destination.regular, egui::Button::new("Replace"))
                        .clicked()
                    {
                        choice = Some(ConflictChoice::Replace);
                    }
                    if ui.button("Keep both").clicked() {
                        choice = Some(ConflictChoice::KeepBoth);
                    }
                });
            });
        if let Some(choice) = choice {
            ctx.data_mut(|data| data.remove::<bool>(checkbox_id));
            let apply = show_batch && apply_to_batch;
            if apply {
                self.batch_conflicts.insert(batch, choice);
            }
            self.resolve_transfer_conflict(id, choice);
            if apply {
                let waiting: Vec<u64> = self
                    .transfers
                    .iter()
                    .filter(|t| {
                        t.job.batch_id == batch
                            && t.status == TStatus::Conflict
                            && choice.applies_to(t)
                    })
                    .map(|t| t.id)
                    .collect();
                for id in waiting {
                    self.resolve_transfer_conflict(id, choice);
                }
            }
        } else if apply_to_batch {
            ctx.data_mut(|data| data.insert_temp(checkbox_id, true));
        } else {
            ctx.data_mut(|data| data.remove::<bool>(checkbox_id));
        }
    }

    fn resolve_transfer_conflict(&mut self, id: u64, choice: ConflictChoice) {
        let Some(t) = self
            .transfers
            .iter_mut()
            .find(|t| t.id == id && t.status == TStatus::Conflict)
        else {
            return;
        };
        let Some(conflict) = t.conflict.take() else {
            return;
        };
        match choice {
            ConflictChoice::Skip => {
                t.status = TStatus::Skipped;
                remote::discard_partial(self.rt.handle(), t.job.clone());
                self.finish_transfer(id, Ok(()));
                return;
            }
            ConflictChoice::Replace => t.replacement = Some(conflict.destination),
            ConflictChoice::KeepBoth => {
                t.copy_requested = true;
                match t.job.direction {
                    Direction::Download => {
                        if let Some(name) = t.job.local_path.file_name() {
                            let copy = copy_name(name, id);
                            t.job.local_path.set_file_name(copy);
                        }
                    }
                    Direction::Upload => {
                        let name = remote::base_name(&t.job.remote_path);
                        let copy = copy_name(name.as_ref(), id);
                        t.job.remote_path = remote::remote_join(
                            &remote::remote_parent(&t.job.remote_path),
                            &copy.to_string_lossy(),
                        );
                    }
                }
            }
        }
        self.retry_transfer(id);
    }

    fn retry_transfer(&mut self, id: u64) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            if t.status != TStatus::Conflict {
                t.replacement = None;
                t.conflict = None;
            }
            t.status = TStatus::Queued;
            t.done = 0;
            t.speed = 0.0;
            t.error = None;
            t.started = None;
            t.cancel = Arc::new(AtomicBool::new(false));
            t.retries = 0;
        }
        self.queue_dirty = true;
        self.pump();
    }

    // --------------------------------------------------------------- sites

    fn sites_ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Saved sites");
        ui.horizontal(|ui| {
            if ui.button("New site").clicked() {
                self.open_editor(None);
            }
            if ui.button("Import OpenSSH").clicked() {
                self.dialog = Some(match crate::openssh::import() {
                    Ok((sites, warnings)) => Dialog::ImportOpenSsh {
                        sites: sites
                            .into_iter()
                            .filter(|site| {
                                !self.sites.iter().any(|existing| {
                                    existing.title().eq_ignore_ascii_case(&site.name)
                                })
                            })
                            .map(|site| (site, false))
                            .collect(),
                        warnings,
                    },
                    Err(err) => Dialog::ImportOpenSsh {
                        sites: Vec::new(),
                        warnings: vec![format!("{err:#}")],
                    },
                });
            }
            let selected = self.sites_sel;
            if ui
                .add_enabled(selected.is_some(), egui::Button::new("Connect"))
                .clicked()
            {
                if let Some(i) = selected {
                    self.open_site(i);
                }
            }
            if ui
                .add_enabled(selected.is_some(), egui::Button::new("Terminal"))
                .clicked()
            {
                if let Some(i) = selected {
                    self.open_terminal_site(i);
                }
            }
            if ui
                .add_enabled(selected.is_some(), egui::Button::new("Edit"))
                .clicked()
            {
                if let Some(i) = selected {
                    self.open_editor(Some(i));
                }
            }
            if ui
                .add_enabled(selected.is_some(), egui::Button::new("Duplicate"))
                .clicked()
            {
                if let Some(i) = selected {
                    let mut copy = self.sites[i].clone();
                    copy.name = format!("{} (copy)", copy.name);
                    self.sites.push(copy);
                    self.sites_sel = Some(self.sites.len() - 1);
                    self.persist();
                }
            }
            if ui
                .add_enabled(selected.is_some(), egui::Button::new("Delete"))
                .clicked()
            {
                if let Some(i) = selected {
                    self.dialog = Some(Dialog::DeleteSite(i));
                }
            }
        });
        ui.separator();
        if self.sites.is_empty() {
            ui.label("No saved sites yet. Use New site to add one.");
            return;
        }
        let mut click = None;
        let mut double = None;
        let mut menu_action: Option<(usize, u8)> = None;
        TableBuilder::new(ui)
            .striped(true)
            .sense(egui::Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(140.0))
            .column(Column::remainder().at_least(140.0))
            .column(Column::initial(140.0).at_least(80.0))
            .column(Column::initial(60.0))
            .header(22.0, |mut header| {
                header.col(|ui| {
                    ui.strong("Name");
                });
                header.col(|ui| {
                    ui.strong("Host");
                });
                header.col(|ui| {
                    ui.strong("User");
                });
                header.col(|ui| {
                    ui.strong("Port");
                });
            })
            .body(|body| {
                body.rows(22.0, self.sites.len(), |mut row| {
                    let index = row.index();
                    let site = &self.sites[index];
                    row.set_selected(self.sites_sel == Some(index));
                    row.col(|ui| {
                        ui.label(site.title());
                    });
                    row.col(|ui| {
                        ui.label(&site.host);
                    });
                    row.col(|ui| {
                        ui.label(&site.user);
                    });
                    row.col(|ui| {
                        ui.label(site.port.to_string());
                    });
                    let resp = row.response();
                    if resp.clicked() {
                        click = Some(index);
                    }
                    if resp.double_clicked() {
                        double = Some(index);
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Connect").clicked() {
                            menu_action = Some((index, 0));
                            ui.close_menu();
                        }
                        if ui.button("Open terminal").clicked() {
                            menu_action = Some((index, 1));
                            ui.close_menu();
                        }
                        if ui.button("Edit").clicked() {
                            menu_action = Some((index, 2));
                            ui.close_menu();
                        }
                        if ui.button("Duplicate").clicked() {
                            menu_action = Some((index, 3));
                            ui.close_menu();
                        }
                        if ui.button("Delete").clicked() {
                            menu_action = Some((index, 4));
                            ui.close_menu();
                        }
                    });
                });
            });
        if let Some(i) = click {
            self.sites_sel = Some(i);
        }
        if let Some(i) = double {
            self.sites_sel = Some(i);
            self.open_site(i);
        }
        if let Some((i, action)) = menu_action {
            self.sites_sel = Some(i);
            match action {
                0 => self.open_site(i),
                1 => self.open_terminal_site(i),
                2 => self.open_editor(Some(i)),
                3 => {
                    let mut copy = self.sites[i].clone();
                    copy.name = format!("{} (copy)", copy.name);
                    self.sites.push(copy);
                    self.sites_sel = Some(self.sites.len() - 1);
                    self.persist();
                }
                4 => self.dialog = Some(Dialog::DeleteSite(i)),
                _ => {}
            }
        }
    }

    fn open_editor(&mut self, index: Option<usize>) {
        let draft = match index {
            Some(i) => self.sites[i].clone(),
            None => Site {
                port: 22,
                connection_type: "SFTP Browser".into(),
                local_dir: if self.prefs.default_local_directory.is_empty() {
                    config::home_dir().to_string_lossy().into_owned()
                } else {
                    self.prefs.default_local_directory.clone()
                },
                remote_dir: self.prefs.default_remote_directory.clone(),
                ..Default::default()
            },
        };
        self.editor = Some(SiteEditor {
            index,
            draft,
            error: String::new(),
        });
    }

    // ------------------------------------------------------------- conn UI

    fn conn_ui(&mut self, ui: &mut egui::Ui, idx: usize) {
        self.hover_pane = None;
        let mut reconnect = false;
        {
            let tab = &self.conns[idx];
            ui.horizontal(|ui| {
                ui.label(RichText::new(&tab.account).strong());
                if tab.connecting {
                    ui.spinner();
                } else if tab.remote.is_none() && ui.button("Reconnect").clicked() {
                    reconnect = true;
                }
                ui.label(RichText::new(&tab.status).small().weak());
            });
        }

        if reconnect {
            self.reconnect(idx);
        }
        let mut action = None;
        let mut compare = false;
        let default_toolbar;
        let toolbar = if self.prefs.toolbar.is_empty() {
            default_toolbar = config::default_toolbar();
            default_toolbar.as_slice()
        } else {
            self.prefs.toolbar.as_slice()
        };
        ui.horizontal_wrapped(|ui| {
            for item in toolbar {
                if !item.visible {
                    continue;
                }
                let (label, tooltip) = toolbar_label(&item.id);
                if ui.button(label).on_hover_text(tooltip).clicked() {
                    action = Some(item.id.clone());
                }
            }
            if ui
                .add_enabled(
                    self.conns[idx].remote.is_some() && !self.conns[idx].remote_path.is_empty(),
                    egui::Button::new("Compare folders"),
                )
                .clicked()
            {
                compare = true;
            }
        });
        if compare {
            self.compare_folders(idx);
        }
        if let Some(id) = action {
            self.toolbar_action(idx, &id);
        }

        let preview = self.prefs.preview_visible;
        let local_visible = self.prefs.local_pane_visible;
        let reserved = if preview { 320.0 + 12.0 } else { 0.0 };
        let available = (ui.available_width() - reserved).max(240.0);
        let pane_w = if local_visible {
            ((available - 10.0) / 2.0).max(120.0)
        } else {
            available
        };
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            if local_visible {
                ui.allocate_ui_with_layout(
                    Vec2::new(pane_w, height),
                    Layout::top_down(Align::Min),
                    |ui| self.local_pane(ui, idx),
                );
                ui.separator();
            }
            let remote_w = if local_visible {
                pane_w
            } else {
                (available - 10.0).max(240.0)
            };
            ui.allocate_ui_with_layout(
                Vec2::new(remote_w, height),
                Layout::top_down(Align::Min),
                |ui| self.remote_pane(ui, idx),
            );
            if preview {
                ui.separator();
                ui.allocate_ui_with_layout(
                    Vec2::new(310.0, height),
                    Layout::top_down(Align::Min),
                    |ui| self.preview_ui(ui, idx),
                );
            }
        });

        let released = ui.input(|i| i.pointer.any_released());
        if released {
            if let (Some(drag), Some((conn, side))) = (self.drag.take(), self.hover_pane) {
                if drag.conn == conn && drag.side != side {
                    if drag.side == Side::Local {
                        if let Some(remote) = self.conns[idx].remote.clone() {
                            self.start_upload(idx, remote, &drag.names);
                        }
                    } else if let Some(remote) = self.conns[idx].remote.clone() {
                        self.start_download(idx, remote, &drag.names);
                    }
                }
            }
        }
    }

    fn local_pane(&mut self, ui: &mut egui::Ui, idx: usize) {
        let mut up = false;
        let mut tree_toggle = false;
        let mut bookmark_action: Option<Option<String>> = None;
        let mut bookmark_remove: Option<String> = None;
        let mut navigate = None;
        let tree_shown = self.prefs.local_tree_visible;
        let path_id = egui::Id::new(("local_path", self.conns[idx].id));
        let focus_path = ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::L))
            && self.conns[idx].focus == Side::Local;

        {
            let tab = &mut self.conns[idx];
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Local").strong());
                if ui.button("Up").clicked() {
                    up = true;
                }
                if ui
                    .selectable_label(tree_shown, "Tree")
                    .on_hover_text("Toggle directory tree")
                    .clicked()
                {
                    tree_toggle = true;
                }
                ui.menu_button("Bookmarks", |ui| {
                    if ui.button("Add current directory").clicked() {
                        bookmark_action = Some(None);
                        ui.close_menu();
                    }
                    if !tab.bookmarks.is_empty() {
                        ui.separator();
                        for b in tab.bookmarks.clone() {
                            let label =
                                format!("{} {}", if b.remote { "[R]" } else { "[L]" }, b.name);
                            if ui.button(label).on_hover_text(&b.path).clicked() {
                                bookmark_action = Some(Some(b.path.clone()));
                                ui.close_menu();
                            }
                        }
                    }
                    if !tab.bookmarks.is_empty() {
                        ui.separator();
                        ui.menu_button("Remove bookmark", |ui| {
                            for b in tab.bookmarks.clone() {
                                if ui.button(&b.name).clicked() {
                                    bookmark_remove = Some(b.path.clone());
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label("Path:");
                let response = ui.add(
                    egui::TextEdit::singleline(&mut tab.local_path_edit)
                        .id(path_id)
                        .desired_width(f32::INFINITY),
                );
                if focus_path {
                    response.request_focus();
                }
                if response.has_focus() {
                    tab.focus = Side::Local;
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    navigate = Some(tab.local_path_edit.clone());
                }
            });
            self.filename_filter_ui(ui, idx, Side::Local);
            if tree_shown && self.prefs.tree_position == "above" {
                self.tree_ui(ui, idx, Side::Local);
            }
            let (out, hover) = self.table_ui(ui, idx, Side::Local);
            if hover {
                self.hover_pane = Some((self.conns[idx].id, Side::Local));
            }
            if tree_shown && self.prefs.tree_position != "above" {
                self.tree_ui(ui, idx, Side::Local);
            }
            if let Some(preview) = self.preview_target(&out, Side::Local) {
                let name = preview;
                self.start_preview(idx, Side::Local, &name);
            }
            self.apply_table_out(idx, Side::Local, out);
        }

        if up {
            let path = Path::new(&self.conns[idx].local_path)
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| self.conns[idx].local_path.clone().into());
            self.navigate_local(idx, path);
        }
        if tree_toggle {
            self.prefs.local_tree_visible = !self.prefs.local_tree_visible;
            self.persist();
            if self.prefs.local_tree_visible {
                self.load_local_tree_root(idx);
            }
        }
        match bookmark_action {
            Some(None) => self.add_bookmark(idx, Side::Local),
            Some(Some(path)) => self.navigate_local(idx, PathBuf::from(path)),
            None => {}
        }
        if let Some(path) = bookmark_remove {
            self.remove_bookmark(idx, &path);
        }
        if let Some(path) = navigate {
            self.navigate_local(idx, expand_home(&path));
        }
    }

    fn remote_pane(&mut self, ui: &mut egui::Ui, idx: usize) {
        let mut up = false;
        let mut tree_toggle = false;
        let mut bookmark_action: Option<Option<String>> = None;
        let mut bookmark_remove: Option<String> = None;
        let mut navigate = None;
        let tree_shown = self.prefs.remote_tree_visible;
        let connected = self.conns[idx].remote.is_some();
        let path_id = egui::Id::new(("remote_path", self.conns[idx].id));
        let focus_path = ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::L))
            && self.conns[idx].focus == Side::Remote;

        {
            let tab = &mut self.conns[idx];
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Remote").strong());
                if ui.add_enabled(connected, egui::Button::new("Up")).clicked() {
                    up = true;
                }
                if ui
                    .add_enabled(connected, egui::SelectableLabel::new(tree_shown, "Tree"))
                    .clicked()
                {
                    tree_toggle = true;
                }
                ui.menu_button("Bookmarks", |ui| {
                    if ui.button("Add current directory").clicked() {
                        bookmark_action = Some(None);
                        ui.close_menu();
                    }
                    for b in tab.bookmarks.clone() {
                        let label = format!("{} {}", if b.remote { "[R]" } else { "[L]" }, b.name);
                        if ui.button(label).on_hover_text(&b.path).clicked() {
                            bookmark_action = Some(Some(b.path.clone()));
                            ui.close_menu();
                        }
                    }
                    if !tab.bookmarks.is_empty() {
                        ui.separator();
                        ui.menu_button("Remove bookmark", |ui| {
                            for b in tab.bookmarks.clone() {
                                if ui.button(&b.name).clicked() {
                                    bookmark_remove = Some(b.path.clone());
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label("Path:");
                let response = ui.add_enabled(
                    connected,
                    egui::TextEdit::singleline(&mut tab.remote_path_edit)
                        .id(path_id)
                        .desired_width(f32::INFINITY),
                );
                if focus_path {
                    response.request_focus();
                }
                if response.has_focus() {
                    tab.focus = Side::Remote;
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    navigate = Some(tab.remote_path_edit.clone());
                }
                if tab.remote_loading {
                    ui.spinner();
                }
            });
            self.filename_filter_ui(ui, idx, Side::Remote);
            if tree_shown && self.prefs.tree_position == "above" {
                self.tree_ui(ui, idx, Side::Remote);
            }
            let (out, hover) = self.table_ui(ui, idx, Side::Remote);
            if hover {
                self.hover_pane = Some((self.conns[idx].id, Side::Remote));
            }
            if tree_shown && self.prefs.tree_position != "above" {
                self.tree_ui(ui, idx, Side::Remote);
            }
            if let Some(preview) = self.preview_target(&out, Side::Remote) {
                let name = preview;
                self.start_preview(idx, Side::Remote, &name);
            }
            self.apply_table_out(idx, Side::Remote, out);
        }

        if up {
            let parent = remote::remote_parent(&self.conns[idx].remote_path);
            self.navigate_remote(idx, parent);
        }
        if tree_toggle {
            self.prefs.remote_tree_visible = !self.prefs.remote_tree_visible;
            self.persist();
            if self.prefs.remote_tree_visible {
                self.load_remote_tree_root(idx);
            }
        }
        match bookmark_action {
            Some(None) => self.add_bookmark(idx, Side::Remote),
            Some(Some(path)) => self.navigate_remote(idx, path),
            None => {}
        }
        if let Some(path) = bookmark_remove {
            self.remove_bookmark(idx, &path);
        }
        if let Some(path) = navigate {
            self.navigate_remote(idx, path);
        }
    }

    fn filename_filter_ui(&mut self, ui: &mut egui::Ui, idx: usize, side: Side) {
        let keyboard_available = self.dialog.is_none()
            && self.hostkey.is_none()
            && self.password_prompt.is_none()
            && self.file_editor.is_none();
        let tab = &mut self.conns[idx];
        let id = egui::Id::new(("filename_filter", tab.id, side == Side::Local));
        let active_side = if self.prefs.local_pane_visible {
            tab.focus
        } else {
            Side::Remote
        };
        let (filter, selected, anchor, label) = match side {
            Side::Local => (
                &mut tab.local_filter,
                &mut tab.local_sel,
                &mut tab.local_anchor,
                "Filter local filenames",
            ),
            Side::Remote => (
                &mut tab.remote_filter,
                &mut tab.remote_sel,
                &mut tab.remote_anchor,
                "Filter remote filenames",
            ),
        };
        let request_focus = keyboard_available
            && active_side == side
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::F));
        let escape = keyboard_available
            && filter.is_some()
            && (ui.memory(|memory| memory.has_focus(id))
                || (active_side == side && !ui.ctx().wants_keyboard_input()))
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if escape {
            *filter = None;
            ui.memory_mut(|memory| memory.surrender_focus(id));
        }
        ui.horizontal(|ui| {
            let mut focus = request_focus;
            if ui.small_button("Filter").on_hover_text(label).clicked() {
                if filter.take().is_some() {
                    ui.memory_mut(|memory| memory.surrender_focus(id));
                } else {
                    focus = true;
                }
                tab.focus = side;
            }
            if focus {
                filter.get_or_insert_with(String::new);
            }
            if let Some(text) = filter {
                let response = ui.add(
                    egui::TextEdit::singleline(text)
                        .id(id)
                        .hint_text(label)
                        .desired_width(f32::INFINITY),
                );
                if focus {
                    response.request_focus();
                }
                if focus || response.has_focus() {
                    tab.focus = side;
                }
                if response.changed() {
                    let needle = filter_needle(Some(text));
                    selected.retain(|name| filename_matches(name, &needle));
                    if anchor
                        .as_ref()
                        .is_some_and(|name| !filename_matches(name, &needle))
                    {
                        *anchor = None;
                    }
                }
            }
        });
    }

    fn table_ui(&mut self, ui: &mut egui::Ui, idx: usize, side: Side) -> (TableOut, bool) {
        let tab = &self.conns[idx];
        let (entries, selected, filter) = match side {
            Side::Local => (&tab.local_entries, &tab.local_sel, &tab.local_filter),
            Side::Remote => (&tab.remote_entries, &tab.remote_sel, &tab.remote_filter),
        };
        let needle = filter_needle(filter.as_deref());
        let empty = if side == Side::Remote && tab.remote.is_none() {
            "Not connected."
        } else if !needle.is_empty() && !entries.is_empty() {
            "No filenames match the filter."
        } else {
            "This folder is empty."
        };
        let out = entries_table(
            ui,
            entries,
            selected,
            &needle,
            empty,
            &tab.bookmarks,
            side,
            &self.prefs,
            tab.id,
            tab.sort_col,
            tab.sort_asc,
        );
        let hover = ui.rect_contains_pointer(ui.max_rect());
        (out, hover)
    }

    fn preview_target(&self, out: &TableOut, side: Side) -> Option<String> {
        if !self.prefs.preview_visible {
            return None;
        }
        if let Some((name, _)) = &out.clicked {
            return Some(name.clone());
        }
        if let Some(name) = &out.double {
            return Some(name.clone());
        }
        let _ = side;
        None
    }

    fn apply_table_out(&mut self, idx: usize, side: Side, out: TableOut) {
        let menu = out.menu;
        if let Some((name, mods)) = out.clicked {
            self.conns[idx].focus = side;
            let anchor = match side {
                Side::Local => self.conns[idx].local_anchor.clone(),
                Side::Remote => self.conns[idx].remote_anchor.clone(),
            };
            let range: Option<Vec<String>> = if mods == 2 {
                let tab = &self.conns[idx];
                let (entries, filter) = match side {
                    Side::Local => (&tab.local_entries, &tab.local_filter),
                    Side::Remote => (&tab.remote_entries, &tab.remote_filter),
                };
                anchor.and_then(|anchor| {
                    let a = entries.iter().position(|e| e.name == anchor)?;
                    let b = entries.iter().position(|e| e.name == name)?;
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    let needle = filter_needle(filter.as_deref());
                    Some(
                        entries[lo..=hi]
                            .iter()
                            .filter(|entry| filename_matches(&entry.name, &needle))
                            .map(|entry| entry.name.clone())
                            .collect(),
                    )
                })
            } else {
                None
            };
            let sel = match side {
                Side::Local => &mut self.conns[idx].local_sel,
                Side::Remote => &mut self.conns[idx].remote_sel,
            };
            if let Some(names) = range {
                sel.clear();
                sel.extend(names);
            } else if mods == 1 {
                if !sel.insert(name.clone()) {
                    sel.remove(&name);
                }
            } else {
                sel.clear();
                sel.insert(name.clone());
            }
            if mods != 2 {
                match side {
                    Side::Local => self.conns[idx].local_anchor = Some(name),
                    Side::Remote => self.conns[idx].remote_anchor = Some(name),
                }
            }
        }
        if let Some(name) = out.double {
            match side {
                Side::Local => {
                    let path = Path::new(&self.conns[idx].local_path).join(&name);
                    if path.is_dir() {
                        self.navigate_local(idx, path);
                    } else {
                        self.upload_selection(idx);
                    }
                }
                Side::Remote => {
                    let is_dir = self.conns[idx]
                        .remote_entries
                        .iter()
                        .find(|e| e.name == name)
                        .map(|e| e.is_dir)
                        .unwrap_or(false);
                    if is_dir {
                        let path = remote::remote_join(&self.conns[idx].remote_path, &name);
                        self.navigate_remote(idx, path);
                    } else {
                        self.download_selection(idx);
                    }
                }
            }
        }
        if let Some(col) = out.sorted {
            let tab = &mut self.conns[idx];
            if tab.sort_col == col {
                tab.sort_asc = !tab.sort_asc;
            } else {
                tab.sort_col = col;
                tab.sort_asc = true;
            }
            let (col, asc) = (tab.sort_col, tab.sort_asc);
            sort_entries(&mut tab.local_entries, col, asc);
            sort_entries(&mut tab.remote_entries, col, asc);
            self.prefs.sort_column = col;
            self.prefs.sort_ascending = asc;
            self.persist();
        }
        if let Some(name) = out.dragged {
            let names = {
                let sel = match side {
                    Side::Local => &self.conns[idx].local_sel,
                    Side::Remote => &self.conns[idx].remote_sel,
                };
                if sel.contains(&name) && sel.len() > 1 {
                    sel.iter().cloned().collect()
                } else {
                    vec![name]
                }
            };
            self.drag = Some(DragInfo {
                conn: self.conns[idx].id,
                side,
                names,
            });
        }
        if let Some((name, action, path)) = menu {
            match action {
                MenuAction::Open => {
                    if side == Side::Local {
                        let p = Path::new(&self.conns[idx].local_path).join(&name);
                        if p.is_dir() {
                            self.navigate_local(idx, p);
                        }
                    } else {
                        let path = remote::remote_join(&self.conns[idx].remote_path, &name);
                        self.navigate_remote(idx, path);
                    }
                }
                MenuAction::Upload => {
                    self.start_upload_idx(idx, &self.transfer_names(idx, side, &name))
                }
                MenuAction::Download => {
                    self.start_download_idx(idx, &self.transfer_names(idx, side, &name))
                }
                MenuAction::Rename => {
                    self.conns[idx].focus = side;
                    let sel = match side {
                        Side::Local => &mut self.conns[idx].local_sel,
                        Side::Remote => &mut self.conns[idx].remote_sel,
                    };
                    sel.clear();
                    sel.insert(name.clone());
                    self.rename_selection(idx);
                }
                MenuAction::Delete => {
                    self.conns[idx].focus = side;
                    let sel = match side {
                        Side::Local => &mut self.conns[idx].local_sel,
                        Side::Remote => &mut self.conns[idx].remote_sel,
                    };
                    sel.clear();
                    sel.insert(name.clone());
                    self.delete_selection(idx);
                }
                MenuAction::NewFolder => {
                    self.conns[idx].focus = side;
                    self.dialog = Some(Dialog::Input {
                        conn: self.conns[idx].id,
                        kind: InputKind::NewFolder(side),
                        value: "New folder".into(),
                        error: String::new(),
                    });
                }
                MenuAction::Refresh => match side {
                    Side::Local => self.refresh_local(idx),
                    Side::Remote => self.refresh_remote(idx),
                },
                MenuAction::AddBookmark => self.add_bookmark(idx, side),
                MenuAction::Goto => match side {
                    Side::Local => self.navigate_local(idx, PathBuf::from(path)),
                    Side::Remote => self.navigate_remote(idx, path),
                },
                MenuAction::View => {
                    self.conns[idx].focus = side;
                    let sel = match side {
                        Side::Local => &mut self.conns[idx].local_sel,
                        Side::Remote => &mut self.conns[idx].remote_sel,
                    };
                    sel.clear();
                    sel.insert(name.clone());
                    self.view_selection(idx);
                }
                MenuAction::CopyPath => {
                    let p = match side {
                        Side::Local => Path::new(&self.conns[idx].local_path)
                            .join(&name)
                            .to_string_lossy()
                            .into_owned(),
                        Side::Remote => remote::remote_join(&self.conns[idx].remote_path, &name),
                    };
                    self.pending_copy = Some(p);
                }
            }
        }
    }

    fn start_upload_idx(&mut self, idx: usize, names: &[String]) {
        if let Some(remote) = self.conns[idx].remote.clone() {
            self.start_upload(idx, remote, names);
        }
    }

    fn start_download_idx(&mut self, idx: usize, names: &[String]) {
        if let Some(remote) = self.conns[idx].remote.clone() {
            self.start_download(idx, remote, names);
        }
    }

    /// Row-menu transfer target: the whole selection when the clicked row is
    /// selected, in display order; otherwise just the clicked row.
    fn transfer_names(&self, idx: usize, side: Side, clicked: &str) -> Vec<String> {
        let tab = &self.conns[idx];
        let (selected, entries) = match side {
            Side::Local => (&tab.local_sel, &tab.local_entries),
            Side::Remote => (&tab.remote_sel, &tab.remote_entries),
        };
        if !selected.contains(clicked) {
            return vec![clicked.to_string()];
        }
        entries
            .iter()
            .filter(|e| selected.contains(&e.name))
            .map(|e| e.name.clone())
            .collect()
    }

    fn preview_current(&mut self, idx: usize) {
        let side = self.conns[idx].focus;
        let names = selected_names(&self.conns[idx], side);
        if names.len() == 1 {
            self.start_preview(idx, side, &names[0]);
        }
    }

    fn tree_ui(&mut self, ui: &mut egui::Ui, idx: usize, side: Side) {
        let root = tree_root(side == Side::Remote);
        let mut clicked = None;
        let mut load = Vec::new();
        let mut menu: Option<(String, TreeMenu)> = None;
        ui.allocate_ui(Vec2::new(ui.available_width(), 150.0), |ui| {
            egui::ScrollArea::vertical()
                .id_salt(("tree", self.conns[idx].id, side == Side::Remote))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let tree = match side {
                        Side::Local => &mut self.conns[idx].tree_local,
                        Side::Remote => &mut self.conns[idx].tree_remote,
                    };
                    tree_node(
                        ui,
                        tree,
                        &root,
                        &root,
                        0,
                        &mut clicked,
                        &mut load,
                        &mut menu,
                        &self.prefs,
                    );
                });
        });
        for path in load {
            match side {
                Side::Local => {
                    let follow = self.conn_follow_symlinks(idx);
                    if let Ok(dirs) =
                        list_local_dirs(Path::new(&path), self.prefs.show_hidden, follow)
                    {
                        self.conns[idx].tree_local.children.insert(path, dirs);
                    }
                }
                Side::Remote => self.load_remote_tree_path(idx, path),
            }
        }
        if let Some(path) = clicked {
            match side {
                Side::Local => self.navigate_local(idx, PathBuf::from(path)),
                Side::Remote => self.navigate_remote(idx, path),
            }
        }
        if let Some((path, action)) = menu {
            match action {
                TreeMenu::Refresh => match side {
                    Side::Local => {
                        self.conns[idx].tree_local.children.remove(&path);
                        let follow = self.conn_follow_symlinks(idx);
                        if let Ok(dirs) =
                            list_local_dirs(Path::new(&path), self.prefs.show_hidden, follow)
                        {
                            self.conns[idx].tree_local.children.insert(path, dirs);
                        }
                    }
                    Side::Remote => {
                        self.conns[idx].tree_remote.children.remove(&path);
                        self.load_remote_tree_path(idx, path);
                    }
                },
                TreeMenu::Download => {
                    if let Some(remote) = self.conns[idx].remote.clone() {
                        self.download_paths(idx, remote, vec![path]);
                    }
                }
                TreeMenu::Upload => {
                    if let Some(remote) = self.conns[idx].remote.clone() {
                        self.upload_paths(idx, remote, vec![PathBuf::from(path)]);
                    }
                }
                TreeMenu::Delete => {
                    self.dialog = Some(Dialog::Delete {
                        conn: self.conns[idx].id,
                        side,
                        paths: vec![path],
                        label: "Delete this directory?".into(),
                    });
                }
            }
        }
    }

    // ------------------------------------------------------------ terminals

    fn term_ui(&mut self, ui: &mut egui::Ui, idx: usize) {
        let mut close = false;
        let mut reconnect = false;
        {
            let tab = &mut self.terms[idx];
            ui.horizontal(|ui| {
                ui.label(RichText::new(&tab.title).strong());
                ui.label(RichText::new(&tab.status).small().weak());
                if tab.local {
                    if ui.button("Close shell").clicked() {
                        close = true;
                    }
                } else if !tab.connected && ui.button("Reconnect").clicked() {
                    reconnect = true;
                }
            });
            let input_id = egui::Id::new(("term_input", tab.id));
            let rect = ui.available_rect_before_wrap();
            let resp = ui.interact(rect, input_id, egui::Sense::click());
            if resp.clicked() {
                ui.memory_mut(|m| m.request_focus(input_id));
            }
            let focused = ui.memory(|m| m.has_focus(input_id));
            egui::ScrollArea::vertical()
                .id_salt(("term_scroll", tab.id))
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&tab.output).monospace().size(12.0)).wrap(),
                    );
                });
            if focused {
                for event in ui.input(|i| i.events.clone()) {
                    if let Some(bytes) = terminal_bytes(&event) {
                        if let Some(input) = &tab.input {
                            input.send(&bytes);
                        }
                    }
                }
                ui.label(RichText::new("typing...").small().weak());
            }
        }
        if close {
            if let Some(input) = &self.terms[idx].input {
                input.close();
            }
            self.terms[idx].local_term = None;
            self.close_tab(View::Term(idx));
        }
        if reconnect {
            let site = self.terms[idx].site.clone();
            let id = self.terms[idx].id;
            self.terms[idx].output.clear();
            self.terms[idx].status = "Connecting...".into();
            self.terms[idx].connected = false;
            self.terms[idx].input = None;
            terminal::spawn_ssh_terminal(&self.rt.handle().clone(), self.tx.clone(), id, site);
        }
    }

    // -------------------------------------------------------------- queues

    fn attach_restored_jobs(&mut self, idx: usize) {
        let site_name = self.conns[idx].site_name.clone();
        let Some(remote) = self.conns[idx].remote.clone() else {
            return;
        };
        let batch_label = format!("Restored → {site_name}");
        let jobs: Vec<PendingJob> = self
            .restore_queue
            .iter()
            .filter(|j| j.site_name == site_name)
            .cloned()
            .collect();
        self.restore_queue.retain(|j| j.site_name != site_name);
        if jobs.is_empty() {
            return;
        }
        let mut restored = Vec::new();
        for pending in jobs {
            let batch_id = pending
                .batch_id
                .unwrap_or_else(|| self.new_batch("Restored", &site_name).0);
            let tab = &self.conns[idx];
            let direction = if pending.direction == "upload" {
                Direction::Upload
            } else {
                Direction::Download
            };
            restored.push(Job {
                conn: tab.id,
                direction,
                remote_path: pending.remote_path,
                local_path: PathBuf::from(pending.local_path),
                size: pending.size,
                overwrite: pending.overwrite,
                site_name: tab.site_name.clone(),
                host: tab.host.clone(),
                user: tab.user.clone(),
                batch_id,
                batch_label: batch_label.clone(),
                resume_id: pending.resume_id,
                remote: remote.clone(),
            });
        }
        self.enqueue(restored);
    }

    fn restore_queue_connections(&mut self) {
        let mut names: Vec<String> = self
            .restore_queue
            .iter()
            .map(|j| j.site_name.clone())
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            if self.conns.iter().any(|c| c.site_name == name) {
                continue;
            }
            let Some(index) = self
                .sites
                .iter()
                .position(|s| s.name == name || s.title() == name)
            else {
                self.status = format!("Queued transfers for unknown site: {name}");
                self.restore_queue.retain(|j| j.site_name != name);
                continue;
            };
            self.connect_site(index, None, None, None);
        }
    }

    fn restore_sessions(&mut self, sessions: &[SavedSession], skip: &[String]) {
        for saved in sessions {
            if skip.contains(&saved.site_name) {
                continue;
            }
            let Some(index) = self
                .sites
                .iter()
                .position(|s| s.name == saved.site_name || s.title() == saved.site_name)
            else {
                continue;
            };
            self.connect_site(
                index,
                Some(saved.title.clone()).filter(|t| !t.is_empty()),
                Some(saved.remote_dir.clone()).filter(|d| !d.is_empty()),
                Some(saved.local_dir.clone()).filter(|d| !d.is_empty()),
            );
        }
    }

    // -------------------------------------------------------------- dialogs

    fn dialogs(&mut self, ctx: &egui::Context) {
        self.site_editor_ui(ctx);
        self.hostkey_ui(ctx);
        self.password_prompt_ui(ctx);
        self.file_editor_ui(ctx);
        self.dialog_ui(ctx);
    }

    fn site_editor_ui(&mut self, ctx: &egui::Context) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        egui::Window::new(if editor.index.is_some() {
            "Edit site"
        } else {
            "New site"
        })
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            egui::Grid::new("site_form")
                .num_columns(2)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut editor.draft.name);
                    ui.end_row();
                    ui.label("Host");
                    ui.text_edit_singleline(&mut editor.draft.host);
                    ui.end_row();
                    ui.label("Port");
                    ui.add(
                        egui::DragValue::new(&mut editor.draft.port)
                            .range(1..=65535)
                            .speed(1),
                    );
                    ui.end_row();
                    ui.label("User");
                    ui.text_edit_singleline(&mut editor.draft.user);
                    ui.end_row();
                    ui.label("Password");
                    ui.add(egui::TextEdit::singleline(&mut editor.draft.password).password(true));
                    ui.end_row();
                    ui.label("Key file");
                    ui.text_edit_singleline(&mut editor.draft.key_path);
                    ui.end_row();
                    ui.label("Type");
                    egui::ComboBox::from_id_salt("conn_type")
                        .selected_text(if editor.draft.is_terminal() {
                            "SSH Terminal"
                        } else {
                            "SFTP Browser"
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut editor.draft.connection_type,
                                "SFTP Browser".into(),
                                "SFTP Browser",
                            );
                            ui.selectable_value(
                                &mut editor.draft.connection_type,
                                "SSH Terminal".into(),
                                "SSH Terminal",
                            );
                        });
                    ui.end_row();
                    ui.label("SSH agent");
                    ui.checkbox(&mut editor.draft.use_agent, "Use local SSH agent");
                    ui.end_row();
                    if let Some(jump) = &editor.draft.jump {
                        ui.label("Jump host");
                        let label = format!("{}@{}:{}", jump.user, jump.host, jump.port);
                        ui.horizontal(|ui| {
                            ui.label(label);
                            if ui.small_button("Remove").clicked() {
                                editor.draft.jump = None;
                            }
                        });
                        ui.end_row();
                    }
                    ui.label("Remote dir");
                    ui.text_edit_singleline(&mut editor.draft.remote_dir);
                    ui.end_row();
                    ui.label("Local dir");
                    ui.text_edit_singleline(&mut editor.draft.local_dir);
                    ui.end_row();
                    ui.label("SSH commands");
                    ui.add(
                        egui::TextEdit::multiline(&mut editor.draft.ssh_commands)
                            .desired_rows(3)
                            .desired_width(260.0),
                    );
                    ui.end_row();
                    ui.label("Follow symlinks");
                    ui.checkbox(&mut editor.draft.follow_symlinks, "");
                    ui.end_row();
                });
            ui.label(
                RichText::new(
                    "Leave key file empty to use the password. Passwords are stored encrypted \
                     with a key in the sftpr config directory.",
                )
                .small()
                .weak(),
            );
            if !editor.draft.bookmarks.is_empty() {
                ui.separator();
                ui.label("Bookmarks");
                let mut remove = None;
                for (i, b) in editor.draft.bookmarks.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{} {}  ({})",
                            if b.remote { "[R]" } else { "[L]" },
                            b.name,
                            b.path
                        ));
                        if ui.small_button("remove").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    editor.draft.bookmarks.remove(i);
                }
            }
            if !editor.error.is_empty() {
                ui.colored_label(egui::Color32::RED, &editor.error);
            }
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    save = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if save {
            self.save_editor();
        } else if cancel || !open {
            self.editor = None;
        }
    }

    fn save_editor(&mut self) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let site = &mut editor.draft;
        site.name = site.name.trim().to_string();
        site.host = site.host.trim().to_string();
        site.user = site.user.trim().to_string();
        site.key_path = site.key_path.trim().to_string();
        if site.host.is_empty() {
            editor.error = "Host is required.".into();
            return;
        }
        if site.name.is_empty() {
            site.name = site.host.clone();
        }
        if site.port == 0 {
            site.port = 22;
        }
        if site.connection_type.is_empty() {
            site.connection_type = "SFTP Browser".into();
        }
        let site = editor.draft.clone();
        let index = editor.index;
        match index {
            Some(i) => self.sites[i] = site,
            None => self.sites.push(site),
        }
        self.editor = None;
        self.persist();
    }

    fn hostkey_ui(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.hostkey.as_mut() else {
            return;
        };
        let mut answer = None;
        let mut open = true;
        egui::Window::new("Verify host key")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                if prompt.changed {
                    ui.colored_label(
                        egui::Color32::RED,
                        "WARNING: the host key has CHANGED since it was last saved.",
                    );
                    ui.label(
                        "This can mean the server was reinstalled, or that someone is \
                         intercepting the connection. Only accept if you know why it changed.",
                    );
                } else {
                    ui.label("The authenticity of this host cannot be established.");
                }
                ui.label(format!("Host: {}:{}", prompt.host, prompt.port));
                ui.monospace(&prompt.fingerprint);
                ui.horizontal(|ui| {
                    if ui.button("Accept and save").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Reject").clicked() {
                        answer = Some(false);
                    }
                });
            });
        if let Some(accept) = answer {
            if let Some(prompt) = self.hostkey.take() {
                if let Some(reply) = prompt.reply {
                    let _ = reply.send(accept);
                }
            }
            self.status = if accept {
                "Host key accepted".into()
            } else {
                "Host key rejected".into()
            };
        } else if !open {
            if let Some(prompt) = self.hostkey.take() {
                if let Some(reply) = prompt.reply {
                    let _ = reply.send(false);
                }
            }
        }
    }

    fn password_prompt_ui(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.password_prompt.as_mut() else {
            return;
        };
        let mut open = true;
        let mut connect = false;
        let mut cancel = false;
        egui::Window::new("Authentication failed")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!("Sign in to {}@{}", prompt.user, prompt.host));
                ui.label(
                    RichText::new(
                        "The server rejected the saved credentials. Enter the password again.",
                    )
                    .small()
                    .weak(),
                );
                ui.label("Password:");
                let resp = ui.add(egui::TextEdit::singleline(&mut prompt.password).password(true));
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    connect = true;
                }
                ui.checkbox(&mut prompt.save, "Save password if the connection succeeds");
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!prompt.password.is_empty(), egui::Button::new("Connect"))
                        .clicked()
                    {
                        connect = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if connect {
            self.retry_with_password();
        } else if cancel || !open {
            self.cancel_password_prompt();
        }
    }

    fn reconnect(&mut self, idx: usize) {
        let tab = &mut self.conns[idx];
        if tab.connecting {
            return;
        }
        tab.remote = None;
        tab.remote_loading = false;
        tab.connecting = true;
        tab.status = "Reconnecting…".into();
        remote::spawn_connect(self.rt.handle(), self.tx.clone(), tab.id, tab.site.clone());
    }

    fn retry_with_password(&mut self) {
        let Some(prompt) = self.password_prompt.take() else {
            return;
        };
        let target = prompt.target;
        if prompt.terminal {
            let Some(idx) = self.term_index(target) else {
                return;
            };
            let tab = &mut self.terms[idx];
            tab.site.password = prompt.password.clone();
            tab.connected = false;
            tab.input = None;
            tab.status = "Connecting...".into();
            let site = tab.site.clone();
            let site_name = site.name.clone();
            if prompt.save {
                self.pending_password = Some(PendingPassword {
                    target,
                    site_name,
                    password: prompt.password.clone(),
                });
            }
            terminal::spawn_ssh_terminal(&self.rt.handle().clone(), self.tx.clone(), target, site);
        } else {
            let Some(idx) = self.conn_index(target) else {
                return;
            };
            let tab = &mut self.conns[idx];
            tab.site.password = prompt.password.clone();
            tab.connecting = true;
            tab.status = "Connecting...".into();
            let site = tab.site.clone();
            let site_name = site.name.clone();
            if prompt.save {
                self.pending_password = Some(PendingPassword {
                    target,
                    site_name,
                    password: prompt.password.clone(),
                });
            }
            remote::spawn_connect(&self.rt.handle().clone(), self.tx.clone(), target, site);
        }
        self.status = "Reconnecting...".into();
    }

    fn cancel_password_prompt(&mut self) {
        let Some(prompt) = self.password_prompt.take() else {
            return;
        };
        self.pending_password = None;
        if prompt.terminal {
            if let Some(tab) = self.terms.iter_mut().find(|t| t.id == prompt.target) {
                tab.status = "Authentication cancelled".into();
                tab.connected = false;
            }
        } else if let Some(tab) = self.conns.iter_mut().find(|c| c.id == prompt.target) {
            tab.status = "Authentication cancelled".into();
            tab.connecting = false;
        }
        self.status = "Authentication cancelled".into();
    }

    fn file_editor_ui(&mut self, ctx: &egui::Context) {
        let Some(editor) = self.file_editor.as_mut() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut close = false;
        egui::Window::new(format!(
            "View/Edit {}",
            editor.path.rsplit('/').next().unwrap_or(&editor.path)
        ))
        .open(&mut open)
        .default_size([700.0, 500.0])
        .show(ctx, |ui| {
            if editor.loading {
                ui.spinner();
                return;
            }
            if !editor.error.is_empty() {
                ui.colored_label(egui::Color32::RED, &editor.error);
            }
            let response = ui.add(
                egui::TextEdit::multiline(&mut editor.text)
                    .desired_width(f32::INFINITY)
                    .desired_rows(24)
                    .font(egui::TextStyle::Monospace),
            );
            if response.changed() {
                editor.dirty = true;
                editor.confirm_close = false;
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        editor.dirty && !editor.truncated && !editor.binary,
                        egui::Button::new("Save"),
                    )
                    .clicked()
                {
                    save = true;
                }
                if ui.button("Close").clicked() {
                    close = true;
                }
                if editor.dirty {
                    ui.label(RichText::new("modified").small().weak());
                }
            });
        });
        if save {
            self.save_file_editor();
        }
        if !open || close {
            let blocked = self
                .file_editor
                .as_mut()
                .map(|editor| {
                    if editor.dirty && !editor.confirm_close {
                        editor.confirm_close = true;
                        editor.error = "Unsaved changes — close again to discard.".into();
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if !blocked {
                self.file_editor = None;
            }
        }
    }

    fn save_file_editor(&mut self) {
        let Some((conn, side, path, text, readonly)) = self.file_editor.as_ref().map(|e| {
            (
                e.conn,
                e.side,
                e.path.clone(),
                e.text.clone(),
                e.truncated || e.binary,
            )
        }) else {
            return;
        };
        if readonly {
            if let Some(editor) = &mut self.file_editor {
                editor.error = "Read-only (binary or truncated file).".into();
            }
            return;
        }
        match side {
            Side::Local => {
                let result = std::fs::write(&path, &text);
                if let Some(editor) = &mut self.file_editor {
                    match result {
                        Ok(()) => {
                            editor.dirty = false;
                            self.status = "Saved".into();
                        }
                        Err(e) => editor.error = format!("{e}"),
                    }
                }
            }
            Side::Remote => {
                let Some(idx) = self.conn_index(conn) else {
                    if let Some(editor) = &mut self.file_editor {
                        editor.error = "Connection closed".into();
                    }
                    return;
                };
                let Some(remote) = self.conns[idx].remote.clone() else {
                    if let Some(editor) = &mut self.file_editor {
                        editor.error = "Not connected".into();
                    }
                    return;
                };
                remote::spawn_op(
                    &self.rt.handle().clone(),
                    self.tx.clone(),
                    conn,
                    remote,
                    Op::Write(path, text.into_bytes()),
                );
                if let Some(editor) = &mut self.file_editor {
                    editor.dirty = false;
                }
                self.status = "Saving...".into();
            }
        }
    }

    fn compare_folders(&mut self, idx: usize) {
        let tab = &self.conns[idx];
        let Some(remote) = tab.remote.clone() else {
            return;
        };
        let local_path = tab.local_path.clone();
        let remote_path = tab.remote_path.clone();
        let show_hidden = self.prefs.show_hidden;
        let follow = self.conn_follow_symlinks(idx);
        let (sender, receiver) = oneshot::channel();
        let (worker_local, worker_remote, session) =
            (local_path.clone(), remote_path.clone(), remote.clone());
        self.rt.spawn(async move {
            let result = async {
                let local = tokio::task::spawn_blocking(move || {
                    list_local(Path::new(&worker_local), show_hidden, follow, true)
                });
                let distant = remote::list_remote(&session.sftp, &worker_remote, follow);
                let (local, distant) = tokio::join!(local, distant);
                Ok(compare_entries(local??, distant?, show_hidden))
            }
            .await
            .map_err(|err: anyhow::Error| format!("{err:#}"));
            let _ = sender.send(result);
        });
        self.dialog = Some(Dialog::Compare(FolderComparison {
            conn: tab.id,
            local_path,
            remote_path,
            remote,
            state: ComparisonState::Loading(receiver),
        }));
    }

    fn folder_comparison_ui(
        &mut self,
        ctx: &egui::Context,
        comparison: &mut FolderComparison,
        open: &mut bool,
    ) {
        if let ComparisonState::Loading(receiver) = &mut comparison.state {
            match receiver.try_recv() {
                Ok(Ok(rows)) => comparison.state = ComparisonState::Ready(rows),
                Ok(Err(err)) => comparison.state = ComparisonState::Failed(err),
                Err(oneshot::error::TryRecvError::Closed) => {
                    comparison.state = ComparisonState::Failed("The comparison stopped.".into());
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }
        let tab_index = self.conn_index(comparison.conn).filter(|&idx| {
            let tab = &self.conns[idx];
            tab.local_path == comparison.local_path
                && tab.remote_path == comparison.remote_path
                && tab
                    .remote
                    .as_ref()
                    .is_some_and(|remote| Arc::ptr_eq(remote, &comparison.remote))
        });
        let mut queue = None;
        egui::Window::new("Folder comparison")
            .open(open)
            .collapsible(false)
            .default_width(840.0)
            .show(ctx, |ui| {
                ui.label(format!("Local  {}", comparison.local_path));
                ui.label(format!("Remote  {}", comparison.remote_path));
                if tab_index.is_none() {
                    ui.label(
                        "The folders or connection changed. Open a new comparison to queue files.",
                    );
                }
                match &mut comparison.state {
                    ComparisonState::Loading(_) => {
                        ui.spinner();
                    }
                    ComparisonState::Failed(err) => {
                        ui.label(format!("Could not compare folders: {err}"));
                    }
                    ComparisonState::Ready(rows) if rows.is_empty() => {
                        ui.label("No file differences found.");
                    }
                    ComparisonState::Ready(rows) => {
                        comparison_table(ui, rows);
                        ui.label(RichText::new("Modification times in UTC").small().weak());
                        ui.horizontal(|ui| {
                            for (direction, label) in [
                                (Direction::Upload, "Queue uploads"),
                                (Direction::Download, "Queue downloads"),
                            ] {
                                let available = tab_index.is_some()
                                    && rows
                                        .iter()
                                        .any(|row| row.selected && row.source(direction).is_some());
                                if ui
                                    .add_enabled(available, egui::Button::new(label))
                                    .clicked()
                                {
                                    queue = Some(direction);
                                }
                            }
                        });
                    }
                }
            });
        if let (Some(idx), Some(direction), ComparisonState::Ready(rows)) =
            (tab_index, queue, &comparison.state)
        {
            let destination = match direction {
                Direction::Upload => &comparison.remote_path,
                Direction::Download => &comparison.local_path,
            };
            let (batch_id, batch_label) = self.new_batch(
                if direction == Direction::Upload {
                    "Upload"
                } else {
                    "Download"
                },
                destination,
            );
            let tab = &self.conns[idx];
            let jobs = rows
                .iter()
                .filter_map(|row| {
                    if !row.selected {
                        return None;
                    }
                    let size = row.source(direction)?.size;
                    Some(Job {
                        conn: tab.id,
                        direction,
                        remote_path: remote::remote_join(&comparison.remote_path, &row.name),
                        local_path: Path::new(&comparison.local_path).join(&row.name),
                        size,
                        // Review any existing destination through the normal conflict dialog.
                        overwrite: false,
                        site_name: tab.site_name.clone(),
                        host: tab.host.clone(),
                        user: tab.user.clone(),
                        batch_id,
                        batch_label: batch_label.clone(),
                        resume_id: None,
                        remote: comparison.remote.clone(),
                    })
                })
                .collect();
            self.enqueue(jobs);
            *open = false;
        }
    }

    fn dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let mut action = None;
        let mut open = true;

        match &mut dialog {
            Dialog::Compare(comparison) => self.folder_comparison_ui(ctx, comparison, &mut open),
            Dialog::Delete {
                conn,
                side,
                paths,
                label,
            } => {
                egui::Window::new("Confirm delete")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label(label.as_str());
                        ui.label(RichText::new("This cannot be undone.").small().weak());
                        for p in paths.iter().take(8) {
                            ui.monospace(p);
                        }
                        if paths.len() > 8 {
                            ui.label(format!("... and {} more", paths.len() - 8));
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Delete").clicked() {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                if action == Some(0) {
                    self.confirm_delete(*conn, *side, paths.clone());
                }
            }
            Dialog::Input {
                conn,
                kind,
                value,
                error: err,
            } => {
                let mut text = value.clone();
                let error = err.clone();
                let title = match kind {
                    InputKind::NewFolder(_) => "New folder",
                    InputKind::Rename(_, _) => "Rename",
                };
                egui::Window::new(title)
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label("Name:");
                        let resp = ui.text_edit_singleline(&mut text);
                        if !error.is_empty() {
                            ui.colored_label(egui::Color32::RED, &error);
                        }
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("OK").clicked() || enter {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                *value = text.clone();
                if action == Some(0) {
                    self.apply_input(*conn, kind, &text);
                }
            }
            Dialog::ImportOpenSsh { sites, warnings } => {
                let mut import = false;
                egui::Window::new("Import OpenSSH hosts")
                    .open(&mut open)
                    .collapsible(false)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(350.0)
                            .show(ui, |ui| {
                                for warning in warnings {
                                    ui.label(&*warning);
                                }
                                if sites.is_empty() {
                                    ui.label("No new host aliases to import.");
                                }
                                for (site, selected) in sites.iter_mut() {
                                    ui.horizontal(|ui| {
                                        ui.checkbox(selected, &site.name);
                                        ui.label(format!(
                                            "{}@{}:{}",
                                            site.user, site.host, site.port
                                        ));
                                        if let Some(jump) = &site.jump {
                                            ui.label(format!("via {}", jump.host));
                                        }
                                    });
                                }
                            });
                        if ui
                            .add_enabled(
                                sites.iter().any(|(_, selected)| *selected),
                                egui::Button::new("Import selected"),
                            )
                            .clicked()
                        {
                            import = true;
                        }
                    });
                if import {
                    let index = self.sites.len();
                    self.sites.extend(
                        sites
                            .drain(..)
                            .filter_map(|(site, selected)| selected.then_some(site)),
                    );
                    self.sites_sel = Some(index);
                    self.persist();
                    open = false;
                }
            }
            Dialog::DeleteSite(index) => {
                let name = self
                    .sites
                    .get(*index)
                    .map(|s| s.title().to_string())
                    .unwrap_or_default();
                egui::Window::new("Delete site")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label(format!("Delete saved site \"{name}\"?"));
                        ui.horizontal(|ui| {
                            if ui.button("Delete").clicked() {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                if action == Some(0) && *index < self.sites.len() {
                    let removed = self.sites[*index].name.clone();
                    self.sites.remove(*index);
                    for tab in &mut self.conns {
                        if tab.site_name == removed {
                            tab.site_index = None;
                        } else if let Some(si) = tab.site_index {
                            if si > *index {
                                tab.site_index = Some(si - 1);
                            }
                        }
                    }
                    self.sites_sel = None;
                    self.persist();
                }
            }
            Dialog::RenameTab(view, value) => {
                let mut text = value.clone();
                egui::Window::new("Rename tab")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let resp = ui.text_edit_singleline(&mut text);
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("OK").clicked() || enter {
                                action = Some(0);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                *value = text.clone();
                if action == Some(0) && !text.trim().is_empty() {
                    match view {
                        View::Conn(i) => {
                            if *i < self.conns.len() {
                                self.conns[*i].title = text.trim().into();
                            }
                        }
                        View::Term(i) => {
                            if *i < self.terms.len() {
                                self.terms[*i].title = text.trim().into();
                            }
                        }
                        View::Sites => {}
                    }
                }
            }
            Dialog::Shortcuts => {
                egui::Window::new("Keyboard shortcuts")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(true)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for (key, what) in SHORTCUTS {
                                ui.horizontal(|ui| {
                                    ui.monospace(*key);
                                    ui.label(*what);
                                });
                            }
                        });
                    });
                if action.is_some() {
                    open = false;
                }
            }
            Dialog::Settings => {
                egui::Window::new("Settings")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(true)
                    .default_width(520.0)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            ui.heading("Behaviour");
                            let mut changed = false;
                            changed |= ui
                                .checkbox(
                                    &mut self.prefs.confirm_exit,
                                    "Confirm exit with open tabs/transfers",
                                )
                                .changed();
                            changed |= ui
                                .checkbox(
                                    &mut self.prefs.clear_completed,
                                    "Clear completed transfers automatically",
                                )
                                .changed();
                            changed |= ui
                                .checkbox(
                                    &mut self.prefs.focus_transfers,
                                    "Show transfers when they start",
                                )
                                .changed();
                            changed |= ui
                                .checkbox(
                                    &mut self.prefs.follow_symlinks,
                                    "Follow symlinks when listing",
                                )
                                .changed();
                            ui.horizontal(|ui| {
                                ui.label("Session restore");
                                egui::ComboBox::from_id_salt("session_restore")
                                    .selected_text(&self.prefs.session_restore)
                                    .show_ui(ui, |ui| {
                                        for mode in ["ask", "always", "never"] {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut self.prefs.session_restore,
                                                    mode.to_string(),
                                                    mode,
                                                )
                                                .changed();
                                        }
                                    });
                            });
                            ui.horizontal(|ui| {
                                ui.label("Tree position");
                                egui::ComboBox::from_id_salt("tree_position")
                                    .selected_text(&self.prefs.tree_position)
                                    .show_ui(ui, |ui| {
                                        for pos in ["above", "below"] {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut self.prefs.tree_position,
                                                    pos.to_string(),
                                                    pos,
                                                )
                                                .changed();
                                        }
                                    });
                            });
                            if ui
                                .add(
                                    egui::DragValue::new(&mut self.prefs.max_concurrent)
                                        .range(1..=16)
                                        .prefix("Concurrent transfers: "),
                                )
                                .changed()
                            {
                                changed = true;
                            }

                            ui.separator();
                            ui.heading("Toolbar");
                            let mut toolbar = self.prefs.toolbar();
                            let mut toolbar_changed = false;
                            let mut remove = None;
                            let toolbar_len = toolbar.len();
                            for (i, item) in toolbar.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    toolbar_changed |= ui.checkbox(&mut item.visible, "").changed();
                                    let (label, _) = toolbar_label(&item.id);
                                    ui.label(label);
                                    if ui.small_button("Up").clicked() && i > 0 {
                                        remove = Some((i, i - 1));
                                    }
                                    if ui.small_button("Down").clicked() && i + 1 < toolbar_len {
                                        remove = Some((i, i + 1));
                                    }
                                });
                            }
                            if let Some((a, b)) = remove {
                                toolbar.swap(a, b);
                                toolbar_changed = true;
                            }
                            if ui.button("Reset toolbar").clicked() {
                                toolbar = config::default_toolbar();
                                toolbar_changed = true;
                            }
                            if toolbar_changed {
                                self.prefs.toolbar = toolbar;
                                changed = true;
                            }

                            ui.separator();
                            ui.heading("Context menu items");
                            for (id, label) in MENU_ITEMS {
                                let mut visible = self.prefs.menu_visible(id);
                                if ui.checkbox(&mut visible, *label).changed() {
                                    if visible {
                                        self.prefs.hidden_menu.retain(|h| h != id);
                                    } else if !self.prefs.hidden_menu.iter().any(|h| h == id) {
                                        self.prefs.hidden_menu.push(id.to_string());
                                    }
                                    changed = true;
                                }
                            }
                            if changed {
                                self.persist();
                                self.pump();
                            }
                        });
                    });
            }
            Dialog::History => {
                egui::Window::new("Transfer history")
                    .open(&mut open)
                    .default_size([760.0, 440.0])
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Refresh").clicked() {
                                self.flush_persistence();
                                self.history_entries = history::load();
                            }
                            if ui.button("Clear").clicked() {
                                self.history_pending.clear();
                                history::clear();
                                self.history_entries.clear();
                            }
                            ui.label("Export to:");
                            ui.text_edit_singleline(&mut self.export_path);
                            egui::ComboBox::from_id_salt("export_format")
                                .selected_text(&self.export_format)
                                .show_ui(ui, |ui| {
                                    for f in ["json", "csv", "txt"] {
                                        ui.selectable_value(
                                            &mut self.export_format,
                                            f.to_string(),
                                            f,
                                        );
                                    }
                                });
                            if ui.button("Export").clicked() {
                                self.flush_persistence();
                                match history::export(
                                    std::path::Path::new(&self.export_path),
                                    &self.export_format,
                                ) {
                                    Ok(n) => {
                                        self.status = format!("Exported {n} history entries");
                                    }
                                    Err(e) => self.status = format!("Export failed: {e:#}"),
                                }
                            }
                        });
                        ui.separator();
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            egui::Grid::new("history_grid")
                                .striped(true)
                                .num_columns(5)
                                .show(ui, |ui| {
                                    for heading in ["Time", "Direction", "Size", "Status", "Path"] {
                                        ui.strong(heading);
                                    }
                                    ui.end_row();
                                    for e in &self.history_entries {
                                        ui.label(&e.timestamp);
                                        ui.label(&e.direction);
                                        ui.label(human_size(e.file_size));
                                        ui.label(&e.status);
                                        ui.label(format!(
                                            "{} -> {}",
                                            e.source_path, e.destination_path
                                        ));
                                        ui.end_row();
                                    }
                                });
                        });
                    });
            }
            Dialog::Restore(items) => {
                egui::Window::new("Restore sessions")
                    .open(&mut open)
                    .collapsible(false)
                    .show(ctx, |ui| {
                        ui.label(format!(
                            "Found {} saved session(s). Select sessions to restore:",
                            items.len()
                        ));
                        for item in items.iter_mut() {
                            let label =
                                format!("{}  {}", item.session.site_name, item.session.remote_dir);
                            ui.checkbox(&mut item.checked, label);
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Restore selected").clicked() {
                                action = Some(0);
                            }
                            if ui.button("Skip").clicked() {
                                action = Some(1);
                            }
                        });
                    });
                if let Some(choice) = action {
                    let selected: Vec<SavedSession> = items
                        .iter()
                        .filter(|i| i.checked)
                        .map(|i| i.session.clone())
                        .collect();
                    session::clear_sessions();
                    if choice == 0 {
                        self.restore_sessions(&selected, &[]);
                    }
                    self.restore_queue_connections();
                    self.save_queue();
                }
            }
            Dialog::CloseConfirm => {
                let (active, queued) = self.unfinished_transfers();
                let sessions = self.sessions_needing_exit_prompt();
                egui::Window::new("Quit sftpr?")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        if active + queued > 0 {
                            ui.label(format!(
                                "{} transfer(s) are still unfinished ({active} active, {queued} queued).",
                                active + queued
                            ));
                            if queued > 0 {
                                ui.label("Queued transfers will be saved and restored next launch.");
                            }
                            if active > 0 {
                                ui.label("Active transfers will be saved and resumed from valid checkpoints next launch.");
                            }
                        }
                        if sessions > 0 {
                            ui.label(format!("{sessions} open SFTP session(s)."));
                            ui.label("Sessions will be saved for restore next launch.");
                        }
                        if active + queued == 0 && sessions == 0 {
                            ui.label("All transfers are finished.");
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Quit").clicked() {
                                self.save_state();
                                self.allow_close = true;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(1);
                            }
                        });
                    });
            }
            Dialog::About => {
                egui::Window::new("About sftpr")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.heading("sftpr");
                        ui.label(concat!("Version ", env!("CARGO_PKG_VERSION")));
                        ui.label("A Rust SFTP client in the spirit of the sftpplus Python client.");
                        ui.label("SSH/SFTP: russh + russh-sftp. GUI: egui.");
                        ui.label(
                            RichText::new(
                                "Supports SFTP browsing, transfers, SSH/local terminals, preview, \
                                 bookmarks, tree view, transfer history and session restore.",
                            )
                            .small()
                            .weak(),
                        );
                        if ui.button("Close").clicked() {
                            action = Some(1);
                        }
                    });
            }
        }

        if !open && matches!(dialog, Dialog::Restore(_)) {
            session::clear_sessions();
            self.restore_queue_connections();
        }
        if action.is_none() && open {
            self.dialog = Some(dialog);
        }
    }

    fn confirm_delete(&mut self, conn: u64, side: Side, paths: Vec<String>) {
        match side {
            Side::Remote => {
                let Some(remote) = self
                    .conn_index(conn)
                    .and_then(|i| self.conns[i].remote.clone())
                else {
                    return;
                };
                remote::spawn_op(
                    &self.rt.handle().clone(),
                    self.tx.clone(),
                    conn,
                    remote,
                    Op::Delete(paths),
                );
            }
            Side::Local => {
                let mut failures = Vec::new();
                for path in paths {
                    let path = Path::new(&path);
                    let result = match std::fs::symlink_metadata(path) {
                        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                            std::fs::remove_dir_all(path)
                        }
                        _ => std::fs::remove_file(path),
                    };
                    if let Err(e) = result {
                        failures.push(format!("{}: {e}", path.display()));
                    }
                }
                if failures.is_empty() {
                    self.status = "Delete: done".into();
                } else {
                    self.status = format!("Delete failed: {}", failures.join("; "));
                }
                if let Some(idx) = self.conn_index(conn) {
                    self.refresh_local(idx);
                    self.refresh_local_tree(idx);
                }
            }
        }
    }

    fn apply_input(&mut self, conn: u64, kind: &InputKind, value: &str) {
        let name = value.trim();
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            self.dialog = Some(Dialog::Input {
                conn,
                kind: match kind {
                    InputKind::NewFolder(side) => InputKind::NewFolder(*side),
                    InputKind::Rename(side, old) => InputKind::Rename(*side, old.clone()),
                },
                value: value.to_string(),
                error: "Enter a file name without slashes.".into(),
            });
            return;
        }
        let Some(idx) = self.conn_index(conn) else {
            return;
        };
        match kind {
            InputKind::NewFolder(side) => match side {
                Side::Local => {
                    let path = Path::new(&self.conns[idx].local_path).join(name);
                    match std::fs::create_dir(&path) {
                        Ok(()) => {
                            self.status = "Create folder: done".into();
                            self.refresh_local(idx);
                            self.refresh_local_tree(idx);
                        }
                        Err(e) => self.conns[idx].status = format!("Create folder: {e}"),
                    }
                }
                Side::Remote => {
                    let Some(remote) = self.conns[idx].remote.clone() else {
                        return;
                    };
                    let path = remote::remote_join(&self.conns[idx].remote_path, name);
                    remote::spawn_op(
                        &self.rt.handle().clone(),
                        self.tx.clone(),
                        conn,
                        remote,
                        Op::Mkdir(path),
                    );
                }
            },
            InputKind::Rename(side, old) => match side {
                Side::Local => {
                    let old = PathBuf::from(old);
                    let Some(parent) = old.parent() else {
                        return;
                    };
                    let new = parent.join(name);
                    if new.exists() {
                        self.conns[idx].status = "Rename: destination exists".into();
                        return;
                    }
                    match std::fs::rename(&old, &new) {
                        Ok(()) => {
                            self.status = "Rename: done".into();
                            self.refresh_local(idx);
                            self.refresh_local_tree(idx);
                        }
                        Err(e) => self.conns[idx].status = format!("Rename: {e}"),
                    }
                }
                Side::Remote => {
                    let Some(remote) = self.conns[idx].remote.clone() else {
                        return;
                    };
                    let new = remote::remote_join(&remote::remote_parent(old), name);
                    remote::spawn_op(
                        &self.rt.handle().clone(),
                        self.tx.clone(),
                        conn,
                        remote,
                        Op::Rename(old.clone(), new),
                    );
                }
            },
        }
    }

    // ----------------------------------------------------------- shortcuts

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let input = |key: egui::Key| ctx.input(|i| i.key_pressed(key));
        let ctrl = ctx.input(|i| i.modifiers.ctrl);
        let shift = ctx.input(|i| i.modifiers.shift);

        // Terminals own their keystrokes, including Ctrl+W and F1.
        if matches!(self.view, View::Term(_)) {
            return;
        }
        if input(egui::Key::F1) {
            self.dialog = Some(Dialog::Shortcuts);
            return;
        }
        if ctrl && input(egui::Key::W) {
            self.close_tab(self.view);
            return;
        }
        if input(egui::Key::F5) || (ctrl && input(egui::Key::R)) {
            if let View::Conn(idx) = self.view {
                match self.conns[idx].focus {
                    Side::Local => self.refresh_local(idx),
                    Side::Remote => self.refresh_remote(idx),
                }
            }
            return;
        }
        if ctrl && shift && input(egui::Key::N) {
            if let View::Conn(idx) = self.view {
                let side = self.conns[idx].focus;
                self.dialog = Some(Dialog::Input {
                    conn: self.conns[idx].id,
                    kind: InputKind::NewFolder(side),
                    value: "New folder".into(),
                    error: String::new(),
                });
            }
            return;
        }
        if ctrl && input(egui::Key::N) {
            self.view = View::Sites;
            self.open_editor(None);
            return;
        }
        if ctrl && input(egui::Key::P) {
            self.prefs.preview_visible = !self.prefs.preview_visible;
            self.persist();
            if self.prefs.preview_visible {
                if let View::Conn(idx) = self.view {
                    self.preview_current(idx);
                }
            }
            return;
        }
        if ctrl && input(egui::Key::B) {
            if let View::Conn(idx) = self.view {
                let side = self.conns[idx].focus;
                self.add_bookmark(idx, side);
            }
            return;
        }
        if ctrl && input(egui::Key::T) {
            self.transfers_collapsed = false;
            return;
        }
        if ctrl && shift && input(egui::Key::T) {
            self.dialog = Some(Dialog::Settings);
            return;
        }
        if ctrl && input(egui::Key::Enter) {
            if let View::Conn(idx) = self.view {
                self.view_selection(idx);
            }
            return;
        }
        if ctrl && input(egui::Key::U) || input(egui::Key::F7) {
            if let View::Conn(idx) = self.view {
                self.upload_selection(idx);
            }
            return;
        }
        if ctrl && input(egui::Key::D) || input(egui::Key::F6) {
            if let View::Conn(idx) = self.view {
                self.download_selection(idx);
            }
            return;
        }
        let View::Conn(idx) = self.view else {
            return;
        };
        if input(egui::Key::F2) {
            self.rename_selection(idx);
        } else if input(egui::Key::Delete) {
            self.delete_selection(idx);
        } else if input(egui::Key::Backspace) {
            match self.conns[idx].focus {
                Side::Local => {
                    if let Some(parent) = Path::new(&self.conns[idx].local_path).parent() {
                        let parent = parent.to_path_buf();
                        self.navigate_local(idx, parent);
                    }
                }
                Side::Remote => {
                    let parent = remote::remote_parent(&self.conns[idx].remote_path);
                    self.navigate_remote(idx, parent);
                }
            }
        }
    }

    // --------------------------------------------------------------- close

    fn request_close(&mut self, ctx: &egui::Context) {
        self.save_state();
        self.allow_close = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_state();
    }
}

impl App {
    pub(crate) fn ui(&mut self, ctx: &egui::Context) {
        if !self.drain_events() {
            ctx.request_repaint();
        }
        if self.last_flush.elapsed() >= Duration::from_secs(1) {
            self.flush_persistence();
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            if self.exit_confirmation_needed() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if !matches!(self.dialog, Some(Dialog::CloseConfirm)) {
                    self.dialog = Some(Dialog::CloseConfirm);
                }
            } else {
                self.save_state();
                self.allow_close = true;
            }
        }
        self.shortcuts(ctx);
        self.top_bar(ctx);
        self.bottom_panels(ctx);
        if let Some(text) = self.pending_copy.take() {
            ctx.copy_text(text);
        }
        egui::CentralPanel::default().show(ctx, |ui| match self.view {
            View::Sites => self.sites_ui(ui),
            View::Conn(idx) => {
                if idx < self.conns.len() {
                    self.conn_ui(ui, idx)
                }
            }
            View::Term(idx) => {
                if idx < self.terms.len() {
                    self.term_ui(ui, idx)
                }
            }
        });
        self.dialogs(ctx);
        if self.dialog.is_none() {
            self.transfer_conflict_ui(ctx);
        }
        if self.busy() || self.terms.iter().any(|t| t.connected) {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.save_state();
    }
}

// ---------------------------------------------------------------- helpers

#[derive(Clone, Copy)]
struct TabMenu {
    rename: bool,
    close: bool,
    close_others: bool,
}

impl TabMenu {
    fn from_prefs(prefs: &Prefs) -> Self {
        Self {
            rename: prefs.menu_visible("tab_rename"),
            close: prefs.menu_visible("tab_close"),
            close_others: prefs.menu_visible("tab_close_others"),
        }
    }
}

#[derive(Clone, Copy)]
struct TransferMenu {
    retry: bool,
    priority: bool,
    cancel: bool,
}

impl TransferMenu {
    fn from_prefs(prefs: &Prefs) -> Self {
        Self {
            retry: prefs.menu_visible("retry"),
            priority: prefs.menu_visible("priority"),
            cancel: prefs.menu_visible("cancel"),
        }
    }
}

struct TransferGroup {
    id: u64,
    label: String,
    indices: Vec<usize>,
}

const TRANSFER_ROW_HEIGHT: f32 = 22.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransferRow {
    /// Header for a multi-file batch.
    Group(usize),
    /// Standalone transfer rendered without a batch header.
    Single(usize),
    /// Member of an expanded batch, indented under its header.
    Child(usize),
}

fn transfer_rows(groups: &[TransferGroup], collapsed: &HashSet<u64>) -> Vec<TransferRow> {
    let mut rows = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        if group.indices.len() == 1 {
            rows.push(TransferRow::Single(group.indices[0]));
            continue;
        }
        rows.push(TransferRow::Group(group_index));
        if !collapsed.contains(&group.id) {
            rows.extend(group.indices.iter().map(|&index| TransferRow::Child(index)));
        }
    }
    rows
}

fn transfer_group_row(
    ui: &mut egui::Ui,
    transfers: &[Transfer],
    group: &TransferGroup,
    collapsed: bool,
    toggles: &mut Vec<u64>,
) {
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut active = 0usize;
    let mut total_bytes = 0u64;
    let mut done_bytes = 0u64;
    for &index in &group.indices {
        let t = &transfers[index];
        total_bytes += t.job.size;
        match t.status {
            TStatus::Done => {
                done += 1;
                done_bytes += t.job.size;
            }
            TStatus::Failed => {
                failed += 1;
                done_bytes += t.done.min(t.job.size);
            }
            TStatus::Active => {
                active += 1;
                done_bytes += t.done.min(t.job.size);
            }
            _ => {
                done_bytes += t.done.min(t.job.size);
            }
        }
    }
    let frac = if total_bytes > 0 {
        (done_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
    } else if done == group.indices.len() {
        1.0
    } else {
        0.0
    };
    ui.horizontal(|ui| {
        if ui
            .small_button(if collapsed { ">" } else { "v" })
            .on_hover_text("Expand/collapse this batch")
            .clicked()
        {
            toggles.push(group.id);
        }
        ui.add_sized(
            [230.0, 18.0],
            egui::Label::new(RichText::new(&group.label).strong()).truncate(),
        )
        .on_hover_text(&group.label);
        ui.add(
            egui::ProgressBar::new(frac)
                .desired_width(250.0)
                .text(format!(
                    "{}/{} files • {} / {}",
                    done,
                    group.indices.len(),
                    human_size(done_bytes),
                    human_size(total_bytes)
                )),
        );
        if active > 0 {
            ui.label(RichText::new(format!("{active} active")).small());
        }
        if failed > 0 {
            ui.colored_label(
                egui::Color32::RED,
                RichText::new(format!("{failed} failed")).small(),
            );
        }
    });
}

fn transfer_groups(transfers: &[Transfer]) -> Vec<TransferGroup> {
    let mut groups: Vec<TransferGroup> = Vec::new();
    let mut positions: HashMap<u64, usize> = HashMap::new();
    for (index, transfer) in transfers.iter().enumerate() {
        match positions.get(&transfer.job.batch_id) {
            Some(&group_index) => groups[group_index].indices.push(index),
            None => {
                positions.insert(transfer.job.batch_id, groups.len());
                groups.push(TransferGroup {
                    id: transfer.job.batch_id,
                    label: transfer.job.batch_label.clone(),
                    indices: vec![index],
                });
            }
        }
    }
    groups
}

fn transfer_row_ui(
    ui: &mut egui::Ui,
    t: &mut Transfer,
    menu: TransferMenu,
    indented: bool,
    retry: &mut Option<u64>,
    move_up: &mut Option<u64>,
    cancel: &mut Option<u64>,
) {
    ui.horizontal(|ui| {
        if indented {
            ui.add_space(22.0);
        }
        let arrow = if t.job.direction == Direction::Download {
            "v"
        } else {
            "^"
        };
        ui.monospace(arrow);
        ui.add_sized(
            [210.0, 18.0],
            egui::Label::new(t.job.display_name()).truncate(),
        )
        .on_hover_text(t.job.remote_path.clone());
        let frac = if t.job.size > 0 {
            (t.done as f32 / t.job.size as f32).clamp(0.0, 1.0)
        } else if t.status == TStatus::Done {
            1.0
        } else {
            0.0
        };
        let text = match t.status {
            TStatus::Queued => "queued".to_string(),
            TStatus::Active => format!(
                "{} / {}  {}",
                human_size(t.done),
                human_size(t.job.size),
                speed(t.speed)
            ),
            TStatus::Done => format!("done  {}", human_size(t.job.size)),
            TStatus::Cancelled => "cancelled".to_string(),
            TStatus::Conflict => "needs decision".to_string(),
            TStatus::Skipped => "skipped".to_string(),
            TStatus::Failed => format!("failed: {}", t.error.as_deref().unwrap_or("error")),
        };
        let resp = ui.add(egui::ProgressBar::new(frac).desired_width(240.0).text(text));
        if matches!(t.status, TStatus::Active | TStatus::Queued)
            && ui.small_button("Cancel").clicked()
        {
            *cancel = Some(t.id);
        }
        if matches!(t.status, TStatus::Failed | TStatus::Cancelled)
            && ui.small_button("Retry").clicked()
        {
            *retry = Some(t.id);
        }
        resp.context_menu(|ui| {
            if menu.retry
                && matches!(t.status, TStatus::Failed | TStatus::Cancelled)
                && ui.button("Retry").clicked()
            {
                *retry = Some(t.id);
                ui.close_menu();
            }
            if menu.priority
                && t.status == TStatus::Queued
                && ui.button("Priority (move up)").clicked()
            {
                *move_up = Some(t.id);
                ui.close_menu();
            }
            if menu.cancel
                && matches!(t.status, TStatus::Queued | TStatus::Active)
                && ui.button("Cancel").clicked()
            {
                *cancel = Some(t.id);
                ui.close_menu();
            }
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn entries_table(
    ui: &mut egui::Ui,
    entries: &[Entry],
    selected: &HashSet<String>,
    needle: &str,
    empty: &str,
    bookmarks: &[Bookmark],
    side: Side,
    prefs: &Prefs,
    conn_id: u64,
    sort_col: usize,
    sort_asc: bool,
) -> TableOut {
    let mut out = TableOut {
        clicked: None,
        double: None,
        dragged: None,
        sorted: None,
        menu: None,
    };
    let mods = ui.input(|i| {
        if i.modifiers.shift {
            2u8
        } else if i.modifiers.ctrl {
            1u8
        } else {
            0u8
        }
    });
    let matching_indices: Option<Vec<usize>> = (!needle.is_empty()).then(|| {
        entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| filename_matches(&entry.name, needle).then_some(index))
            .collect()
    });
    let row_count = matching_indices.as_ref().map_or(entries.len(), Vec::len);
    if row_count == 0 {
        ui.label(RichText::new(empty).small().weak());
        return out;
    }
    TableBuilder::new(ui)
        .id_salt(("file_table", conn_id, side == Side::Remote))
        .striped(true)
        .sense(egui::Sense::click_and_drag())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::remainder().at_least(110.0))
        .column(Column::initial(80.0).at_least(50.0))
        .column(Column::initial(130.0).at_least(80.0))
        .header(20.0, |mut header| {
            header.col(|ui| {
                let label = if sort_col == 0 {
                    if sort_asc {
                        "Name ^"
                    } else {
                        "Name v"
                    }
                } else {
                    "Name"
                };
                if ui.add(egui::Button::new(label).frame(false)).clicked() {
                    out.sorted = Some(0);
                }
            });
            header.col(|ui| {
                let label = if sort_col == 1 {
                    if sort_asc {
                        "Size ^"
                    } else {
                        "Size v"
                    }
                } else {
                    "Size"
                };
                if ui.add(egui::Button::new(label).frame(false)).clicked() {
                    out.sorted = Some(1);
                }
            });
            header.col(|ui| {
                let label = if sort_col == 2 {
                    if sort_asc {
                        "Modified ^"
                    } else {
                        "Modified v"
                    }
                } else {
                    "Modified"
                };
                if ui.add(egui::Button::new(label).frame(false)).clicked() {
                    out.sorted = Some(2);
                }
            });
        })
        .body(|body| {
            body.rows(20.0, row_count, |mut row| {
                let index = matching_indices
                    .as_ref()
                    .map_or(row.index(), |indices| indices[row.index()]);
                let entry = &entries[index];
                row.set_selected(selected.contains(&entry.name));
                row.col(|ui| {
                    let label = if entry.is_dir {
                        format!("[{}]", entry.name)
                    } else {
                        entry.name.clone()
                    };
                    // Selectable labels swallow the row's secondary click.
                    ui.add(egui::Label::new(label).truncate().selectable(false));
                });
                row.col(|ui| {
                    if !entry.is_dir {
                        ui.add(egui::Label::new(human_size(entry.size)).selectable(false));
                    }
                });
                row.col(|ui| {
                    ui.add(egui::Label::new(fmt_time(entry.modified)).selectable(false));
                });
                let resp = row.response();
                let mut menu_action: Option<(MenuAction, String)> = None;
                let visible = |id: &str| prefs.menu_visible(id);
                resp.context_menu(|ui| {
                    if entry.is_dir && visible("open") && ui.button("Open").clicked() {
                        menu_action = Some((MenuAction::Open, String::new()));
                        ui.close_menu();
                    }
                    if side == Side::Local
                        && visible("upload_download")
                        && ui.button("Upload").clicked()
                    {
                        menu_action = Some((MenuAction::Upload, String::new()));
                        ui.close_menu();
                    }
                    if side == Side::Remote
                        && visible("upload_download")
                        && ui.button("Download").clicked()
                    {
                        menu_action = Some((MenuAction::Download, String::new()));
                        ui.close_menu();
                    }
                    if visible("rename") && ui.button("Rename").clicked() {
                        menu_action = Some((MenuAction::Rename, String::new()));
                        ui.close_menu();
                    }
                    if visible("delete") && ui.button("Delete").clicked() {
                        menu_action = Some((MenuAction::Delete, String::new()));
                        ui.close_menu();
                    }
                    if visible("view_edit") && !entry.is_dir && ui.button("View/Edit").clicked() {
                        menu_action = Some((MenuAction::View, String::new()));
                        ui.close_menu();
                    }
                    if visible("create_directory") && ui.button("New folder").clicked() {
                        menu_action = Some((MenuAction::NewFolder, String::new()));
                        ui.close_menu();
                    }
                    if visible("refresh") && ui.button("Refresh").clicked() {
                        menu_action = Some((MenuAction::Refresh, String::new()));
                        ui.close_menu();
                    }
                    if visible("add_bookmark") && ui.button("Add Bookmark").clicked() {
                        menu_action = Some((MenuAction::AddBookmark, String::new()));
                        ui.close_menu();
                    }
                    if visible("go_to_bookmark") {
                        ui.menu_button("Go to Bookmark", |ui| {
                            for b in bookmarks {
                                if b.remote == (side == Side::Remote)
                                    && ui.button(&b.name).clicked()
                                {
                                    menu_action = Some((MenuAction::Goto, b.path.clone()));
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                    if visible("copy_path") && ui.button("Copy Path").clicked() {
                        menu_action = Some((MenuAction::CopyPath, String::new()));
                        ui.close_menu();
                    }
                });
                if let Some((action, path)) = menu_action {
                    out.menu = Some((entry.name.clone(), action, path));
                }
                if resp.clicked() {
                    out.clicked = Some((entry.name.clone(), mods));
                }
                if resp.double_clicked() {
                    out.double = Some(entry.name.clone());
                }
                if resp.dragged() {
                    out.dragged = Some(entry.name.clone());
                }
            });
        });
    out
}

#[allow(clippy::too_many_arguments)]
fn tree_node(
    ui: &mut egui::Ui,
    tree: &mut TreeState,
    path: &str,
    label: &str,
    depth: usize,
    clicked: &mut Option<String>,
    load: &mut Vec<String>,
    menu: &mut Option<(String, TreeMenu)>,
    prefs: &Prefs,
) {
    if depth > 24 {
        return;
    }
    let open = tree.open.contains(path);
    ui.horizontal(|ui| {
        if ui.small_button(if open { "v" } else { ">" }).clicked() {
            if open {
                tree.open.remove(path);
            } else {
                tree.open.insert(path.to_string());
                if !tree.children.contains_key(path) {
                    load.push(path.to_string());
                }
            }
        }
        let resp = ui.selectable_label(false, label);
        if resp.clicked() {
            *clicked = Some(path.to_string());
        }
        resp.context_menu(|ui| {
            if prefs.menu_visible("tree_open") && ui.button("Open").clicked() {
                *clicked = Some(path.to_string());
                ui.close_menu();
            }
            if prefs.menu_visible("tree_refresh") && ui.button("Refresh").clicked() {
                *menu = Some((path.to_string(), TreeMenu::Refresh));
                ui.close_menu();
            }
            if prefs.menu_visible("tree_download") && ui.button("Download Directory").clicked() {
                *menu = Some((path.to_string(), TreeMenu::Download));
                ui.close_menu();
            }
            if prefs.menu_visible("tree_upload") && ui.button("Upload Directory").clicked() {
                *menu = Some((path.to_string(), TreeMenu::Upload));
                ui.close_menu();
            }
            if prefs.menu_visible("tree_delete") && ui.button("Delete").clicked() {
                *menu = Some((path.to_string(), TreeMenu::Delete));
                ui.close_menu();
            }
        });
    });
    if tree.open.contains(path) {
        if let Some(children) = tree.children.get(path).cloned() {
            for child in children {
                let child_path = remote::remote_join(path, &child);
                tree_node(
                    ui,
                    tree,
                    &child_path,
                    &child,
                    depth + 1,
                    clicked,
                    load,
                    menu,
                    prefs,
                );
            }
        } else {
            ui.label(RichText::new("loading...").small().weak());
        }
    }
}

fn tree_root(remote: bool) -> String {
    if remote {
        "/".into()
    } else if cfg!(windows) {
        config::home_dir().to_string_lossy().into_owned()
    } else {
        "/".into()
    }
}

/// A refresh keeps the selection of entries that still exist. Navigation
/// clears the selection explicitly before refreshing.
fn retain_existing(selected: &mut HashSet<String>, anchor: &mut Option<String>, entries: &[Entry]) {
    let names: HashSet<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    selected.retain(|name| names.contains(name.as_str()));
    if let Some(current) = anchor {
        if !names.contains(current.as_str()) {
            *anchor = None;
        }
    }
}

fn compare_entries(local: Vec<Entry>, remote: Vec<Entry>, show_hidden: bool) -> Vec<ComparisonRow> {
    let mut names = BTreeMap::<_, (Option<Entry>, Option<Entry>)>::new();
    for entry in local {
        if remote::is_safe_name(&entry.name) {
            let name = entry.name.clone();
            names.entry(name).or_default().0 = Some(entry);
        }
    }
    for entry in remote {
        if (show_hidden || !entry.name.starts_with('.')) && remote::is_safe_name(&entry.name) {
            let name = entry.name.clone();
            names.entry(name).or_default().1 = Some(entry);
        }
    }
    names
        .into_iter()
        .filter_map(|(name, (local, remote))| {
            let difference = match (&local, &remote) {
                (Some(a), Some(b)) if a.is_file != b.is_file => "Different types",
                (Some(a), None) if a.is_file => "Local only",
                (None, Some(b)) if b.is_file => "Remote only",
                (Some(a), Some(b)) if a.is_file && b.is_file => {
                    if a.size != b.size {
                        "Size differs"
                    } else {
                        match (a.modified, b.modified) {
                            (Some(a), Some(b)) => {
                                let seconds =
                                    |time| chrono::DateTime::<chrono::Utc>::from(time).timestamp();
                                match seconds(a).cmp(&seconds(b)) {
                                    std::cmp::Ordering::Less => "Remote newer",
                                    std::cmp::Ordering::Greater => "Local newer",
                                    std::cmp::Ordering::Equal => return None,
                                }
                            }
                            _ => "Timestamp unavailable",
                        }
                    }
                }
                _ => return None,
            };
            Some(ComparisonRow {
                name,
                local,
                remote,
                difference,
                selected: false,
            })
        })
        .collect()
}

fn comparison_table(ui: &mut egui::Ui, rows: &mut [ComparisonRow]) {
    TableBuilder::new(ui)
        .striped(true)
        .max_scroll_height(360.0)
        .column(Column::initial(165.0).at_least(90.0))
        .column(Column::initial(135.0))
        .columns(Column::remainder().at_least(190.0), 2)
        .header(23.0, |mut header| {
            for label in ["Filename", "Difference", "Local", "Remote"] {
                header.col(|ui| {
                    ui.strong(label);
                });
            }
        })
        .body(|body| {
            body.rows(23.0, rows.len(), |mut table_row| {
                let row = &mut rows[table_row.index()];
                table_row.col(|ui| {
                    let selectable = row.source(Direction::Upload).is_some()
                        || row.source(Direction::Download).is_some();
                    ui.add_enabled(
                        selectable,
                        egui::Checkbox::new(&mut row.selected, &row.name),
                    );
                });
                table_row.col(|ui| {
                    ui.label(row.difference);
                });
                for entry in [&row.local, &row.remote] {
                    table_row.col(|ui| {
                        let details = match entry {
                            Some(entry) if entry.is_file => {
                                let size = human_size(entry.size);
                                entry.modified.map_or_else(
                                    || size.clone(),
                                    |time| {
                                        let time = chrono::DateTime::<chrono::Utc>::from(time);
                                        format!("{size}  {}", time.format("%Y-%m-%d %H:%M:%S"))
                                    },
                                )
                            }
                            Some(entry) if entry.is_dir => "Folder".into(),
                            Some(_) => "Other".into(),
                            None => "—".into(),
                        };
                        ui.label(details);
                    });
                }
            });
        });
}

fn filter_needle(text: Option<&str>) -> String {
    text.unwrap_or_default().to_lowercase()
}

fn filename_matches(name: &str, needle: &str) -> bool {
    needle.is_empty() || name.to_lowercase().contains(needle)
}

fn selected_names(tab: &ConnTab, side: Side) -> Vec<String> {
    match side {
        Side::Local => tab.local_sel.iter().cloned().collect(),
        Side::Remote => tab.remote_sel.iter().cloned().collect(),
    }
}

fn sort_entries(entries: &mut [Entry], col: usize, asc: bool) {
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

fn list_local(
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

fn list_local_dirs(path: &Path, show_hidden: bool, follow: bool) -> anyhow::Result<Vec<String>> {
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

fn read_text_limited(path: &Path, limit: usize) -> anyhow::Result<(String, bool)> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut buf)?;
    let truncated = buf.len() > limit;
    buf.truncate(limit);
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

fn expand_home(path: &str) -> PathBuf {
    let path = path.trim();
    if path.is_empty() || path == "~" {
        config::home_dir()
    } else if let Some(rest) = path.strip_prefix("~/") {
        config::home_dir().join(rest)
    } else {
        PathBuf::from(path)
    }
}

fn toolbar_label(id: &str) -> (&'static str, &'static str) {
    match id {
        "refresh" => ("Refresh", "Refresh current directory (Ctrl+R / F5)"),
        "upload" => ("Upload", "Upload selected local files (Ctrl+U / F7)"),
        "download" => ("Download", "Download selected remote files (Ctrl+D / F6)"),
        "new_folder" => ("New folder", "Create a folder (Ctrl+Shift+N)"),
        "delete" => ("Delete", "Delete selected items (Delete)"),
        "rename" => ("Rename", "Rename the selected item (F2)"),
        "view" => ("View", "View/Edit the selected text file (Ctrl+Enter)"),
        _ => ("?", ""),
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn speed(bytes_per_sec: f64) -> String {
    format!("{}/s", human_size(bytes_per_sec.max(0.0) as u64))
}

fn format_eta(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn fmt_time(time: Option<SystemTime>) -> String {
    let Some(secs) = time
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
    else {
        return String::new();
    };
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn is_text(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    matches!(
        ext.as_str(),
        "txt"
            | "py"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "json"
            | "xml"
            | "yaml"
            | "yml"
            | "md"
            | "rst"
            | "ini"
            | "cfg"
            | "conf"
            | "log"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "java"
            | "kt"
            | "rs"
            | "go"
            | "rb"
            | "php"
            | "pl"
            | "lua"
            | "vim"
            | "sql"
            | "tf"
            | "hcl"
            | "env"
            | "toml"
    )
}

fn same_destination(a: &Job, b: &Job) -> bool {
    match (a.direction, b.direction) {
        (Direction::Download, Direction::Download) => a.local_path == b.local_path,
        (Direction::Upload, Direction::Upload) => {
            a.host == b.host && a.remote_path == b.remote_path
        }
        _ => false,
    }
}

fn copy_name(name: &std::ffi::OsStr, id: u64) -> std::ffi::OsString {
    let path = Path::new(name);
    let mut copy = path.file_stem().unwrap_or(name).to_os_string();
    copy.push(format!(" (copy {id})"));
    if let Some(ext) = path.extension() {
        copy.push(".");
        copy.push(ext);
    }
    copy
}

fn history_status(status: TStatus) -> &'static str {
    match status {
        TStatus::Done => "success",
        TStatus::Cancelled => "cancelled",
        TStatus::Skipped => "skipped",
        _ => "failed",
    }
}

/// Decode off the UI thread; cap pixels and allocation so a small compressed
/// file cannot balloon into hundreds of megabytes.
fn decode_preview_image(bytes: &[u8]) -> Result<egui::ColorImage, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().map_err(|e| e.to_string())?;
    let rgba = img.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

fn is_image(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico"
    )
}

fn terminal_bytes(event: &egui::Event) -> Option<Vec<u8>> {
    match event {
        egui::Event::Text(text) => Some(text.as_bytes().to_vec()),
        egui::Event::Paste(text) => Some(text.as_bytes().to_vec()),
        egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => {
            if modifiers.ctrl {
                if let Some(letter) = key.name().chars().next() {
                    if letter.is_ascii_alphabetic() {
                        return Some(vec![(letter.to_ascii_lowercase() as u8) - b'a' + 1]);
                    }
                }
            }
            let bytes: &[u8] = match key {
                egui::Key::Enter => b"\r",
                egui::Key::Backspace => b"\x7f",
                egui::Key::Tab => b"\t",
                egui::Key::Escape => b"\x1b",
                egui::Key::ArrowUp => b"\x1b[A",
                egui::Key::ArrowDown => b"\x1b[B",
                egui::Key::ArrowRight => b"\x1b[C",
                egui::Key::ArrowLeft => b"\x1b[D",
                egui::Key::Home => b"\x1b[H",
                egui::Key::End => b"\x1b[F",
                egui::Key::PageUp => b"\x1b[5~",
                egui::Key::PageDown => b"\x1b[6~",
                egui::Key::Delete => b"\x1b[3~",
                egui::Key::Insert => b"\x1b[2~",
                egui::Key::F1 => b"\x1bOP",
                egui::Key::F2 => b"\x1bOQ",
                egui::Key::F3 => b"\x1bOR",
                egui::Key::F4 => b"\x1bOS",
                _ => return None,
            };
            Some(bytes.to_vec())
        }
        _ => None,
    }
}

const SHORTCUTS: &[(&str, &str)] = &[
    ("Ctrl+R / F5", "Refresh current directory"),
    ("Ctrl+N", "New site"),
    ("Ctrl+W", "Close current tab"),
    ("Ctrl+Shift+N", "New folder"),
    ("Ctrl+U / F7", "Upload selected"),
    ("Ctrl+D / F6", "Download selected"),
    ("F2", "Rename selected"),
    ("Delete", "Delete selected"),
    ("Ctrl+Enter", "View/Edit selected file"),
    ("Backspace", "Go to parent directory"),
    ("Ctrl+L", "Focus address bar"),
    ("Ctrl+F / Esc", "Focus or clear the filename filter"),
    ("Ctrl+B", "Add bookmark for current directory"),
    ("Ctrl+P", "Toggle preview panel"),
    ("Ctrl+T", "Show transfers"),
    ("Ctrl+Shift+T", "Settings"),
    ("F1", "Keyboard shortcuts help"),
];

const MENU_ITEMS: &[(&str, &str)] = &[
    ("tab_rename", "Tab: Rename"),
    ("tab_close", "Tab: Close"),
    ("tab_close_others", "Tab: Close others"),
    ("retry", "Transfer: Retry"),
    ("priority", "Transfer: Priority"),
    ("cancel", "Transfer: Cancel"),
    ("tree_open", "Tree: Open"),
    ("tree_refresh", "Tree: Refresh"),
    ("tree_download", "Tree: Download directory"),
    ("tree_upload", "Tree: Upload directory"),
    ("tree_delete", "Tree: Delete"),
    ("open", "Open"),
    ("upload_download", "Upload/Download"),
    ("rename", "Rename"),
    ("delete", "Delete"),
    ("view_edit", "View/Edit"),
    ("create_directory", "Create Directory"),
    ("refresh", "Refresh"),
    ("add_bookmark", "Add Bookmark"),
    ("go_to_bookmark", "Go to Bookmark"),
    ("copy_path", "Copy Path"),
];

#[cfg(test)]
mod ui_tests {
    use super::*;
    use accesskit::Role;
    use egui_kittest::kittest::{Key, Queryable};
    use egui_kittest::Harness;

    fn start(app: App) -> Harness<'static, App> {
        let mut harness = Harness::builder()
            .with_size([1280.0, 800.0])
            .with_max_steps(8)
            .build_state(|ctx, app| app.ui(ctx), app);
        harness.run();
        harness
    }

    fn center(node: &egui_kittest::kittest::Node) -> egui::Pos2 {
        let rect = node.raw_bounds().expect("node has bounds");
        egui::Pos2::new(
            ((rect.x0 + rect.x1) / 2.0) as f32,
            ((rect.y0 + rect.y1) / 2.0) as f32,
        )
    }

    fn click_at(harness: &mut Harness<App>, pos: egui::Pos2, button: egui::PointerButton) {
        let modifiers = egui::Modifiers::default();
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(pos));
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos,
            button,
            pressed: true,
            modifiers,
        });
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos,
            button,
            pressed: false,
            modifiers,
        });
        harness.step();
        harness.run();
    }

    fn test_tab_named(app: &mut App, id: u64, title: &str) -> usize {
        let site = Site {
            name: title.into(),
            host: "example.org".into(),
            ..Default::default()
        };
        let local = config::home_dir();
        std::fs::create_dir_all(&local).unwrap();
        let mut tab = ConnTab::new(id, None, &site, local.to_string_lossy().into_owned());
        tab.connecting = false;
        tab.status = "Connected".into();
        tab.title = title.into();
        app.conns.push(tab);
        app.view = View::Conn(app.conns.len() - 1);
        app.conns.len() - 1
    }

    fn test_tab(app: &mut App) -> usize {
        test_tab_named(app, 1, "Test")
    }

    #[test]
    fn imports_only_selected_new_openssh_aliases() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let ssh = config::home_dir().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Host existing other bastion\n User ops\n HostName %h.example.test\n Host other\n ProxyJump bastion\n",
        ).unwrap();
        let mut app = App::test_instance();
        app.sites.push(Site {
            name: "Existing".into(),
            ..Site::default()
        });
        let mut harness = start(app);
        harness.get_by_label("Import OpenSSH").click();
        harness.run();
        assert!(harness
            .query_by_role_and_label(Role::CheckBox, "existing")
            .is_none());
        assert!(harness.get_by_label("Import selected").is_disabled());
        harness
            .get_by_role_and_label(Role::CheckBox, "other")
            .click();
        harness.run();
        harness.get_by_label("Import selected").click();
        harness.run();

        assert_eq!(harness.state().sites.len(), 2);
        let (sites, _, warnings) = config::load();
        assert!(warnings.is_empty());
        assert_eq!(sites[1].host, "other.example.test");
        assert!(sites[1].use_agent);
        assert_eq!(sites[1].jump.as_ref().unwrap().host, "bastion.example.test");
    }

    #[test]
    fn create_site_from_dialog() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut harness = start(App::test_instance());

        harness.get_by_label("New site").click();
        harness.run();

        let inputs: Vec<_> = harness.get_all_by_role(Role::TextInput).collect();
        inputs[0].type_text("My Site");
        inputs[1].type_text("example.org");
        inputs[2].type_text("alice");
        harness.run();
        harness.get_by_label("Save").click();
        harness.run();

        let app = harness.state();
        assert_eq!(app.sites.len(), 1);
        assert_eq!(app.sites[0].name, "My Site");
        assert_eq!(app.sites[0].host, "example.org");
        assert_eq!(app.sites[0].user, "alice");
        assert!(app.editor.is_none());
        assert!(harness.query_by_label("example.org").is_some());
        assert!(config::config_dir().join("config.json").exists());
    }

    #[test]
    fn settings_toggle_via_menu() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut harness = start(App::test_instance());

        harness.get_by_label("View").click();
        harness.run();
        harness.get_by_label("Settings...").click();
        harness.run();
        assert!(harness.query_by_label("Settings").is_some());

        let confirm = harness.get_by_label("Confirm exit with open tabs/transfers");
        confirm.click();
        harness.run();
        assert!(!harness.state().prefs.confirm_exit);

        let overwrite = harness.get_by_label("Overwrite existing files");
        overwrite.click();
        harness.run();
        assert!(harness.state().prefs.overwrite);
    }

    #[test]
    fn f1_opens_shortcut_help() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut harness = start(App::test_instance());

        harness.press_key(egui::Key::F1);
        harness.run();
        assert!(matches!(harness.state().dialog, Some(Dialog::Shortcuts)));
        assert!(harness.query_by_label("Keyboard shortcuts").is_some());
        assert!(harness.query_by_label("Ctrl+P").is_some());
    }

    #[test]
    fn local_pane_renders_and_sorts() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.conns[0].local_entries = vec![
            Entry {
                name: "b.txt".into(),
                is_dir: false,
                is_file: true,
                size: 2,
                modified: None,
            },
            Entry {
                name: "a.txt".into(),
                is_dir: false,
                is_file: true,
                size: 1,
                modified: None,
            },
            Entry {
                name: "dir".into(),
                is_dir: true,
                is_file: false,
                size: 0,
                modified: None,
            },
        ];
        sort_entries(&mut app.conns[0].local_entries, 0, true);

        let mut harness = start(app);
        assert!(harness.query_by_label("[dir]").is_some());
        assert!(harness.query_by_label("a.txt").is_some());
        assert!(harness.query_by_label("Not connected.").is_some());

        let headers: Vec<_> = harness.get_all_by_label("Name ^").collect();
        assert_eq!(headers.len(), 1);
        headers[0].click();
        harness.run();
        let app = harness.state();
        assert!(!app.conns[0].sort_asc);
        assert_eq!(app.conns[0].local_entries[0].name, "dir");
        assert_eq!(app.conns[0].local_entries[2].name, "a.txt");
    }

    #[test]
    fn filters_each_pane_and_excludes_hidden_names_from_selection() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        let tab = &mut app.conns[0];
        let entry = |name: &str| Entry {
            name: name.into(),
            is_dir: false,
            is_file: true,
            size: 1,
            modified: None,
        };
        tab.local_entries = ["a.txt", "b.bin", "c.txt"].map(entry).to_vec();
        tab.remote_entries = ["report.csv", "notes.md"].map(entry).to_vec();
        tab.local_sel = ["a.txt".to_string(), "b.bin".to_string()].into();
        tab.local_anchor = Some("a.txt".into());
        tab.focus = Side::Local;
        let mut harness = start(app);
        harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::F);
        harness.run();
        harness
            .input_mut()
            .events
            .push(egui::Event::Text("TXT".into()));
        harness.run();
        assert!(harness.query_by_label("a.txt").is_some());
        assert!(harness.query_by_label("b.bin").is_none());
        assert!(harness.query_by_label("notes.md").is_some());

        let app = harness.state_mut();
        app.apply_table_out(
            0,
            Side::Local,
            TableOut {
                clicked: Some(("c.txt".into(), 2)),
                double: None,
                dragged: None,
                sorted: None,
                menu: None,
            },
        );
        assert_eq!(
            app.conns[0].local_sel,
            ["a.txt".into(), "c.txt".into()].into()
        );
        assert_eq!(
            app.transfer_names(0, Side::Local, "a.txt"),
            ["a.txt", "c.txt"]
        );
        harness.press_key(egui::Key::Escape);
        harness.run();
        assert!(harness.query_by_label("b.bin").is_some());
        assert!(!harness.state().conns[0].local_sel.contains("b.bin"));

        let report = center(&harness.get_by_label("report.csv"));
        click_at(&mut harness, report, egui::PointerButton::Primary);
        assert!(harness.state().conns[0].focus == Side::Remote);
        harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::F);
        harness.run();
        harness
            .input_mut()
            .events
            .push(egui::Event::Text("csv".into()));
        harness.run();
        assert!(harness.query_by_label("report.csv").is_some());
        assert!(harness.query_by_label("notes.md").is_none());
        assert!(harness.query_by_label("b.bin").is_some());
        harness.state_mut().navigate_remote(0, "/different".into());
        assert!(harness.state().conns[0].remote_filter.is_none());
    }

    #[test]
    fn preview_panel_renders_text() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.prefs.preview_visible = true;
        app.conns[0].preview = PreviewState {
            path: "notes.txt".into(),
            name: "notes.txt".into(),
            text: "hello preview".into(),
            ..Default::default()
        };

        let harness = start(app);
        assert!(harness.query_by_label("Preview").is_some());
        assert!(harness.query_all_by_value("hello preview").next().is_some());
    }

    #[test]
    fn history_dialog_shows_entry() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        history::clear();
        history::log(HistoryEntry {
            timestamp: "2026-01-01T00:00:00+00:00".into(),
            epoch: 0.0,
            source_path: "/src".into(),
            destination_path: "/dst".into(),
            direction: "upload".into(),
            hostname: "h".into(),
            username: "u".into(),
            file_size: 4,
            status: "success".into(),
            error_message: None,
            duration: Some(0.1),
        });
        let mut harness = start(App::test_instance());
        harness.get_by_label("History").click();
        harness.run();
        assert!(harness.query_by_label("Transfer history").is_some());
        assert!(harness.query_all_by_value("upload").next().is_some());
        assert!(harness.query_all_by_value("/src -> /dst").next().is_some());
    }

    #[test]
    fn pause_button_toggles_queue() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut harness = start(App::test_instance());
        harness.get_by_label("Pause").simulate_click();
        harness.run();
        assert!(harness.state().paused);
        harness.get_by_label("Resume").click();
        harness.run();
        assert!(!harness.state().paused);
    }

    #[test]
    fn rename_tab_dialog() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        let tab = test_tab(&mut app);
        app.view = View::Sites;
        app.dialog = Some(Dialog::RenameTab(View::Conn(tab), String::new()));

        let mut harness = start(app);
        assert!(harness.query_by_label("Rename tab").is_some());
        let input = harness.get_by_role(Role::TextInput);
        input.type_text("Renamed");
        harness.run();
        harness.get_by_label("OK").click();
        harness.run();
        assert_eq!(harness.state().conns[0].title, "Renamed");
    }

    #[test]
    fn delete_site_requires_confirmation() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        app.sites.push(Site {
            name: "Doomed".into(),
            host: "example.org".into(),
            ..Default::default()
        });
        app.sites_sel = Some(0);
        let mut harness = start(app);

        harness.get_by_label("Delete").click();
        harness.run();
        assert!(harness.query_by_label("Delete site").is_some());
        assert_eq!(harness.state().sites.len(), 1);

        let deletes: Vec<_> = harness.get_all_by_label("Delete").collect();
        deletes.last().unwrap().click();
        harness.run();
        assert!(harness.state().sites.is_empty());
    }

    #[test]
    fn new_folder_button_creates_local_directory() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.conns[0].focus = Side::Local;
        let local = PathBuf::from(&app.conns[0].local_path);
        let mut harness = start(app);

        harness.get_by_label("New folder").click();
        harness.run();
        let inputs: Vec<_> = harness.get_all_by_role(Role::TextInput).collect();
        let input = inputs.last().expect("dialog input");
        input.press_keys(&[Key::Backspace; 14]);
        harness.run();
        let inputs: Vec<_> = harness.get_all_by_role(Role::TextInput).collect();
        inputs.last().unwrap().type_text("newdir");
        harness.run();
        harness.get_by_label("OK").click();
        harness.run();
        assert!(local.join("newdir").is_dir());
    }

    #[test]
    fn context_menu_deletes_local_file() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.conns[0].focus = Side::Local;
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("victim.txt"), b"x").unwrap();
        app.refresh_local(0);

        let mut harness = start(app);
        let node = harness.get_by_label("victim.txt");
        let rect = node.raw_bounds().expect("bounds");
        let pos = egui::Pos2::new(200.0, ((rect.y0 + rect.y1) / 2.0) as f32);
        click_at(&mut harness, pos, egui::PointerButton::Secondary);
        assert!(harness.query_by_label("Copy Path").is_some());
        let deletes: Vec<_> = harness.get_all_by_label("Delete").collect();
        assert!(deletes.len() >= 2, "toolbar + context menu Delete");
        deletes.last().unwrap().click();
        harness.run();
        assert!(harness.query_by_label("Confirm delete").is_some());
        let deletes: Vec<_> = harness.get_all_by_label("Delete").collect();
        deletes.last().unwrap().click();
        harness.run();
        assert!(!local.join("victim.txt").exists());
    }

    #[test]
    fn context_menu_copies_path() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("copy-me.txt"), b"x").unwrap();
        app.refresh_local(0);

        let mut harness = start(app);
        let node = harness.get_by_label("copy-me.txt");
        let rect = node.raw_bounds().expect("bounds");
        let pos = egui::Pos2::new(200.0, ((rect.y0 + rect.y1) / 2.0) as f32);
        click_at(&mut harness, pos, egui::PointerButton::Secondary);
        harness.get_by_label("Copy Path").click();
        let expected = local.join("copy-me.txt").to_string_lossy().into_owned();
        let mut copied = None;
        for _ in 0..6 {
            harness.step();
            if let Some(text) =
                harness
                    .output()
                    .platform_output
                    .commands
                    .iter()
                    .find_map(|command| match command {
                        egui::OutputCommand::CopyText(text) => Some(text.clone()),
                        _ => None,
                    })
            {
                copied = Some(text);
                break;
            }
        }
        assert_eq!(copied.as_deref(), Some(expected.as_str()));
    }

    fn transfer_menu_app() -> App {
        let mut app = App::test_instance();
        test_tab(&mut app);
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("up.txt"), b"x").unwrap();
        std::fs::create_dir_all(local.join("updir")).unwrap();
        app.refresh_local(0);
        app.conns[0].remote_entries = vec![
            Entry {
                name: "down.txt".into(),
                is_dir: false,
                is_file: true,
                size: 1,
                modified: None,
            },
            Entry {
                name: "downdir".into(),
                is_dir: true,
                is_file: false,
                size: 0,
                modified: None,
            },
        ];
        app.conns[0].remote_loading = false;
        app
    }

    /// Toolbar Upload/Download labels plus whatever the row menu adds.
    fn menu_transfer_counts(app: App, label: &str) -> (usize, usize) {
        let mut harness = start(app);
        let pos = center(&harness.get_by_label(label));
        click_at(&mut harness, pos, egui::PointerButton::Secondary);
        (
            harness.get_all_by_label("Upload").count(),
            harness.get_all_by_label("Download").count(),
        )
    }

    #[test]
    fn context_menu_transfer_matches_pane() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        // Local pane: Upload (toolbar + menu), no Download menu item.
        assert_eq!(menu_transfer_counts(transfer_menu_app(), "up.txt"), (2, 1));
        assert_eq!(menu_transfer_counts(transfer_menu_app(), "[updir]"), (2, 1));
        // Remote pane: Download (toolbar + menu), no Upload menu item.
        assert_eq!(
            menu_transfer_counts(transfer_menu_app(), "down.txt"),
            (1, 2)
        );
        assert_eq!(
            menu_transfer_counts(transfer_menu_app(), "[downdir]"),
            (1, 2)
        );
    }

    #[test]
    fn context_menu_uploads_whole_selection() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let local_dir = server.root.join("local");
        std::fs::create_dir_all(&local_dir).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(local_dir.join(name), name.as_bytes()).unwrap();
        }

        let mut site = server.site.clone();
        site.local_dir = local_dir.to_string_lossy().into_owned();
        let mut app = App::test_instance();
        app.sites.push(site);
        app.sites_sel = Some(0);
        let mut harness = start(app);
        harness.get_by_label("Connect").click();
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness
                .state()
                .conns
                .first()
                .map(|c| c.remote.is_some() && !c.remote_loading)
                .unwrap_or(false)
            {
                break;
            }
        }
        assert!(harness.state().conns[0].remote.is_some());

        harness.state_mut().conns[0]
            .local_sel
            .extend(["a.txt".to_string(), "b.txt".to_string()]);
        harness.run();

        // Right-click one selected row; Upload must take the whole selection.
        let pos = center(&harness.get_by_label("b.txt"));
        click_at(&mut harness, pos, egui::PointerButton::Secondary);
        harness.get_all_by_label("Upload").last().unwrap().click();
        harness.step();

        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if server.root.join("a.txt").exists() && server.root.join("b.txt").exists() {
                break;
            }
        }
        assert!(server.root.join("a.txt").exists(), "a.txt not uploaded");
        assert!(server.root.join("b.txt").exists(), "b.txt not uploaded");
        assert!(
            !server.root.join("c.txt").exists(),
            "unselected file uploaded"
        );
    }

    #[test]
    fn transfer_names_follow_selection() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = transfer_menu_app();
        let tab = &mut app.conns[0];
        tab.local_sel
            .extend(["up.txt".to_string(), "updir".to_string()]);
        tab.remote_sel.insert("down.txt".to_string());

        assert_eq!(
            app.transfer_names(0, Side::Local, "up.txt"),
            ["updir", "up.txt"]
        );
        assert_eq!(
            app.transfer_names(0, Side::Remote, "down.txt"),
            ["down.txt"]
        );
        // Clicked row outside the selection: only that row transfers.
        assert_eq!(app.transfer_names(0, Side::Remote, "downdir"), ["downdir"]);
    }

    #[cfg(unix)]
    #[test]
    fn refresh_keeps_only_existing_selection() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("a.txt"), b"a").unwrap();
        std::fs::write(local.join("b.txt"), b"b").unwrap();

        app.conns[0]
            .local_sel
            .extend(["a.txt".to_string(), "gone.txt".to_string()]);
        app.conns[0].local_anchor = Some("gone.txt".into());
        app.refresh_local(0);
        assert_eq!(app.conns[0].local_sel, HashSet::from(["a.txt".to_string()]));
        assert_eq!(app.conns[0].local_anchor, None);

        let id = app.conns[0].id;
        let path = app.conns[0].remote_path.clone();
        app.conns[0]
            .remote_sel
            .extend(["b.txt".to_string(), "gone.txt".to_string()]);
        app.conns[0].remote_anchor = Some("gone.txt".into());
        app.tx
            .send(Event::Listed {
                conn: id,
                path,
                result: Ok(vec![
                    Entry {
                        name: "b.txt".into(),
                        is_dir: false,
                        is_file: true,
                        size: 1,
                        modified: None,
                    },
                    Entry {
                        name: "a.txt".into(),
                        is_dir: false,
                        is_file: true,
                        size: 1,
                        modified: None,
                    },
                ]),
            })
            .unwrap();
        app.drain_events();
        assert_eq!(
            app.conns[0].remote_sel,
            HashSet::from(["b.txt".to_string()])
        );
        assert_eq!(app.conns[0].remote_anchor, None);

        // Navigation still starts with a clean selection.
        app.conns[0].local_sel.insert("a.txt".into());
        app.conns[0].local_anchor = Some("a.txt".into());
        app.navigate_local(0, local);
        assert!(app.conns[0].local_sel.is_empty());
        assert_eq!(app.conns[0].local_anchor, None);
    }

    #[test]
    fn local_listing_respects_follow_symlinks() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let dir = std::env::temp_dir().join(format!("sftpr-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();

        let no_follow = list_local(&dir, false, false, false).unwrap();
        let link = no_follow.iter().find(|e| e.name == "link").unwrap();
        assert!(!link.is_dir, "symlink must stay a plain entry");

        let follow = list_local(&dir, false, true, false).unwrap();
        assert!(follow.iter().find(|e| e.name == "link").unwrap().is_dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn event_drain_is_bounded_per_frame() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        for i in 0..MAX_EVENTS_PER_FRAME + 5 {
            app.tx.send(Event::Toast(format!("m{i}"))).unwrap();
        }
        assert!(!app.drain_events(), "burst must spill to the next frame");
        assert!(app.drain_events(), "remaining events drain next");
    }

    #[test]
    fn connect_failure_clears_stale_hostkey_prompt() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        let (reply, _rx) = oneshot::channel();
        app.hostkey = Some(HostKeyUi {
            conn: 1,
            host: "example.org".into(),
            port: 22,
            fingerprint: "fp".into(),
            changed: false,
            reply: Some(reply),
        });
        app.tx
            .send(Event::ConnectFailed {
                conn: 1,
                err: "Connection timed out after 45 seconds".into(),
            })
            .unwrap();
        app.drain_events();
        assert!(app.hostkey.is_none());
    }

    #[test]
    fn history_status_distinguishes_cancelled() {
        assert_eq!(history_status(TStatus::Done), "success");
        assert_eq!(history_status(TStatus::Failed), "failed");
        assert_eq!(history_status(TStatus::Cancelled), "cancelled");
    }

    #[test]
    fn transfer_rows_flatten_and_collapse() {
        let groups = vec![
            TransferGroup {
                id: 1,
                label: "one".into(),
                indices: vec![0],
            },
            TransferGroup {
                id: 2,
                label: "two".into(),
                indices: vec![1, 2, 3],
            },
        ];
        assert_eq!(
            transfer_rows(&groups, &HashSet::new()),
            vec![
                TransferRow::Single(0),
                TransferRow::Group(1),
                TransferRow::Child(1),
                TransferRow::Child(2),
                TransferRow::Child(3),
            ]
        );
        let collapsed: HashSet<u64> = [2].into_iter().collect();
        assert_eq!(
            transfer_rows(&groups, &collapsed),
            vec![TransferRow::Single(0), TransferRow::Group(1)]
        );
    }

    #[test]
    fn hidden_context_menu_item_is_not_rendered() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.prefs.hidden_menu.push("delete".into());
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("keep.txt"), b"x").unwrap();
        app.refresh_local(0);

        let mut harness = start(app);
        let node = harness.get_by_label("keep.txt");
        let rect = node.raw_bounds().expect("bounds");
        let pos = egui::Pos2::new(200.0, ((rect.y0 + rect.y1) / 2.0) as f32);
        click_at(&mut harness, pos, egui::PointerButton::Secondary);
        assert_eq!(harness.get_all_by_label("Delete").count(), 1);
        assert_eq!(harness.get_all_by_label("Rename").count(), 2);
    }

    #[test]
    fn tab_context_menu_closes_others() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab_named(&mut app, 1, "First");
        test_tab_named(&mut app, 2, "Second");
        app.view = View::Conn(0);

        let mut harness = start(app);
        let pos = center(&harness.get_by_label("First"));
        click_at(&mut harness, pos, egui::PointerButton::Secondary);
        harness.get_by_label("Close other tabs").click();
        harness.run();
        assert_eq!(harness.state().conns.len(), 1);
        assert_eq!(harness.state().conns[0].title, "First");
        assert_eq!(harness.state().view, View::Conn(0));
    }

    #[test]
    fn terminal_key_routing() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        let site = Site {
            name: "term".into(),
            host: "example.org".into(),
            connection_type: "SSH Terminal".into(),
            ..Default::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tab = TermTab::new(1, site);
        tab.output = "ready".into();
        tab.status = "Closed".into();
        tab.input = Some(TermInput::Ssh(tx));
        app.terms.push(tab);
        app.view = View::Term(0);

        let mut harness = start(app);
        click_at(
            &mut harness,
            egui::Pos2::new(400.0, 300.0),
            egui::PointerButton::Primary,
        );

        harness
            .input_mut()
            .events
            .push(egui::Event::Text("ls".into()));
        harness.press_key(egui::Key::Enter);
        harness.run();
        let mut sent = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let crate::terminal::TermCmd::Data(data) = cmd {
                sent.extend(data);
            }
        }
        assert_eq!(String::from_utf8_lossy(&sent), "ls\r");

        harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::C);
        harness.run();
        let mut sent = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let crate::terminal::TermCmd::Data(data) = cmd {
                sent.extend(data);
            }
        }
        assert_eq!(sent, vec![0x03]);

        // Ctrl+W belongs to the shell, not the tab bar.
        harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::W);
        harness.run();
        let mut sent = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let crate::terminal::TermCmd::Data(data) = cmd {
                sent.extend(data);
            }
        }
        assert_eq!(sent, vec![0x17]);
        assert_eq!(harness.state().terms.len(), 1);
    }

    #[test]
    fn connect_through_ui_lists_remote_directory() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        std::fs::write(server.root.join("hello.txt"), b"hi").unwrap();

        let mut app = App::test_instance();
        app.sites.push(server.site.clone());
        app.sites_sel = Some(0);
        let mut harness = start(app);
        assert!(!harness.get_by_label("Connect").is_disabled());
        harness.get_by_label("Connect").click();

        let mut connected = false;
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            let state = harness.state();
            if let Some(tab) = state.conns.first() {
                connected = tab.remote.is_some() && !tab.remote_loading;
                if connected {
                    break;
                }
            }
        }
        assert!(connected, "UI connection did not complete");
        harness.run();
        let state = harness.state();
        assert_eq!(state.conns[0].status, "Connected");
        assert_eq!(state.conns[0].remote_path, "/");
        assert!(harness.query_by_label("hello.txt").is_some());
    }

    #[test]
    fn compares_open_folders_and_queues_selected_files() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let local = server.root.join("local");
        std::fs::create_dir(&local).unwrap();
        std::fs::write(local.join("upload.txt"), b"upload").unwrap();
        std::fs::write(server.root.join("download.txt"), b"download").unwrap();
        std::fs::write(local.join("report.txt"), b"updated report").unwrap();
        std::fs::write(server.root.join("report.txt"), b"old").unwrap();
        std::fs::create_dir(server.root.join("folder-only")).unwrap();
        let set_time = |path: &Path, elapsed| {
            std::fs::write(path, b"same size").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + elapsed)
                .unwrap();
        };
        set_time(&local.join("same.txt"), Duration::from_millis(42_500));
        set_time(&server.root.join("same.txt"), Duration::from_secs(42));
        set_time(&local.join("newer.txt"), Duration::from_secs(43));
        set_time(&server.root.join("newer.txt"), Duration::from_secs(42));

        let mut app = App::test_instance();
        let mut site = server.site.clone();
        site.local_dir = local.to_string_lossy().into_owned();
        app.sites.push(site);
        app.sites_sel = Some(0);
        app.prefs.overwrite = true;
        let mut harness = start(app);
        macro_rules! wait_for {
            ($condition:expr) => {{
                let deadline = Instant::now() + Duration::from_secs(5);
                while !($condition) && Instant::now() < deadline {
                    harness.step();
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    $condition,
                    "timed out waiting for {}",
                    stringify!($condition)
                );
            }};
        }
        harness.get_by_label("Connect").click();
        wait_for!(harness
            .state()
            .conns
            .first()
            .is_some_and(|tab| tab.remote.is_some() && !tab.remote_loading));
        harness.get_by_label("Compare folders").click();
        wait_for!(
            matches!(
                &harness.state().dialog,
                Some(Dialog::Compare(FolderComparison {
                    state: ComparisonState::Ready(_),
                    ..
                }))
            ) && harness.query_by_label("Size differs").is_some()
        );
        assert!(harness.query_by_label("Local newer").is_some());
        assert!(harness
            .query_by_role_and_label(Role::CheckBox, "same.txt")
            .is_none());
        assert!(harness
            .query_by_role_and_label(Role::CheckBox, "folder-only")
            .is_none());
        assert!(harness.get_by_label("Queue uploads").is_disabled());

        harness
            .get_by_role_and_label(Role::CheckBox, "upload.txt")
            .click();
        harness.step();
        assert!(harness.get_by_label("Queue downloads").is_disabled());
        harness.get_by_label("Queue uploads").click();
        wait_for!(
            std::fs::read(server.root.join("upload.txt")).is_ok_and(|bytes| bytes == b"upload")
        );
        assert!(!local.join("download.txt").exists());

        harness.get_by_label("Compare folders").click();
        wait_for!(
            matches!(
                &harness.state().dialog,
                Some(Dialog::Compare(FolderComparison {
                    state: ComparisonState::Ready(_),
                    ..
                }))
            ) && harness
                .query_by_role_and_label(Role::CheckBox, "download.txt")
                .is_some()
        );
        harness
            .get_by_role_and_label(Role::CheckBox, "download.txt")
            .click();
        harness.step();
        harness.get_by_label("Queue downloads").click();
        wait_for!(std::fs::read(local.join("download.txt")).is_ok_and(|bytes| bytes == b"download"));

        harness.get_by_label("Compare folders").click();
        wait_for!(
            matches!(
                &harness.state().dialog,
                Some(Dialog::Compare(FolderComparison {
                    state: ComparisonState::Ready(_),
                    ..
                }))
            ) && harness.query_by_label("Size differs").is_some()
        );
        harness
            .get_by_role_and_label(Role::CheckBox, "report.txt")
            .click();
        harness.step();
        harness.get_by_label("Queue uploads").click();
        wait_for!(harness.query_by_label("Replace").is_some());
        assert_eq!(
            std::fs::read(server.root.join("report.txt")).unwrap(),
            b"old"
        );
    }

    #[test]
    fn resolves_upload_and_download_conflicts_without_blocking_other_files() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let local = server.root.join("local");
        std::fs::create_dir(&local).unwrap();
        for name in [
            "replace.txt",
            "keep.txt",
            "skip.txt",
            "changed.txt",
            "batch-a.txt",
            "batch-b.txt",
            "batch-c.txt",
            "separate.txt",
        ] {
            std::fs::write(local.join(name), b"local").unwrap();
            std::fs::write(server.root.join(name), b"remote").unwrap();
        }
        std::fs::write(local.join("unrelated.txt"), b"other").unwrap();

        let mut site = server.site.clone();
        site.local_dir = local.to_string_lossy().into_owned();
        let mut app = App::test_instance();
        app.prefs.max_concurrent = 1;
        app.prefs.clear_completed = false;
        app.sites.push(site);
        app.sites_sel = Some(0);
        let mut harness = start(app);
        macro_rules! wait_for {
            ($condition:expr) => {{
                let deadline = Instant::now() + Duration::from_secs(5);
                while !($condition) && Instant::now() < deadline {
                    harness.step();
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    $condition,
                    "timed out waiting for {}",
                    stringify!($condition)
                );
                harness.step();
            }};
        }
        harness.get_by_label("Connect").click();
        wait_for!(harness
            .state()
            .conns
            .first()
            .is_some_and(|tab| tab.remote.is_some() && !tab.remote_loading));
        let remote = harness.state().conns[0].remote.clone().unwrap();

        harness.state_mut().start_upload(
            0,
            remote.clone(),
            &["replace.txt".into(), "unrelated.txt".into()],
        );
        wait_for!(
            harness.query_by_label("Replace").is_some()
                && server.root.join("unrelated.txt").exists()
        );
        assert_eq!(
            std::fs::read(server.root.join("replace.txt")).unwrap(),
            b"remote"
        );
        harness.state_mut().save_state();
        let saved = session::load_queue();
        assert!(saved
            .iter()
            .any(|job| job.remote_path == "/replace.txt" && !job.overwrite));
        harness.get_by_label("Replace").click();
        wait_for!(std::fs::read(server.root.join("replace.txt")).unwrap() == b"local");

        harness.state_mut().start_download(
            0,
            remote.clone(),
            &["/keep.txt".into(), "/skip.txt".into()],
        );
        wait_for!(harness.query_by_label("Keep both").is_some());
        let transfer = harness
            .state()
            .transfers
            .iter()
            .find(|t| t.status == TStatus::Conflict)
            .unwrap();
        let copy = local.join(copy_name(
            transfer.job.local_path.file_name().unwrap(),
            transfer.id,
        ));
        harness.get_by_label("Keep both").click();
        wait_for!(copy.exists() && harness.query_by_label("Skip").is_some());
        harness.get_by_label("Skip").click();
        wait_for!(harness
            .state()
            .transfers
            .iter()
            .any(|t| t.status == TStatus::Skipped));
        assert_eq!(std::fs::read(copy).unwrap(), b"remote");
        assert_eq!(std::fs::read(local.join("keep.txt")).unwrap(), b"local");
        assert_eq!(std::fs::read(local.join("skip.txt")).unwrap(), b"local");

        harness
            .state_mut()
            .start_download(0, remote.clone(), &["/changed.txt".into()]);
        wait_for!(harness.query_by_label("Replace").is_some());
        let changed = local.join("changed.txt");
        std::fs::write(&changed, b"updated after conflict").unwrap();
        harness.get_by_label("Replace").click();
        wait_for!(harness
            .state()
            .transfers
            .iter()
            .any(|t| t.status == TStatus::Failed));
        assert_eq!(std::fs::read(changed).unwrap(), b"updated after conflict");
        assert!(std::fs::read_dir(&local).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".sftpr-")
        }));
        harness.state_mut().paused = true;
        harness.state_mut().start_download(
            0,
            remote.clone(),
            &[
                "batch-a.txt".into(),
                "batch-b.txt".into(),
                "batch-c.txt".into(),
            ],
        );
        wait_for!(
            harness
                .state()
                .transfers
                .iter()
                .filter(|t| t.status == TStatus::Queued)
                .count()
                == 3
        );
        {
            let app = harness.state_mut();
            app.prefs.max_concurrent = 2;
            app.paused = false;
            app.pump();
            app.paused = true;
        }
        wait_for!(
            harness
                .state()
                .transfers
                .iter()
                .filter(|t| t.status == TStatus::Conflict)
                .count()
                == 2
        );
        harness.state_mut().save_state();
        let saved = session::load_queue();
        assert_eq!(saved.len(), 3);
        assert!(saved[0].batch_id.is_some());
        assert!(saved.iter().all(|job| job.batch_id == saved[0].batch_id));
        assert!(harness
            .query_by_label("Apply to remaining conflicts in this batch")
            .is_some());
        harness
            .get_by_label("Apply to remaining conflicts in this batch")
            .click();
        harness.run_steps(2);
        harness.get_by_label("Skip").click();
        harness.run_steps(2);
        let app = harness.state_mut();
        app.paused = false;
        app.prefs.max_concurrent = 1;
        app.pump();
        app.start_download(0, remote.clone(), &["separate.txt".into()]);
        wait_for!(harness
            .state()
            .transfers
            .iter()
            .any(|t| t.job.remote_path == "/separate.txt" && t.status == TStatus::Conflict));
        for name in ["/batch-a.txt", "/batch-b.txt", "/batch-c.txt"] {
            assert!(harness
                .state()
                .transfers
                .iter()
                .any(|t| t.job.remote_path == name && t.status == TStatus::Skipped));
        }
        std::fs::write(server.root.join("reconnect.txt"), b"after reconnect").unwrap();
        harness.state_mut().paused = true;
        harness
            .state_mut()
            .start_download(0, remote.clone(), &["reconnect.txt".into()]);
        wait_for!(harness
            .state()
            .transfers
            .iter()
            .any(|t| t.job.remote_path == "/reconnect.txt" && t.status == TStatus::Queued));
        harness.state().rt.block_on(remote.disconnect_for_test());
        let app = harness.state_mut();
        app.paused = false;
        app.pump();
        wait_for!(harness
            .state()
            .transfers
            .iter()
            .any(|t| t.job.remote_path == "/reconnect.txt" && t.status == TStatus::Done));
        assert_eq!(
            std::fs::read(local.join("reconnect.txt")).unwrap(),
            b"after reconnect"
        );
        assert!(!Arc::ptr_eq(
            &remote,
            harness.state().conns[0].remote.as_ref().unwrap()
        ));
    }

    #[test]
    fn failed_transfers_remove_partial_destinations() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let local_dir = server.root.join("local");
        std::fs::create_dir_all(&local_dir).unwrap();
        std::fs::write(local_dir.join("ok.txt"), b"ok").unwrap();
        std::fs::write(local_dir.join("failwrite.txt"), b"payload").unwrap();
        std::fs::write(server.root.join("failread.bin"), b"remote").unwrap();

        let mut site = server.site.clone();
        site.local_dir = local_dir.to_string_lossy().into_owned();
        let mut app = App::test_instance();
        app.sites.push(site);
        app.sites_sel = Some(0);
        let mut harness = start(app);
        harness.get_by_label("Connect").click();
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness
                .state()
                .conns
                .first()
                .map(|c| c.remote.is_some() && !c.remote_loading)
                .unwrap_or(false)
            {
                break;
            }
        }
        let remote = harness.state().conns[0].remote.clone().expect("connected");
        harness
            .state_mut()
            .start_upload(0, remote.clone(), &["ok.txt".to_string()]);
        let fail_dir = server.root.join("failwrite");
        std::fs::create_dir(&fail_dir).unwrap();
        harness.state_mut().navigate_remote(0, "/failwrite".into());
        harness
            .state_mut()
            .start_upload(0, remote.clone(), &["failwrite.txt".to_string()]);
        harness.state_mut().navigate_remote(0, "/".into());
        harness
            .state_mut()
            .start_download(0, remote, &["/failread.bin".to_string()]);

        for _ in 0..200 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            let state = harness.state();
            if !state.transfers.is_empty()
                && state.transfers.iter().all(|t| {
                    !matches!(
                        t.status,
                        TStatus::Queued | TStatus::Active | TStatus::Conflict
                    )
                })
            {
                break;
            }
        }
        let statuses: Vec<&str> = harness
            .state()
            .transfers
            .iter()
            .map(|t| match t.status {
                TStatus::Done => "done",
                TStatus::Failed => "failed",
                TStatus::Cancelled => "cancelled",
                TStatus::Queued => "queued",
                TStatus::Active => "active",
                TStatus::Conflict => "conflict",
                TStatus::Skipped => "skipped",
            })
            .collect();
        assert_eq!(statuses.iter().filter(|s| **s == "done").count(), 1);
        assert_eq!(statuses.iter().filter(|s| **s == "failed").count(), 2);
        assert_eq!(std::fs::read(server.root.join("ok.txt")).unwrap(), b"ok");
        assert!(
            std::fs::read_dir(fail_dir).unwrap().next().is_none(),
            "partial upload left behind: {statuses:?}"
        );
        assert!(
            !local_dir.join("failread.bin").exists(),
            "partial download left behind: {statuses:?}"
        );
    }

    #[test]
    fn restores_a_checkpointed_download_on_app_restart() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let local_dir = server.root.join("local");
        std::fs::create_dir_all(&local_dir).unwrap();

        let mut site = server.site.clone();
        site.local_dir = local_dir.to_string_lossy().into_owned();
        let mut app = App::test_instance();
        app.sites.push(site.clone());
        app.sites_sel = Some(0);
        let mut harness = start(app);
        harness.get_by_label("Connect").click();
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness
                .state()
                .conns
                .first()
                .map(|c| c.remote.is_some() && !c.remote_loading)
                .unwrap_or(false)
            {
                break;
            }
        }
        let tab = &harness.state().conns[0];
        let conn = tab.id;
        let remote = tab.remote.clone().expect("connected");
        let destination = local_dir.join("interrupted.bin");
        let token = remote::new_resume_id().unwrap();

        let payload = b"first and remaining data";
        std::fs::write(server.root.join("interrupted.bin"), payload).unwrap();
        let job = Job {
            conn,
            direction: Direction::Download,
            remote_path: "/interrupted.bin".into(),
            local_path: destination.clone(),
            size: payload.len() as u64,
            overwrite: false,
            site_name: "test".into(),
            host: "127.0.0.1".into(),
            user: "test".into(),
            batch_id: 1,
            batch_label: "test".into(),
            resume_id: Some(token),
            remote,
        };
        let stage = rt.block_on(remote::stage_download_for_test(&job, &payload[..5]));
        harness.state_mut().transfers.push(Transfer {
            id: 99,
            job,
            status: TStatus::Active,
            done: 5,
            speed: 0.0,
            error: None,
            cancel: Arc::new(AtomicBool::new(false)),
            started: None,
            retries: 0,
            conflict: None,
            replacement: None,
            copy_requested: false,
        });
        harness.state_mut().save_state();

        let queued = crate::session::load_queue();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].direction, "download");
        assert_eq!(queued[0].remote_path, "/interrupted.bin");
        assert_eq!(queued[0].resume_id, Some(token));
        assert!(!destination.exists());
        drop(harness);

        let mut restarted = App::test_instance();
        restarted.sites.push(site);
        restarted.prefs.session_restore = "never".into();
        restarted.prefs.clear_completed = false;
        restarted.startup();
        let mut harness = Harness::builder()
            .with_size([1280.0, 800.0])
            .build_state(|ctx, app| app.ui(ctx), restarted);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !harness
            .state()
            .transfers
            .iter()
            .any(|t| t.status == TStatus::Done)
            && Instant::now() < deadline
        {
            harness.step();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read(destination).unwrap(), payload);
        assert_eq!(harness.state().transfers[0].job.resume_id, Some(token));
        assert!(!stage.exists());
    }

    #[test]
    fn drag_and_drop_uploads_file() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let local_dir = server.root.join("local");
        std::fs::create_dir_all(&local_dir).unwrap();
        std::fs::write(local_dir.join("upload.txt"), b"payload").unwrap();

        let mut site = server.site.clone();
        site.local_dir = local_dir.to_string_lossy().into_owned();
        let mut app = App::test_instance();
        app.sites.push(site);
        app.sites_sel = Some(0);
        let mut harness = start(app);
        harness.get_by_label("Connect").click();
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness
                .state()
                .conns
                .first()
                .map(|c| c.remote.is_some() && !c.remote_loading)
                .unwrap_or(false)
            {
                break;
            }
        }
        assert!(harness.state().conns[0].remote.is_some());

        let rect = harness
            .get_by_label("upload.txt")
            .raw_bounds()
            .expect("bounds");
        let y = ((rect.y0 + rect.y1) / 2.0) as f32;
        let modifiers = egui::Modifiers::default();
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::Pos2::new(200.0, y)));
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: egui::Pos2::new(200.0, y),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers,
        });
        harness.step();
        for x in [240.0, 400.0, 700.0, 820.0] {
            harness
                .input_mut()
                .events
                .push(egui::Event::PointerMoved(egui::Pos2::new(x, 300.0)));
            harness.step();
        }
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: egui::Pos2::new(820.0, 300.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        });
        harness.step();

        let remote_file = server.root.join("upload.txt");
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if std::fs::read(&remote_file).is_ok_and(|data| data == b"payload") {
                break;
            }
        }
        assert_eq!(std::fs::read(&remote_file).unwrap(), b"payload");
    }

    #[test]
    fn drag_and_drop_uploads_directory_tree() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let local_dir = server.root.join("local");
        std::fs::create_dir_all(local_dir.join("tree/sub")).unwrap();
        std::fs::create_dir_all(local_dir.join("tree/empty")).unwrap();
        std::fs::write(local_dir.join("tree/a.txt"), b"a").unwrap();
        std::fs::write(local_dir.join("tree/sub/b.txt"), b"b").unwrap();

        let mut site = server.site.clone();
        site.local_dir = local_dir.to_string_lossy().into_owned();
        let mut app = App::test_instance();
        app.sites.push(site);
        app.sites_sel = Some(0);
        let mut harness = start(app);
        harness.get_by_label("Connect").click();
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness
                .state()
                .conns
                .first()
                .map(|c| c.remote.is_some() && !c.remote_loading)
                .unwrap_or(false)
            {
                break;
            }
        }
        assert!(harness.state().conns[0].remote.is_some());

        let rect = harness.get_by_label("[tree]").raw_bounds().expect("bounds");
        let y = ((rect.y0 + rect.y1) / 2.0) as f32;
        let modifiers = egui::Modifiers::default();
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::Pos2::new(200.0, y)));
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: egui::Pos2::new(200.0, y),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers,
        });
        harness.step();
        for x in [240.0, 400.0, 700.0, 820.0] {
            harness
                .input_mut()
                .events
                .push(egui::Event::PointerMoved(egui::Pos2::new(x, 300.0)));
            harness.step();
        }
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: egui::Pos2::new(820.0, 300.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        });
        harness.step();

        let a = server.root.join("tree/a.txt");
        let b = server.root.join("tree/sub/b.txt");
        for _ in 0..150 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness
                .state()
                .transfers
                .iter()
                .filter(|t| t.status == TStatus::Done)
                .count()
                >= 2
            {
                break;
            }
        }
        assert_eq!(std::fs::read(&a).unwrap(), b"a");
        assert_eq!(std::fs::read(&b).unwrap(), b"b");
        assert!(server.root.join("tree/empty").is_dir());

        // Post-transfer refreshes keep requesting repaints, so settle by
        // stepping rather than waiting for `run` to quiesce.
        for _ in 0..20 {
            harness.step();
            if harness.query_by_label_contains("2/2 files").is_some() {
                break;
            }
        }
        assert!(harness.query_by_label("Upload → /").is_some());
        assert!(harness.query_by_label_contains("2/2 files").is_some());
    }

    #[test]
    fn close_dialog_reports_sessions_not_completed_transfers() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.prefs.session_restore = "ask".into();
        app.dialog = Some(Dialog::CloseConfirm);
        assert!(app.exit_confirmation_needed());

        let harness = start(app);
        assert!(harness.query_by_label("Quit sftpr?").is_some());
        assert!(harness
            .query_all_by_value("1 open SFTP session(s).")
            .next()
            .is_some());
        let text = format!("{harness:?}");
        assert!(!text.contains("transfer(s) are still unfinished"));
        assert!(!text.contains("Queued transfers"));

        let mut quiet = App::test_instance();
        test_tab(&mut quiet);
        quiet.prefs.session_restore = "always".into();
        assert!(!quiet.exit_confirmation_needed());
    }

    #[test]
    fn auth_failure_prompts_and_saves_new_password() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let mut site = server.site.clone();
        site.password = "wrong".into();
        let mut app = App::test_instance();
        app.sites.push(site);
        app.sites_sel = Some(0);
        let mut harness = start(app);
        harness.get_by_label("Connect").click();

        let mut prompted = false;
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness.state().password_prompt.is_some() {
                prompted = true;
                break;
            }
        }
        assert!(prompted, "authentication prompt did not appear");
        assert_eq!(harness.state().conns[0].status, "Authentication failed");

        let input = harness.get_by_role(Role::PasswordInput);
        input.type_text("test");
        harness.run();
        let connects: Vec<_> = harness.get_all_by_label("Connect").collect();
        connects.last().expect("dialog Connect").click();

        let mut connected = false;
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(20));
            if harness
                .state()
                .conns
                .first()
                .map(|c| c.remote.is_some() && !c.remote_loading)
                .unwrap_or(false)
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "retry did not connect");
        assert!(harness.state().password_prompt.is_none());
        assert_eq!(harness.state().sites[0].password, "test");
        let (sites, _, _) = config::load();
        assert_eq!(sites[0].password, "test");
    }

    #[test]
    fn drag_from_local_to_remote_is_tracked() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.conns[0].focus = Side::Local;
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("drag.txt"), b"x").unwrap();
        app.refresh_local(0);

        let mut harness = start(app);
        let rect = harness
            .get_by_label("drag.txt")
            .raw_bounds()
            .expect("bounds");
        let y = ((rect.y0 + rect.y1) / 2.0) as f32;
        let modifiers = egui::Modifiers::default();

        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::Pos2::new(200.0, y)));
        harness.step();
        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: egui::Pos2::new(200.0, y),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers,
        });
        harness.step();
        for x in [240.0, 400.0, 700.0, 820.0] {
            harness
                .input_mut()
                .events
                .push(egui::Event::PointerMoved(egui::Pos2::new(x, 300.0)));
            harness.step();
        }

        let drag = harness.state().drag.as_ref().expect("drag tracked");
        assert_eq!(drag.side, Side::Local);
        assert_eq!(drag.names, vec!["drag.txt"]);
        assert_eq!(
            harness.state().hover_pane,
            Some((harness.state().conns[0].id, Side::Remote))
        );

        harness.input_mut().events.push(egui::Event::PointerButton {
            pos: egui::Pos2::new(820.0, 300.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        });
        harness.step();
        harness.run();
        assert!(harness.state().drag.is_none());
    }

    #[test]
    fn history_dialog_exports_file() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        history::clear();
        history::log(HistoryEntry {
            timestamp: "2026-01-01T00:00:00+00:00".into(),
            epoch: 0.0,
            source_path: "/src".into(),
            destination_path: "/dst".into(),
            direction: "upload".into(),
            hostname: "h".into(),
            username: "u".into(),
            file_size: 4,
            status: "success".into(),
            error_message: None,
            duration: None,
        });
        let out = config::config_dir().join("export.json");
        std::fs::create_dir_all(config::config_dir()).unwrap();
        let mut harness = start(App::test_instance());
        harness.get_by_label("History").click();
        harness.run();
        harness.state_mut().export_path = out.to_string_lossy().into_owned();
        harness.get_by_label("Export").click();
        harness.run();
        let text = std::fs::read_to_string(&out).expect("export written");
        assert!(text.contains("/src"));
    }

    #[test]
    fn view_edit_opens_local_file() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.conns[0].focus = Side::Local;
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("notes.txt"), b"hello editor").unwrap();
        app.refresh_local(0);
        app.conns[0].local_sel.insert("notes.txt".into());

        let mut harness = start(app);
        let views: Vec<_> = harness.get_all_by_label("View").collect();
        views.last().expect("toolbar View").click();
        harness.run();
        assert!(harness.query_by_label("View/Edit notes.txt").is_some());
        assert!(harness.query_all_by_value("hello editor").next().is_some());
    }

    #[test]
    fn settings_context_menu_visibility_toggle() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut harness = start(App::test_instance());
        harness.get_by_label("View").click();
        harness.run();
        harness.get_by_label("Settings...").click();
        harness.run();
        harness.get_by_label("Open").click();
        harness.run();
        assert!(harness
            .state()
            .prefs
            .hidden_menu
            .iter()
            .any(|id| id == "open"));
    }

    #[test]
    fn decode_preview_image_handles_png_and_garbage() {
        let png = test_png();
        let decoded = decode_preview_image(&png).expect("png");
        assert_eq!(decoded.size, [3, 2]);
        assert!(decode_preview_image(b"not an image").is_err());
    }

    #[test]
    fn preview_decodes_image_in_background() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.prefs.preview_visible = true;
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("pic.png"), test_png()).unwrap();

        let mut harness = start(app);
        harness.state_mut().start_preview(0, Side::Local, "pic.png");
        for _ in 0..100 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(10));
            if harness.state().conns[0].preview.texture.is_some() {
                break;
            }
        }
        let preview = &harness.state().conns[0].preview;
        assert!(
            preview.texture.is_some(),
            "preview failed: {}",
            preview.error
        );
        assert!(preview.error.is_empty());
        assert_eq!(preview.texture.as_ref().unwrap().size(), [3, 2]);
    }

    fn test_png() -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(3, 2, image::Rgba([9, 8, 7, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    #[test]
    fn editor_close_warns_about_unsaved_changes() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.conns[0].focus = Side::Local;
        let local = PathBuf::from(&app.conns[0].local_path);
        std::fs::write(local.join("notes.txt"), b"hello editor").unwrap();
        app.refresh_local(0);
        app.conns[0].local_sel.insert("notes.txt".into());
        let mut harness = start(app);

        let views: Vec<_> = harness.get_all_by_label("View").collect();
        views.last().expect("toolbar View").click();
        harness.run();
        assert!(harness.state().file_editor.is_some());

        harness.state_mut().file_editor.as_mut().unwrap().dirty = true;
        harness.run();
        harness.get_by_label("Close").click();
        harness.run();
        assert!(harness.query_by_label_contains("Unsaved changes").is_some());
        assert!(harness.state().file_editor.is_some());

        let closes: Vec<_> = harness.get_all_by_label("Close").collect();
        closes.last().expect("dialog Close").click();
        harness.run();
        assert!(harness.state().file_editor.is_none());
    }

    #[test]
    fn ctrl_p_toggles_preview() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        let mut harness = start(app);
        harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::P);
        harness.run();
        assert!(harness.state().prefs.preview_visible);
    }

    #[test]
    fn ctrl_w_closes_tab() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        let mut harness = start(app);
        harness.press_key_modifiers(egui::Modifiers::CTRL, egui::Key::W);
        harness.run();
        assert!(harness.state().conns.is_empty());
        assert_eq!(harness.state().view, View::Sites);
    }

    #[test]
    fn f2_opens_rename_dialog() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        test_tab(&mut app);
        app.conns[0].focus = Side::Local;
        app.conns[0].local_sel.insert("anything".into());
        let mut harness = start(app);
        harness.press_key(egui::Key::F2);
        harness.run();
        assert!(matches!(
            harness.state().dialog,
            Some(Dialog::Input {
                kind: InputKind::Rename(Side::Local, _),
                ..
            })
        ));
    }

    #[test]
    fn settings_toolbar_reorder_and_reset() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut harness = start(App::test_instance());
        harness.get_by_label("View").click();
        harness.run();
        harness.get_by_label("Settings...").click();
        harness.run();

        let downs: Vec<_> = harness.get_all_by_label("Down").collect();
        assert!(downs.len() >= 2);
        downs[0].click();
        harness.run();
        assert_eq!(harness.state().prefs.toolbar[0].id, "upload");
        assert_eq!(harness.state().prefs.toolbar[1].id, "refresh");

        harness.get_by_label("Reset toolbar").click();
        harness.run();
        assert_eq!(harness.state().prefs.toolbar[0].id, "refresh");
    }

    #[test]
    fn terminal_tab_renders_output() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let mut app = App::test_instance();
        let site = Site {
            name: "term".into(),
            host: "example.org".into(),
            connection_type: "SSH Terminal".into(),
            ..Default::default()
        };
        let mut tab = TermTab::new(1, site);
        tab.output = "$ echo hello\nhello".into();
        tab.status = "Closed".into();
        app.terms.push(tab);
        app.view = View::Term(0);

        let harness = start(app);
        assert!(harness.query_by_label("term").is_some());
        assert!(harness.query_by_value("$ echo hello\nhello").is_some());
    }
}
