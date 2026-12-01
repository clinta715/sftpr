# Parity with `sftpplus`

Feature-by-feature status against the Python `sftpplus` client.

## Implemented

| Python feature | sftpr |
|---|---|
| Multi-tabbed SFTP client | Tab bar with SFTP and terminal tabs; each tab has its own session, so several sites stay connected simultaneously |
| Site manager (add/edit/copy/delete) | Sites tab, encrypted passwords, key-file auth |
| Connection type per site | `SFTP Browser` / `SSH Terminal` |
| SSH terminal | `src/terminal.rs`, russh PTY, stateful ANSI/UTF-8 decoding (split sequences and code points survive chunk boundaries), terminal query replies |
| Local terminal | `portable-pty` shell with real PTY |
| Collapsible local browser | View > Show local pane |
| Dual-pane local/remote browser | Yes, resizable 50/50 with preview pane |
| Upload/download files and folders | Yes, per-file jobs, directory recursion. Right-click shows Upload in the local pane and Download in the remote pane, for files and folders; acting on a selected row queues the whole selection as one batch |
| Progress, speed, ETA | Per-file and overall, with concurrency limit |
| Queue pause/stop/cancel/retry | Yes; priority (move up) and transient auto-retry. The transfers list is virtualized, so very large batches stay responsive |
| Persistent transfer queue | `queue.json`, restored with site connections. Queued and in-flight jobs are saved on exit with their checkpoint IDs |
| Transfer history + export | `history.json`, JSON/CSV/TXT export dialog; cancelled transfers are recorded as `cancelled` rather than `failed` |
| Persistent preferences | `config.json` |
| File preview (text/image) | Preview panel, Ctrl+P, click selection; images decode on a worker thread with pixel/allocation limits |
| View/Edit text file | Editor window; read-only for binary/truncated files; closing with unsaved edits asks for a second Close |
| Bookmarks per host | Add/navigate/remove, imported from Python |
| Directory tree (above/below) | Local sync tree, remote async tree, context menu |
| Drag and drop between panes | Table row drag to opposite pane |
| Context menus | File table (files and folders), tree, tabs, transfers, customizable visibility |
| Customizable toolbar | Order and visibility in Settings; Ctrl+Shift+T |
| Keyboard shortcuts + F1 help | Yes; terminal tabs own all keystrokes (Ctrl+W and F1 go to the shell) |
| Keyboard-interactive (PAM) logins | Password fallback |
| Tab rename / close others | Context menu + double-click rename |
| Session restore | `sessions.json`, ask/always/never; in-flight transfers are re-queued on exit |
| Confirm exit | Dialog with queue/session save |
| Show hidden files, sorting | Menu toggle, clickable column headers |
| Status bar path copy | Focused pane path copy button |
| Host-key verification | known_hosts + fingerprint prompt; changed-key warning. Time spent on the prompt does not count against the 45 s connect timeout |
| Encrypted credential storage | Fernet key in separate `0600` file |
| Python config import | Sites, passwords, bookmarks; one-time |
| Follow symlinks | Global/site preference for listings and transfers; canonical-path guards stop symlink cycles |
| Logging | `logs/sftpr.log` |

## Deliberate differences

| Python behaviour | sftpr behaviour | Reason |
|---|---|---|
| New SSH connection per operation ("ephemeral") | One persistent SFTP session per tab, shared by transfers | Standard client model; avoids repeated auth latency. The session is dropped with the tab. |
| Double-click asks for a save location | Double-click transfers to the opposite pane | The dual pane already defines the destination. |
| Toolbar drag-to-reorder | Up/Down buttons in Settings | Same result, simpler egui implementation. |
| Terminal output keeps scrollback via QPlainTextEdit | Plain-text scrollback, ANSI stripped | Matches the Python terminal's plain-text model; no color rendering. |
| Transfer pause is per queue | Queue-wide pause | Active streams continue; queued jobs hold. |
| Per-menu customizer tabs | Single checklist with prefixed ids | Same settings, one dialog. |
| Tree current-path highlight | No highlight | The path bar shows the current directory; tree selection is not persisted. |
| Native file/folder pickers for key/preview/save | Text path fields / pane navigation | No extra GUI toolkit dependency. |
| SVG preview | Not supported (PNG/JPEG/GIF/BMP/WEBP/ICO) | `image` crate decoders. |
| Transfer resume from partial file | Resumes uploads and downloads from confirmed checkpoints after reconnecting or restoring the queue | A temporary sibling holds incomplete data. Changed sources and invalid partial lengths cause a safe restart. |
| One generic "Upload/Download" action in both panes | "Upload" in the local pane, "Download" in the remote pane, on files and folders | The direction is implied by the pane; no dispatch guessing. |
| Context action uses the current table selection | Uses the whole selection when the clicked row is part of it, otherwise just the clicked row | Matches common file managers and drag-and-drop behaviour. |
| Ephemeral per-operation connections for security | Persistent authenticated session | Trade-off: fewer auth handshakes, same encrypted channel. |

## Robustness beyond the Python client

| Area | sftpr |
|---|---|
| Transfer conflicts | Skip, Replace, or Keep both for individual files or the remaining conflicts in a batch. |
| File browsing | Filter filenames per pane and compare the two open folders by size and modification time. |
| OpenSSH integration | Import static host aliases and use a local agent and single jump host for SFTP and SSH terminals. |
| Failed/cancelled transfers | Cancellation and permanent errors clean up staged files when the destination is reachable. Connection failures retain checkpoints for retry. |
| Download paths | Remote-provided entry names must be a single normal path component; `..`, separators and absolute names are skipped |
| Symlink cycles | Local and remote directory walks use canonical-path visited sets plus a depth cap |
| Config files | `config.json`, `queue.json`, `history.json`, `sessions.json`, `fernet.key` and known_hosts rewrites are atomic; created `0600` on Unix |
| Corrupt config | Invalid JSON is preserved as `config.json.corrupt` instead of being overwritten with defaults |
| Encryption key | Only a missing key is generated; an unreadable or invalid key is reported, never replaced |
| Persistence cost | History and queue writes are batched per second and at batch end instead of once per completed file |
| Event bursts | At most 4096 UI events are processed per frame; the rest spill to the next frame |
| Selection refresh | Selection survives refreshes and transfer completion; names that disappeared are dropped, navigation starts clean |

## Verification performed

- `cargo test --all-targets` covers the backend, in-process SSH and agent
  integration, and headless egui UI.
- Integration tests start an in-process SSH/SFTP server with temporary keys and
  known_hosts, so no external sshd or `~/.ssh` mutation is needed:
  - `sftp_roundtrip`: connect, host-key handling, upload, list, download,
    overwrite refusal, rename, recursive delete.
  - `ssh_terminal_roundtrip`: PTY/shell channel input-output round trip.
  - `local_terminal_roundtrip`: local PTY shell (works with fish, including
    terminal capability replies).
  - `imports_python_config`: real Fernet key + Python-format connections file,
    including type/commands/bookmarks.
  - `export_roundtrip`: history JSON/CSV/TXT export.
  - `queue_and_session_roundtrip`: queue/session persistence.
  - `failed_transfers_remove_partial_destinations`: injected mid-transfer read
    and write failures remove the partial upload/download.
  - `upload_walk_stops_at_symlink_cycle`: a local symlink loop terminates.
  - `prompt_pauses_connect_timeout` / `timeout_fires_without_prompt`: the
    connect deadline is suspended only while a host-key prompt is open.
- UI tests (`egui_kittest` + AccessKit) drive the real `App`: site creation,
  settings and toolbar reorder/reset, context-menu visibility, F1 help,
  keyboard shortcuts, pane rendering/sorting, preview, View/Edit, history and
  export, context menus (delete, copy path), tab close-others, terminal
  rendering and key routing, delete confirmation, new-folder creation, drag
  tracking, authentication failure → password re-entry → save, a full UI
  connection to the in-process server, and drag-and-drop upload of files and
  nested directory trees, grouped batch progress, and the exit-confirmation
  distinctions between finished transfers and open sessions, multi-selection
  context-menu transfers, selection preservation across refreshes, unsaved
  editor close confirmation, image preview through the worker path, and exit
  persistence of in-flight jobs. Coverage also includes batch conflicts,
  filename filters, folder comparison, checkpoint restore and OpenSSH import.
  Regression tests have caught real bugs:
  discarded rename-dialog input, uploads that did not create remote folders,
  authentication failures that gave no retry prompt, right-click missing the
  filename text, partial files left after failed transfers, and refresh
  clearing the selection.
- `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` clean.
- Release build (`cargo build --release`) succeeds.
- Windows x86_64 MSVC release builds successfully (cross-compiled with
  cargo-xwin); a native Windows CI job builds and uploads the executable.
  Runtime verification on Windows/Wine was blocked by Wine lacking a usable
  OpenGL config, so Windows UI behavior is compile-tested only.
- CI runs the above on Ubuntu, `cargo check --release` on macOS/Windows, and a
  native Windows release build.
- GUI smoke tests under Xwayland with screenshots: sites view, auto-restored SFTP
  tab with local/remote listings, queued transfers completing, Transfer History
  dialog, Settings dialog, image preview, SSH terminal.
