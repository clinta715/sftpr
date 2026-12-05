# Parity with `sftpplus`

Feature-by-feature status against the Python `sftpplus` client.

## Implemented

| Python feature | sftpr |
|---|---|
| Multi-tabbed SFTP client | Tab bar of SFTP tabs; each tab has its own session, so several sites stay connected simultaneously. One shell (SSH or local) can be open at a time and has its own tab |
| Site manager (add/edit/copy/delete) | Saved sites with add, edit and delete; encrypted passwords, key-file and SSH-agent auth. There is no duplicate action |
| Connection type per site | Every site opens as the SFTP browser, and **Shell** opens an SSH shell on the connected site. The imported `connection_type` is kept in the config but does not choose how a site opens |
| SSH terminal | `src/terminal.rs`, russh PTY, stateful ANSI/UTF-8 decoding (split sequences and code points survive chunk boundaries), terminal query replies. The window shows plain text with escapes stripped |
| Local terminal | `portable-pty` shell with a real PTY, opened in the local pane's folder |
| Dual-pane local/remote browser | Yes, a fixed 50/50 split with an optional text preview panel underneath |
| Upload/download files and folders | Yes, per-file jobs, directory recursion. Double-press transfers; Ctrl/Cmd-click, Shift-click or Shift+↑/↓ marks rows, so Upload, Download and Delete act on the whole marked set as one batch |
| Progress, speed, ETA | Per-file progress and speed, with a concurrency limit of 1–8. No ETA |
| Queue pause/stop/cancel/retry | Pause, cancel, cancel all (including folder discovery), manual retry and up to two automatic retries for transient failures |
| Persistent transfer queue | `queue.json`, written whenever the queue changes and restored with site connections. Unfinished jobs are saved with their checkpoint IDs and can resume after reconnecting |
| Quit confirmation | Warns about unfinished transfers and folder discovery. Completed rows and idle tabs allow immediate exit |
| Transfer history + export | `history.json`, CSV/JSON export; cancelled transfers are recorded as `cancelled` rather than `failed` |
| Persistent preferences | `config.json` |
| File preview | Text preview panel for local and remote files (first 64 KiB). Text only |
| View/Edit text file | Editor sheet for local and remote files; read-only for binary or truncated files (512 KiB limit); closing with unsaved edits asks before discarding; a failed remote save keeps the draft open |
| Bookmarks per host | Add local/remote, jump, remove, imported from Python |
| Keyboard shortcuts + F1 help | Yes; while the shell is in front it takes every keystroke |
| Keyboard-interactive (PAM) logins | Password fallback |
| Session restore | `sessions.json`; at start the tabs saved by the previous run are offered as a checklist |
| Show hidden files, sorting | Header toggle and a saved default; sort by name, size or date, ascending or descending |
| Host-key verification | known_hosts + fingerprint prompt; changed-key warning. Time spent on the prompt does not count against the 45 s connect timeout |
| Encrypted credential storage | Fernet key in separate `0600` file |
| Python config import | Sites, passwords, bookmarks; one-time |
| Follow symlinks | Per-site preference for listings and transfers; canonical-path guards stop symlink cycles |
| Logging | `logs/sftpr.log` |

## Not in the Rune window

Features of the Python client (and of the earlier egui interface) that the Rune
window does not have yet:

- Directory tree beside the listing
- Drag and drop between the panes
- Context menus (file table, tree, tabs, transfers)
- A customizable toolbar
- A collapsible local pane, and a resizable split
- Image preview
- Tab rename and "close others"
- An exit confirmation, and the ask/always/never restore mode (the checklist is
  always offered; the saved preference is not applied)
- ETA, queue priority, and clearing finished download batches on a timer
- A queue grouped by batch with aggregate progress (the panel counts active,
  queued and waiting transfers and lists the last five rows)
- A path-copy button; each pane has an editable path field instead
- A `Ctrl+F` shortcut to the filter (each pane's filter is a text field)
- A TXT export button for the history (CSV and JSON are offered)

## Deliberate differences

| Python behaviour | sftpr behaviour | Reason |
|---|---|---|
| New SSH connection per operation ("ephemeral") | One persistent SFTP session per tab, shared by transfers | Standard client model; avoids repeated auth latency. The session is dropped with the tab. |
| Double-click asks for a save location | Double-click transfers to the opposite pane | The dual pane already defines the destination. |
| Terminal output keeps scrollback via QPlainTextEdit | Plain-text scrollback, ANSI stripped | Matches the Python terminal's plain-text model; no color rendering. |
| Transfer pause is per queue | Queue-wide pause | Active streams continue; queued jobs hold. |
| Native file/folder pickers for key/preview/save | Text path fields / pane navigation | No extra GUI toolkit dependency. |
| Image preview | Text preview only | No image decoding in the window. |
| Transfer resume from partial file | Resumes uploads and downloads from confirmed checkpoints after reconnecting or restoring the queue | A temporary sibling holds incomplete data. Changed sources and invalid partial lengths cause a safe restart. |
| One generic "Upload/Download" action in both panes | "Upload" in the local pane, "Download" in the remote pane, on files and folders | The direction is implied by the pane; no dispatch guessing. |
| Context action uses the current table selection | Marked rows (Ctrl/Cmd-click, Shift-click) are acted on as one batch; otherwise the selected row | The same batch behaviour without a context menu. |
| Ephemeral per-operation connections for security | Persistent authenticated session | Trade-off: fewer auth handshakes, same encrypted channel. |

## Robustness beyond the Python client

| Area | sftpr |
|---|---|
| Transfer conflicts | Skip, Replace, or Keep both for individual files or the remaining conflicts in a batch. |
| File browsing | Filter filenames per pane and compare the two open folders by name, kind and size. |
| OpenSSH integration | Import static host aliases and use a local agent and single jump host for SFTP sessions. |
| Failed/cancelled transfers | Cancellation and permanent errors clean up staged files when the destination is reachable. Connection failures retain checkpoints for retry. |
| Download paths | Remote-provided entry names must be a single normal path component; `..`, separators and absolute names are skipped |
| Symlink cycles | Local and remote directory walks use canonical-path visited sets plus a depth cap |
| Config files | `config.json`, `queue.json`, `history.json`, `sessions.json`, `fernet.key` and known_hosts rewrites are atomic; created `0600` on Unix |
| Corrupt config | Invalid JSON is preserved as `config.json.corrupt` instead of being overwritten with defaults |
| Encryption key | Only a missing key is generated; an unreadable or invalid key is reported, never replaced |
| Selection refresh | Marks are kept by name across relists, and rows that disappeared are dropped |

## Verification performed

- `cargo test --all-targets` covers the backend, the in-process SSH and agent
  integration, and the Rune window's state and layout. `cargo clippy --all-targets
  -- -D warnings` and `cargo fmt --check` are clean.
- Integration tests start an in-process SSH/SFTP server with temporary keys and
  known_hosts, so no external sshd or `~/.ssh` mutation is needed:
  - `sftp_roundtrip`: connect, host-key handling, upload, list, download,
    overwrite refusal, rename, recursive delete.
  - `ssh_terminal_roundtrip`: PTY/shell channel input-output round trip.
  - `local_terminal_roundtrip`: local PTY shell. It runs the user's `$SHELL`,
    so a shell startup that waits for input (a first-run prompt, for example)
    makes it time out.
  - `agent_authenticates_both_ends_of_a_jump_connection`: the agent signs for
    the jump host and the target.
  - `imports_python_config`: real Fernet key + Python-format connections file,
    including type/commands/bookmarks.
  - `export_roundtrip`: history JSON/CSV export.
  - `queue_and_session_roundtrip`: queue/session persistence.
  - `failed_transfers_remove_partial_destinations`: injected mid-transfer read
    and write failures remove the partial upload/download. It fails when the
    engine's cleanup is disabled.
  - `restores_a_checkpointed_download_on_app_restart`: a download saved with
    its checkpoint by one run finishes from the confirmed prefix in the next.
  - `queued_jobs_reconnect_and_completed_rows_do_not_block_quit`: a queued
    job finishes after its site reconnects, then permits exit.
  - `cancel_all_stops_discovery_and_never_dispatches_queued_rows`: cancellation
    ignores a late scan result and leaves no eligible jobs to start.
  - `upload_walk_stops_at_symlink_cycle`: a local symlink loop terminates.
  - `prompt_pauses_connect_timeout` / `timeout_fires_without_prompt`: the
    connect deadline is suspended only while a host-key prompt is open.
- UI tests drive the window's `State` and lay out its views with Rune's headless
  runtime, with no window: site creation, editing and deletion; OpenSSH import;
  settings and history export; bookmarks and the F1 sheet; host-key prompts
  queued without dropping replies and refused only for the connection that
  asked; a password retry saved only for a matching connection; batch conflicts
  and conflict cancel; the filename filter; folder comparison; session restore;
  the editor; the scheduler keeping one writer per file; transient auto-retry;
  and an end-to-end connect, list, download, upload and remote folder and file
  operations against the in-process server.
- Release build (`cargo build --release`) succeeds. On Linux the binary links
  only the C runtime and starts on Wayland through the Vulkan loader
  (`--scene demo` opens sample listings and connects to nothing).
- Windows and macOS: the Rune window has not been built or run on either from
  this tree. CI runs `cargo check --release` on both and a Windows release
  build; those are the first check.
- CI runs the above on Ubuntu with `libfontconfig1` installed, which the UI
  tests load to lay out text.
