# sftpr

A Rust rewrite of the `sftpplus` PySide6 SFTP client, built with egui.

## What's new in 0.3.0

- **Transfer conflicts.** Choose Skip, Replace, or Keep both for a file or for
  the remaining conflicts in its batch.
- **Transfer resume.** Uploads and downloads can resume from confirmed
  checkpoints after reconnecting or restoring the queue.
- **File browsing.** Press Ctrl+F to filter filenames in the active pane and
  Esc to clear it. Use **Compare folders** to compare the two open folders
  by name, size, and modification time and queue selected files.
- **OpenSSH.** Import selected host aliases and connect using a local SSH
  agent or through a single jump host.

## Features

- Multi-tabbed SFTP browser with local/remote dual panes and a collapsible local pane
- SFTP Browser and SSH Terminal connection types per saved site
- SSH terminal tabs and a local terminal (real PTY, cross-platform)
- Password, key-file and keyboard-interactive authentication; host-key verification against `~/.ssh/known_hosts`
- Failed logins prompt for the password again and save it only after a successful connection
- Upload/download of files and folders with per-file and overall progress, speed, ETA
- Transfer queue grouped by batch with aggregate progress and done/active/queued/failed counts;
  concurrency limit, pause queue, stop all, cancel, retry, priority, auto-retry
- Persistent queue and open-session restore between runs
- Interrupted uploads and downloads resume from confirmed checkpoints after reconnecting or reopening the app
- Transfer history with JSON/CSV/TXT export
- Bookmarks per site, directory tree view (above or below the list)
- File preview panel (text and images) and View/Edit window with safe read-only handling of large/binary files
- Context menus (file table, tree, tabs, transfers), customizable toolbar order/visibility
- Drag and drop between local and remote panes
- Compare the open local and remote folders by filename, size and modification time, then queue selected files
- Per-pane filename filter (Ctrl+F, Esc to clear), keyboard shortcuts, path copy, hidden-file toggle, column sorting
- Encrypted saved passwords, separate `0600` key file, no plaintext credentials in the queue file
- First-run import of the Python client's sites, passwords and bookmarks
- Import selected OpenSSH host aliases, authenticate with a local SSH agent, and connect through a single jump host

## Build and run

```bash
cargo run --release
```

Linux needs the usual winit/wgpu system libraries (X11 or Wayland). There is no
Qt or Python dependency.

## Windows build

Download the `sftpr-windows-x86_64` artifact from a successful GitHub Actions
run or build the executable locally. Configuration lives in
`%APPDATA%/sftpr`, and the local terminal uses ConPTY.

Cross-compile from Linux with the MSVC target:

```bash
rustup target add x86_64-pc-windows-msvc
cargo install cargo-xwin          # needs clang-cl, lld, llvm-rc on PATH
cargo xwin build --release --target x86_64-pc-windows-msvc
# target/x86_64-pc-windows-msvc/release/sftpr.exe
```

Local packages can be assembled under `dist/` with
`README-windows.txt` and SHA-256 checksums.

## Configuration

Everything lives in the platform config directory:

| Platform | Path |
|----------|------|
| Linux | `$XDG_CONFIG_HOME/sftpr` or `~/.config/sftpr` |
| macOS | `~/Library/Application Support/sftpr` |
| Windows | `%APPDATA%/sftpr` |

- `config.json` — sites (passwords Fernet-encrypted), bookmarks, preferences.
- `fernet.key` — encryption key, mode `0600`.
- `queue.json` — unfinished queued transfers.
- `resume/` — checkpoint metadata for partial transfers. The partial files sit next to their destinations.
- `sessions.json` — open tabs for session restore.
- `history.json` — completed transfer log (max 1000).
- `logs/sftpr.log` — connect/transfer/terminal errors.

On first run, sites are imported from the Python client's
`~/.sftp_client/connections.json` and `~/.sftp_client_key` (or
`%APPDATA%/sftp_client/` on Windows), including decrypted passwords and
bookmarks. The Python files are never modified.

## OpenSSH integration

Choose **Import OpenSSH** in Saved sites, then select aliases from
`~/.ssh/config`. Imported sites can open as either an SFTP browser or an SSH
terminal. Import reads static `Host` rules with `HostName`, `User`, `Port`,
the first `IdentityFile`, and an optional single `ProxyJump`. The importer
requires a standalone config and rejects `Include` and `Match` directives.
It skips aliases that require `ProxyCommand` or a jump chain.

Enable **Use local SSH agent** in the site editor to use `SSH_AUTH_SOCK`
on Unix, or a configured named pipe, the OpenSSH agent service, or Pageant
on Windows. The agent is used for local signing. A jump host authenticates
with its imported key or the local agent, and both hosts are verified
against `known_hosts`.

## Security behaviour

- Host keys are checked against `~/.ssh/known_hosts`. Unknown keys prompt with
  the SHA-256 fingerprint and are saved only when accepted. A changed key shows
  a warning and must be explicitly accepted (which replaces the old entry).
- Passwords are stored encrypted; the key is a separate file with `0600` mode.
- When a transfer finds an existing destination, choose **Skip**, **Replace**,
  or **Keep both**. You can apply that choice to the remaining conflicts in the
  same batch. Other queued files can continue while you decide.
  The global **Overwrite existing files** setting bypasses conflict prompts
  for regular files. **Compare folders** always prompts before replacement.
  Files are written to a temporary sibling and published after the transfer
  completes. Remote replacement requires a server that can rename over an
  existing file. A new local download requires hard-link support to publish
  without overwriting another file.
- Resume checks the source size and modification time against the saved
  checkpoint and validates the partial file's length. The transfer starts
  over if those checks fail. Checkpoints are saved after each 4 MiB of
  confirmed data and at the end of the file.
- Deletes always ask for confirmation. The editor refuses to save files that
  were truncated by the 2 MiB load limit or detected as binary.
- The persisted queue stores paths and transfer metadata. Saved credentials live in the site configuration.

## How it is put together

| File | Purpose |
|------|---------|
| `src/main.rs` | eframe entry point |
| `src/app.rs` | application state, tabs, and event dispatch |
| `src/app/panes.rs` | file browser controls and navigation |
| `src/app/dialogs.rs` | dialog dispatch and settings |
| `src/app/ui_tests.rs` | headless UI tests |
| `src/app/transfers.rs` | transfer queue, scheduling, and controls |
| `src/remote.rs` | SSH/SFTP connections, host-key checks, and file operations |
| `src/remote/transfer.rs` | transfer execution, checkpoints, and destination publication |
| `src/terminal.rs` | SSH shell and local PTY terminals, ANSI stripping, query replies |
| `src/config.rs` | site/preference persistence, Fernet, Python import |
| `src/openssh.rs` | OpenSSH alias import and jump-host resolution |
| `src/events.rs` | background-to-UI event type |
| `src/session.rs` | transfer queue and session persistence |
| `src/history.rs` | transfer history and export |
| `src/logging.rs` | file log |

SSH/SFTP work runs on a Tokio runtime and reports to the UI over a channel, so
the UI never blocks on network I/O. Each connection tab owns one SFTP session;
transfers share it, with a bounded concurrency setting.

## Tests

```bash
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Integration tests start an in-process SSH/SFTP server (`src/test_support.rs`)
with its own temporary host key and known_hosts entry, so they need no
external `sshd` or changes to your `~/.ssh`. The servers listen on loopback.
Tests that mutate
`HOME`/`XDG_CONFIG_HOME` are serialized. Coverage:

- SFTP round trip: connect, host-key handling, mkdir, upload, list, download,
  overwrite refusal, rename, recursive delete
- SSH terminal and local PTY terminal round trips
- Python `connections.json`/Fernet import (sites, passwords, types, bookmarks)
- transfer history JSON/CSV/TXT export
- transfer queue and session persistence, checkpoint resume after reconnect
  and restart, and safe restart after source changes
- OpenSSH alias import, local agent authentication, and SFTP and terminal
  sessions through a jump host with separate host-key verification
- path helpers, sorting, recursive upload discovery, ANSI stripping

Headless UI tests use `egui_kittest` + AccessKit and drive the real `App`
without a window. They cover the site form, settings and toolbar customization,
F1 help, keyboard shortcuts, local/remote pane rendering and sorting, preview
and View/Edit, history dialog and export, context menus (delete, copy path,
hidden items), tab context menu, terminal rendering and key routing,
drag-and-drop, auth-failure password re-entry and save, a full UI connect
against the in-process SSH/SFTP server, and drag-and-drop upload of files and
nested directory trees (including empty folders). They also cover batch
conflict choices, the filename filter, folder comparison and OpenSSH import.

CI (`.github/workflows/ci.yml`) runs fmt, clippy with `-D warnings`, the full
test suite, and a release build on Ubuntu, plus `cargo check --release` on
macOS and Windows.

## Known differences from the Python client

See `PARITY.md`. The main ones: one persistent SSH session per tab instead of
per-operation connections, no native save dialog on double-click (files transfer
to the opposite pane), binary/SVG previews are limited, and toolbar reordering
uses Up/Down buttons rather than drag.
