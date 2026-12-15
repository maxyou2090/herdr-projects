//! Inbox items: events the ticker leaves for the coordinator.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::project::{self, Project};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub subject: String,
    pub created: String,
    pub summary: String,
    /// What happened, in a few words this binary chose ("merged", "blocked on
    /// a prompt"). The nudge line is built from subjects and events only, never
    /// from summaries, which may quote text from reports or GitHub.
    pub event: String,
    /// Empty except for `routine` and `handoff` items.
    #[serde(skip)]
    pub body: String,
    /// The lane this item is addressed to: its **id** (`docs/lanes.md` §4.3).
    /// Empty on every item written before lanes, and an empty lane reads as the
    /// default lane's (§10). `inbox::write_in` is the writer for items whose
    /// thread has a lane; project-level events stay empty.
    pub lane: String,
    /// Sender project slug for `handoff` items; empty for all other kinds.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_project: String,
    /// Sender lane id for `handoff` items; empty when sent outside a lane or
    /// for all other kinds.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_lane: String,
    /// Original inbox item id this handoff replies to; empty otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub in_reply_to: String,
    /// Referenced thread id for `handoff` items (`hp lane send --about-thread`);
    /// empty otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thread: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    Unhandled,
    Done,
}

impl ItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemStatus::Unhandled => "unhandled",
            ItemStatus::Done => "done",
        }
    }
}

fn inbox_dir(project: &Project) -> PathBuf {
    project.dir().join("inbox")
}

fn parse(text: &str) -> Option<Item> {
    let rest = text.strip_prefix("+++\n")?;
    let (front, body) = rest.split_once("\n+++\n").or_else(|| Some((rest.strip_suffix("\n+++")?, "")))?;
    let mut item: Item = toml::from_str(front).ok()?;
    item.body = body.trim_matches('\n').to_string();
    Some(item)
}

/// File-name-safe form of a subject (a thread id, routine name, lane id).
pub fn safe_subject(subject: &str) -> String {
    let cleaned: String = subject
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '-' })
        .take(40)
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() { "item".to_string() } else { cleaned }
}

/// Writes one item to the default lane. The id is
/// `<UTC timestamp>-<kind>-<subject>-<n>`, where `<n>` is a counter allocated
/// under the project lock, so two events in one tick never share a name.
/// `event` is a fixed phrase from this binary. `body` is empty except for
/// `routine` items.
pub fn write(project: &Project, kind: &str, subject: &str, event: &str, summary: &str, body: &str) -> Result<String> {
    write_in(project, "", kind, subject, event, summary, body)
}

/// The same, addressed to one lane. `lane` is a lane **id**; empty is the
/// default lane, which is what every project-level event (`session`, `space`,
/// `outage`, `routine`, `rename`, `config-error`) writes.
pub fn write_in(project: &Project, lane: &str, kind: &str, subject: &str, event: &str, summary: &str, body: &str) -> Result<String> {
    write_item(project, lane, kind, subject, event, summary, body, "", "", "", "")
}

/// Writes an asynchronous `handoff` inbox item to a target lane (empty means
/// the default lane), carrying sender `from_project` / `from_lane` metadata.
/// Offline-safe: persisted directly to disk and nudged by the ticker once the
/// target coordinator is idle.
#[cfg(test)]
pub fn write_handoff(
    project: &Project,
    lane: &str,
    subject: &str,
    from_project: &str,
    from_lane: &str,
    body: &str,
) -> Result<String> {
    write_handoff_with_reply(project, lane, subject, from_project, from_lane, "", body)
}

/// Writes an asynchronous `handoff` inbox item with an optional `in_reply_to`
/// original item id.
#[cfg(test)]
pub fn write_handoff_with_reply(
    project: &Project,
    lane: &str,
    subject: &str,
    from_project: &str,
    from_lane: &str,
    in_reply_to: &str,
    body: &str,
) -> Result<String> {
    let lock = project.lock()?;
    write_handoff_locked(project, &lock, lane, subject, from_project, from_lane, in_reply_to, "", body)
}

/// Writes an asynchronous `handoff` inbox item while the caller already holds
/// `project.lock()`, so lane validation and inbox write happen atomically
/// against a concurrent `lane close`.
#[allow(clippy::too_many_arguments)]
pub fn write_handoff_locked(
    project: &Project,
    lock: &project::ProjectLock,
    lane: &str,
    subject: &str,
    from_project: &str,
    from_lane: &str,
    in_reply_to: &str,
    thread: &str,
    body: &str,
) -> Result<String> {
    let first_line = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let preview: String = if first_line.chars().count() > 120 {
        let mut s: String = first_line.chars().take(120).collect();
        s.push('…');
        s
    } else {
        first_line.to_string()
    };
    let thread = thread.trim();
    let origin = match (from_project.trim(), from_lane.trim()) {
        ("", "") => String::new(),
        (proj, "") => format!("from {proj}"),
        ("", flane) => format!("from {flane}"),
        (proj, flane) => format!("from {proj}/{flane}"),
    };
    let prefix = match (origin.is_empty(), thread.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{origin}: "),
        (true, false) => format!("(about {thread}): "),
        (false, false) => format!("{origin} (about {thread}): "),
    };
    let summary = format!("{prefix}{preview}");
    write_item_locked(
        project,
        lock,
        lane,
        "handoff",
        subject,
        "handoff",
        &summary,
        body,
        from_project.trim(),
        from_lane.trim(),
        in_reply_to.trim(),
        thread,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_item(
    project: &Project,
    lane: &str,
    kind: &str,
    subject: &str,
    event: &str,
    summary: &str,
    body: &str,
    from_project: &str,
    from_lane: &str,
    in_reply_to: &str,
    thread: &str,
) -> Result<String> {
    let lock = project.lock()?;
    write_item_locked(
        project,
        &lock,
        lane,
        kind,
        subject,
        event,
        summary,
        body,
        from_project,
        from_lane,
        in_reply_to,
        thread,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_item_locked(
    project: &Project,
    _lock: &project::ProjectLock,
    lane: &str,
    kind: &str,
    subject: &str,
    event: &str,
    summary: &str,
    body: &str,
    from_project: &str,
    from_lane: &str,
    in_reply_to: &str,
    thread: &str,
) -> Result<String> {
    let counter_path = project.state_dir().join("inbox-counter.json");
    let n: u64 = project::read_json::<u64>(&counter_path).unwrap_or(0) + 1;
    project::write_json(&counter_path, &n)?;
    let stamp = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();
    let id = format!("{stamp}-{kind}-{}-{n}", safe_subject(subject));
    let item = Item {
        id: id.clone(),
        kind: kind.to_string(),
        subject: subject.to_string(),
        created: project::now(),
        // One line, no control characters: summaries are printed in the digest.
        summary: summary.chars().map(|c| if c.is_control() { ' ' } else { c }).collect(),
        event: event.to_string(),
        body: String::new(),
        lane: lane.to_string(),
        from_project: from_project.to_string(),
        from_lane: from_lane.to_string(),
        in_reply_to: in_reply_to.to_string(),
        thread: thread.to_string(),
    };
    let mut text = format!("+++\n{}+++\n", toml::to_string(&item)?);
    if !body.is_empty() {
        text.push('\n');
        text.push_str(body.trim_end());
        text.push('\n');
    }
    project::write_atomic(&inbox_dir(project).join(format!("{id}.md")), text.as_bytes())?;
    Ok(id)
}

/// The lane of the thread an item is about, from its record: the id to pass
/// to [`write_in`]. An absent record or an empty `lane` field is the default
/// lane, which is exactly what the empty string means.
pub fn lane_of_thread(project: &Project, id: &str) -> String {
    crate::thread::load(project, id).map(|thread| thread.lane).unwrap_or_default()
}

/// The item kinds whose `subject` is a thread id. Every other kind names
/// something else (a lane, a routine, a Space, a session, a file
/// stem), so "the thread of this item" is only a question for these three.
/// `thread-error` belongs here with the other two: it is written about a
/// thread's own pane, and one still in the inbox after that thread is
/// resolved describes a thread that no longer exists.
pub const THREAD_SUBJECT_KINDS: [&str; 3] = ["thread-state", "pr", "thread-error"];

/// Whether an inbox item is a `thread-state` alert announcing a new report.
pub fn is_new_report_item(item: &Item) -> bool {
    item.kind == "thread-state" && (item.event == "new report" || item.summary.contains("has a new report:"))
}

/// Moves the items about one thread to `inbox/done/`: the ones an event about
/// it left behind, which nobody can act on once the thread is resolved.
/// `created_before` is the instant the resolve started, so an item this same
/// resolve writes afterwards (`resolved`, a PR found at resolve) stays in the
/// inbox with its usual meaning. Returns how many moved.
pub fn done_for_thread(project: &Project, subject: &str, created_before: &str) -> Result<usize> {
    done_for_thread_with(project, subject, created_before, |_| true)
}

/// Moves transient items about one thread to `inbox/done/`, while preserving
/// any unhandled `new report` `thread-state` item. Used by `auto_resolve_nopr`
/// so auto-closing a report-only thread does not silently swallow an unread
/// report alert before the coordinator reads it.
pub fn done_for_thread_preserving_new_report(project: &Project, subject: &str, created_before: &str) -> Result<usize> {
    done_for_thread_with(project, subject, created_before, |item| !is_new_report_item(item))
}

fn done_for_thread_with<F>(project: &Project, subject: &str, created_before: &str, should_archive: F) -> Result<usize>
where
    F: Fn(&Item) -> bool,
{
    let before = created_before.parse::<jiff::Timestamp>().ok();
    let ids: Vec<String> = unhandled(project)
        .into_iter()
        .filter(|item| item.subject == subject && THREAD_SUBJECT_KINDS.contains(&item.kind.as_str()))
        .filter(|item| match (item.created.parse::<jiff::Timestamp>().ok(), before) {
            (Some(created), Some(before)) => created < before,
            // An item or a resolve with an unreadable timestamp is left
            // alone: archiving the wrong event is worse than a stale item.
            _ => false,
        })
        .filter(|item| should_archive(item))
        .map(|item| item.id)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    done(project, &ids, false)
}

/// Deletes handled items older than `days`.
pub fn prune_done(project: &Project, days: u64) {
    let Ok(entries) = std::fs::read_dir(inbox_dir(project).join("done")) else {
        return;
    };
    let limit = std::time::Duration::from_secs(days * 24 * 3600);
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn read_items_in(dir: &Path) -> Vec<Item> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<Item> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|text| parse(&text))
        .collect();
    items.sort_by(|a, b| a.id.cmp(&b.id));
    items
}

/// Unhandled items, oldest first (ids start with a UTC timestamp).
pub fn unhandled(project: &Project) -> Vec<Item> {
    read_items_in(&inbox_dir(project))
}

/// Archived items in `inbox/done/`, oldest first.
pub fn done_items(project: &Project) -> Vec<Item> {
    read_items_in(&inbox_dir(project).join("done"))
}

/// Lists unhandled (or archived when `archived` is true) inbox items, optionally
/// filtered to one lane. Read-only: never modifies seen state.
pub fn list_items(project: &Project, lane: Option<&str>, all_lanes: bool, archived: bool) -> Result<Vec<(Item, ItemStatus)>> {
    let status = if archived { ItemStatus::Done } else { ItemStatus::Unhandled };
    let mut items = if archived { done_items(project) } else { unhandled(project) };
    if !all_lanes {
        if let Some(handle) = lane {
            if let Some(registry) = crate::lanes::Registry::load(project) {
                let found = registry
                    .find(handle)
                    .with_context(|| format!("no lane `{handle}` in `{}`; `hp lane list {}` shows its lanes", project.slug, project.slug))?;
                let default_lane = registry
                    .default_lane()
                    .map(|l| l.id.clone())
                    .unwrap_or_else(|| crate::lanes::FALLBACK_ID.to_string());
                let scope = crate::lanes::Scope {
                    lane: found.id.clone(),
                    default_lane,
                };
                items.retain(|item| scope.admits(&item.lane));
            } else if handle != crate::lanes::FALLBACK_ID && handle != crate::lanes::DEFAULT_NAME {
                bail!("no lane `{handle}` in `{}`; `{}` has no lanes yet", project.slug, project.slug);
            }
        }
    }
    Ok(items.into_iter().map(|item| (item, status)).collect())
}

/// Prints `hp inbox list` in plain text or JSON.
pub fn print_list(project: &Project, lane: Option<&str>, all_lanes: bool, archived: bool, json: bool) -> Result<()> {
    let items = list_items(project, lane, all_lanes, archived)?;
    if json {
        let values: Vec<serde_json::Value> = items.iter().map(|(item, status)| show_json(item, *status)).collect();
        println!("{}", serde_json::to_string_pretty(&values)?);
        return Ok(());
    }
    for (item, _status) in items {
        let lane_col = if item.lane.is_empty() { "-" } else { item.lane.as_str() };
        println!("{}\t{}\t{}\t{}\t{}", item.id, lane_col, item.kind, item.subject, item.summary);
    }
    Ok(())
}

/// The unhandled items addressed to one lane. An empty item lane is the
/// default lane (§10). Without a registry nothing is filtered at all — that is
/// the zero-change promise for projects that never used lanes.
pub fn unhandled_in(project: &Project, lane: &str) -> Vec<Item> {
    let items = unhandled(project);
    if !crate::lanes::split_in_use(project) {
        return items;
    }
    let default_lane = crate::lanes::default_lane_id(project);
    let lane = if lane.is_empty() { default_lane.clone() } else { lane.to_string() };
    items
        .into_iter()
        .filter(|item| if item.lane.is_empty() { lane == default_lane } else { item.lane == lane })
        .collect()
}

/// Persisted seen state for one lane: the item ids shown by `hp context` and,
/// when confirmed, the coordinator session that saw them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct SeenState {
    #[serde(default)]
    ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    session: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawSeenState {
    Legacy(BTreeSet<String>),
    Scoped(SeenState),
}

fn seen_state_in(project: &Project, lane: &str) -> SeenState {
    let path = if !crate::lanes::split_in_use(project) {
        project.state_dir().join("inbox-seen.json")
    } else {
        let lane = if lane.is_empty() { crate::lanes::default_lane_id(project) } else { lane.to_string() };
        seen_path(project, &lane)
    };
    match project::read_json::<RawSeenState>(&path) {
        Some(RawSeenState::Scoped(state)) => state,
        Some(RawSeenState::Legacy(ids)) => SeenState { ids, session: String::new() },
        None => SeenState::default(),
    }
}

/// The seen set of one lane. With a `lanes.json` every lane gets its own
/// `.state/inbox-seen/<lane>.json`; without one the old single file is used
/// and no directory is ever created (§4.3, §10).
pub fn seen_in(project: &Project, lane: &str) -> BTreeSet<String> {
    seen_state_in(project, lane).ids
}

fn seen_path(project: &Project, lane: &str) -> PathBuf {
    project.state_dir().join("inbox-seen").join(format!("{}.json", safe_subject(lane)))
}

/// Records that `context` showed these items, so they are nudged once only.
/// The default lane's set.
#[cfg(test)]
pub fn mark_seen(project: &Project, ids: &[String]) -> Result<()> {
    mark_seen_session(project, ids, None)
}

/// Records that `context` showed these items for the default lane, scoped to
/// `session` when confirmed.
pub fn mark_seen_session(project: &Project, ids: &[String], session: Option<&str>) -> Result<()> {
    mark_seen_in_session(project, &crate::lanes::default_lane_id(project), ids, session)
}

/// Records that one lane's `context` showed these items. The live set used to
/// prune old ids is that same lane's [`unhandled_in`], never the project-wide
/// one: pruning against another lane's live set would delete its seen records.
#[cfg(test)]
pub fn mark_seen_in(project: &Project, lane: &str, ids: &[String]) -> Result<()> {
    mark_seen_in_session(project, lane, ids, None)
}

/// Records that one lane's `context` showed these items, scoped to `session`
/// when confirmed. When a confirmed new session differs from the session that
/// previously recorded `seen`, stale ids from the previous session are replaced
/// instead of merged across sessions.
pub fn mark_seen_in_session(project: &Project, lane: &str, ids: &[String], session: Option<&str>) -> Result<()> {
    let cur_session = session.map(str::trim).filter(|s| !s.is_empty());
    if ids.is_empty() && cur_session.is_none() {
        return Ok(());
    }
    let _lock = project.lock()?;
    let prev = seen_state_in(project, lane);
    let mut next = match cur_session {
        Some(cur) => {
            if prev.session != cur {
                if ids.is_empty() && prev.ids.is_empty() {
                    return Ok(());
                }
                SeenState {
                    ids: ids.iter().cloned().collect(),
                    session: cur.to_string(),
                }
            } else {
                if ids.is_empty() {
                    return Ok(());
                }
                let mut all = prev.ids;
                all.extend(ids.iter().cloned());
                SeenState {
                    ids: all,
                    session: cur.to_string(),
                }
            }
        }
        None => {
            let mut all = prev.ids;
            all.extend(ids.iter().cloned());
            SeenState {
                ids: all,
                session: String::new(),
            }
        }
    };
    // Ids of items that no longer exist are dropped so the file stays small,
    // within this lane only.
    let live: BTreeSet<String> = unhandled_in(project, lane).into_iter().map(|i| i.id).collect();
    next.ids.retain(|id| live.contains(id));
    if !crate::lanes::split_in_use(project) {
        let path = project.state_dir().join("inbox-seen.json");
        return if next.session.is_empty() {
            project::write_json(&path, &next.ids)
        } else {
            project::write_json(&path, &next)
        };
    }
    let lane = if lane.is_empty() { crate::lanes::default_lane_id(project) } else { lane.to_string() };
    let dir = project.state_dir().join("inbox-seen");
    std::fs::create_dir_all(&dir)?;
    let path = seen_path(project, &lane);
    if next.session.is_empty() {
        project::write_json(&path, &next.ids)
    } else {
        project::write_json(&path, &next)
    }
}

/// An item id is also a file name, so it is checked before any path is built.
fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok || id.contains("..") {
        bail!("`{id}` is not an inbox item id");
    }
    Ok(())
}

enum IdMatch {
    Exact(String, ItemStatus),
    Unique(String, ItemStatus),
    Ambiguous(Vec<(String, ItemStatus)>),
    None,
}

fn list_item_ids(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            s.strip_suffix(".md").map(str::to_string)
        })
        .collect();
    ids.sort();
    ids
}

fn resolve_id_match(project: &Project, query: &str, include_done: bool) -> Result<IdMatch> {
    validate_id(query)?;
    let dir = inbox_dir(project);
    let file = format!("{query}.md");
    if dir.join(&file).is_file() {
        return Ok(IdMatch::Exact(query.to_string(), ItemStatus::Unhandled));
    }
    if include_done && dir.join("done").join(&file).is_file() {
        return Ok(IdMatch::Exact(query.to_string(), ItemStatus::Done));
    }

    let mut all: Vec<(String, ItemStatus)> = list_item_ids(&dir)
        .into_iter()
        .map(|id| (id, ItemStatus::Unhandled))
        .collect();
    if include_done {
        all.extend(list_item_ids(&dir.join("done")).into_iter().map(|id| (id, ItemStatus::Done)));
    }

    let suffix: Vec<(String, ItemStatus)> = all.iter().filter(|(id, _)| id.ends_with(query)).cloned().collect();
    if suffix.len() == 1 {
        let (id, status) = suffix.into_iter().next().unwrap();
        return Ok(IdMatch::Unique(id, status));
    }
    if suffix.len() > 1 {
        return Ok(IdMatch::Ambiguous(suffix));
    }

    let substr: Vec<(String, ItemStatus)> = all.into_iter().filter(|(id, _)| id.contains(query)).collect();
    if substr.len() == 1 {
        let (id, status) = substr.into_iter().next().unwrap();
        return Ok(IdMatch::Unique(id, status));
    }
    if substr.len() > 1 {
        return Ok(IdMatch::Ambiguous(substr));
    }
    Ok(IdMatch::None)
}

fn format_ambiguous_error(project: &Project, query: &str, candidates: &[(String, ItemStatus)], include_done: bool) -> anyhow::Error {
    let mut lines = Vec::new();
    for (id, status) in candidates.iter().take(10) {
        if include_done {
            lines.push(format!("  {id} ({})", status.as_str()));
        } else {
            lines.push(format!("  {id}"));
        }
    }
    if candidates.len() > 10 {
        lines.push(format!("  ... and {} more", candidates.len() - 10));
    }
    anyhow::anyhow!(
        "ambiguous inbox item id `{query}` in `{}`; matches:\n{}",
        project.slug,
        lines.join("\n")
    )
}

/// Resolves an exact inbox item id or a unique suffix/substring match.
/// When `include_done` is true, searches both `inbox/` and `inbox/done/`.
pub fn resolve_id(project: &Project, query: &str, include_done: bool) -> Result<(String, ItemStatus)> {
    match resolve_id_match(project, query, include_done)? {
        IdMatch::Exact(id, status) | IdMatch::Unique(id, status) => Ok((id, status)),
        IdMatch::Ambiguous(candidates) => Err(format_ambiguous_error(project, query, &candidates, include_done)),
        IdMatch::None => bail!("no inbox item `{query}` in `{}`", project.slug),
    }
}

/// Moves items to `inbox/done/`. Returns how many moved.
///
/// When `all` is true:
/// - `lane = Some(id)` archives only that lane's unhandled items (via [`unhandled_in`]).
/// - `lane = None` archives every unhandled item across all lanes.
pub fn done_in(project: &Project, ids: &[String], all: bool, lane: Option<&str>) -> Result<usize> {
    let queries: Vec<String> = if all {
        match lane {
            Some(lane) => unhandled_in(project, lane),
            None => unhandled(project),
        }
        .into_iter()
        .map(|i| i.id)
        .collect()
    } else {
        ids.to_vec()
    };
    for id in &queries {
        validate_id(id)?;
    }
    let _lock = project.lock()?;
    let dir = inbox_dir(project);
    let mut resolved = Vec::with_capacity(queries.len());
    for query in &queries {
        if all {
            resolved.push(query.clone());
            continue;
        }
        match resolve_id_match(project, query, false)? {
            IdMatch::Exact(id, _) | IdMatch::Unique(id, _) => {
                if !resolved.contains(&id) {
                    resolved.push(id);
                }
            }
            IdMatch::Ambiguous(candidates) => {
                return Err(format_ambiguous_error(project, query, &candidates, false));
            }
            IdMatch::None => {
                eprintln!("no unhandled item `{query}`");
            }
        }
    }
    let mut moved = 0;
    for id in &resolved {
        let from = dir.join(format!("{id}.md"));
        if !from.is_file() {
            eprintln!("no unhandled item `{id}`");
            continue;
        }
        std::fs::rename(&from, dir.join("done").join(format!("{id}.md")))?;
        moved += 1;
    }
    Ok(moved)
}

/// Moves items to `inbox/done/` (across all lanes when `all` is true). Returns how many moved.
pub fn done(project: &Project, ids: &[String], all: bool) -> Result<usize> {
    done_in(project, ids, all, None)
}

/// Archives unhandled items that were already marked seen by `hp context`
/// for `lane` (or across the default/unsplit inbox when `lane` is `None`).
#[cfg(test)]
pub fn done_seen(project: &Project, lane: Option<&str>) -> Result<usize> {
    done_seen_for_session(project, lane, None)
}

/// Archives unhandled items seen by the current coordinator session for `lane`
/// (or across the default/unsplit inbox when `lane` is `None`). Refuses when
/// no unhandled items were seen by the confirmed current session, preventing a
/// new session from silently archiving items that only an earlier session saw.
pub fn done_seen_for_session(project: &Project, lane: Option<&str>, session: Option<&str>) -> Result<usize> {
    let seen_lane = lane.unwrap_or(crate::lanes::FALLBACK_ID);
    let seen_state = seen_state_in(project, seen_lane);
    let caller = session.map(str::trim).filter(|s| !s.is_empty());
    let recorded = (!seen_state.session.is_empty()).then_some(seen_state.session.as_str());
    match (caller, recorded) {
        (Some(cur), Some(rec)) if cur != rec => {
            bail!("refusing `--seen`: no inbox items have been seen by the current session (run `hp context` first or pass explicit item ids)");
        }
        (Some(_), None) => {
            bail!("refusing `--seen`: no inbox items have been seen by the current session (run `hp context` first or pass explicit item ids)");
        }
        (None, Some(_)) => {
            bail!("refusing `--seen`: cannot confirm caller session matches the session that viewed these inbox items (pass explicit item ids instead)");
        }
        _ => {}
    }
    if seen_state.ids.is_empty() {
        bail!("refusing `--seen`: no unhandled inbox items have been seen by the current session (run `hp context` first or pass explicit item ids)");
    }
    let items = match lane {
        Some(l) => unhandled_in(project, l),
        None => unhandled(project),
    };
    let ids: Vec<String> = items
        .into_iter()
        .filter(|item| seen_state.ids.contains(&item.id))
        .map(|item| item.id)
        .collect();
    if ids.is_empty() {
        bail!("refusing `--seen`: no unhandled inbox items have been seen by the current session (run `hp context` first or pass explicit item ids)");
    }
    done_in(project, &ids, false, None)
}

/// Loads one inbox item by exact id or unique suffix/substring from `inbox/<id>.md`
/// (unhandled) or `inbox/done/<id>.md` (done). Read-only: never modifies seen state.
pub fn load_item(project: &Project, id: &str) -> Result<(Item, ItemStatus)> {
    let (resolved, status) = resolve_id(project, id, true)?;
    let dir = inbox_dir(project);
    let path = match status {
        ItemStatus::Unhandled => dir.join(format!("{resolved}.md")),
        ItemStatus::Done => dir.join("done").join(format!("{resolved}.md")),
    };
    let text = std::fs::read_to_string(&path)?;
    let item = parse(&text).ok_or_else(|| anyhow::anyhow!("inbox item `{resolved}` could not be parsed"))?;
    Ok((item, status))
}

/// Formats an inbox item for `hp inbox show` (plain text).
pub fn show_text(item: &Item, status: ItemStatus) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "id: {}", item.id);
    let _ = writeln!(out, "status: {}", status.as_str());
    let _ = writeln!(out, "kind: {}", item.kind);
    let _ = writeln!(out, "subject: {}", item.subject);
    let _ = writeln!(out, "created: {}", item.created);
    if !item.lane.is_empty() {
        let _ = writeln!(out, "lane: {}", item.lane);
    }
    if !item.event.is_empty() {
        let _ = writeln!(out, "event: {}", item.event);
    }
    if !item.from_project.is_empty() || !item.from_lane.is_empty() {
        let from = match (item.from_project.as_str(), item.from_lane.as_str()) {
            (p, "") => p.to_string(),
            ("", l) => l.to_string(),
            (p, l) => format!("{p}/{l}"),
        };
        let _ = writeln!(out, "from: {from}");
    }
    if !item.in_reply_to.is_empty() {
        let _ = writeln!(out, "in_reply_to: {}", item.in_reply_to);
    }
    if !item.thread.is_empty() {
        let _ = writeln!(out, "thread: {}", item.thread);
    }
    if !item.summary.is_empty() {
        let _ = writeln!(out, "summary: {}", item.summary);
    }
    if !item.body.is_empty() {
        let _ = writeln!(out, "\n{}", item.body);
    }
    out
}

/// Formats an inbox item for `hp inbox show --json`.
pub fn show_json(item: &Item, status: ItemStatus) -> serde_json::Value {
    serde_json::json!({
        "id": item.id,
        "status": status.as_str(),
        "kind": item.kind,
        "subject": item.subject,
        "created": item.created,
        "lane": item.lane,
        "event": item.event,
        "from_project": item.from_project,
        "from_lane": item.from_lane,
        "in_reply_to": item.in_reply_to,
        "thread": item.thread,
        "summary": item.summary,
        "body": item.body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_item(project: &Project, id: &str, body: &str) {
        let text = format!(
            "+++\nid = \"{id}\"\nkind = \"routine\"\nsubject = \"r\"\ncreated = \"2026-09-17T00:00:00Z\"\nsummary = \"s\"\n+++\n{body}"
        );
        std::fs::write(inbox_dir(project).join(format!("{id}.md")), text).unwrap();
    }

    #[test]
    fn lists_marks_seen_and_moves_to_done() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        write_item(&project, "20260917T000002Z-routine-r-2", "\nbody text\n");
        write_item(&project, "20260917T000001Z-routine-r-1", "");
        let items = unhandled(&project);
        assert_eq!(items.len(), 2);
        assert!(items[0].id.ends_with("-1"));
        assert_eq!(items[1].body, "body text");

        mark_seen(&project, &[items[0].id.clone()]).unwrap();
        assert_eq!(seen_in(&project, crate::lanes::FALLBACK_ID).len(), 1);

        assert_eq!(done(&project, &[items[0].id.clone()], false).unwrap(), 1);
        assert_eq!(unhandled(&project).len(), 1);
        assert!(inbox_dir(&project).join("done").join(format!("{}.md", items[0].id)).is_file());
        assert_eq!(done(&project, &[], true).unwrap(), 1);
        assert!(unhandled(&project).is_empty());
    }

    #[test]
    fn two_events_in_one_tick_get_two_items() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let a = write(&project, "thread-state", "t-0001", "idle", "first", "").unwrap();
        let b = write(&project, "thread-state", "t-0001", "idle", "second\nline", "").unwrap();
        assert_ne!(a, b);
        assert!(a.ends_with("-thread-state-t-0001-1"), "{a}");
        assert!(b.ends_with("-thread-state-t-0001-2"), "{b}");
        let items = unhandled(&project);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].summary, "second line");
        assert!(items.iter().all(|i| i.body.is_empty()));
        // A written item can be marked done by its id.
        assert_eq!(done(&project, &[a], false).unwrap(), 1);
    }

    #[test]
    fn routine_items_carry_a_body_and_subjects_are_made_file_safe() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        let id = write(&project, "outage", "Elias MacBook/../x", "unreachable", "down", "").unwrap();
        assert!(id.contains("-outage-elias-macbook----x-"), "{id}");
        write(&project, "routine", "nightly", "due", "due", "Check the build.\n\n```\nout\n```").unwrap();
        let routine = unhandled(&project).into_iter().find(|i| i.kind == "routine").unwrap();
        assert!(routine.body.starts_with("Check the build."));
        assert!(routine.body.ends_with("```"));
    }

    fn two_lane_project() -> (tempfile::TempDir, Project) {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        crate::lanes::Registry::ensure_written(&project).unwrap();
        let mut registry = crate::lanes::Registry::load(&project).unwrap();
        registry.create("books", "收藏");
        registry.save(&project).unwrap();
        (root, project)
    }

    #[test]
    fn write_in_addresses_one_lane_and_lane_of_thread_reads_the_record() {
        let (_root, project) = two_lane_project();
        crate::thread::allocate(&project, |t| {
            t.title = "Task".into();
            t.lane = "c-2".into();
        })
        .unwrap();
        let id = write_in(&project, "c-2", "thread-state", "t-0001", "idle", "s", "").unwrap();
        let item = unhandled(&project).into_iter().find(|i| i.id == id).unwrap();
        assert_eq!(item.lane, "c-2");
        assert_eq!(lane_of_thread(&project, "t-0001"), "c-2");
        assert_eq!(lane_of_thread(&project, "t-9999"), "", "an absent record is the default lane");
        // A project-level event stays empty, i.e. the default lane.
        let id = write(&project, "session", "session", "restarted", "s", "").unwrap();
        assert_eq!(unhandled(&project).into_iter().find(|i| i.id == id).unwrap().lane, "");
    }

    #[test]
    fn seen_state_is_one_file_without_a_registry_and_one_file_per_lane_with_one() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        write_item(&project, "20260917T000001Z-routine-r-1", "");
        mark_seen(&project, &["20260917T000001Z-routine-r-1".to_string()]).unwrap();
        assert!(project.state_dir().join("inbox-seen.json").is_file());
        assert!(!project.state_dir().join("inbox-seen").exists(), "no registry, no directory");

        // A registry switches to per-lane shards; the old file is neither read
        // nor written any more, and reading a lane writes no directory yet.
        let (_root, project) = two_lane_project();
        assert!(seen_in(&project, "c-1").is_empty());
        assert!(!project.state_dir().join("inbox-seen").exists());
        let a = write_in(&project, "c-1", "thread-state", "t-0001", "idle", "a", "").unwrap();
        mark_seen(&project, std::slice::from_ref(&a)).unwrap();
        assert!(project.state_dir().join("inbox-seen/c-1.json").is_file());
        assert!(seen_in(&project, crate::lanes::FALLBACK_ID).contains(&a));
        assert!(!project.state_dir().join("inbox-seen.json").exists(), "the old file is not written");
        assert!(!project.state_dir().join("inbox-seen/c-2.json").exists(), "only the lane that read");
    }

    #[test]
    fn marking_one_lanes_items_seen_leaves_another_lanes_items_and_seen_alone() {
        let (_root, project) = two_lane_project();
        let a = write_in(&project, "c-1", "thread-state", "t-0001", "idle", "a", "").unwrap();
        let b = write_in(&project, "c-2", "thread-state", "t-0002", "idle", "b", "").unwrap();
        assert_eq!(unhandled_in(&project, "c-1").len(), 1);
        assert_eq!(unhandled_in(&project, "c-2").len(), 1);
        // Lane A marks its item seen: B's item is untouched, and B's seen set
        // is not created.
        mark_seen_in(&project, "c-1", std::slice::from_ref(&a)).unwrap();
        assert!(seen_in(&project, "c-1").contains(&a));
        assert!(!seen_in(&project, "c-2").contains(&a));
        assert!(!project.state_dir().join("inbox-seen/c-2.json").exists());
        assert_eq!(unhandled_in(&project, "c-2").len(), 1, "B's item is still unhandled");
        // B marks its own: A's file still exists and still has A's id. Pruning
        // against B's live set must not delete it.
        mark_seen_in(&project, "c-2", std::slice::from_ref(&b)).unwrap();
        assert!(seen_in(&project, "c-1").contains(&a), "A's seen set survives B's mark_seen");
        assert!(seen_in(&project, "c-2").contains(&b));
        // Marking A again after B also keeps both.
        mark_seen_in(&project, "c-1", std::slice::from_ref(&a)).unwrap();
        assert!(seen_in(&project, "c-1").contains(&a));
        assert!(seen_in(&project, "c-2").contains(&b));
    }

    #[test]
    fn hostile_ids_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        for bad in ["../PROJECT", "a/b", "", ".hidden", "x..y"] {
            assert!(done(&project, &[bad.to_string()], false).is_err(), "{bad}");
        }
    }

    #[test]
    fn done_in_isolates_by_lane_and_none_archives_all_lanes() {
        let (_root, project) = two_lane_project();
        let c1_explicit = write_in(&project, "c-1", "thread-state", "t-0001", "idle", "c1", "").unwrap();
        let c1_default = write(&project, "routine", "sweep", "due", "default", "").unwrap();
        let c2_item = write_in(&project, "c-2", "thread-state", "t-0002", "idle", "c2", "").unwrap();

        // Archiving c-2 only must leave c-1 and default-lane items untouched.
        assert_eq!(done_in(&project, &[], true, Some("c-2")).unwrap(), 1);
        assert!(unhandled_in(&project, "c-2").is_empty());
        let remaining_c1: BTreeSet<String> = unhandled_in(&project, "c-1").into_iter().map(|i| i.id).collect();
        assert_eq!(remaining_c1, BTreeSet::from([c1_explicit.clone(), c1_default.clone()]));

        // Add another c-2 item, then archive c-1 only: c-2 stays untouched.
        let c2_item_2 = write_in(&project, "c-2", "thread-state", "t-0003", "idle", "c2-2", "").unwrap();
        assert_eq!(done_in(&project, &[], true, Some("c-1")).unwrap(), 2);
        assert!(unhandled_in(&project, "c-1").is_empty());
        let remaining_c2: Vec<String> = unhandled_in(&project, "c-2").into_iter().map(|i| i.id).collect();
        assert_eq!(remaining_c2, vec![c2_item_2]);

        // Add one in c-1 again, then archive across all lanes (lane = None).
        let _ = write_in(&project, "c-1", "thread-state", "t-0004", "idle", "c1-2", "").unwrap();
        assert_eq!(done_in(&project, &[], true, None).unwrap(), 2);
        assert!(unhandled(&project).is_empty());
        assert!(inbox_dir(&project).join("done").join(format!("{c2_item}.md")).is_file());
    }

    #[test]
    fn write_handoff_persists_sender_metadata_and_body_in_target_lane() {
        let (_root, project) = two_lane_project();
        let id = write_handoff(
            &project,
            "c-2",
            "api-contract",
            "upstream-proj",
            "c-1",
            "First line of handoff.\nSecond line with details.",
        )
        .unwrap();
        assert!(id.contains("-handoff-api-contract-"), "{id}");
        assert!(unhandled_in(&project, "c-1").is_empty());
        let c2 = unhandled_in(&project, "c-2");
        assert_eq!(c2.len(), 1);
        let item = &c2[0];
        assert_eq!(item.kind, "handoff");
        assert_eq!(item.subject, "api-contract");
        assert_eq!(item.lane, "c-2");
        assert_eq!(item.from_project, "upstream-proj");
        assert_eq!(item.from_lane, "c-1");
        assert!(item.summary.contains("from upstream-proj/c-1: First line of handoff."), "{}", item.summary);
        assert_eq!(item.body, "First line of handoff.\nSecond line with details.");
    }

    #[test]
    fn load_item_reads_unhandled_and_done_and_formats_text_and_json() {
        let (_root, project) = two_lane_project();
        let id = write_handoff_with_reply(
            &project,
            "c-2",
            "Re: api",
            "sender-proj",
            "c-1",
            "20261203T000000Z-handoff-api-1",
            "Full reply body\nLine 2",
        )
        .unwrap();

        let (item, status) = load_item(&project, &id).unwrap();
        assert_eq!(status, ItemStatus::Unhandled);
        assert_eq!(item.in_reply_to, "20261203T000000Z-handoff-api-1");
        let text = show_text(&item, status);
        assert!(text.contains("status: unhandled"), "{text}");
        assert!(text.contains("from: sender-proj/c-1"), "{text}");
        assert!(text.contains("in_reply_to: 20261203T000000Z-handoff-api-1"), "{text}");
        assert!(text.contains("Full reply body\nLine 2"), "{text}");

        let json = show_json(&item, status);
        assert_eq!(json["status"], "unhandled");
        assert_eq!(json["in_reply_to"], "20261203T000000Z-handoff-api-1");
        assert_eq!(json["body"], "Full reply body\nLine 2");

        // Archiving moves it to done, and load_item still finds it as Done.
        assert_eq!(done_in(&project, std::slice::from_ref(&id), false, None).unwrap(), 1);
        let (_, status_after) = load_item(&project, &id).unwrap();
        assert_eq!(status_after, ItemStatus::Done);
        assert!(load_item(&project, "20261203T000000Z-missing-1").is_err());
    }

    #[test]
    fn done_seen_archives_only_seen_items_in_target_lane() {
        let (_root, project) = two_lane_project();
        let c1_seen = write_in(&project, "c-1", "thread-state", "t-0001", "idle", "seen", "").unwrap();
        let c1_new = write_in(&project, "c-1", "thread-state", "t-0002", "idle", "new", "").unwrap();
        let c2_seen = write_in(&project, "c-2", "thread-state", "t-0003", "idle", "c2", "").unwrap();

        mark_seen_in(&project, "c-1", std::slice::from_ref(&c1_seen)).unwrap();
        mark_seen_in(&project, "c-2", std::slice::from_ref(&c2_seen)).unwrap();

        // Only c1_seen is archived when running done_seen on c-1; c1_new and c2_seen remain.
        assert_eq!(done_seen(&project, Some("c-1")).unwrap(), 1);
        let left_c1: Vec<String> = unhandled_in(&project, "c-1").into_iter().map(|i| i.id).collect();
        assert_eq!(left_c1, vec![c1_new]);
        let left_c2: Vec<String> = unhandled_in(&project, "c-2").into_iter().map(|i| i.id).collect();
        assert_eq!(left_c2, vec![c2_seen]);
    }

    #[test]
    fn list_items_filters_by_lane_and_done_status() {
        let (_root, project) = two_lane_project();
        let c1_a = write_in(&project, "c-1", "thread-state", "t-0001", "idle", "c1 a", "").unwrap();
        let c2_a = write_in(&project, "c-2", "thread-state", "t-0002", "idle", "c2 a", "").unwrap();

        let all = list_items(&project, None, false, false).unwrap();
        assert_eq!(all.len(), 2);
        let only_c2 = list_items(&project, Some("books"), false, false).unwrap();
        assert_eq!(only_c2.len(), 1);
        assert_eq!(only_c2[0].0.id, c2_a);
        assert_eq!(only_c2[0].1, ItemStatus::Unhandled);

        // Archive c1_a and check `--done` listing.
        assert_eq!(done_in(&project, std::slice::from_ref(&c1_a), false, None).unwrap(), 1);
        let archived = list_items(&project, None, true, true).unwrap();
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].0.id, c1_a);
        assert_eq!(archived[0].1, ItemStatus::Done);
        // `list_items` is read-only and never touches seen state.
        assert!(seen_in(&project, "c-1").is_empty());
        assert!(seen_in(&project, "c-2").is_empty());
    }

    #[test]
    fn resolve_id_supports_unique_suffix_and_substring_and_rejects_ambiguous() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        write_item(&project, "20261203T000001Z-handoff-alpha-1", "alpha");
        write_item(&project, "20261203T000002Z-handoff-beta-2", "beta");

        // Unique suffix
        let (id, status) = resolve_id(&project, "alpha-1", true).unwrap();
        assert_eq!(id, "20261203T000001Z-handoff-alpha-1");
        assert_eq!(status, ItemStatus::Unhandled);

        // Unique substring
        let (item, _) = load_item(&project, "beta").unwrap();
        assert_eq!(item.id, "20261203T000002Z-handoff-beta-2");

        // Ambiguous substring errors and lists candidates
        let err = resolve_id(&project, "handoff", true).unwrap_err().to_string();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(err.contains("20261203T000001Z-handoff-alpha-1"), "{err}");
        assert!(err.contains("20261203T000002Z-handoff-beta-2"), "{err}");

        // done_in rejects ambiguous and archives unique suffix
        assert!(done_in(&project, &["handoff".into()], false, None).is_err());
        assert_eq!(done_in(&project, &["alpha-1".into()], false, None).unwrap(), 1);
        let (done_id, done_status) = resolve_id(&project, "alpha-1", true).unwrap();
        assert_eq!(done_id, "20261203T000001Z-handoff-alpha-1");
        assert_eq!(done_status, ItemStatus::Done);
    }
}
