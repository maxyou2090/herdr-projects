//! Typed calls to herdr-core's `hc` CLI.
//!
//! herdr-core has no workspaces, tabs, panes, agent registry or plugin API: it
//! runs programs in terminals, keeps them alive, takes labels and reads status
//! from OSC 7501. This module keeps the shapes the rest of the binary speaks
//! (a Space, a tab, a pane, an agent) and builds them out of terminals and
//! labels:
//!
//! | here | core |
//! | --- | --- |
//! | Space | every terminal labelled `hp_ws=<id>` |
//! | tab | every terminal labelled `hp_tab=<id>` |
//! | pane | one terminal, named `hp-<...>` (a name is stable across restarts) |
//! | agent | a terminal labelled `hp_agent=<name>`, `hp_kind=<kind>` |
//!
//! So a project's panes are whatever carries its labels, and losing them is
//! losing the Space — the same thing core means by a finished terminal.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::runner::{Cmd, Runner};

/// How long `end` waits for a killed program to be gone before it tries the
/// `rm` anyway. Tens of milliseconds is the real figure for a program that
/// exits; two seconds covers a shell still waiting on a child, and bounds what
/// a program that ignores the hangup can cost a resolve (t-0068 §6.1).
pub const END_WAIT: Duration = Duration::from_secs(2);
/// How often `end` looks while it waits: short enough that a program which is
/// gone in 30ms is not waited on for the rest of the second.
pub const END_POLL: Duration = Duration::from_millis(100);

/// herdr-core 0.1.21 is the first release this binary was written against.
pub const MIN_VERSION: Version = Version(0, 1, 21);
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Short timeout for opportunistic `hp_session` sync from environment variables
/// so an unreachable or slow core never stalls an `hp` subcommand.
const SESSION_SYNC_TIMEOUT: Duration = Duration::from_secs(2);
pub const AGENT_START_TIMEOUT: Duration = Duration::from_secs(20);
/// How long `agent_prompt_confirmed` lets core watch for the turn to start.
pub const PROMPT_WAIT: Duration = Duration::from_secs(8);
/// How long `interrupt` waits for core: `hc interrupt` watches for an effect for
/// ten seconds of its own, and this call must outlast that watch.
pub const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(15);

/// Label keys this binary owns. Nothing else writes them.
pub const L_WS: &str = "hp_ws";
pub const L_WS_LABEL: &str = "hp_ws_label";
pub const L_TAB: &str = "hp_tab";
pub const L_TAB_LABEL: &str = "hp_tab_label";
pub const L_AGENT: &str = "hp_agent";
pub const L_KIND: &str = "hp_kind";
pub const L_ROLE: &str = "hp_role";
pub const L_SESSION: &str = "hp_session";
pub const L_WORKTREE: &str = "hp_worktree";
/// The app's own copies on a terminal it made. Nothing here writes them: a
/// coordinator started in such a terminal (a person typed `open` in a pane the
/// window made) has neither `hp_ws` nor `hp_tab` until hp writes one, and these
/// are then the only way to find the Space and tab it sits in (t-0051).
pub const L_APP_SPACE: &str = "herdr.space";
pub const L_APP_TAB: &str = "herdr.tab";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Parses `hc 0.1.21` and `hc 0.1.22-preview.3`; a pre-release suffix is ignored.
pub fn parse_version(text: &str) -> Option<Version> {
    let token = text
        .split_whitespace()
        .find(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let core = token.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some(Version(parts.next()??, parts.next()??, parts.next()??))
}

/// Two recorded sessions are the same one, paths from Herdr 1 included.
pub fn same_session(a: &str, b: &str) -> bool {
    session_key(a) == session_key(b)
}

/// True when the named core answers. A session that is gone is not an error:
/// the caller decides whether to rebind, report or ignore it.
pub fn session_alive(bin: &str, session: &str, runner: &dyn Runner) -> bool {
    Core::new(bin, session, runner).reachable()
}

/// A herdr call that does not need a session (`--version`).
fn bare(bin: &str) -> Cmd {
    Cmd::new(bin, CALL_TIMEOUT)
}

pub fn version(bin: &str, runner: &dyn Runner) -> Result<Version> {
    let out = runner.run(&bare(bin).arg("--version"))?;
    if !out.success() {
        bail!("`{bin} --version` failed: {}", out.error_text());
    }
    parse_version(&out.stdout)
        .with_context(|| format!("could not read a version from `{}`", out.stdout.trim()))
}

/// A herdr call that failed. `code` is core's own error kind (for example
/// `blocked` or `not_found`), or `timeout` / `unreachable` / `failed` when core
/// never answered with one. The names Herdr 1 used for the same refusals are
/// kept where callers match on them.
#[derive(Debug, Clone, PartialEq)]
pub struct CoreError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "herdr: {} ({})", self.message, self.code)
    }
}

impl std::error::Error for CoreError {}

/// core refused the prompt before typing anything.
pub fn refused_before_typing(error: &CoreError) -> bool {
    matches!(error.code.as_str(), "agent_blocked" | "pane_not_found" | "unreachable" | "status_mismatch")
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct Pane {
    pub pane_id: String,
    pub tab_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub foreground_cwd: String,
    #[serde(default)]
    pub terminal_id: String,
    /// Every label the terminal carries (`hp_project`, `hp_ws`, …), as `hc get`
    /// reports them. The pane's Space and its project are labels in core, so a
    /// caller that wants "which project is this pane's" reads them here rather
    /// than asking for the terminal twice.
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct Workspace {
    pub workspace_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub pane_count: usize,
    /// The worktree this Space *is*, when every terminal in it names the same
    /// one (`hp_worktree`); `None` for a plain Space. A Space holding several
    /// worktrees — the project's thread Space holds one per thread — is plain
    /// (`docs/thread-space.md` §6.4).
    #[serde(default)]
    pub worktree: Option<String>,
}

/// The native session reference an agent reported (core: the `hp_session` label).
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct AgentSession {
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct Agent {
    pub pane_id: String,
    pub tab_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub agent_status: String,
    #[serde(default)]
    pub agent_status_msg: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub foreground_cwd: String,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub state_change_seq: u64,
    /// Unix epoch milliseconds when core last recorded a status change for this
    /// terminal (`status_ms` from `hc get` / `terminal.list`).
    #[serde(default)]
    pub status_ms: Option<u64>,
    #[serde(default)]
    pub agent_session: Option<AgentSession>,
    #[serde(default)]
    pub interactive_ready: bool,
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<String, String>,
}

impl Agent {
    /// The one "ready for a prompt" predicate: state `idle` or `done`.
    pub fn ready(&self) -> bool {
        ready_state(&self.agent_status)
    }

    /// True when a program in the pane reports its state over OSC 7501 — the
    /// only evidence core has that an agent is there at all.
    ///
    /// Not the same as carrying `hp_agent`: that label is written when the agent
    /// starts and nothing clears it when the program exits, so a terminal core
    /// keeps as a shell still has it while `hc get` answers `status: null`.
    /// [`crate::core::TerminalFate::reported`] is this same bit on one terminal,
    /// and it is what `coordinator::fate` asks; every "is an agent still there"
    /// check has to ask it too (2026-11-19, t-0055).
    pub fn reporting(&self) -> bool {
        self.interactive_ready && !self.agent_status.is_empty()
    }

    pub fn ready_for_brief(&self, kind: &str) -> bool {
        self.ready()
            || (matches!(self.agent_status.as_str(), "unknown" | "error")
                && self.interactive_ready
                && crate::prompt_box::knows(kind))
    }

    pub fn works_in(&self, dir: &str) -> bool {
        !dir.is_empty() && own_dir(&self.cwd, &self.foreground_cwd) == dir
    }

    /// Whether this agent runs in the core terminal `terminal` — the address
    /// `HC_TERMINAL_ID` names. A pane id is not it: a pane keeps the name it was
    /// given, while the terminal address is what core hands the processes in it.
    pub fn in_terminal(&self, terminal: &str) -> bool {
        !terminal.is_empty() && self.terminal_id == terminal
    }

    pub fn session_id(&self) -> &str {
        self.agent_session.as_ref().map(|s| s.value.as_str()).unwrap_or("")
    }
}

/// True when a core terminal or Space id belongs to a remote machine
/// (`machine/tN`, `machine/sp...`) introduced by `hc machine` / `herdr home`.
pub(crate) fn is_remote_address(id: &str) -> bool {
    id.contains('/')
}

/// True when `space` is a local `herdr-app` Space id (`sp...`, never a remote
/// `machine/sp...` or `sp.../…` address).
pub(crate) fn is_app_space(space: &str) -> bool {
    space.starts_with("sp") && !is_remote_address(space)
}

/// Converts core's `status_ms` (milliseconds since Unix epoch) into an
/// ISO-8601 UTC timestamp truncated to the whole second (matching
/// `project::now()`). Returns `None` when absent, zero, or out of range.
pub(crate) fn status_ms_timestamp(status_ms: Option<u64>) -> Option<String> {
    let ms = status_ms.filter(|&ms| ms > 0)?;
    let ms_i64 = i64::try_from(ms).ok()?;
    let ts = jiff::Timestamp::from_millisecond(ms_i64).ok()?;
    let whole = jiff::Timestamp::from_second(ts.as_second()).ok()?;
    Some(whole.to_string())
}

/// The directory a pane's agent works in.
pub fn own_dir<'a>(cwd: &'a str, foreground_cwd: &'a str) -> &'a str {
    if foreground_cwd.is_empty() { cwd } else { foreground_cwd }
}

/// The pane id of the terminal a command runs in: the agent's pane when one
/// occupies it, else the plain terminal's. Empty when the terminal is in neither
/// list — a command from another session, or about a terminal that is gone.
pub fn pane_of_terminal(terminal: &str, agents: &[Agent], panes: &[Pane]) -> String {
    if terminal.is_empty() {
        return String::new();
    }
    agents
        .iter()
        .find(|agent| agent.terminal_id == terminal)
        .map(|agent| agent.pane_id.clone())
        .or_else(|| panes.iter().find(|pane| pane.terminal_id == terminal).map(|pane| pane.pane_id.clone()))
        .unwrap_or_default()
}

pub fn ready_state(state: &str) -> bool {
    matches!(state, "idle" | "done")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Created {
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
}

/// Structured reply from `hc --json read`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadOutput {
    pub text: String,
    /// Whether core considers the read complete (`true` when omitted by older cores).
    pub complete: bool,
    /// Optional reason when `complete` is `false` (e.g. `"gap"`, `"unaligned"`,
    /// `"working"`, `"blocked"`, `"error"`).
    pub why: Option<String>,
}

impl ReadOutput {
    pub(crate) fn from_json(value: &serde_json::Value) -> Self {
        let text = value["text"].as_str().unwrap_or_default().to_string();
        let complete = value["complete"].as_bool().unwrap_or(true);
        let why = value["why"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self { text, complete, why }
    }

    /// A short human-readable note when core reported an incomplete read, or
    /// `None` when the read was complete.
    pub fn incomplete_note(&self) -> Option<String> {
        if self.complete {
            return None;
        }
        Some(match self.why.as_deref() {
            Some(why) => format!("[incomplete read: {why}]"),
            None => "[incomplete read]".to_string(),
        })
    }
}

/// The outcome `hc interrupt` reported after pressing the stop key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptOutcome {
    /// The program left `working` (or a shell got its prompt back), or there was nothing to stop.
    Stopped,
    /// The program exited.
    Exited,
    /// The stop key was sent, but the program stayed `working` past core's watch window.
    StillWorking,
    /// The program does not report status (or core returned an unrecognised outcome).
    Unknown,
}

impl InterruptOutcome {
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "stopped" | "nothing_to_stop" => Self::Stopped,
            "exited" => Self::Exited,
            "still_working" => Self::StillWorking,
            _ => Self::Unknown,
        }
    }

    pub fn confirmed_stopped(self) -> bool {
        matches!(self, Self::Stopped | Self::Exited)
    }
}

/// A terminal as core reports it, cut to what this binary reads.
#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct Term {
    #[serde(default)]
    pub(crate) address: String,
    #[serde(default)]
    pub(crate) created_ms: Option<u64>,
    #[serde(default)]
    pub(crate) parent: Option<String>,
    #[serde(default)]
    pub(crate) die_with_parent: Option<bool>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    last_cwd: Option<String>,
    #[serde(default)]
    foreground: Option<TermForeground>,
    #[serde(default)]
    status: Option<TermStatus>,
    #[serde(default)]
    status_ms: Option<u64>,
    #[serde(default)]
    turn: u64,
    #[serde(default)]
    state: String,
    #[serde(default)]
    reported: bool,
    /// Why core ended the program (`killed`, `exited`, `signal`); **null** while
    /// it runs. Present on a finished terminal, which `ls` hides.
    ///
    /// `Option`, not `String` with a default: core writes an explicit `null`
    /// here, and a `String` field refuses that — which made every `hc get` in
    /// `agent list` fail, and an empty agent list look like "no coordinator
    /// anywhere" (caught against the real core, not the fake).
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    exit_code: Option<i32>,
}

/// One terminal as `hc get` reports it, **live or finished**.
///
/// `hc ls` leaves finished terminals out (`hidden_finished`), and both
/// [`Core::agent_list`] and [`Core::pane_list`] are built from it — so a
/// record that still names a terminal core has ended is invisible to every
/// list-based check. That blindness is what made a coordinator whose terminal
/// was reaped look like a coordinator that was merely not idle: the ticker held
/// every notification with `no coordinator is idle long enough` and never said
/// anything (2026-11-18, t-0053). This is how to ask about that terminal by
/// name or address anyway.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TerminalFate {
    /// The name the record stores (core keeps the name when it restarts), else
    /// the address.
    pub pane_id: String,
    pub address: String,
    pub state: String,
    pub reason: String,
    pub pid: Option<u32>,
    pub foreground_pid: Option<u32>,
    pub foreground_name: String,
    pub foreground_args: Vec<String>,
    pub exit_code: Option<i32>,
    /// True when a program in the terminal has reported a status over OSC 7501.
    /// A shell never does, so this is what tells an agent's terminal from the
    /// bare prompt it falls back to.
    pub reported: bool,
    /// The program that reported it (`pi`, `claude`, …), empty when none did.
    pub status_app: String,
    /// Every label the terminal carries: how a pane says whose coordinator it is
    /// when the agent list cannot see it.
    pub labels: std::collections::BTreeMap<String, String>,
}

impl TerminalFate {
    pub fn live(&self) -> bool {
        self.state != "finished"
    }

    /// What ended it, in a few words this binary chose: `killed (pid 2515,
    /// exit 1)`, `exited`, or the bare state.
    pub fn why(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.reason.is_empty() {
            parts.push(self.reason.clone());
        }
        if let Some(pid) = self.pid {
            parts.push(format!("pid {pid}"));
        }
        if let Some(code) = self.exit_code {
            parts.push(format!("exit {code}"));
        }
        if parts.is_empty() {
            return if self.state.is_empty() { "no state reported".to_string() } else { self.state.clone() };
        }
        parts.join(", ")
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct TermForeground {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    argv: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct TermStatus {
    #[serde(default)]
    state: String,
    /// The program that reported the status (`pi`, `claude`, …): core's own
    /// word for what runs there, which is what `hp_kind` must say when that
    /// label went missing. `Option` because core can answer `null`.
    #[serde(default)]
    app: Option<String>,
    /// Optional status summary reported over OSC 7501 (e.g. `agy` API error
    /// details when `state == "error"`). `Option` because core can omit it or
    /// answer `null`.
    #[serde(default)]
    msg: Option<String>,
}

fn clean_status_msg(msg: Option<&str>) -> String {
    msg.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Term {
    /// The pane id the rest of the binary stores: the terminal's name, which
    /// survives a core restart, else its address.
    pub(crate) fn pane_id(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.address.clone())
    }
    pub(crate) fn label(&self, key: &str) -> String {
        self.labels.get(key).cloned().unwrap_or_default()
    }
    pub(crate) fn live(&self) -> bool {
        self.state != "finished"
    }
    fn cwd(&self) -> String {
        if self.cwd.is_empty() { self.last_cwd.clone().unwrap_or_default() } else { self.cwd.clone() }
    }
    fn foreground_cwd(&self) -> String {
        self.foreground_working_dir().map(str::to_string).unwrap_or_else(|| self.cwd())
    }
    pub(crate) fn foreground_working_dir(&self) -> Option<&str> {
        self.foreground
            .as_ref()
            .and_then(|fg| fg.cwd.as_deref())
            .filter(|cwd| !cwd.is_empty())
    }
}

fn is_remote_term(term: &Term) -> bool {
    is_remote_address(&term.address) || term.name.as_deref().is_some_and(is_remote_address)
}

fn term_cache_id(term: &Term) -> String {
    term.name
        .as_deref()
        .filter(|n| !n.is_empty())
        .unwrap_or(&term.address)
        .to_string()
}

fn parse_terminal_list_rpc(stdout: &str) -> Option<Vec<Term>> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(reply) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if reply.get("id").and_then(serde_json::Value::as_u64) != Some(1) {
            continue;
        }
        if reply.get("error").is_some_and(|e| !e.is_null()) {
            return None;
        }
        let terminals = reply.get("result")?.get("terminals")?.clone();
        return serde_json::from_value::<Vec<Term>>(terminals).ok();
    }
    None
}

/// The Space and tab a terminal sits in: hp's labels, else the app's copies.
pub(crate) fn space_and_tab(term: &Term) -> (String, String) {
    let space = [term.label(L_WS), term.label(L_APP_SPACE)].into_iter().find(|value| !value.is_empty()).unwrap_or_default();
    let tab = [term.label(L_TAB), term.label(L_APP_TAB)].into_iter().find(|value| !value.is_empty()).unwrap_or_default();
    (space, tab)
}

/// `hc` bound to one core session. Every call a project makes goes through this,
/// so a project always talks to the session it was opened in.
pub struct Core<'a> {
    bin: String,
    /// The `HC_SESSION` this call runs in (empty: the default one). Herdr 1 put
    /// a socket path here; a path is read as the default session, so records
    /// written before the port keep working.
    session: String,
    runner: &'a dyn Runner,
}

/// One session's view, held for the length of a ticker pass.
///
/// `hc ls` plus one `hc get` per terminal is how every listing here is built,
/// and a tick used to ask for the same listing again and again — `keep_names`
/// twice per coordinator, the Space names, the empty-Space sweep three times —
/// so most of a 25-second round was spent re-reading a view that had not
/// changed (2026-11-23, t-0091). A pass turns this on ([`begin`]); everything
/// else in the binary, one-shot commands included, reads the session as it is at
/// that moment and never touches it.
///
/// The view is only as good as its invalidations: a write that changes a pane's
/// labels patches the entry, and anything that can add, end or re-state a
/// terminal drops the whole thing ([`forget`]).
pub mod view {
    use super::Term;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Held {
        ids: BTreeMap<String, Vec<String>>,
        terms: BTreeMap<(String, String), Term>,
    }

    thread_local! {
        /// Thread-local, not global: the ticker is one thread, and a test
        /// binary runs its scenarios side by side — a shared cache keyed by
        /// session would let one test's fake core answer another's calls.
        static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
    }

    /// Runs `f` against the held view, when there is one.
    fn with<R>(f: impl FnOnce(&mut Held) -> R) -> Option<R> {
        HELD.with(|held| held.borrow_mut().as_mut().map(f))
    }

    /// Starts a pass: an empty view, held until [`end`].
    pub fn begin() {
        HELD.with(|held| *held.borrow_mut() = Some(Held::default()));
    }

    /// Ends it: the next read goes to core.
    pub fn end() {
        HELD.with(|held| *held.borrow_mut() = None);
    }

    /// Drops every held answer but keeps the pass open: called after a write
    /// that could change what core lists (a start, a close, a new tab).
    pub fn forget() {
        with(|view| {
            view.ids.clear();
            view.terms.clear();
        });
    }

    /// Drops only one pane's cached terminal record, keeping the session's
    /// terminal list and every other pane's record intact. Called after
    /// `send`, `keys`, or `interrupt`, which may change that pane's state
    /// without adding or removing terminals.
    pub fn forget_pane(session: &str, pane: &str) {
        with(|view| {
            view.terms.remove(&(session.to_string(), pane.to_string()));
            view.terms.retain(|(s, _), term| {
                s != session || (term.name.as_deref() != Some(pane) && term.address != pane)
            });
        });
    }

    pub(super) fn ids(session: &str) -> Option<Vec<String>> {
        with(|view| view.ids.get(session).cloned()).flatten()
    }

    pub(super) fn put_ids(session: &str, ids: &[String]) {
        with(|view| {
            view.ids.insert(session.to_string(), ids.to_vec());
        });
    }

    pub(super) fn term(session: &str, pane: &str) -> Option<Term> {
        with(|view| view.terms.get(&(session.to_string(), pane.to_string())).cloned()).flatten()
    }

    pub(super) fn put_term(session: &str, pane: &str, term: &Term) {
        with(|view| {
            view.terms.insert((session.to_string(), pane.to_string()), term.clone());
        });
    }

    /// A label write, patched into the held view: the labels are the whole
    /// change, so the next `terminals()` sees them without another `hc get`.
    pub(super) fn relabel(session: &str, pane: &str, pairs: &[(&str, &str)]) {
        with(|view| {
            for ((s, key_pane), term) in view.terms.iter_mut() {
                if s != session {
                    continue;
                }
                if key_pane == pane || term.name.as_deref() == Some(pane) || term.address == pane {
                    for (key, value) in pairs {
                        if value.is_empty() {
                            term.labels.remove(*key);
                        } else {
                            term.labels.insert((*key).to_string(), (*value).to_string());
                        }
                    }
                }
            }
        });
    }
}

/// A recorded socket path from Herdr 1 means "the default session" here.
pub fn session_key(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() || raw == "-" || raw.contains('/') || raw.ends_with(".sock") {
        String::new()
    } else {
        raw.to_string()
    }
}

/// Acquires a per-terminal advisory file lock so concurrent `hp` invocations in
/// the same pane (for example a coordinator and a same-pane subagent racing on
/// first-write `hp_session`) serialize their `hc get` -> check -> `hc label`
/// sequence. Best-effort: returns `None` if the lock directory cannot be created
/// or locked.
fn acquire_session_sync_lock(root: &std::path::Path, session: &str, terminal: &str) -> Option<std::fs::File> {
    let dir = root.join(".session-sync");
    std::fs::create_dir_all(&dir).ok()?;
    let sanitize = |s: &str| -> String {
        let cleaned: String = s
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        if cleaned.is_empty() { "default".into() } else { cleaned }
    };
    let path = dir.join(format!("{}-{}.lock", sanitize(&session_key(session)), sanitize(terminal)));
    let file = std::fs::File::options().create(true).truncate(false).write(true).open(path).ok()?;
    file.lock().ok()?;
    Some(file)
}

fn valid_native_id(kind: &str, id: &str) -> bool {
    match kind {
        "agy" => crate::agents::is_agy_session_id(id),
        "codex" => crate::agents::is_uuid(id),
        "pi" => crate::agents::is_uuid(id) || (id.len() == 15 && crate::agents::is_minted_session(id)
            && id[3..].bytes().all(|byte| byte.is_ascii_hexdigit())),
        _ => false,
    }
}

/// Store the session of the coordinator that first reported it. Managed thread
/// sessions need only the pane label and are archived by profile switch.
fn persist_synced_session(root: &std::path::Path, term: &Term, kind: &str, session_id: &str) {
    let project_slug = term.label(crate::labels::PROJECT_TOKEN);
    if project_slug.is_empty() {
        return;
    }
    let Ok(project) = crate::project::Project::load(root, &project_slug) else {
        return;
    };
    let Ok(_lock) = project.lock() else {
        return;
    };
    let pane_id = term.pane_id();
    let lane_id = term.label(crate::lanes::TOKEN);
    if lane_id.is_empty() && crate::names::is_thread_name(&project_slug, &term.label(L_AGENT)) {
        // Thread sessions are captured in the pane label; they do not own a
        // coordinator record.
        return;
    }
    let now = crate::project::now();
    if let Some(mut registry) = crate::lanes::Registry::load(&project) {
        let mut changed = false;
        let target = if !lane_id.is_empty() {
            registry.lanes.iter_mut().find(|l| l.id == lane_id && l.is_open())
        } else {
            registry.lanes.iter_mut().find(|l| l.is_open() && l.pane_id == pane_id)
        };
        if let Some(lane) = target
            && (lane.pane_id.is_empty() || lane.pane_id == pane_id)
            && (lane.pane_id != pane_id || lane.agent_session != session_id || lane.agent_session_kind != kind)
            && (kind == "pi" || !(lane.agent_session_kind == kind && valid_native_id(kind, &lane.agent_session)))
        {
            lane.pane_id = pane_id.clone();
            lane.agent_session = session_id.to_string();
            lane.agent_session_kind = kind.to_string();
            lane.last_active = now.clone();
            changed = true;
        }
        if changed {
            let _ = registry.save(&project);
        }
    }
    let is_default_lane = lane_id.is_empty() || crate::lanes::writes_default_record(&project, &lane_id);
    if is_default_lane {
        let _ = project.update_coordinator_locked(|record| {
            if record.pane_id == pane_id
                && (kind == "pi" || !(record.agent_session_kind == kind && valid_native_id(kind, &record.agent_session)))
            {
                record.agent_session = session_id.to_string();
                record.agent_session_kind = kind.to_string();
                if record.agent.is_empty() {
                    record.agent = kind.to_string();
                }
            }
        });
    }
}

/// Mirror a harness's native ID from its tool environment onto its managed
/// terminal. The reported harness must match, including when another harness's
/// environment was inherited. First-write wins to protect against subagents.
pub(crate) fn sync_native_session(ctx: &crate::paths::Ctx) -> bool {
    let Some(terminal) = ctx.env.this_terminal() else {
        return false;
    };
    let candidates = [
        ("agy", ctx.env.agy_conversation_id()),
        ("pi", ctx.env.var("PI_SESSION_ID")),
        ("codex", ctx.env.var("CODEX_THREAD_ID")),
    ];
    if !candidates.iter().any(|(kind, id)| id.is_some_and(|id| valid_native_id(kind, id))) {
        return false;
    }
    let _sync_lock = acquire_session_sync_lock(&ctx.root, ctx.env.this_session(), terminal);
    let herdr = Core::new(ctx.env.hc_bin(), ctx.env.this_session(), ctx.runner);
    match herdr.sync_session_label_inner(terminal, &candidates) {
        Ok(Some((term, kind, id))) => {
            persist_synced_session(&ctx.root, &term, kind, id);
            true
        }
        _ => false,
    }
}

#[cfg(test)]
fn sync_agy_session(ctx: &crate::paths::Ctx) -> bool {
    sync_native_session(ctx)
}

impl<'a> Core<'a> {
    pub fn new(bin: impl Into<String>, session: impl std::fmt::Display, runner: &'a dyn Runner) -> Self {
        let raw = session.to_string();
        Core {
            bin: bin.into(),
            session: session_key(&raw),
            runner,
        }
    }

    /// The core this call reaches: `HC_SESSION` is either set to the session
    /// this project recorded or removed, so the caller's value never competes.
    /// When targeting an explicit session, inherited `HC_SOCKET` is also
    /// removed because `herdr-core` prioritizes `HC_SOCKET` over `HC_SESSION`;
    /// when no session is targeted, any explicit custom `HC_SOCKET` is kept.
    /// `HC_TERMINAL_SOCKET` and `HC_SCOPE` are intentionally preserved.
    pub fn cmd(&self, timeout: Duration) -> Cmd {
        let mut cmd = Cmd::new(&self.bin, timeout);
        cmd = if self.session.is_empty() {
            cmd.env_remove("HC_SESSION")
        } else {
            cmd.env("HC_SESSION", &self.session).env_remove("HC_SOCKET")
        };
        cmd
    }

    /// True when the core answers.
    pub fn reachable(&self) -> bool {
        self.runner
            .run(&self.cmd(CALL_TIMEOUT).args(["server", "status"]))
            .map(|out| out.success())
            .unwrap_or(false)
    }

    /// Runs one `hc` command and returns its JSON result.
    fn json(&self, args: &[&str], timeout: Duration) -> Result<serde_json::Value, CoreError> {
        let cmd = self.cmd(timeout).arg("--json").args(args.iter().copied());
        // Omit the body of a send from diagnostics. A switch handoff can
        // contain excerpts of a private conversation.
        let command = || if args.first() == Some(&"send") { "send".into() } else { args.join(" ") };
        let out = self.runner.run(&cmd).map_err(|e| CoreError {
            code: "unreachable".into(),
            message: format!("{e:#}"),
        })?;
        if out.timed_out {
            return Err(CoreError { code: "timeout".into(), message: format!("`hc {}` timed out", command()) });
        }
        if out.success() {
            let text = out.stdout.trim();
            if text.is_empty() {
                return Ok(serde_json::Value::Null);
            }
            return serde_json::from_str(text).map_err(|e| CoreError {
                code: "failed".into(),
                message: format!("`hc {}` reply did not parse: {e}", command()),
            });
        }
        // `hc` prints one JSON object with `error` on stderr when asked for JSON.
        let body = serde_json::from_str::<serde_json::Value>(out.stderr.trim()).ok();
        if let Some(error) = body.as_ref().and_then(|b| b.get("error")) {
            let kind = error["kind"].as_str().unwrap_or("failed").to_string();
            let code = match kind.as_str() {
                // core says `blocked`: the program is waiting for a person.
                "blocked" => "agent_blocked".to_string(),
                "not_found" | "unknown_terminal" => "pane_not_found".to_string(),
                _ => kind,
            };
            let message = error["message"].as_str().unwrap_or("").to_string();
            let hint = error["hint"].as_str().unwrap_or("");
            let message = if hint.is_empty() { message } else { format!("{message} ({hint})") };
            return Err(CoreError { code, message });
        }
        Err(CoreError { code: "failed".into(), message: format!("`hc {}`: {}", command(), out.error_text()) })
    }

    /// Every live local terminal of this session, with its labels.
    ///
    /// Uses a single JSON-RPC 2.0 `terminal.list` call over `hc connect`
    /// (which returns full `Public(Terminal)` records including `labels`) and
    /// populates `view` when a pass is active. Falls back cleanly to the
    /// legacy `hc --json ls` + `hc --json get <id>` loop only when
    /// `hc connect` is unsupported or fails (e.g. older mocks or scripted
    /// test runners).
    fn terminals(&self) -> Result<Vec<Term>, CoreError> {
        if let Some(ids) = view::ids(&self.session) {
            let mut out = Vec::new();
            for id in ids {
                if let Ok(term) = self.term(&id)
                    && term.live()
                    && !is_remote_term(&term)
                {
                    out.push(term);
                }
            }
            return Ok(out);
        }

        match self.list_terminals_rpc() {
            Ok(Some(terms)) => {
                let mut ids = Vec::with_capacity(terms.len());
                let mut out = Vec::with_capacity(terms.len());
                for term in terms {
                    if !term.live() || is_remote_term(&term) {
                        continue;
                    }
                    let id = term_cache_id(&term);
                    if id.is_empty() {
                        continue;
                    }
                    view::put_term(&self.session, &id, &term);
                    ids.push(id);
                    out.push(term);
                }
                view::put_ids(&self.session, &ids);
                Ok(out)
            }
            Ok(None) => self.terminals_legacy(),
            Err(err) => Err(err),
        }
    }

    /// Legacy `hc --json ls` + N × `hc --json get <id>` listing used when
    /// `hc connect` is unavailable or unsupported by a test mock.
    fn terminals_legacy(&self) -> Result<Vec<Term>, CoreError> {
        let ids = self.row_ids()?;
        view::put_ids(&self.session, &ids);
        let mut out = Vec::new();
        for id in ids {
            if let Ok(term) = self.term(&id)
                && term.live()
                && !is_remote_term(&term)
            {
                out.push(term);
            }
        }
        Ok(out)
    }

    /// Runs a single JSON-RPC 2.0 `terminal.list` request over `hc connect`.
    ///
    /// Returns:
    /// - `Ok(Some(terms))` when `hc connect` succeeded and returned a valid
    ///   `terminal.list` result.
    /// - `Ok(None)` when `hc connect` is unsupported or returned a non-zero
    ///   exit / invalid JSON-RPC reply so the caller falls back to `ls` + `get`.
    /// - `Err(CoreError { code: "timeout", .. })` when `hc connect` timed out
    ///   (avoids paying a second timeout on fallback).
    fn list_terminals_rpc(&self) -> Result<Option<Vec<Term>>, CoreError> {
        const REQUEST: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"terminal.list\",\"params\":{}}\n";
        let mut cmd = self.cmd(CALL_TIMEOUT).arg("connect");
        if !self.session.is_empty() {
            cmd = cmd.args(["--session", &self.session]);
        }
        cmd.stdin = Some(REQUEST.to_string());
        let out = match self.runner.run(&cmd) {
            Ok(out) => out,
            Err(_) => return Ok(None),
        };
        if out.timed_out {
            return Err(CoreError {
                code: "timeout".into(),
                message: "`hc connect` timed out".into(),
            });
        }
        if !out.success() {
            return Ok(None);
        }
        Ok(parse_terminal_list_rpc(&out.stdout))
    }

    /// The local terminal ids `hc ls` lists for this session, in its order.
    /// Remote peer terminals (`machine/tN`, containing `'/'`) are skipped so
    /// slow or disconnected remote machines never stall local ticks or pollute
    /// Space ownership checks.
    fn row_ids(&self) -> Result<Vec<String>, CoreError> {
        let result = self.json(&["ls"], CALL_TIMEOUT)?;
        let rows = result["terminals"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::new();
        for row in rows {
            let address = row["address"].as_str().unwrap_or_default();
            let name = row["name"].as_str().filter(|n| !n.is_empty());
            if is_remote_address(address) || name.is_some_and(is_remote_address) {
                continue;
            }
            let id = name.unwrap_or(address);
            if !id.is_empty() {
                out.push(id.to_string());
            }
        }
        Ok(out)
    }

    fn term(&self, pane: &str) -> Result<Term, CoreError> {
        if let Some(term) = view::term(&self.session, pane) {
            return Ok(term);
        }
        let term = self.fresh_terminal(pane)?;
        view::put_term(&self.session, pane, &term);
        Ok(term)
    }

    pub(crate) fn fresh_terminal(&self, address: &str) -> Result<Term, CoreError> {
        self.fresh_terminal_with_timeout(address, CALL_TIMEOUT)
    }

    pub(crate) fn fresh_terminal_with_timeout(
        &self, address: &str, timeout: Duration,
    ) -> Result<Term, CoreError> {
        let result = self.json(&["get", address], timeout)?;
        serde_json::from_value(result).map_err(|e| CoreError {
            code: "failed".into(),
            message: format!("`hc get {address}` reply changed: {e}"),
        })
    }

    /// Uncached inventory for lifecycle decisions, including visible peer terminals
    /// because their lifetime can depend on a local terminal.
    pub(crate) fn close_inventory(&self) -> Result<Vec<Term>, CoreError> {
        if let Some(terms) = self.list_terminals_rpc()? {
            if terms.iter().any(|term| term.address.is_empty()) {
                return Err(CoreError { code: "failed".into(), message: "core returned a terminal without an address".into() });
            }
            return Ok(terms.into_iter().filter(Term::live).collect());
        }
        let result = self.json(&["ls"], CALL_TIMEOUT)?;
        let rows = result["terminals"].as_array().ok_or_else(|| CoreError {
            code: "failed".into(),
            message: "`hc ls` did not return a terminal list".into(),
        })?;
        let mut terms = Vec::new();
        for row in rows {
            let address = row["address"].as_str().filter(|address| !address.is_empty()).ok_or_else(|| CoreError {
                code: "failed".into(),
                message: "`hc ls` returned a terminal without an address".into(),
            })?;
            match self.fresh_terminal(address) {
                Ok(term) if term.live() => terms.push(term),
                Ok(_) => {}
                Err(error) if error.code == "pane_not_found" => {}
                Err(error) => return Err(error),
            }
        }
        Ok(terms)
    }

    pub(crate) fn kill_terminal(&self, address: &str) -> Result<(), CoreError> {
        let result = self.json(&["kill", address], CALL_TIMEOUT);
        view::forget();
        match result {
            Ok(_) => {}
            Err(error) if error.code == "pane_not_found" => return Ok(()),
            Err(error) => return Err(error),
        }
        let deadline = std::time::Instant::now() + END_WAIT;
        loop {
            match self.fresh_terminal(address) {
                Ok(term) if !term.live() => break,
                Err(error) if error.code == "pane_not_found" => break,
                Ok(_) if std::time::Instant::now() >= deadline => break,
                Err(_) => break,
                Ok(_) => std::thread::sleep(END_POLL),
            }
        }
        view::forget();
        Ok(())
    }

    fn label(&self, pane: &str, pairs: &[(&str, &str)]) -> Result<(), CoreError> {
        let args: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut all: Vec<&str> = vec!["label", pane];
        all.extend(args.iter().map(String::as_str));
        self.json(&all, CALL_TIMEOUT).map(|_| ())?;
        view::relabel(&self.session, pane, pairs);
        Ok(())
    }

    /// Writes labels onto a terminal. Herdr 1's token reports are labels here:
    /// the same names (`hp_project`, `hp_lane`), no TTL.
    pub fn set_labels(&self, pane: &str, pairs: &[(String, String)]) -> Result<(), CoreError> {
        if pairs.is_empty() || pane.is_empty() {
            return Ok(());
        }
        let refs: Vec<(&str, &str)> = pairs.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
        self.label(pane, &refs)
    }

    /// Removes labels from a terminal, in one call.
    pub fn clear_labels(&self, pane: &str, keys: &[&str]) -> Result<(), CoreError> {
        if keys.is_empty() || pane.is_empty() {
            return Ok(());
        }
        let pairs: Vec<(&str, &str)> = keys.iter().map(|key| (*key, "")).collect();
        self.label(pane, &pairs)
    }

    /// Compare and write a native ID for a managed terminal.
    #[cfg(test)]
    pub fn sync_session_label(&self, pane: &str, session_id: &str) -> Result<bool, CoreError> {
        Ok(self.sync_session_label_inner(pane, &[("agy", Some(session_id))])?.is_some())
    }

    fn sync_session_label_inner<'s>(
        &self, pane: &str, candidates: &[(&'s str, Option<&'s str>)],
    ) -> Result<Option<(Term, &'s str, &'s str)>, CoreError> {
        let pane = pane.trim();
        if pane.is_empty() {
            return Ok(None);
        }
        // Always fetch a fresh terminal snapshot rather than trusting the
        // in-process view cache so CAS checks see any concurrent writer.
        let result = self.json(&["get", pane], SESSION_SYNC_TIMEOUT)?;
        let current: Term = serde_json::from_value(result).map_err(|e| CoreError {
            code: "failed".into(),
            message: format!("`hc get {pane}` reply changed: {e}"),
        })?;
        view::put_term(&self.session, pane, &current);
        let kind_label = current.label(L_KIND);
        let raw_kind = if !kind_label.is_empty() {
            kind_label.as_str()
        } else {
            current.status.as_ref().and_then(|s| s.app.as_deref()).unwrap_or("")
        };
        let kind = crate::agents::canonical_kind(raw_kind);
        let reported = current.status.as_ref().and_then(|s| s.app.as_deref()).map(crate::agents::canonical_kind);
        if !current.live() || (current.reported && reported.is_some_and(|reported| reported != kind)) {
            return Ok(None);
        }
        let Some((kind, session_id)) = candidates.iter().find_map(|(candidate, id)| {
            id.map(str::trim).filter(|id| *candidate == kind && valid_native_id(kind, id)).map(|id| (*candidate, id))
        }) else { return Ok(None) };
        let name = current.label(L_AGENT);
        let slug = current.label(crate::labels::PROJECT_TOKEN);
        let is_managed = name.starts_with("hpc-") || !current.label(crate::lanes::TOKEN).is_empty()
            || (!slug.is_empty() && crate::names::is_thread_name(&slug, &name));
        if !is_managed {
            return Ok(None);
        }
        let existing = current.label(L_SESSION);
        // First-write wins for harnesses that can run in-pane subagents (agy,
        // codex). Pi has no in-pane subagents and dynamically rotates
        // `PI_SESSION_ID` on `/new` or `/resume` inside the same pane, so allow
        // updating `hp_session` when Pi reports a different valid session ID.
        if existing == session_id || (kind != "pi" && valid_native_id(kind, &existing)) {
            return Ok(None);
        }
        let pair = format!("{L_SESSION}={session_id}");
        self.json(&["label", pane, &pair], SESSION_SYNC_TIMEOUT).map(|_| ())?;
        view::relabel(&self.session, pane, &[(L_SESSION, session_id)]);
        let pane_id = current.pane_id();
        if !pane_id.is_empty() && pane_id != pane {
            view::relabel(&self.session, &pane_id, &[(L_SESSION, session_id)]);
        }
        Ok(Some((current, kind, session_id)))
    }

    /// Reads one terminal directly and returns an `Agent` when it is either
    /// already labeled with `hp_agent` or is a live terminal natively reporting
    /// a known harness via OSC 7501 (`reported: true`, `status.app` maps to a
    /// known harness such as `antigravity` -> `agy`).
    ///
    /// Scoped to explicit adoption paths (`hp lane adopt`) so `agent_list()`
    /// continues to ignore unrelated standalone terminals.
    pub fn terminal_agent(&self, target: &str) -> Result<Option<Agent>, CoreError> {
        let result = self.json(&["get", target], CALL_TIMEOUT)?;
        let term: Term = serde_json::from_value(result).map_err(|e| CoreError {
            code: "failed".into(),
            message: format!("`hc get {target}` reply changed: {e}"),
        })?;
        if !term.live() {
            return Ok(None);
        }
        if !term.label(L_AGENT).is_empty() {
            return Ok(Some(Self::term_to_agent(&term)));
        }
        if !term.reported {
            return Ok(None);
        }
        let raw_kind = {
            let kind_label = term.label(L_KIND);
            if !kind_label.is_empty() {
                kind_label
            } else {
                term.status.as_ref().and_then(|s| s.app.clone()).unwrap_or_default()
            }
        };
        let kind = crate::agents::canonical_kind(&raw_kind);
        if !crate::agents::is_kind(kind) {
            return Ok(None);
        }
        let mut agent = Self::term_to_agent(&term);
        agent.agent = kind.to_string();
        Ok(Some(agent))
    }

    pub(crate) fn term_to_pane(t: &Term) -> Pane {
        Pane {
            pane_id: t.pane_id(),
            tab_id: t.label(L_TAB),
            workspace_id: t.label(L_WS),
            cwd: t.cwd(),
            foreground_cwd: t.foreground_cwd(),
            terminal_id: t.address.clone(),
            tokens: t.labels.clone(),
        }
    }

    pub(crate) fn term_to_agent(t: &Term) -> Agent {
        let status = t.status.clone().unwrap_or_default();
        Agent {
            pane_id: t.pane_id(),
            tab_id: t.label(L_TAB),
            workspace_id: t.label(L_WS),
            name: t.label(L_AGENT),
            agent: crate::agents::canonical_kind(&t.label(L_KIND)).to_string(),
            agent_status: if t.reported { status.state.clone() } else { String::new() },
            agent_status_msg: if t.reported { clean_status_msg(status.msg.as_deref()) } else { String::new() },
            cwd: t.cwd(),
            foreground_cwd: t.foreground_cwd(),
            terminal_id: t.address.clone(),
            state_change_seq: t.turn,
            status_ms: if t.reported { t.status_ms } else { None },
            agent_session: {
                let value = t.label(L_SESSION);
                (!value.is_empty()).then_some(AgentSession { value })
            },
            interactive_ready: t.reported,
            tokens: t.labels.clone(),
        }
    }

    /// Reads both the agent and pane lists from a single `terminals()` pass,
    /// so one-shot CLI callers do not pay for `hc ls` + `hc get` twice.
    pub fn lists(&self) -> Result<(Vec<Agent>, Vec<Pane>), CoreError> {
        let terms = self.terminals()?;
        let agents = terms
            .iter()
            .filter(|t| !t.label(L_AGENT).is_empty())
            .map(Self::term_to_agent)
            .collect();
        let panes = terms.iter().map(Self::term_to_pane).collect();
        Ok((agents, panes))
    }

    pub fn pane_list(&self) -> Result<Vec<Pane>, CoreError> {
        Ok(self.terminals()?.iter().map(Self::term_to_pane).collect())
    }

    pub fn agent_list(&self) -> Result<Vec<Agent>, CoreError> {
        Ok(self
            .terminals()?
            .iter()
            .filter(|t| !t.label(L_AGENT).is_empty())
            .map(Self::term_to_agent)
            .collect())
    }

    pub fn workspace_list(&self) -> Result<Vec<Workspace>, CoreError> {
        let mut out: Vec<Workspace> = Vec::new();
        // The `hp_worktree` label of every terminal, per Space: one Space holds
        // a single worktree only when every terminal in it names that same one.
        let mut worktrees: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for term in self.terminals()? {
            let id = term.label(L_WS);
            if id.is_empty() {
                continue;
            }
            worktrees.entry(id.clone()).or_default().push(term.label(L_WORKTREE));
            let label = term.label(L_WS_LABEL);
            match out.iter_mut().find(|w| w.workspace_id == id) {
                Some(space) => {
                    space.pane_count += 1;
                    // Any terminal of the Space that names it will do, not only
                    // the first one core happens to list: a Space the app made
                    // can hold terminals started by `tab_create`, which does not
                    // rewrite the label on the others (t-0062).
                    if space.label.is_empty() {
                        space.label = label;
                    }
                }
                None => out.push(Workspace { workspace_id: id, label, pane_count: 1, worktree: None }),
            }
        }
        // A Space is a worktree Space only when **every** terminal in it names
        // the same worktree. Every thread of a project now shares one Space
        // (`docs/thread-space.md`), so a Space holds many worktrees at once, and
        // reading that as "this Space is one worktree" would let the cleanup
        // code treat the shared Space as a repository's own.
        for space in out.iter_mut() {
            let paths = worktrees.get(&space.workspace_id).cloned().unwrap_or_default();
            let first = paths.first().cloned().unwrap_or_default();
            if !first.is_empty() && paths.iter().all(|path| path == &first) {
                space.worktree = Some(first);
            }
        }
        Ok(out)
    }

    /// True when nothing runs in the pane: no program there reports a status.
    pub fn pane_idle_shell(&self, pane: &str) -> bool {
        match self.term(pane) {
            Ok(term) => !term.reported,
            Err(_) => false,
        }
    }

    fn created(&self, pane: &Term) -> Created {
        Created {
            workspace_id: pane.label(L_WS),
            tab_id: pane.label(L_TAB),
            pane_id: pane.pane_id(),
        }
    }

    /// Starts a terminal and returns it once core lists it.
    fn start(&self, name: &str, cwd: &Path, labels: &[(&str, &str)], argv: &[String]) -> Result<Term, CoreError> {
        let cwd_text = cwd.to_string_lossy().into_owned();
        let mut args: Vec<String> = vec![
            "run".into(),
            "--bg".into(),
            "--keep".into(),
            "--no-parent".into(),
            "--name".into(),
            name.to_string(),
            "--cwd".into(),
            cwd_text,
        ];
        for (key, value) in labels {
            args.push("--label".into());
            args.push(format!("{key}={value}"));
        }
        args.extend(argv.iter().cloned());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = self.json(&refs, Duration::from_secs(20))?;
        // A terminal that did not exist a moment ago: the held view is wrong
        // about the set of terminals now.
        view::forget();
        // `hc run` answers with the short row `hc ls` prints; the labels it was
        // given come back only from `hc get`.
        let id = result["name"].as_str().filter(|n| !n.is_empty()).or_else(|| result["address"].as_str()).unwrap_or_default();
        if id.is_empty() {
            return Err(CoreError { code: "failed".into(), message: "`hc run` reply has no terminal".into() });
        }
        self.term(id)
    }

    /// A Space in `cwd`: named `label`, and its tab named `tab_label` — a
    /// project's Space holds the `coordinator` tab, a thread's Space the
    /// thread's id (`labels::thread_tab_label`) — so the core label and the
    /// app's tab agree.
    pub fn workspace_create(&self, cwd: &Path, label: &str, tab_label: &str) -> Result<Created, CoreError> {
        self.workspace_create_with_labels(cwd, label, tab_label, &[])
    }

    /// Adds the caller's labels to the first layout-label write. The app
    /// publishes the layout before it returns the terminal address.
    pub(crate) fn workspace_create_with_labels(&self, cwd: &Path, label: &str, tab_label: &str, labels: &[(&str, &str)]) -> Result<Created, CoreError> {
        let dir = cwd.to_string_lossy().into_owned();
        // A person who works in the Herdr app sees the project as a real Space
        // and shared `tb...` tab in herdr-core's layout document, with an
        // unnamed terminal (`term.name = None`, address `tN`) carrying
        // `herdr.space` and `herdr.tab` so both desktop and iOS Herdr App show
        // the tab name (`c-1`, `t-0694`) instead of a headless `hp-...` name.
        if crate::app::running(self.runner)
            && let Some(placed) = crate::app::space_new_with_tab(self.runner, label, &dir, tab_label)
        {
            view::forget();
            let mut pairs = vec![
                (L_WS, placed.space.as_str()),
                (L_WS_LABEL, label),
                (L_TAB, placed.tab.as_str()),
                (L_TAB_LABEL, tab_label),
            ];
            pairs.extend_from_slice(labels);
            self.label(&placed.terminal, &pairs)?;
            return Ok(Created {
                workspace_id: placed.space,
                tab_id: placed.tab,
                pane_id: placed.terminal,
            });
        }
        let ws = self.next_id("hpw", label)?;
        let tab = format!("{ws}-t");
        let name = self.next_name(label)?;
        let mut pairs = vec![(L_WS, ws.as_str()), (L_WS_LABEL, label), (L_TAB, tab.as_str()), (L_TAB_LABEL, tab_label)];
        pairs.extend_from_slice(labels);
        let term = self.start(&name, cwd, &pairs, &[])?;
        Ok(self.created(&term))
    }

    pub fn tab_create(&self, workspace: &str, cwd: &Path, label: &str) -> Result<Created, CoreError> {
        self.tab_create_with_labels(workspace, cwd, label, &[])
    }

    /// Adds the caller's labels to the first layout-label write, as for a new Space.
    pub(crate) fn tab_create_with_labels(&self, workspace: &str, cwd: &Path, label: &str, labels: &[(&str, &str)]) -> Result<Created, CoreError> {
        // The Space's own name, as the other terminals of it carry it: every
        // terminal has to say it, or `workspace_list` reads the Space under an
        // empty label as soon as it lists one of ours first (t-0062).
        let existing = self.terminals()?;
        let mut ws_label = existing
            .iter()
            .find(|t| t.label(L_WS) == workspace && !t.label(L_WS_LABEL).is_empty())
            .map(|t| t.label(L_WS_LABEL))
            .unwrap_or_default();
        if is_app_space(workspace)
            && crate::app::running(self.runner)
            && let Some(placed) = crate::app::tab_new(self.runner, workspace, label, &cwd.to_string_lossy())
        {
            view::forget();
            if ws_label.is_empty() {
                ws_label = crate::app::space_name(self.runner, &placed.space).unwrap_or_default();
            }
            let mut pairs = vec![
                (L_WS, placed.space.as_str()),
                (L_TAB, placed.tab.as_str()),
                (L_TAB_LABEL, label),
            ];
            if !ws_label.is_empty() {
                pairs.push((L_WS_LABEL, ws_label.as_str()));
            }
            pairs.extend_from_slice(labels);
            self.label(&placed.terminal, &pairs)?;
            return Ok(Created {
                workspace_id: placed.space,
                tab_id: placed.tab,
                pane_id: placed.terminal,
            });
        }
        let tab = format!("{}-{}", workspace, suffix());
        let name = self.next_name(label)?;
        let mut pairs = vec![(L_WS, workspace), (L_WS_LABEL, ws_label.as_str()), (L_TAB, tab.as_str()), (L_TAB_LABEL, label)];
        pairs.extend_from_slice(labels);
        let term = self.start(&name, cwd, &pairs, &[])?;
        Ok(self.created(&term))
    }

    /// Creates a real git worktree under `~/.herdr/worktrees/<repo>/<branch>`,
    /// the path Herdr 1 used, so a restored thread record still names it. Only
    /// the folder and the branch: where its tab goes is the caller's decision
    /// (`threads::place`), because every thread of a project shares one Space
    /// (`docs/thread-space.md`).
    pub fn worktree_add(&self, repo: &str, branch: &str, base: &str) -> Result<String, CoreError> {
        let path = worktree_path(repo, branch)?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let path_text = path.to_string_lossy().into_owned();
        let git = |args: &[&str]| -> Result<(), CoreError> {
            let out = self.runner.run(&Cmd::new("git", Duration::from_secs(60)).arg("-C").arg(repo).args(args.iter().copied())).map_err(
                |e| CoreError { code: "failed".into(), message: format!("{e:#}") },
            )?;
            if out.success() {
                Ok(())
            } else {
                Err(CoreError { code: "failed".into(), message: out.error_text() })
            }
        };
        let base = if base.is_empty() { "HEAD" } else { base };
        if git(&["worktree", "add", "-b", branch, &path_text, base]).is_err() {
            // The branch may already exist: reuse it instead of failing.
            git(&["worktree", "add", &path_text, branch])?;
        }
        Ok(path_text)
    }

    /// Marks a pane as the one working in the worktree at `path`: the label the
    /// cleanup reads to know which worktree that pane, and not another one in the
    /// same Space, is standing in (`Core::worktree_remove`).
    #[cfg(test)]
    pub fn worktree_mark(&self, pane: &str, path: &str) -> Result<(), CoreError> {
        self.label(pane, &[(L_WORKTREE, path)])
    }

    /// Removes the worktree **the pane at `pane` stands in**, by the
    /// `hp_worktree` label on it. Never passes `--force`: git refuses a dirty
    /// worktree and that refusal is reported unchanged.
    ///
    /// Keyed on the pane, not on a Space: a project's threads share one Space
    /// (`docs/thread-space.md`), so a Space holds many worktrees at once and
    /// picking "the Space's worktree" would remove one thread's folder while
    /// cleaning up another's.
    pub fn worktree_remove(&self, pane: &str) -> Result<(), CoreError> {
        let path = self.term(pane).map_err(|_| CoreError { code: "pane_not_found".into(), message: format!("no terminal {pane}") })?.label(L_WORKTREE);
        if path.is_empty() {
            return Err(CoreError { code: "worktree_not_found".into(), message: format!("pane {pane} is not in a worktree") });
        }
        let out = self
            .runner
            .run(&Cmd::new("git", Duration::from_secs(60)).arg("-C").arg(&path).args(["worktree", "remove", &path]))
            .map_err(|e| CoreError { code: "failed".into(), message: format!("{e:#}") })?;
        if out.success() {
            return Ok(());
        }
        let text = out.error_text();
        let code = if text.contains("modified or untracked") { "dirty_worktree_requires_force" } else { "failed" };
        Err(CoreError { code: code.into(), message: text })
    }

    /// One terminal as core has it, live or **finished**. `Err` only when core
    /// does not know the id at all (it was removed, or belongs to another
    /// session); a finished one answers normally, which is the whole point.
    pub fn terminal_fate(&self, pane: &str) -> Result<TerminalFate, CoreError> {
        Ok(Self::term_to_fate(&self.term(pane)?))
    }

    pub(crate) fn term_to_fate(term: &Term) -> TerminalFate {
        let status = term.status.clone().unwrap_or_default();
        TerminalFate {
            pane_id: term.pane_id(),
            address: term.address.clone(),
            state: term.state.clone(),
            reason: term.reason.clone().unwrap_or_default(),
            pid: term.pid,
            foreground_pid: term.foreground.as_ref().and_then(|f| f.pid),
            foreground_name: term.foreground.as_ref().map(|f| f.name.clone()).unwrap_or_default(),
            foreground_args: term.foreground.as_ref().map(|f| f.argv.clone()).unwrap_or_default(),
            exit_code: term.exit_code,
            reported: term.reported,
            status_app: if term.reported {
                status.app.as_deref().map(crate::agents::canonical_kind).unwrap_or_default().to_string()
            } else {
                String::new()
            },
            labels: term.labels.clone(),
        }
    }

    /// One pane as this binary sees panes, or an error when it is not live.
    pub fn pane_get(&self, pane: &str) -> Result<Pane, CoreError> {
        Ok(Self::term_to_pane(&self.term(pane)?))
    }

    /// The kind of agent a pane runs, from the label this binary writes.
    #[cfg(test)]
    pub fn agent_kind(&self, pane: &str) -> Option<String> {
        let kind = crate::agents::canonical_kind(&self.term(pane).ok()?.label(L_KIND)).to_string();
        (!kind.is_empty()).then_some(kind)
    }

    /// Ends every terminal of a Space. One that will not go does not keep the
    /// others: the first refusal is returned once the rest are tried.
    pub fn workspace_close(&self, workspace: &str) -> Result<(), CoreError> {
        if is_app_space(workspace) && crate::app::running(self.runner) && crate::app::space_close(self.runner, workspace) {
            view::forget();
            return Ok(());
        }
        let mut refused = None;
        for term in self.terminals()?.into_iter().filter(|t| t.label(L_WS) == workspace) {
            if let Err(error) = self.end(&term.pane_id())
                && refused.is_none()
            {
                refused = Some(error);
            }
        }
        refused.map_or(Ok(()), Err)
    }

    /// Ends a tab: its terminal, and any other terminal carrying the label.
    pub fn tab_close(&self, tab: &str) -> Result<(), CoreError> {
        let mut refused = None;
        for term in self.terminals()?.into_iter().filter(|t| t.label(L_TAB) == tab) {
            if let Err(error) = self.end(&term.pane_id())
                && refused.is_none()
            {
                refused = Some(error);
            }
        }
        refused.map_or(Ok(()), Err)
    }

    /// Ends one pane.
    pub fn pane_close(&self, pane: &str) -> Result<(), CoreError> {
        self.end(pane)
    }

    /// Kills a terminal and removes its record, tolerating one that is gone.
    ///
    /// The `rm` waits for the program to exit. Killing is asynchronous — core
    /// hangs up, then the process takes tens of milliseconds to go (more for a
    /// shell waiting on a child) — and `hc rm` refuses a terminal whose program
    /// is still running (`live`). Sending it in the same breath as the kill had
    /// it refused every time, which is where the `finished, rm=false` records in
    /// `hc ls --all` came from, and it left the resolve looking for a stray
    /// agent in a pane that was still exiting: 72 false `agent outlived its
    /// pane` items in a few days (t-0068 §6.1).
    ///
    /// Bounded by [`END_WAIT`]: a program that ignores the hangup must not make
    /// a resolve hang. When the wait runs out the `rm` is tried anyway, and its
    /// refusal is **returned**, not swallowed — the caller says so in a note
    /// (`its tab could not be closed (…)`) or fails. A pane core has already
    /// forgotten is a success: there is nothing left to end.
    fn end(&self, pane: &str) -> Result<(), CoreError> {
        match self.json(&["kill", pane], CALL_TIMEOUT) {
            Ok(_) => {}
            // Already gone is the job; anything else is not something `rm`
            // can fix, so there is no point polling for it.
            Err(error) if error.code == "pane_not_found" => return Ok(()),
            Err(error) => return Err(error),
        }
        let deadline = std::time::Instant::now() + END_WAIT;
        loop {
            // Whether it is gone yet is the whole question: ask core for this
            // pane, not a view held from before the kill.
            view::forget_pane(&self.session, pane);
            match self.terminal_fate(pane) {
                Ok(fate) if !fate.live() => break,
                // Gone from core's own view: nothing to remove.
                Err(error) if error.code == "pane_not_found" => {
                    view::forget();
                    return Ok(());
                }
                // A terminal that will not go, or a core that will not answer:
                // stop waiting and let `rm` say what it found.
                Ok(_) if std::time::Instant::now() >= deadline => break,
                Err(_) => break,
                Ok(_) => std::thread::sleep(END_POLL),
            }
        }
        let removed = match self.json(&["rm", pane], CALL_TIMEOUT) {
            Ok(_) => Ok(()),
            Err(error) if error.code == "pane_not_found" => Ok(()),
            Err(error) => Err(error),
        };
        view::forget();
        removed
    }

    /// A Space's label, as the overview shows it.
    pub fn workspace_label(&self, workspace: &str) -> Result<String, CoreError> {
        self.terminals()?
            .into_iter()
            .find(|t| t.label(L_WS) == workspace)
            .map(|t| t.label(L_WS_LABEL))
            .ok_or_else(|| CoreError { code: "pane_not_found".into(), message: format!("no Space {workspace}") })
    }

    /// Writes a Space's label on every terminal of it, skipping the ones that
    /// already say it: the ticker names a coordinator on every tick and must not
    /// relabel a correct Space each time.
    pub fn workspace_rename(&self, workspace: &str, label: &str) -> Result<(), CoreError> {
        for term in self.terminals()?.into_iter().filter(|t| t.label(L_WS) == workspace && t.label(L_WS_LABEL) != label) {
            self.label(&term.pane_id(), &[(L_WS_LABEL, label)])?;
        }
        Ok(())
    }

    pub fn tab_rename(&self, tab: &str, label: &str) -> Result<(), CoreError> {
        for term in self.terminals()?.into_iter().filter(|t| t.label(L_TAB) == tab && t.label(L_TAB_LABEL) != label) {
            self.label(&term.pane_id(), &[(L_TAB_LABEL, label)])?;
        }
        Ok(())
    }

    /// The Space and tab a terminal really sits in: hp's own labels, else the
    /// app's (`L_APP_SPACE`, `L_APP_TAB`) on a terminal the window made. Such a
    /// terminal is a normal place for a coordinator to start — `open` runs the
    /// agent in the pane the person typed in — and reading only hp's labels made
    /// `open` rename nothing and record no ids for it (t-0051).
    pub fn locate(&self, pane: &str) -> Result<(String, String), CoreError> {
        Ok(space_and_tab(&self.term(pane)?))
    }

    pub(crate) fn app_shown(&self, space: &str, terminal: &str) -> Option<crate::app::Shown> {
        crate::app::shown(self.runner, space, terminal)
    }

    /// Names a Space for every reader: hp's label on each of its terminals (that
    /// is the record), and the app's own name while the window shows an `sp…`
    /// Space — a Space the app made is the app's to draw. Returns one line per
    /// name that did not land.
    pub fn name_space(&self, space: &str, label: &str) -> Vec<String> {
        let mut notes = Vec::new();
        if space.is_empty() {
            return notes;
        }
        if let Err(error) = self.workspace_rename(space, label) {
            notes.push(format!("could not name Space {space} `{label}` ({error})"));
        }
        if !is_app_space(space) || !crate::app::running(self.runner) {
            return notes;
        }
        match crate::app::space_name(self.runner, space) {
            Some(name) if name == label => {}
            Some(name) => match crate::app::space_rename(self.runner, space, label) {
                Ok(()) => match crate::app::space_name(self.runner, space) {
                    Some(name) if name == label => {}
                    Some(name) => notes.push(format!("the app still shows Space `{name}` instead of `{label}`")),
                    None => notes.push(format!("the app no longer shows Space {space} after renaming it")),
                },
                Err(error) => notes.push(format!("could not rename the app's Space `{name}` to `{label}` ({error})")),
            },
            None => notes.push(format!("the app does not show Space {space}: it keeps the name it has")),
        }
        notes
    }

    /// Names the tab a terminal is in. The app's tab id is read from the window
    /// when the app owns the Space: for a Space hp made, `hp_tab` is hp's own id
    /// (`sp…-ab12`) while the window knows a `tb…` one.
    pub fn name_tab(&self, pane: &str, space: &str, tab: &str, label: &str) -> Vec<String> {
        let mut notes = Vec::new();
        if tab.is_empty() {
            return notes;
        }
        if let Err(error) = self.tab_rename(tab, label) {
            notes.push(format!("could not name tab {tab} `{label}` ({error})"));
        }
        if space.is_empty() || !is_app_space(space) || !crate::app::running(self.runner) {
            return notes;
        }
        let address = self.term(pane).map(|term| term.address).unwrap_or_default();
        match crate::app::shown(self.runner, space, &address) {
            Some(shown) if shown.tab_name == label => {}
            Some(shown) => match crate::app::tab_name(self.runner, &shown.tab, label) {
                Ok(()) => match crate::app::shown(self.runner, space, &address) {
                    Some(now) if now.tab_name == label => {}
                    Some(now) => notes.push(format!("the app still shows tab `{}` instead of `{label}`", now.tab_name)),
                    None => notes.push(format!("the app no longer shows {address} after renaming its tab")),
                },
                Err(error) => notes.push(format!("could not rename the app's tab `{}` to `{label}` ({error})", shown.tab_name)),
            },
            None => notes.push(format!(
                "the app does not show {address} yet: its tab keeps the name it has (the ticker tries again every tick)"
            )),
        }
        notes
    }

    /// Names the Space and tab a terminal sits in, on whichever host draws them,
    /// and answers the ids it found — the ones a record keeps. hp's labels are
    /// written first, and only where they are missing or say something else:
    /// they are the record every reader uses (`workspace_list`, `agent_list`,
    /// the overview). Then the display name is the app's for an `sp…`/`tb…`
    /// Space while its window is open, and core's labels' otherwise. Returns one
    /// line per name that did not land, so a failed rename is visible instead of
    /// silent (t-0051).
    pub fn name_place(&self, pane: &str, space_label: &str, tab_label: &str) -> (String, String, Vec<String>) {
        let mut notes = Vec::new();
        let term = match self.term(pane) {
            Ok(term) => term,
            Err(error) => {
                notes.push(format!("could not read {pane} to name its Space and tab ({error})"));
                return (String::new(), String::new(), notes);
            }
        };
        let (space, mut tab) = space_and_tab(&term);
        // A Space the app made can show a terminal before it copies the tab onto
        // it (`herdr.tab`); the window itself is then the only source of the tab
        // id, and hp's record needs one either way.
        if tab.is_empty()
            && is_app_space(&space)
            && crate::app::running(self.runner)
            && let Some(shown) = crate::app::shown(self.runner, &space, &term.address)
        {
            tab = shown.tab.clone();
        }
        if space.is_empty() && tab.is_empty() {
            return (space, tab, notes);
        }
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        if !space.is_empty() {
            if term.label(L_WS) != space {
                pairs.push((L_WS, space.as_str()));
            }
            if term.label(L_WS_LABEL) != space_label {
                pairs.push((L_WS_LABEL, space_label));
            }
        }
        if !tab.is_empty() {
            if term.label(L_TAB) != tab {
                pairs.push((L_TAB, tab.as_str()));
            }
            if term.label(L_TAB_LABEL) != tab_label {
                pairs.push((L_TAB_LABEL, tab_label));
            }
        }
        if !pairs.is_empty()
            && let Err(error) = self.label(pane, &pairs)
        {
            notes.push(format!("could not write {pane}'s Space and tab labels ({error})"));
            return (space, tab, notes);
        }
        notes.extend(self.name_space(&space, space_label));
        notes.extend(self.name_tab(pane, &space, &tab, tab_label));
        (space, tab, notes)
    }

    /// The working directory core reports for a pane.
    pub fn pane_cwd(&self, pane: &str) -> Result<String, CoreError> {
        Ok(self.term(pane)?.cwd())
    }

    /// Starts an agent in a pane. core has no `agent start`: the agent is a
    /// program typed into the pane's shell, and "ready" is its first status
    /// report, so a trust dialog shows up as `blocked` rather than a timeout.
    pub fn agent_start(&self, name: &str, kind: &str, pane: &str, agent_args: &[String]) -> Result<Agent, CoreError> {
        self.agent_start_in(name, kind, pane, agent_args, None)
    }

    pub(crate) fn agent_start_in(&self, name: &str, kind: &str, pane: &str, agent_args: &[String], cwd: Option<&str>) -> Result<Agent, CoreError> {
        self.label(pane, &[(L_AGENT, name), (L_KIND, kind)])?;
        let mut line = agent_command(kind, agent_args);
        if let Some(cwd) = cwd {
            line = format!("cd -- {} && {line}", crate::shell::quote(cwd));
        }
        self.json(&["send", pane, "--", &line], AGENT_START_TIMEOUT)?;
        let deadline = std::time::Instant::now() + AGENT_START_TIMEOUT;
        loop {
            // The program's status is what this waits for: never read it from a
            // view held from before the send.
            view::forget_pane(&self.session, pane);
            let agent = self.agent(pane)?;
            if agent.reported_status_blocked() {
                return Err(CoreError {
                    code: "agent_not_ready".into(),
                    message: format!("{name} is blocked during startup"),
                });
            }
            if agent.ready() {
                return Ok(agent);
            }
            if std::time::Instant::now() > deadline {
                return Err(CoreError { code: "timeout".into(), message: format!("{name} did not report ready in time") });
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Labels `pane` and sends the agent launch command without blocking for
    /// `agent.ready()`. Used by the ticker's `auto_open` path so launching a
    /// coordinator in the background never stalls other projects' ticks.
    pub fn agent_start_nowait(&self, name: &str, kind: &str, pane: &str, agent_args: &[String]) -> Result<(), CoreError> {
        self.label(pane, &[(L_AGENT, name), (L_KIND, kind)])?;
        let line = agent_command(kind, agent_args);
        self.json(&["send", pane, "--", &line], CALL_TIMEOUT)?;
        view::forget_pane(&self.session, pane);
        Ok(())
    }

    /// One agent by pane id.
    fn agent(&self, pane: &str) -> Result<Agent, CoreError> {
        Ok(Self::term_to_agent(&self.term(pane)?))
    }

    /// Submits a prompt. core refuses to type into a `blocked` program unless
    /// forced, which is what the caller wants to hear about.
    pub fn agent_prompt(&self, target: &str, text: &str) -> Result<(), CoreError> {
        self.agent_prompt_started(target, text).map(|_| ())
    }

    /// Exit commands use core's ordinary send arbitration and its idle
    /// precondition where the CLI exposes one.
    pub(crate) fn switch_exit(&self, pane: &str, command: &str, status: &str) -> Result<(), CoreError> {
        let mut args = vec!["send"];
        if status == "idle" {
            args.extend(["--if", "idle"]);
        }
        args.extend([pane, "--", command]);
        let result = self.json(&args, CALL_TIMEOUT);
        view::forget_pane(&self.session, pane);
        result.map(|_| ())
    }

    /// Submits a prompt and reports whether core saw the turn start.
    /// Returns `Ok(false)` only when core explicitly answered `"started": false`;
    /// `"started": true` or an omitted field returns `Ok(true)`.
    pub fn agent_prompt_started(&self, target: &str, text: &str) -> Result<bool, CoreError> {
        let result = self.json(&["send", target, "--", text], CALL_TIMEOUT);
        view::forget_pane(&self.session, target);
        let result = result?;
        Ok(result["started"].as_bool() != Some(false))
    }

    /// Submits a prompt and returns core's word on whether the turn started.
    pub fn agent_prompt_confirmed(&self, target: &str, text: &str) -> Result<(), CoreError> {
        self.confirm_prompt(target, &["send", target, "--", text], false)
    }

    /// Core can enforce `idle` during input arbitration but doesn't accept
    /// `--if done`. In both cases check the status at paste time before taking
    /// `started` as evidence of a new turn.
    pub(crate) fn agent_prompt_confirmed_ready(&self, target: &str, text: &str, state: &str) -> Result<(), CoreError> {
        if state == "idle" {
            self.confirm_prompt(target, &["send", "--if", "idle", target, "--", text], true)
        } else {
            self.confirm_prompt(target, &["send", target, "--", text], true)
        }
    }

    fn confirm_prompt(&self, target: &str, args: &[&str], require_ready: bool) -> Result<(), CoreError> {
        let result = self.json(args, PROMPT_WAIT + Duration::from_secs(5));
        view::forget_pane(&self.session, target);
        let result = result?;
        if require_ready && !result["status"].as_str().is_some_and(ready_state) {
            return Err(CoreError {
                code: "agent_prompt_stalled".into(),
                message: format!("{target} was not confirmed ready when the handoff was submitted"),
            });
        }
        match result["started"].as_bool() {
            Some(true) => Ok(()),
            // The program does not report status, or it took the text without
            // starting: the caller must not type it again blindly.
            _ => Err(CoreError {
                code: "agent_prompt_stalled".into(),
                message: format!("{target} did not start working after the prompt"),
            }),
        }
    }

    /// The agent's screen and history as core keeps it: plain text, which is
    /// all `hc read` prints.
    #[cfg(test)]
    pub fn agent_read(&self, target: &str, lines: Option<usize>) -> Result<String, CoreError> {
        self.agent_read_detail(target, lines).map(|out| out.text)
    }

    /// Like [`Self::agent_read`], preserving core's `complete` and `why` metadata
    /// (`gap`, `unaligned`, `working`, `blocked`, `error`).
    pub fn agent_read_detail(&self, target: &str, lines: Option<usize>) -> Result<ReadOutput, CoreError> {
        let lines = lines.map(|n| n.to_string()).unwrap_or_else(|| "0".into());
        let result = self.json(&["read", target, "--lines", &lines], CALL_TIMEOUT)?;
        Ok(ReadOutput::from_json(&result))
    }

    pub fn agent_screen(&self, target: &str) -> Result<String, CoreError> {
        self.agent_screen_detail(target).map(|out| out.text)
    }

    /// Like [`Self::agent_screen`], preserving core's `complete` and `why` metadata.
    pub fn agent_screen_detail(&self, target: &str) -> Result<ReadOutput, CoreError> {
        let result = self.json(&["read", target], CALL_TIMEOUT)?;
        Ok(ReadOutput::from_json(&result))
    }

    /// The trust-screen line on the pane's screen now, read right before typing
    /// there. A screen that cannot be read is an error: the caller does not type.
    pub fn trust_screen(&self, target: &str, kind: &str) -> Result<Option<&'static str>, CoreError> {
        Ok(crate::trust_screen::detect(kind, &self.agent_screen(target)?))
    }

    pub fn agent_send_keys(&self, target: &str, keys: &[String]) -> Result<(), CoreError> {
        let keys: Vec<String> = keys.iter().map(|k| key_name(k)).collect();
        let mut args: Vec<&str> = vec!["keys", target, "--"];
        args.extend(keys.iter().map(String::as_str));
        let sent = self.json(&args, CALL_TIMEOUT).map(|_| ());
        view::forget_pane(&self.session, target);
        sent
    }

    /// Presses the harness's stop key in a terminal: `hc interrupt`, the same
    /// escape a person would type. Returns core's reported `outcome` so callers
    /// can distinguish a confirmed stop/exit from `still_working` or `unknown`.
    pub fn interrupt(&self, pane: &str) -> Result<InterruptOutcome, CoreError> {
        let reply = self.json(&["interrupt", pane], INTERRUPT_TIMEOUT);
        view::forget_pane(&self.session, pane);
        reply.map(|value| InterruptOutcome::parse(value.get("outcome").and_then(|v| v.as_str()).unwrap_or("")))
    }

    /// Pasting text without a submit is not something core offers via `hc send`:
    /// `send` is paste plus Enter, and that is what every caller here wants.
    pub fn pane_send_text(&self, pane: &str, text: &str) -> Result<(), CoreError> {
        let sent = self.json(&["send", pane, "--", text], CALL_TIMEOUT).map(|_| ());
        view::forget_pane(&self.session, pane);
        sent
    }

    /// Writes exact UTF-8 bytes into a live terminal over framed `hc connect`
    /// (`terminal.attach` + `AUTOMATIC_INPUT`) **without** pressing Enter.
    /// Used by `hp shell --prefill` so arbitrary shell characters (quotes,
    /// pipes, spaces, `--flags`) land cleanly in the shell input buffer.
    pub fn pane_write_text(&self, pane: &str, text: &str) -> Result<(), CoreError> {
        let mut cmd = self.cmd(CALL_TIMEOUT).arg("connect");
        if !self.session.is_empty() {
            cmd = cmd.args(["--session", &self.session]);
        }
        let out = self.runner.hc_write_raw(&cmd, pane, text.as_bytes()).map_err(|e| CoreError {
            code: "unreachable".into(),
            message: format!("{e:#}"),
        })?;
        view::forget_pane(&self.session, pane);
        if out.timed_out {
            return Err(CoreError {
                code: "timeout".into(),
                message: "`hc connect` write timed out".into(),
            });
        }
        if out.success() {
            return Ok(());
        }
        let body = serde_json::from_str::<serde_json::Value>(out.stderr.trim()).ok();
        if let Some(error) = body.as_ref().and_then(|b| b.get("error")) {
            let kind = error["kind"]
                .as_str()
                .or_else(|| error["data"]["kind"].as_str())
                .unwrap_or("failed")
                .to_string();
            let code = match kind.as_str() {
                "not_found" | "unknown_terminal" => "pane_not_found".to_string(),
                _ => kind,
            };
            let message = error["message"].as_str().unwrap_or("").to_string();
            return Err(CoreError { code, message });
        }
        Err(CoreError {
            code: "failed".into(),
            message: format!("`hc connect` write failed: {}", out.error_text()),
        })
    }

    /// Focuses `target` in the Herdr desktop app when it is running, returning
    /// whether the app accepted the focus request (never prints to stdout).
    pub fn focus_pane(&self, target: &str) -> bool {
        self.focus_via_app(target)
    }

    /// Focuses `target` in the Herdr desktop app when it is running; falls back
    /// to printing `hc attach <target>` when headless or if the app refuses.
    pub fn agent_focus(&self, target: &str) -> Result<(), CoreError> {
        if self.focus_via_app(target) {
            return Ok(());
        }
        println!("hc attach {target}");
        Ok(())
    }

    fn focus_via_app(&self, target: &str) -> bool {
        if target.is_empty() || !crate::app::running(self.runner) {
            return false;
        }
        let address = self
            .term(target)
            .ok()
            .map(|term| term.address)
            .filter(|addr| !addr.is_empty())
            .unwrap_or_else(|| target.to_string());
        crate::app::agent_focus(self.runner, &address)
    }

    pub fn agent_rename(&self, pane: &str, name: &str) -> Result<(), CoreError> {
        self.label(pane, &[(L_AGENT, name)])
    }

    /// `hpw-<label>-<suffix>`, unique among the terminals this session has.
    ///
    /// The suffix is random, not a count: ids outlive the terminals that carried
    /// them (thread records, coordinator records, a digest), and a count hands an
    /// old id to a new terminal the moment one closes — which is how closing a
    /// thread's tab once closed the coordinator in the same tab id.
    fn next_id(&self, prefix: &str, label: &str) -> Result<String, CoreError> {
        let used: Vec<String> = self.terminals()?.iter().map(|t| t.label(L_WS)).collect();
        let mut id = format!("{prefix}-{}-{}", slug(label), suffix());
        while used.iter().any(|u| u == &id) {
            id = format!("{prefix}-{}-{}", slug(label), suffix());
        }
        Ok(id)
    }

    /// A terminal name core accepts: 1-32 of a-z 0-9 - _ .
    fn next_name(&self, label: &str) -> Result<String, CoreError> {
        let used: Vec<String> = self.terminals()?.iter().map(|t| t.pane_id()).collect();
        next_name_with(label, &used, |attempt| suffix_with_salt(attempt as u64))
    }
}

/// Maximum slug length inside `hp-{slug}-{6hex}` so the total name never
/// exceeds core's 32-character limit and the 6-hex random suffix is never cut.
const MAX_NAME_SLUG_LEN: usize = 32 - 3 - 1 - 6;
/// Upper bound on collision retries when allocating a terminal name.
const MAX_NAME_ATTEMPTS: usize = 128;

fn bounded_slug(label: &str) -> String {
    let full = slug(label);
    let truncated: String = full.chars().take(MAX_NAME_SLUG_LEN).collect();
    let trimmed = truncated.trim_end_matches('-');
    if trimmed.is_empty() { "space".into() } else { trimmed.to_string() }
}

fn next_name_with<F>(label: &str, used: &[String], mut make_suffix: F) -> Result<String, CoreError>
where
    F: FnMut(usize) -> String,
{
    let short = bounded_slug(label);
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let name = format!("hp-{short}-{}", make_suffix(attempt));
        if !used.iter().any(|u| u == &name) {
            return Ok(name);
        }
    }
    Err(CoreError {
        code: "failed".into(),
        message: format!("could not allocate a unique terminal name for `{label}` after {MAX_NAME_ATTEMPTS} attempts"),
    })
}

/// Six hex digits that make an id unique within a machine's lifetime: the
/// nanosecond clock with this process's pid mixed in.
fn suffix() -> String {
    suffix_with_salt(0)
}

fn suffix_with_salt(salt: u64) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ d.as_secs())
        .unwrap_or_default();
    let mixed = nanos ^ ((std::process::id() as u64) << 20) ^ salt.wrapping_mul(0x9e37_79b9);
    format!("{:06x}", mixed & 0xff_ffff)
}

impl Agent {
    /// core reported a program waiting for a person.
    fn reported_status_blocked(&self) -> bool {
        self.agent_status == "blocked"
    }
}

/// `<repo's folder name>/<branch>` under `~/.herdr/worktrees`, as Herdr 1 laid
/// it out, so a restored record's path still resolves.
fn worktree_path(repo: &str, branch: &str) -> Result<PathBuf, CoreError> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| CoreError {
        code: "failed".into(),
        message: "HOME is not set".into(),
    })?;
    let repo_name = Path::new(repo)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    let branch = branch.replace('/', "-");
    Ok(home.join(".herdr").join("worktrees").join(repo_name).join(branch))
}

/// The command that runs an agent under `hp-agent`, so its states reach core.
fn agent_command(kind: &str, args: &[String]) -> String {
    let binary = crate::paths::binary()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.join("hp-agent")))
        .filter(|path| path.exists())
        .map(|path| crate::shell::quote(&path.to_string_lossy()))
        .unwrap_or_else(|| "hp-agent".into());
    let executable = crate::profiles::executable(kind);
    let mut line = format!("{binary} {}", crate::shell::quote(executable));
    for arg in args {
        line.push(' ');
        line.push_str(&crate::shell::quote(arg));
    }
    line
}

/// `hpw-Law Office-2` → `law-office`.
fn slug(text: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "space".into() } else { out }
}

/// core's key names: enter, esc, tab, up, ctrl+c.
fn key_name(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "return" => "enter".into(),
        "escape" => "esc".into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("hc 0.1.21"), Some(Version(0, 1, 21)));
        assert_eq!(parse_version("hc 0.1.21-preview.1"), Some(Version(0, 1, 21)));
        assert_eq!(parse_version("herdr"), None);
    }

    /// A pass reads the session once: `hc ls` and one `hc get` per terminal,
    /// however many listings the pass asks for, and a label this binary writes
    /// shows up in the held view without another `hc get` (t-0091).
    #[test]
    fn a_held_view_lists_once_and_a_label_write_patches_it() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("t52", "/r/rexa", &[("hp_ws", "sp1")]);
        fake.terminal("t53", "/r/rexa", &[("hp_ws", "sp1")]);

        view::begin();
        let first = herdr.terminals().unwrap();
        let second = herdr.terminals().unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 2);
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count(), 1, "{:?}", fake.calls.borrow());
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.starts_with("hc --json get")).count(), 0, "{:?}", fake.calls.borrow());

        // A label write is the whole change: no `hc get` or second `hc connect` needed to see it.
        herdr.set_labels("t52", &[("hp_ws_label".to_string(), "REXA".to_string())]).unwrap();
        let labels = herdr.workspace_label("sp1").unwrap();
        assert_eq!(labels, "REXA");
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count(), 1, "{:?}", fake.calls.borrow());
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.starts_with("hc --json get")).count(), 0, "{:?}", fake.calls.borrow());

        // Outside a pass the session is read as it is.
        view::end();
        let connects = fake.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count();
        herdr.terminals().unwrap();
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count(), connects + 1);
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.starts_with("hc --json get")).count(), 0);
    }

    /// A terminal that core starts or ends is not in the held view: the write
    /// that changed the session drops it, so the next listing is the truth.
    #[test]
    fn a_held_view_is_dropped_when_the_session_changes() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("t52", "/r/rexa", &[]);
        view::begin();
        assert_eq!(herdr.terminals().unwrap().len(), 1);
        let path = std::path::Path::new("/r/rexa");
        let made = herdr.pane_close("t52");
        assert!(made.is_ok());
        fake.terminal("t53", "/r/rexa", &[]);
        assert_eq!(herdr.terminals().unwrap().len(), 1, "the held list was dropped: the new terminal is seen, the closed one is not");
        view::end();
        let _ = path;
    }

    #[test]
    fn a_recorded_socket_path_means_the_default_session() {
        assert_eq!(session_key("/h/.config/herdr/herdr.sock"), "");
        assert_eq!(session_key("-"), "");
        assert_eq!(session_key("hp-dev"), "hp-dev");
    }

    /// A terminal the window made: the app's `herdr.space`/`herdr.tab` and
    /// nothing of hp's — which is what `open` finds when a person types it in a
    /// terminal they opened themselves (t-0051's rexa).
    fn app_made(core: &crate::fake_hc::FakeCore, app: &crate::fake_hc::FakeApp, cwd: &str, tab_name: &str) -> (String, String, String) {
        let space = app.shown_space("rexa");
        let term = core.terminal("t52", cwd, &[(L_APP_SPACE, space.as_str())]);
        let tab = format!("apptab-{}", term.address);
        core.terminals.borrow_mut().iter_mut().find(|t| t.address == term.address).unwrap().labels.insert(L_APP_TAB.into(), tab.clone());
        app.tab_names.borrow_mut().insert(tab.clone(), tab_name.to_string());
        (space, tab, term.address)
    }

    #[test]
    fn a_terminal_the_app_made_is_named_through_the_app() {
        let home = tempfile::tempdir().unwrap();
        let core = crate::fake_hc::FakeCore::new();
        let app = crate::fake_hc::FakeApp::new(&core);
        let herdr = Core::new("hc", "", &app);
        let dir = home.path().to_string_lossy().into_owned();
        let (space, tab, address) = app_made(&core, &app, &dir, "1");

        // What `open` reads: the app's ids, because hp wrote none.
        assert_eq!(herdr.locate(&address).unwrap(), (space.clone(), tab.clone()));
        let (found_space, found_tab, notes) = herdr.name_place(&address, "REXA", "coordinator");
        assert_eq!((found_space.as_str(), found_tab.as_str()), (space.as_str(), tab.as_str()), "the ids the record keeps");
        assert!(notes.is_empty(), "every name landed: {notes:?}");

        // The Space and tab the window draws are renamed by the app.
        assert_eq!(app.spaces.borrow()[0], (space.clone(), "REXA".to_string()), "the Space is the project's name");
        assert_eq!(app.tab_names.borrow()[&tab], "coordinator", "the tab says what runs in it");
        assert!(app.calls.borrow().iter().any(|call| call.contains("space.rename") && call.contains(&space)), "{:?}", app.calls.borrow());

        // And hp's labels — the record every reader uses — are all there.
        let labels = core.terminals.borrow()[0].labels.clone();
        assert_eq!(labels.get(L_WS).map(String::as_str), Some(space.as_str()));
        assert_eq!(labels.get(L_WS_LABEL).map(String::as_str), Some("REXA"));
        assert_eq!(labels.get(L_TAB).map(String::as_str), Some(tab.as_str()));
        assert_eq!(labels.get(L_TAB_LABEL).map(String::as_str), Some("coordinator"));
    }

    #[test]
    fn a_rename_the_window_refuses_is_a_line_not_silence() {
        let home = tempfile::tempdir().unwrap();
        let core = crate::fake_hc::FakeCore::new();
        let app = crate::fake_hc::FakeApp::new(&core);
        let herdr = Core::new("hc", "", &app);
        let dir = home.path().to_string_lossy().into_owned();
        let (_space, tab, address) = app_made(&core, &app, &dir, "1");
        app.refuse.replace(Some("space.rename".into()));

        let (_, _, notes) = herdr.name_place(&address, "REXA", "coordinator");
        assert!(notes.iter().any(|note| note.contains("Space") && note.contains("REXA")), "the failed rename is reported: {notes:?}");
        assert_eq!(app.spaces.borrow()[0].1, "rexa", "the window kept its name");
        assert_eq!(app.tab_names.borrow()[&tab], "coordinator", "the tab was still renamed");
    }

    #[test]
    fn a_space_hp_made_is_named_by_core_labels() {
        let home = tempfile::tempdir().unwrap();
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        let term = fake.terminal("hp-law-1", home.path().to_str().unwrap(), &[(L_WS, "hpw-law-1"), (L_TAB, "hpw-law-1-t1")]);

        assert_eq!(herdr.locate("hp-law-1").unwrap(), ("hpw-law-1".into(), "hpw-law-1-t1".into()));
        let (found_space, found_tab, notes) = herdr.name_place("hp-law-1", "REXA", "coordinator");
        assert_eq!((found_space.as_str(), found_tab.as_str()), ("hpw-law-1", "hpw-law-1-t1"));
        assert!(notes.is_empty(), "{notes:?}");
        let labels = fake.terminals.borrow().iter().find(|t| t.address == term.address).unwrap().labels.clone();
        assert_eq!(labels.get(L_WS_LABEL).map(String::as_str), Some("REXA"));
        assert_eq!(labels.get(L_TAB_LABEL).map(String::as_str), Some("coordinator"));
        assert!(!fake.calls.borrow().iter().any(|call| call.contains("space.rename")), "core owns this Space: no app call");
    }

    /// t-0071: killing is asynchronous — core hangs up, the program takes tens
    /// of milliseconds to go — and `hc rm` refuses a terminal whose program is
    /// still running (`live`). `end` sent the `rm` in the same breath as the
    /// kill, so it was refused every time and the refusal was swallowed: that
    /// is where the `finished, rm=false` records in `hc ls --all` came from
    /// (t-0068 §6.1). It must wait for the terminal to say `finished` first.
    #[test]
    fn ending_a_pane_waits_for_the_program_to_go_before_removing_it() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("hp-law-9", "/w", &[]);
        fake.dies_in("hp-law-9", Duration::from_millis(300));

        herdr.pane_close("hp-law-9").expect("the pane ends");

        let calls = fake.calls.borrow().clone();
        let kill = calls.iter().position(|call| call.contains("kill")).unwrap_or_else(|| panic!("no kill: {calls:?}"));
        let rm = calls.iter().position(|call| call.contains(" rm")).unwrap_or_else(|| panic!("the record is not removed: {calls:?}"));
        assert!(kill < rm, "the kill comes first: {calls:?}");
        assert!(
            calls[kill..rm].iter().any(|call| call.contains(" get")),
            "the rm waits for the program to exit instead of racing it: {calls:?}"
        );
        assert!(!fake.terminals.borrow().iter().any(|t| t.name == "hp-law-9"), "the record is gone, not left `finished, rm=false`: {:?}", fake.terminals.borrow());
    }

    #[test]
    fn labels_become_the_space_tab_and_pane_ids() {
        let term = Term {
            address: "t7".into(),
            name: Some("hp-law-1".into()),
            labels: [(L_WS, "hpw-law-1"), (L_TAB, "hpw-law-1-t1")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            cwd: "/w".into(),
            state: "live".into(),
            ..Term::default()
        };
        assert_eq!(term.pane_id(), "hp-law-1");
        assert_eq!(term.label(L_WS), "hpw-law-1");
        assert_eq!(term.label(L_TAB), "hpw-law-1-t1");
    }

    #[test]
    fn terminal_fate_normalizes_antigravity_status_app_to_agy() {
        let runner = crate::runner::fake::FakeRunner::new();
        let body = serde_json::json!({
            "address": "t1",
            "name": "hpc-demo",
            "state": "live",
            "reported": true,
            "status": { "app": "antigravity", "state": "done" },
            "labels": {}
        })
        .to_string();
        runner.on("get", crate::runner::fake::ok(&body));
        let herdr = Core::new("hc", "", &runner);
        let fate = herdr.terminal_fate("hpc-demo").unwrap();
        assert_eq!(fate.status_app, "agy");
    }

    #[test]
    fn agent_list_reads_osc_7501_error_status_and_msg() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("hp-demo-1", "/w", &[(L_AGENT, "t-0125"), (L_KIND, "agy")]);
        fake.set_status_msg("hp-demo-1", "error", "FAILED_PRECONDITION (code 400):\n  User location is not supported.");

        let agents = herdr.agent_list().unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].agent_status, "error");
        assert_eq!(agents[0].agent_status_msg, "FAILED_PRECONDITION (code 400): User location is not supported.");
        assert!(!agents[0].ready(), "error is not a ready_state");

        fake.set_status("hp-demo-1", "done");
        let agents = herdr.agent_list().unwrap();
        assert_eq!(agents[0].agent_status, "done");
        assert_eq!(agents[0].agent_status_msg, "");
        assert!(agents[0].ready());
    }

    #[test]
    fn sync_agy_session_writes_hp_session_and_skips_when_unchanged_or_unreachable() {
        let home = tempfile::tempdir().unwrap();
        let fake = crate::fake_hc::FakeCore::new();
        let term = fake.terminal("hp-demo-1", home.path().to_str().unwrap(), &[(L_AGENT, "hpc-demo"), (L_KIND, "agy")]);
        let conv = "cdc0a506-f69e-4fa1-85e6-714da113562b";

        // Missing env vars: zero `hc` calls.
        let env_missing = crate::paths::Env::for_test(home.path(), &[("HC_TERMINAL_ID", term.address.as_str())]);
        let ctx_missing = crate::paths::Ctx {
            env: &env_missing,
            root: home.path().join("root"),
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        assert!(!sync_agy_session(&ctx_missing));
        assert!(fake.calls.borrow().is_empty(), "must not invoke hc when ANTIGRAVITY_CONVERSATION_ID is unset");

        // Both set: writes `hp_session=<conv>`.
        view::forget();
        let env = crate::paths::Env::for_test(
            home.path(),
            &[("HC_TERMINAL_ID", term.address.as_str()), ("ANTIGRAVITY_CONVERSATION_ID", conv)],
        );
        let ctx = crate::paths::Ctx {
            env: &env,
            root: home.path().join("root"),
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        assert!(sync_agy_session(&ctx), "first sync writes hp_session");
        let label_val = fake
            .terminals
            .borrow()
            .iter()
            .find(|t| t.address == term.address)
            .unwrap()
            .labels
            .get(L_SESSION)
            .cloned();
        assert_eq!(label_val.as_deref(), Some(conv));

        // Second call with the same value (even after cache cleared): reads once, does NOT write again.
        view::forget();
        let before_labels = fake.calls.borrow().iter().filter(|c| c.contains(" label ")).count();
        assert!(!sync_agy_session(&ctx), "already matching label must not rewrite");
        let after_labels = fake.calls.borrow().iter().filter(|c| c.contains(" label ")).count();
        assert_eq!(before_labels, after_labels, "no redundant `hc label` call when unchanged");

        // Unreachable / failing `hc`: silently returns false without error.
        view::forget();
        let failing = crate::runner::fake::FakeRunner::new();
        failing.on("hc", crate::runner::fake::fail(1, "server not running"));
        let ctx_fail = crate::paths::Ctx {
            env: &env,
            root: home.path().join("root"),
            config_dir: home.path().join("cfg"),
            runner: &failing,
            detached_ticker: false,
        };
        assert!(!sync_agy_session(&ctx_fail), "unreachable hc must be ignored silently");
    }

    #[test]
    fn sync_agy_session_skips_non_coordinator_and_non_agy_panes() {
        let home = tempfile::tempdir().unwrap();
        let fake = crate::fake_hc::FakeCore::new();
        let dir = home.path().to_str().unwrap();
        let conv = "cdc0a506-f69e-4fa1-85e6-714da113562b";

        let thread_pane = fake.terminal("hp-demo-t1", dir, &[(L_AGENT, "t-0133"), (L_KIND, "agy")]);
        let standalone_agy = fake.terminal("t-solo", dir, &[(L_KIND, "agy")]);
        let pi_coord = fake.terminal("hp-demo-pi", dir, &[(L_AGENT, "hpc-demo"), (L_KIND, "pi"), (crate::lanes::TOKEN, "c-1")]);
        let lane_antigravity = fake.terminal("hp-demo-lane", dir, &[(L_KIND, "antigravity"), (crate::lanes::TOKEN, "c-2")]);

        for addr in [thread_pane.address.as_str(), standalone_agy.address.as_str(), pi_coord.address.as_str()] {
            view::forget();
            let env = crate::paths::Env::for_test(
                home.path(),
                &[("HC_TERMINAL_ID", addr), ("ANTIGRAVITY_CONVERSATION_ID", conv)],
            );
            let ctx = crate::paths::Ctx {
                env: &env,
                root: home.path().join("root"),
                config_dir: home.path().join("cfg"),
                runner: &fake,
                detached_ticker: false,
            };
            assert!(!sync_agy_session(&ctx), "must skip non-agy or non-coordinator pane {addr}");
            let session = fake
                .terminals
                .borrow()
                .iter()
                .find(|t| t.address == addr)
                .unwrap()
                .labels
                .get(L_SESSION)
                .cloned();
            assert_eq!(session, None, "must not write hp_session on {addr}");
        }

        // A coordinator identified by hp_lane with L_KIND="antigravity" normalizes to "agy" and syncs.
        view::forget();
        let env = crate::paths::Env::for_test(
            home.path(),
            &[("HC_TERMINAL_ID", lane_antigravity.address.as_str()), ("ANTIGRAVITY_CONVERSATION_ID", conv)],
        );
        let ctx = crate::paths::Ctx {
            env: &env,
            root: home.path().join("root"),
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        assert!(sync_agy_session(&ctx), "lane coordinator with antigravity kind must sync");
        let session = fake
            .terminals
            .borrow()
            .iter()
            .find(|t| t.address == lane_antigravity.address)
            .unwrap()
            .labels
            .get(L_SESSION)
            .cloned();
        assert_eq!(session.as_deref(), Some(conv));
    }

    #[test]
    fn sync_agy_session_preserves_valid_uuidv4_against_subagent_overwrite() {
        let home = tempfile::tempdir().unwrap();
        let fake = crate::fake_hc::FakeCore::new();
        let dir = home.path().to_str().unwrap();
        let coord_conv = "cdc0a506-f69e-4fa1-85e6-714da113562b";
        let subagent_conv = "58210f08-dbe3-4016-ab49-8d8d93ec6f4e";
        let stale_pi_v7 = "01a1fc05-6265-740e-b957-dd416decd412";

        // Stale non-UUIDv4 hp_session is replaced by the coordinator's valid UUIDv4.
        let term = fake.terminal(
            "hp-demo-1",
            dir,
            &[(L_AGENT, "hpc-demo"), (L_KIND, "agy"), (L_SESSION, stale_pi_v7)],
        );
        let env_coord = crate::paths::Env::for_test(
            home.path(),
            &[("HC_TERMINAL_ID", term.address.as_str()), ("ANTIGRAVITY_CONVERSATION_ID", coord_conv)],
        );
        let ctx_coord = crate::paths::Ctx {
            env: &env_coord,
            root: home.path().join("root"),
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        assert!(sync_agy_session(&ctx_coord), "stale pi UUIDv7 must be replaced by valid agy UUIDv4");
        let session = fake.terminals.borrow().iter().find(|t| t.address == term.address).unwrap().labels.get(L_SESSION).cloned();
        assert_eq!(session.as_deref(), Some(coord_conv));

        // Once a valid UUIDv4 is present, a subagent in the same pane cannot overwrite it.
        view::forget();
        let before_labels = fake.calls.borrow().iter().filter(|c| c.contains(" label ")).count();
        let env_sub = crate::paths::Env::for_test(
            home.path(),
            &[("HC_TERMINAL_ID", term.address.as_str()), ("ANTIGRAVITY_CONVERSATION_ID", subagent_conv)],
        );
        let ctx_sub = crate::paths::Ctx {
            env: &env_sub,
            root: home.path().join("root"),
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        assert!(!sync_agy_session(&ctx_sub), "subagent must not overwrite existing valid agy UUIDv4");
        let after_labels = fake.calls.borrow().iter().filter(|c| c.contains(" label ")).count();
        assert_eq!(before_labels, after_labels, "no hc label call when protecting existing valid hp_session");
        let session = fake.terminals.borrow().iter().find(|t| t.address == term.address).unwrap().labels.get(L_SESSION).cloned();
        assert_eq!(session.as_deref(), Some(coord_conv));
    }

    #[test]
    fn agent_list_and_agent_normalize_antigravity_kind_to_agy() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("hp-demo-1", "/w", &[(L_AGENT, "hpc-demo"), (L_KIND, "antigravity")]);

        let agents = herdr.agent_list().unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].agent, "agy");

        let single = herdr.agent("hp-demo-1").unwrap();
        assert_eq!(single.agent, "agy");
        assert_eq!(herdr.agent_kind("hp-demo-1").as_deref(), Some("agy"));
    }

    #[test]
    fn sync_session_label_falls_back_to_status_app_when_kind_label_is_missing() {
        let runner = crate::runner::fake::FakeRunner::new();
        let herdr = Core::new("hc", "", &runner);
        let conv = "cdc0a506-f69e-4fa1-85e6-714da113562b";
        runner.on(
            "--json get t9",
            crate::runner::fake::ok(
                r#"{"address":"t9","name":"hp-demo-here","labels":{"hp_lane":"c-1"},"status":{"state":"done","app":"antigravity"},"state":"live"}"#,
            ),
        );
        runner.on("--json label t9", crate::runner::fake::ok("{}"));

        assert!(herdr.sync_session_label("t9", conv).unwrap());
        assert_eq!(runner.count(&format!("label t9 {L_SESSION}={conv}")), 1);
    }

    #[test]
    fn agent_prompt_started_distinguishes_started_false_from_true_and_omitted() {
        let runner = crate::runner::fake::FakeRunner::new();
        let herdr = Core::new("hc", "", &runner);

        runner.on("send p1", crate::runner::fake::ok(r#"{"started": false}"#));
        assert!(!herdr.agent_prompt_started("p1", "hi").unwrap());

        runner.on("send p2", crate::runner::fake::ok(r#"{"started": true}"#));
        assert!(herdr.agent_prompt_started("p2", "hi").unwrap());

        runner.on("send p3", crate::runner::fake::ok(r#"{}"#));
        assert!(herdr.agent_prompt_started("p3", "hi").unwrap());
    }

    #[test]
    fn next_name_truncates_long_slug_before_suffix_and_bounds_retries() {
        let long_label = "a-very-long-project-name-exceeding-twenty-nine-characters-中文";
        let first = next_name_with(long_label, &[], |_| "abcdef".to_string()).unwrap();
        assert!(first.len() <= 32, "name `{first}` exceeded 32 chars");
        assert!(first.starts_with("hp-"), "{first}");
        assert!(first.ends_with("-abcdef"), "random 6-hex suffix must not be cut: {first}");

        // Existing collision resolves on the next attempt because the suffix is preserved.
        let second = next_name_with(long_label, std::slice::from_ref(&first), |attempt| {
            if attempt == 0 { "abcdef".into() } else { "123456".into() }
        })
        .unwrap();
        assert_ne!(second, first);
        assert!(second.len() <= 32, "{second}");
        assert!(second.ends_with("-123456"), "{second}");

        // Exhausting all attempts returns an error instead of looping forever.
        let err = next_name_with(long_label, std::slice::from_ref(&first), |_| "abcdef".to_string()).unwrap_err();
        assert_eq!(err.code, "failed");
        assert!(err.message.contains("after"), "{err}");
    }

    #[test]
    fn send_keys_and_interrupt_only_invalidate_target_pane_in_held_view() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("t1", "/r/a", &[("hp_ws", "sp1")]);
        fake.terminal("t2", "/r/b", &[("hp_ws", "sp1")]);

        view::begin();
        assert_eq!(herdr.terminals().unwrap().len(), 2);
        let connect_count = || fake.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count();
        let get_count = |pane: &str| fake.calls.borrow().iter().filter(|c| c.as_str() == format!("hc --json get {pane}")).count();
        assert_eq!(connect_count(), 1);
        assert_eq!(get_count("t1"), 0);
        assert_eq!(get_count("t2"), 0);

        // send/keys/interrupt only forget the target pane (`t1`), keeping the session list and `t2` cached.
        herdr.agent_prompt_started("t1", "hello").unwrap();
        assert_eq!(herdr.terminals().unwrap().len(), 2);
        assert_eq!(connect_count(), 1, "send must not drop session terminal list");
        assert_eq!(get_count("t1"), 1, "target pane must be refreshed");
        assert_eq!(get_count("t2"), 0, "other panes must stay cached");

        herdr.agent_send_keys("t1", &["enter".to_string()]).unwrap();
        assert_eq!(herdr.terminals().unwrap().len(), 2);
        assert_eq!(connect_count(), 1);
        assert_eq!(get_count("t1"), 2);
        assert_eq!(get_count("t2"), 0);

        herdr.interrupt("t1").unwrap();
        assert_eq!(herdr.terminals().unwrap().len(), 2);
        assert_eq!(connect_count(), 1);
        assert_eq!(get_count("t1"), 3);
        assert_eq!(get_count("t2"), 0);

        view::end();
    }

    #[test]
    fn agent_command_uses_harness_executable_and_spec_matches_executable() {
        let cursor_cmd = agent_command("cursor", &["--force".to_string()]);
        assert!(cursor_cmd.contains("cursor-agent"), "cursor must launch cursor-agent: {cursor_cmd}");
        let kiro_cmd = agent_command("kiro", &[]);
        assert!(kiro_cmd.contains("kiro-cli"), "kiro must launch kiro-cli: {kiro_cmd}");

        assert_eq!(crate::harness::spec("cursor-agent").map(|s| s.kind), Some("cursor"));
        assert_eq!(crate::harness::spec("kiro-cli").map(|s| s.kind), Some("kiro"));
        assert_eq!(crate::harness::canonical_kind("cursor-agent"), "cursor");
        assert_eq!(crate::harness::canonical_kind("kiro-cli"), "kiro");
    }

    #[test]
    fn send_and_keys_pass_double_dash_before_dash_prefixed_payload() {
        let runner = crate::runner::fake::FakeRunner::new();
        let herdr = Core::new("hc", "", &runner);
        runner.on("send p1 -- - list item", crate::runner::fake::ok(r#"{"started": true}"#));
        runner.on("keys p1 -- -x", crate::runner::fake::ok("{}"));

        assert!(herdr.agent_prompt_started("p1", "- list item").unwrap());
        herdr.agent_prompt_confirmed("p1", "- list item").unwrap();
        herdr.pane_send_text("p1", "- list item").unwrap();
        herdr.agent_send_keys("p1", &["-x".to_string()]).unwrap();
        assert_eq!(runner.count("send p1 -- - list item"), 3);
        assert_eq!(runner.count("keys p1 -- -x"), 1);
    }

    #[test]
    fn view_relabel_matches_name_and_address_and_removes_empty_values() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        let term = fake.terminal("hp-demo-1", "/r/a", &[(L_WS, "sp1"), (L_WS_LABEL, "Old")]);

        view::begin();
        // Cache term under its name `hp-demo-1`.
        assert_eq!(herdr.terminals().unwrap().len(), 1);
        // Relabel via its address (`t1`): must patch the cached entry keyed by name.
        herdr.set_labels(&term.address, &[(L_WS_LABEL.to_string(), "New".to_string())]).unwrap();
        assert_eq!(herdr.workspace_label("sp1").unwrap(), "New");
        // Clear label via address: must remove the key rather than leaving "".
        herdr.clear_labels(&term.address, &[L_WS_LABEL]).unwrap();
        let cached = view::term("", "hp-demo-1").unwrap();
        assert!(!cached.labels.contains_key(L_WS_LABEL), "empty value must remove label from cached term: {:?}", cached.labels);
        view::end();
    }

    #[test]
    fn sync_agy_session_fetches_fresh_state_and_persists_to_project_records() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let project = crate::project::create(&root, "demo", vec![]).unwrap();
        let fake = crate::fake_hc::FakeCore::new();
        let dir = project.dir().to_string_lossy().into_owned();
        let coord_conv = "cdc0a506-f69e-4fa1-85e6-714da113562b";
        let subagent_conv = "58210f08-dbe3-4016-ab49-8d8d93ec6f4e";

        let term = fake.terminal(
            "hp-demo-1",
            &dir,
            &[
                (L_AGENT, "hpc-demo"),
                (L_KIND, "agy"),
                (crate::labels::PROJECT_TOKEN, "demo"),
                (crate::lanes::TOKEN, "c-1"),
            ],
        );
        crate::lanes::Registry::ensure_written(&project).unwrap();
        crate::lanes::Registry::update(&project, |reg| {
            reg.lanes[0].pane_id = term.name.clone();
            reg.lanes[0].profile = "agy".into();
        })
        .unwrap();
        project
            .update_coordinator(|c| {
                c.pane_id = term.name.clone();
                c.agent = "agy".into();
            })
            .unwrap();

        // Populate view cache with stale empty `hp_session`.
        view::begin();
        let herdr = Core::new("hc", "", &fake);
        let _ = herdr.terminals().unwrap();

        // First sync writes `hp_session` AND immediately persists to lanes.json + coordinator.json.
        let env_coord = crate::paths::Env::for_test(
            home.path(),
            &[("HC_TERMINAL_ID", term.address.as_str()), ("ANTIGRAVITY_CONVERSATION_ID", coord_conv)],
        );
        let ctx_coord = crate::paths::Ctx {
            env: &env_coord,
            root: root.clone(),
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        assert!(sync_agy_session(&ctx_coord), "first sync writes hp_session");
        let reg = crate::lanes::Registry::load(&project).unwrap();
        assert_eq!(reg.lanes[0].agent_session, coord_conv);
        assert_eq!(reg.lanes[0].agent_session_kind, "agy");
        let coord = project.coordinator().unwrap();
        assert_eq!(coord.agent_session, coord_conv);
        assert_eq!(coord.agent_session_kind, "agy");

        // Even if the in-process view cache were stale (missing `hp_session`), a second writer
        // (same-pane subagent) fetches fresh `hc get` and refuses to overwrite the valid UUIDv4.
        view::relabel("", &term.address, &[(L_SESSION, "")]);
        let before_labels = fake.calls.borrow().iter().filter(|c| c.contains(" label ")).count();
        let env_sub = crate::paths::Env::for_test(
            home.path(),
            &[("HC_TERMINAL_ID", term.address.as_str()), ("ANTIGRAVITY_CONVERSATION_ID", subagent_conv)],
        );
        let ctx_sub = crate::paths::Ctx {
            env: &env_sub,
            root: root.clone(),
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        assert!(!sync_agy_session(&ctx_sub), "fresh hc get sees existing valid UUIDv4 and blocks subagent overwrite");
        let after_labels = fake.calls.borrow().iter().filter(|c| c.contains(" label ")).count();
        assert_eq!(before_labels, after_labels);
        view::end();
    }

    #[test]
    fn interrupt_parses_all_core_outcomes() {
        assert_eq!(InterruptOutcome::parse("stopped"), InterruptOutcome::Stopped);
        assert_eq!(InterruptOutcome::parse("nothing_to_stop"), InterruptOutcome::Stopped);
        assert_eq!(InterruptOutcome::parse("exited"), InterruptOutcome::Exited);
        assert_eq!(InterruptOutcome::parse("still_working"), InterruptOutcome::StillWorking);
        assert_eq!(InterruptOutcome::parse("unknown"), InterruptOutcome::Unknown);
        assert_eq!(InterruptOutcome::parse(""), InterruptOutcome::Unknown);

        assert!(InterruptOutcome::Stopped.confirmed_stopped());
        assert!(InterruptOutcome::Exited.confirmed_stopped());
        assert!(!InterruptOutcome::StillWorking.confirmed_stopped());
        assert!(!InterruptOutcome::Unknown.confirmed_stopped());

        let runner = crate::runner::fake::FakeRunner::new();
        let herdr = Core::new("hc", "", &runner);
        runner.on("interrupt t1", crate::runner::fake::ok(r#"{"key":"esc","outcome":"still_working"}"#));
        assert_eq!(herdr.interrupt("t1").unwrap(), InterruptOutcome::StillWorking);
    }

    #[test]
    fn ready_for_brief_accepts_error_when_interactive_and_prompt_box_known() {
        let mut agent = Agent {
            agent: "agy".into(),
            agent_status: "error".into(),
            interactive_ready: true,
            ..Default::default()
        };
        assert!(agent.ready_for_brief("agy"));
        assert!(!agent.ready_for_brief("unknown-harness"));
        agent.interactive_ready = false;
        assert!(!agent.ready_for_brief("agy"));
    }

    #[test]
    fn terminals_uses_single_hc_connect_rpc_and_parses_full_records() {
        let runner = crate::runner::fake::FakeRunner::new();
        let rpc_reply = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "hidden_finished": 2,
                "machines": [],
                "terminals": [
                    {
                        "address": "t10",
                        "name": "hp-demo-1",
                        "cwd": "/tmp/demo",
                        "foreground": {"argv": ["agy"], "cwd": "/tmp/demo/sub", "name": "agy", "pid": 4242},
                        "keep": true,
                        "labels": {
                            "hp_project": "demo",
                            "hp_ws": "sp1",
                            "hp_agent": "hpc-demo",
                            "hp_kind": "agy"
                        },
                        "state": "live",
                        "reported": true,
                        "status": {"app": "antigravity", "state": "done", "msg": "ready"},
                        "status_ms": 1796460202205u64,
                        "turn": 7,
                        "reason": null,
                        "pid": 1001,
                        "exit_code": null
                    }
                ]
            }
        });
        runner.on("hc connect", crate::runner::fake::ok(&format!("{rpc_reply}\n")));

        let herdr = Core::new("hc", "work", &runner);
        let terms = herdr.terminals().unwrap();
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0].address, "t10");
        assert_eq!(terms[0].name.as_deref(), Some("hp-demo-1"));
        assert_eq!(terms[0].cwd(), "/tmp/demo");
        assert_eq!(terms[0].foreground_cwd(), "/tmp/demo/sub");
        assert_eq!(terms[0].status_ms, Some(1796460202205));
        assert_eq!(terms[0].label("hp_project"), "demo");
        assert_eq!(terms[0].label("hp_kind"), "agy");
        assert_eq!(terms[0].turn, 7);
        assert!(terms[0].reported);
        let status = terms[0].status.as_ref().unwrap();
        assert_eq!(status.state, "done");
        assert_eq!(status.app.as_deref(), Some("antigravity"));
        assert_eq!(status.msg.as_deref(), Some("ready"));

        assert_eq!(runner.count("hc connect"), 1);
        assert_eq!(runner.count("hc --json ls"), 0);
        assert_eq!(runner.count("hc --json get"), 0);
        let call = &runner.calls.borrow()[0];
        assert_eq!(call.args, vec!["connect", "--session", "work"]);
        assert!(call.stdin.as_deref().unwrap_or("").contains("\"terminal.list\""));
    }

    #[test]
    fn terminals_falls_back_to_ls_and_get_when_hc_connect_fails() {
        // Case 1: FakeCore with connect disabled (non-zero unsupported error).
        let fake = crate::fake_hc::FakeCore::new();
        fake.disable_connect();
        fake.terminal("hp-demo-1", "/tmp/demo", &[("hp_project", "demo"), ("hp_ws", "sp1")]);
        fake.set_status("hp-demo-1", "idle");

        let herdr = Core::new("hc", "", &fake);
        let terms = herdr.terminals().unwrap();
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0].pane_id(), "hp-demo-1");
        assert_eq!(terms[0].label("hp_project"), "demo");
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count(), 1);
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.as_str() == "hc --json ls").count(), 1);
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.starts_with("hc --json get")).count(), 1);

        // Case 2: Scripted FakeRunner that only mocks `ls` and `get` (no rule for `connect`).
        let runner = crate::runner::fake::FakeRunner::new();
        runner.on("ls", crate::runner::fake::ok(r#"{"terminals":[{"address":"t1","name":"hp-a"}]}"#));
        runner.on(
            "get hp-a",
            crate::runner::fake::ok(r#"{"address":"t1","name":"hp-a","labels":{"hp_project":"a"},"cwd":"/tmp/a","state":"live","turn":2,"reason":null}"#),
        );
        let herdr2 = Core::new("hc", "", &runner);
        let terms2 = herdr2.terminals().unwrap();
        assert_eq!(terms2.len(), 1);
        assert_eq!(terms2[0].label("hp_project"), "a");
        assert_eq!(terms2[0].turn, 2);
    }

    #[test]
    fn terminals_excludes_remote_addresses_containing_slash() {
        let fake = crate::fake_hc::FakeCore::new();
        fake.terminal("hp-local-1", "/tmp/local", &[("hp_project", "demo")]);
        {
            let mut terms = fake.terminals.borrow_mut();
            terms.push(crate::fake_hc::Terminal {
                address: "box/t7".into(),
                name: String::new(),
                cwd: "/home/dev/demo".into(),
                state: "live".into(),
                ..Default::default()
            });
            terms.push(crate::fake_hc::Terminal {
                address: "t9".into(),
                name: "peer/hp-remote".into(),
                cwd: "/home/dev/demo".into(),
                state: "live".into(),
                ..Default::default()
            });
        }

        let herdr = Core::new("hc", "", &fake);
        let terms = herdr.terminals().unwrap();
        assert_eq!(terms.len(), 1, "remote terminals with '/' must be excluded: {terms:?}");
        assert_eq!(terms[0].pane_id(), "hp-local-1");
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count(), 1);
        assert_eq!(fake.calls.borrow().iter().filter(|c| c.starts_with("hc --json get")).count(), 0);
    }

    #[test]
    fn row_ids_filters_remote_terminals_and_keeps_local() {
        let runner = crate::runner::fake::FakeRunner::new();
        let herdr = Core::new("hc", "", &runner);
        runner.on(
            "hc --json ls",
            crate::runner::fake::ok(
                &serde_json::json!({
                    "terminals": [
                        {"address": "t1", "name": null},
                        {"address": "t2", "name": "hp-demo-1"},
                        {"address": "vps/t1", "name": null},
                        {"address": "vps/t2", "name": "vps/hp-remote"},
                        {"address": "home-mac/t3", "name": "hp-remote-named"}
                    ]
                })
                .to_string(),
            ),
        );
        let ids = herdr.row_ids().unwrap();
        assert_eq!(ids, vec!["t1", "hp-demo-1"]);

        assert!(is_app_space("sp123"));
        assert!(!is_app_space("vps/sp123"));
        assert!(!is_app_space("sp123/extra"));
        assert!(!is_app_space("hpw-demo-1"));
    }

    #[test]
    fn foreground_cwd_and_status_ms_parsed_from_hc_get() {
        let fake = crate::fake_hc::FakeCore::new();
        let t1 = fake.terminal("hp-fg-1", "/launch/dir", &[(L_AGENT, "hpc-demo"), (L_KIND, "pi")]);
        fake.set_status(&t1.name, "idle");
        fake.set_foreground_cwd(&t1.name, Some("/work/subdir"));
        fake.set_status_ms(&t1.name, Some(1_700_000_000_500));

        let t2 = fake.terminal("hp-fg-2", "/fallback/dir", &[(L_AGENT, "hpc-demo-2"), (L_KIND, "pi")]);
        fake.set_status(&t2.name, "done");

        let herdr = Core::new("hc", "", &fake);
        let (agents, panes) = herdr.lists().unwrap();
        let a1 = agents.iter().find(|a| a.pane_id == "hp-fg-1").unwrap();
        assert_eq!(a1.cwd, "/launch/dir");
        assert_eq!(a1.foreground_cwd, "/work/subdir");
        assert!(a1.works_in("/work/subdir"));
        assert!(!a1.works_in("/launch/dir"));
        assert_eq!(a1.status_ms, Some(1_700_000_000_500));
        assert_eq!(status_ms_timestamp(a1.status_ms).as_deref(), Some("2023-11-14T22:13:20Z"));

        let p1 = panes.iter().find(|p| p.pane_id == "hp-fg-1").unwrap();
        assert_eq!(p1.cwd, "/launch/dir");
        assert_eq!(p1.foreground_cwd, "/work/subdir");

        let a2 = agents.iter().find(|a| a.pane_id == "hp-fg-2").unwrap();
        assert_eq!(a2.cwd, "/fallback/dir");
        assert_eq!(a2.foreground_cwd, "/fallback/dir");
        assert_eq!(a2.status_ms, None);
        assert_eq!(status_ms_timestamp(None), None);
        assert_eq!(status_ms_timestamp(Some(0)), None);
    }

    #[test]
    fn agent_focus_uses_herdr_app_when_running_and_falls_back_when_headless() {
        // Running herdr-app: resolves terminal name -> address and calls agent.focus.
        let runner = crate::runner::fake::FakeRunner::new();
        runner.on("status", crate::runner::fake::ok("{}"));
        runner.on(
            "hc --json get hp-demo-1",
            crate::runner::fake::ok(r#"{"address":"t7","name":"hp-demo-1","state":"live"}"#),
        );
        runner.on("do agent.focus --terminal t7", crate::runner::fake::ok("{}"));
        let herdr = Core::new("hc", "", &runner);
        assert!(herdr.focus_via_app("hp-demo-1"));
        assert!(herdr.agent_focus("hp-demo-1").is_ok());
        assert!(runner.count("do agent.focus --terminal t7") >= 2);

        // Headless (herdr-app status fails): does not invoke agent.focus, falls back cleanly.
        let headless = crate::runner::fake::FakeRunner::new();
        headless.on("status", crate::runner::fake::fail(1, "not running"));
        let herdr_headless = Core::new("hc", "", &headless);
        assert!(!herdr_headless.focus_via_app("hp-demo-1"));
        assert!(herdr_headless.agent_focus("hp-demo-1").is_ok());
        assert_eq!(headless.count("agent.focus"), 0);

        // Running herdr-app refuses agent.focus: returns false and falls back cleanly.
        let refusing = crate::runner::fake::FakeRunner::new();
        refusing.on("status", crate::runner::fake::ok("{}"));
        refusing.on(
            "hc --json get hp-demo-1",
            crate::runner::fake::ok(r#"{"address":"t7","name":"hp-demo-1","state":"live"}"#),
        );
        refusing.on("do agent.focus --terminal t7", crate::runner::fake::ok(r#"{"error":"no running terminal \"t7\""}"#));
        let herdr_refusing = Core::new("hc", "", &refusing);
        assert!(!herdr_refusing.focus_via_app("hp-demo-1"));
        assert!(herdr_refusing.agent_focus("hp-demo-1").is_ok());
    }

    #[test]
    fn start_passes_keep_flag_to_hc_run() {
        let fake = crate::fake_hc::FakeCore::new();
        let herdr = Core::new("hc", "", &fake);
        let _ = herdr.workspace_create(Path::new("/tmp"), "demo", "c-1").unwrap();
        let run_call = fake
            .calls
            .borrow()
            .iter()
            .find(|c| c.contains(" run "))
            .cloned()
            .expect("expected hc run call");
        assert!(run_call.contains("--bg") && run_call.contains("--keep"), "hc run must pass --bg --keep: {run_call}");
    }

    #[test]
    fn read_output_parses_complete_and_why_variants() {
        let runner = crate::runner::fake::FakeRunner::new();
        let herdr = Core::new("hc", "", &runner);

        runner.on(
            "read t1 --lines 50",
            crate::runner::fake::ok(r#"{"text":"line1\nline2","complete":false,"why":"gap"}"#),
        );
        let out = herdr.agent_read_detail("t1", Some(50)).unwrap();
        assert_eq!(out.text, "line1\nline2");
        assert!(!out.complete);
        assert_eq!(out.why.as_deref(), Some("gap"));
        assert_eq!(out.incomplete_note().as_deref(), Some("[incomplete read: gap]"));
        assert_eq!(herdr.agent_read("t1", Some(50)).unwrap(), "line1\nline2");

        for why in ["gap", "unaligned", "working", "blocked", "error"] {
            let parsed = ReadOutput::from_json(&serde_json::json!({
                "text": "partial",
                "complete": false,
                "why": why,
            }));
            assert!(!parsed.complete);
            assert_eq!(parsed.why.as_deref(), Some(why));
            assert_eq!(parsed.incomplete_note().as_deref(), Some(format!("[incomplete read: {why}]").as_str()));
        }

        // Omitted `complete` defaults to true (backwards compatibility).
        let legacy = ReadOutput::from_json(&serde_json::json!({"text": "ok"}));
        assert!(legacy.complete);
        assert_eq!(legacy.why, None);
        assert_eq!(legacy.incomplete_note(), None);
    }
}
