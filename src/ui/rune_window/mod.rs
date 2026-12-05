//! The SFTP browser in a native Rune window.
//!
//! It drives the backend crates — `config` for saved sites, `remote` for SSH/SFTP work and
//! the staged transfer engine, `events` for their reports, and `local` for the local listing.

use crate::config::{self, Prefs, Site};
use crate::events::Event;
use crate::history;
use crate::local::{list_local, read_preview_limited, sort_entries};
use crate::remote::{
    self, Direction, Entry, FileDetails, Job, Op, Remote, TransferConflict, TransferFailure,
};
use crate::session::{self, PendingJob, SavedSession};
use crate::terminal::{self, LocalTerm, TermInput};
use rune::tok::{self, type_};
use rune::{text_input, AppSpec, Cx, El, Key, KeyEvent, Mods, ScrollSpec, TextEdit, TextStyle, Tx};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

mod sheets;
#[cfg(test)]
mod tests;
mod views;

use sheets::sheet_overlay;
use views::{footer, header, panes, preview_panel, sites_panel, tab_bar, terminal_panel};

pub fn run() -> Result<(), String> {
    rune::App::new(AppSpec {
        min_size: Some((880.0, 560.0)),
        poll: Some(poll),
        scenes: &[
            ("demo", demo),
            ("sign-in", sign_in),
            ("new-folder", new_folder),
            ("shell", shell),
            ("compare", compare_scene),
        ],
        on_key: Some(keys),
        ..AppSpec::new("sftpr", (1280.0, 840.0), init, view)
    })
    .on_close_request(|s, _| {
        if s.request_quit() {
            rune::CloseResponse::Defer
        } else {
            rune::CloseResponse::Close
        }
    })
    .on_quit_request(|s, _| {
        if s.request_quit() {
            rune::QuitResponse::Defer
        } else {
            rune::QuitResponse::Quit
        }
    })
    .on_close(|s, _| {
        s.paused = true;
        s.pump();
        s.persist_queue();
    })
    .try_run()
}

/// How long a preview reads: enough for a readable page of a text file.
const PREVIEW_LIMIT: usize = 64 * 1024;

/// Maximum text size loaded into the built-in file editor.
const EDIT_LIMIT: usize = 512 * 1024;

/// How much shell output is kept.
const TERM_LIMIT: usize = 120_000;

/// Which column a listing is ordered by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Size,
    Modified,
}

impl SortKey {
    fn column(self) -> usize {
        match self {
            SortKey::Name => 0,
            SortKey::Size => 1,
            SortKey::Modified => 2,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Size => "size",
            SortKey::Modified => "date",
        }
    }

    fn next(self) -> Self {
        match self {
            SortKey::Name => SortKey::Size,
            SortKey::Size => SortKey::Modified,
            SortKey::Modified => SortKey::Name,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    OnlyLocal,
    OnlyRemote,
    Differs,
}

impl DiffKind {
    fn label(self) -> &'static str {
        match self {
            DiffKind::OnlyLocal => "only local",
            DiffKind::OnlyRemote => "only remote",
            DiffKind::Differs => "differs",
        }
    }
}

#[derive(Clone)]
struct CompareRow {
    name: String,
    kind: DiffKind,
    detail: String,
    selected: bool,
}

/// How the two open folders differ, by name.
#[derive(Default, Clone)]
struct Comparison {
    only_local: Vec<String>,
    only_remote: Vec<String>,
    /// Same name, different kind or size.
    differs: Vec<String>,
    rows: Vec<CompareRow>,
    same: usize,
}

impl Comparison {
    /// What a download would bring over: what only the server has, and what differs.
    #[cfg(test)]
    fn to_local(&self) -> Vec<String> {
        let mut names = self.only_remote.clone();
        names.extend(self.differs.iter().cloned());
        names
    }

    /// What an upload would send: what only this machine has, and what differs.
    #[cfg(test)]
    fn to_remote(&self) -> Vec<String> {
        let mut names = self.only_local.clone();
        names.extend(self.differs.iter().cloned());
        names
    }

    /// Checked items eligible for download (only on server or differing).
    fn selected_to_local(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| r.selected && r.kind != DiffKind::OnlyLocal)
            .map(|r| r.name.clone())
            .collect()
    }

    /// Checked items eligible for upload (only local or differing).
    fn selected_to_remote(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| r.selected && r.kind != DiffKind::OnlyRemote)
            .map(|r| r.name.clone())
            .collect()
    }

    fn summary(&self) -> String {
        format!(
            "{} only here · {} only on the server · {} differ · {} in both",
            self.only_local.len(),
            self.only_remote.len(),
            self.differs.len(),
            self.same
        )
    }

    /// The first few names of each group, one group per line.
    #[cfg(test)]
    fn detail(&self) -> String {
        let mut lines = Vec::new();
        for (label, names) in [
            ("only here", &self.only_local),
            ("only there", &self.only_remote),
            ("differs", &self.differs),
        ] {
            if names.is_empty() {
                continue;
            }
            let shown: Vec<&str> = names.iter().take(6).map(String::as_str).collect();
            let more = names.len().saturating_sub(shown.len());
            let suffix = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            lines.push(format!("{label}: {}{suffix}", shown.join(", ")));
        }
        if lines.is_empty() {
            "The two folders match.".into()
        } else {
            lines.join("\n")
        }
    }
}

/// Compare two listings by name: presence on each side, and files whose size differs.
fn compare(local: &[Entry], remote: &[Entry]) -> Comparison {
    let mut comparison = Comparison::default();
    for entry in local {
        match remote.iter().find(|other| other.name == entry.name) {
            None => {
                comparison.only_local.push(entry.name.clone());
                comparison.rows.push(CompareRow {
                    name: entry.name.clone(),
                    kind: DiffKind::OnlyLocal,
                    detail: if entry.is_dir {
                        "folder".into()
                    } else {
                        size_label(entry.size)
                    },
                    selected: true,
                });
            }
            Some(other) => {
                if entry.is_dir != other.is_dir || (!entry.is_dir && entry.size != other.size) {
                    comparison.differs.push(entry.name.clone());
                    let detail = if entry.is_dir && !other.is_dir {
                        "folder ↔ file".into()
                    } else if !entry.is_dir && other.is_dir {
                        "file ↔ folder".into()
                    } else {
                        format!("{} ↔ {}", size_label(entry.size), size_label(other.size))
                    };
                    comparison.rows.push(CompareRow {
                        name: entry.name.clone(),
                        kind: DiffKind::Differs,
                        detail,
                        selected: true,
                    });
                } else {
                    comparison.same += 1;
                }
            }
        }
    }
    for entry in remote {
        if !local.iter().any(|other| other.name == entry.name) {
            comparison.only_remote.push(entry.name.clone());
            comparison.rows.push(CompareRow {
                name: entry.name.clone(),
                kind: DiffKind::OnlyRemote,
                detail: if entry.is_dir {
                    "folder".into()
                } else {
                    size_label(entry.size)
                },
                selected: true,
            });
        }
    }
    comparison
}

/// An SSH or local shell, kept as the text it printed.
struct Term {
    id: u64,
    title: String,
    output: String,
    decoder: terminal::StreamDecoder,
    input: Option<TermInput>,
    /// The local PTY, kept alive while its tab is open.
    keep: Option<LocalTerm>,
    status: String,
    connected: bool,
}

impl Term {
    fn new(id: u64, title: String) -> Self {
        Self {
            id,
            title,
            output: String::new(),
            decoder: terminal::StreamDecoder::default(),
            input: None,
            keep: None,
            status: "Connecting…".into(),
            connected: false,
        }
    }

    fn append(&mut self, data: &[u8]) {
        self.output.push_str(&self.decoder.push(data));
        if self.output.len() > TERM_LIMIT {
            let mut cut = self.output.len() - TERM_LIMIT;
            while cut < self.output.len() && !self.output.is_char_boundary(cut) {
                cut += 1;
            }
            self.output.drain(..cut);
        }
    }
}

/// The bytes a key sends to a shell.
fn term_bytes(key: &KeyEvent) -> Option<Vec<u8>> {
    match &key.key {
        Key::Text(text) => Some(text.as_bytes().to_vec()),
        Key::Command(letter) if letter.is_ascii_alphabetic() => Some(vec![(*letter as u8 & 0x1f)]),
        Key::Enter => Some(b"\r".to_vec()),
        Key::Backspace => Some(b"\x7f".to_vec()),
        Key::Tab => Some(b"\t".to_vec()),
        Key::Escape => Some(b"\x1b".to_vec()),
        Key::Up => Some(b"\x1b[A".to_vec()),
        Key::Down => Some(b"\x1b[B".to_vec()),
        Key::Right => Some(b"\x1b[C".to_vec()),
        Key::Left => Some(b"\x1b[D".to_vec()),
        Key::Home => Some(b"\x1b[H".to_vec()),
        Key::End => Some(b"\x1b[F".to_vec()),
        Key::PageUp => Some(b"\x1b[5~".to_vec()),
        Key::PageDown => Some(b"\x1b[6~".to_vec()),
        Key::Delete => Some(b"\x1b[3~".to_vec()),
        Key::Insert => Some(b"\x1b[2~".to_vec()),
        Key::Function(1) => Some(b"\x1bOP".to_vec()),
        Key::Function(2) => Some(b"\x1bOQ".to_vec()),
        Key::Function(3) => Some(b"\x1bOR".to_vec()),
        Key::Function(4) => Some(b"\x1bOS".to_vec()),
        _ => None,
    }
}

/// The selected file's first lines, as the panel under the panes shows them.
#[derive(Default)]
struct Preview {
    side: Option<Side>,
    path: String,
    text: String,
    binary: bool,
    truncated: bool,
    error: String,
    loading: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Side {
    Local,
    Remote,
}

/// A modal over the browser: the two decisions a connection cannot proceed without.
enum Sheet {
    /// The server's host key is unknown or has changed; the connecting thread waits on
    /// `reply`. `conn` is the browser's or the shell's id, so a refusal closes only that one.
    HostKey {
        conn: u64,
        host: String,
        fingerprint: String,
        changed: bool,
        reply: Option<oneshot::Sender<bool>>,
    },
    /// The saved login was refused: type the password again for this site. `shell` says the
    /// shell's own login was refused, so the retry reopens the shell instead of the browser.
    Password {
        conn: u64,
        site: usize,
        host: String,
        user: String,
        error: String,
        shell: bool,
    },
    /// A destination already exists: replace it, skip this file, or write a copy beside it.
    Conflict { id: u64 },
    /// A name to type: a new folder or a rename.
    Prompt {
        title: String,
        hint: String,
        error: String,
        action: Action,
    },
    /// A destructive operation to confirm.
    Confirm { text: String, action: Action },
    /// The two open folders, side by side.
    Compare { comparison: Comparison },
    /// Create or edit a saved site (fields live in `State::site_form`).
    SiteEditor,
    /// Import host aliases discovered in `~/.ssh/config`.
    ImportOpenSsh {
        sites: Vec<(Site, bool)>,
        warnings: Vec<String>,
    },
    /// Application preferences (`State::prefs`).
    Settings,
    /// Past transfers logged to history.
    History { entries: Vec<history::HistoryEntry> },
    /// View or edit a local or remote text file (buffer lives in `State::editor`).
    Editor,
    /// Saved folder bookmarks for the connected site.
    Bookmarks,
    /// Keyboard shortcuts reference (`F1`).
    Shortcuts,
    /// Open tabs saved from the previous run, ready to reconnect.
    Restore { items: Vec<(SavedSession, bool)> },
}

#[derive(Default)]
struct EditorForm {
    conn: u64,
    side: Option<Side>,
    path: String,
    original: String,
    text: TextEdit,
    loading: bool,
    loaded: bool,
    request: Option<u64>,
    saving: bool,
    binary: bool,
    truncated: bool,
    confirm_discard: bool,
    error: String,
}

impl EditorForm {
    fn is_dirty(&self) -> bool {
        self.loaded && self.text.text != self.original
    }

    fn can_save(&self) -> bool {
        self.loaded && !self.binary && !self.truncated && !self.saving
    }
}

#[derive(Default)]
struct SiteForm {
    editing: Option<usize>,
    name: TextEdit,
    host: TextEdit,
    port: TextEdit,
    user: TextEdit,
    password: TextEdit,
    key_path: TextEdit,
    remote_dir: TextEdit,
    local_dir: TextEdit,
    use_agent: bool,
    follow_symlinks: bool,
    error: String,
}

struct State {
    sites: Vec<Site>,
    prefs: Prefs,
    site_sel: usize,
    tabs: Vec<Tab>,
    /// Index into `tabs`, or `None` when viewing the Saved Sites screen.
    active_tab: Option<usize>,
    focus: Side,
    sheet: Option<Sheet>,
    confirm_quit: bool,
    /// Modals waiting behind the active one so concurrent prompts never clobber each other.
    sheet_queue: VecDeque<Sheet>,
    password: TextEdit,
    /// The name a Prompt sheet edits.
    input: TextEdit,
    /// Fields for the add/edit site modal.
    site_form: SiteForm,
    /// Buffer and metadata for the View/Edit file modal.
    editor: EditorForm,
    /// The connection, site index, and password just retyped; written to config once that connection succeeds.
    pending_password: Option<(u64, usize, String)>,
    /// Transfers saved by an earlier run, waiting for their site to connect.
    pending: Vec<PendingJob>,
    paused: bool,
    show_hidden: bool,
    show_preview: bool,
    /// The open shell, and whether the window is showing it instead of the panes.
    term: Option<Term>,
    show_term: bool,
    sort: SortKey,
    sort_asc: bool,
    preview: Preview,
    status: String,
    rx: Receiver<Event>,
    tx: Sender<Event>,
    rt: Runtime,
    conns: u64,
    ids: u64,
    batches: u64,
    in_flight_ops: usize,
    /// Cancel tokens of active folder-walk tasks; dropped once each walk finishes.
    walks: Vec<Arc<AtomicBool>>,
    /// Remembered conflict resolution per transfer batch ("Apply to batch").
    batch_conflicts: HashMap<u64, Choice>,
    queue: Vec<Transfer>,
}

struct Tab {
    conn: u64,
    site_index: usize,
    site: Site,
    remote: Option<Arc<Remote>>,
    /// A connection or listing is in flight.
    busy: bool,
    listing_request: Option<(u64, String)>,
    remote_dir: String,
    remote_path_input: TextEdit,
    remote_filter: TextEdit,
    remote_entries: Vec<Entry>,
    remote_sel: Option<usize>,
    /// Rows marked for a batch action, held by name so a re-listing keeps them.
    remote_marked: HashSet<String>,
    local_dir: PathBuf,
    local_path_input: TextEdit,
    local_filter: TextEdit,
    local_entries: Vec<Entry>,
    local_sel: Option<usize>,
    local_marked: HashSet<String>,
}

impl Tab {
    fn new(conn: u64, site_index: usize, site: Site, local_dir: PathBuf) -> Self {
        let mut local_path_input = TextEdit::default();
        local_path_input.replace_text(local_dir.display().to_string());
        Self {
            conn,
            site_index,
            site,
            remote: None,
            busy: true,
            listing_request: None,
            remote_dir: String::new(),
            remote_path_input: TextEdit::default(),
            remote_filter: TextEdit::default(),
            remote_entries: Vec::new(),
            remote_sel: None,
            remote_marked: HashSet::new(),
            local_dir,
            local_path_input,
            local_filter: TextEdit::default(),
            local_entries: Vec::new(),
            local_sel: None,
            local_marked: HashSet::new(),
        }
    }

    fn any_input_focused(&self) -> bool {
        self.remote_path_input.focused
            || self.local_path_input.focused
            || self.remote_filter.focused
            || self.local_filter.focused
    }

    fn blur_inputs(&mut self) {
        self.remote_path_input.focused = false;
        self.local_path_input.focused = false;
        self.remote_filter.focused = false;
        self.local_filter.focused = false;
    }

    fn remote_folder_ready(&self) -> bool {
        !self.remote_dir.is_empty()
            && self
                .listing_request
                .as_ref()
                .is_none_or(|(_, path)| path == &self.remote_dir)
    }

    fn visible_indices(&self, side: Side) -> Vec<usize> {
        let (entries, filter) = match side {
            Side::Local => (&self.local_entries, self.local_filter.text.trim()),
            Side::Remote => (&self.remote_entries, self.remote_filter.text.trim()),
        };
        if filter.is_empty() {
            return (0..entries.len()).collect();
        }
        let needle = filter.to_lowercase();
        entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.name.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect()
    }
}

/// A file operation the open modal will run.
#[derive(Clone)]
enum Action {
    NewFolder(Side),
    Rename(Side, String),
    Delete(Side, Vec<String>),
    DeleteSite(usize),
}

/// What to do about a destination that already exists.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Skip,
    Replace,
    KeepBoth,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Queued,
    Active,
    Done,
    Failed,
    Skipped,
    Conflict,
}

impl Status {
    fn finished(self) -> bool {
        matches!(self, Status::Done | Status::Failed | Status::Skipped)
    }

    fn label(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Active => "active",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Skipped => "cancelled",
            Status::Conflict => "needs a decision",
        }
    }
}

/// One file in the queue: the job the transfer engine runs, plus the queue's own bookkeeping.
struct Transfer {
    id: u64,
    job: Job,
    status: Status,
    done: u64,
    speed: f64,
    error: Option<String>,
    cancel: Arc<AtomicBool>,
    conflict: Option<TransferConflict>,
    /// The destination the engine should replace, after the user chose Replace.
    replacement: Option<FileDetails>,
    /// When the engine picked this file up, for the history row's duration.
    started: Option<Instant>,
    /// Automatic retry attempts used for transient failures (up to 2).
    retries: u8,
}

impl Transfer {
    fn new(id: u64, job: Job) -> Self {
        Self {
            id,
            job,
            status: Status::Queued,
            done: 0,
            speed: 0.0,
            error: None,
            cancel: Arc::new(AtomicBool::new(false)),
            conflict: None,
            replacement: None,
            started: None,
            retries: 0,
        }
    }

    fn retry(&mut self) {
        self.status = Status::Queued;
        self.done = 0;
        self.speed = 0.0;
        self.error = None;
        self.conflict = None;
        self.cancel = Arc::new(AtomicBool::new(false));
        self.started = None;
        self.retries = 0;
    }
}

/// The file a transfer writes, which may be open by only one transfer at a time.
fn destination(job: &Job) -> String {
    match job.direction {
        Direction::Download => job.local_path.display().to_string(),
        Direction::Upload => job.remote_path.clone(),
    }
}

/// Queued transfers that may start now: within `limit`, and never two writers to one file.
fn ready(rows: &[(u64, Status, &str)], limit: usize) -> Vec<u64> {
    let mut taken: Vec<&str> = rows
        .iter()
        .filter(|row| matches!(row.1, Status::Active | Status::Conflict))
        .map(|row| row.2)
        .collect();
    let active = rows.iter().filter(|row| row.1 == Status::Active).count();
    let mut room = limit.saturating_sub(active);
    let mut picked = Vec::new();
    for (id, status, target) in rows {
        if room == 0 {
            break;
        }
        if *status != Status::Queued || taken.contains(target) {
            continue;
        }
        taken.push(target);
        picked.push(*id);
        room -= 1;
    }
    picked
}

fn init() -> State {
    let (sites, prefs, warnings) = config::load();
    let prefs_show_hidden = prefs.show_hidden;
    let (tx, rx) = channel();
    let saved_sessions: Vec<(SavedSession, bool)> = session::load_sessions()
        .into_iter()
        .filter(|saved| {
            sites
                .iter()
                .any(|site| site.name == saved.site_name || site.title() == saved.site_name)
        })
        .map(|saved| (saved, true))
        .collect();
    let initial_sheet = if saved_sessions.is_empty() {
        None
    } else {
        Some(Sheet::Restore {
            items: saved_sessions,
        })
    };
    State {
        sites,
        prefs,
        site_sel: 0,
        tabs: Vec::new(),
        active_tab: None,
        focus: Side::Remote,
        sheet: initial_sheet,
        confirm_quit: false,
        sheet_queue: VecDeque::new(),
        password: TextEdit::default(),
        input: TextEdit::default(),
        site_form: SiteForm::default(),
        editor: EditorForm::default(),
        pending_password: None,
        pending: session::load_queue(),
        paused: false,
        show_hidden: prefs_show_hidden,
        show_preview: true,
        term: None,
        show_term: false,
        sort: SortKey::Name,
        sort_asc: true,
        preview: Preview::default(),
        status: warnings.last().cloned().unwrap_or_default(),
        rx,
        tx,
        rt: Runtime::new().expect("tokio runtime"),
        conns: 0,
        ids: 0,
        batches: 0,
        in_flight_ops: 0,
        walks: Vec::new(),
        batch_conflicts: HashMap::new(),
        queue: Vec::new(),
    }
}

/// `--scene demo`: a connected tab with sample listings, for snapshots and layout work.
fn demo(s: &mut State) {
    let site = Site {
        name: "demo".into(),
        host: "host.example".into(),
        port: 22,
        remote_dir: "/srv/www".into(),
        ..Default::default()
    };
    let mut tab = Tab::new(1, 0, site, PathBuf::from("/home/me/projects"));
    tab.remote_dir = "/srv/www".into();
    tab.remote_path_input.replace_text("/srv/www");
    tab.remote_entries = entries(&[("css", true, 0), ("index.html", false, 5_120)]);
    tab.remote_sel = Some(1);
    tab.remote_marked.insert("index.html".into());
    tab.local_entries = entries(&[("notes.txt", false, 1_536), ("site", true, 0)]);
    tab.local_sel = Some(0);
    s.set_single_tab(tab);
    s.sites = Vec::new();
    // A row an earlier run saved, still waiting for its site: the footer shows both kinds.
    s.pending = vec![PendingJob {
        site_name: "archive".into(),
        direction: "upload".into(),
        remote_path: "/srv/www/old.tar".into(),
        local_path: "/home/me/projects/old.tar".into(),
        size: 4_096,
        overwrite: false,
        batch_id: Some(9),
        resume_id: None,
    }];
    s.preview = Preview {
        side: Some(Side::Remote),
        path: "/srv/www/index.html".into(),
        text: "<!doctype html>\n<title>demo</title>\n<h1>Hello from sftpr</h1>".into(),
        ..Default::default()
    };
    s.status = "Connected to host.example".into();
}

/// `--scene compare`: the folder comparison over the demo tab.
fn compare_scene(s: &mut State) {
    demo(s);
    if let Some(tab) = s.tab_mut() {
        tab.local_entries = entries(&[
            ("notes.txt", false, 1_536),
            ("index.html", false, 4_096),
            ("site", true, 0),
        ]);
        tab.remote_entries = entries(&[("index.html", false, 5_120), ("css", true, 0)]);
    }
    s.open_compare();
}

/// `--scene shell`: the shell view over the demo tab, with sample output.
fn shell(s: &mut State) {
    demo(s);
    let mut term = Term::new(7, "demo — shell".into());
    term.connected = true;
    term.status = "Connected".into();
    term.output =
        "Last login: today from 10.0.0.2\nme@host:~$ ls\nnotes.txt  site\nme@host:~$ ".into();
    s.term = Some(term);
    s.show_term = true;
}

/// `--scene new-folder`: the name box over the demo tab.
fn new_folder(s: &mut State) {
    demo(s);
    s.prompt_new_folder(Side::Remote);
    s.input.replace_text("images");
}

/// `--scene sign-in`: the password retry over the demo tab.
fn sign_in(s: &mut State) {
    demo(s);
    s.password.focused = true;
    s.sheet = Some(Sheet::Password {
        conn: 1,
        site: 0,
        host: "host.example".into(),
        user: "me".into(),
        error: String::new(),
        shell: false,
    });
}

fn entries(rows: &[(&str, bool, u64)]) -> Vec<Entry> {
    rows.iter()
        .map(|(name, is_dir, size)| Entry {
            name: (*name).into(),
            is_dir: *is_dir,
            is_file: !*is_dir,
            size: *size,
            modified: None,
        })
        .collect()
}

fn poll(s: &mut State, _clock: f64, tx: &mut Tx) -> bool {
    let mut changed = s.pump() | s.sync_preview();
    s.walks.retain(|flag| Arc::strong_count(flag) > 1);
    if s.confirm_quit && !s.has_unfinished_transfers() {
        s.confirm_quit = false;
        changed = true;
    }
    // Background work reports on the channel; keep a wake due while any is in flight.
    if s.needs_poll() {
        tx.wake_after(Duration::from_millis(150));
    }
    changed
}

impl State {
    fn tab(&self) -> Option<&Tab> {
        self.active_tab.and_then(|i| self.tabs.get(i))
    }

    fn tab_mut(&mut self) -> Option<&mut Tab> {
        self.active_tab.and_then(|i| self.tabs.get_mut(i))
    }

    fn tab_by_conn(&self, conn: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.conn == conn)
    }

    fn tab_by_conn_mut(&mut self, conn: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.conn == conn)
    }

    fn set_single_tab(&mut self, tab: Tab) {
        self.tabs = vec![tab];
        self.active_tab = Some(0);
    }

    fn select_tab(&mut self, index: Option<usize>) {
        self.active_tab = index.filter(|&i| i < self.tabs.len());
        self.show_term = false;
        self.preview = Preview::default();
        self.persist_sessions();
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let removed = self.tabs.remove(index);
        if self
            .pending_password
            .as_ref()
            .is_some_and(|(c, _, _)| *c == removed.conn)
        {
            self.pending_password = None;
        }
        self.clear_sheets_for_conn(removed.conn);
        if self.tabs.is_empty() {
            self.active_tab = None;
            self.close_terminal();
        } else if let Some(active) = self.active_tab {
            if active == index {
                self.active_tab = Some(index.min(self.tabs.len() - 1));
            } else if active > index {
                self.active_tab = Some(active - 1);
            }
        }
        self.preview = Preview::default();
        self.persist_sessions();
        self.drive();
    }

    fn close_tab_by_conn(&mut self, conn: u64) {
        if let Some(index) = self.tabs.iter().position(|t| t.conn == conn) {
            self.close_tab(index);
        }
    }

    fn persist_sessions(&self) {
        let rows: Vec<SavedSession> = self
            .tabs
            .iter()
            .filter(|tab| tab.remote.is_some())
            .map(|tab| SavedSession {
                site_name: tab.site.name.clone(),
                title: tab.site.title().to_string(),
                remote_dir: tab.remote_dir.clone(),
                local_dir: tab.local_dir.display().to_string(),
            })
            .collect();
        let _ = session::save_sessions(&rows);
    }

    fn toggle_restore_item(&mut self, index: usize) {
        if let Some(Sheet::Restore { items }) = self.sheet.as_mut() {
            if let Some((_, checked)) = items.get_mut(index) {
                *checked = !*checked;
            }
        }
    }

    fn submit_restore(&mut self) {
        let Some(Sheet::Restore { items }) = self.sheet.take() else {
            return;
        };
        let mut restored = 0;
        for (saved, checked) in items {
            if !checked {
                continue;
            }
            let site_idx = self.sites.iter().position(|site| {
                (!saved.site_name.is_empty() && site.name == saved.site_name)
                    || site.title() == saved.site_name
                    || site.title() == saved.title
            });
            if let Some(idx) = site_idx {
                self.connect_with_dirs(idx, Some(saved.remote_dir), Some(saved.local_dir));
                restored += 1;
            }
        }
        if restored == 0 {
            session::clear_sessions();
        }
        self.advance_sheet();
    }

    fn close_active_tab(&mut self) {
        if self.show_term && self.term.is_some() {
            self.close_terminal();
        } else if let Some(index) = self.active_tab {
            self.close_tab(index);
        }
    }

    fn discovering_transfers(&self) -> bool {
        self.walks
            .iter()
            .any(|flag| Arc::strong_count(flag) > 1 && !flag.load(Ordering::Relaxed))
    }

    fn has_unfinished_transfers(&self) -> bool {
        self.discovering_transfers() || self.queue.iter().any(|row| !row.status.finished())
    }

    fn request_quit(&mut self) -> bool {
        // Completion may have arrived since the last UI poll.
        self.pump();
        self.confirm_quit = self.prefs.confirm_exit && self.has_unfinished_transfers();
        self.confirm_quit
    }

    fn needs_poll(&self) -> bool {
        self.tabs.iter().any(|t| t.busy)
            || self.term.is_some()
            || self.preview.loading
            || (matches!(self.sheet, Some(Sheet::Editor)) && self.editor.loading)
            || self.in_flight_ops > 0
            || !self.walks.is_empty()
            || self
                .queue
                .iter()
                .any(|t| matches!(t.status, Status::Active | Status::Queued))
    }
    fn open_sheet(&mut self, sheet: Sheet) {
        if self.sheet.is_none() {
            if matches!(sheet, Sheet::Password { .. }) {
                self.password.clear();
                self.password.focused = true;
            }
            self.sheet = Some(sheet);
        } else {
            self.sheet_queue.push_back(sheet);
        }
    }

    fn sheet_is_valid(&self, sheet: &Sheet) -> bool {
        match sheet {
            Sheet::HostKey { conn, .. } => {
                self.tab_by_conn(*conn).is_some()
                    || self.term.as_ref().is_some_and(|s| s.id == *conn)
            }
            Sheet::Password { conn, shell, .. } => {
                if *shell {
                    self.term.as_ref().is_some_and(|s| s.id == *conn)
                } else {
                    self.tab_by_conn(*conn).is_some()
                }
            }
            Sheet::Conflict { id } => self
                .queue
                .iter()
                .any(|t| t.id == *id && t.status == Status::Conflict),
            Sheet::Prompt { .. } | Sheet::Compare { .. } | Sheet::Editor | Sheet::Bookmarks => {
                self.tab().is_some()
            }
            Sheet::Confirm { action, .. } => {
                matches!(action, Action::DeleteSite(_)) || self.tab().is_some()
            }
            Sheet::SiteEditor | Sheet::ImportOpenSsh { .. } | Sheet::Restore { .. } => {
                self.tab().is_none()
            }
            Sheet::Settings | Sheet::History { .. } | Sheet::Shortcuts => true,
        }
    }

    fn advance_sheet(&mut self) {
        if self.sheet.is_some() {
            return;
        }
        while let Some(mut next) = self.sheet_queue.pop_front() {
            if !self.sheet_is_valid(&next) {
                if let Sheet::HostKey { reply, .. } = &mut next {
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(false);
                    }
                }
                continue;
            }
            if matches!(next, Sheet::Password { .. }) {
                self.password.clear();
                self.password.focused = true;
            }
            self.sheet = Some(next);
            break;
        }
    }

    fn clear_sheets_for_conn(&mut self, conn: u64) {
        if matches!(&self.sheet, Some(Sheet::HostKey { conn: c, .. }) if *c == conn) {
            if let Some(Sheet::HostKey { mut reply, .. }) = self.sheet.take() {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(false);
                }
            }
        }
        let mut kept = VecDeque::with_capacity(self.sheet_queue.len());
        while let Some(mut sheet) = self.sheet_queue.pop_front() {
            if matches!(&sheet, Sheet::HostKey { conn: c, .. } if *c == conn) {
                if let Sheet::HostKey { reply, .. } = &mut sheet {
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(false);
                    }
                }
            } else {
                kept.push_back(sheet);
            }
        }
        self.sheet_queue = kept;
        self.advance_sheet();
    }

    fn clear_all_sheets(&mut self) {
        if let Some(Sheet::HostKey { mut reply, .. }) = self.sheet.take() {
            if let Some(reply) = reply.take() {
                let _ = reply.send(false);
            }
        }
        while let Some(mut sheet) = self.sheet_queue.pop_front() {
            if let Sheet::HostKey { reply, .. } = &mut sheet {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(false);
                }
            }
        }
    }

    fn pump(&mut self) -> bool {
        let mut events = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            events.push(event);
        }
        let changed = !events.is_empty();
        for event in events {
            self.apply(event);
        }
        changed
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Connected { conn, remote, home } => {
                let listing = match self.tab_by_conn_mut(conn) {
                    Some(tab) => {
                        tab.remote = Some(remote.clone());
                        let dir = if tab.site.remote_dir.trim().is_empty() {
                            home
                        } else {
                            tab.site.remote_dir.clone()
                        };
                        Some((dir, tab.site.follow_symlinks))
                    }
                    None => None,
                };
                if let Some((dir, follow)) = listing {
                    self.status = "Connected".into();
                    self.clear_sheets_for_conn(conn);
                    self.save_pending_password(conn);
                    self.list_remote(conn, remote, dir, follow);
                    self.restore_pending_for(conn);
                    self.drive();
                }
            }
            Event::ConnectFailed { conn, err } => {
                self.close_tab_by_conn(conn);
                if self
                    .pending_password
                    .as_ref()
                    .is_some_and(|(c, _, _)| *c == conn)
                {
                    self.pending_password = None;
                }
                self.clear_sheets_for_conn(conn);
                self.status = format!("Connect failed: {err}");
            }
            Event::HostKeyPrompt {
                conn,
                host,
                fingerprint,
                changed,
                reply,
                ..
            } => {
                // The connecting thread waits on this answer, so every prompt gets one.
                let ours = self.tab_by_conn(conn).is_some()
                    || self.term.as_ref().is_some_and(|shell| shell.id == conn);
                if ours {
                    self.open_sheet(Sheet::HostKey {
                        conn,
                        host,
                        fingerprint,
                        changed,
                        reply: Some(reply),
                    });
                } else {
                    let _ = reply.send(false);
                }
            }
            Event::AuthRequired { conn, host, user } => {
                let from_tab = self.tab_by_conn(conn).map(|tab| tab.site_index);
                let from_shell = self.term.as_ref().is_some_and(|shell| shell.id == conn);
                let site = match from_tab {
                    Some(site) => site,
                    // The shell was opened from the browser's site, so it retries that one.
                    None if from_shell => match self.tab().map(|tab| tab.site_index) {
                        Some(site) => site,
                        None => {
                            if let Some(shell) = self.term.as_mut() {
                                shell.status = "Authentication failed".into();
                            }
                            return;
                        }
                    },
                    None => return,
                };
                if !from_shell {
                    if let Some(tab) = self.tab_by_conn_mut(conn) {
                        tab.busy = false;
                    }
                }
                if let Some(shell) = self.term.as_mut().filter(|shell| shell.id == conn) {
                    shell.status = "Authentication failed".into();
                }
                if self
                    .pending_password
                    .as_ref()
                    .is_some_and(|(c, _, _)| *c == conn)
                {
                    self.pending_password = None;
                }
                self.status = format!("{user}@{host}: authentication failed");
                self.open_sheet(Sheet::Password {
                    conn,
                    site,
                    host,
                    user,
                    error: String::new(),
                    shell: from_shell,
                });
            }
            Event::Listed {
                conn,
                request,
                path,
                result,
            } => {
                let (show_hidden, column, asc) =
                    (self.show_hidden, self.sort.column(), self.sort_asc);
                let Some(tab) = self.tab_by_conn_mut(conn) else {
                    return;
                };
                if tab.listing_request.as_ref().map(|(id, _)| *id) != Some(request) {
                    return;
                }
                tab.listing_request = None;
                tab.busy = false;
                match result {
                    Ok(mut entries) => {
                        if !show_hidden {
                            entries.retain(|entry| !entry.name.starts_with('.'));
                        }
                        sort_entries(&mut entries, column, asc);
                        if tab.remote_dir != path {
                            tab.remote_dir = path.clone();
                            tab.remote_path_input.replace_text(path.clone());
                            tab.remote_path_input.focused = false;
                            tab.remote_filter.clear();
                            tab.remote_marked.clear();
                            tab.remote_sel = (!entries.is_empty()).then_some(0);
                        } else {
                            tab.remote_sel = selection_after_listing(
                                &tab.remote_entries,
                                tab.remote_sel,
                                &entries,
                            );
                        }
                        tab.remote_marked
                            .retain(|name| entries.iter().any(|entry| &entry.name == name));
                        tab.remote_entries = entries;
                        self.status = path;
                        self.persist_sessions();
                    }
                    Err(err) => self.status = format!("Listing {path} failed: {err}"),
                }
            }
            Event::OpDone { conn, verb, result } => {
                self.in_flight_ops = self.in_flight_ops.saturating_sub(1);
                if verb == "Save" && self.editor.conn == conn && self.editor.saving {
                    self.editor.saving = false;
                    if matches!(self.sheet, Some(Sheet::Editor)) {
                        match &result {
                            Ok(()) => {
                                self.sheet = None;
                                if self.preview.side == Some(Side::Remote)
                                    && self.preview.path == self.editor.path
                                {
                                    self.preview.path.clear();
                                }
                                self.advance_sheet();
                            }
                            Err(err) => self.editor.error = format!("Save failed: {err}"),
                        }
                    }
                }
                if self.tab_by_conn(conn).is_some() {
                    match result {
                        Ok(()) => {
                            self.status = format!("{verb} done");
                            self.reload_remote_for(conn);
                        }
                        Err(err) => {
                            self.status = format!("{verb} failed: {err}");
                        }
                    }
                }
            }
            Event::RemoteText {
                conn,
                editor_request,
                path,
                text,
                binary,
                truncated,
                result,
            } => {
                let matches_conn = self.tab_by_conn(conn).is_some();
                if matches_conn
                    && matches!(self.sheet, Some(Sheet::Editor))
                    && self.editor.side == Some(Side::Remote)
                    && self.editor.conn == conn
                    && self.editor.path == path
                    && editor_request.is_some()
                    && self.editor.request == editor_request
                {
                    self.editor.loading = false;
                    self.editor.request = None;
                    match &result {
                        Ok(()) => {
                            self.editor.loaded = true;
                            self.editor.binary = binary;
                            self.editor.truncated = truncated;
                            self.editor.original = text.clone();
                            self.editor.text.replace_text(text.clone());
                            self.editor.text.focused = !binary && !truncated;
                        }
                        Err(err) => self.editor.error = err.clone(),
                    }
                }
                if editor_request.is_none()
                    && self.tab().is_some_and(|t| t.conn == conn)
                    && self.preview.side == Some(Side::Remote)
                    && self.preview.path == path
                {
                    self.preview.loading = false;
                    match result {
                        Ok(()) => {
                            self.preview.text = text;
                            self.preview.binary = binary;
                            self.preview.truncated = truncated;
                        }
                        Err(err) => self.preview.error = err,
                    }
                }
            }
            Event::Toast(message) => self.status = message,
            Event::Enqueue { jobs, cancelled } => {
                if !cancelled.load(Ordering::Relaxed) {
                    self.enqueue(jobs);
                }
            }
            Event::TransferSize { id, size } => {
                if let Some(transfer) = self.transfer_mut(id) {
                    transfer.job.size = size;
                }
            }
            Event::Progress { id, done, speed } => {
                if let Some(transfer) = self.transfer_mut(id) {
                    transfer.done = done;
                    transfer.speed = speed;
                }
            }
            Event::Finished { id, result } => self.finish(id, result),
            Event::TransferConflict { id, conflict } => {
                let cancelled = self
                    .transfer_mut(id)
                    .map(|transfer| transfer.cancel.clone());
                match cancelled {
                    Some(cancel) if cancel.load(Ordering::Relaxed) => {
                        let job = self.transfer_mut(id).map(|transfer| transfer.job.clone());
                        if let Some(job) = job {
                            remote::discard_partial(self.rt.handle(), job);
                        }
                        self.finish(id, Err(TransferFailure::Cancelled));
                    }
                    Some(_) => {
                        let batch_id = self.transfer_mut(id).map(|transfer| {
                            transfer.status = Status::Conflict;
                            transfer.conflict = Some(conflict);
                            transfer.job.batch_id
                        });
                        let batch_choice =
                            batch_id.and_then(|b| self.batch_conflicts.get(&b).copied());
                        if let Some(choice) = batch_choice {
                            self.resolve(id, choice);
                        } else {
                            self.status = "A destination already exists".into();
                            self.open_sheet(Sheet::Conflict { id });
                            self.drive();
                        }
                    }
                    None => {}
                }
            }
            Event::TerminalOpened { term, input } => {
                if let Some(shell) = self.term.as_mut().filter(|shell| shell.id == term) {
                    shell.input = Some(input);
                    shell.connected = true;
                    shell.status = "Connected".into();
                    self.clear_sheets_for_conn(term);
                    self.save_pending_password(term);
                }
            }
            Event::TerminalOutput { term, data } => {
                let responses = terminal::query_responses(&data);
                if let Some(shell) = self.term.as_mut().filter(|shell| shell.id == term) {
                    shell.append(&data);
                    shell.connected = true;
                    if let Some(input) = &shell.input {
                        for response in responses {
                            input.send(&response);
                        }
                    }
                }
            }
            Event::TerminalClosed { term, reason } => {
                if self
                    .pending_password
                    .as_ref()
                    .is_some_and(|(c, _, _)| *c == term)
                {
                    self.pending_password = None;
                }
                self.clear_sheets_for_conn(term);
                if let Some(shell) = self.term.as_mut().filter(|shell| shell.id == term) {
                    shell.connected = false;
                    shell.input = None;
                    shell.status = reason;
                }
            }
            Event::TerminalError { term, err } => {
                if self
                    .pending_password
                    .as_ref()
                    .is_some_and(|(c, _, _)| *c == term)
                {
                    self.pending_password = None;
                }
                self.clear_sheets_for_conn(term);
                if let Some(shell) = self.term.as_mut().filter(|shell| shell.id == term) {
                    shell.connected = false;
                    shell.status = err;
                }
            }
            _ => {}
        }
    }

    fn transfer_mut(&mut self, id: u64) -> Option<&mut Transfer> {
        self.queue.iter_mut().find(|transfer| transfer.id == id)
    }

    /// Take the files a walk collected and start what may run now.
    fn enqueue(&mut self, jobs: Vec<Job>) {
        let count = jobs.len();
        for mut job in jobs {
            job.resume_id = job.resume_id.or_else(remote::new_resume_id);
            self.ids += 1;
            let id = self.ids;
            self.queue.push(Transfer::new(id, job));
        }
        self.status = format!("{count} file(s) queued");
        self.drive();
        self.persist_queue();
    }

    /// Write the queue out: rows still waiting for their site, plus everything unfinished.
    fn persist_queue(&mut self) {
        let mut rows = self.pending.clone();
        for transfer in &self.queue {
            if transfer.status.finished() || transfer.cancel.load(Ordering::Relaxed) {
                continue;
            }
            rows.push(PendingJob {
                site_name: transfer.job.site_name.clone(),
                direction: match transfer.job.direction {
                    Direction::Download => "download".into(),
                    Direction::Upload => "upload".into(),
                },
                remote_path: transfer.job.remote_path.clone(),
                local_path: transfer.job.local_path.to_string_lossy().into_owned(),
                size: transfer.job.size,
                overwrite: transfer.job.overwrite,
                batch_id: Some(transfer.job.batch_id),
                resume_id: transfer.job.resume_id,
            });
        }
        if let Err(err) = session::save_queue(&rows) {
            self.status = format!("Queue not saved: {err}");
        }
    }

    /// Move the rows saved for this site into the live queue, so they resume from checkpoints.
    fn restore_pending_for(&mut self, conn: u64) {
        let meta = self.tab_by_conn(conn).and_then(|tab| {
            let remote = tab.remote.clone()?;
            Some((
                tab.conn,
                remote,
                tab.site.name.clone(),
                tab.site.host.clone(),
                tab.site.user.clone(),
                tab.site.title().to_string(),
            ))
        });
        let Some((conn, remote, site_name, host, user, title)) = meta else {
            return;
        };
        let mut restored = 0;
        for row in std::mem::take(&mut self.pending) {
            if row.site_name != site_name {
                self.pending.push(row);
                continue;
            }
            self.batches += 1;
            let batch = self.batches;
            self.ids += 1;
            let id = self.ids;
            let direction = match row.direction.as_str() {
                "upload" => Direction::Upload,
                _ => Direction::Download,
            };
            let job = Job {
                conn,
                direction,
                remote_path: row.remote_path,
                local_path: PathBuf::from(row.local_path),
                size: row.size,
                overwrite: row.overwrite,
                site_name: site_name.clone(),
                host: host.clone(),
                user: user.clone(),
                batch_id: row.batch_id.unwrap_or(batch),
                batch_label: format!("Restored · {title}"),
                resume_id: row.resume_id,
                remote: remote.clone(),
            };
            self.queue.push(Transfer::new(id, job));
            restored += 1;
        }
        if restored > 0 {
            self.status = format!("{restored} transfer(s) restored");
            self.persist_queue();
        }
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        self.status = if self.paused {
            "Queue paused".into()
        } else {
            "Queue running".into()
        };
        if !self.paused {
            self.drive();
        }
    }

    /// Start every queued transfer the scheduler allows for any open connection.
    fn drive(&mut self) {
        if self.paused {
            return;
        }
        for transfer in self
            .queue
            .iter_mut()
            .filter(|row| row.status == Status::Queued)
        {
            let job = &mut transfer.job;
            if self
                .tabs
                .iter()
                .any(|tab| tab.conn == job.conn && tab.remote.is_some())
            {
                continue;
            }
            if let Some((conn, remote)) = self.tabs.iter().find_map(|tab| {
                let remote = tab.remote.as_ref()?;
                (tab.site.name == job.site_name
                    && tab.site.host == job.host
                    && tab.site.user == job.user
                    && job.remote.same_route(remote))
                .then_some((tab.conn, remote))
            }) {
                job.conn = conn;
                job.remote = remote.clone();
            }
        }
        let rows: Vec<(u64, Status, String)> = self
            .queue
            .iter()
            .filter(|transfer| {
                matches!(transfer.status, Status::Active | Status::Conflict)
                    || self
                        .tabs
                        .iter()
                        .any(|t| t.conn == transfer.job.conn && t.remote.is_some())
            })
            .map(|transfer| (transfer.id, transfer.status, destination(&transfer.job)))
            .collect();
        let view: Vec<(u64, Status, &str)> = rows
            .iter()
            .map(|(id, status, target)| (*id, *status, target.as_str()))
            .collect();
        for id in ready(&view, self.prefs.max_concurrent.max(1)) {
            let Some(transfer) = self.transfer_mut(id) else {
                continue;
            };
            transfer.status = Status::Active;
            transfer.started = Some(Instant::now());
            let job = transfer.job.clone();
            let cancel = transfer.cancel.clone();
            let replacement = transfer.replacement;
            remote::spawn_transfer(
                self.rt.handle(),
                self.tx.clone(),
                id,
                job,
                cancel,
                replacement,
            );
        }
    }

    fn finish(&mut self, id: u64, result: Result<(), TransferFailure>) {
        if let Err(ref failure) = result {
            let auto_retry = self.transfer_mut(id).and_then(|transfer| {
                let cancelled = transfer.cancel.load(Ordering::Relaxed);
                if failure.retryable() && !cancelled && transfer.retries < 2 {
                    transfer.retries += 1;
                    transfer.status = Status::Queued;
                    transfer.done = 0;
                    transfer.speed = 0.0;
                    transfer.error = None;
                    transfer.started = None;
                    Some((transfer.job.display_name(), transfer.retries))
                } else {
                    None
                }
            });
            if let Some((name, attempt)) = auto_retry {
                self.status = format!("Retrying {name} (attempt {}/3)…", attempt + 1);
                self.drive();
                self.persist_queue();
                return;
            }
        }
        let message = match self.transfer_mut(id) {
            Some(transfer) => {
                let duration = transfer
                    .started
                    .take()
                    .map(|started| started.elapsed().as_secs_f64());
                let (status, message) = match result {
                    Ok(()) => {
                        transfer.status = Status::Done;
                        transfer.done = transfer.job.size;
                        transfer.error = None;
                        ("complete", format!("{}: done", transfer.job.display_name()))
                    }
                    Err(TransferFailure::Cancelled) => {
                        transfer.status = Status::Skipped;
                        transfer.error = None;
                        (
                            "cancelled",
                            format!("{}: cancelled", transfer.job.display_name()),
                        )
                    }
                    Err(failure) => {
                        transfer.status = Status::Failed;
                        transfer.error = Some(failure.message().to_string());
                        (
                            "failed",
                            format!("{}: {}", transfer.job.display_name(), failure.message()),
                        )
                    }
                };
                let entry = history::entry(&transfer.job, status, transfer.error.clone(), duration);
                history::log_many(&[entry]);
                message
            }
            None => return,
        };
        self.status = message;
        if self.prefs.clear_completed {
            self.queue
                .retain(|t| t.status != Status::Done || t.job.direction != Direction::Upload);
        }
        // Drop remembered batch conflict choices once a batch has no unfinished transfers left.
        self.batch_conflicts.retain(|batch, _| {
            self.queue
                .iter()
                .any(|t| t.job.batch_id == *batch && !t.status.finished())
        });
        if !self.queue.iter().any(|t| t.status == Status::Active) {
            // A settled batch may have changed either listing.
            self.refresh();
            self.reload_remote();
        }
        self.drive();
        self.persist_queue();
    }

    fn retry(&mut self, id: u64) {
        if let Some(transfer) = self.transfer_mut(id) {
            if transfer.status == Status::Failed {
                transfer.retry();
                self.status = format!("Retrying {}", transfer.job.display_name());
                self.drive();
                self.persist_queue();
            }
        }
    }

    fn mark_cancelled(&mut self, id: u64) {
        let mut discard = None;
        if let Some(transfer) = self.transfer_mut(id).filter(|row| !row.status.finished()) {
            transfer.cancel.store(true, Ordering::Relaxed);
            if matches!(transfer.status, Status::Queued | Status::Conflict) {
                transfer.conflict = None;
                discard = Some(transfer.job.clone());
                transfer.status = Status::Skipped;
                transfer.error = None;
            }
        }
        if let Some(job) = discard {
            remote::discard_partial(self.rt.handle(), job);
        }
        if matches!(self.sheet, Some(Sheet::Conflict { id: sheet_id }) if sheet_id == id) {
            self.sheet = None;
        }
    }

    fn cancel(&mut self, id: u64) {
        self.mark_cancelled(id);
        self.advance_sheet();
        self.drive();
        self.persist_queue();
    }

    fn cancel_all(&mut self) {
        for walk in &self.walks {
            walk.store(true, Ordering::Relaxed);
        }
        let ids: Vec<u64> = self
            .queue
            .iter()
            .filter(|transfer| !transfer.status.finished())
            .map(|transfer| transfer.id)
            .collect();
        for id in ids {
            self.mark_cancelled(id);
        }
        self.advance_sheet();
        self.persist_queue();
    }

    fn clear_finished(&mut self) {
        self.queue.retain(|transfer| !transfer.status.finished());
        self.persist_queue();
    }

    /// Answer a destination conflict: skip this file, replace it, or write a copy beside it.
    fn resolve(&mut self, id: u64, choice: Choice) {
        let Some(index) = self.queue.iter().position(|transfer| transfer.id == id) else {
            return;
        };
        let Some(conflict) = self.queue[index].conflict.take() else {
            return;
        };
        if matches!(self.sheet, Some(Sheet::Conflict { id: sheet_id }) if sheet_id == id) {
            self.sheet = None;
        }
        let discard = match choice {
            Choice::Skip => {
                let transfer = &mut self.queue[index];
                transfer.status = Status::Skipped;
                transfer.error = None;
                Some(transfer.job.clone())
            }
            Choice::Replace => {
                let transfer = &mut self.queue[index];
                transfer.replacement = Some(conflict.destination);
                transfer.retry();
                None
            }
            Choice::KeepBoth => {
                let transfer = &mut self.queue[index];
                let name = copy_name(std::ffi::OsStr::new(&transfer.job.display_name()), id);
                match transfer.job.direction {
                    Direction::Download => transfer.job.local_path.set_file_name(&name),
                    Direction::Upload => {
                        transfer.job.remote_path = remote::remote_join(
                            &remote::remote_parent(&transfer.job.remote_path),
                            &name.to_string_lossy(),
                        );
                    }
                }
                transfer.retry();
                None
            }
        };
        if let Some(job) = discard {
            remote::discard_partial(self.rt.handle(), job);
        }
        self.advance_sheet();
        self.drive();
        self.persist_queue();
    }

    /// Answer a conflict and remember the choice for all remaining conflicts in the same batch.
    fn resolve_batch(&mut self, id: u64, choice: Choice) {
        let Some(batch_id) = self
            .queue
            .iter()
            .find(|transfer| transfer.id == id)
            .map(|transfer| transfer.job.batch_id)
        else {
            return;
        };
        self.batch_conflicts.insert(batch_id, choice);
        self.resolve(id, choice);
        let peer_ids: Vec<u64> = self
            .queue
            .iter()
            .filter(|t| t.job.batch_id == batch_id && t.status == Status::Conflict)
            .map(|t| t.id)
            .collect();
        for peer in peer_ids {
            self.resolve(peer, choice);
        }
    }

    fn open_settings(&mut self) {
        self.sheet = Some(Sheet::Settings);
    }

    fn save_prefs(&mut self) {
        if let Err(err) = config::save(&self.sites, &self.prefs) {
            self.status = format!("Settings not saved: {err}");
        }
    }

    fn adjust_max_concurrent(&mut self, delta: isize) {
        let next = (self.prefs.max_concurrent as isize + delta).clamp(1, 8) as usize;
        self.prefs.max_concurrent = next;
        self.save_prefs();
        self.drive();
    }

    fn open_history(&mut self) {
        self.sheet = Some(Sheet::History {
            entries: history::load(),
        });
    }

    fn clear_history(&mut self) {
        history::clear();
        if let Some(Sheet::History { entries }) = self.sheet.as_mut() {
            entries.clear();
        }
        self.status = "Transfer history cleared".into();
    }

    fn export_history(&mut self, format: &str) {
        let filename = if format == "json" {
            "sftpr-history.json"
        } else {
            "sftpr-history.csv"
        };
        let dir = self
            .tab()
            .map(|tab| tab.local_dir.clone())
            .unwrap_or_else(config::home_dir);
        let _ = std::fs::create_dir_all(&dir);
        let output = dir.join(filename);
        match history::export(&output, format) {
            Ok(count) => {
                self.status = format!("Exported {count} entries to {}", output.display());
            }
            Err(err) => {
                self.status = format!("Export failed: {err}");
            }
        }
    }

    fn open_editor(&mut self, side: Side) {
        let target = {
            let Some(tab) = self.tab() else {
                return;
            };
            let Some(index) = self.selected(side) else {
                return;
            };
            let entry = match side {
                Side::Local => tab.local_entries.get(index),
                Side::Remote => tab.remote_entries.get(index),
            };
            let Some(entry) = entry else { return };
            if entry.is_dir {
                self.status = "Select a file to view or edit".into();
                return;
            }
            let path = match side {
                Side::Local => tab.local_dir.join(&entry.name).display().to_string(),
                Side::Remote => remote::remote_join(&tab.remote_dir, &entry.name),
            };
            (tab.conn, tab.remote.clone(), path)
        };
        let (conn, remote, path) = target;
        let mut form = EditorForm {
            conn,
            side: Some(side),
            path: path.clone(),
            loading: true,
            ..Default::default()
        };
        match side {
            Side::Local => {
                form.loading = false;
                match read_preview_limited(std::path::Path::new(&path), EDIT_LIMIT) {
                    Ok((text, binary, truncated)) => {
                        form.loaded = true;
                        form.binary = binary;
                        form.truncated = truncated;
                        form.original = text.clone();
                        form.text.replace_text(text);
                        form.text.focused = !binary && !truncated;
                    }
                    Err(err) => form.error = err.to_string(),
                }
            }
            Side::Remote => match remote {
                Some(remote) => {
                    self.ids += 1;
                    form.request = Some(self.ids);
                    remote::spawn_preview_text(
                        self.rt.handle(),
                        self.tx.clone(),
                        conn,
                        form.request,
                        remote,
                        path,
                        EDIT_LIMIT,
                    );
                }
                None => {
                    form.loading = false;
                    form.error = "Not connected".into();
                }
            },
        }
        self.editor = form;
        self.sheet = Some(Sheet::Editor);
    }

    fn save_editor(&mut self) {
        if !matches!(self.sheet, Some(Sheet::Editor)) {
            return;
        }
        if !self.editor.can_save() {
            return;
        }
        let Some(side) = self.editor.side else {
            return;
        };
        let path = self.editor.path.clone();
        let text = self.editor.text.text.clone();
        match side {
            Side::Local => match std::fs::write(&path, text.as_bytes()) {
                Ok(()) => {
                    self.editor.original = text;
                    self.editor.confirm_discard = false;
                    self.sheet = None;
                    self.status = format!("Saved {}", remote::base_name(&path));
                    self.refresh_local();
                    // Force preview reload if the edited file is currently previewed.
                    if self.preview.side == Some(Side::Local) && self.preview.path == path {
                        self.preview.path.clear();
                    }
                    self.advance_sheet();
                }
                Err(err) => self.editor.error = format!("Save failed: {err}"),
            },
            Side::Remote => {
                let target = self
                    .tab()
                    .filter(|tab| tab.conn == self.editor.conn)
                    .and_then(|tab| Some((tab.conn, tab.remote.clone()?)));
                let Some((conn, remote)) = target else {
                    self.editor.error = "Connection is no longer active".into();
                    return;
                };
                self.editor.saving = true;
                self.editor.confirm_discard = false;
                self.editor.error.clear();
                self.status = format!("Saving {}…", remote::base_name(&path));
                self.in_flight_ops += 1;
                remote::spawn_op(
                    self.rt.handle(),
                    self.tx.clone(),
                    conn,
                    remote,
                    Op::Write(path, text.into_bytes()),
                );
            }
        }
    }

    fn close_editor(&mut self, force: bool) {
        if self.editor.saving {
            return;
        }
        if !force && self.editor.is_dirty() && !self.editor.confirm_discard {
            self.editor.confirm_discard = true;
            self.editor.error = "Unsaved changes — click Discard to close without saving.".into();
            return;
        }
        self.editor.confirm_discard = false;
        self.sheet = None;
        self.advance_sheet();
    }

    fn open_bookmarks(&mut self) {
        if self.tab().is_some() {
            self.sheet = Some(Sheet::Bookmarks);
        }
    }

    fn add_bookmark(&mut self, side: Side) {
        let Some(tab) = self.tab_mut() else {
            return;
        };
        let (path, remote_flag) = match side {
            Side::Local => (tab.local_dir.display().to_string(), false),
            Side::Remote => (tab.remote_dir.clone(), true),
        };
        if path.trim().is_empty() {
            return;
        }
        if tab
            .site
            .bookmarks
            .iter()
            .any(|b| b.remote == remote_flag && b.path == path)
        {
            self.status = "Folder is already bookmarked".into();
            return;
        }
        let name = remote::base_name(&path);
        let name = if name.is_empty() { path.clone() } else { name };
        let bookmark = config::Bookmark {
            name: name.clone(),
            path,
            remote: remote_flag,
        };
        tab.site.bookmarks.push(bookmark.clone());
        let site_index = tab.site_index;
        if let Some(saved) = self.sites.get_mut(site_index) {
            saved.bookmarks.push(bookmark);
        }
        self.status = match config::save(&self.sites, &self.prefs) {
            Ok(()) => format!("Bookmarked {name}"),
            Err(err) => format!("Bookmarked {name}, but config was not saved: {err}"),
        };
    }

    fn goto_bookmark(&mut self, index: usize) {
        let bookmark = self
            .tab()
            .and_then(|tab| tab.site.bookmarks.get(index))
            .cloned();
        let Some(bookmark) = bookmark else {
            return;
        };
        self.sheet = None;
        if bookmark.remote {
            self.navigate_remote(bookmark.path);
        } else {
            let path = PathBuf::from(&bookmark.path);
            if path.is_dir() {
                self.navigate_local(path);
            } else {
                self.status = format!("Folder not found: {}", bookmark.path);
            }
        }
        self.advance_sheet();
    }

    fn remove_bookmark(&mut self, index: usize) {
        let Some(tab) = self.tab_mut() else {
            return;
        };
        if index >= tab.site.bookmarks.len() {
            return;
        }
        tab.site.bookmarks.remove(index);
        let site_index = tab.site_index;
        if let Some(saved) = self.sites.get_mut(site_index) {
            if index < saved.bookmarks.len() {
                saved.bookmarks.remove(index);
            }
        }
        if let Err(err) = config::save(&self.sites, &self.prefs) {
            self.status = format!("Bookmark removed, but config was not saved: {err}");
        }
    }

    fn open_shortcuts(&mut self) {
        self.sheet = Some(Sheet::Shortcuts);
    }

    fn connect(&mut self, index: usize) {
        self.connect_with_dirs(index, None, None);
    }

    fn connect_with_dirs(
        &mut self,
        index: usize,
        remote_override: Option<String>,
        local_override: Option<String>,
    ) {
        let Some(mut site) = self.sites.get(index).cloned() else {
            return;
        };
        if let Some(dir) = remote_override.filter(|d| !d.trim().is_empty()) {
            site.remote_dir = dir;
        }
        let local_dir = local_override
            .filter(|d| !d.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| {
                if site.local_dir.trim().is_empty() {
                    config::home_dir()
                } else {
                    PathBuf::from(&site.local_dir)
                }
            });
        self.conns += 1;
        let conn = self.conns;
        self.tabs
            .push(Tab::new(conn, index, site.clone(), local_dir));
        self.active_tab = Some(self.tabs.len() - 1);
        self.show_term = false;
        self.status = format!("Connecting to {}:{}…", site.host, site.port);
        self.refresh();
        remote::spawn_connect(self.rt.handle(), self.tx.clone(), conn, site);
    }

    /// Open an SSH shell on the connected site.
    fn open_terminal(&mut self) {
        let Some(site) = self.tab().map(|tab| tab.site.clone()) else {
            return;
        };
        self.close_terminal();
        self.conns += 1;
        let id = self.conns;
        self.term = Some(Term::new(id, format!("{} — shell", site.title())));
        self.show_term = true;
        self.status = format!("Opening a shell on {}…", site.host);
        terminal::spawn_ssh_terminal(self.rt.handle(), self.tx.clone(), id, site);
    }

    /// Open a shell on this machine, in the local pane's folder.
    fn open_local_terminal(&mut self) {
        let dir = self
            .tab()
            .map(|tab| tab.local_dir.clone())
            .unwrap_or_else(config::home_dir);
        self.close_terminal();
        self.conns += 1;
        let id = self.conns;
        match terminal::start_local_in(self.tx.clone(), id, Some(&dir)) {
            Ok(local) => {
                let mut term = Term::new(id, "Local shell".into());
                term.keep = Some(local);
                self.term = Some(term);
                self.show_term = true;
                self.status = format!("Local shell in {}", dir.display());
            }
            Err(err) => self.status = format!("Local shell: {err}"),
        }
    }

    fn close_terminal(&mut self) {
        if let Some(shell) = self.term.take() {
            if let Some(input) = &shell.input {
                input.close();
            }
            if self
                .pending_password
                .as_ref()
                .is_some_and(|(c, _, _)| *c == shell.id)
            {
                self.pending_password = None;
            }
            self.clear_sheets_for_conn(shell.id);
            // Dropping `keep` kills the local PTY; the SSH writer closes with the input.
        }
        self.show_term = false;
    }

    /// Send a key to the open shell while the window shows it.
    fn term_key(&mut self, key: &KeyEvent) -> bool {
        let Some(bytes) = term_bytes(key) else {
            return false;
        };
        if let Some(shell) = self.term.as_mut() {
            if let Some(input) = &shell.input {
                input.send(&bytes);
            }
        }
        // Keys are consumed either way: while the shell is in front nothing else acts on them.
        true
    }

    /// Close the active connection tab (and the shell if no tabs remain).
    fn disconnect(&mut self) {
        if let Some(index) = self.active_tab {
            self.close_tab(index);
        } else {
            self.clear_all_sheets();
            self.close_terminal();
        }
        self.status.clear();
    }

    /// The host-key answer the connecting thread waits on: trust the key, or refuse it.
    fn answer_host_key(&mut self, accept: bool) {
        let Some(Sheet::HostKey {
            conn, reply, host, ..
        }) = self.sheet.take()
        else {
            return;
        };
        if let Some(reply) = reply {
            let _ = reply.send(accept);
        }
        if !accept {
            // Only whatever asked for the key goes away: the shell, or the tab that asked.
            if self.term.as_ref().is_some_and(|shell| shell.id == conn) {
                self.close_terminal();
            } else {
                self.close_tab_by_conn(conn);
            }
            self.status = format!("{host}: host key not trusted");
        }
        self.advance_sheet();
    }

    /// Escape or Cancel: refuse the key, or give up on the login.
    fn dismiss_sheet(&mut self) {
        match self.sheet.take() {
            Some(sheet @ Sheet::HostKey { .. }) => {
                self.sheet = Some(sheet);
                self.answer_host_key(false);
                return;
            }
            Some(Sheet::Password { conn, shell, .. }) => {
                self.pending_password = None;
                if shell {
                    self.close_terminal();
                } else {
                    self.close_tab_by_conn(conn);
                }
                self.status = "Sign-in cancelled".into();
            }
            // The transfer keeps its conflict; Resolve on its row reopens this sheet.
            Some(Sheet::Conflict { .. }) => {}
            Some(Sheet::Editor) => {
                self.sheet = Some(Sheet::Editor);
                self.close_editor(false);
                return;
            }
            Some(Sheet::Restore { .. }) => {
                session::clear_sessions();
            }
            // The name box, delete question, comparison, site editor, import, settings, history, bookmarks, and shortcuts only close.
            Some(Sheet::Prompt { .. })
            | Some(Sheet::Confirm { .. })
            | Some(Sheet::Compare { .. })
            | Some(Sheet::SiteEditor)
            | Some(Sheet::ImportOpenSsh { .. })
            | Some(Sheet::Settings)
            | Some(Sheet::History { .. })
            | Some(Sheet::Bookmarks)
            | Some(Sheet::Shortcuts) => {}
            None => {}
        }
        self.advance_sheet();
    }

    /// Retry the open site's login with the password just typed.
    fn submit_password(&mut self) {
        let Some(Sheet::Password {
            conn: old_conn,
            site,
            host,
            user,
            shell,
            ..
        }) = self.sheet.take()
        else {
            return;
        };
        let password = self.password.text.clone();
        if password.is_empty() {
            self.sheet = Some(Sheet::Password {
                conn: old_conn,
                site,
                host,
                user,
                error: "Enter a password".into(),
                shell,
            });
            return;
        }
        self.conns += 1;
        let conn = self.conns;
        if shell {
            // Reopen the shell with the password just typed; the browser keeps its session.
            let request = match self.tab() {
                Some(tab) => {
                    let mut request = tab.site.clone();
                    request.password = password.clone();
                    request
                }
                None => return,
            };
            if let Some(shell) = self.term.as_mut() {
                shell.id = conn;
                shell.output.clear();
                shell.input = None;
                shell.connected = false;
                shell.status = "Connecting…".into();
            }
            self.pending_password = Some((conn, site, password));
            self.status = format!("Signing in to {host}…");
            self.advance_sheet();
            terminal::spawn_ssh_terminal(self.rt.handle(), self.tx.clone(), conn, request);
            return;
        }
        let request = match self.tab_by_conn_mut(old_conn) {
            Some(tab) => {
                tab.site.password = password.clone();
                tab.conn = conn;
                tab.busy = true;
                tab.site.clone()
            }
            None => return,
        };
        self.pending_password = Some((conn, site, password));
        self.status = format!("Signing in to {host}…");
        self.advance_sheet();
        remote::spawn_connect(self.rt.handle(), self.tx.clone(), conn, request);
    }

    /// Save a retyped password only after the connection that used it succeeds.
    fn save_pending_password(&mut self, conn: u64) {
        if !self
            .pending_password
            .as_ref()
            .is_some_and(|(c, _, _)| *c == conn)
        {
            return;
        }
        let Some((_, site, password)) = self.pending_password.take() else {
            return;
        };
        if let Some(record) = self.sites.get_mut(site) {
            record.password = password;
        }
        if let Err(err) = config::save(&self.sites, &self.prefs) {
            self.status = format!("Connected, but the password was not saved: {err}");
        }
    }

    /// The name at a row index, for the marks that are held by name.
    fn entry_name(&self, side: Side, index: usize) -> Option<String> {
        let tab = self.tab()?;
        let entry = match side {
            Side::Local => tab.local_entries.get(index),
            Side::Remote => tab.remote_entries.get(index),
        }?;
        Some(entry.name.clone())
    }

    /// A press on a row: plain selects, Cmd/Ctrl toggles a mark, Shift marks the range.
    fn row_press(&mut self, side: Side, index: usize, mods: Mods) {
        if mods.shift {
            if let Some(anchor) = self.selected(side) {
                self.mark_range(side, anchor, index);
                self.select(side, index);
                return;
            }
        }
        if mods.cmd || mods.ctrl {
            self.toggle_mark(side, index);
            self.select(side, index);
            return;
        }
        self.clear_marks(side);
        self.select(side, index);
    }

    fn toggle_mark(&mut self, side: Side, index: usize) {
        let Some(name) = self.entry_name(side, index) else {
            return;
        };
        if let Some(tab) = self.tab_mut() {
            let marks = match side {
                Side::Local => &mut tab.local_marked,
                Side::Remote => &mut tab.remote_marked,
            };
            if !marks.remove(&name) {
                marks.insert(name);
            }
        }
    }

    fn mark_range(&mut self, side: Side, from: usize, to: usize) {
        let names = {
            let Some(tab) = self.tab() else {
                return;
            };
            let entries = match side {
                Side::Local => &tab.local_entries,
                Side::Remote => &tab.remote_entries,
            };
            let visible = tab.visible_indices(side);
            let pos_from = visible.iter().position(|&i| i == from);
            let pos_to = visible.iter().position(|&i| i == to);
            if let (Some(a), Some(b)) = (pos_from, pos_to) {
                let (start, end) = if a <= b { (a, b) } else { (b, a) };
                visible[start..=end]
                    .iter()
                    .filter_map(|&idx| entries.get(idx))
                    .map(|entry| entry.name.clone())
                    .collect::<Vec<_>>()
            } else {
                let (start, end) = if from <= to { (from, to) } else { (to, from) };
                entries
                    .iter()
                    .skip(start)
                    .take(end - start + 1)
                    .map(|entry| entry.name.clone())
                    .collect::<Vec<_>>()
            }
        };
        if let Some(tab) = self.tab_mut() {
            let marks = match side {
                Side::Local => &mut tab.local_marked,
                Side::Remote => &mut tab.remote_marked,
            };
            marks.clear();
            marks.extend(names);
        }
    }

    fn select_all(&mut self, side: Side) {
        let names = {
            let Some(tab) = self.tab() else {
                return;
            };
            let entries = match side {
                Side::Local => &tab.local_entries,
                Side::Remote => &tab.remote_entries,
            };
            tab.visible_indices(side)
                .into_iter()
                .filter_map(|idx| entries.get(idx))
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>()
        };
        if let Some(tab) = self.tab_mut() {
            let marks = match side {
                Side::Local => &mut tab.local_marked,
                Side::Remote => &mut tab.remote_marked,
            };
            marks.clear();
            marks.extend(names);
        }
    }

    fn clear_marks(&mut self, side: Side) {
        if let Some(tab) = self.tab_mut() {
            match side {
                Side::Local => tab.local_marked.clear(),
                Side::Remote => tab.remote_marked.clear(),
            }
        }
    }

    /// The visible entry names an action applies to: every marked row, else the selected one.
    fn targets(&self, side: Side) -> Vec<String> {
        let Some(tab) = self.tab() else {
            return Vec::new();
        };
        let (entries, marked) = match side {
            Side::Local => (&tab.local_entries, &tab.local_marked),
            Side::Remote => (&tab.remote_entries, &tab.remote_marked),
        };
        let visible = tab.visible_indices(side);
        if marked.is_empty() {
            let selected = match side {
                Side::Local => tab.local_sel,
                Side::Remote => tab.remote_sel,
            };
            return selected
                .filter(|index| visible.contains(index))
                .and_then(|index| entries.get(index))
                .map(|entry| vec![entry.name.clone()])
                .unwrap_or_default();
        }
        visible
            .into_iter()
            .filter_map(|index| entries.get(index))
            .filter(|entry| marked.contains(&entry.name))
            .map(|entry| entry.name.clone())
            .collect()
    }

    /// The focused pane's selected entry name.
    fn selected_name(&self, side: Side) -> Option<String> {
        let index = self.selected(side)?;
        let tab = self.tab()?;
        let entry = match side {
            Side::Local => tab.local_entries.get(index),
            Side::Remote => tab.remote_entries.get(index),
        }?;
        Some(entry.name.clone())
    }

    /// The open connection and the remote path of `name` in the current folder.
    fn remote_target(&self, name: &str) -> Option<(u64, Arc<Remote>, String)> {
        let tab = self.tab()?;
        Some((
            tab.conn,
            tab.remote.clone()?,
            remote::remote_join(&tab.remote_dir, name),
        ))
    }

    fn prompt_new_folder(&mut self, side: Side) {
        if side == Side::Remote && !self.remote_folder_ready() {
            return;
        }
        self.input.clear();
        self.input.focused = true;
        let hint = match self.tab() {
            Some(tab) => match side {
                Side::Local => tab.local_dir.display().to_string(),
                Side::Remote => tab.remote_dir.clone(),
            },
            None => String::new(),
        };
        self.sheet = Some(Sheet::Prompt {
            title: "New folder".into(),
            hint,
            error: String::new(),
            action: Action::NewFolder(side),
        });
    }

    fn prompt_rename(&mut self, side: Side) {
        if side == Side::Remote && !self.remote_folder_ready() {
            return;
        }
        let Some(name) = self.selected_name(side) else {
            return;
        };
        self.input.replace_text(name.clone());
        self.input.focused = true;
        self.sheet = Some(Sheet::Prompt {
            title: "Rename".into(),
            hint: name.clone(),
            error: String::new(),
            action: Action::Rename(side, name),
        });
    }

    fn confirm_delete(&mut self, side: Side) {
        if side == Side::Remote && !self.remote_folder_ready() {
            return;
        }
        let names = self.targets(side);
        if names.is_empty() {
            return;
        }
        let text = match names.len() {
            1 => format!("Delete “{}”?", names[0]),
            count => format!("Delete {count} selected items?"),
        };
        self.sheet = Some(Sheet::Confirm {
            text,
            action: Action::Delete(side, names),
        });
    }

    fn submit_prompt(&mut self) {
        let Some(Sheet::Prompt {
            title,
            hint,
            action,
            ..
        }) = self.sheet.take()
        else {
            return;
        };
        let value = self.input.text.trim().to_string();
        let invalid = if value.is_empty() {
            Some("A name is required")
        } else if value == "."
            || value == ".."
            || value.contains('/')
            || value.contains('\\')
            || value.contains('\0')
            || (cfg!(windows)
                && value.contains(':')
                && matches!(
                    action,
                    Action::NewFolder(Side::Local) | Action::Rename(Side::Local, _)
                ))
        {
            Some("Enter a single file or folder name without path separators")
        } else {
            None
        };
        if let Some(error) = invalid {
            self.input.focused = true;
            self.sheet = Some(Sheet::Prompt {
                title,
                hint,
                error: error.into(),
                action,
            });
            return;
        }
        match action {
            Action::NewFolder(side) => self.create_folder(side, &value),
            Action::Rename(side, old) => self.rename_entry(side, &old, &value),
            Action::Delete(..) | Action::DeleteSite(_) => {}
        }
        self.advance_sheet();
    }

    fn submit_confirm(&mut self) {
        let Some(Sheet::Confirm { action, .. }) = self.sheet.take() else {
            return;
        };
        match action {
            Action::Delete(side, names) => self.delete_entries(side, &names),
            Action::DeleteSite(index) => self.delete_site(index),
            Action::NewFolder(_) | Action::Rename(..) => {}
        }
        self.advance_sheet();
    }

    fn open_site_editor(&mut self, index: Option<usize>) {
        let existing = index.and_then(|i| self.sites.get(i));
        let mut form = SiteForm {
            editing: existing.map(|_| index.unwrap()),
            use_agent: existing.map(|s| s.use_agent).unwrap_or(true),
            follow_symlinks: existing.map(|s| s.follow_symlinks).unwrap_or(false),
            ..Default::default()
        };
        if let Some(site) = existing {
            form.name.replace_text(site.name.clone());
            form.host.replace_text(site.host.clone());
            form.port.replace_text(if site.port == 0 {
                "22".into()
            } else {
                site.port.to_string()
            });
            form.user.replace_text(site.user.clone());
            form.password.replace_text(site.password.clone());
            form.key_path.replace_text(site.key_path.clone());
            form.remote_dir.replace_text(site.remote_dir.clone());
            form.local_dir.replace_text(site.local_dir.clone());
            form.host.focused = true;
        } else {
            form.port.replace_text("22");
            form.name.focused = true;
        }
        self.site_form = form;
        self.sheet = Some(Sheet::SiteEditor);
    }

    fn submit_site_editor(&mut self) {
        if !matches!(self.sheet, Some(Sheet::SiteEditor)) {
            return;
        }
        let host = self.site_form.host.text.trim().to_string();
        if host.is_empty() {
            self.site_form.error = "Host is required".into();
            return;
        }
        let port_text = self.site_form.port.text.trim();
        let port = if port_text.is_empty() {
            22
        } else {
            match port_text.parse::<u16>() {
                Ok(p) if p > 0 => p,
                _ => {
                    self.site_form.error = "Port must be a number between 1 and 65535".into();
                    return;
                }
            }
        };
        let mut site = self
            .site_form
            .editing
            .and_then(|i| self.sites.get(i).cloned())
            .unwrap_or_default();
        site.name = self.site_form.name.text.trim().to_string();
        site.host = host;
        site.port = port;
        site.user = self.site_form.user.text.trim().to_string();
        site.password = self.site_form.password.text.clone();
        site.key_path = self.site_form.key_path.text.trim().to_string();
        site.remote_dir = self.site_form.remote_dir.text.trim().to_string();
        site.local_dir = self.site_form.local_dir.text.trim().to_string();
        site.use_agent = self.site_form.use_agent;
        site.follow_symlinks = self.site_form.follow_symlinks;
        let label = site.title().to_string();
        let action_word =
            if let Some(index) = self.site_form.editing.filter(|&i| i < self.sites.len()) {
                self.sites[index] = site;
                self.site_sel = index;
                "Saved"
            } else {
                self.sites.push(site);
                self.site_sel = self.sites.len() - 1;
                "Added"
            };
        self.sheet = None;
        self.status = match config::save(&self.sites, &self.prefs) {
            Ok(()) => format!("{action_word} {label}"),
            Err(err) => format!("{action_word} {label}, but config was not saved: {err}"),
        };
        self.advance_sheet();
    }

    fn confirm_delete_site(&mut self, index: usize) {
        let Some(site) = self.sites.get(index) else {
            return;
        };
        self.sheet = Some(Sheet::Confirm {
            text: format!("Delete saved site “{}”?", site.title()),
            action: Action::DeleteSite(index),
        });
    }

    fn delete_site(&mut self, index: usize) {
        if index >= self.sites.len() {
            return;
        }
        let removed = self.sites.remove(index);
        if self.sites.is_empty() {
            self.site_sel = 0;
        } else if self.site_sel >= self.sites.len() {
            self.site_sel = self.sites.len() - 1;
        }
        self.status = match config::save(&self.sites, &self.prefs) {
            Ok(()) => format!("Deleted {}", removed.title()),
            Err(err) => format!(
                "Deleted {}, but config was not saved: {err}",
                removed.title()
            ),
        };
    }

    fn open_import_openssh(&mut self) {
        let sheet = match crate::openssh::import() {
            Ok((sites, warnings)) => Sheet::ImportOpenSsh {
                sites: sites
                    .into_iter()
                    .filter(|site| {
                        !self
                            .sites
                            .iter()
                            .any(|existing| existing.title().eq_ignore_ascii_case(&site.name))
                    })
                    .map(|site| (site, false))
                    .collect(),
                warnings,
            },
            Err(err) => Sheet::ImportOpenSsh {
                sites: Vec::new(),
                warnings: vec![format!("{err:#}")],
            },
        };
        self.sheet = Some(sheet);
    }

    fn toggle_import_site(&mut self, index: usize) {
        if let Some(Sheet::ImportOpenSsh { sites, .. }) = self.sheet.as_mut() {
            if let Some((_, checked)) = sites.get_mut(index) {
                *checked = !*checked;
            }
        }
    }

    fn set_all_import_sites(&mut self, selected: bool) {
        if let Some(Sheet::ImportOpenSsh { sites, .. }) = self.sheet.as_mut() {
            for (_, checked) in sites.iter_mut() {
                *checked = selected;
            }
        }
    }

    fn submit_import_openssh(&mut self) {
        let Some(Sheet::ImportOpenSsh { sites, .. }) = self.sheet.take() else {
            return;
        };
        let picked: Vec<Site> = sites
            .into_iter()
            .filter_map(|(site, checked)| checked.then_some(site))
            .collect();
        let count = picked.len();
        if count > 0 {
            self.sites.extend(picked);
            self.site_sel = self.sites.len() - 1;
            self.status = match config::save(&self.sites, &self.prefs) {
                Ok(()) => format!("Imported {count} site(s)"),
                Err(err) => format!("Imported {count} site(s), but config was not saved: {err}"),
            };
        } else {
            self.status = "No sites selected to import".into();
        }
        self.advance_sheet();
    }

    fn create_folder(&mut self, side: Side, name: &str) {
        match side {
            Side::Remote => {
                let Some((conn, remote, path)) = self.remote_target(name) else {
                    return;
                };
                self.status = format!("Create folder {name}…");
                self.in_flight_ops += 1;
                remote::spawn_op(
                    self.rt.handle(),
                    self.tx.clone(),
                    conn,
                    remote,
                    Op::Mkdir(path),
                );
            }
            Side::Local => {
                let Some(dir) = self.tab().map(|tab| tab.local_dir.clone()) else {
                    return;
                };
                match std::fs::create_dir(dir.join(name)) {
                    Ok(()) => {
                        self.status = format!("Created {name}");
                        self.refresh_local();
                    }
                    Err(err) => self.status = format!("Create {name}: {err}"),
                }
            }
        }
    }

    fn rename_entry(&mut self, side: Side, old: &str, new: &str) {
        match side {
            Side::Remote => {
                let Some((conn, remote, from)) = self.remote_target(old) else {
                    return;
                };
                let Some(to) = self.remote_target(new).map(|(_, _, path)| path) else {
                    return;
                };
                self.status = format!("Rename {old}…");
                self.in_flight_ops += 1;
                remote::spawn_op(
                    self.rt.handle(),
                    self.tx.clone(),
                    conn,
                    remote,
                    Op::Rename(from, to),
                );
            }
            Side::Local => {
                let Some(dir) = self.tab().map(|tab| tab.local_dir.clone()) else {
                    return;
                };
                match crate::local::rename_no_replace(&dir.join(old), &dir.join(new)) {
                    Ok(()) => {
                        self.status = format!("Renamed to {new}");
                        self.refresh_local();
                    }
                    Err(err) => self.status = format!("Rename {old}: {err}"),
                }
            }
        }
    }

    fn delete_entries(&mut self, side: Side, names: &[String]) {
        match side {
            Side::Remote => {
                let request = self
                    .tab()
                    .and_then(|tab| Some((tab.conn, tab.remote.clone()?, tab.remote_dir.clone())));
                let Some((conn, remote, dir)) = request else {
                    return;
                };
                let paths: Vec<String> = names
                    .iter()
                    .map(|name| remote::remote_join(&dir, name))
                    .collect();
                self.status = format!("Delete {} item(s)…", paths.len());
                self.in_flight_ops += 1;
                remote::spawn_op(
                    self.rt.handle(),
                    self.tx.clone(),
                    conn,
                    remote,
                    Op::Delete(paths),
                );
            }
            Side::Local => {
                let Some(dir) = self.tab().map(|tab| tab.local_dir.clone()) else {
                    return;
                };
                let mut failures = Vec::new();
                for name in names {
                    let path = dir.join(name);
                    let result = match std::fs::symlink_metadata(&path) {
                        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
                        Ok(_) => std::fs::remove_file(&path),
                        Err(err) => Err(err),
                    };
                    if let Err(err) = result {
                        failures.push(format!("{name}: {err}"));
                    }
                }
                self.status = if failures.is_empty() {
                    format!("Deleted {} item(s)", names.len())
                } else {
                    failures.join("; ")
                };
                self.refresh_local();
            }
        }
        self.clear_marks(side);
    }

    fn selected(&self, side: Side) -> Option<usize> {
        let tab = self.tab()?;
        let (index, entries, filter) = match side {
            Side::Local => (tab.local_sel, &tab.local_entries, &tab.local_filter),
            Side::Remote => (tab.remote_sel, &tab.remote_entries, &tab.remote_filter),
        };
        let index = index?;
        let entry = entries.get(index)?;
        entry
            .name
            .to_lowercase()
            .contains(&filter.text.trim().to_lowercase())
            .then_some(index)
    }

    /// Walk the focused pane's selection by `delta` visible rows.
    fn step(&mut self, side: Side, delta: isize) {
        let Some(tab) = self.tab() else { return };
        let visible = tab.visible_indices(side);
        if visible.is_empty() {
            return;
        }
        let pos = self
            .selected(side)
            .and_then(|idx| visible.iter().position(|&v| v == idx))
            .map(|pos| pos as isize)
            .unwrap_or(if delta > 0 {
                -1
            } else {
                visible.len() as isize
            });
        let next_pos = (pos + delta).clamp(0, visible.len() as isize - 1) as usize;
        self.select(side, visible[next_pos]);
    }

    /// Walk the focused pane by `delta` visible rows while extending marks.
    fn step_mark(&mut self, side: Side, delta: isize) {
        let prev = self.selected(side);
        self.step(side, delta);
        let curr = self.selected(side);
        for index in [prev, curr].into_iter().flatten() {
            if let Some(name) = self.entry_name(side, index) {
                if let Some(tab) = self.tab_mut() {
                    let marks = match side {
                        Side::Local => &mut tab.local_marked,
                        Side::Remote => &mut tab.remote_marked,
                    };
                    marks.insert(name);
                }
            }
        }
    }

    fn toggle_preview(&mut self) {
        self.show_preview = !self.show_preview;
    }

    fn clear_filter(&mut self, side: Side) {
        if let Some(tab) = self.tab_mut() {
            match side {
                Side::Local => tab.local_filter.clear(),
                Side::Remote => tab.remote_filter.clear(),
            }
        }
    }

    fn submit_path(&mut self, side: Side) {
        let raw = {
            let Some(tab) = self.tab() else {
                return;
            };
            match side {
                Side::Local => tab.local_path_input.text.trim().to_string(),
                Side::Remote => tab.remote_path_input.text.trim().to_string(),
            }
        };
        match side {
            Side::Local => {
                if raw.is_empty() {
                    if let Some(tab) = self.tab_mut() {
                        tab.local_path_input
                            .replace_text(tab.local_dir.display().to_string());
                        tab.local_path_input.focused = false;
                    }
                    return;
                }
                let path = if raw == "~" {
                    config::home_dir()
                } else if let Some(rest) = raw.strip_prefix("~/") {
                    config::home_dir().join(rest)
                } else {
                    PathBuf::from(&raw)
                };
                if path.is_dir() {
                    self.navigate_local(path);
                } else {
                    self.status = format!("Folder not found: {}", path.display());
                }
            }
            Side::Remote => {
                if raw.is_empty() {
                    if let Some(tab) = self.tab_mut() {
                        tab.remote_path_input.replace_text(tab.remote_dir.clone());
                        tab.remote_path_input.focused = false;
                    }
                    return;
                }
                self.navigate_remote(raw);
            }
        }
    }

    fn refresh(&mut self) {
        self.refresh_local();
        self.persist_sessions();
    }

    fn refresh_local(&mut self) {
        let (show_hidden, column, asc) = (self.show_hidden, self.sort.column(), self.sort_asc);
        let mut entries = match self.tab() {
            Some(tab) => list_local(&tab.local_dir, show_hidden, true, false).unwrap_or_default(),
            None => return,
        };
        sort_entries(&mut entries, column, asc);
        if let Some(tab) = self.tab_mut() {
            tab.local_sel = selection_after_listing(&tab.local_entries, tab.local_sel, &entries);
            tab.local_entries = entries;
            tab.local_marked
                .retain(|name| tab.local_entries.iter().any(|entry| &entry.name == name));
        }
    }

    /// Order both listings the way the view options say.
    fn resort(&mut self) {
        let (column, asc) = (self.sort.column(), self.sort_asc);
        for tab in &mut self.tabs {
            for (entries, selection) in [
                (&mut tab.local_entries, &mut tab.local_sel),
                (&mut tab.remote_entries, &mut tab.remote_sel),
            ] {
                let name = selection
                    .and_then(|i| entries.get(i))
                    .map(|entry| entry.name.clone());
                sort_entries(entries, column, asc);
                *selection =
                    name.and_then(|name| entries.iter().position(|entry| entry.name == name));
            }
        }
    }

    fn cycle_sort(&mut self) {
        self.sort = self.sort.next();
        self.resort();
    }

    fn flip_sort(&mut self) {
        self.sort_asc = !self.sort_asc;
        self.resort();
    }

    fn remote_folder_ready(&self) -> bool {
        self.tab().is_some_and(Tab::remote_folder_ready)
    }

    /// Compare the two open folders and show where they differ.
    fn open_compare(&mut self) {
        if !self.remote_folder_ready() {
            return;
        }
        let Some(tab) = self.tab() else {
            return;
        };
        let comparison = compare(&tab.local_entries, &tab.remote_entries);
        self.sheet = Some(Sheet::Compare { comparison });
    }

    fn toggle_compare_row(&mut self, index: usize) {
        if let Some(Sheet::Compare { comparison }) = self.sheet.as_mut() {
            if let Some(row) = comparison.rows.get_mut(index) {
                row.selected = !row.selected;
            }
        }
    }

    fn set_all_compare_rows(&mut self, selected: bool) {
        if let Some(Sheet::Compare { comparison }) = self.sheet.as_mut() {
            for row in comparison.rows.iter_mut() {
                row.selected = selected;
            }
        }
    }

    /// Bring over checked items that the server has and this folder lacks, or has differently.
    fn sync_to_local(&mut self) {
        let Some(Sheet::Compare { comparison }) = self.sheet.take() else {
            return;
        };
        self.advance_sheet();
        let names = comparison.selected_to_local();
        if names.is_empty() {
            self.status = "No remote items selected to download".into();
            return;
        }
        self.download_names(&names);
    }

    /// Send checked items that this folder has and the server lacks, or has differently.
    fn sync_to_remote(&mut self) {
        let Some(Sheet::Compare { comparison }) = self.sheet.take() else {
            return;
        };
        self.advance_sheet();
        let names = comparison.selected_to_remote();
        if names.is_empty() {
            self.status = "No local items selected to upload".into();
            return;
        }
        self.upload_names(&names);
    }

    /// Drop a row an earlier run saved; it never starts.
    fn forget_pending(&mut self, index: usize) {
        if index < self.pending.len() {
            self.pending.remove(index);
            self.persist_queue();
        }
    }

    fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.refresh_local();
        self.reload_remote();
    }

    /// The entry the preview follows: the focused pane's selection, when it is a file.
    fn preview_target(&self) -> Option<(Side, String)> {
        let side = self.focus;
        let index = self.selected(side)?;
        let tab = self.tab()?;
        let entry = match side {
            Side::Local => tab.local_entries.get(index),
            Side::Remote => tab.remote_entries.get(index),
        }?;
        if entry.is_dir {
            return None;
        }
        let path = match side {
            Side::Local => tab.local_dir.join(&entry.name).display().to_string(),
            Side::Remote => remote::remote_join(&tab.remote_dir, &entry.name),
        };
        Some((side, path))
    }

    /// Load the selected file's preview when the selection moved to another file.
    fn sync_preview(&mut self) -> bool {
        let Some((side, path)) = self.preview_target() else {
            if self.preview.path.is_empty() {
                return false;
            }
            self.preview = Preview::default();
            return true;
        };
        if self.preview.side == Some(side) && self.preview.path == path {
            return false;
        }
        self.preview = Preview {
            side: Some(side),
            path: path.clone(),
            loading: true,
            ..Default::default()
        };
        match side {
            Side::Local => {
                self.preview.loading = false;
                match read_preview_limited(std::path::Path::new(&path), PREVIEW_LIMIT) {
                    Ok((text, binary, truncated)) => {
                        self.preview.binary = binary;
                        self.preview.text = text;
                        self.preview.truncated = truncated;
                    }
                    Err(err) => self.preview.error = err.to_string(),
                }
            }
            Side::Remote => {
                let target = self
                    .tab()
                    .and_then(|tab| Some((tab.conn, tab.remote.clone()?)));
                match target {
                    Some((conn, remote)) => {
                        remote::spawn_preview_text(
                            self.rt.handle(),
                            self.tx.clone(),
                            conn,
                            None,
                            remote,
                            path,
                            PREVIEW_LIMIT,
                        );
                        self.preview.loading = true;
                    }
                    // No connection (a scene): keep whatever the scene seeded.
                    None => self.preview.loading = false,
                }
            }
        }
        true
    }

    fn select(&mut self, side: Side, index: usize) {
        self.focus = side;
        if let Some(tab) = self.tab_mut() {
            match side {
                Side::Local => tab.local_sel = Some(index),
                Side::Remote => tab.remote_sel = Some(index),
            }
        }
    }

    fn open(&mut self, side: Side, index: usize) {
        let entry = self
            .tab()
            .and_then(|tab| match side {
                Side::Local => tab.local_entries.get(index),
                Side::Remote => tab.remote_entries.get(index),
            })
            .cloned();
        let Some(entry) = entry else { return };
        if !entry.is_dir {
            match side {
                Side::Local => self.upload_names(&[entry.name]),
                Side::Remote => self.download_names(&[entry.name]),
            }
            return;
        }
        match side {
            Side::Local => {
                if let Some(dir) = self.tab().map(|t| t.local_dir.join(&entry.name)) {
                    self.navigate_local(dir);
                }
            }
            Side::Remote => {
                if let Some(dir) = self
                    .tab()
                    .map(|t| remote::remote_join(&t.remote_dir, &entry.name))
                {
                    self.navigate_remote(dir);
                }
            }
        }
    }

    fn navigate_local(&mut self, dir: PathBuf) {
        if let Some(tab) = self.tab_mut() {
            tab.local_path_input.replace_text(dir.display().to_string());
            tab.local_path_input.focused = false;
            tab.local_filter.clear();
            tab.local_dir = dir;
            tab.local_sel = None;
            tab.local_marked.clear();
        }
        self.refresh_local();
        self.persist_sessions();
    }

    /// Re-list the open remote folder (an upload may have changed it).
    fn reload_remote(&mut self) {
        if let Some(conn) = self.tab().map(|tab| tab.conn) {
            self.reload_remote_for(conn);
        }
    }

    fn reload_remote_for(&mut self, conn: u64) {
        let listing = match self.tab_by_conn(conn) {
            Some(tab) if tab.remote_folder_ready() => tab.remote.as_ref().map(|remote| {
                (
                    tab.conn,
                    remote.clone(),
                    tab.remote_dir.clone(),
                    tab.site.follow_symlinks,
                )
            }),
            _ => None,
        };
        if let Some((conn, remote, dir, follow)) = listing {
            self.list_remote(conn, remote, dir, follow);
        }
    }

    fn navigate_remote(&mut self, dir: String) {
        let Some(tab) = self.tab_mut() else { return };
        let Some(remote) = tab.remote.clone() else {
            return;
        };
        tab.remote_path_input.replace_text(tab.remote_dir.clone());
        tab.remote_path_input.focused = false;
        let (conn, follow) = (tab.conn, tab.site.follow_symlinks);
        self.status = format!("Listing {dir}…");
        self.list_remote(conn, remote, dir, follow);
    }

    fn up(&mut self, side: Side) {
        match side {
            Side::Local => {
                let parent = self
                    .tab()
                    .and_then(|tab| tab.local_dir.parent().map(|p| p.to_path_buf()));
                if let Some(parent) = parent {
                    self.navigate_local(parent);
                }
            }
            Side::Remote => {
                let parent = self.tab().map(|tab| remote::remote_parent(&tab.remote_dir));
                if let Some(parent) = parent {
                    self.navigate_remote(parent);
                }
            }
        }
    }

    fn list_remote(&mut self, conn: u64, remote: Arc<Remote>, dir: String, follow: bool) {
        self.ids += 1;
        let request = self.ids;
        if let Some(tab) = self.tab_by_conn_mut(conn) {
            tab.busy = true;
            tab.listing_request = Some((request, dir.clone()));
        }
        remote::spawn_list(
            self.rt.handle(),
            self.tx.clone(),
            conn,
            request,
            remote,
            dir,
            follow,
        );
    }

    fn download(&mut self) {
        let names = self.targets(Side::Remote);
        self.download_names(&names);
    }

    /// Queue these remote entries (folders included) for download into the local folder.
    fn download_names(&mut self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let request = self.tab().and_then(|tab| {
            Some((
                tab.conn,
                tab.remote.clone()?,
                tab.remote_dir.clone(),
                tab.local_dir.clone(),
                tab.site.clone(),
            ))
        });
        let Some((conn, remote, dir, local_dir, site)) = request else {
            return;
        };
        let paths: Vec<String> = names
            .iter()
            .map(|name| remote::remote_join(&dir, name))
            .collect();
        self.batches += 1;
        let batch = self.batches;
        self.status = match paths.len() {
            1 => format!("Queueing {}", remote::base_name(&paths[0])),
            count => format!("Queueing {count} items"),
        };
        self.clear_marks(Side::Remote);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.walks.push(cancelled.clone());
        remote::spawn_download(
            self.rt.handle(),
            self.tx.clone(),
            conn,
            remote,
            paths,
            local_dir,
            self.prefs.overwrite,
            site.follow_symlinks,
            site.name.clone(),
            site.host.clone(),
            site.user.clone(),
            batch,
            format!("Download · {}", site.title()),
            cancelled,
        );
    }

    fn upload(&mut self) {
        let names = self.targets(Side::Local);
        self.upload_names(&names);
    }

    /// Queue these local entries (folders included) for upload into the open remote folder.
    fn upload_names(&mut self, names: &[String]) {
        if names.is_empty() || !self.remote_folder_ready() {
            return;
        }
        let request = self.tab().and_then(|tab| {
            Some((
                tab.conn,
                tab.remote.clone()?,
                tab.local_dir.clone(),
                tab.remote_dir.clone(),
                tab.site.clone(),
            ))
        });
        let Some((conn, remote, local_dir, remote_dir, site)) = request else {
            return;
        };
        let paths: Vec<PathBuf> = names.iter().map(|name| local_dir.join(name)).collect();
        self.batches += 1;
        let batch = self.batches;
        self.status = match paths.len() {
            1 => format!("Queueing {}", remote::base_name(&names[0])),
            count => format!("Queueing {count} items"),
        };
        self.clear_marks(Side::Local);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.walks.push(cancelled.clone());
        remote::spawn_upload(
            self.rt.handle(),
            self.tx.clone(),
            conn,
            remote,
            paths,
            remote_dir,
            self.prefs.overwrite,
            site.follow_symlinks,
            site.name.clone(),
            site.host.clone(),
            site.user.clone(),
            batch,
            format!("Upload · {}", site.title()),
            cancelled,
        );
    }
}

fn selection_after_listing(old: &[Entry], selected: Option<usize>, new: &[Entry]) -> Option<usize> {
    match selected.and_then(|index| old.get(index)) {
        Some(entry) => new
            .iter()
            .position(|new_entry| new_entry.name == entry.name),
        None => (!new.is_empty()).then_some(0),
    }
}

fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let theme = tok::theme(true);
    let mut content = rune::col()
        .key("root")
        .w_full()
        .h_full()
        .min_h(0.0)
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .child(header(s, &theme));
    if !s.tabs.is_empty() || s.term.is_some() {
        content = content.child(tab_bar(s, &theme));
    }
    content = if s.show_term && s.term.is_some() {
        content.child(terminal_panel(s, &theme))
    } else {
        match s.tab() {
            Some(_) if s.show_preview => content
                .child(panes(s, &theme))
                .child(preview_panel(s, &theme)),
            Some(_) => content.child(panes(s, &theme)),
            None => content.child(sites_panel(s, &theme)),
        }
    };
    let mut root = rune::el()
        .key("window")
        .w_full()
        .h_full()
        .fill(theme.bg)
        .child(content.child(footer(s, &theme)));
    if s.confirm_quit || s.sheet.is_some() {
        root = root.child(sheet_overlay(s, &theme));
    }
    root
}

/// Keys the panes take while no modal is open: Return opens the focused row, Backspace goes
/// up a folder, Up and Down walk the focused pane, Escape closes the connection.
fn keys(s: &mut State, key: &KeyEvent, _tx: &mut Tx) -> bool {
    if s.confirm_quit {
        if matches!(key.key, Key::Escape) {
            s.confirm_quit = false;
            return true;
        }
        return false;
    }
    if s.sheet.is_some() {
        if matches!(key.key, Key::Escape) {
            s.dismiss_sheet();
            return true;
        }
        return false;
    }
    if s.show_term && s.term.is_some() {
        return s.term_key(key);
    }
    if s.tab().is_some_and(Tab::any_input_focused) {
        if matches!(key.key, Key::Escape) {
            if let Some(tab) = s.tab_mut() {
                tab.blur_inputs();
            }
            return true;
        }
        return false;
    }
    match key.key {
        Key::Function(1) => {
            s.open_shortcuts();
            true
        }
        Key::Tab if s.tab().is_some() => {
            s.focus = match s.focus {
                Side::Local => Side::Remote,
                Side::Remote => Side::Local,
            };
            true
        }
        Key::Command('a' | 'A') if s.tab().is_some() => {
            s.select_all(s.focus);
            true
        }
        Key::Command('p' | 'P') if s.tab().is_some() => {
            s.toggle_preview();
            true
        }
        Key::Command('w' | 'W') if s.tab().is_some() || (s.show_term && s.term.is_some()) => {
            s.close_active_tab();
            true
        }
        Key::Escape if s.tab().is_some() => {
            s.disconnect();
            true
        }
        Key::Enter if s.tab().is_none() => {
            s.connect(s.site_sel);
            true
        }
        Key::Enter => {
            if let Some(index) = s.selected(s.focus) {
                s.open(s.focus, index);
            }
            true
        }
        Key::Function(2) if s.tab().is_some() => {
            s.prompt_rename(s.focus);
            true
        }
        Key::Function(7) if s.tab().is_some() => {
            s.prompt_new_folder(s.focus);
            true
        }
        Key::Delete if s.tab().is_some() => {
            s.confirm_delete(s.focus);
            true
        }
        Key::Delete if s.tab().is_none() && s.site_sel < s.sites.len() => {
            s.confirm_delete_site(s.site_sel);
            true
        }
        Key::Backspace if s.tab().is_some() => {
            s.up(s.focus);
            true
        }
        Key::Up if s.tab().is_some() && key.mods.shift => {
            s.step_mark(s.focus, -1);
            true
        }
        Key::Down if s.tab().is_some() && key.mods.shift => {
            s.step_mark(s.focus, 1);
            true
        }
        Key::Up if s.tab().is_some() => {
            s.step(s.focus, -1);
            true
        }
        Key::Down if s.tab().is_some() => {
            s.step(s.focus, 1);
            true
        }
        Key::Up if !s.sites.is_empty() => {
            s.site_sel = s.site_sel.saturating_sub(1);
            true
        }
        Key::Down if !s.sites.is_empty() => {
            s.site_sel = (s.site_sel + 1).min(s.sites.len() - 1);
            true
        }
        _ => false,
    }
}

fn button(
    key: impl Into<String>,
    label: &str,
    theme: &tok::Theme,
    on: impl Fn(&mut State) + 'static,
) -> El {
    button_tx(key, label, theme, move |s, _| on(s))
}

fn button_tx(
    key: impl Into<String>,
    label: &str,
    theme: &tok::Theme,
    on: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    rune::row()
        .key(key)
        .h(26.0)
        .px(10.0)
        .radius(6.0)
        .items_center()
        .fill(theme.card)
        .border(1.0, theme.card_border)
        .hover_fill(theme.hover)
        .on_press_tx(on)
        .child(rune::text(label).color(theme.text))
}

fn modified_label(modified: Option<std::time::SystemTime>) -> String {
    let Some(time) = modified else {
        return String::new();
    };
    let dt: chrono::DateTime<chrono::Local> = time.into();
    dt.format("%Y-%m-%d %H:%M").to_string()
}

fn size_label(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The name of a "Keep both" copy, written beside the file it duplicates.
fn copy_name(name: &std::ffi::OsStr, id: u64) -> std::ffi::OsString {
    let path = std::path::Path::new(name);
    let mut copy = path.file_stem().unwrap_or(name).to_os_string();
    copy.push(format!(" (copy {id})"));
    if let Some(ext) = path.extension() {
        copy.push(".");
        copy.push(ext);
    }
    copy
}
