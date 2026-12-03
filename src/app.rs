//! egui front end: saved-site manager, SFTP connection tabs, terminals,
//! preview/editor panels, and the transfer queue.

mod dialogs;
mod panes;
mod transfers;
#[cfg(test)]
mod ui_tests;

use transfers::*;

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
    pending_passwords: HashMap<u64, PendingPassword>,
    file_editor: Option<FileEditor>,
    next_conn: u64,
    queue: TransferQueue,
    status: String,
    drag: Option<DragInfo>,
    hover_pane: Option<(u64, Side)>,
    history_entries: Vec<HistoryEntry>,
    export_path: String,
    export_format: String,
    allow_close: bool,
    pending_copy: Option<String>,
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
            pending_passwords: HashMap::new(),
            file_editor: None,
            next_conn: 1,
            queue: TransferQueue::default(),
            status,
            drag: None,
            hover_pane: None,
            history_entries: Vec::new(),
            export_path: config::home_dir()
                .join("transfer-history.json")
                .to_string_lossy()
                .into_owned(),
            export_format: "json".into(),
            allow_close: false,
            pending_copy: None,
        }
    }

    /// Minimal app for headless UI tests: no config load, no session/queue restore.
    #[cfg(test)]
    pub(crate) fn test_instance() -> Self {
        Self::build(Vec::new(), Prefs::default(), "Ready".into())
    }

    fn startup(&mut self) {
        self.queue.restore_queue = session::load_queue();
        // Remap saved IDs so all newly queued batches share one ID allocator.
        let mut batch_ids = HashMap::new();
        for job in &mut self.queue.restore_queue {
            let id = job.batch_id.unwrap_or(self.queue.next_batch);
            let batch_id = if job.batch_id.is_some() {
                *batch_ids.entry(id).or_insert_with(|| {
                    let next = self.queue.next_batch;
                    self.queue.next_batch += 1;
                    next
                })
            } else {
                self.queue.next_batch += 1;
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

    fn conn_index(&self, id: u64) -> Option<usize> {
        self.conns.iter().position(|c| c.id == id)
    }

    fn term_index(&self, id: u64) -> Option<usize> {
        self.terms.iter().position(|t| t.id == id)
    }

    fn tab_exists(&self, id: u64) -> bool {
        self.conn_index(id).is_some() || self.term_index(id).is_some()
    }

    fn busy(&self) -> bool {
        self.conns.iter().any(|c| c.connecting || c.remote_loading)
            || self
                .queue
                .transfers
                .iter()
                .any(|t| matches!(t.status, TStatus::Queued | TStatus::Active))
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
                self.pending_passwords.remove(&id);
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
                self.pending_passwords.remove(&id);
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
                self.pending_passwords.retain(|id, _| *id == keep.id);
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
                self.pending_passwords.retain(|id, _| *id == keep.id);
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
                    self.save_confirmed_password(conn);
                    self.refresh_remote(idx);
                    self.load_remote_tree_root(idx);
                    for t in &mut self.queue.transfers {
                        if t.job.conn == conn && t.status != TStatus::Active {
                            t.job.remote = remote.clone();
                        }
                    }
                    self.attach_restored_jobs(idx);
                    self.pump();
                }
                Event::ConnectFailed { conn, err } => {
                    self.pending_passwords.remove(&conn);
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
                    self.pending_passwords.remove(&conn);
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
                Event::Enqueue { jobs, cancelled } => {
                    if !cancelled.load(Ordering::Relaxed) {
                        self.enqueue(jobs);
                    }
                }
                Event::TransferSize { id, size } => {
                    if let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) {
                        t.job.size = size;
                        self.queue.queue_dirty = true;
                    }
                }
                Event::Progress { id, done, speed } => {
                    if let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) {
                        t.done = done;
                        t.speed = speed;
                    }
                }
                Event::Finished { id, result } => self.finish_transfer(id, result),
                Event::TransferConflict { id, conflict } => {
                    if let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) {
                        if t.cancel.load(Ordering::Relaxed) {
                            remote::discard_partial(self.rt.handle(), t.job.clone());
                            self.finish_transfer(id, Err(remote::TransferFailure::Cancelled));
                        } else {
                            t.status = TStatus::Conflict;
                            t.conflict = Some(conflict);
                            let choice = self.queue.batch_conflicts.get(&t.job.batch_id).copied();
                            if let Some(choice) = choice.filter(|choice| choice.applies_to(t)) {
                                self.resolve_transfer_conflict(id, choice);
                            } else {
                                self.queue.transfers_collapsed = false;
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
                    self.save_confirmed_password(term);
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
                    self.pending_passwords.remove(&term);
                    if let Some(tab) = self.terms.iter_mut().find(|t| t.id == term) {
                        tab.connected = false;
                        tab.status = reason.clone();
                        tab.input = None;
                        tab.append(format!("\n*** {reason} ***\n").as_bytes());
                    }
                }
                Event::TerminalError { term, err } => {
                    self.pending_passwords.remove(&term);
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
            self.queue.preparing.clone(),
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
            self.queue.preparing.clone(),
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

    fn save_confirmed_password(&mut self, tab: u64) {
        if let Some(pending) = self.pending_passwords.remove(&tab) {
            self.store_password(&pending.site_name, &pending.password);
        }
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
                    if ui.checkbox(&mut self.queue.paused, "Pause queue").changed()
                        && !self.queue.paused
                    {
                        self.pump();
                    }
                    if ui.button("History...").clicked() {
                        self.history_entries = history::load();
                        self.dialog = Some(Dialog::History);
                        ui.close_menu();
                    }
                    if ui.button("Clear finished").clicked() {
                        self.queue.transfers.retain(|t| {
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
            .default_height(if self.queue.transfers_collapsed {
                34.0
            } else {
                180.0
            })
            .min_height(34.0)
            .show(ctx, |ui| self.transfers_ui(ui));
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
        let site = if prompt.terminal {
            let Some(idx) = self.term_index(target) else {
                return;
            };
            let tab = &mut self.terms[idx];
            tab.site.password = prompt.password.clone();
            tab.connected = false;
            tab.input = None;
            tab.status = "Connecting...".into();
            tab.site.clone()
        } else {
            let Some(idx) = self.conn_index(target) else {
                return;
            };
            let tab = &mut self.conns[idx];
            tab.site.password = prompt.password.clone();
            tab.connecting = true;
            tab.status = "Connecting...".into();
            tab.site.clone()
        };
        if prompt.save {
            self.pending_passwords.insert(
                target,
                PendingPassword {
                    site_name: site.name.clone(),
                    password: prompt.password,
                },
            );
        } else {
            self.pending_passwords.remove(&target);
        }
        if prompt.terminal {
            terminal::spawn_ssh_terminal(self.rt.handle(), self.tx.clone(), target, site);
        } else {
            remote::spawn_connect(self.rt.handle(), self.tx.clone(), target, site);
        }
        self.status = "Reconnecting...".into();
    }

    fn cancel_password_prompt(&mut self) {
        let Some(prompt) = self.password_prompt.take() else {
            return;
        };
        self.pending_passwords.remove(&prompt.target);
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
            self.queue.transfers_collapsed = false;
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
        if self.queue.last_flush.elapsed() >= Duration::from_secs(1) {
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
