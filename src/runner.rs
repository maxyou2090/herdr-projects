//! Every external command (herdr, git, gh, ssh, scp, rsync, sh) goes through `Runner`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub stdin: Option<String>,
    pub timeout: Duration,
}

impl Cmd {
    pub fn new(program: impl Into<String>, timeout: Duration) -> Self {
        Cmd {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            env_remove: Vec::new(),
            cwd: None,
            stdin: None,
            timeout,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn env_remove(mut self, key: impl Into<String>) -> Self {
        self.env_remove.push(key.into());
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Only tests feed a command's stdin: nothing the binary runs by itself
    /// reads one any more.
    #[cfg(test)]
    pub fn stdin(mut self, text: impl Into<String>) -> Self {
        self.stdin = Some(text.into());
        self
    }

    /// The command as one line; the scripted fake matches on it.
    #[cfg(test)]
    pub fn display(&self) -> String {
        let mut line = self.program.clone();
        for arg in &self.args {
            line.push(' ');
            line.push_str(arg);
        }
        line
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Output {
    /// `None` when the process was killed (timeout or signal).
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    /// stderr when it has text, else stdout, trimmed; for error messages.
    pub fn error_text(&self) -> String {
        if self.timed_out {
            return "timed out".to_string();
        }
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        text.to_string()
    }
}

pub trait Runner {
    /// `Err` means the command could not be spawned at all (for example the
    /// program is missing). A non-zero exit or a timeout is an `Ok(Output)`.
    fn run(&self, cmd: &Cmd) -> Result<Output>;

    /// One JSON line to a herdr socket, one line back. The single exception to
    /// "talk to herdr through its CLI" (client decision during the build):
    /// herdr 0.9.1 has no CLI command for `agent.view.set` / `agent.view.clear`.
    ///
    /// Runs `cmd` on this process's terminal (an agent `open` starts in its own
    /// pane) and waits for it; `cmd.timeout` and `cmd.stdin` are ignored.
    /// While it runs, `poll` is called about twice a second until it returns
    /// true. Returns the exit code, `None` when a signal ended it.
    fn run_foreground(&self, cmd: &Cmd, poll: &mut dyn FnMut() -> bool) -> Result<Option<i32>>;

    /// Writes raw bytes into a live herdr-core terminal over framed `hc connect`
    /// (`hello {framed:true}` -> `terminal.attach` -> `AUTOMATIC_INPUT` -> `CLOSE`),
    /// without submitting Enter.
    fn hc_write_raw(&self, cmd: &Cmd, terminal: &str, bytes: &[u8]) -> Result<Output> {
        let _ = (cmd, terminal, bytes);
        anyhow::bail!("hc_write_raw is not supported by this runner")
    }
}

pub struct RealRunner;

const POLL: Duration = Duration::from_millis(20);
const POLL_FIRST: Duration = Duration::from_millis(1);
/// Grace period after `SIGTERM` on timeout before escalating to `SIGKILL`,
/// giving tools like `git` time to release `.git/index.lock`.
#[cfg(unix)]
const TIMEOUT_TERM_GRACE: Duration = Duration::from_millis(200);
/// Grace period after child exit for stdout/stderr reader threads to reach EOF
/// before killing lingering grandchildren that still hold the pipes open.
const PIPE_JOIN_GRACE: Duration = Duration::from_secs(2);

/// How long to wait before looking for the child's exit again.
///
/// The wait starts at a millisecond and doubles up to [`POLL`], because a flat
/// 20 ms sleep was the price of *every* process this binary starts: `hc get`
/// answers in about five, and a ticker tick runs a few hundred of them, so 20
/// ms each was most of a 25-second round (2026-11-23, t-0091). A long command
/// still settles into the 20 ms wait after five looks, so a live child costs
/// nothing to watch.
fn poll_delay(waited: Duration) -> Duration {
    if waited >= Duration::from_millis(160) {
        POLL
    } else {
        POLL_FIRST.max(waited / 4)
    }
}

impl Runner for RealRunner {
    fn run(&self, cmd: &Cmd) -> Result<Output> {
        let mut command = Command::new(&cmd.program);
        command.args(&cmd.args);
        for key in &cmd.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &cmd.env {
            command.env(key, value);
        }
        if let Some(cwd) = &cmd.cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            // Always place the child in its own process group so a timeout
            // kill reaches grandchildren that inherited stdout/stderr pipes
            // and would otherwise hang `join()` indefinitely.
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let mut child = command
            .spawn()
            .with_context(|| format!("could not run `{}`", cmd.program))?;
        let pgid = child.id() as i32;

        // Readers and the writer run on their own threads so a full pipe in
        // either direction cannot deadlock against the deadline loop below.
        let stdin_done = child.stdin.take().zip(cmd.stdin.clone()).map(|(mut pipe, text)| {
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = pipe.write_all(text.as_bytes());
                drop(pipe);
                let _ = tx.send(());
            });
            (rx, handle)
        });
        let stdout_thread = child.stdout.take().map(read_all);
        let stderr_thread = child.stderr.take().map(read_all);

        let deadline = Instant::now() + cmd.timeout;
        let started = Instant::now();
        let mut timed_out = false;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break kill_timeout(&mut child);
            }
            std::thread::sleep(poll_delay(started.elapsed()));
        };

        if let Some((rx, handle)) = stdin_done {
            if rx.recv_timeout(PIPE_JOIN_GRACE).is_ok() {
                let _ = handle.join();
            } else {
                kill_group(pgid, SIGKILL);
                if rx.recv_timeout(Duration::from_secs(1)).is_ok() {
                    let _ = handle.join();
                }
            }
        }
        let stdout = stdout_thread
            .map(|reader| join_text_bounded(reader, PIPE_JOIN_GRACE, pgid))
            .unwrap_or_default();
        let stderr = stderr_thread
            .map(|reader| join_text_bounded(reader, PIPE_JOIN_GRACE, pgid))
            .unwrap_or_default();

        Ok(Output {
            code: if timed_out {
                None
            } else {
                status.and_then(|s| s.code())
            },
            stdout,
            stderr,
            timed_out,
        })
    }


    fn run_foreground(&self, cmd: &Cmd, poll: &mut dyn FnMut() -> bool) -> Result<Option<i32>> {
        let mut command = Command::new(&cmd.program);
        command.args(&cmd.args);
        for key in &cmd.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &cmd.env {
            command.env(key, value);
        }
        if let Some(cwd) = &cmd.cwd {
            // This process leads the pane's foreground group, and Herdr reports
            // the leader's directory as the pane's `foreground_cwd`: it moves too.
            std::env::set_current_dir(cwd).with_context(|| format!("could not enter {}", cwd.display()))?;
            command.current_dir(cwd);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("could not run `{}`", cmd.program))?;
        // Ctrl-C and Ctrl-\ reach the whole foreground group: they are the
        // agent's to handle, and this process must outlive it so the shell
        // does not take the terminal back from a running agent.
        let _ignored = IgnoreInterrupts::new();
        let mut polling = true;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if polling {
                polling = !poll();
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        Ok(status.code())
    }

    fn hc_write_raw(&self, cmd: &Cmd, terminal: &str, bytes: &[u8]) -> Result<Output> {
        if bytes.is_empty() {
            return Ok(Output { code: Some(0), ..Output::default() });
        }
        let mut command = Command::new(&cmd.program);
        command.args(&cmd.args);
        for key in &cmd.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &cmd.env {
            command.env(key, value);
        }
        if let Some(cwd) = &cmd.cwd {
            command.current_dir(cwd);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let mut child = command
            .spawn()
            .with_context(|| format!("could not run `{}`", cmd.program))?;
        let pgid = child.id() as i32;

        let stdin = child.stdin.take().context("hc connect stdin unavailable")?;
        let stdout = child.stdout.take().context("hc connect stdout unavailable")?;
        let stderr_thread = child.stderr.take().map(read_all);

        let term_owned = terminal.to_string();
        let payload = bytes.to_vec();
        let (tx, rx) = std::sync::mpsc::channel();
        let io_handle = std::thread::spawn(move || {
            let result = framed_write_session(stdin, stdout, &term_owned, &payload);
            let _ = tx.send(result);
        });

        let deadline = Instant::now() + cmd.timeout;
        match rx.recv_timeout(cmd.timeout) {
            Ok(Ok(())) => {
                let _ = io_handle.join();
                let started = Instant::now();
                let mut timed_out = false;
                let status = loop {
                    if let Some(status) = child.try_wait()? {
                        break Some(status);
                    }
                    if Instant::now() >= deadline {
                        timed_out = true;
                        break kill_timeout(&mut child);
                    }
                    std::thread::sleep(poll_delay(started.elapsed()));
                };
                let stderr = stderr_thread
                    .map(|reader| join_text_bounded(reader, PIPE_JOIN_GRACE, pgid))
                    .unwrap_or_default();
                Ok(Output {
                    code: if timed_out { None } else { status.and_then(|s| s.code()).or(Some(0)) },
                    stdout: String::new(),
                    stderr,
                    timed_out,
                })
            }
            Ok(Err(err_text)) => {
                let _ = kill_timeout(&mut child);
                let _ = io_handle.join();
                let stderr = stderr_thread
                    .map(|reader| join_text_bounded(reader, PIPE_JOIN_GRACE, pgid))
                    .unwrap_or_default();
                let combined = if err_text.is_empty() { stderr } else { err_text };
                Ok(Output {
                    code: Some(1),
                    stdout: String::new(),
                    stderr: combined,
                    timed_out: false,
                })
            }
            Err(_) => {
                let _ = kill_timeout(&mut child);
                let _ = stderr_thread.map(|reader| join_text_bounded(reader, PIPE_JOIN_GRACE, pgid));
                Ok(Output {
                    code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    timed_out: true,
                })
            }
        }
    }
}

fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_frame(r: &mut impl Read) -> std::io::Result<Option<(u32, u8, Vec<u8>)>> {
    let mut header = [0u8; 9];
    match r.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let channel = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let kind = header[4];
    let len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
    if len > (16 << 20) {
        return Err(std::io::Error::other(format!("framed reply too large: {len} bytes")));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((channel, kind, payload)))
}

fn framed_write_session(
    mut stdin: std::process::ChildStdin,
    stdout: std::process::ChildStdout,
    terminal: &str,
    bytes: &[u8],
) -> std::result::Result<(), String> {
    use std::io::BufRead as _;
    const FRAME_DATA: u8 = 0;
    const FRAME_CLOSE: u8 = 2;
    const FRAME_AUTOMATIC_INPUT: u8 = 6;

    // 1. Switch hc connect into framed mode with `hello`.
    let hello = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":true}}\n";
    stdin.write_all(hello.as_bytes()).map_err(|e| format!("hello write failed: {e}"))?;
    stdin.flush().map_err(|e| format!("hello flush failed: {e}"))?;

    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(|e| format!("hello reply read failed: {e}"))?;
    if n == 0 {
        return Err("hc connect closed before hello reply".into());
    }
    let hello_reply: serde_json::Value =
        serde_json::from_str(line.trim()).map_err(|e| format!("hello reply did not parse: {e}"))?;
    if hello_reply.get("error").is_some() {
        return Err(hello_reply.to_string());
    }

    // 2. Attach without resizing (cols=0, rows=0, resumed=true) to obtain a data channel.
    let attach = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "terminal.attach",
        "params": {
            "terminal": terminal,
            "cols": 0,
            "rows": 0,
            "resumed": true,
        }
    })
    .to_string();
    let attach_frame = encode_frame(0, FRAME_DATA, attach.as_bytes());
    stdin.write_all(&attach_frame).map_err(|e| format!("attach write failed: {e}"))?;
    stdin.flush().map_err(|e| format!("attach flush failed: {e}"))?;

    let channel = loop {
        let Some((ch, kind, payload)) =
            read_frame(&mut reader).map_err(|e| format!("attach reply read failed: {e}"))?
        else {
            return Err("hc connect closed before terminal.attach reply".into());
        };
        if ch != 0 || kind != FRAME_DATA {
            continue;
        }
        let Ok(reply) = serde_json::from_slice::<serde_json::Value>(&payload) else {
            continue;
        };
        if reply.get("id").and_then(|v| v.as_u64()) != Some(2) {
            continue;
        }
        if reply.get("error").is_some() {
            return Err(reply.to_string());
        }
        let Some(assigned) = reply["result"]["channel"].as_u64() else {
            return Err(format!("terminal.attach reply missing channel: {reply}"));
        };
        break assigned as u32;
    };

    // 3. Write exact raw bytes without Enter, then close the channel and stdin.
    let data_frame = encode_frame(channel, FRAME_AUTOMATIC_INPUT, bytes);
    let close_frame = encode_frame(channel, FRAME_CLOSE, &[]);
    stdin.write_all(&data_frame).map_err(|e| format!("data frame write failed: {e}"))?;
    stdin.write_all(&close_frame).map_err(|e| format!("close frame write failed: {e}"))?;
    stdin.flush().map_err(|e| format!("flush failed: {e}"))?;
    drop(stdin);
    Ok(())
}

unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
    #[cfg(unix)]
    fn killpg(pgrp: i32, sig: i32) -> i32;
}

const SIGINT: i32 = 2;
const SIGQUIT: i32 = 3;
#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(unix)]
const SIGTERM: i32 = 15;
const SIG_IGN: usize = 1;

/// SIGINT and SIGQUIT ignored in this process (set after the child's exec, so
/// the child keeps the default), restored on drop.
struct IgnoreInterrupts(usize, usize);

impl IgnoreInterrupts {
    fn new() -> Self {
        // SAFETY: plain signal(2) calls with the ignore disposition.
        unsafe { IgnoreInterrupts(signal(SIGINT, SIG_IGN), signal(SIGQUIT, SIG_IGN)) }
    }
}

impl Drop for IgnoreInterrupts {
    fn drop(&mut self) {
        // SAFETY: restores the dispositions `new` returned.
        unsafe {
            signal(SIGINT, self.0);
            signal(SIGQUIT, self.1);
        }
    }
}


struct PipeReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    handle: std::thread::JoinHandle<()>,
}

fn read_all<R: Read + Send + 'static>(mut pipe: R) -> PipeReader {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    PipeReader { rx, handle }
}

fn join_text_bounded(reader: PipeReader, grace: Duration, pgid: i32) -> String {
    let mut bytes = Vec::new();
    let mut active_deadline = Instant::now() + grace;
    let mut killed = false;
    loop {
        let remaining = active_deadline.saturating_duration_since(Instant::now());
        match reader.rx.recv_timeout(remaining) {
            Ok(chunk) => {
                bytes.extend_from_slice(&chunk);
                if killed && Instant::now() >= active_deadline {
                    drop(reader.rx);
                    drop(reader.handle);
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = reader.handle.join();
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if !killed {
                    // A grandchild outlived the child while still holding the
                    // pipe write-end open. Kill the process group so EOF
                    // arrives.
                    killed = true;
                    kill_group(pgid, SIGKILL);
                    active_deadline = Instant::now() + Duration::from_secs(1);
                } else {
                    // A `setsid()` grandchild still holds the pipe open even
                    // after `SIGKILL` to the process group: detach the reader
                    // thread instead of hanging forever, preserving all bytes
                    // already read.
                    drop(reader.rx);
                    drop(reader.handle);
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(unix)]
fn kill_group(pgid: i32, sig: i32) {
    if pgid > 0 {
        // SAFETY: pgid > 0 targets only the child's own process group.
        unsafe {
            killpg(pgid, sig);
        }
    }
}

#[cfg(not(unix))]
fn kill_group(_pgid: i32, _sig: i32) {}

fn kill_timeout(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        // Send SIGTERM first so well-behaved commands (e.g. `git`) can clean up
        // lockfiles like `.git/index.lock`, then escalate to SIGKILL after the
        // grace window.
        let pgid = child.id() as i32;
        kill_group(pgid, SIGTERM);
        let grace = Instant::now() + TIMEOUT_TERM_GRACE;
        while Instant::now() < grace {
            if let Ok(Some(status)) = child.try_wait() {
                kill_group(pgid, SIGKILL);
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        kill_group(pgid, SIGKILL);
    }
    let _ = child.kill();
    child.wait().ok()
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::cell::RefCell;

    type Matcher = Box<dyn Fn(&Cmd) -> bool>;

    /// What a scripted runner answers one command with.
    type Rule = Box<dyn Fn(&Cmd) -> Result<Output>>;

    /// A scripted runner: the first rule whose matcher accepts the command
    /// answers it. Every command is recorded, matched or not.
    #[derive(Default)]
    pub struct FakeRunner {
        rules: RefCell<Vec<(Matcher, Rule)>>,
        pub calls: RefCell<Vec<Cmd>>,
    }

    impl FakeRunner {
        pub fn new() -> Self {
            Self::default()
        }

        /// Answer commands whose display line contains `needle`.
        pub fn on(&self, needle: &str, output: Output) -> &Self {
            let needle = needle.to_string();
            self.rules.borrow_mut().push((
                Box::new(move |cmd| cmd.display().contains(&needle)),
                Box::new(move |_| Ok(output.clone())),
            ));
            self
        }

        pub fn count(&self, needle: &str) -> usize {
            self.calls
                .borrow()
                .iter()
                .filter(|cmd| cmd.display().contains(needle))
                .count()
        }
    }

    pub fn ok(stdout: &str) -> Output {
        Output {
            code: Some(0),
            stdout: stdout.to_string(),
            ..Output::default()
        }
    }

    pub fn fail(code: i32, stderr: &str) -> Output {
        Output {
            code: Some(code),
            stderr: stderr.to_string(),
            ..Output::default()
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, cmd: &Cmd) -> Result<Output> {
            self.calls.borrow_mut().push(cmd.clone());
            for (matcher, answer) in self.rules.borrow().iter() {
                if matcher(cmd) {
                    return answer(cmd);
                }
            }
            anyhow::bail!("FakeRunner: no rule for `{}`", cmd.display())
        }


        /// The first matching rule answers (it may change what later calls
        /// see, as a starting agent does), then `poll` runs once and the
        /// command exits with the rule's code.
        fn run_foreground(&self, cmd: &Cmd, poll: &mut dyn FnMut() -> bool) -> Result<Option<i32>> {
            self.calls.borrow_mut().push(cmd.clone());
            let out = {
                let rules = self.rules.borrow();
                let Some((_, answer)) = rules.iter().find(|(matcher, _)| matcher(cmd)) else {
                    anyhow::bail!("FakeRunner: no rule for `{}`", cmd.display())
                };
                answer(cmd)?
            };
            poll();
            Ok(out.code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wait between looks starts at a millisecond: a `hc get` that answers in
    /// five used to cost twenty, and a ticker round runs hundreds of them.
    #[test]
    fn the_wait_between_looks_starts_short() {
        assert_eq!(poll_delay(Duration::ZERO), POLL_FIRST);
        assert_eq!(poll_delay(Duration::from_millis(1)), POLL_FIRST);
        assert!(poll_delay(Duration::from_millis(40)) < POLL);
        assert_eq!(poll_delay(Duration::from_millis(160)), POLL, "a long command settles into the plain wait");
        assert_eq!(poll_delay(Duration::from_secs(60)), POLL);
    }

    #[test]
    fn captures_output_and_exit_code() {
        let out = RealRunner
            .run(&Cmd::new("sh", Duration::from_secs(5)).args(["-c", "echo hi; echo err >&2; exit 3"]))
            .unwrap();
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stdout, "hi\n");
        assert_eq!(out.stderr, "err\n");
        assert!(!out.success());
    }

    #[test]
    fn passes_stdin() {
        let out = RealRunner
            .run(&Cmd::new("cat", Duration::from_secs(5)).stdin("hello"))
            .unwrap();
        assert_eq!(out.stdout, "hello");
    }

    #[test]
    fn missing_program_is_an_error() {
        assert!(
            RealRunner
                .run(&Cmd::new("hp-no-such-program", Duration::from_secs(1)))
                .is_err()
        );
    }

    #[test]
    fn times_out_a_chatty_child() {
        // `yes` fills the pipe far past its buffer; the reader threads keep it
        // drained so the deadline still fires.
        let start = Instant::now();
        let out = RealRunner
            .run(&Cmd::new("yes", Duration::from_millis(300)))
            .unwrap();
        assert!(out.timed_out);
        assert!(!out.success());
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(out.stdout.len() > 65_536);
    }

    #[test]
    fn group_kill_reaches_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let script = format!("(sleep 2; touch '{}') & wait", marker.display());
        let start = Instant::now();
        let out = RealRunner
            .run(&Cmd::new("sh", Duration::from_millis(300)).args(["-c", &script]))
            .unwrap();
        assert!(out.timed_out);
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(2300));
        assert!(!marker.exists(), "grandchild outlived the group kill");
    }

    #[cfg(unix)]
    #[test]
    fn default_run_timeout_kills_grandchildren_holding_stdio_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-alive");
        // Plain Cmd::new (no `.own_group()`): grandchild inherits stdout/stderr
        // and sleeps 30s. Without process_group(0) + killpg(SIGKILL), join()
        // would block until the grandchild exits.
        let script = format!("(sleep 30; touch '{}') & wait", marker.display());
        let start = Instant::now();
        let out = RealRunner
            .run(&Cmd::new("sh", Duration::from_millis(250)).args(["-c", &script]))
            .unwrap();
        assert!(out.timed_out);
        assert!(out.code.is_none());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stdout/stderr join hung on grandchild: {:?}",
            start.elapsed()
        );
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn timeout_sends_sigterm_before_sigkill() {
        let dir = tempfile::tempdir().unwrap();
        let cleaned = dir.path().join("cleaned");
        let script = format!("trap 'touch \"{}\"; exit 0' TERM; while true; do sleep 1; done", cleaned.display());
        let out = RealRunner
            .run(&Cmd::new("sh", Duration::from_millis(200)).args(["-c", &script]))
            .unwrap();
        assert!(out.timed_out);
        assert!(cleaned.exists(), "child should have received SIGTERM and cleaned up before SIGKILL");
    }

    #[cfg(unix)]
    #[test]
    fn normal_exit_with_grandchild_holding_pipe_does_not_hang() {
        let start = Instant::now();
        let out = RealRunner
            .run(&Cmd::new("sh", Duration::from_secs(10)).args(["-c", "echo done; (sleep 30) & exit 0"]))
            .unwrap();
        assert!(!out.timed_out);
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, "done\n");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "reader join hung on grandchild after normal exit: {:?}",
            start.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn setsid_grandchild_holding_pipe_detaches_and_preserves_already_read_bytes() {
        // Spawn a grandchild in its own session via python3 `os.setsid()` so
        // `killpg(pgid, SIGKILL)` cannot reach it, while it keeps stdout open
        // for 20s. `RealRunner::run` must NOT hang on `handle.join()` and must
        // preserve the bytes written before the child exited.
        let script = r#"python3 -c '
import os, sys, time
sys.stdout.write("partial-output\n")
sys.stdout.flush()
if os.fork() == 0:
    os.setsid()
    time.sleep(20)
    os._exit(0)
'"#;
        let start = Instant::now();
        let out = RealRunner
            .run(&Cmd::new("sh", Duration::from_secs(10)).args(["-c", script]))
            .unwrap();
        assert!(!out.timed_out);
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, "partial-output\n");
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "join_text_bounded hung on setsid grandchild: {:?}",
            start.elapsed()
        );
    }
}
