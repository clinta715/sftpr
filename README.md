# sftpr

A Rust rewrite of the `sftpplus` PySide6 SFTP client, built with [Rune](https://github.com/anomalyco/rune).

## What's new in 0.3.1

- **Transfer queue.** Completed files and idle tabs leave the quit warning off.
  Queued jobs resume when their site reconnects. **Cancel all** stops folder
  discovery and queued work, and a file conflict leaves room for unrelated transfers.
- **File browser.** Remote navigation updates the path and listing together.
  Selection follows the filename through sorting and refresh, and local rename
  refuses an existing destination.
- **Text editor.** Save requires a successful load. If a remote save fails,
  the editor keeps the draft open for retry.

## What's new in 0.3.0

- **Rune window.** The interface is one native window: the saved-site list,
  the dual-pane browser, the transfer queue and modal sheets for every decision.
- **Transfer conflicts.** Choose Skip, Replace, or Keep both for a file or for
  the remaining conflicts in its batch.
- **Transfer resume.** Uploads and downloads can resume from confirmed
  checkpoints after reconnecting or restoring the queue.
- **File browsing.** Filter filenames in either pane. Use **Compare** to line
  up the two open folders by name, kind and size and queue the files that differ.
- **OpenSSH.** Import selected host aliases and connect using a local SSH
  agent or through a single jump host.

## Features

- Saved sites (add, edit, delete) with password, key-file and SSH-agent
  authentication; host keys are verified against `~/.ssh/known_hosts`
- A failed login asks for the password again and saves it only once the server accepts it
- Multi-tabbed SFTP browser: a local and a remote pane per tab, and one SSH session per tab
- An SSH shell on the connected site and a local shell with a real PTY, one open at a time
- Upload and download of files and folders; mark rows with Ctrl/Cmd-click, Shift-click or
  Shift+↑/↓ to act on a whole batch
- Transfer queue with per-file progress and speed, a concurrency limit of 1–8, pause,
  cancel, retry and automatic retry of transient failures; two transfers never write one file
- Persistent queue: unfinished transfers return after a restart, wait for their site, and
  resume from confirmed checkpoints once it connects
- Destination conflicts: Skip, Replace, or Keep both, for one file or the whole batch
- Transfer history with CSV and JSON export
- Compare the open local and remote folders by name, kind and size, then download or upload
  the checked rows
- Bookmarks per site, a filename filter in each pane, a hidden-file toggle, and sorting by
  name, size or date
- A follow-symlinks option per site, for listings and transfers
- Text preview panel, and a View/Edit window for local and remote text files; binary or
  oversized files open read-only
- Session restore: the tabs saved by the previous run are offered as a checklist
- Import selected OpenSSH host aliases and connect through a single jump host
- Encrypted saved passwords, separate `0600` key file, no plaintext credentials in the queue file
- First-run import of the Python client's sites, passwords and bookmarks

## Build and run

```bash
cargo run --release
```

Rune pins its own patched `winit`, `wgpu-hal`, `naga`, `parley_engine` and `accesskit`
crates in `[patch.crates-io]`, so a plain `cargo build` resolves those too.

On Linux, building requires the xkbcommon development library (`libxkbcommon-dev`
on Debian/Ubuntu). Running the window requires a Wayland or X11 client library,
`xkbcommon`, and a Vulkan loader in front of a working GPU driver
(`libwayland-client0 libxkbcommon0 libx11-6 libvulkan1` on Debian/Ubuntu). There is no
Qt or Python dependency.

## Using the window

The window opens on **Saved sites**: double-press a site (or press Enter) to connect,
while **New site**, **Edit**, **Delete** and **Import OpenSSH** manage the list. A connected
tab shows the local and remote folders in two panes. Double-press a folder to enter it,
and a folder or a file to upload or download it; folders are walked and queued file by
file. Cmd/Ctrl-press marks rows for a batch and Shift-press marks a range, so Upload,
Download and Delete act on the marked rows when there are any and on the selection
otherwise; the pane shows the count. **New folder**, **Rename**, **Edit** and **Delete**
work on either pane. Local **Rename** requires an unused destination name.
If a remote folder fails to load, the browser keeps the previous folder open.

The panel under the panes shows per-file progress and offers **Pause**/**Resume**,
**Cancel**, **Cancel all** and **Clear finished**. **Cancel all** also stops in-progress
folder discovery. If a destination exists, choose **Replace**, **Keep both**, or
**Skip** for the file or the rest of the batch. Unrelated transfers can continue
while you decide.

Unfinished jobs are saved as the queue changes. They can resume from confirmed
checkpoints when their site reconnects, including after an application restart.
Saved jobs waiting for a site have a **Remove** action.

With quit confirmation enabled, the warning appears while transfers are
unfinished or a folder scan is still finding files. Completed rows and idle
connection tabs allow immediate exit. If you quit during a scan, queue that
folder again to pick up files that had not been added to the queue.

The header toggles hidden files, cycles the sort order (name, size, date; ascending or
descending) and switches the text preview under the panes. **Compare** lines up the two
open folders — what is only here, only on the server, and what differs in kind or size —
with a checkbox per row and **Download selected** / **Upload selected** to move the
checked files. **Bookmarks** jumps to the folders saved for the site.

**Shell** opens an SSH shell on the connected site and **Local shell** one on this
machine, in the local pane's folder. The window shows what the shell prints and types
into it (Enter, Backspace, Tab, Escape, arrows, Home/End, Insert/Delete, PageUp/PageDown,
F1–F4 and Ctrl/Cmd+letter); **Back to files** returns to the panes without closing the
shell.

An unknown or changed host key is shown with its fingerprint and must be trusted before
the session opens. A refused login asks for the password again and saves it only after
the server accepts it. A shell's own connection raises the same two prompts, and refusing
one closes only the shell.

| Key | Action |
|-----|--------|
| Tab | Switch the active pane (Local / Remote) |
| ↑ / ↓ | Move the selection; with Shift, extend the marked range |
| Ctrl/Cmd + click, Shift + click, Ctrl/Cmd + A | Mark one row, a range, or every visible row |
| Enter | Open a folder, transfer a file, or connect the selected site |
| Backspace | Go up one folder |
| F2 / F7 / Delete | Rename, new folder, delete (after confirmation) |
| Ctrl/Cmd + P | Toggle the preview panel |
| Ctrl/Cmd + W | Close the active tab |
| F1 | Show the keyboard shortcuts |
| Escape | Close the sheet, leave a text field, or disconnect |

**Settings** holds the concurrency limit, **Overwrite existing files without asking**,
**Show hidden files by default** and **Auto-clear completed uploads**.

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

Choose **Import OpenSSH** on Saved sites, then select aliases from
`~/.ssh/config`. Import reads static `Host` rules with `HostName`, `User`, `Port`,
the first `IdentityFile`, and an optional single `ProxyJump`. The importer
requires a standalone config and rejects `Include` and `Match` directives.
It skips aliases that require `ProxyCommand` or a jump chain.

Turn on **SSH agent** in the site editor to use `SSH_AUTH_SOCK`
on Unix, or a configured named pipe, the OpenSSH agent service, or Pageant
on Windows. The agent is used for local signing. A jump host authenticates
with its imported key or the local agent, and both hosts are verified
against `known_hosts`. The jump host carries SFTP sessions; **Shell** connects
to the target directly.

## Security behaviour

- Host keys are checked against `~/.ssh/known_hosts`. Unknown keys prompt with
  the SHA-256 fingerprint and are saved only when accepted. A changed key shows
  a warning and must be explicitly accepted (which replaces the old entry).
- Passwords are stored encrypted; the key is a separate file with `0600` mode.
- When a transfer finds an existing destination, choose **Skip**, **Replace**,
  or **Keep both**. You can apply that choice to the remaining conflicts in the
  same batch. Other queued files can continue while you decide.
  The **Overwrite existing files without asking** setting bypasses conflict prompts
  for regular files, for Compare transfers as well.
  Files are written to a temporary sibling and published after the transfer
  completes. Remote replacement requires a server that can rename over an
  existing file. A new local download requires hard-link support to publish
  without overwriting another file.
- Resume checks the source size and modification time against the saved
  checkpoint and validates the partial file's length. The transfer starts
  over if those checks fail. Checkpoints are saved after each 4 MiB of
  confirmed data and at the end of the file.
- Deletes always ask for confirmation. The editor refuses to save files that
  could not be loaded, were cut off by the 512 KiB load limit, or were detected
  as binary. A failed remote save leaves the draft open for retry.
- The persisted queue stores paths and transfer metadata. Saved credentials live in the site configuration.

## How it is put together

| File | Purpose |
|------|---------|
| `src/main.rs` | entry point: the panic hook, then the Rune window |
| `src/ui/rune_window/mod.rs` | window state: tabs, listings, transfer queue and event handling |
| `src/ui/rune_window/views.rs` | header, tab bar, panes, shell, preview and queue panel |
| `src/ui/rune_window/sheets.rs` | modal sheets: host key, sign-in, conflicts, site editor, settings, history, editor |
| `src/ui/rune_window/tests.rs` | headless UI tests |
| `src/remote.rs` | SSH/SFTP connections, host-key checks, and file operations |
| `src/remote/transfer.rs` | transfer execution, checkpoints, and destination publication |
| `src/terminal.rs` | SSH shell and local PTY terminals, ANSI stripping, query replies |
| `src/local.rs` | local folder listing and limited reads |
| `src/config.rs` | site/preference persistence, Fernet, Python import |
| `src/openssh.rs` | OpenSSH alias import and jump-host resolution |
| `src/events.rs` | background-to-UI event type |
| `src/session.rs` | transfer queue and session persistence |
| `src/history.rs` | transfer history and export |
| `src/logging.rs` | file log |

SSH/SFTP work runs on a Tokio runtime and reports to the UI over a channel, so
the UI never blocks on network I/O. Each connection tab owns one SFTP session;
transfers share it, with a bounded concurrency setting.

`sftpr --scene demo` opens the window with sample listings and connects to
nothing, which is handy for layout work.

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
- SSH terminal and local PTY terminal round trips (the local one runs your `$SHELL`)
- Python `connections.json`/Fernet import (sites, passwords, types, bookmarks)
- transfer history JSON/CSV export
- transfer queue and session persistence, checkpoint resume after reconnect
  and restart, and safe restart after source changes
- OpenSSH alias import, local agent authentication on both ends of a jump
  connection, and host-key prompts that pause the connect timeout
- path helpers, sorting, recursive upload discovery, ANSI stripping

UI tests drive the window's state directly and lay out its views with Rune's
headless runtime, so they need no window or display. They cover the site form,
OpenSSH import, settings and history export, bookmarks and the shortcut sheet,
host-key and sign-in prompts (queued when several arrive at once), conflicts
and batch conflicts, the filename filter, folder comparison, session restore
and the editor. End-to-end tests run against the in-process server: a
download, an upload and remote folder and file operations; failures that leave
no partial file behind; and a checkpointed download that a new run resumes.

CI (`.github/workflows/ci.yml`) runs fmt, clippy with `-D warnings`, the full
test suite, and a release build on Ubuntu, plus `cargo check --release` on
macOS and Windows. CI also builds and uploads the Windows release executable.

## Known differences from the Python client

See `PARITY.md`. The main ones: one persistent SSH session per tab instead of
per-operation connections, no native save dialog on double-click (files transfer
to the opposite pane), every site opens as the SFTP browser with the shell one
button away, and no directory tree, drag and drop, context menus or image
preview.
