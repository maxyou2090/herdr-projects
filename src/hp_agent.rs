//! `hp-agent <command> [args...]`: run a coding agent and tell herdr-core what
//! it is doing over OSC 7501, the only status channel herdr-core reads.
//!
//! herdr-core draws nothing and keeps no agent registry: a program's status is
//! whatever it prints as `ESC ] 7501 ; state=... ST`. herdr-core itself reports
//! idle, working, done, blocked and error with optional kind, progress, app,
//! title and msg.
//!
//! Two kinds of harness need two kinds of help:
//!
//! - **A harness that reports its own status** (pi, the Program Status
//!   Protocol) is left alone. It reports `working` when a run starts, `blocked`
//!   when one of its own dialogs waits for a person, `done` when a run ends and
//!   `idle` when one is cancelled, so a second writer here would only make the
//!   terminal's state flap.
//! - **A harness that prints nothing** would read `idle` for the whole turn.
//!   For those this wrapper polls its own pane (`hc read`) and reports the
//!   states its screen proves (`agent_state`): `blocked` on a trust or review
//!   screen, `working` while the screen is changing, `idle` once an empty input
//!   box has sat still. That is a read of the screen core already keeps, not a
//!   PTY inside this process: the agent keeps the terminal it was given, its
//!   stdin, its window size and its signals, so nothing about its interactive
//!   experience changes. `docs/herdr-core-port.md` §8.1 records why the relay
//!   was rejected.
//!
//! Either way the wrapper's own words are unchanged: `idle` at start, `done` or
//! `error` at exit. `HP_AGENT_WATCH=0` turns the polling off for a debugging
//! session.

#[path = "agent_state.rs"]
mod agent_state;
#[allow(dead_code)]
#[path = "harness.rs"]
mod harness;
#[path = "osc7577.rs"]
mod osc7577;
#[allow(dead_code)]
#[path = "prompt_box.rs"]
mod prompt_box;
#[path = "sigpipe.rs"]
mod sigpipe;
#[path = "trust_screen.rs"]
mod trust_screen;

use std::io::Write as _;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::time::Duration;

use agent_state::{State, Watcher};

/// How long one `hc read` may take before it is killed. A core that stops
/// answering must not stop this wrapper from noticing that its agent exited.
const READ_TIMEOUT_MS: u64 = 2_000;

/// Failed reads in a row (one poll apart) after which the wrapper stops
/// watching and only waits: half a minute of "cannot see this pane" is a pane
/// that stays unseen for this turn.
const MISSES_BEFORE_GIVING_UP: u32 = 15;

/// Poll interval while waiting for a newly launched `agy` conversation to
/// mirror its UUIDv4 into the terminal's `hp_session` label.
const AGY_SESSION_POLL_SECS: u64 = 3;

/// Writes one OSC 7501 record straight to the terminal, unbuffered and in a
/// single write: the agent draws with the same stream, so a record split across
/// writes could split one of its escape sequences.
fn report(fields: &str) {
    let line = format!("\x1b]7501;{fields}\x1b\\");
    let mut out = std::io::stdout();
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
}

fn state_report(state: State, app: &str) {
    report(&format!("state={}:app={app}", state.name()));
}

/// The kind to watch for this command, or `None` when the wrapper should only
/// bracket the agent's life: a kind whose screen this binary cannot read, a
/// kind that reports itself, or `HP_AGENT_WATCH=0`.
fn watch_kind(command: &str) -> Option<String> {
    let kind = std::path::Path::new(command).file_name()?.to_string_lossy().into_owned();
    if !prompt_box::knows(&kind) || harness::is_self_reporting_7501(&kind) {
        return None;
    }
    if std::env::var("HP_AGENT_WATCH").is_ok_and(|value| value == "0") {
        return None;
    }
    Some(kind)
}

fn hc_bin() -> String {
    std::env::var("HC_BIN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "hc".to_string())
}

/// What core shows in terminal `terminal` now, or `None` when it cannot be
/// read: no `hc` on `PATH`, no such terminal, a core that is not running,
/// output that is not the JSON this asks for. A read that fails is not news, so
/// the wrapper simply says nothing.
fn screen(terminal: &str) -> Option<String> {
    screen_with(&hc_bin(), terminal)
}

fn hc_command_stdout(hc: &str, args: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new(hc)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Drain stdout concurrently on a reader thread so large screens (>16-64KB)
    // never deadlock filling the OS pipe buffer before `try_wait` sees exit.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
        buf
    });
    let mut waited = 0;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
        if waited >= READ_TIMEOUT_MS {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
        waited += 50;
    };
    let buf = reader.join().ok()?;
    if !status.success() {
        return None;
    }
    Some(buf)
}

fn screen_with(hc: &str, terminal: &str) -> Option<String> {
    let buf = hc_command_stdout(hc, &["--json", "read", terminal])?;
    screen_text(&buf)
}

fn parse_session_label(stdout: &[u8]) -> Result<Option<String>, ()> {
    let value: serde_json::Value = serde_json::from_slice(stdout).map_err(|_| ())?;
    if !value.is_object() {
        return Err(());
    }
    let session = value
        .get("labels")
        .and_then(|labels| labels.get("hp_session"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(session)
}

fn session_label(terminal: &str) -> Result<Option<String>, ()> {
    let buf = hc_command_stdout(&hc_bin(), &["--json", "get", terminal]).ok_or(())?;
    parse_session_label(&buf)
}

/// Parsed reply from `hc --json read`, including optional completeness
/// metadata (`complete` and `why`: `gap`, `unaligned`, `working`, `blocked`,
/// `error`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScreenRead {
    text: String,
    #[allow(dead_code)]
    complete: bool,
    #[allow(dead_code)]
    why: Option<String>,
}

fn parse_screen_read(stdout: &[u8]) -> Option<ScreenRead> {
    let value: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let text = value.get("text")?.as_str()?.to_string();
    let complete = value.get("complete").and_then(serde_json::Value::as_bool).unwrap_or(true);
    let why = value
        .get("why")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(ScreenRead { text, complete, why })
}

/// The `text` of `hc --json read`'s answer — the pane's screen, styling
/// dropped, which is what `prompt_box` and `trust_screen` read.
fn screen_text(stdout: &[u8]) -> Option<String> {
    parse_screen_read(stdout).map(|read| read.text)
}

/// Runs the agent to its end, reporting the states its screen proves while it
/// runs. Falls back to a plain wait when there is no terminal to read or the
/// core cannot be reached.
fn watch(child: &mut Child, kind: &str, app: &str) -> std::io::Result<ExitStatus> {
    let Some(terminal) = std::env::var("HC_TERMINAL_ID").ok().filter(|id| !id.is_empty()) else {
        return child.wait();
    };
    let mut watcher = Watcher::new(kind);
    // Reads that keep failing (no `hc`, no core) mean this pane cannot be seen
    // at all: after a while, stop asking and just wait for the agent.
    let mut misses = 0;
    loop {
        // Sleep in slices so an agent that exits is reported at once, not up to
        // a whole poll later.
        for _ in 0..(agent_state::POLL_SECS * 10) {
            std::thread::sleep(Duration::from_millis(100));
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
        }
        match screen(&terminal) {
            Some(seen) => {
                misses = 0;
                if let Some(state) = watcher.observe(&seen) {
                    state_report(state, app);
                }
            }
            None => {
                misses += 1;
                if misses >= MISSES_BEFORE_GIVING_UP {
                    return child.wait();
                }
            }
        }
    }
}

/// Waits for a freshly started `agy` child (launched without `--conversation`),
/// polling `hc --json get` until `labels.hp_session` carries a valid `agy`
/// UUIDv4 and emitting an updated OSC 7577 report with `--conversation <id>`.
fn wait_with_agy_session(
    child: &mut Child,
    base_argv: &[String],
    reporter: &mut osc7577::Reporter,
) -> std::io::Result<ExitStatus> {
    let Some(terminal) = std::env::var("HC_TERMINAL_ID").ok().filter(|id| !id.is_empty()) else {
        return child.wait();
    };
    let mut misses = 0;
    loop {
        for _ in 0..(AGY_SESSION_POLL_SECS * 10) {
            std::thread::sleep(Duration::from_millis(100));
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
        }
        match session_label(&terminal) {
            Ok(Some(id)) if harness::is_agy_session_id(&id) => {
                let updated = osc7577::with_agy_conversation(base_argv, &id);
                if updated != base_argv {
                    reporter.emit_set(&updated);
                }
                return child.wait();
            }
            Ok(_) => {
                misses = 0;
            }
            Err(()) => {
                misses += 1;
                if misses >= MISSES_BEFORE_GIVING_UP {
                    return child.wait();
                }
            }
        }
    }
}

fn main() -> ExitCode {
    // Before anything is printed: `hp-agent` writes OSC 7501 to the terminal
    // and must leave quietly when that pipe is gone.
    sigpipe::restore();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `hp-agent -- cmd` is what a shell writes; `hp-agent cmd` is what a
    // template writes. Both mean the same thing.
    if args.first().map(String::as_str) == Some("--") {
        args.remove(0);
    }
    let Some(command) = args.first().cloned() else {
        eprintln!("usage: hp-agent <command> [args...]");
        return ExitCode::from(2);
    };

    let app = std::path::Path::new(&command)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| command.clone());
    report(&format!("state=idle:app={app}"));

    let mut child = match Command::new(&command).args(&args[1..]).spawn() {
        Ok(child) => child,
        Err(error) => {
            report(&format!("state=error:app={app}:msg={}", error.kind()));
            eprintln!("hp-agent: cannot run `{command}`: {error}");
            return ExitCode::from(127);
        }
    };

    let mut resume = osc7577::Reporter::from_env();
    let mut resume_argv = osc7577::build_resume_argv(&osc7577::hp_agent_exe(), &args);
    let is_agy = harness::canonical_kind(&app) == "agy";
    if is_agy
        && !osc7577::agy_has_session_flag(&args)
        && let Ok(env_conv) = std::env::var("ANTIGRAVITY_CONVERSATION_ID")
        && harness::is_agy_session_id(env_conv.trim())
    {
        resume_argv = osc7577::with_agy_conversation(&resume_argv, env_conv.trim());
    }
    if let Some(ref mut reporter) = resume {
        reporter.emit_set(&resume_argv);
    }

    let watch_agy_session =
        resume.is_some() && is_agy && !osc7577::agy_has_session_flag(&resume_argv[1..]);
    let status = match watch_kind(&command) {
        Some(kind) => watch(&mut child, &kind, &app),
        None if watch_agy_session => {
            wait_with_agy_session(&mut child, &resume_argv, resume.as_mut().unwrap())
        }
        None => child.wait(),
    };

    // Only clear the OSC 7577 record when the child exited on its own with an
    // exit code. A child killed by a signal (such as SIGHUP/SIGTERM during
    // herdr-core shutdown or holder loss) keeps its resume record intact.
    if let Ok(ref exit) = status
        && exit.code().is_some()
        && let Some(ref mut reporter) = resume
    {
        reporter.emit_clear();
    }

    match status {
        Ok(status) if status.success() => {
            report(&format!("state=done:app={app}"));
            ExitCode::SUCCESS
        }
        Ok(status) => {
            let code = status.code().unwrap_or(1);
            report(&format!("state=error:app={app}:msg=exit {code}"));
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Err(error) => {
            report(&format!("state=error:app={app}:msg={}", error.kind()));
            eprintln!("hp-agent: lost `{command}`: {error}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_kind_whose_screen_says_something_is_watched() {
        assert_eq!(watch_kind("claude").as_deref(), Some("claude"));
        assert_eq!(watch_kind("/usr/local/bin/codex").as_deref(), Some("codex"));
        // pi and agy (antigravity) report their own status: two writers would flap.
        assert_eq!(watch_kind("pi"), None);
        assert_eq!(watch_kind("agy"), None);
        assert_eq!(watch_kind("/usr/local/bin/agy"), None);
        assert_eq!(watch_kind("antigravity"), None);
        // A kind this binary cannot read a screen for, and not an agent at all.
        assert_eq!(watch_kind("kimi"), None);
        assert_eq!(watch_kind("./run-my-agent"), None);
    }

    #[test]
    fn a_record_is_one_well_formed_7501_write() {
        // The shape core parses: `ESC ] 7501 ; fields ST`, app named.
        let line = format!("\x1b]7501;state={}:app={}\x1b\\", State::Working.name(), "claude");
        assert_eq!(line, "\u{1b}]7501;state=working:app=claude\u{1b}\\");
        assert!(!line.contains('\n'));
    }

    #[test]
    fn a_screen_is_the_text_of_cores_answer_and_nothing_else_counts() {
        let answer = r#"{"complete":true,"how":"screen","text":"❯ \n"}"#.as_bytes();
        assert_eq!(screen_text(answer).as_deref(), Some("❯ \n"));
        // A core that is gone, an error, a shape this does not expect: no news.
        assert_eq!(screen_text(b""), None);
        assert_eq!(screen_text(b"no such terminal"), None);
        assert_eq!(screen_text(br#"{"error":{"kind":"not_found"}}"#), None);
        assert_eq!(screen_text(br#"{"text":null}"#), None);
    }

    #[test]
    fn parse_screen_read_handles_complete_and_why_variants() {
        for why in ["gap", "unaligned", "working", "blocked", "error"] {
            let payload = format!(r#"{{"complete":false,"how":"stitched","why":"{why}","text":"hello"}}"#);
            let parsed = parse_screen_read(payload.as_bytes()).expect("should parse incomplete read");
            assert_eq!(parsed.text, "hello");
            assert!(!parsed.complete);
            assert_eq!(parsed.why.as_deref(), Some(why));
            assert_eq!(screen_text(payload.as_bytes()).as_deref(), Some("hello"));
        }

        let legacy = br#"{"text":"plain"}"#;
        let parsed = parse_screen_read(legacy).expect("should parse omitted complete/why");
        assert_eq!(parsed.text, "plain");
        assert!(parsed.complete);
        assert_eq!(parsed.why, None);
    }

    #[cfg(unix)]
    #[test]
    fn screen_drains_large_stdout_without_pipe_deadlock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake_hc = dir.path().join("fake-hc");
        // Emit >128KB of JSON (> macOS 16KB/64KB pipe buffer) to verify
        // concurrent stdout draining avoids pipe-buffer deadlock.
        std::fs::write(
            &fake_hc,
            "#!/bin/sh\npython3 -c 'import json; print(json.dumps({\"text\": \"x\" * 150000}))'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();

        let text = screen_with(fake_hc.to_str().unwrap(), "t1").expect("large screen should not deadlock");
        assert_eq!(text.len(), 150_000);
    }

    #[test]
    fn parse_session_label_reads_hp_session_from_hc_get_json() {
        let id = "11111111-1111-4111-8111-111111111111";
        let with_label = format!(r#"{{"address":"t1","labels":{{"hp_session":"{id}"}}}}"#);
        assert_eq!(parse_session_label(with_label.as_bytes()), Ok(Some(id.to_string())));

        let empty_label = br#"{"address":"t1","labels":{"hp_session":"   "}}"#;
        assert_eq!(parse_session_label(empty_label), Ok(None));

        let no_labels = br#"{"address":"t1"}"#;
        assert_eq!(parse_session_label(no_labels), Ok(None));

        assert_eq!(parse_session_label(b"not json"), Err(()));
        assert_eq!(parse_session_label(b"[]"), Err(()));
    }
}
