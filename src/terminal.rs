//! SSH and local terminal sessions.
//!
//! Output is decoded as text with ANSI escape sequences removed, matching the
//! Python client's terminal (it is a plain text view, not a full VT emulator).

use crate::config::Site;
use crate::events::Event;
use crate::remote::open_session;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle as RtHandle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub enum TermCmd {
    Data(Vec<u8>),
    Close,
}

pub enum TermInput {
    Ssh(UnboundedSender<TermCmd>),
    Local(Arc<Mutex<Box<dyn Write + Send>>>),
}

impl TermInput {
    pub fn send(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match self {
            TermInput::Ssh(tx) => {
                let _ = tx.send(TermCmd::Data(data.to_vec()));
            }
            TermInput::Local(writer) => {
                if let Ok(mut w) = writer.lock() {
                    let _ = w.write_all(data);
                    let _ = w.flush();
                }
            }
        }
    }

    pub fn close(&self) {
        if let TermInput::Ssh(tx) = self {
            let _ = tx.send(TermCmd::Close);
        }
    }
}

pub struct LocalTerm {
    _master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

impl Drop for LocalTerm {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

pub fn spawn_ssh_terminal(rt: &RtHandle, tx: Sender<Event>, term: u64, site: Site) {
    let tx = tx.clone();
    rt.spawn(async move {
        match ssh_terminal(&tx, term, &site).await {
            Ok(()) => {}
            Err(e) => {
                if e.downcast_ref::<crate::remote::AuthFailure>().is_some() {
                    let _ = tx.send(Event::AuthRequired {
                        conn: term,
                        host: site.host.clone(),
                        user: site.user.clone(),
                    });
                } else {
                    let _ = tx.send(Event::TerminalError {
                        term,
                        err: format!("{e:#}"),
                    });
                }
            }
        }
    });
}

async fn ssh_terminal(tx: &Sender<Event>, term: u64, site: &Site) -> anyhow::Result<()> {
    let session = open_session(tx, term, site, Arc::new(AtomicBool::new(false))).await?;
    let channel = session.channel_open_session().await?;
    channel
        .request_pty(true, "xterm-256color", 120, 36, 0, 0, &[])
        .await?;
    channel.request_shell(true).await?;
    let stream = channel.into_stream();
    let (mut read, mut write) = tokio::io::split(stream);

    let (input_tx, mut input_rx): (UnboundedSender<TermCmd>, UnboundedReceiver<TermCmd>) =
        tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(cmd) = input_rx.recv().await {
            match cmd {
                TermCmd::Data(data) => {
                    if write.write_all(&data).await.is_err() {
                        break;
                    }
                    let _ = write.flush().await;
                }
                TermCmd::Close => break,
            }
        }
        let _ = write.shutdown().await;
    });

    let _ = tx.send(Event::TerminalOpened {
        term,
        input: TermInput::Ssh(input_tx.clone()),
    });

    if !site.ssh_commands.trim().is_empty() {
        let commands: Vec<String> = site
            .ssh_commands
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let input = input_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            for command in commands {
                let _ = input.send(TermCmd::Data(format!("{command}\n").into_bytes()));
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        });
    }

    let mut buf = [0u8; 8192];
    loop {
        match read.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if tx
                    .send(Event::TerminalOutput {
                        term,
                        data: buf[..n].to_vec(),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    drop(session);
    let _ = tx.send(Event::TerminalClosed {
        term,
        reason: "Remote shell closed".into(),
    });
    Ok(())
}

/// A local shell in the home folder; only the PTY round-trip test starts one without a folder.
#[cfg(test)]
pub fn start_local(tx: Sender<Event>, term: u64) -> Result<LocalTerm, String> {
    start_local_in(tx, term, None)
}

pub fn start_local_in(
    tx: Sender<Event>,
    term: u64,
    cwd: Option<&std::path::Path>,
) -> Result<LocalTerm, String> {
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 36,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("PTY: {e}"))?;
    let shell = if cfg!(windows) {
        std::env::var("COMSPEC").unwrap_or_else(|_| "powershell.exe".into())
    } else {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
    };
    let mut cmd = CommandBuilder::new(shell);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.cwd(dir);
    } else if let Some(home) = std::env::var_os("HOME") {
        cmd.cwd(home);
    }
    let child = pty
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("Starting shell: {e}"))?;
    drop(pty.slave);
    let mut reader = pty
        .master
        .try_clone_reader()
        .map_err(|e| format!("PTY reader: {e}"))?;
    let writer = pty
        .master
        .take_writer()
        .map_err(|e| format!("PTY writer: {e}"))?;
    let writer = Arc::new(Mutex::new(writer));

    let _ = tx.send(Event::TerminalOpened {
        term,
        input: TermInput::Local(writer.clone()),
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .send(Event::TerminalOutput {
                            term,
                            data: buf[..n].to_vec(),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(Event::TerminalClosed {
            term,
            reason: "Local shell exited".into(),
        });
    });

    Ok(LocalTerm {
        _master: pty.master,
        child,
    })
}

/// Answers the terminal capability queries shells emit at startup (DA1,
/// kitty keyboard, background colour, XTVERSION, XTWINOPS). Without these,
/// shells such as fish can refuse to start or hide the prompt.
pub fn query_responses(data: &[u8]) -> Vec<Vec<u8>> {
    const QUERIES: &[(&[u8], &[u8])] = &[
        (b"\x1b[>0q", b"\x1bP>|sftpr 1.0\x1b\\"),
        (b"\x1b[>q", b"\x1bP>|sftpr 1.0\x1b\\"),
        (b"\x1b[c", b"\x1b[?62;22c"),
        (b"\x1b[0c", b"\x1b[?62;22c"),
        (b"\x1b[?u", b"\x1b[?0u"),
        (b"\x1b[?2026$p", b"\x1b[?2026;0$y"),
        (b"\x1b[?2004$p", b"\x1b[?2004;0$y"),
        (b"\x1b[6n", b"\x1b[1;1R"),
        (b"\x1b[18t", b"\x1b[8;36;120t"),
        (b"\x1b[14t", b"\x1b[4;720;1440t"),
        (b"\x1b]11;?", b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"),
        (b"\x1b]10;?", b"\x1b]10;rgb:dddd/dddd/dddd\x1b\\"),
        (b"\x1bP+q696e646e\x1b\\", b"\x1bP1+r696e646e=sftpr\x1b\\"),
        (
            b"\x1bP+q71756572792d6f732d6e616d65\x1b\\",
            b"\x1bP1+r71756572792d6f732d6e616d65=Linux\x1b\\",
        ),
    ];
    let mut out = Vec::new();
    for (query, response) in QUERIES {
        if data.windows(query.len()).any(|w| w == *query) {
            out.push(response.to_vec());
        }
    }
    out
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum AnsiMode {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Charset,
}

/// Stateful ANSI stripper + UTF-8 decoder for a stream delivered in chunks.
/// Sequences and code points split across chunk boundaries stay intact.
#[derive(Default)]
pub struct StreamDecoder {
    pending: Vec<u8>,
    mode: AnsiMode,
    pending_cr: bool,
}

impl StreamDecoder {
    pub fn push(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let (text, consumed) = match std::str::from_utf8(&self.pending) {
            Ok(text) => (text.to_string(), self.pending.len()),
            Err(e) => {
                let valid = e.valid_up_to();
                if e.error_len().is_some() {
                    // Invalid bytes: yield replacement chars and keep going.
                    (
                        String::from_utf8_lossy(&self.pending).into_owned(),
                        self.pending.len(),
                    )
                } else {
                    // Incomplete trailing code point: wait for the next chunk.
                    (
                        std::str::from_utf8(&self.pending[..valid])
                            .unwrap_or_default()
                            .to_string(),
                        valid,
                    )
                }
            }
        };
        self.pending.drain(..consumed);
        self.strip(&text)
    }

    fn strip(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match self.mode {
                AnsiMode::Ground => {
                    if self.pending_cr {
                        self.pending_cr = false;
                        if c == '\n' {
                            out.push('\n');
                            continue;
                        }
                        out.push('\n');
                    }
                    match c {
                        '\x1b' => self.mode = AnsiMode::Esc,
                        '\r' => self.pending_cr = true,
                        '\x08' => {}
                        _ => out.push(c),
                    }
                }
                AnsiMode::Esc => {
                    self.mode = match c {
                        '[' => AnsiMode::Csi,
                        ']' => AnsiMode::Osc,
                        '(' | ')' | '#' => AnsiMode::Charset,
                        _ => AnsiMode::Ground,
                    };
                }
                AnsiMode::Csi => {
                    // Parameters, then a final byte in @..~
                    if ('@'..='~').contains(&c) {
                        self.mode = AnsiMode::Ground;
                    }
                }
                AnsiMode::Osc => match c {
                    '\x07' => self.mode = AnsiMode::Ground,
                    '\x1b' => self.mode = AnsiMode::OscEsc,
                    _ => {}
                },
                AnsiMode::OscEsc => {
                    self.mode = if c == '\\' {
                        AnsiMode::Ground
                    } else {
                        AnsiMode::Osc
                    };
                }
                AnsiMode::Charset => self.mode = AnsiMode::Ground,
            }
        }
        out
    }
}

/// Remove ANSI CSI/OSC/character-set sequences from terminal output.
#[cfg(test)]
pub fn strip_ansi(input: &str) -> String {
    StreamDecoder::default().push(input.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Event;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Instant;

    #[test]
    fn stream_decoder_handles_split_sequences() {
        let mut d = StreamDecoder::default();
        assert_eq!(d.push(b"a\x1b[3"), "a");
        assert_eq!(d.push(b"1mred"), "red");

        let mut d = StreamDecoder::default();
        assert_eq!(d.push(b"\x1b]0;ti"), "");
        assert_eq!(d.push(b"tle\x07b"), "b");

        let mut d = StreamDecoder::default();
        let e = "é".as_bytes();
        assert_eq!(d.push(&e[..1]), "");
        assert_eq!(d.push(&e[1..]), "é");

        let mut d = StreamDecoder::default();
        assert_eq!(d.push(b"one\r"), "one");
        assert_eq!(d.push(b"\ntwo"), "\ntwo");
    }

    #[test]
    fn strips_ansi_and_controls() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m plain"), "red plain");
        assert_eq!(strip_ansi("a\x1b]0;title\x07b"), "ab");
        assert_eq!(strip_ansi("one\r\ntwo\rthree"), "one\ntwo\nthree");
        assert_eq!(strip_ansi("\x1b[?25lhidden\x1b[?25h"), "hidden");
    }

    /// Self-contained SSH terminal test against the in-process echo server.
    #[test]
    fn ssh_terminal_roundtrip() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = crate::test_support::start().await;
            let (tx, rx) = std::sync::mpsc::channel();
            spawn_ssh_terminal(
                &tokio::runtime::Handle::current(),
                tx,
                1,
                server.site.clone(),
            );
            let mut output = String::new();
            let mut input = None;
            let mut sent = false;
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(20) {
                match rx.recv_timeout(Duration::from_millis(300)) {
                    Ok(Event::HostKeyPrompt { reply, .. }) => {
                        let _ = reply.send(true);
                    }
                    Ok(Event::TerminalOpened { input: i, .. }) => {
                        input = Some(i);
                        input.as_ref().unwrap().send(b"echo ECHO_MARK\r");
                        sent = true;
                    }
                    Ok(Event::TerminalOutput { data, .. }) => {
                        if let Some(input) = &input {
                            for response in query_responses(&data) {
                                input.send(&response);
                            }
                        }
                        output.push_str(&String::from_utf8_lossy(&data));
                        if sent && output.contains("ECHO_MARK_OK") {
                            break;
                        }
                    }
                    Ok(Event::TerminalError { err, .. }) => panic!("terminal error: {err}"),
                    Ok(Event::TerminalClosed { .. }) => break,
                    Ok(_) => {}
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            assert!(output.contains("ECHO_MARK_OK"), "output: {output}");
            if let Some(input) = input {
                input.send(b"exit\r");
            }
        });
    }

    #[test]
    fn ssh_terminal_auth_failure_requests_password() {
        let _guard = crate::test_support::lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = crate::test_support::start().await;
            let mut site = server.site.clone();
            site.password = "wrong".into();
            let (tx, rx) = std::sync::mpsc::channel();
            spawn_ssh_terminal(&tokio::runtime::Handle::current(), tx, 1, site);
            let start = Instant::now();
            let mut asked = false;
            while start.elapsed() < Duration::from_secs(10) {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(Event::AuthRequired { .. }) => {
                        asked = true;
                        break;
                    }
                    Ok(Event::TerminalError { err, .. }) => panic!("terminal error: {err}"),
                    Ok(_) => {}
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            assert!(asked, "expected AuthRequired for a wrong password");
        });
    }

    #[test]
    fn local_terminal_roundtrip() {
        let _guard = crate::test_support::lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let _local = start_local(tx, 1).expect("pty");
        let mut output = String::new();
        let mut input = None;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(Event::TerminalOpened { input: i, .. }) => {
                    input = Some(i);
                    std::thread::sleep(Duration::from_millis(800));
                    input
                        .as_ref()
                        .unwrap()
                        .send(b"printf 'LOCAL_MARK_%s\n' 3\r");
                }
                Ok(Event::TerminalOutput { data, .. }) => {
                    if let Some(input) = &input {
                        for response in query_responses(&data) {
                            input.send(&response);
                        }
                    }
                    output.push_str(&String::from_utf8_lossy(&data));
                    if output.contains("LOCAL_MARK_3") {
                        break;
                    }
                }
                Ok(Event::TerminalError { err, .. }) => panic!("terminal error: {err}"),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(output.contains("LOCAL_MARK_3"), "output: {output}");
    }
}
