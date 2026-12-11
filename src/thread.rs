//! Thread records, ids, briefs, groups and the copy home.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::{Agent, Pane, ready_state};
use crate::project::{self, Project, slugify, write_atomic};
use crate::runner::{Cmd, Runner};

pub const STARTING_TIMEOUT_SECS: i64 = 300;
pub const BLOCKED_DEBOUNCE_SECS: i64 = 30;
pub const NOT_READY_SECS: i64 = 60;
/// Grace period after `finish_placement` writes `pane_id` + `last_group = "working"`
/// before a stale pane snapshot (or unsettled pane cwd) can classify a freshly
/// placed or restarted thread as `WaitingOnYou` (`pane closed`).
pub const PANE_STARTUP_GRACE_SECS: i64 = 15;
/// How much of `MEMORY.md` plus explicitly attached `--memory` files one brief
/// inlines, in UTF-8 bytes: what is left over is listed by name. Bytes, not
/// characters, because the reader (`read`, in pi) cuts at 51_200 bytes: 30_000
/// bytes of memory plus the other sections keeps every brief under that, so one
/// read gets it all.
pub const MEMORY_CAP_BYTES: usize = 30_000;
/// Maximum byte budget for the `MEMORY.md` index inlined into a thread brief,
/// leaving at least 20 KB+ of `MEMORY_CAP_BYTES` for any explicitly attached
/// `--memory` files.
pub const MEMORY_INDEX_CAP_BYTES: usize = 8_000;
/// Maximum byte length for a single `MEMORY.md` index line inlined into a brief.
const MEMORY_INDEX_LINE_CAP_BYTES: usize = 200;
pub const LIBRARY_CAP_KB: u64 = 50 * 1024;
pub const MAX_LAUNCH_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Starting,
    Open,
    Failed,
    Resolved,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Worktree,
    /// A folder of the thread's own, `threads/<id>/`, with no repository: the
    /// default for a thread started without `--repo`. It is a tab of the
    /// project's thread Space like every other kind — no kind has a Space of
    /// its own (`docs/thread-space.md`). `tab` and `home` are its old names:
    /// `#[serde(alias)]` keeps every record written under them readable (a
    /// record is read on every tick, so a value that failed to parse would
    /// make the thread vanish), and [`Kind::parse`] still accepts them from
    /// the command line.
    #[serde(alias = "home", alias = "tab")]
    Local,
    /// The repository's main checkout, no branch of its own, asked for with
    /// `thread start --kind checkout`.
    Checkout,
    Adopted,
}

impl Kind {
    /// `thread start --kind`. `tab` and `home` are the old names of `local`:
    /// they are accepted, mapped to it, and say so on stderr — people have the
    /// habit, and refusing them buys nothing.
    pub fn parse(text: &str) -> Result<Kind> {
        match text {
            "worktree" => Ok(Kind::Worktree),
            "local" => Ok(Kind::Local),
            "checkout" => Ok(Kind::Checkout),
            "tab" | "home" => {
                eprintln!("warning: `{text}` is the old name of `local`; use `--kind local` (same placement: a tab in the project's thread Space, on threads/<id>/)");
                Ok(Kind::Local)
            }
            other => bail!("`{other}` is not a thread kind (worktree, local or checkout; `tab` and `home` are the old names of `local`)"),
        }
    }
}

/// `threads/<id>.toml`. An empty string means "not set".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub error: String,
    pub prompt_pending: bool,
    pub launch_attempts: u32,
    /// When the ticker last ran `agent start` for this thread.
    pub launched_at: String,
    /// Times the brief was typed or its line submitted with Enter. Above zero,
    /// a copy may sit in the input box, so the screen is read before any retry.
    pub brief_attempts: u32,
    /// A sender is at work on the brief since this time (a lease: a sender
    /// that died leaves it to expire).
    pub brief_claimed: String,
    /// The agent's state sequence and screen when first seen ready, and when:
    /// the brief waits until both stayed the same for a moment.
    pub brief_seen: String,
    pub brief_seen_at: String,
    /// The brief did not get through after its tries: the ticker stopped and
    /// an inbox item says so; `thread brief` still sends it.
    pub brief_stuck: bool,
    pub kind: Kind,
    pub repo: String,
    pub origin: String,
    pub branch: String,
    pub base: String,
    pub worktree_path: String,
    pub thread_dir: String,
    /// The Space this thread's tab is in: the project's thread Space,
    /// `<display name> Threads`, shared by every thread of the project since
    /// t-0062 (`docs/thread-space.md`).
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    /// The Herdr agent kind: the profile's harness.
    pub agent: String,
    /// The profile the ticker launches the agent with, checked against the
    /// project's allow-list again at every launch. Empty on a thread started
    /// before profiles: it launches as the built-in `agent` plus `agent_args`.
    pub profile: String,
    /// Native resume identity from this worker's own harness and launch profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session: Option<NativeSession>,
    /// Before profiles: a model flag for the agent CLI (checked again by the
    /// ticker). New threads leave it empty.
    pub agent_args: Vec<String>,
    pub agent_name: String,
    pub cwd: String,
    pub created: String,
    pub updated: String,
    pub last_state: String,
    pub last_state_change: String,
    pub last_group: String,
    pub report_hash: String,
    pub last_report_change: String,
    pub last_review_item_hash: String,
    pub acked_report_hash: String,
    pub pr: String,
    pub pr_state: String,
    pub pr_review: String,
    /// Head commit OID of the tracked pull request when last observed (persisted
    /// on the thread record so `sweep` still recognizes merged-PR orphan branches
    /// after `State::prune_closed_threads` drops `state.prs` for resolved threads).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pr_head_oid: String,
    pub resolved_reason: String,
    /// Set by `clean` when the thread was resolved but its agent was still
    /// listed after the cleanup: the record keeps the fact, so a resolve that
    /// left a process running never reads as a clean close (`thread show`
    /// prints it, `thread list` shows it as the resolved row's note).
    pub stray_agent: String,
    /// The sidebar's line 3 as the ticker last computed it (`needs you · ~55%`).
    pub state_line: String,
    /// Resolved with `--keep-worktree`: `sweep` leaves the worktree alone.
    pub kept_worktree: bool,
    /// The ticker backfilled this worktree's shared `.agents` link into the
    /// repository's `info/exclude` (a thread placed before `prepare` wrote
    /// it); checked once per thread, not every tick.
    pub agents_excluded: bool,
    /// The agent's own last activity (local threads).
    pub activity: String,
    /// The lane this thread belongs to: its **id**, never its name, so
    /// renaming a lane touches no thread file (`docs/lanes.md` §4.2). Empty
    /// on every record written before lanes; empty reads as the default lane,
    /// which is why nothing needs migrating (§10). `threads::start` and
    /// `adopt::adopt` write it once, at creation, from the initiating
    /// coordinator's lane; no other path ever rewrites it.
    pub lane: String,
    /// Upstream thread ids this thread waits on before launching (`--after`).
    /// Empty on ordinary threads; skipped when empty for backwards compatibility.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
    /// Project memory files explicitly requested for inlining via `--memory`
    /// (normalized filenames under `memory/`, e.g. `decisions.md`).
    /// Empty on ordinary threads; skipped when empty for backwards compatibility.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memory_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeSession {
    pub id: String,
    pub kind: String,
    pub profile: String,
}

impl NativeSession {
    pub fn matches(&self, kind: &str, profile: &str) -> bool {
        !self.id.is_empty() && self.kind == kind && self.profile == profile
    }
}

fn is_cancelled_or_abandoned_reason(reason: &str) -> bool {
    matches!(reason, "cancelled while queued" | "abandoned")
}

impl Thread {
    pub fn report_path(&self) -> String {
        format!("{}/report.md", self.thread_dir)
    }

    pub fn library_path(&self) -> String {
        format!("{}/library", self.thread_dir)
    }

    /// True when this thread is waiting on upstream `--after` dependencies and
    /// has not yet had a terminal/pane placed.
    pub fn is_queued(&self) -> bool {
        self.status == Status::Open && !self.after.is_empty() && self.pane_id.is_empty()
    }

    /// Enriched display note for `hp thread list`, `hp thread show`, and `hp context`
    /// while queued, showing each upstream thread's current state or block reason.
    pub fn queued_note_with(&self, threads: &[Thread], now: jiff::Timestamp) -> Option<String> {
        if !self.is_queued() {
            return None;
        }
        let parts: Vec<String> = self
            .after
            .iter()
            .map(|dep_id| {
                let Some(dep) = threads.iter().find(|t| t.id == *dep_id) else {
                    return format!("{dep_id} (missing)");
                };
                if dep.status == Status::Resolved && dep.error.is_empty() {
                    if is_cancelled_or_abandoned_reason(&dep.resolved_reason) {
                        return format!("{dep_id} (blocked: {})", dep.resolved_reason);
                    }
                    return format!("{dep_id} (resolved)");
                }
                if dep.status == Status::Failed || !dep.error.is_empty() || dep.brief_stuck || dep.last_state == "error" {
                    let why = if !dep.error.is_empty() {
                        format!("blocked: failed: {}", dep.error)
                    } else if dep.brief_stuck {
                        "blocked: brief stuck".to_string()
                    } else if dep.status == Status::Failed {
                        "blocked: failed".to_string()
                    } else {
                        "blocked: error".to_string()
                    };
                    return format!("{dep_id} ({why})");
                }
                let state = if dep.is_queued() {
                    "queued"
                } else if !dep.last_state.is_empty() {
                    dep.last_state.as_str()
                } else if dep.status == Status::Starting {
                    "starting"
                } else if !dep.last_group.is_empty() {
                    dep.last_group.as_str()
                } else {
                    "open"
                };
                let stamp = if !dep.last_state_change.is_empty() {
                    dep.last_state_change.as_str()
                } else {
                    dep.updated.as_str()
                };
                let secs = seconds_since(stamp, now);
                if secs > 0 {
                    format!("{dep_id} ({state} {})", short_age(secs))
                } else {
                    format!("{dep_id} ({state})")
                }
            })
            .collect();
        Some(format!("queued after {}", parts.join(", ")))
    }
}

fn short_age(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

pub fn validate_id(id: &str) -> Result<()> {
    let digits = id.strip_prefix("t-").unwrap_or("");
    if digits.len() < 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
        bail!("`{id}` is not a thread id (expected the form t-0001)");
    }
    Ok(())
}

fn threads_dir(project: &Project) -> PathBuf {
    project.dir().join("threads")
}

pub fn record_path(project: &Project, id: &str) -> PathBuf {
    threads_dir(project).join(format!("{id}.toml"))
}

pub fn task_path(project: &Project, id: &str) -> PathBuf {
    threads_dir(project).join(format!("{id}.task.md"))
}

pub fn home_report_path(project: &Project, id: &str) -> PathBuf {
    threads_dir(project).join(format!("{id}.md"))
}

/// All transitive upstream thread ids reachable from `after`.
pub fn after_ancestors(project: &Project, after: &[String]) -> std::collections::BTreeSet<String> {
    let mut ancestors = std::collections::BTreeSet::new();
    if after.is_empty() {
        return ancestors;
    }
    let graph: std::collections::BTreeMap<String, Vec<String>> = list(project)
        .into_iter()
        .map(|t| (t.id, t.after))
        .collect();
    let mut stack: Vec<String> = after.to_vec();
    while let Some(id) = stack.pop() {
        if ancestors.insert(id.clone())
            && let Some(deps) = graph.get(&id)
        {
            for dep in deps {
                if !ancestors.contains(dep) {
                    stack.push(dep.clone());
                }
            }
        }
    }
    ancestors
}

/// Outcome of checking a thread's `--after` dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamStatus {
    /// Every upstream thread is `Resolved` with no error.
    Ready,
    /// At least one upstream thread is still running/starting/queued, and none
    /// have failed or stalled.
    Waiting,
    /// One or more upstream threads failed, stalled, errored, or are missing.
    Blocked(Vec<String>),
}

/// Validates `--after` thread ids: every referenced thread must exist, and the
/// resulting dependency graph must remain acyclic. Returns deduplicated ids in
/// their original order.
pub fn validate_after(project: &Project, self_id: &str, after: &[String]) -> Result<Vec<String>> {
    let mut deduped = Vec::new();
    for raw in after {
        let id = raw.trim();
        validate_id(id)?;
        if !self_id.is_empty() && id == self_id {
            bail!("thread `{self_id}` cannot depend on itself via --after");
        }
        let _ = load(project, id)?;
        if !deduped.iter().any(|existing: &String| existing == id) {
            deduped.push(id.to_string());
        }
    }
    if deduped.is_empty() {
        return Ok(deduped);
    }
    let mut graph: std::collections::BTreeMap<String, Vec<String>> = list(project)
        .into_iter()
        .map(|t| (t.id, t.after))
        .collect();
    if !self_id.is_empty() {
        graph.insert(self_id.to_string(), deduped.clone());
    }
    fn visit(
        node: &str,
        graph: &std::collections::BTreeMap<String, Vec<String>>,
        visiting: &mut std::collections::BTreeSet<String>,
        visited: &mut std::collections::BTreeSet<String>,
    ) -> Result<()> {
        if !visiting.insert(node.to_string()) {
            bail!("--after dependency cycle detected involving `{node}`");
        }
        if let Some(deps) = graph.get(node) {
            for dep in deps {
                if !visited.contains(dep) {
                    visit(dep, graph, visiting, visited)?;
                }
            }
        }
        visiting.remove(node);
        visited.insert(node.to_string());
        Ok(())
    }
    let mut visiting = std::collections::BTreeSet::new();
    let mut visited = std::collections::BTreeSet::new();
    if !self_id.is_empty() {
        visit(self_id, &graph, &mut visiting, &mut visited)?;
    } else {
        for dep in &deduped {
            if !visited.contains(dep) {
                visit(dep, &graph, &mut visiting, &mut visited)?;
            }
        }
    }
    Ok(deduped)
}

/// Checks whether a thread's `--after` dependencies are all resolved without
/// error, still in progress, or blocked by a failed/stuck/cancelled/abandoned upstream.
pub fn upstream_status(project: &Project, after: &[String]) -> UpstreamStatus {
    if after.is_empty() {
        return UpstreamStatus::Ready;
    }
    let mut blocked = Vec::new();
    let mut waiting = false;
    for dep_id in after {
        match load(project, dep_id) {
            Err(_) => blocked.push(format!("{dep_id} (missing)")),
            Ok(dep) => classify_upstream_dep(dep_id, &dep, &mut blocked, &mut waiting),
        }
    }
    finish_upstream_status(blocked, waiting)
}

/// Same as [`upstream_status`], using an already-loaded slice of threads.
pub fn upstream_status_from(threads: &[Thread], after: &[String]) -> UpstreamStatus {
    if after.is_empty() {
        return UpstreamStatus::Ready;
    }
    let mut blocked = Vec::new();
    let mut waiting = false;
    for dep_id in after {
        match threads.iter().find(|t| t.id == *dep_id) {
            None => blocked.push(format!("{dep_id} (missing)")),
            Some(dep) => classify_upstream_dep(dep_id, dep, &mut blocked, &mut waiting),
        }
    }
    finish_upstream_status(blocked, waiting)
}

fn classify_upstream_dep(dep_id: &str, dep: &Thread, blocked: &mut Vec<String>, waiting: &mut bool) {
    if dep.status == Status::Resolved && dep.error.is_empty() {
        if is_cancelled_or_abandoned_reason(&dep.resolved_reason) {
            blocked.push(format!("{dep_id} ({})", dep.resolved_reason));
        }
        return;
    }
    if dep.status == Status::Failed || !dep.error.is_empty() || dep.brief_stuck || dep.last_state == "error" {
        let why = if !dep.error.is_empty() {
            format!("failed: {}", dep.error)
        } else if dep.brief_stuck {
            "brief stuck".to_string()
        } else if dep.status == Status::Failed {
            "failed".to_string()
        } else {
            "error".to_string()
        };
        blocked.push(format!("{dep_id} ({why})"));
    } else {
        *waiting = true;
    }
}

fn finish_upstream_status(blocked: Vec<String>, waiting: bool) -> UpstreamStatus {
    if !blocked.is_empty() {
        UpstreamStatus::Blocked(blocked)
    } else if waiting {
        UpstreamStatus::Waiting
    } else {
        UpstreamStatus::Ready
    }
}

/// Renders the `# Upstream reports` section listing each upstream thread's
/// home report path (`threads/<id>.md`), or a clear note when the upstream
/// thread resolved without writing a report file.
pub fn upstream_reports_section(project: &Project, after: &[String]) -> String {
    if after.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n# Upstream reports\n\n");
    for dep_id in after {
        let rel = format!("threads/{dep_id}.md");
        let abs = home_report_path(project, dep_id);
        let dep = load(project, dep_id).ok();
        let title = dep
            .as_ref()
            .map(|t| t.title.as_str())
            .filter(|t| !t.is_empty());
        let label = match title {
            Some(title) => format!("{dep_id} (\"{title}\")"),
            None => dep_id.clone(),
        };
        if abs.is_file() {
            out.push_str(&format!("- {label}: `{}` (`{rel}`)\n", abs.display()));
        } else {
            let reason = dep
                .as_ref()
                .map(|t| t.resolved_reason.as_str())
                .filter(|r| !r.is_empty())
                .unwrap_or("no report written");
            out.push_str(&format!("- {label}: (no report file at `{rel}`; resolved: {reason})\n"));
        }
    }
    out
}

/// Appends `# Upstream reports` to an existing `brief.md` if it is not already
/// present.
pub fn append_upstream_reports(brief_path: &Path, project: &Project, after: &[String]) -> Result<()> {
    if after.is_empty() || !brief_path.is_file() {
        return Ok(());
    }
    let mut text = std::fs::read_to_string(brief_path)?;
    if text.lines().any(|line| line.trim() == "# Upstream reports") {
        return Ok(());
    }
    if !text.ends_with('\n') && !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&upstream_reports_section(project, after));
    write_atomic(brief_path, text.as_bytes())
}

pub fn load(project: &Project, id: &str) -> Result<Thread> {
    validate_id(id)?;
    let path = record_path(project, id);
    let text = std::fs::read_to_string(&path).with_context(|| format!("no thread `{id}` in `{}`", project.slug))?;
    toml::from_str(&text).with_context(|| format!("{} does not parse", path.display()))
}

pub fn list(project: &Project) -> Vec<Thread> {
    let Ok(entries) = std::fs::read_dir(threads_dir(project)) else {
        return Vec::new();
    };
    let mut threads: Vec<Thread> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|name| name.strip_suffix(".toml").map(str::to_string))
        .filter_map(|id| load(project, &id).ok())
        .collect();
    threads.sort_by(|a, b| a.id.cmp(&b.id));
    threads
}

fn write_record(project: &Project, thread: &Thread) -> Result<()> {
    write_atomic(&record_path(project, &thread.id), toml::to_string(thread)?.as_bytes())
}

/// Read-modify-write under the project lock: re-reads the record, lets `change`
/// touch only the fields its step owns, writes.
pub fn update(project: &Project, id: &str, change: impl FnOnce(&mut Thread)) -> Result<Thread> {
    let _lock = project.lock()?;
    update_locked(project, id, change)
}

/// The same write, for a caller that already holds `project.lock()`.
///
/// [`Project::lock`] opens the lock file each time, so a lock taken again in the
/// same process waits on the one already held and never returns: every write a
/// step makes inside somebody else's critical section has to come through here.
pub fn update_locked(project: &Project, id: &str, change: impl FnOnce(&mut Thread)) -> Result<Thread> {
    let mut thread = load(project, id)?;
    change(&mut thread);
    thread.updated = project::now();
    write_record(project, &thread)?;
    Ok(thread)
}

/// Outcome of atomically claiming a queued (or unqueued-awaiting-placement)
/// thread before creating its worktree/tab.
#[derive(Debug, Clone, PartialEq)]
pub enum QueuedClaim {
    /// Claimed under `project.lock()`: record transitioned to `Status::Starting`.
    Claimed(Thread),
    /// No longer eligible (concurrently resolved, already placed, upstream no
    /// longer ready, or no longer pending).
    Skipped,
    /// Another already-placed (or starting) `Kind::Checkout` thread occupies the
    /// same repository; defer placement until it resolves.
    CheckoutBusy { conflict_id: String, conflict_title: String },
}

/// Returns the active/starting `Kind::Checkout` thread occupying the same
/// repository as `thread`, if any.
pub fn checkout_conflict<'a>(thread: &Thread, threads: &'a [Thread]) -> Option<&'a Thread> {
    if thread.kind != Kind::Checkout || thread.repo.is_empty() {
        return None;
    }
    let canonical = std::fs::canonicalize(&thread.repo)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| thread.repo.clone());
    threads.iter().find(|other| {
        other.id != thread.id
            && other.kind == Kind::Checkout
            && matches!(other.status, Status::Open | Status::Starting)
            && (!other.pane_id.is_empty() || other.status == Status::Starting)
            && (other.repo == thread.repo
                || other.repo == canonical
                || std::fs::canonicalize(&other.repo)
                    .map(|p| p.to_string_lossy().into_owned() == canonical)
                    .unwrap_or(false))
    })
}

/// Atomically claims placement of a queued thread under `project.lock()`.
/// Prevents resurrecting a thread that was concurrently resolved after the
/// ticker's snapshot, and serializes `Kind::Checkout` placement on the same
/// repository.
pub fn claim_queued_placement(project: &Project, id: &str) -> Result<QueuedClaim> {
    let _lock = project.lock()?;
    let mut thread = load(project, id)?;
    if thread.status != Status::Open || !thread.prompt_pending || !thread.pane_id.is_empty() {
        return Ok(QueuedClaim::Skipped);
    }
    if !thread.after.is_empty() && upstream_status(project, &thread.after) != UpstreamStatus::Ready {
        return Ok(QueuedClaim::Skipped);
    }
    if thread.kind == Kind::Checkout && !thread.repo.is_empty() {
        let all = list(project);
        if let Some(conflict) = checkout_conflict(&thread, &all) {
            return Ok(QueuedClaim::CheckoutBusy {
                conflict_id: conflict.id.clone(),
                conflict_title: conflict.title.clone(),
            });
        }
    }
    thread.status = Status::Starting;
    thread.error.clear();
    thread.updated = project::now();
    write_record(project, &thread)?;
    Ok(QueuedClaim::Claimed(thread))
}

/// Atomically claims a pending launch only if the current record is still eligible.
/// This prevents a ticker snapshot taken before a restart barrier from launching it.
pub fn claim_launch(project: &Project, id: &str) -> Result<Option<Thread>> {
    let _lock = project.lock()?;
    let mut thread = load(project, id)?;
    if thread.status != Status::Open || !thread.prompt_pending {
        return Ok(None);
    }
    if thread.launch_attempts >= MAX_LAUNCH_ATTEMPTS {
        thread.status = Status::Failed;
        thread.error = format!("no `{}` agent appeared in the pane after {} launch attempts", thread.agent, MAX_LAUNCH_ATTEMPTS);
        thread.updated = project::now();
        write_record(project, &thread)?;
        return Ok(None);
    }
    thread.launch_attempts += 1;
    thread.launched_at = project::now();
    thread.updated = project::now();
    write_record(project, &thread)?;
    Ok(Some(thread))
}

/// Puts a restart behind the ticker's launch gate before changing a pane or workspace.
pub fn begin_restart(project: &Project, id: &str, change: impl FnOnce(&mut Thread)) -> Result<Thread> {
    let _lock = project.lock()?;
    let mut thread = load(project, id)?;
    if thread.status == Status::Resolved {
        bail!("{} is resolved; `thread resolve --reopen` first", thread.id);
    }
    if thread.status == Status::Open
        && thread.prompt_pending
        && thread.launch_attempts > 0
        && !thread.launched_at.is_empty()
        && seconds_since(&thread.launched_at, jiff::Timestamp::now()) < NOT_READY_SECS
    {
        bail!("{} has a pending ticker launch; wait for it to appear or fail before restarting", thread.id);
    }
    if thread.status == Status::Starting && seconds_since(&thread.updated, jiff::Timestamp::now()) < STARTING_TIMEOUT_SECS {
        bail!("{} is already restarting", thread.id);
    }
    change(&mut thread);
    thread.status = Status::Starting;
    thread.prompt_pending = false;
    thread.error.clear();
    thread.updated = project::now();
    write_record(project, &thread)?;
    Ok(thread)
}

/// Allocates the next id under the project lock and writes the first record.
pub fn allocate(project: &Project, fill: impl FnOnce(&mut Thread)) -> Result<Thread> {
    let _lock = project.lock()?;
    let next = list(project)
        .iter()
        .filter_map(|t| t.id.strip_prefix("t-")?.parse::<u32>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    let mut thread = Thread {
        id: format!("t-{next:04}"),
        status: Status::Starting,
        created: project::now(),
        ..Thread::default()
    };
    fill(&mut thread);
    thread.updated = thread.created.clone();
    let path = record_path(project, &thread.id);
    if path.exists() {
        bail!("thread id {} is already taken", thread.id);
    }
    write_record(project, &thread)?;
    Ok(thread)
}

pub fn branch_name(slug: &str, id: &str, title: &str) -> String {
    let title = slugify(title);
    if title.is_empty() {
        format!("hp/{slug}/{id}")
    } else {
        format!("hp/{slug}/{id}-{title}")
    }
}

pub fn agent_name(slug: &str, id: &str) -> String {
    crate::names::thread(slug, id)
}

/// What a `## Follow-ups` entry records: a coordinator's own words, or the
/// user's message forwarded unchanged. The text sent to the agent is the same
/// either way; only the heading's mark differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Coordinator,
    User,
}

/// The mark a `## Follow-ups` heading carries when the entry below it is the
/// user's own words, forwarded unchanged.
pub const VERBATIM_MARK: &str = "the user's own words, forwarded unchanged";

/// Appends a forwarded prompt to `threads/<id>.task.md` under `## Follow-ups`
/// with a timestamp, so a restarted thread re-reads it with its task. The
/// heading keeps the `### <time>` shape in both cases; `Recorded::User` adds
/// the mark after it, so a later reader can tell a forwarded message from a
/// coordinator's paraphrase.
pub fn append_follow_up(project: &Project, id: &str, text: &str, recorded: Recorded) -> Result<()> {
    let _lock = project.lock()?;
    let path = task_path(project, id);
    let mut task = std::fs::read_to_string(&path).unwrap_or_default();
    if !task.ends_with('\n') && !task.is_empty() {
        task.push('\n');
    }
    if !task.lines().any(|l| l.trim() == "## Follow-ups") {
        task.push_str("\n## Follow-ups\n");
    }
    let heading = match recorded {
        Recorded::Coordinator => format!("### {}", project::now()),
        Recorded::User => format!("### {} ({VERBATIM_MARK})", project::now()),
    };
    task.push_str(&format!("\n{heading}\n\n{}\n", text.trim()));
    write_atomic(&path, task.as_bytes())
}

/// The lines of a report's `## Next` section: one recommended action per
/// line, list markers removed, empty lines dropped.
pub fn next_lines(report: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut inside = false;
    for line in report.lines() {
        if line.starts_with("## ") {
            inside = line.trim() == "## Next";
            continue;
        }
        if !inside || line.starts_with('#') {
            if line.starts_with('#') {
                inside = false;
            }
            continue;
        }
        let text = line.trim();
        let text = text
            .strip_prefix("- ")
            .or_else(|| text.strip_prefix("* "))
            .or_else(|| text.split_once(". ").filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit())).map(|(_, rest)| rest))
            .unwrap_or(text)
            .trim();
        if !text.is_empty() {
            lines.push(text.to_string());
        }
    }
    lines
}

/// Lines the coordinator added to a thread's Next list (`threads/<id>.next.md`).
pub fn extra_next_path(project: &Project, id: &str) -> PathBuf {
    threads_dir(project).join(format!("{id}.next.md"))
}

/// The thread's Next list: the report's `## Next` lines, then the coordinator's.
pub fn all_next(project: &Project, id: &str) -> Vec<String> {
    let report = std::fs::read_to_string(home_report_path(project, id)).unwrap_or_default();
    let mut lines = next_lines(&report);
    let extra = std::fs::read_to_string(extra_next_path(project, id)).unwrap_or_default();
    lines.extend(extra.lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| l.trim_start_matches("- ").to_string()));
    lines
}

/// `<agent working directory>/.herdr-project/<slug>-<id>`, for every kind.
pub fn thread_dir(cwd: &str, slug: &str, id: &str) -> String {
    format!("{}/.herdr-project/{slug}-{id}", cwd.trim_end_matches('/'))
}

/// The one line the agent is prompted with; the relative path is the same for
/// every kind. Nothing from outside is ever placed in a prompt.
pub fn launch_prompt(slug: &str, id: &str) -> String {
    format!("Read .herdr-project/{slug}-{id}/brief.md and do what it says.")
}

// ---------------------------------------------------------------- briefs

pub struct BriefInput<'a> {
    pub project_name: &'a str,
    pub slug: &'a str,
    pub repos: &'a [project::Repo],
    /// The project's `uploads/` folder.
    pub uploads_path: &'a str,
    pub instructions: &'a str,
    pub memory_index: &'a str,
    /// Path to `MEMORY.md` (shown when the index is truncated).
    pub memory_md_path: &'a str,
    /// Path to `<project_dir>/memory` (shown in the on-demand pointer line).
    pub memory_dir: &'a str,
    /// (file name, contents), in the order they should be inlined.
    pub memory_files: &'a [(String, String)],
    pub task: &'a str,
    pub restart: bool,
    /// The thread's repository: a worktree thread names the base its pull
    /// request goes to. Empty for a local or adopted thread, which gets no
    /// pull-request section.
    pub repo: &'a str,
    /// The ref the worktree was cut from (`threads/<id>.toml`); empty on an
    /// older record.
    pub base: &'a str,
    /// The thread's own branch, the `--head` a pull request needs.
    pub branch: &'a str,
    pub report_path: &'a str,
    pub library_path: &'a str,
    /// `<binary> --root <root>` for `report`; empty when no binary is known.
    pub report_prefix: &'a str,
    /// Optional `# Upstream reports` section for `--after` threads whose
    /// dependencies have resolved.
    pub upstream_reports: &'a str,
}

/// The header block every brief opens with: what the worker acts on, never
/// the coordinator's or the ticker's settings.
fn brief_header(input: &BriefInput) -> String {
    let mut out = String::from("# Project\n\n");
    out.push_str(&format!("- Project: {} (`{}`)\n", input.project_name, input.slug));
    if input.repos.is_empty() {
        out.push_str("- Repos: (none)\n");
    } else {
        out.push_str("- Repos:\n");
        for repo in input.repos {
            out.push_str(&format!("  - {}\n", repo.path));
        }
    }
    out.push_str(&format!("- Uploads, files from the user: `{}`\n", input.uploads_path));
    out.push_str(&format!("- Library, files for the user: `{}`\n", input.library_path));
    out.push_str(&format!("- Report: `{}`\n", input.report_path));
    out
}

/// The one line in the header that says how big this file is: a reader that
/// stops at a limit (pi's `read`: 51_200 bytes or 2000 lines) then knows to
/// continue with an offset instead of acting on half a brief.
fn size_note(bytes: usize) -> String {
    format!("\n> 本文件 {bytes} 字节；`read` 上限 51200 字节 / 2000 行，被截断时用 offset 继续读\n")
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn first_sentence(summary: &str) -> &str {
    let mut best: Option<usize> = None;
    for (pat, include_pat) in [("。", true), ("；", false), (". ", true), ("; ", false)] {
        if let Some(pos) = summary.find(pat) {
            let end = if include_pat { pos + pat.trim_end().len() } else { pos };
            if end > 0 && best.is_none_or(|b| end < b) {
                best = Some(end);
            }
        }
    }
    best.map(|end| summary[..end].trim_end()).unwrap_or_else(|| summary.trim_end())
}

fn trim_memory_index_line(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let ellipsis = "…";
    let cap_with_ellipsis = max_bytes.saturating_sub(ellipsis.len());
    if let Some(colon_pos) = line.find("): ") {
        let prefix = &line[..colon_pos + 3];
        let summary = &line[colon_pos + 3..];
        if prefix.len() < cap_with_ellipsis {
            let sentence = first_sentence(summary);
            let candidate = format!("{prefix}{sentence}");
            if candidate.len() <= max_bytes {
                return candidate;
            }
            let avail = cap_with_ellipsis - prefix.len();
            let cut = truncate_utf8(sentence, avail).trim_end();
            return format!("{prefix}{cut}{ellipsis}");
        }
    }
    let cut = truncate_utf8(line, cap_with_ellipsis).trim_end();
    format!("{cut}{ellipsis}")
}

pub(crate) fn trim_memory_index(index: &str, memory_md_path: &str) -> String {
    let trimmed = index.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = if memory_md_path.is_empty() { "MEMORY.md" } else { memory_md_path };
    let lines: Vec<String> = trimmed
        .lines()
        .map(|line| trim_memory_index_line(line, MEMORY_INDEX_LINE_CAP_BYTES))
        .collect();
    let total_lines = lines.len();
    let mut out = String::new();
    let mut kept = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let extra = if out.is_empty() { line.len() } else { 1 + line.len() };
        let remaining_after = total_lines - (idx + 1);
        let reserve = if remaining_after > 0 {
            format!("\n\n... ({remaining_after} more line(s) omitted; read `{path}` for the full index)").len()
        } else {
            0
        };
        if !out.is_empty() && out.len() + extra + reserve > MEMORY_INDEX_CAP_BYTES {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        kept += 1;
    }
    if kept < total_lines {
        let omitted = total_lines - kept;
        out.push_str(&format!("\n\n... ({omitted} more line(s) omitted; read `{path}` for the full index)"));
    }
    out
}

/// The brief: header, then the task, then the thread skill and the project
/// instructions, then memory, the progress note and the pull-request note.
/// The task comes before memory on purpose: memory is unbounded in practice,
/// and anything pushed past a reader's limit is exactly the part a thread must
/// not miss.
pub fn compose_brief(input: &BriefInput) -> String {
    let header = brief_header(input);
    let mut body = String::from("\n");
    if input.restart {
        body.push_str(
            "**A previous attempt at this task exists on this branch.** Read its report at the report path above first, look at what is already on the branch, and continue from there.\n\n",
        );
    }
    body.push_str("# Task\n\n");
    body.push_str(input.task.trim());
    body.push_str("\n\n");
    body.push_str(include_str!("../skill/THREAD.md").trim_end());
    body.push_str("\n\n# Project instructions\n\n");
    body.push_str(input.instructions.trim());
    body.push_str("\n\n# Project memory\n\n");
    let trimmed_index = trim_memory_index(input.memory_index, input.memory_md_path);
    body.push_str(&trimmed_index);
    body.push('\n');
    let memory_glob = if input.memory_dir.is_empty() {
        "memory/*.md".to_string()
    } else {
        format!("{}/*.md", input.memory_dir.trim_end_matches('/'))
    };
    body.push_str(&format!("\nTopic memory files live under `{memory_glob}`; read relevant files on demand.\n"));

    let mut used = trimmed_index.len();
    let mut left_out = Vec::new();
    for (name, text) in input.memory_files {
        let size = text.len();
        if used + size <= MEMORY_CAP_BYTES {
            used += size;
            body.push_str(&format!("\n## memory/{name}\n\n{}\n", text.trim()));
        } else {
            left_out.push(format!("memory/{name}"));
        }
    }
    if !left_out.is_empty() {
        body.push_str(&format!(
            "\nNot inlined because project memory is over {MEMORY_CAP_BYTES} bytes: {}.\n",
            left_out.join(", ")
        ));
    }

    body.push_str("\n# Progress\n\n");
    if input.report_prefix.is_empty() {
        body.push_str("Report progress with `hp report --activity '...'` if that command exists on this machine (use `--activity 'Waiting for you'` before asking the user something, and `--done` when finished); otherwise skip it.\n");
    } else {
        body.push_str(&crate::progress::guidance(input.report_prefix, None));
        body.push('\n');
    }
    // The base a pull request goes to is the brief's business: `gh pr create`
    // without `--base` lands on the repository's default branch, which is not
    // where a thread cut from another ref belongs. Only a worktree thread (one
    // with a repository) has a base at all.
    body.push_str(&pull_request_note(input));
    if !input.upstream_reports.is_empty() {
        body.push_str(input.upstream_reports);
    }

    // The note counts its own digits, so settle it before writing it down.
    let mut bytes = header.len() + body.len();
    let note = loop {
        let note = size_note(bytes);
        let total = header.len() + note.len() + body.len();
        if total == bytes {
            break note;
        }
        bytes = total;
    };
    format!("{header}{note}{body}")
}

/// The `# Pull request` section: which base the pull request opens against.
/// Empty for a thread with no repository, and for one without a recorded base
/// it is the one warning that stops `gh pr create` from defaulting.
fn pull_request_note(input: &BriefInput) -> String {
    if input.repo.is_empty() {
        return String::new();
    }
    if input.base.is_empty() {
        return String::from(
            "\n# Pull request\n\nYour base is the ref you were cut from; do not let `gh pr create` default to the repository's default branch.\n",
        );
    }
    format!(
        "\n# Pull request\n\nOpen it against `{base}`: `gh pr create --base {base} --head {branch}` (add the rest of its flags).\nThe repository's default branch is not this thread's base; a pull request opened against it lands in the wrong line.\n",
        base = input.base,
        branch = input.branch
    )
}

/// Normalizes a `--memory <FILE>` argument (either `foo.md` or `memory/foo.md`)
/// into a bare filename inside `memory/`, rejecting path traversal, subdirectories,
/// dotfiles, and absolute paths.
fn normalize_memory_file_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("--memory file name cannot be empty");
    }
    let stripped = trimmed.strip_prefix("memory/").unwrap_or(trimmed);
    if stripped.is_empty()
        || stripped.starts_with('.')
        || stripped.contains('/')
        || stripped.contains('\\')
        || stripped.contains('\0')
    {
        bail!("invalid --memory path `{raw}`: must be a file directly under `memory/`");
    }
    let mut comps = Path::new(stripped).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(stripped.to_string()),
        _ => bail!("invalid --memory path `{raw}`: must be a file directly under `memory/`"),
    }
}

/// Validates and normalizes `--memory <FILE>` entries for `hp thread start`.
/// Accepts `foo.md` or `memory/foo.md`, rejects path traversal outside `memory/`,
/// ensures each file exists as a regular file (never following symlinks), and
/// deduplicates while preserving order.
pub fn validate_memory_files(project: &Project, requested: &[String]) -> Result<Vec<String>> {
    let memory_dir = project.dir().join("memory");
    let mut out = Vec::new();
    for raw in requested {
        let name = normalize_memory_file_name(raw)?;
        let path = memory_dir.join(&name);
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("memory file `memory/{name}` does not exist in {}", memory_dir.display()))?;
        if !meta.is_file() {
            bail!("memory file `memory/{name}` is not a regular file");
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    Ok(out)
}

/// Reads the project's instructions and memory and composes the brief.
/// By default only `MEMORY.md` (index) is inlined, with a pointer to `memory/*.md`.
/// Any files listed in `thread.memory_files` (from `--memory`) are additionally
/// inlined within `MEMORY_CAP_BYTES`.
pub fn brief_for(project: &Project, thread: &Thread, task: &str, restart: bool) -> Result<String> {
    let (settings, instructions) = project.read_project_md()?;
    let project_name = project::display_name(&settings.name, &project.slug);
    let uploads = project.dir().join("uploads").to_string_lossy().into_owned();
    let prefix = crate::coordinator::current_prefix(&project.root).unwrap_or_default();
    let memory_md = project.dir().join("MEMORY.md");
    let memory_md_path = memory_md.to_string_lossy().into_owned();
    let memory_dir_path = project.dir().join("memory");
    let memory_dir = memory_dir_path.to_string_lossy().into_owned();
    let memory_index = std::fs::read_to_string(&memory_md).unwrap_or_default();
    let memory_files: Vec<(String, String)> = thread
        .memory_files
        .iter()
        .filter_map(|raw| {
            let name = normalize_memory_file_name(raw).ok()?;
            let path = memory_dir_path.join(&name);
            // Regular files only: a symbolic link in memory/ is never followed.
            let regular = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
            regular.then(|| std::fs::read_to_string(&path).ok()).flatten().map(|text| (name, text))
        })
        .collect();
    let upstream_reports = if !thread.after.is_empty() && upstream_status(project, &thread.after) == UpstreamStatus::Ready {
        upstream_reports_section(project, &thread.after)
    } else {
        String::new()
    };
    Ok(compose_brief(&BriefInput {
        project_name: &project_name,
        slug: &project.slug,
        repos: &settings.repos,
        uploads_path: &uploads,
        instructions: &instructions,
        memory_index: &memory_index,
        memory_md_path: &memory_md_path,
        memory_dir: &memory_dir,
        memory_files: &memory_files,
        task,
        restart,
        repo: &thread.repo,
        base: &thread.base,
        branch: &thread.branch,
        report_path: &thread.report_path(),
        library_path: &thread.library_path(),
        report_prefix: &prefix,
        upstream_reports: &upstream_reports,
    }))
}

// ---------------------------------------------------------------- groups

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    ReadyForReview,
    WaitingOnYou,
    Working,
    Landing,
    Queued,
    Idle,
    Resolved,
}

impl Group {
    /// Display order, shared by the sidebar `rank` token and the overview:
    /// separate from the precedence in `group()`.
    pub fn rank(self) -> u8 {
        match self {
            Group::WaitingOnYou => 1,
            Group::ReadyForReview => 2,
            Group::Landing => 3,
            Group::Working => 4,
            Group::Queued => 5,
            Group::Idle => 6,
            Group::Resolved => 7,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Group::ReadyForReview => "Ready for review",
            Group::WaitingOnYou => "Waiting on you",
            Group::Working => "Working",
            Group::Landing => "Landing",
            Group::Queued => "Queued",
            Group::Idle => "Idle",
            Group::Resolved => "Resolved",
        }
    }

    /// Lower-case hyphenated form, used in the `review` token and `last_group`.
    pub fn token(self) -> &'static str {
        match self {
            Group::ReadyForReview => "ready-for-review",
            Group::WaitingOnYou => "waiting-on-you",
            Group::Working => "working",
            Group::Landing => "landing",
            Group::Queued => "queued",
            Group::Idle => "idle",
            Group::Resolved => "resolved",
        }
    }

    pub fn from_token(token: &str) -> Option<Group> {
        [
            Group::ReadyForReview,
            Group::WaitingOnYou,
            Group::Working,
            Group::Landing,
            Group::Queued,
            Group::Idle,
            Group::Resolved,
        ]
        .into_iter()
        .find(|g| g.token() == token)
    }

    /// Needs-you first: `hp overview` and the `hp context` digest agree.
    pub const DISPLAY_ORDER: [Group; 7] = [
        Group::WaitingOnYou,
        Group::ReadyForReview,
        Group::Landing,
        Group::Working,
        Group::Queued,
        Group::Idle,
        Group::Resolved,
    ];
}

/// What herdr shows for a thread's pane right now.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Live {
    pub pane_exists: bool,
    /// `None` when no agent is detected in the pane.
    pub agent_state: Option<String>,
    /// Optional status summary from OSC 7501 `status.msg` (e.g. `agy` API error).
    pub agent_status_msg: String,
    /// Antigravity's current quota error, from its status or prompt screen.
    pub quota_block: Option<String>,
    /// How long the agent has been in that state.
    pub state_secs: i64,
    /// The agent's own report (built-in progress), for local panes only.
    pub self_report: Option<crate::progress::Record>,
    /// Seconds since that report (0 without one).
    pub report_age_secs: i64,
    /// When this queued `--after` thread is blocked by a failed, stalled,
    /// missing, cancelled, or abandoned upstream, the human-readable reason.
    pub queued_blocked: Option<String>,
}

impl Live {
    /// The agent said it is waiting for the user and has not started working since.
    pub fn self_waiting(&self) -> bool {
        self.self_report.as_ref().is_some_and(|r| r.waiting()) && self.agent_state.as_deref() != Some("working")
    }

    /// The agent reported progress under 100% within the activity TTL.
    pub fn self_working(&self) -> bool {
        self.self_report.as_ref().is_some_and(|r| !r.done() && !r.waiting()) && self.report_age_secs < (crate::progress::ACTIVITY_TTL_MS / 1000) as i64
    }
}

pub fn seconds_since(timestamp: &str, now: jiff::Timestamp) -> i64 {
    timestamp
        .parse::<jiff::Timestamp>()
        .map(|then| now.as_second() - then.as_second())
        .unwrap_or(0)
}

/// True when a freshly placed or restarted thread has a recorded `pane_id` that
/// is not yet visible in the current pane snapshot, has not been launched yet,
/// and is still within [`PANE_STARTUP_GRACE_SECS`] of placement.
pub fn in_pane_startup_grace(thread: &Thread, live: &Live, now: jiff::Timestamp) -> bool {
    if thread.status != Status::Open
        || !thread.prompt_pending
        || !thread.launched_at.is_empty()
        || thread.pane_id.is_empty()
        || live.pane_exists
        || live.agent_state.is_some()
    {
        return false;
    }
    let anchor = if !thread.last_state_change.is_empty() {
        thread.last_state_change.as_str()
    } else {
        thread.created.as_str()
    };
    !anchor.is_empty()
        && anchor
            .parse::<jiff::Timestamp>()
            .is_ok_and(|then| (now.as_second() - then.as_second()).max(0) < PANE_STARTUP_GRACE_SECS)
}

/// The group of a thread. First matching row wins. One function, so the CLI
/// and the ticker always agree.
pub fn group(thread: &Thread, live: &Live, now: jiff::Timestamp) -> Group {
    let state = live.agent_state.as_deref();
    let has_report = !thread.report_hash.is_empty();
    // 1
    if thread.status == Status::Resolved {
        return Group::Resolved;
    }
    // 2
    if thread.status == Status::Starting {
        return if seconds_since(&thread.updated, now) < STARTING_TIMEOUT_SECS {
            Group::Working
        } else {
            Group::WaitingOnYou
        };
    }
    // 2b: queued waiting on `--after` upstream dependencies (no pane placed yet).
    if thread.is_queued() {
        return if live.queued_blocked.is_some() {
            Group::WaitingOnYou
        } else {
            Group::Queued
        };
    }
    // 2c: unqueued and awaiting placement by the ticker on the next tick, or
    // freshly placed/restarted whose new pane has not appeared in the current
    // snapshot yet (and whose agent has not been launched yet).
    if thread.status == Status::Open
        && thread.prompt_pending
        && thread.launched_at.is_empty()
        && !live.pane_exists
        && live.agent_state.is_none()
        && (thread.pane_id.is_empty() || in_pane_startup_grace(thread, live, now))
    {
        return Group::Working;
    }
    // 3: a failed start, a dead pane, or a launch stuck on a dialog.
    let stuck_launch = thread.prompt_pending
        && (thread.brief_stuck || (state.is_some_and(|s| !ready_state(s)) && live.state_secs >= NOT_READY_SECS));
    // A pane closed after the thread wrote its report is finished work, not
    // a thread that needs the user.
    if thread.status == Status::Failed || (!live.pane_exists && !has_report) || stuck_launch {
        return Group::WaitingOnYou;
    }
    if live.quota_block.is_some() {
        return Group::WaitingOnYou;
    }
    // 4: the harness shows a question or permission prompt, or the agent
    // said it is waiting for the user.
    let blocked_long = state == Some("blocked") && live.state_secs >= BLOCKED_DEBOUNCE_SECS;
    if blocked_long || live.self_waiting() {
        return Group::WaitingOnYou;
    }
    // 5: the harness reported an error (e.g. agy OSC 7501 state=error).
    // Checked before PR / acknowledged-report rules so a follow-up error on a
    // thread with an open PR is not swallowed into Landing or ReadyForReview,
    // while a brand-new unread report still stays ReadyForReview.
    let new_report = has_report && thread.report_hash != thread.acked_report_hash;
    if state == Some("error") && !thread.prompt_pending && !new_report {
        return Group::WaitingOnYou;
    }
    // 6: pull request and report facts. The harness showing `working` still
    // wins over an unread report: a report written mid-run is not a result.
    let pr_open = thread.pr_state.eq_ignore_ascii_case("open");
    if pr_open && thread.pr_review.eq_ignore_ascii_case("approved") {
        return Group::Landing;
    }
    if (new_report || (has_report && pr_open)) && !thread.prompt_pending && state != Some("working") {
        return Group::ReadyForReview;
    }
    // 7: working by the harness or by its own report.
    if matches!(state, Some("working") | Some("blocked")) || thread.prompt_pending || live.self_working() {
        return Group::Working;
    }
    // 8
    Group::Idle
}

/// A pane is the thread's pane only when workspace, tab and working directory
/// match the record, and — for threads the binary started — the agent name.
/// Ids are compared only among panes listed through the project's own socket.
pub fn pane_matches(thread: &Thread, pane: &Pane) -> bool {
    pane.pane_id == thread.pane_id && pane.cwd == thread.cwd
}

/// A thread's agent: same pane id and working directory, and (for threads the
/// binary started) the same agent kind, and either our name or no name.
/// Herdr's native resume after a server restart starts the agent again in the
/// restored pane without a name; that is still ours and gets renamed. A pane
/// with our ids holding another kind, or another name, is someone else's.
pub fn agent_matches(thread: &Thread, agent: &Agent) -> bool {
    let ids = agent.pane_id == thread.pane_id && agent.cwd == thread.cwd;
    match thread.kind {
        // Not started by the binary: whatever herdr reported at adoption.
        Kind::Adopted => ids,
        _ => {
            ids && (thread.agent.is_empty() || agent.agent.is_empty() || agent.agent == thread.agent)
                && (agent.name.is_empty() || agent.name == thread.agent_name)
        }
    }
}

/// Our agent, found by `agent_matches`, running without a name: re-apply it.
pub fn needs_rename(thread: &Thread, agent: &Agent) -> bool {
    thread.kind != Kind::Adopted && !thread.agent_name.is_empty() && agent.name.is_empty() && agent_matches(thread, agent)
}

/// Live state from one `agent list` and one `pane list`. `recorded` supplies
/// the duration: the ticker keeps `last_state_change` current; a CLI call uses
/// it when the live state equals the recorded one and zero otherwise.
pub fn live_state(thread: &Thread, agents: &[Agent], panes: &[Pane], now: jiff::Timestamp) -> Live {
    let agent = agents.iter().find(|a| agent_matches(thread, a));
    let pane_exists = agent.is_some() || panes.iter().any(|p| pane_matches(thread, p));
    // A pane whose ids match but which holds someone else's agent is not ours.
    let foreign = agent.is_none() && agents.iter().any(|a| a.pane_id == thread.pane_id) && thread.kind != Kind::Adopted;
    let agent_state = agent.map(|a| a.agent_status.clone());
    let agent_status_msg = agent.map(|a| a.agent_status_msg.clone()).unwrap_or_default();
    let state_secs = match &agent_state {
        Some(state) if *state == thread.last_state => seconds_since(&thread.last_state_change, now),
        _ => 0,
    };
    Live {
        pane_exists: pane_exists && !foreign,
        agent_state,
        agent_status_msg,
        quota_block: None,
        state_secs,
        self_report: None,
        report_age_secs: 0,
        queued_blocked: None,
    }
}

/// Effective live state plus the agent's own report from `<root>/.progress/`,
/// matched by pane id and terminal id.
pub fn live_with_report(thread: &Thread, agents: &[Agent], panes: &[Pane], now: jiff::Timestamp, root: &Path, socket: &str, herdr: &crate::core::Core<'_>) -> Live {
    let mut live = live_state(thread, agents, panes, now);
    if !live.pane_exists {
        return live;
    }
    let agent = agents.iter().find(|a| agent_matches(thread, a));
    if thread.status == Status::Open
        && let Some(agent) = agent
        && crate::harness::canonical_kind(if agent.agent.is_empty() { &thread.agent } else { &agent.agent }) == "agy"
        && let Some(reason) = crate::stuck::agy_quota_block(agent, herdr)
    {
        live.agent_state = Some("error".into());
        live.agent_status_msg = reason.clone();
        live.quota_block = Some(reason);
        live.state_secs = if thread.last_state == "error" { seconds_since(&thread.last_state_change, now) } else { 0 };
        // Keep the self-report on disk; it describes the work before the block.
        return live;
    }
    let terminal = agent
        .map(|a| a.terminal_id.clone())
        .or_else(|| panes.iter().find(|p| pane_matches(thread, p)).map(|p| p.terminal_id.clone()))
        .unwrap_or_default();
    if let Some(record) = crate::progress::self_report(root, socket, &thread.pane_id, &terminal) {
        live.report_age_secs = now.as_second() - record.reported_at;
        live.self_report = Some(record);
    }
    live
}

// ---------------------------------------------------------------- copy home

#[derive(Debug, Clone, PartialEq)]
pub enum CopyOutcome {
    Complete,
    /// The report was copied but something was skipped; each note says what.
    Partial(Vec<String>),
    Failed(String),
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn symlinks_under(dir: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_symlink(&path) {
            found.push(path.display().to_string());
        } else if path.is_dir() {
            symlinks_under(&path, found);
        }
    }
}

/// The hash of a local thread's report when it is a regular file inside a real
/// thread directory. Cheap enough to run every tick.
pub fn local_report_hash(thread: &Thread) -> Option<String> {
    let dir = Path::new(&thread.thread_dir);
    if thread.thread_dir.is_empty() || !is_real_dir(dir) {
        return None;
    }
    let report = dir.join("report.md");
    let regular = std::fs::symlink_metadata(&report).is_ok_and(|m| m.is_file());
    regular.then(|| std::fs::read(&report).ok()).flatten().map(|bytes| sha256_hex(&bytes))
}

pub struct Copied {
    pub outcome: CopyOutcome,
    /// The report's hash, when a regular report file exists.
    pub report_hash: Option<String>,
}

/// Copies a local thread's report and, when `with_library`, its library home.
/// Nothing that is a symbolic link is followed or copied. The caller must not
/// hold the project lock: this runs `du` and `rsync`.
pub fn copy_home_local(project: &Project, thread: &Thread, with_library: bool, runner: &dyn Runner) -> Copied {
    let dir = Path::new(&thread.thread_dir);
    let mut notes = Vec::new();
    if thread.thread_dir.is_empty() || !dir.exists() {
        // Nothing was ever written, so nothing can be lost.
        return Copied { outcome: CopyOutcome::Complete, report_hash: None };
    }
    if !is_real_dir(dir) {
        return Copied {
            outcome: CopyOutcome::Partial(vec![format!("{} is a symbolic link; nothing was copied", dir.display())]),
            report_hash: None,
        };
    }

    let report = dir.join("report.md");
    let mut report_hash = None;
    match std::fs::symlink_metadata(&report) {
        Err(_) => {}
        Ok(meta) if meta.is_file() => match std::fs::read(&report) {
            Ok(bytes) => {
                let hash = sha256_hex(&bytes);
                if hash != thread.report_hash || !home_report_path(project, &thread.id).is_file() {
                    let written = project
                        .lock()
                        .and_then(|_lock| write_atomic(&home_report_path(project, &thread.id), &bytes));
                    if let Err(error) = written {
                        return Copied { outcome: CopyOutcome::Failed(format!("{error:#}")), report_hash: None };
                    }
                }
                report_hash = Some(hash);
            }
            Err(error) => {
                return Copied { outcome: CopyOutcome::Failed(format!("could not read {}: {error}", report.display())), report_hash: None };
            }
        },
        Ok(_) => notes.push(format!("{} is not a regular file; it was not copied", report.display())),
    }

    if with_library {
        let library = dir.join("library");
        if is_symlink(&library) {
            notes.push(format!("{} is a symbolic link; the library was not copied", library.display()));
        } else if is_real_dir(&library) {
            match copy_library_local(project, thread, &library, runner) {
                Ok(mut skipped) => notes.append(&mut skipped),
                Err(error) => return Copied { outcome: CopyOutcome::Failed(format!("{error:#}")), report_hash },
            }
        }
    }

    let outcome = if notes.is_empty() { CopyOutcome::Complete } else { CopyOutcome::Partial(notes) };
    Copied { outcome, report_hash }
}

fn copy_library_local(project: &Project, thread: &Thread, library: &Path, runner: &dyn Runner) -> Result<Vec<String>> {
    let du = runner.run(&Cmd::new("du", Duration::from_secs(10)).args(["-sk", &library.to_string_lossy()]))?;
    let kb: u64 = du
        .stdout
        .split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .context("could not measure the library folder")?;
    if kb > LIBRARY_CAP_KB {
        return Ok(vec![format!(
            "the library is {} MB, over the {} MB cap; nothing from it was copied",
            kb / 1024,
            LIBRARY_CAP_KB / 1024
        )]);
    }
    let mut notes = Vec::new();
    symlinks_under(library, &mut notes);
    let notes: Vec<String> = notes.into_iter().map(|p| format!("{p} is a symbolic link; it was not copied")).collect();

    let target = project.dir().join("library").join(&thread.id);
    {
        let _lock = project.lock()?;
        if !target.is_dir() {
            // `create_dir`, not `create_dir_all`: never recreate a deleted project.
            std::fs::create_dir(&target).with_context(|| format!("could not create {}", target.display()))?;
        }
    }
    // `-rt` without `-l`: symbolic links are skipped, never followed.
    let out = runner.run(
        &Cmd::new("rsync", Duration::from_secs(60)).args([
            "-rt".to_string(),
            format!("{}/", library.to_string_lossy()),
            format!("{}/", target.to_string_lossy()),
        ]),
    )?;
    if !out.success() {
        bail!("rsync failed: {}", out.error_text());
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RealRunner;

    fn now() -> jiff::Timestamp {
        "2026-09-17T12:00:00Z".parse().unwrap()
    }

    fn ago(secs: i64) -> String {
        (now() - jiff::SignedDuration::from_secs(secs)).to_string()
    }

    fn open_thread() -> Thread {
        Thread {
            id: "t-0001".into(),
            status: Status::Open,
            created: ago(3600),
            ..Thread::default()
        }
    }

    fn live(state: Option<&str>, secs: i64) -> Live {
        Live { pane_exists: true, agent_state: state.map(str::to_string), state_secs: secs, ..Live::default() }
    }

    #[test]
    fn row1_resolved_wins_over_everything() {
        let t = Thread { status: Status::Resolved, prompt_pending: true, ..open_thread() };
        assert_eq!(group(&t, &live(Some("blocked"), 999), now()), Group::Resolved);
    }

    #[test]
    fn row2_starting_is_working_for_five_minutes() {
        let young = Thread { status: Status::Starting, created: ago(10), updated: ago(10), ..open_thread() };
        assert_eq!(group(&young, &Live::default(), now()), Group::Working);
        let old = Thread { status: Status::Starting, created: ago(301), updated: ago(301), ..open_thread() };
        assert_eq!(group(&old, &Live::default(), now()), Group::WaitingOnYou);
    }

    #[test]
    fn row3_waiting_on_you() {
        let failed = Thread { status: Status::Failed, ..open_thread() };
        assert_eq!(group(&failed, &live(Some("working"), 0), now()), Group::WaitingOnYou);

        let pending = Thread { prompt_pending: true, ..open_thread() };
        assert_eq!(group(&pending, &live(Some("blocked"), 60), now()), Group::WaitingOnYou);
        assert_eq!(group(&pending, &live(Some("unknown"), 60), now()), Group::WaitingOnYou);

        let gone = Live { pane_exists: false, agent_state: None, state_secs: 0, ..Live::default() };
        assert_eq!(group(&open_thread(), &gone, now()), Group::WaitingOnYou);

        assert_eq!(group(&open_thread(), &live(Some("blocked"), 30), now()), Group::WaitingOnYou);
    }

    #[test]
    fn row4_working_including_a_launch_in_progress() {
        assert_eq!(group(&open_thread(), &live(Some("working"), 0), now()), Group::Working);
        // A permission prompt answered quickly never shows as waiting.
        assert_eq!(group(&open_thread(), &live(Some("blocked"), 29), now()), Group::Working);
        // A new thread is Working, not Waiting on you, until an undetected-ready
        // agent has lasted 60 seconds.
        let pending = Thread { prompt_pending: true, ..open_thread() };
        assert_eq!(group(&pending, &live(None, 0), now()), Group::Working);
        assert_eq!(group(&pending, &live(Some("unknown"), 59), now()), Group::Working);
        assert_eq!(group(&pending, &live(Some("idle"), 500), now()), Group::Working);
    }

    #[test]
    fn row5_landing_needs_open_and_approved() {
        let t = Thread { report_hash: "h".into(), pr_state: "OPEN".into(), pr_review: "APPROVED".into(), ..open_thread() };
        assert_eq!(group(&t, &live(Some("idle"), 0), now()), Group::Landing);
        let t = Thread { pr_review: "CHANGES_REQUESTED".into(), ..t };
        assert_eq!(group(&t, &live(Some("idle"), 0), now()), Group::ReadyForReview);
    }

    #[test]
    fn row6_ready_for_review_until_ack_or_while_pr_open() {
        let t = Thread { report_hash: "h".into(), ..open_thread() };
        assert_eq!(group(&t, &live(Some("done"), 0), now()), Group::ReadyForReview);
        let acked = Thread { acked_report_hash: "h".into(), ..t.clone() };
        assert_eq!(group(&acked, &live(Some("done"), 0), now()), Group::Idle);
        let with_pr = Thread { pr_state: "OPEN".into(), ..acked };
        assert_eq!(group(&with_pr, &live(Some("done"), 0), now()), Group::ReadyForReview);
    }

    #[test]
    fn row7_idle_and_precedence() {
        assert_eq!(group(&open_thread(), &live(Some("idle"), 0), now()), Group::Idle);
        // Working (row 4) beats Ready for review (row 6).
        let t = Thread { report_hash: "h".into(), ..open_thread() };
        assert_eq!(group(&t, &live(Some("working"), 0), now()), Group::Working);
        // Blocked for long (row 3) beats an approved pull request (row 5).
        let t = Thread { pr_state: "OPEN".into(), pr_review: "APPROVED".into(), ..t };
        assert_eq!(group(&t, &live(Some("blocked"), 31), now()), Group::WaitingOnYou);
    }

    #[test]
    fn a_closed_pane_needs_you_only_without_a_report() {
        let gone = Live { pane_exists: false, ..Live::default() };
        let t = Thread { report_hash: "h".into(), ..open_thread() };
        assert_eq!(group(&t, &gone, now()), Group::ReadyForReview);
        let acked = Thread { acked_report_hash: "h".into(), ..t };
        assert_eq!(group(&acked, &gone, now()), Group::Idle);
        assert_eq!(group(&open_thread(), &gone, now()), Group::WaitingOnYou);
    }

    #[test]
    fn row2c_pane_startup_grace_prevents_false_pane_closed_before_launch() {
        let gone = Live { pane_exists: false, agent_state: None, ..Live::default() };

        // 1. Freshly placed thread (non-empty pane_id, prompt_pending, launched_at empty, within grace) -> Working.
        let fresh = Thread {
            pane_id: "w2:p9".into(),
            prompt_pending: true,
            launched_at: String::new(),
            created: ago(2),
            last_state_change: ago(2),
            ..open_thread()
        };
        assert_eq!(group(&fresh, &gone, now()), Group::Working);
        assert!(in_pane_startup_grace(&fresh, &gone, now()));
        assert_eq!(crate::labels::state_line(Group::Working, &fresh, &gone, now()), "working");

        // Future timestamp (anchor > now, e.g. placement raced ahead of pass timestamp) is handled cleanly.
        let future = Thread {
            last_state_change: (now() + jiff::SignedDuration::from_secs(3)).to_string(),
            ..fresh.clone()
        };
        assert_eq!(group(&future, &gone, now()), Group::Working);

        // 2. Same thread at or past PANE_STARTUP_GRACE_SECS -> WaitingOnYou.
        let expired = Thread {
            created: ago(PANE_STARTUP_GRACE_SECS),
            last_state_change: ago(PANE_STARTUP_GRACE_SECS),
            ..fresh.clone()
        };
        assert_eq!(group(&expired, &gone, now()), Group::WaitingOnYou);
        assert!(!in_pane_startup_grace(&expired, &gone, now()));

        // 3. Restarted thread (old created, fresh last_state_change, launched_at empty) -> Working within grace.
        let restarted = Thread {
            created: ago(3600),
            last_state_change: ago(3),
            ..fresh.clone()
        };
        assert_eq!(group(&restarted, &gone, now()), Group::Working);
        let restarted_expired = Thread {
            last_state_change: ago(PANE_STARTUP_GRACE_SECS),
            ..restarted
        };
        assert_eq!(group(&restarted_expired, &gone, now()), Group::WaitingOnYou);

        // 4. Already-launched thread (launched_at non-empty, !pane_exists) -> immediately WaitingOnYou.
        let launched = Thread {
            launched_at: ago(1),
            ..fresh
        };
        assert_eq!(group(&launched, &gone, now()), Group::WaitingOnYou);
        assert!(!in_pane_startup_grace(&launched, &gone, now()));
    }

    fn reported(activity: &str, done: bool, age: i64, state: &str) -> Live {
        let record = crate::progress::Record { activity: activity.into(), done, reported_at: 1, ..Default::default() };
        Live { report_age_secs: age, self_report: Some(record), ..live(Some(state), 0) }
    }

    #[test]
    fn self_reports_feed_the_group() {
        // Asked a question but the harness reads idle: needs you.
        assert_eq!(group(&open_thread(), &reported("Waiting for you", false, 5, "idle"), now()), Group::WaitingOnYou);
        // Waiting beats a new report, but not a harness that is working again.
        let t = Thread { report_hash: "h".into(), ..open_thread() };
        assert_eq!(group(&t, &reported("Waiting for you", false, 5, "idle"), now()), Group::WaitingOnYou);
        assert_eq!(group(&t, &reported("Waiting for you", false, 5, "working"), now()), Group::Working);
        // Under 100% and fresh: working, even between tool calls.
        assert_eq!(group(&open_thread(), &reported("Testing changes", false, 30, "idle"), now()), Group::Working);
        // Stale after five minutes, and 100% is done.
        assert_eq!(group(&open_thread(), &reported("Testing changes", false, 400, "idle"), now()), Group::Idle);
        assert_eq!(group(&open_thread(), &reported("Done", true, 5, "idle"), now()), Group::Idle);
        // A new report beats self-reported progress.
        assert_eq!(group(&t, &reported("Polishing", false, 5, "idle"), now()), Group::ReadyForReview);
    }

    #[test]
    fn error_state_waits_on_you_unless_a_new_report_exists() {
        let err = Live {
            agent_status_msg: "FAILED_PRECONDITION (code 400): User location is not supported.".into(),
            ..live(Some("error"), 0)
        };
        assert_eq!(group(&open_thread(), &err, now()), Group::WaitingOnYou);
        // An acked old report does not hide a fresh error on a follow-up turn.
        let acked = Thread { report_hash: "h".into(), acked_report_hash: "h".into(), ..open_thread() };
        assert_eq!(group(&acked, &err, now()), Group::WaitingOnYou);
        // A recent self-report does not mask an immediate API error.
        assert_eq!(group(&open_thread(), &reported("Writing code", false, 5, "error"), now()), Group::WaitingOnYou);
        // A new unacked report still goes to ReadyForReview.
        let with_new = Thread { report_hash: "h".into(), ..open_thread() };
        assert_eq!(group(&with_new, &err, now()), Group::ReadyForReview);
        // live_state carries agent_status_msg from the matched Agent.
        let t = Thread { pane_id: "w2:p1".into(), cwd: "/w".into(), ..open_thread() };
        let a = Agent {
            pane_id: "w2:p1".into(),
            cwd: "/w".into(),
            agent_status: "error".into(),
            agent_status_msg: "code 400".into(),
            ..Agent::default()
        };
        let seen = live_state(&t, &[a], &[], now());
        assert_eq!(seen.agent_state.as_deref(), Some("error"));
        assert_eq!(seen.agent_status_msg, "code 400");
    }

    #[test]
    fn display_order_and_rank_digits() {
        let ranks: Vec<u8> = Group::DISPLAY_ORDER.iter().map(|g| g.rank()).collect();
        assert_eq!(ranks, [1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(Group::ReadyForReview.token(), "ready-for-review");
        assert_eq!(Group::WaitingOnYou.token(), "waiting-on-you");
        assert_eq!(Group::Queued.token(), "queued");
        assert_eq!(Group::from_token("queued"), Some(Group::Queued));
        assert_eq!(Group::from_token("landing"), Some(Group::Landing));
    }

    fn agent(name: &str, cwd: &str) -> Agent {
        Agent {
            pane_id: "w2:p1".into(),
            tab_id: "w2:t1".into(),
            workspace_id: "w2".into(),
            name: name.into(),
            agent_status: "idle".into(),
            cwd: cwd.into(),
            ..Agent::default()
        }
    }

    fn placed_thread(kind: Kind) -> Thread {
        Thread {
            kind,
            pane_id: "w2:p1".into(),
            tab_id: "w2:t1".into(),
            workspace_id: "w2".into(),
            agent_name: "hp-demo-t-0001".into(),
            agent: "claude".into(),
            cwd: "/wt".into(),
            last_state: "idle".into(),
            last_state_change: ago(45),
            ..open_thread()
        }
    }

    #[test]
    fn identity_check_before_acting_on_a_pane() {
        let t = placed_thread(Kind::Worktree);
        assert!(agent_matches(&t, &agent("hp-demo-t-0001", "/wt")));
        assert!(!agent_matches(&t, &agent("hp-demo-t-0002", "/wt")));
        assert!(!agent_matches(&t, &agent("hp-demo-t-0001", "/other")));
        // Same ids but someone else's agent: treated as gone.
        let state = live_state(&t, &[agent("other", "/wt")], &[], now());
        assert!(!state.pane_exists);
        assert_eq!(state.agent_state, None);
        // Another kind in our pane is not ours either.
        let codex = Agent { agent: "codex".into(), ..agent("", "/wt") };
        assert!(!agent_matches(&t, &codex));
    }

    #[test]
    fn a_natively_resumed_unnamed_agent_is_ours_and_gets_renamed() {
        // After a server restart the pane id and cwd are the same, the tab may
        // have moved, and the resumed agent has no name.
        let t = placed_thread(Kind::Worktree);
        let resumed = Agent { tab_id: "w2:t9".into(), workspace_id: "w2".into(), agent: "claude".into(), ..agent("", "/wt") };
        assert!(agent_matches(&t, &resumed));
        assert!(needs_rename(&t, &resumed));
        assert!(live_state(&t, &[resumed], &[], now()).pane_exists);
        assert!(!needs_rename(&t, &agent("hp-demo-t-0001", "/wt")));
    }

    #[test]
    fn adopted_threads_match_without_the_name() {
        let t = Thread { agent_name: String::new(), ..placed_thread(Kind::Adopted) };
        assert!(agent_matches(&t, &agent("whatever", "/wt")));
        assert!(!agent_matches(&t, &agent("whatever", "/elsewhere")));
    }

    #[test]
    fn live_state_duration_comes_from_the_record_only_when_states_agree() {
        let t = placed_thread(Kind::Worktree);
        let same = live_state(&t, &[agent("hp-demo-t-0001", "/wt")], &[], now());
        assert_eq!(same.state_secs, 45);
        let mut other = agent("hp-demo-t-0001", "/wt");
        other.agent_status = "blocked".into();
        assert_eq!(live_state(&t, &[other], &[], now()).state_secs, 0);
    }

    #[test]
    fn ids_branches_and_dirs() {
        assert!(validate_id("t-0001").is_ok());
        assert!(validate_id("t-12345").is_ok());
        for bad in ["", "t-1", "t-00a1", "../t-0001", "x-0001"] {
            assert!(validate_id(bad).is_err(), "{bad}");
        }
        assert_eq!(branch_name("demo", "t-0001", "Fix the $(login) bug!"), "hp/demo/t-0001-fix-the-login-bug");
        assert_eq!(branch_name("demo", "t-0002", "???"), "hp/demo/t-0002");
        assert_eq!(thread_dir("/wt/", "demo", "t-0001"), "/wt/.herdr-project/demo-t-0001");
        assert_eq!(launch_prompt("demo", "t-0001"), "Read .herdr-project/demo-t-0001/brief.md and do what it says.");
    }

    #[test]
    fn id_allocation_under_contention() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let project = project.clone();
                std::thread::spawn(move || allocate(&project, |_| {}).unwrap().id)
            })
            .collect();
        let mut ids: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 8);
        assert_eq!(ids[0], "t-0001");
        assert_eq!(ids[7], "t-0008");
    }

    #[test]
    fn updates_are_atomic_and_keep_other_fields() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let t = allocate(&project, |t| t.title = "Hello".into()).unwrap();
        update(&project, &t.id, |t| t.pane_id = "w1:p2".into()).unwrap();
        update(&project, &t.id, |t| t.prompt_pending = true).unwrap();
        let t = load(&project, &t.id).unwrap();
        assert_eq!((t.title.as_str(), t.pane_id.as_str(), t.prompt_pending), ("Hello", "w1:p2", true));
        let leftovers = std::fs::read_dir(project.dir().join("threads")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn a_record_written_when_threads_could_live_on_another_machine_still_loads() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        // One empty field (the usual leftover) and one naming a machine: both
        // are unknown to this version and must be ignored, not rejected.
        for machine in ["\"\"", "\"box\""] {
            let t = allocate(&project, |t| {
                t.title = format!("Old {machine}");
                t.repo = "/srv/app".into();
            })
            .unwrap();
            let text = std::fs::read_to_string(record_path(&project, &t.id)).unwrap();
            let with_machine = text.replacen("base = ", &format!("machine = {machine}\nbase = "), 1);
            assert!(with_machine.contains(&format!("machine = {machine}")), "{with_machine}");
            std::fs::write(record_path(&project, &t.id), &with_machine).unwrap();
            let loaded = load(&project, &t.id).unwrap();
            assert_eq!((loaded.title.as_str(), loaded.repo.as_str()), (format!("Old {machine}").as_str(), "/srv/app"));
        }
        assert_eq!(list(&project).len(), 2);
        // `thread list` runs off these rows; with no session it still prints them.
        let rows = crate::threads::rows_with_view(&project, None);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.note == "session unreachable"));
    }

    #[test]
    fn brief_for_defaults_to_index_only_and_supports_opt_in_memory_files() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        std::fs::write(
            project.dir().join("MEMORY.md"),
            "# Memory\n\n- [Decisions](memory/decisions.md): routed\n- [Fact](memory/fact.md): important\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.dir().join("memory")).unwrap();
        std::fs::write(project.dir().join("memory/decisions.md"), "DECISION BODY\n").unwrap();
        std::fs::write(project.dir().join("memory/fact.md"), "FACT BODY\n").unwrap();

        // Default: index-only, with a 1-line pointer to <project_dir>/memory/*.md.
        let brief = brief_for(&project, &Thread::default(), "Do it.", false).unwrap();
        assert!(brief.contains("memory/decisions.md"), "{brief}");
        assert!(brief.contains("memory/fact.md"), "{brief}");
        assert!(
            brief.contains(&format!("`{}/*.md`", project.dir().join("memory").to_string_lossy())),
            "{brief}"
        );
        assert!(!brief.contains("FACT BODY"), "default brief must not inline memory/*.md: {brief}");
        assert!(!brief.contains("DECISION BODY"), "{brief}");

        // Opt-in via thread.memory_files inlines only the requested files.
        let opted = Thread {
            memory_files: vec!["decisions.md".into(), "memory/fact.md".into()],
            ..Thread::default()
        };
        let brief_opt = brief_for(&project, &opted, "Do it.", false).unwrap();
        assert!(brief_opt.contains("## memory/decisions.md\n\nDECISION BODY"), "{brief_opt}");
        assert!(brief_opt.contains("## memory/fact.md\n\nFACT BODY"), "{brief_opt}");
    }

    #[test]
    fn validate_memory_files_normalizes_and_rejects_traversal() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        std::fs::create_dir_all(project.dir().join("memory/sub")).unwrap();
        std::fs::write(project.dir().join("memory/decisions.md"), "d\n").unwrap();
        std::fs::write(project.dir().join("memory/fact.md"), "f\n").unwrap();
        std::fs::write(project.dir().join("memory/sub/nested.md"), "n\n").unwrap();
        std::fs::write(project.dir().join("memory/.hidden.md"), "h\n").unwrap();

        let ok = validate_memory_files(
            &project,
            &[
                "decisions.md".into(),
                "memory/decisions.md".into(),
                "memory/fact.md".into(),
            ],
        )
        .unwrap();
        assert_eq!(ok, vec!["decisions.md".to_string(), "fact.md".to_string()]);

        for bad in [
            "",
            "../PROJECT.md",
            "memory/../PROJECT.md",
            "/etc/passwd",
            "sub/nested.md",
            "memory/sub/nested.md",
            ".hidden.md",
            "memory/.hidden.md",
            "missing.md",
            "foo\\bar.md",
        ] {
            assert!(
                validate_memory_files(&project, &[bad.to_string()]).is_err(),
                "expected `{bad}` to be rejected"
            );
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                project.dir().join("PROJECT.md"),
                project.dir().join("memory/link.md"),
            )
            .unwrap();
            assert!(validate_memory_files(&project, &["link.md".into()]).is_err());
        }
    }

    #[test]
    fn a_brief_does_not_carry_a_goal() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        // An older PROJECT.md still carries the line: nothing reads it.
        std::fs::write(project.project_md(), "+++\nname = \"Demo\"\ngoal = \"Ship it\"\n+++\n\n# Instructions\n").unwrap();
        let brief = brief_for(&project, &Thread::default(), "Do it.", false).unwrap();
        assert!(!brief.contains("Goal"), "{brief}");
        assert!(!brief.contains("Ship it"), "{brief}");
    }

    #[test]
    fn brief_order_and_memory_cap() {
        let files = vec![
            ("a.md".to_string(), "alpha fact".to_string()),
            ("b.md".to_string(), "x".repeat(MEMORY_CAP_BYTES)),
            ("c.md".to_string(), "gamma fact".to_string()),
        ];
        let repos = vec![project::Repo { path: "/srv/app".into(), ..Default::default() }, project::Repo { path: "/home/me/lib".into(), ..Default::default() }];
        let input = BriefInput {
            project_name: "Demo",
            slug: "demo",
            repos: &repos,
            uploads_path: "/root/demo/uploads",
            instructions: "Always run the tests.",
            memory_index: "# Memory\n- a\n- b\n- c",
            memory_md_path: "/root/demo/MEMORY.md",
            memory_dir: "/root/demo/memory",
            memory_files: &files,
            task: "Do the thing.",
            restart: true,
            repo: "/srv/app",
            base: "port/herdr-core",
            branch: "hp/demo/t-0001",
            report_path: "/wt/.herdr-project/demo-t-0001/report.md",
            library_path: "/wt/.herdr-project/demo-t-0001/library",
            report_prefix: "/bin/hp --root /r",
            upstream_reports: "",
        };
        let brief = compose_brief(&input);
        let pos = |needle: &str| brief.find(needle).unwrap_or_else(|| panic!("missing {needle}"));
        // The header comes first: name, repos, uploads, library, report, then
        // its own size line.
        assert!(brief.starts_with("# Project\n\n- Project: Demo (`demo`)\n- Repos:\n  - /srv/app\n"));
        assert!(pos("- Repos:\n  - /srv/app\n  - /home/me/lib\n") < pos("- Uploads"));
        assert!(pos("Uploads, files from the user: `/root/demo/uploads`") < pos("> 本文件"));
        assert!(pos("> 本文件") < pos("# Task"));
        // The task is next, before the skill text, the instructions and memory:
        // a reader that stops at its limit has the job, not the memory.
        assert!(pos("# Task") < MEMORY_CAP_BYTES, "task at {}", pos("# Task"));
        assert!(pos("previous attempt") < pos("# Task"));
        assert!(pos("# Task") < pos("# Thread brief"));
        assert!(pos("Do the thing.") < pos("# Thread brief"));
        assert!(pos("# Thread brief") < pos("Always run the tests."));
        assert!(pos("Always run the tests.") < pos("# Memory"));
        assert!(pos("# Memory") < pos("alpha fact"));
        assert!(pos("alpha fact") < pos("# Progress"));
        // The pull request section sits at the end after the progress note,
        // and `# Paths` is not duplicated (paths live once in `# Project`).
        assert!(pos("# Progress") < pos("\n# Pull request\n"));
        assert!(pos("alpha fact") < pos("\n# Pull request\n"));
        assert!(!brief.contains("\n# Paths\n"), "paths must not be duplicated at the bottom: {brief}");
        assert_eq!(brief.matches("/wt/.herdr-project/demo-t-0001/report.md").count(), 1, "{brief}");
        assert_eq!(brief.matches("/wt/.herdr-project/demo-t-0001/library").count(), 1, "{brief}");
        assert_eq!(brief.matches("/root/demo/uploads").count(), 1, "{brief}");
        assert!(pos("# Task") < pos("# Project memory"));
        assert!(brief.contains("gamma fact"));
        assert!(brief.contains("Not inlined because project memory is over 30000 bytes: memory/b.md."));
        assert!(!brief.contains(&"x".repeat(100)));
        // The header line states this file's own size, so a cut-short read says so.
        assert!(brief.contains(&format!("> 本文件 {} 字节；`read` 上限 51200 字节 / 2000 行", brief.len())), "{brief}");
        // No operational settings reach a thread.
        for word in ["auto_resolve_days", "nudge", "coordinator_agent", "thread_agent"] {
            assert!(!brief.contains(word), "{word}");
        }

        let fresh = compose_brief(&BriefInput { repos: &[], repo: "", base: "", branch: "", instructions: "", memory_index: "", memory_files: &[], task: "t", restart: false, report_path: "r", library_path: "l", report_prefix: "", ..input });
        assert!(!fresh.contains("previous attempt"));
        assert!(!fresh.contains("\n# Pull request\n"), "no repository, no pull-request section");
        assert!(fresh.contains("- Repos: (none)\n"));
        assert!(fresh.contains("if that command exists on this machine"), "no prefix: the note is the fallback");
    }

    fn brief_with_memory(memory_index: &str, memory_files: &[(String, String)]) -> String {
        compose_brief(&BriefInput {
            project_name: "Demo",
            slug: "demo",
            repos: &[],
            uploads_path: "/root/demo/uploads",
            instructions: "",
            memory_index,
            memory_md_path: "/root/demo/MEMORY.md",
            memory_dir: "/root/demo/memory",
            memory_files,
            task: "Do the thing.",
            restart: false,
            repo: "",
            base: "",
            branch: "",
            report_path: "/wt/.herdr-project/demo-t-0001/report.md",
            library_path: "/wt/.herdr-project/demo-t-0001/library",
            report_prefix: "",
            upstream_reports: "",
        })
    }

    /// The thread a worktree brief is composed for: a repository, a base and a
    /// branch, which is what the pull-request section needs.
    fn worktree_thread(base: &str) -> Thread {
        Thread { repo: "/srv/app".into(), base: base.into(), branch: "hp/demo/t-0001".into(), ..Thread::default() }
    }

    #[test]
    fn a_worktree_brief_names_the_base_its_pull_request_opens_against() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let mut thread = worktree_thread("port/herdr-core");
        thread.branch = "hp/x/t-0001".into();
        let brief = brief_for(&project, &thread, "Do it.", false).unwrap();
        assert!(brief.contains("# Pull request"), "{brief}");
        assert!(brief.contains("Open it against `port/herdr-core`"), "{brief}");
        // The command is spelled out, so a thread never has to guess.
        assert!(brief.contains("gh pr create --base port/herdr-core --head hp/x/t-0001"), "{brief}");
        // The section itself sits after the progress note and before the
        // paths, and stays short: the brief has a size budget. The needle
        // carries its newline because the skill text names the section too.
        let section = pull_request_section(&brief);
        assert!(section.starts_with("\n# Pull request\n"), "{section}");
        assert!(brief.find("# Progress").unwrap() < brief.find("\n# Pull request\n").unwrap());
        assert!(!brief.contains("\n# Paths\n"), "{brief}");
        assert!(section.lines().filter(|line| !line.trim().is_empty()).count() <= 3, "the section is {section:?}");
        assert!(brief.len() < 51_200, "brief is {} bytes", brief.len());
        assert!(brief.contains(&format!("> 本文件 {} 字节；`read` 上限 51200 字节 / 2000 行", brief.len())), "{brief}");
    }

    /// The `# Pull request` section itself, not the skill's mention of it.
    fn pull_request_section(brief: &str) -> &str {
        let start = brief.find("\n# Pull request\n").expect("no pull-request section");
        &brief[start..]
    }

    #[test]
    fn a_record_without_a_base_is_told_not_to_default() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let brief = brief_for(&project, &worktree_thread(""), "Do it.", false).unwrap();
        let section = pull_request_section(&brief);
        assert!(section.contains("do not let `gh pr create` default to the repository's default branch"), "{section}");
        assert!(!section.contains("--base"), "an empty base was spelled out: {section}");
    }

    #[test]
    fn a_thread_without_a_repository_gets_no_pull_request_section() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        for thread in [Thread::default(), Thread { kind: Kind::Local, repo: String::new(), base: "port/herdr-core".into(), ..Thread::default() }] {
            let brief = brief_for(&project, &thread, "Do it.", false).unwrap();
            // The skill names the section in every brief; only a thread with a
            // repository gets the section itself.
            assert!(!brief.contains("\n# Pull request\n"), "{brief}");
            assert!(!brief.contains("Open it against") && !brief.contains("do not let `gh pr create`"), "{brief}");
        }
    }

    #[test]
    fn the_memory_cap_counts_bytes_not_characters() {
        // 10_001 characters, 30_003 bytes: under the old character cap, over
        // the byte one, so it is listed rather than inlined.
        let cn = ("cn.md".to_string(), "记".repeat(10_001));
        assert!(cn.1.chars().count() < MEMORY_CAP_BYTES && cn.1.len() > MEMORY_CAP_BYTES);
        let brief = brief_with_memory("# Memory\n- [Big](memory/cn.md)", std::slice::from_ref(&cn));
        assert!(!brief.contains(&cn.1), "the 30 KB Chinese body was inlined");
        assert!(brief.contains("Not inlined because project memory is over 30000 bytes: memory/cn.md."), "{brief}");

        // Exactly the cap in English still fits; one byte more does not.
        let exact = ("en.md".to_string(), "x".repeat(MEMORY_CAP_BYTES));
        let brief = brief_with_memory("", std::slice::from_ref(&exact));
        assert!(brief.contains(&exact.1), "a body of exactly the cap was left out");
        assert!(!brief.contains("Not inlined"), "{brief}");
        let over = ("en.md".to_string(), "x".repeat(MEMORY_CAP_BYTES + 1));
        let brief = brief_with_memory("", &[over]);
        assert!(brief.contains("Not inlined because project memory is over 30000 bytes: memory/en.md."));

        // The index counts against the cap too.
        let brief = brief_with_memory(&"i".repeat(MEMORY_CAP_BYTES), std::slice::from_ref(&exact));
        assert!(brief.contains("Not inlined because project memory is over 30000 bytes: memory/en.md."));
    }

    #[test]
    fn a_brief_with_huge_memory_keeps_the_task_near_the_top() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        std::fs::create_dir_all(project.dir().join("memory")).unwrap();
        // A small index and every body far over the cap: the case that used to
        // push `# Task` past a reader's limit.
        std::fs::write(project.dir().join("MEMORY.md"), "# Memory\n\n- [Big](memory/big.md): 大\n- [Wide](memory/wide.md): 宽\n").unwrap();
        std::fs::write(project.dir().join("memory/big.md"), "记".repeat(20_000)).unwrap();
        std::fs::write(project.dir().join("memory/wide.md"), "w".repeat(40_000)).unwrap();
        let opted = Thread {
            memory_files: vec!["big.md".into(), "wide.md".into()],
            ..Thread::default()
        };
        let brief = brief_for(&project, &opted, "Do the thing.", false).unwrap();
        let task = brief.find("# Task").unwrap();
        let memory = brief.find("# Project memory").unwrap();
        assert!(task < memory, "task at {task}, memory at {memory}");
        assert!(task < MEMORY_CAP_BYTES, "task at {task}");
        assert!(brief.len() < 51_200, "brief is {} bytes", brief.len());
        assert!(!brief.contains(&"w".repeat(1000)), "the 40 KB body was inlined");
        assert!(brief.contains("Not inlined because project memory is over 30000 bytes: memory/big.md, memory/wide.md."), "{brief}");
        assert!(!brief.contains("\n# Paths\n"), "paths must not be duplicated at the bottom");
        assert!(brief.contains(&format!("- Uploads, files from the user: `{}`\n", project.dir().join("uploads").to_string_lossy())));
    }

    #[test]
    fn memory_index_is_trimmed_per_line_and_capped_to_leave_room_for_memory_bodies() {
        // Long Chinese line: keeps title link + first sentence, UTF-8 safe.
        let long_cn = format!(
            "- [中文标题](memory/cn.md): 第一句摘要在这里结束。第二句非常非常长{}。",
            "补充说明".repeat(40)
        );
        let trimmed = trim_memory_index_line(&long_cn, MEMORY_INDEX_LINE_CAP_BYTES);
        assert_eq!(trimmed, "- [中文标题](memory/cn.md): 第一句摘要在这里结束。");
        assert!(trimmed.len() <= MEMORY_INDEX_LINE_CAP_BYTES);

        // Single huge Chinese sentence without punctuation: UTF-8 safe truncation with ellipsis.
        let huge_sentence = format!("- [标题](memory/a.md): {}", "汉".repeat(120));
        let trimmed_huge = trim_memory_index_line(&huge_sentence, MEMORY_INDEX_LINE_CAP_BYTES);
        assert!(trimmed_huge.len() <= MEMORY_INDEX_LINE_CAP_BYTES, "len={}", trimmed_huge.len());
        assert!(trimmed_huge.ends_with('…'), "{trimmed_huge}");

        // A 55 KB+ MEMORY.md with 180 entries gets trimmed per line AND capped
        // to <= MEMORY_INDEX_CAP_BYTES, leaving 20 KB+ so memory/*.md bodies still inline.
        let mut big_index = String::from("# Memory\n\n");
        for i in 0..180 {
            big_index.push_str(&format!(
                "- [Entry {i:03}](memory/e-{i:03}.md): First sentence for entry {i:03}. {}\n",
                "extra detail ".repeat(35)
            ));
        }
        assert!(big_index.len() > 50_000, "fixture must be >50KB, got {}", big_index.len());
        let body_20k = ("keep.md".to_string(), "k".repeat(20_000));
        let brief = brief_with_memory(&big_index, std::slice::from_ref(&body_20k));
        assert!(brief.contains("more line(s) omitted; read `/root/demo/MEMORY.md` for the full index"), "{brief}");
        assert!(brief.contains(&body_20k.1), "20 KB memory body must still be inlined when MEMORY.md is 55 KB");
        assert!(brief.len() < 51_200, "brief should stay under 51200 bytes, got {}", brief.len());
    }

    #[test]
    fn next_lines_come_from_the_next_section_only() {
        let report = "PR: https://github.com/o/r/pull/1\n## Report\n- not this\n## Next\n- Merge the PR\n* Fix CI\n3. Confirm assumption X\n\n## Remember\n- nor this\n";
        assert_eq!(next_lines(report), ["Merge the PR", "Fix CI", "Confirm assumption X"]);
        assert!(next_lines("## Report\nnothing\n").is_empty());
        assert!(next_lines("## Next\n").is_empty());
    }

    #[test]
    fn follow_ups_are_appended_to_the_task_file_with_a_timestamp() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let t = allocate(&project, |_| {}).unwrap();
        std::fs::write(task_path(&project, &t.id), "The task.").unwrap();
        append_follow_up(&project, &t.id, "Also do Y.\n", Recorded::Coordinator).unwrap();
        append_follow_up(&project, &t.id, "And Z.", Recorded::Coordinator).unwrap();
        let text = std::fs::read_to_string(task_path(&project, &t.id)).unwrap();
        assert!(text.starts_with("The task.\n\n## Follow-ups\n\n### 20"), "{text}");
        assert_eq!(text.matches("## Follow-ups").count(), 1);
        assert_eq!(text.matches("\n### ").count(), 2);
        assert!(text.ends_with("And Z.\n"));
        // The user's own words carry a mark after the timestamp; the text
        // below it is recorded unchanged, and the `## Follow-ups` shape holds.
        append_follow_up(&project, &t.id, "  Make it blue.  ", Recorded::User).unwrap();
        let text = std::fs::read_to_string(task_path(&project, &t.id)).unwrap();
        let marked = text.lines().find(|l| l.contains(VERBATIM_MARK)).unwrap();
        assert!(marked.starts_with("### 20") && marked.ends_with(&format!("({VERBATIM_MARK})")), "{marked}");
        // The text under the mark is exactly what was sent, trimmed at its ends.
        assert!(text.ends_with(&format!("({VERBATIM_MARK})\n\nMake it blue.\n")), "{text}");
        assert_eq!(text.matches(VERBATIM_MARK).count(), 1);
        assert_eq!(text.matches("## Follow-ups").count(), 1);
        assert_eq!(text.matches("\n### ").count(), 3);

        // The coordinator's extra Next lines come after the report's.
        std::fs::write(home_report_path(&project, &t.id), "## Next\n- From the report\n").unwrap();
        std::fs::write(extra_next_path(&project, &t.id), "- Added by the coordinator\n").unwrap();
        assert_eq!(all_next(&project, &t.id), ["From the report", "Added by the coordinator"]);
    }

    fn local_thread(project: &Project, dir: &Path) -> Thread {
        let t = allocate(project, |t| t.thread_dir = dir.to_string_lossy().into_owned()).unwrap();
        std::fs::create_dir_all(dir.join("library")).unwrap();
        t
    }

    #[test]
    fn copies_report_and_library_and_skips_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let dir = work.path().join(".herdr-project/demo-t-0001");
        let t = local_thread(&project, &dir);
        std::fs::write(dir.join("report.md"), "## Report\nok\n").unwrap();
        std::fs::write(dir.join("library/out.txt"), "data").unwrap();

        let copied = copy_home_local(&project, &t, true, &RealRunner);
        assert_eq!(copied.outcome, CopyOutcome::Complete);
        assert_eq!(copied.report_hash.as_deref(), Some(sha256_hex(b"## Report\nok\n").as_str()));
        assert_eq!(std::fs::read_to_string(home_report_path(&project, &t.id)).unwrap(), "## Report\nok\n");
        assert_eq!(std::fs::read_to_string(project.dir().join("library/t-0001/out.txt")).unwrap(), "data");

        std::os::unix::fs::symlink("/etc/passwd", dir.join("library/link")).unwrap();
        let copied = copy_home_local(&project, &t, true, &RealRunner);
        assert!(matches!(copied.outcome, CopyOutcome::Partial(_)));
        assert!(!project.dir().join("library/t-0001/link").exists());
    }

    #[test]
    fn symlinked_library_report_and_thread_dir_are_not_copied() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let dir = work.path().join(".herdr-project/demo-t-0001");
        let t = local_thread(&project, &dir);
        std::fs::remove_dir(dir.join("library")).unwrap();
        std::os::unix::fs::symlink("/etc", dir.join("library")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.join("report.md")).unwrap();
        let copied = copy_home_local(&project, &t, true, &RealRunner);
        match copied.outcome {
            CopyOutcome::Partial(notes) => assert_eq!(notes.len(), 2, "{notes:?}"),
            other => panic!("{other:?}"),
        }
        assert!(copied.report_hash.is_none());
        assert!(!home_report_path(&project, &t.id).exists());
        assert!(!project.dir().join("library/t-0001").exists());

        let real = work.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("report.md"), "secret").unwrap();
        let linked = work.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        let t2 = allocate(&project, |t| t.thread_dir = linked.to_string_lossy().into_owned()).unwrap();
        let copied = copy_home_local(&project, &t2, true, &RealRunner);
        assert!(matches!(copied.outcome, CopyOutcome::Partial(_)));
        assert!(!home_report_path(&project, &t2.id).exists());
    }

    #[test]
    fn library_over_the_cap_is_not_copied() {
        use crate::runner::fake::{FakeRunner, ok};
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let dir = work.path().join(".herdr-project/demo-t-0001");
        let t = local_thread(&project, &dir);
        std::fs::write(dir.join("report.md"), "r").unwrap();
        let runner = FakeRunner::new();
        runner.on("du -sk", ok("60000\t/x\n"));
        let copied = copy_home_local(&project, &t, true, &runner);
        assert!(matches!(&copied.outcome, CopyOutcome::Partial(notes) if notes[0].contains("over the 50 MB cap")));
        assert_eq!(runner.count("rsync"), 0);
        assert!(home_report_path(&project, &t.id).is_file());
    }

    #[test]
    fn failed_rsync_is_a_failed_copy() {
        use crate::runner::fake::{FakeRunner, fail, ok};
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let dir = work.path().join(".herdr-project/demo-t-0001");
        let t = local_thread(&project, &dir);
        let runner = FakeRunner::new();
        runner.on("du -sk", ok("4\t/x\n"));
        runner.on("rsync", fail(23, "rsync: write failed"));
        assert!(matches!(copy_home_local(&project, &t, true, &runner).outcome, CopyOutcome::Failed(_)));
    }

    #[test]
    fn open_pr_follow_up_error_is_waiting_on_you_unless_new_report_exists() {
        let now: jiff::Timestamp = "2026-12-01T12:00:00Z".parse().unwrap();
        let live_error = Live {
            pane_exists: true,
            agent_state: Some("error".into()),
            agent_status_msg: "429 quota exceeded".into(),
            ..Live::default()
        };

        // Open PR + acknowledged report + state=error -> WaitingOnYou (not ReadyForReview).
        let open_pr_acked = Thread {
            status: Status::Open,
            pr_state: "open".into(),
            report_hash: "h1".into(),
            acked_report_hash: "h1".into(),
            ..Thread::default()
        };
        assert_eq!(group(&open_pr_acked, &live_error, now), Group::WaitingOnYou);

        // Approved open PR + acknowledged report + state=error -> WaitingOnYou (not Landing).
        let approved_pr_acked = Thread {
            pr_review: "approved".into(),
            ..open_pr_acked.clone()
        };
        assert_eq!(group(&approved_pr_acked, &live_error, now), Group::WaitingOnYou);

        // Brand-new unread report + state=error -> stays ReadyForReview.
        let unread_report = Thread {
            acked_report_hash: String::new(),
            ..open_pr_acked
        };
        assert_eq!(group(&unread_report, &live_error, now), Group::ReadyForReview);
    }

    #[test]
    fn after_field_is_backwards_compatible_and_validates_cycles() {
        // Legacy TOML without `after` deserializes cleanly; empty `after` is omitted.
        let legacy: Thread = toml::from_str("id = \"t-0001\"\ntitle = \"Old\"\nstatus = \"open\"\n").unwrap();
        assert!(legacy.after.is_empty());
        let serialized = toml::to_string(&legacy).unwrap();
        assert!(!serialized.contains("after"), "{serialized}");

        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let t1 = allocate(&project, |t| {
            t.title = "First".into();
            t.status = Status::Open;
        })
        .unwrap();
        let t2 = allocate(&project, |t| {
            t.title = "Second".into();
            t.status = Status::Open;
            t.after = vec![t1.id.clone()];
        })
        .unwrap();

        // Missing dependency rejected.
        assert!(validate_after(&project, "", &["t-9999".into()]).is_err());
        // Self dependency rejected.
        assert!(validate_after(&project, &t1.id, std::slice::from_ref(&t1.id)).is_err());
        // Cycle (t1 -> t2 -> t1) rejected.
        assert!(validate_after(&project, &t1.id, std::slice::from_ref(&t2.id)).is_err());
        // Valid deduplicated list accepted.
        let ok = validate_after(&project, "", &[t1.id.clone(), t2.id.clone(), t1.id.clone()]).unwrap();
        assert_eq!(ok, vec![t1.id.clone(), t2.id.clone()]);
    }

    #[test]
    fn upstream_status_queued_group_and_upstream_reports_append() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let t1 = allocate(&project, |t| {
            t.title = "Upstream".into();
            t.status = Status::Open;
        })
        .unwrap();
        let queued = Thread {
            id: "t-0002".into(),
            title: "Downstream".into(),
            status: Status::Open,
            prompt_pending: true,
            after: vec![t1.id.clone()],
            ..Thread::default()
        };
        assert!(queued.is_queued());
        let now: jiff::Timestamp = "2026-12-01T12:00:00Z".parse().unwrap();
        assert_eq!(queued.queued_note_with(&[t1.clone()], now).as_deref(), Some("queued after t-0001 (open)"));
        assert_eq!(group(&queued, &Live::default(), now), Group::Queued);

        // Open -> Waiting.
        assert_eq!(upstream_status(&project, &queued.after), UpstreamStatus::Waiting);

        // Failed -> Blocked.
        update(&project, &t1.id, |t| {
            t.status = Status::Failed;
            t.error = "build failed".into();
        })
        .unwrap();
        assert!(matches!(upstream_status(&project, &queued.after), UpstreamStatus::Blocked(_)));

        // Resolved without error -> Ready.
        update(&project, &t1.id, |t| {
            t.status = Status::Resolved;
            t.error.clear();
        })
        .unwrap();
        assert_eq!(upstream_status(&project, &queued.after), UpstreamStatus::Ready);

        // Appending `# Upstream reports` is idempotent and includes `threads/<id>.md`.
        let brief_path = root.path().join("brief.md");
        std::fs::write(&brief_path, "# Task\n\nDo work.\n").unwrap();
        append_upstream_reports(&brief_path, &project, &queued.after).unwrap();
        append_upstream_reports(&brief_path, &project, &queued.after).unwrap();
        let text = std::fs::read_to_string(&brief_path).unwrap();
        assert_eq!(text.matches("# Upstream reports").count(), 1, "{text}");
        assert!(text.contains("threads/t-0001.md"), "{text}");
    }

    #[test]
    fn queued_note_with_shows_upstream_working_age_and_blocked_reason() {
        let now: jiff::Timestamp = "2026-12-01T12:12:00Z".parse().unwrap();
        let working = Thread {
            id: "t-0001".into(),
            status: Status::Open,
            last_state: "working".into(),
            last_state_change: "2026-12-01T12:00:00Z".into(),
            ..Thread::default()
        };
        let failed = Thread {
            id: "t-0002".into(),
            status: Status::Failed,
            error: "exit 1".into(),
            ..Thread::default()
        };
        let queued = Thread {
            id: "t-0003".into(),
            status: Status::Open,
            prompt_pending: true,
            after: vec!["t-0001".into(), "t-0002".into()],
            ..Thread::default()
        };
        assert_eq!(
            queued.queued_note_with(&[working, failed], now).as_deref(),
            Some("queued after t-0001 (working 12m), t-0002 (blocked: failed: exit 1)")
        );
    }

    #[test]
    fn upstream_reports_section_handles_missing_report_gracefully() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let with_report = allocate(&project, |t| {
            t.title = "Has report".into();
            t.status = Status::Resolved;
            t.resolved_reason = "manual".into();
        })
        .unwrap();
        std::fs::write(home_report_path(&project, &with_report.id), "## Report\nDone.\n").unwrap();
        let no_report = allocate(&project, |t| {
            t.title = "Skipped".into();
            t.status = Status::Resolved;
            t.resolved_reason = "manual".into();
        })
        .unwrap();

        let section = upstream_reports_section(&project, &[with_report.id.clone(), no_report.id.clone()]);
        assert!(section.contains(&format!("`threads/{}.md`", with_report.id)), "{section}");
        assert!(
            section.contains(&format!("(no report file at `threads/{}.md`; resolved: manual)", no_report.id)),
            "{section}"
        );
    }

    #[test]
    fn claim_queued_placement_skips_resolved_and_serializes_checkouts() {
        let root = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let repo_str = std::fs::canonicalize(repo.path()).unwrap().to_string_lossy().into_owned();
        let project = project::create(root.path(), "demo", vec![]).unwrap();

        let upstream = allocate(&project, |t| {
            t.title = "Up".into();
            t.status = Status::Resolved;
        })
        .unwrap();
        let q1 = allocate(&project, |t| {
            t.title = "Checkout 1".into();
            t.kind = Kind::Checkout;
            t.repo = repo_str.clone();
            t.status = Status::Open;
            t.prompt_pending = true;
            t.after = vec![upstream.id.clone()];
        })
        .unwrap();
        let q2 = allocate(&project, |t| {
            t.title = "Checkout 2".into();
            t.kind = Kind::Checkout;
            t.repo = repo_str.clone();
            t.status = Status::Open;
            t.prompt_pending = true;
            t.after = vec![upstream.id.clone()];
        })
        .unwrap();

        // First checkout claims successfully -> Status::Starting.
        let c1 = claim_queued_placement(&project, &q1.id).unwrap();
        assert!(matches!(c1, QueuedClaim::Claimed(ref t) if t.status == Status::Starting));
        // Second checkout on the same repo sees CheckoutBusy while q1 is Starting.
        let c2 = claim_queued_placement(&project, &q2.id).unwrap();
        assert!(matches!(c2, QueuedClaim::CheckoutBusy { ref conflict_id, .. } if conflict_id == &q1.id));

        // Concurrently resolved thread is Skipped and never resurrected.
        update(&project, &q2.id, |t| {
            t.status = Status::Resolved;
            t.prompt_pending = false;
        })
        .unwrap();
        assert_eq!(claim_queued_placement(&project, &q2.id).unwrap(), QueuedClaim::Skipped);
    }

    #[test]
    fn upstream_cancelled_or_abandoned_blocks_downstream_and_surfaces_waiting_on_you() {
        let dir = tempfile::tempdir().unwrap();
        let project = project::create(dir.path(), "demo", vec![]).unwrap();
        let now: jiff::Timestamp = "2026-12-01T12:00:00Z".parse().unwrap();

        let cancelled = allocate(&project, |t| {
            t.title = "Cancelled".into();
            t.status = Status::Resolved;
            t.resolved_reason = "cancelled while queued".into();
        })
        .unwrap();
        let abandoned = allocate(&project, |t| {
            t.title = "Abandoned".into();
            t.status = Status::Resolved;
            t.resolved_reason = "abandoned".into();
        })
        .unwrap();
        let queued = allocate(&project, |t| {
            t.title = "Downstream".into();
            t.status = Status::Open;
            t.prompt_pending = true;
            t.after = vec![cancelled.id.clone(), abandoned.id.clone()];
        })
        .unwrap();

        match upstream_status(&project, &queued.after) {
            UpstreamStatus::Blocked(reasons) => {
                assert_eq!(reasons.len(), 2, "{reasons:?}");
                assert!(reasons[0].contains("cancelled while queued"), "{reasons:?}");
                assert!(reasons[1].contains("abandoned"), "{reasons:?}");
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        let note = queued.queued_note_with(&[cancelled, abandoned], now).unwrap();
        assert!(note.contains("blocked: cancelled while queued"), "{note}");
        assert!(note.contains("blocked: abandoned"), "{note}");

        let blocked_live = Live {
            queued_blocked: Some("upstream abandoned".into()),
            ..Live::default()
        };
        assert_eq!(group(&queued, &blocked_live, now), Group::WaitingOnYou);
    }
}


