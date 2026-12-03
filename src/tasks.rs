//! TASKS.md: `## List` headings, one `- [ ] title (owner) · t-0007` line per
//! task, and an optional description indented under its task line.
//!
//! `hp task` is the only writer: every write is one `Project::lock()`-protected
//! read-modify-write that leaves every other byte of the file alone (other
//! sections, blank lines, comments, indentation, CRLF and a missing final
//! newline). The one exception is `tidy`, which is asked for the blank lines
//! and empty headings no task owns and touches nothing else. The read path
//! never rewrites anything. An empty heading is only ever removed when the
//! caller asks for it (`--prune-empty`): `# Tasks` / `## Backlog` is the
//! house's own skeleton, not litter.
//!
//! Headings can be shared (`## Backlog`) or belong to one lane
//! (`## <lane label or name>/<list>`), following `docs/lanes.md` §8. A project
//! without `.state/lanes.json` has no lane headings: `hp task` still works and
//! every list is shared, byte for byte as before lanes existed.

use anyhow::{bail, Result};
use std::fmt;
use std::path::Path;

use crate::lanes::{Lane, Registry};
use crate::project::Project;

/// Who a task is assigned to: the text in its `(...)`. The thread running it
/// is status, kept apart in `Task::thread`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Owner {
    /// No `(...)`, or an old `(agent)`.
    #[default]
    Unassigned,
    /// `(me)`: the user.
    Me,
    /// `(codex-fast)`, a profile here; `None` is an old `(agent → t-0007)`:
    /// this machine's default thread profile.
    Agent { profile: Option<String> },
    /// `(@m1)` or `(codex-fast@m1)`: an owner that named another machine.
    /// Threads only start on this machine now, so it is kept as written and
    /// refused with a clear error, never read as a person's name.
    Machine(String),
    /// Free text that is not name-shaped, such as `Priya Rao`: a person the
    /// user named. A name-shaped owner that is no profile here (`Priya`)
    /// parses as `Agent` and is told apart by `is_person`.
    Person(String),
}

impl Owner {
    pub fn parse(text: &str) -> Owner {
        let text = text.trim();
        match text {
            "" | "agent" => return Owner::Unassigned,
            "me" => return Owner::Me,
            _ => {}
        }
        if let Some((profile, machine)) = text.split_once('@') {
            let profile_ok = profile.is_empty() || crate::profiles::validate_name(profile).is_ok();
            return if profile_ok && is_machine_name(machine) { Owner::Machine(text.to_string()) } else { Owner::Person(text.to_string()) };
        }
        if crate::profiles::validate_name(text).is_ok() { Owner::Agent { profile: Some(text.to_string()) } } else { Owner::Person(text.to_string()) }
    }

    /// Whether this owner is a person: free text, or a bare name that
    /// `is_profile` does not know. An `@machine` owner is not a person.
    pub fn is_person(&self, is_profile: impl Fn(&str) -> bool) -> bool {
        match self {
            Owner::Person(_) => true,
            Owner::Agent { profile: Some(profile) } => !is_profile(profile),
            _ => false,
        }
    }
}

/// A machine label as an old TASKS.md line could name one: letters, digits,
/// `.`, `_` and `-`. Only used to recognise such an owner, never to reach one.
pub fn is_machine_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Owner::Unassigned => Ok(()),
            Owner::Me => f.write_str("me"),
            Owner::Agent { profile: None } => f.write_str("default profile"),
            Owner::Agent { profile: Some(profile) } => f.write_str(profile),
            Owner::Machine(text) => f.write_str(text),
            Owner::Person(text) => f.write_str(text),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Task {
    pub list: String,
    pub title: String,
    pub owner: Owner,
    /// The thread running the task: ` · t-0007` after the owner.
    pub thread: Option<String>,
    /// The indented lines under the task line, with the indent removed.
    pub description: String,
    /// The lane id when the task sits under `## <lane label or name>/<list>`
    /// and the prefix names exactly one lane. `None` is a shared list, which
    /// every lane sees (a project with no registry has only shared lists).
    pub lane: Option<String>,
}

fn is_task_line(line: &str) -> bool {
    line.trim_start().starts_with("- [") && line.trim_start().get(3..5).is_some_and(|s| s.ends_with(']'))
}

fn is_done_task_line(line: &str) -> bool {
    is_task_line(line) && matches!(line.trim_start().as_bytes().get(3), Some(b'x' | b'X'))
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The description lines that follow the task line at `index`: indented,
/// not themselves task lines; blank lines count only between such lines.
fn body(lines: &[&str], index: usize) -> (Vec<String>, usize) {
    let base = indent(lines[index]);
    let mut end = index + 1;
    let mut last = index;
    while end < lines.len() {
        let line = lines[end];
        if line.trim().is_empty() {
            end += 1;
            continue;
        }
        if indent(line) <= base || is_task_line(line) || line.starts_with('#') {
            break;
        }
        last = end;
        end += 1;
    }
    let taken: Vec<&str> = lines[index + 1..=last].to_vec();
    let cut = taken.iter().filter(|l| !l.trim().is_empty()).map(|l| indent(l)).min().unwrap_or(0);
    let text = taken.iter().map(|l| if l.trim().is_empty() { String::new() } else { l[cut..].trim_end().to_string() }).collect();
    (text, last + 1)
}

pub fn parse(text: &str) -> Vec<Task> {
    parse_with(text, None)
}

/// `parse`, with lane headings attributed when a registry is given. A heading
/// whose part before the first `/` names a lane (its `name` first, else its
/// `label`) is that lane's list; everything else is shared, including a prefix
/// that names no lane and the ambiguous case where several labels collide.
/// `Task.list` is the heading as written (a trailing HTML comment is not part
/// of it), so `## 抢修/Backlog` and a shared `## Backlog` stay distinct groups.
pub fn parse_with(text: &str, registry: Option<&Registry>) -> Vec<Task> {
    let lines: Vec<&str> = text.lines().collect();
    let mut list = String::new();
    let mut lane: Option<String> = None;
    let mut tasks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(heading) = line.strip_prefix("## ") {
            match registry {
                // A project without a registry keeps the old parse exactly:
                // the whole heading, comments included, is the list name.
                None => {
                    list = heading.trim().to_string();
                    lane = None;
                }
                Some(registry) => {
                    let (resolved, list_name) = heading_owner(heading, Some(registry));
                    // Keep the heading as written for display (`## 抢修/Backlog`
                    // is a different list from a shared `## Backlog`),
                    // while `lanes` write path uses the bare list name.
                    list = if resolved.is_some() { strip_trailing_comment(heading) } else { list_name };
                    lane = resolved;
                }
            }
            i += 1;
            continue;
        }
        if !is_task_line(line) {
            i += 1;
            continue;
        }
        let (title, owner, thread) = split_line(line.trim_start()[5..].trim());
        let (description, next) = body(&lines, i);
        tasks.push(Task { list: list.clone(), title, owner, thread, description: description.join("\n"), lane: lane.clone() });
        i = next;
    }
    tasks
}

/// The lane and list a `## ` heading names. The prefix before the first `/`
/// is matched against lane names first and labels second; a heading with no
/// `/`, an unknown prefix or a colliding label is shared. A trailing
/// `<!-- … -->` comment is not part of the list name.
fn heading_owner(heading: &str, registry: Option<&Registry>) -> (Option<String>, String) {
    let cleaned = strip_trailing_comment(heading);
    if let Some(registry) = registry
        && let Some((prefix, rest)) = cleaned.split_once('/')
        && let Some(lane) = unique_lane(registry, prefix.trim())
    {
        return (Some(lane.id.clone()), rest.trim().to_string());
    }
    (None, cleaned)
}

/// A heading prefix naming a lane: an exact `name` wins over a `label` (names
/// are unique); a label shared by several lanes resolves to none, so the
/// section stays shared rather than disappearing from every lane.
fn unique_lane<'a>(registry: &'a Registry, prefix: &str) -> Option<&'a Lane> {
    let names: Vec<&Lane> = registry.lanes.iter().filter(|lane| lane.name == prefix).collect();
    if names.len() == 1 {
        return Some(names[0]);
    }
    if !names.is_empty() {
        return None;
    }
    let labels: Vec<&Lane> = registry.lanes.iter().filter(|lane| lane.label == prefix).collect();
    (labels.len() == 1).then(|| labels[0])
}

fn strip_trailing_comment(heading: &str) -> String {
    let trimmed = heading.trim_end();
    if trimmed.ends_with("-->")
        && let Some(start) = trimmed.rfind("<!--")
    {
        return trimmed[..start].trim_end().to_string();
    }
    trimmed.to_string()
}

fn is_thread_id(text: &str) -> bool {
    text.strip_prefix("t-").is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

/// `Title (owner) · t-0007` into its parts. An old `(agent → t-0007)` is
/// this machine's default profile with thread t-0007.
fn split_line(rest: &str) -> (String, Owner, Option<String>) {
    let (rest, mut thread) = match rest.rsplit_once('·') {
        Some((head, id)) if is_thread_id(id.trim()) => (head.trim_end(), Some(id.trim().to_string())),
        _ => (rest, None),
    };
    let Some(open) = rest.rfind('(').filter(|_| rest.ends_with(')')) else {
        return (rest.to_string(), Owner::Unassigned, thread);
    };
    let title = rest[..open].trim().to_string();
    let inner = rest[open + 1..rest.len() - 1].trim();
    let owner = match inner.split_once('→') {
        Some((who, id)) if is_thread_id(id.trim()) => {
            thread = thread.or_else(|| Some(id.trim().to_string()));
            match who.trim() {
                "agent" => Owner::Agent { profile: None },
                who => Owner::parse(who),
            }
        }
        _ => Owner::parse(inner),
    };
    (title, owner, thread)
}

pub fn read(project_dir: &Path) -> String {
    std::fs::read_to_string(project_dir.join("TASKS.md")).unwrap_or_default()
}

fn compact_note(task_line: &str, description: &[String]) -> Option<String> {
    let filled: Vec<&String> = description.iter().filter(|l| !l.trim().is_empty()).collect();
    let first = filled.first()?;
    let mut preview: String = first.trim().chars().take(60).collect();
    if first.trim().chars().count() > 60 {
        preview.push('…');
    }
    let more = if filled.len() > 1 { format!(" (+{} more lines in TASKS.md)", filled.len() - 1) } else { String::new() };
    Some(format!("{}  notes: {preview}{more}", " ".repeat(indent(task_line))))
}

/// TASKS.md for `hp context`: skips `[x]` completed tasks (collapsing all-done
/// `## ` sections to a single `## <Heading> (all done, N)` line, and appending
/// `_N done hidden_` to mixed sections) and folds each remaining task's
/// description into one line.
pub fn compact(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;

    // Preamble before the first `## ` heading.
    let first_heading = lines.iter().position(|l| l.starts_with("## ")).unwrap_or(lines.len());
    if first_heading > 0 {
        let preamble = &lines[..first_heading];
        let mut pre_out = Vec::new();
        let mut done_tasks = 0usize;
        let mut j = 0;
        while j < preamble.len() {
            if is_done_task_line(preamble[j]) {
                done_tasks += 1;
                j = body(preamble, j).1;
                continue;
            }
            pre_out.push(preamble[j].to_string());
            if is_task_line(preamble[j]) {
                let (description, next) = body(preamble, j);
                if let Some(note) = compact_note(preamble[j], &description) {
                    pre_out.push(note);
                }
                j = next;
            } else {
                j += 1;
            }
        }
        if done_tasks > 0 {
            let had_trailing_blank = pre_out.last().is_some_and(|l| l.trim().is_empty());
            while pre_out.last().is_some_and(|l| l.trim().is_empty()) {
                pre_out.pop();
            }
            pre_out.push(format!("_{done_tasks} done hidden_"));
            if had_trailing_blank && first_heading < lines.len() {
                pre_out.push(String::new());
            }
        }
        out.extend(pre_out);
        i = first_heading;
    }

    // Each `## ` section.
    while i < lines.len() {
        let heading_line = lines[i];
        let mut end = i + 1;
        while end < lines.len() && !lines[end].starts_with("## ") {
            end += 1;
        }
        let chunk = &lines[i + 1..end];
        let mut body_out = Vec::new();
        let mut open_tasks = 0usize;
        let mut done_tasks = 0usize;
        let mut j = 0;
        while j < chunk.len() {
            if is_done_task_line(chunk[j]) {
                done_tasks += 1;
                j = body(chunk, j).1;
                continue;
            }
            body_out.push(chunk[j].to_string());
            if is_task_line(chunk[j]) {
                open_tasks += 1;
                let (description, next) = body(chunk, j);
                if let Some(note) = compact_note(chunk[j], &description) {
                    body_out.push(note);
                }
                j = next;
            } else {
                j += 1;
            }
        }
        let has_non_blank_body = body_out.iter().any(|l| !l.trim().is_empty());
        if done_tasks > 0 && open_tasks == 0 && !has_non_blank_body {
            let had_trailing_blank = body_out.last().is_some_and(|l| l.trim().is_empty());
            let heading = heading_line.strip_prefix("## ").unwrap_or(heading_line).trim();
            out.push(format!("## {heading} (all done, {done_tasks})"));
            if had_trailing_blank && end < lines.len() {
                out.push(String::new());
            }
        } else if done_tasks > 0 {
            let had_trailing_blank = body_out.last().is_some_and(|l| l.trim().is_empty());
            while body_out.last().is_some_and(|l| l.trim().is_empty()) {
                body_out.pop();
            }
            out.push(heading_line.to_string());
            out.extend(body_out);
            out.push(format!("_{done_tasks} done hidden_"));
            if had_trailing_blank && end < lines.len() {
                out.push(String::new());
            }
        } else {
            out.push(heading_line.to_string());
            out.extend(body_out);
        }
        i = end;
    }
    out.join("\n")
}

/// Full TASKS.md view for `hp context --full`: keeps `[x]` completed tasks and
/// all sections, folding each task's description into one line.
pub fn compact_all(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        out.push(lines[i].to_string());
        if !is_task_line(lines[i]) {
            i += 1;
            continue;
        }
        let (description, next) = body(&lines, i);
        if let Some(note) = compact_note(lines[i], &description) {
            out.push(note);
        }
        i = next;
    }
    out.join("\n")
}

/// Default byte budget for `## Tasks` in `hp context` (without `--full`).
pub const CONTEXT_TASKS_BUDGET_BYTES: usize = 16 * 1024;
const BUDGET_MAX_OPEN_PER_SECTION: usize = 20;
const BUDGET_MAX_PROSE_PER_SECTION: usize = 4;

/// `compact` bounded to `max_bytes` for `hp context` (without `--full`).
/// Small files under `max_bytes` are returned unchanged. Larger files cap open
/// tasks and non-task prose lines per `## ` section, and enforce the hard byte
/// budget if still over, appending `_N more in TASKS.md (use hp context <slug> --full)_`.
pub fn compact_budgeted(text: &str, slug: &str, max_bytes: usize) -> String {
    let rendered = compact(text);
    if rendered.len() <= max_bytes {
        return rendered;
    }
    apply_tasks_budget(&rendered, slug, max_bytes)
}

/// `compact_for` bounded to `max_bytes` for `hp context` (without `--full`).
pub fn compact_for_budgeted(text: &str, registry: &Registry, lane: &str, slug: &str, max_bytes: usize) -> String {
    let rendered = compact_for(text, registry, lane);
    if rendered.len() <= max_bytes {
        return rendered;
    }
    apply_tasks_budget(&rendered, slug, max_bytes)
}

fn apply_tasks_budget(rendered: &str, slug: &str, max_bytes: usize) -> String {
    let lines: Vec<&str> = rendered.lines().collect();
    let mut stage1: Vec<String> = Vec::new();
    let mut i = 0;

    // Split into preamble (before first `## `) and each `## ` section.
    while i < lines.len() {
        let start = i;
        if lines[i].starts_with("## ") {
            stage1.push(lines[i].to_string());
            i += 1;
        }
        let mut end = i;
        while end < lines.len() && !lines[end].starts_with("## ") {
            end += 1;
        }
        let chunk = &lines[i..end];
        let mut open_kept = 0usize;
        let mut prose_kept = 0usize;
        let mut omitted = 0usize;
        let mut j = 0;
        let mut section_out: Vec<String> = Vec::new();
        while j < chunk.len() {
            let line = chunk[j];
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if !section_out.is_empty() && section_out.last().is_some_and(|l| !l.trim().is_empty()) {
                    section_out.push(String::new());
                }
                j += 1;
                continue;
            }
            if is_task_line(line) {
                let has_note = chunk
                    .get(j + 1)
                    .is_some_and(|next| next.starts_with("  ") && !is_task_line(next) && !next.trim().is_empty());
                if open_kept < BUDGET_MAX_OPEN_PER_SECTION {
                    open_kept += 1;
                    section_out.push(line.to_string());
                    if has_note {
                        section_out.push(chunk[j + 1].to_string());
                    }
                } else {
                    omitted += 1;
                }
                j += if has_note { 2 } else { 1 };
                continue;
            }
            if trimmed.starts_with('_') && trimmed.ends_with(" done hidden_") {
                section_out.push(line.to_string());
                j += 1;
                continue;
            }
            // Non-task prose line.
            if prose_kept < BUDGET_MAX_PROSE_PER_SECTION {
                prose_kept += 1;
                section_out.push(line.to_string());
            } else {
                omitted += 1;
            }
            j += 1;
        }
        while section_out.last().is_some_and(|l| l.trim().is_empty()) {
            section_out.pop();
        }
        if omitted > 0 {
            section_out.push(format!("_{omitted} more in TASKS.md (use hp context {slug} --full)_"));
        }
        stage1.extend(section_out);
        if end < lines.len() && (start < end) {
            stage1.push(String::new());
        }
        i = end;
    }

    let joined = stage1.join("\n");
    if joined.len() <= max_bytes {
        return joined;
    }

    // Stage 2: enforce hard byte cap on line boundaries.
    let total_lines = stage1.len();
    let reserve = format!("\n_{total_lines} more in TASKS.md (use hp context {slug} --full)_").len();
    let limit = max_bytes.saturating_sub(reserve);
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for line in &stage1 {
        let extra = if kept.is_empty() { line.len() } else { line.len() + 1 };
        if used + extra > limit {
            break;
        }
        kept.push(line.as_str());
        used += extra;
    }
    let remaining = total_lines.saturating_sub(kept.len()).max(1);
    let footer = format!("_{remaining} more in TASKS.md (use hp context {slug} --full)_");
    if kept.is_empty() {
        footer
    } else {
        format!("{}\n{footer}", kept.join("\n").trim_end())
    }
}

/// `compact` for one lane's `hp context`: shared sections plus only that
/// lane's own sections. Another lane's sections and every closed lane's
/// sections are left out; the file itself is never changed, so a closed
/// lane's tasks are still there when it is reopened. The predicate is a pure
/// line filter over the same text `compact` folds, so a project without a
/// registry keeps `compact` byte for byte.
pub fn compact_for(text: &str, registry: &Registry, lane: &str) -> String {
    compact(&filter_sections(text, registry, lane))
}

/// `compact_all` for one lane's `hp context --full`.
pub fn compact_all_for(text: &str, registry: &Registry, lane: &str) -> String {
    compact_all(&filter_sections(text, registry, lane))
}

fn filter_sections(text: &str, registry: &Registry, lane: &str) -> String {
    let mut out = Vec::new();
    let mut hidden = false;
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            let (owner, _) = heading_owner(heading, Some(registry));
            hidden = owner.is_some_and(|id| id != lane || registry.get(&id).is_some_and(|record| !record.is_open()));
        }
        if !hidden {
            out.push(line);
        }
    }
    out.join("\n")
}

/// The task text for a thread delegated from the TASKS.md task `title`: the
/// coordinator's text, then the task's description when it has one.
pub fn delegated(tasks_md: &str, title: &str, task: &str) -> Result<String> {
    Ok(delegated_from(&find(tasks_md, title)?, task))
}

/// [`delegated`] for a task `find_in` already selected: `--from-task` must
/// append the notes of the same task it validated, not the first same-titled
/// task in another lane.
pub fn delegated_from(found: &Task, task: &str) -> String {
    if found.description.trim().is_empty() {
        return task.to_string();
    }
    format!("{}\n\n## Notes from the task list\n\n{}\n", task.trim_end(), found.description.trim())
}

/// The TASKS.md task titled `title`, ignoring case.
pub fn find(tasks_md: &str, title: &str) -> Result<Task> {
    let wanted = title.trim().to_lowercase();
    match parse(tasks_md).into_iter().find(|t| t.title.to_lowercase() == wanted) {
        Some(task) => Ok(task),
        None => bail!("TASKS.md has no task titled \"{title}\"; --from-task takes the title exactly as it is written there"),
    }
}

/// `find` with lane attribution: the same title search, but if several lanes
/// happen to use one title the caller's own lane (or a shared task) is chosen
/// when that is the only candidate. A real ambiguity is an error rather than
/// the first task in file order, because `--from-task` must not silently take
/// another lane's task.
pub fn find_in(tasks_md: &str, title: &str, registry: Option<&Registry>, lane: Option<&str>) -> Result<Task> {
    let wanted = title.trim().to_lowercase();
    let all: Vec<Task> = parse_with(tasks_md, registry).into_iter().filter(|task| task.title.to_lowercase() == wanted).collect();
    let mut chosen = all.clone();
    if chosen.len() > 1
        && let Some(lane) = lane
    {
        let own: Vec<Task> = chosen.iter().filter(|task| task.lane.as_deref().is_none_or(|id| id == lane)).cloned().collect();
        if own.len() == 1 {
            chosen = own;
        }
    }
    match chosen.len() {
        1 => Ok(chosen.remove(0)),
        0 => {
            let known: Vec<String> = parse_with(tasks_md, registry).iter().take(12).map(|task| format!("\"{}\" ({})", task.title, task.list)).collect();
            if known.is_empty() {
                bail!("TASKS.md has no task titled \"{title}\"; --from-task takes the title exactly as it is written there")
            }
            bail!("TASKS.md has no task titled \"{title}\"; known titles: {}", known.join(", "))
        }
        _ => {
            let mut where_: Vec<String> = chosen.iter().map(|task| format!("{} ({})", task.title, task.list)).collect();
            where_.sort();
            bail!("TASKS.md has {} tasks titled \"{title}\": {}; titles used by `hp task` and --from-task must be unique", chosen.len(), where_.join(", "))
        }
    }
}

/// The `--profile` a delegated task starts with: its owner's, unless the
/// command line gives its own. A flag that contradicts the owner is refused,
/// so the task line and the thread never disagree.
pub fn launch_for(task: &Task, profile: Option<String>) -> Result<Option<String>> {
    let title = &task.title;
    match &task.owner {
        Owner::Unassigned => Ok(profile),
        Owner::Me => bail!("\"{title}\" is the user's own task (me); change its owner in TASKS.md before delegating it"),
        Owner::Person(text) => bail!("\"{title}\" belongs to {text}, a person; people's tasks are never delegated. Change its owner in TASKS.md first if the user asks"),
        Owner::Machine(text) => bail!("\"{title}\" is assigned to `{text}`, a machine; threads only start on this machine now. Change its owner to a profile here (or `me`) in TASKS.md first"),
        Owner::Agent { profile: owned_profile } => {
            if let (Some(flag), Some(owned)) = (&profile, owned_profile)
                && flag != owned
            {
                bail!("\"{title}\" is assigned to profile `{owned}`, not `{flag}`; change its owner in TASKS.md first, or leave out --profile");
            }
            Ok(profile.or_else(|| owned_profile.clone()))
        }
    }
}

/// What `hp task add` puts on the task line and under it.
#[derive(Debug, Clone, Default)]
pub struct AddOptions<'a> {
    /// `--owner`, parsed with [`Owner::parse`] — never a second syntax.
    pub owner: Option<&'a str>,
    /// `--lane`: the lane whose list is written. Without it the list is shared.
    pub lane: Option<&'a str>,
    /// `--notes`: indented under the task line, one line per line.
    pub notes: Option<&'a str>,
}

/// `hp task add`: append one task to a list, creating the list (and, for an
/// empty or missing file, the `# Tasks` skeleton) when it does not exist yet.
/// The whole read-modify-write runs under `Project::lock()`, and the file is
/// rendered line by line from the bytes that were read under that lock: no
/// section, blank line, comment, indent or line ending outside the added block
/// changes.
pub fn add(project: &Project, list: &str, title: &str, options: &AddOptions<'_>) -> Result<String> {
    let title = clean_title(title)?;
    let list = clean_list(list)?;
    let registry = Registry::load(project);
    let target = add_target(registry.as_ref(), list, options.lane)?;
    let owner = options
        .owner
        .map(Owner::parse)
        .filter(|owner| *owner != Owner::Unassigned);
    with_tasks(project, |document| {
        let tasks = located_tasks(&document.lines, registry.as_ref());
        if let Some(found) = tasks
            .iter()
            .find(|task| task.title.to_lowercase() == title.to_lowercase())
        {
            bail!(
                "TASKS.md already has a task titled \"{}\" in list \"{}\"; titles must be unique for `hp task` commands",
                title,
                found.display_list(registry.as_ref())
            );
        }
        let block = task_block(&title, owner.as_ref(), options.notes, &document.newline())?;
        if let Some(section) = document
            .sections(registry.as_ref())
            .into_iter()
            .find(|section| {
                section.lane.as_deref() == target.lane.as_deref() && section.list == target.list
            })
        {
            let display = section.display(registry.as_ref());
            document.insert_at_section_end(&section, block);
            Ok(format!("added \"{title}\" to \"{display}\""))
        } else {
            if document.blank() {
                document.start_skeleton(&target.heading);
            } else {
                document.append_section(&target.heading);
            }
            let section = document
                .sections(registry.as_ref())
                .pop()
                .expect("just appended");
            let display = section.display(registry.as_ref());
            document.insert_at_section_end(&section, block);
            Ok(format!("added \"{title}\" to new list \"{display}\""))
        }
    })
}

/// `hp task move`: move the uniquely titled task line and its indented notes,
/// as a block, to another list. A title with several matches is refused with
/// every match named — guessing which one the caller meant is data loss.
pub fn move_task(project: &Project, title: &str, list: &str, lane: Option<&str>) -> Result<String> {
    let title = clean_title(title)?;
    let list = clean_list(list)?;
    let registry = Registry::load(project);
    with_tasks(project, |document| {
        let tasks = located_tasks(&document.lines, registry.as_ref());
        let task = unique_task(&tasks, &title, registry.as_ref())?;
        guard_task_lane(
            registry.as_ref(),
            task.lane.as_deref(),
            lane,
            &title,
            "move",
        )?;
        let sections = document.sections(registry.as_ref());
        let target = move_target(registry.as_ref(), list, &sections, lane)?;
        guard_target_lane(
            registry.as_ref(),
            target.lane.as_deref(),
            lane,
            &target.heading,
        )?;
        if task.lane == target.lane && task.list == target.list {
            return Ok(format!(
                "\"{}\" is already in list \"{}\"; nothing was moved",
                task.title,
                task.display_list(registry.as_ref())
            ));
        }
        let from = task.display_list(registry.as_ref());
        let block: Vec<RawLine> = document.lines.drain(task.start..task.end).collect();
        if let Some(section) = document
            .sections(registry.as_ref())
            .into_iter()
            .find(|section| {
                section.lane.as_deref() == target.lane.as_deref() && section.list == target.list
            })
        {
            document.insert_at_section_end(&section, block);
        } else {
            if document.blank() {
                document.start_skeleton(&target.heading);
            } else {
                document.append_section(&target.heading);
            }
            let section = document
                .sections(registry.as_ref())
                .pop()
                .expect("just appended");
            document.insert_at_section_end(&section, block);
        }
        Ok(format!(
            "moved \"{}\" from \"{from}\" to \"{}\"",
            task.title, target.heading
        ))
    })
}

/// `hp task done`: tick the uniquely titled task's box, keeping the line and
/// every byte around it. Running it a second time is a readable no-op, not a
/// second edit.
pub fn done(project: &Project, title: &str, lane: Option<&str>) -> Result<String> {
    let title = clean_title(title)?;
    let registry = Registry::load(project);
    with_tasks(project, |document| {
        let tasks = located_tasks(&document.lines, registry.as_ref());
        let task = unique_task(&tasks, &title, registry.as_ref())?;
        guard_task_lane(
            registry.as_ref(),
            task.lane.as_deref(),
            lane,
            &title,
            "done",
        )?;
        let state = checkbox_state(&document.lines[task.start].text).ok_or_else(|| {
            anyhow::anyhow!(
                "TASKS.md line {} is not a `- [ ]` task line",
                task.start + 1
            )
        })?;
        if state == 'x' || state == 'X' {
            return Ok(format!(
                "\"{}\" in \"{}\" is already done; nothing was changed",
                task.title,
                task.display_list(registry.as_ref())
            ));
        }
        if state != ' ' {
            bail!(
                "TASKS.md line {} has an unknown checkbox `[{state}]`; fix the line by hand first",
                task.start + 1
            );
        }
        let indent = document.lines[task.start].text.len()
            - document.lines[task.start].text.trim_start().len();
        document.lines[task.start]
            .text
            .replace_range(indent + 3..indent + 4, "x");
        Ok(format!(
            "done \"{}\" in \"{}\"",
            task.title,
            task.display_list(registry.as_ref())
        ))
    })
}

/// Returns titles of any unchecked `- [ ]` tasks in `TASKS.md` linked to
/// `thread_id` (`· <thread_id>` or legacy `(owner → <thread_id>)`), read-only.
pub fn open_titles_by_thread(project: &Project, thread_id: &str) -> Vec<String> {
    let thread_id = thread_id.trim();
    if !is_thread_id(thread_id) {
        return Vec::new();
    }
    let path = project.dir().join("TASKS.md");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let document = Document::parse(&text);
    let mut open = Vec::new();
    for task in located_tasks(&document.lines, None) {
        let line = &document.lines[task.start].text;
        if checkbox_state(line) != Some(' ') {
            continue;
        }
        let Some((_, title, _, Some(tid))) = task_line_parts(line) else {
            continue;
        };
        if tid == thread_id {
            open.push(title);
        }
    }
    open
}

/// Auto-tick any unchecked `- [ ]` task in `TASKS.md` linked to `thread_id`
/// (`· <thread_id>` or legacy `(owner → <thread_id>)`), under the project lock
/// and preserving all surrounding bytes. Returns the titles that were ticked.
pub fn done_by_thread(project: &Project, thread_id: &str) -> Result<Vec<String>> {
    let thread_id = thread_id.trim();
    if !is_thread_id(thread_id) {
        return Ok(Vec::new());
    }
    if !project.dir().join("TASKS.md").is_file() {
        return Ok(Vec::new());
    }
    with_tasks(project, |document| {
        let tasks = located_tasks(&document.lines, None);
        let mut ticked = Vec::new();
        for task in tasks {
            let line = &document.lines[task.start].text;
            if checkbox_state(line) != Some(' ') {
                continue;
            }
            let Some((_, title, _, Some(tid))) = task_line_parts(line) else {
                continue;
            };
            if tid != thread_id {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            document.lines[task.start]
                .text
                .replace_range(indent + 3..indent + 4, "x");
            ticked.push(title);
        }
        Ok(ticked)
    })
}

/// `hp task delete`: remove the uniquely titled task's whole block — its line
/// and its indented notes — and no other byte. An empty section keeps its
/// heading; removing that would be a second edit the caller did not ask for.
pub fn delete(project: &Project, title: &str, lane: Option<&str>) -> Result<String> {
    let title = clean_title(title)?;
    let registry = Registry::load(project);
    with_tasks(project, |document| {
        let tasks = located_tasks(&document.lines, registry.as_ref());
        let task = unique_task(&tasks, &title, registry.as_ref())?;
        guard_task_lane(registry.as_ref(), task.lane.as_deref(), lane, &title, "delete")?;
        let display = task.display_list(registry.as_ref());
        let removed = task.end - task.start;
        document.lines.drain(task.start..task.end);
        Ok(format!("deleted \"{title}\" from \"{display}\" ({removed} line(s))"))
    })
}

/// What `hp task notes` should do to a task's indented note block.
pub enum NotesChange<'a> {
    Set(&'a str),
    /// Replace notes verbatim (from `--text-file`), without expanding literal `\n`.
    SetVerbatim(&'a str),
    Append(&'a str),
    Clear,
}

/// Normalizes and validates indented note lines for `TASKS.md`:
/// - expands literal `\n` when `expand_escapes` is true (inline CLI args),
/// - trims leading and trailing blank lines so stray blank lines cannot escape
///   the task's indented body,
/// - rejects `- [ ]` / `- [x]` checkbox lines that would inject a new task.
fn normalize_note_lines(raw: &str, expand_escapes: bool, note_indent: &str, newline: &str) -> Result<Vec<RawLine>> {
    let text = if expand_escapes {
        raw.replace("\\n", "\n")
    } else {
        raw.to_string()
    };
    let mut raw_lines: Vec<&str> = text.lines().collect();
    while raw_lines.first().is_some_and(|l| l.trim().is_empty()) {
        raw_lines.remove(0);
    }
    while raw_lines.last().is_some_and(|l| l.trim().is_empty()) {
        raw_lines.pop();
    }
    let mut out = Vec::with_capacity(raw_lines.len());
    for line in raw_lines {
        if is_task_line(line) {
            bail!("note lines may not contain `- [ ]` / `- [x]` checkboxes (that would start a separate task)");
        }
        out.push(RawLine {
            text: if line.trim().is_empty() {
                String::new()
            } else {
                format!("{note_indent}{line}")
            },
            ending: newline.to_string(),
        });
    }
    Ok(out)
}

/// `hp task notes`: set, append to, or clear the indented notes under a
/// uniquely titled task without touching any other byte of `TASKS.md`.
pub fn notes(project: &Project, title: &str, change: NotesChange<'_>, lane: Option<&str>) -> Result<String> {
    let title = clean_title(title)?;
    let registry = Registry::load(project);
    with_tasks(project, |document| {
        let tasks = located_tasks(&document.lines, registry.as_ref());
        let task = unique_task(&tasks, &title, registry.as_ref())?;
        guard_task_lane(registry.as_ref(), task.lane.as_deref(), lane, &title, "notes")?;
        let display = task.display_list(registry.as_ref());
        let newline = document.newline();
        let note_indent = " ".repeat(indent(&document.lines[task.start].text) + 2);

        match change {
            NotesChange::Clear => {
                if task.start + 1 == task.end {
                    return Ok(format!("\"{}\" in \"{display}\" already has no notes; nothing was changed", task.title));
                }
                document.lines.drain(task.start + 1..task.end);
                Ok(format!("cleared notes on \"{}\" in \"{display}\"", task.title))
            }
            NotesChange::Set(text) => {
                let new_lines = normalize_note_lines(text, true, &note_indent, &newline)?;
                if new_lines.is_empty() {
                    bail!("--set text is empty; pass --clear to remove notes");
                }
                if document.lines[task.start].ending.is_empty() {
                    document.lines[task.start].ending = newline;
                }
                document.lines.splice(task.start + 1..task.end, new_lines);
                Ok(format!("updated notes on \"{}\" in \"{display}\"", task.title))
            }
            NotesChange::SetVerbatim(text) => {
                let new_lines = normalize_note_lines(text, false, &note_indent, &newline)?;
                if new_lines.is_empty() {
                    bail!("--text-file text is empty; pass --clear to remove notes");
                }
                if document.lines[task.start].ending.is_empty() {
                    document.lines[task.start].ending = newline;
                }
                document.lines.splice(task.start + 1..task.end, new_lines);
                Ok(format!("updated notes on \"{}\" in \"{display}\"", task.title))
            }
            NotesChange::Append(text) => {
                let new_lines = normalize_note_lines(text, true, &note_indent, &newline)?;
                if new_lines.is_empty() {
                    bail!("--append text is empty");
                }
                if document.lines[task.end - 1].ending.is_empty() {
                    document.lines[task.end - 1].ending = newline;
                }
                document.lines.splice(task.end..task.end, new_lines);
                Ok(format!("appended notes to \"{}\" in \"{display}\"", task.title))
            }
        }
    })
}

/// Rewrites `## <old-label>/<list>` (and `## <old-name>/<list>` when the CLI
/// name also changed) in `TASKS.md` after a lane rename so the lane's task
/// lists stay bound to the lane instead of silently degrading into shared
/// lists. Only headings whose resolved [`heading_owner`] under `before_registry`
/// is `lane_id` are rewritten, preventing cross-lane hijacking when labels/names
/// collide. Caller holds `project.lock()`. Returns the number of rewritten
/// headings.
pub fn rename_lane_headings_locked(
    project: &Project,
    before_registry: &Registry,
    lane_id: &str,
    new_label: &str,
    new_name: &str,
) -> Result<usize> {
    let Some(old_lane) = before_registry.lanes.iter().find(|l| l.id == lane_id) else {
        return Ok(0);
    };
    let old_label = old_lane.label.as_str();
    let old_name = old_lane.name.as_str();
    let path = project.dir().join("TASKS.md");
    if !path.is_file() {
        return Ok(0);
    }
    let original = read_file(&path)?;
    let mut document = Document::parse(&original);
    let mut rewritten = 0usize;
    for line in &mut document.lines {
        let Some(heading) = line.text.strip_prefix("## ") else {
            continue;
        };
        let (owner, _) = heading_owner(heading, Some(before_registry));
        if owner.as_deref() != Some(lane_id) {
            continue;
        }
        let cleaned = strip_trailing_comment(heading);
        let Some((prefix, _rest)) = cleaned.split_once('/') else {
            continue;
        };
        let prefix_trimmed = prefix.trim();
        let replacement = if !old_name.is_empty() && old_name != new_name && prefix_trimmed == old_name {
            Some(new_name)
        } else if !old_label.is_empty() && old_label != new_label && prefix_trimmed == old_label {
            Some(new_label)
        } else {
            None
        };
        if let Some(new_prefix) = replacement {
            let slash_pos = heading.find('/').expect("cleaned had slash");
            let rest_with_comment = &heading[slash_pos..];
            line.text = format!("## {new_prefix}{rest_with_comment}");
            rewritten += 1;
        }
    }
    if rewritten == 0 {
        return Ok(0);
    }
    let mut updated = document.render();
    preserve_last_newline(&original, &mut updated);
    if updated != original {
        crate::project::write_atomic(&path, updated.as_bytes())?;
    }
    Ok(rewritten)
}

/// One place `hp task tidy` changes: blank lines beside a heading, or — with
/// `--prune-empty` — a `## ` heading with nothing but blank lines under it.
/// `hp doctor` prints these same findings from the same function (with
/// pruning off), so the two can never disagree about what is untidy.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// 1-based first line the change touches.
    pub line: usize,
    /// 1-based last line it touches (`line` when it is one line).
    pub last: usize,
    /// Blank lines taken out; `Some(0)` when a whole empty section goes and
    /// `None` when a blank line the file lacks is put back.
    removed: Option<usize>,
    /// The place without a count or a verb: `blank line(s) under "## Backlog"`.
    what: String,
}

impl Finding {
    /// `3 blank line(s) under "## Backlog"`: what `hp doctor` says, and what
    /// `--dry-run` prints after the line numbers.
    pub fn summary(&self) -> String {
        match self.removed {
            Some(count) if count > 0 => format!("{count} {}", self.what),
            _ => self.what.clone(),
        }
    }

    /// The same place in `tidy`'s own words: `removed 3 blank line(s) under "## Backlog"`.
    fn removal(&self) -> String {
        match self.removed {
            Some(count) if count > 0 => format!("removed {count} {}", self.what),
            Some(_) => format!("removed {}", self.what),
            None => format!("added {}", self.what),
        }
    }
}

/// One line of the plan: where it came from in the file (`None` for a blank
/// line the plan inserts) and whether a task owns it.
#[derive(Debug, Clone)]
struct Kept {
    line: Option<usize>,
    text: String,
    ending: String,
    blank: bool,
    protected: bool,
}

/// What `hp task tidy` would change in `text`, in file order: the one read that
/// `hp doctor` and `--dry-run` share. `prune_empty` is the caller's
/// `--prune-empty`: `doctor` passes `false`, so a fresh project's own
/// `# Tasks` / `## Backlog` skeleton is never called untidy.
pub fn untidiness(text: &str, prune_empty: bool) -> Vec<Finding> {
    plan(&Document::parse(text).lines, prune_empty).1
}

/// `hp task tidy`: the one writer allowed to touch the blank lines a task list
/// accumulates — the ones `add`, `move` and `delete` leave behind.
///
/// What it may change is narrow: blank lines straight under a heading, the
/// previous section's tail, the blank line after `# Tasks` and the file's end.
/// A task line, its notes (blank lines inside them included), a heading's text,
/// an HTML comment and the newline style are never touched, and a second run
/// changes nothing. A heading is never removed by default — `## Backlog` with
/// no tasks under it is the skeleton `hp task add` writes — and only
/// `--prune-empty` removes one whose whole body is blank lines.
/// `--dry-run` prints every place with its line numbers and writes nothing.
pub fn tidy(project: &Project, dry_run: bool, prune_empty: bool) -> Result<String> {
    let _lock = project.lock()?;
    let path = project.dir().join("TASKS.md");
    let original = read_file(&path)?;
    let (lines, findings) = plan(&Document::parse(&original).lines, prune_empty);
    let mut updated = Document { lines }.render();
    preserve_last_newline(&original, &mut updated);
    if findings.is_empty() || updated == original {
        return Ok("TASKS.md is already tidy; nothing was changed".to_string());
    }
    if dry_run {
        let mut out: Vec<String> = findings
            .iter()
            .map(|finding| {
                let at = if finding.line == finding.last { format!("line {}", finding.line) } else { format!("line {}-{}", finding.line, finding.last) };
                format!("{at}: {}", finding.summary())
            })
            .collect();
        out.push(format!("tidied \"{}\": --dry-run, {} place(s); TASKS.md is unchanged", project.slug, findings.len()));
        return Ok(out.join("\n"));
    }
    crate::project::write_atomic(&path, updated.as_bytes())?;
    if findings.len() == 1 {
        return Ok(format!("tidied \"{}\": {}; nothing else changed", project.slug, findings[0].removal()));
    }
    let mut out: Vec<String> = findings.iter().map(Finding::removal).collect();
    out.push(format!("tidied \"{}\": {}; nothing else changed", project.slug, tidy_totals(&findings)));
    Ok(out.join("\n"))
}

/// The one-line total under the per-place lines: the same numbers, summed.
fn tidy_totals(findings: &[Finding]) -> String {
    let blanks: usize = findings.iter().filter_map(|finding| finding.removed).sum();
    let sections = findings.iter().filter(|finding| finding.removed == Some(0)).count();
    let added = findings.iter().filter(|finding| finding.removed.is_none()).count();
    let mut parts: Vec<String> = Vec::new();
    if blanks > 0 {
        parts.push(format!("removed {blanks} blank line(s)"));
    }
    if sections > 0 {
        parts.push(format!("removed {sections} empty section(s)"));
    }
    if added > 0 {
        parts.push(format!("added {added} blank line(s)"));
    }
    parts.join(", ")
}

/// The lined plan: the file as it would be, and the places that change. Both
/// come from one pass, so a message can never name a line the write did not
/// touch.
fn plan(lines: &[RawLine], prune_empty: bool) -> (Vec<RawLine>, Vec<Finding>) {
    let newline = newline_of(lines);
    // A task's block — its line and the indented notes, blank lines between
    // them included — is protected whole. `block_end` already knows where it
    // ends, so a blank line after the last note is not part of it.
    let mut protected = vec![false; lines.len()];
    let mut at = 0;
    while at < lines.len() {
        if is_task_line(&lines[at].text) {
            let end = block_end(lines, at);
            protected[at..end].iter_mut().for_each(|flag| *flag = true);
            at = end;
        } else {
            at += 1;
        }
    }
    // `## ` sections that hold nothing but blank lines, only when the caller
    // asked for them: `# Tasks` / `## Backlog` is the skeleton `hp task add`
    // writes, so removing it by default would fight the command that puts it
    // back.
    let mut sections: Vec<(usize, usize, String)> = Vec::new();
    let mut at = 0;
    while prune_empty && at < lines.len() {
        if lines[at].text.starts_with("## ") {
            let mut end = at + 1;
            while end < lines.len() && !lines[end].text.starts_with("## ") {
                end += 1;
            }
            if lines[at + 1..end].iter().all(|line| line.text.trim().is_empty()) {
                sections.push((at, end, lines[at].text.clone()));
            }
            at = end;
        } else {
            at += 1;
        }
    }
    // What is left in file order once those sections are gone.
    let mut kept: Vec<Kept> = Vec::new();
    let mut findings: Vec<Finding> = Vec::new();
    let mut section = 0;
    let mut at = 0;
    while at < lines.len() {
        if section < sections.len() && sections[section].0 == at {
            let (start, end, heading) = sections[section].clone();
            let mut first = start + 1;
            // A section at the end of the file takes the blank lines that
            // separated it from its neighbour with it, or the file would end
            // in blank lines that no command put there. The heading's own
            // finding covers them, so `tidy` never reports a second, made-up
            // "blank line(s) at the end of the file".
            let at_end = lines[end..].iter().all(|line| line.text.trim().is_empty());
            if at_end {
                let mut back = kept.len();
                while back > 0 && kept[back - 1].blank {
                    back -= 1;
                }
                if back < kept.len() {
                    first = kept[back].line.map_or(first, |index| index + 1);
                    kept.truncate(back);
                }
            } else if kept.iter().any(|line| !line.blank) {
                // One blank line between the two neighbours: two paragraphs
                // must not glue together where a heading sat.
                kept.push(Kept { line: None, text: String::new(), ending: newline.clone(), blank: true, protected: false });
            }
            findings.push(Finding { line: first, last: end, removed: Some(0), what: format!("empty section \"{heading}\"") });
            section += 1;
            at = end;
            continue;
        }
        kept.push(Kept {
            line: Some(at),
            text: lines[at].text.clone(),
            ending: lines[at].ending.clone(),
            blank: lines[at].text.trim().is_empty(),
            protected: protected[at],
        });
        at += 1;
    }
    // Runs of blank lines: structural ones are trimmed, the rest are left.
    let mut out: Vec<Kept> = Vec::new();
    let mut at = 0;
    while at < kept.len() {
        if !kept[at].blank {
            out.push(kept[at].clone());
            at += 1;
            continue;
        }
        let mut end = at;
        while end < kept.len() && kept[end].blank {
            end += 1;
        }
        let run = &kept[at..end];
        let keep = if run.iter().any(|line| line.protected) {
            run.len()
        } else {
            blank_target(&kept, at, end).map_or(run.len(), |target| target.min(run.len()))
        };
        out.extend(run.iter().take(keep).cloned());
        if keep < run.len() {
            let gone: Vec<usize> = run[keep..].iter().filter_map(|line| line.line).collect();
            if let (Some(first), Some(last)) = (gone.iter().min(), gone.iter().max()) {
                findings.push(Finding { line: first + 1, last: last + 1, removed: Some(gone.len()), what: blank_place(&kept, at, end) });
            }
        }
        at = end;
    }
    // `# Tasks` and the section under it keep exactly one blank line between
    // them, so a file with none gets that one line back.
    let mut fixed: Vec<Kept> = Vec::with_capacity(out.len() + 1);
    for line in out {
        let glued = line.text.starts_with("## ")
            && fixed.last().is_some_and(|prev| prev.text.starts_with("# ") && !prev.text.starts_with("## "));
        if glued && let Some(header) = fixed.last() {
            let number = header.line.map_or(1, |index| index + 1);
            findings.push(Finding { line: number, last: number, removed: None, what: format!("the blank line after \"{}\"", header.text) });
            fixed.push(Kept { line: None, text: String::new(), ending: newline.clone(), blank: true, protected: false });
        }
        fixed.push(line);
    }
    findings.sort_by_key(|finding| (finding.line, finding.last));
    (fixed.into_iter().map(|line| RawLine { text: line.text, ending: line.ending }).collect(), findings)
}

/// How many blank lines a run keeps: `None` leaves it as the file has it.
fn blank_target(kept: &[Kept], start: usize, end: usize) -> Option<usize> {
    // Nothing follows: no blank line survives at the end of the file.
    if end == kept.len() {
        return Some(0);
    }
    // Nothing above it that this command owns.
    if start == 0 {
        return None;
    }
    let prev = &kept[start - 1].text;
    if prev.starts_with("## ") {
        return Some(0);
    }
    if prev.starts_with("# ") {
        return Some(1);
    }
    if kept[end].text.starts_with("## ") {
        return Some(1);
    }
    // Between two tasks or a task and loose text: not structural, left alone.
    None
}

/// Where a run of blank lines sits, in words: `blank line(s) under "## Backlog"`,
/// `blank line(s) before "## Later"`, `blank line(s) at the end of the file`.
fn blank_place(kept: &[Kept], start: usize, end: usize) -> String {
    if end == kept.len() {
        return "blank line(s) at the end of the file".to_string();
    }
    if start > 0 && kept[start - 1].text.starts_with('#') {
        return format!("blank line(s) under \"{}\"", kept[start - 1].text);
    }
    format!("blank line(s) before \"{}\"", kept[end].text)
}

/// What `hp task thread` writes onto the task line.
#[derive(Debug, Clone, Default)]
pub struct ThreadOptions<'a> {
    /// The thread id to record (`t-0012`); `None` with `clear` removes it.
    pub thread: Option<&'a str>,
    /// `--owner`: set or replace the owner in the same write. `None` keeps
    /// whatever owner the line already has.
    pub owner: Option<&'a str>,
    /// `--clear`: remove the thread id instead of setting one.
    pub clear: bool,
}

/// `hp task thread`: record the thread that runs a task, optionally setting
/// its owner in the same locked write, and touch only that task line. A
/// different existing id is refused rather than silently replaced — one task
/// must not point at two threads; `--clear` removes the old id first.
pub fn record_thread(project: &Project, title: &str, options: &ThreadOptions<'_>, lane: Option<&str>) -> Result<String> {
    let title = clean_title(title)?;
    let wanted = options.thread.map(str::trim).filter(|id| !id.is_empty());
    if options.clear && wanted.is_some() {
        bail!("pass a thread id or `--clear`, not both");
    }
    if wanted.is_none() && !options.clear {
        bail!("pass the thread id (`t-0012`) or `--clear` to remove it");
    }
    if let Some(id) = wanted && !is_thread_id(id) {
        bail!("thread ids look like `t-0012`; got `{id}`");
    }
    let new_owner = options.owner.map(Owner::parse).filter(|owner| *owner != Owner::Unassigned);
    let registry = Registry::load(project);
    with_tasks(project, |document| {
        let tasks = located_tasks(&document.lines, registry.as_ref());
        let task = unique_task(&tasks, &title, registry.as_ref())?;
        guard_task_lane(registry.as_ref(), task.lane.as_deref(), lane, &title, "thread")?;
        let line = document.lines[task.start].text.clone();
        let (prefix, task_title, old_owner, old_thread) = task_line_parts(&line).ok_or_else(|| {
            anyhow::anyhow!("TASKS.md line {} is not a `- [ ]` task line", task.start + 1)
        })?;
        let owner = match &new_owner {
            Some(owner) => Some(owner.to_string()).filter(|text| !text.is_empty()),
            None => old_owner.clone(),
        };
        let thread = if options.clear { None } else { wanted.map(str::to_string) };
        if let (Some(old), Some(new)) = (&old_thread, &thread)
            && old != new
            && !options.clear
        {
            bail!(
                "task \"{}\" already records thread {old}; clear it with `hp task thread {} \"{}\" --clear` first, then record {new}",
                task.title, project.slug, task.title
            );
        }
        if old_thread == thread && owner == old_owner {
            return Ok(format!(
                "\"{}\" in \"{}\" already records {}; nothing was changed",
                task.title,
                task.display_list(registry.as_ref()),
                match &thread {
                    Some(id) => format!("thread {id}"),
                    None => "no thread".to_string(),
                }
            ));
        }
        let mut rebuilt = format!("{prefix} {task_title}");
        if let Some(owner) = owner.filter(|owner| !owner.is_empty()) {
            rebuilt.push_str(&format!(" ({owner})"));
        }
        if let Some(id) = &thread {
            rebuilt.push_str(&format!(" · {id}"));
        }
        document.lines[task.start].text = rebuilt;
        Ok(match (&thread, options.clear) {
            (Some(id), _) => format!("recorded thread {id} on \"{}\" in \"{}\"", task.title, task.display_list(registry.as_ref())),
            (None, true) => format!("cleared the thread on \"{}\" in \"{}\"", task.title, task.display_list(registry.as_ref())),
            _ => format!("updated \"{}\" in \"{}\"", task.title, task.display_list(registry.as_ref())),
        })
    })
}

/// The bytes before a task's title, its raw title, and the owner text and
/// thread id already on the line. Raw owner text is kept so a write that does
/// not pass `--owner` cannot quietly normalise an existing `(agent → t-0007)`.
fn task_line_parts(line: &str) -> Option<(String, String, Option<String>, Option<String>)> {
    if !is_task_line(line) {
        return None;
    }
    let start = line.len() - line.trim_start().len();
    let after = &line[start..];
    let close = after.find(']')?;
    let body = line[start + close + 1..].trim_start();
    let mut thread = None;
    let (head, explicit) = match body.rsplit_once('·') {
        Some((head, id)) if is_thread_id(id.trim()) => (head.trim_end(), Some(id.trim().to_string())),
        _ => (body, None),
    };
    thread = thread.or(explicit);
    let (title, owner) = match head.rfind('(').filter(|_| head.ends_with(')')) {
        Some(open) => {
            let inner = head[open + 1..head.len() - 1].trim();
            match inner.split_once('→') {
                Some((who, id)) if is_thread_id(id.trim()) => {
                    if thread.is_none() {
                        thread = Some(id.trim().to_string());
                    }
                    (head[..open].trim_end().to_string(), Some(who.trim().to_string()).filter(|text| !text.is_empty()))
                }
                _ => (head[..open].trim_end().to_string(), Some(inner.to_string()).filter(|text| !text.is_empty())),
            }
        }
        None => (head.trim_end().to_string(), None),
    };
    Some((line[..start + close + 1].to_string(), title, owner, thread))
}

fn clean_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() {
        bail!("the task title may not be empty");
    }
    if title.contains(['\n', '\r']) {
        bail!("the task title may not contain a line break");
    }
    Ok(title.to_string())
}

fn clean_list(list: &str) -> Result<&str> {
    let list = list.trim();
    if list.is_empty() {
        bail!("the list name may not be empty");
    }
    if list.contains(['\n', '\r']) {
        bail!("the list name may not contain a line break");
    }
    Ok(list)
}

/// Where one write goes: the lane id (`None` means shared), the list name
/// without the lane prefix, and the heading text to create when missing.
struct Target {
    lane: Option<String>,
    list: String,
    heading: String,
}

fn add_target(registry: Option<&Registry>, list: &str, lane: Option<&str>) -> Result<Target> {
    let Some(registry) = registry else {
        if lane.is_some() {
            bail!(
                "this project has no `.state/lanes.json`, so it has no lanes to pass `--lane`; leave it out to write a shared list"
            );
        }
        return Ok(Target {
            lane: None,
            list: list.to_string(),
            heading: list.to_string(),
        });
    };
    if let Some(handle) = lane {
        let lane = lane_by_handle(registry, handle)?;
        if !lane.is_open() {
            bail!(
                "lane `{}` ({}) is closed; `hp lane open {}` reopens it before tasks are added",
                lane.label,
                lane.id,
                lane.name
            );
        }
        if let Some((prefix, rest)) = list.split_once('/')
            && unique_lane(registry, prefix.trim()).is_some()
        {
            bail!(
                "the list `{list}` already names a lane; with `--lane` give just the list name (`{}`)",
                rest.trim()
            );
        }
        return Ok(Target {
            lane: Some(lane.id.clone()),
            list: list.to_string(),
            heading: format!("{}/{}", heading_prefix(registry, lane), list),
        });
    }
    if let Some((prefix, rest)) = list.split_once('/')
        && unique_lane(registry, prefix.trim()).is_some()
    {
        bail!(
            "the list `{list}` is a lane's list; `hp task add` writes it with `--lane {} ... {}`",
            prefix.trim(),
            rest.trim()
        );
    }
    Ok(Target {
        lane: None,
        list: list.to_string(),
        heading: list.to_string(),
    })
}

fn move_target(registry: Option<&Registry>, list: &str, sections: &[Section], caller: Option<&str>) -> Result<Target> {
    let Some(registry) = registry else {
        return Ok(Target {
            lane: None,
            list: list.to_string(),
            heading: list.to_string(),
        });
    };
    if let Some((prefix, rest)) = list.split_once('/')
        && let Some(lane) = unique_lane(registry, prefix.trim())
    {
        if !lane.is_open() {
            bail!(
                "lane `{}` ({}) is closed; `hp lane open {}` reopens it before tasks are moved into it",
                lane.label,
                lane.id,
                lane.name
            );
        }
        return Ok(Target {
            lane: Some(lane.id.clone()),
            list: rest.trim().to_string(),
            heading: format!("{}/{}", heading_prefix(registry, lane), rest.trim()),
        });
    }
    // A bare list name means the shared list of that name. If no shared list
    // exists but the caller's own lane has one, that is the natural target
    // (`move "Fix login" Doing` inside lane c-1); the cross-lane guard still
    // runs, so this can never pick another lane's list.
    let shared = sections.iter().any(|section| section.lane.is_none() && section.list == list);
    if !shared
        && let Some(caller) = caller
        && let Some(section) = sections.iter().find(|section| section.lane.as_deref() == Some(caller) && section.list == list)
    {
        return Ok(Target {
            lane: Some(caller.to_string()),
            list: list.to_string(),
            heading: section.display(Some(registry)),
        });
    }
    Ok(Target {
        lane: None,
        list: list.to_string(),
        heading: list.to_string(),
    })
}

fn lane_label(lane: &Lane) -> &str {
    if lane.label.is_empty() {
        &lane.name
    } else {
        &lane.label
    }
}

/// The prefix a newly created heading uses. The label is the readable form
/// (the one §8 shows), but when another lane also uses it as its label or
/// name, the unique lane name is written instead so the heading can never
/// resolve to several lanes (and silently become a shared list).
fn heading_prefix(registry: &Registry, lane: &Lane) -> String {
    let label = lane_label(lane);
    if unique_lane(registry, label).is_some_and(|found| found.id == lane.id) {
        label.to_string()
    } else {
        lane.name.clone()
    }
}

fn lane_by_handle<'a>(registry: &'a Registry, handle: &str) -> Result<&'a Lane> {
    let handle = handle.trim();
    if handle.is_empty() {
        bail!("`--lane` needs a lane name or id");
    }
    if let Some(lane) = registry.get(handle) {
        return Ok(lane);
    }
    let named: Vec<&Lane> = registry
        .lanes
        .iter()
        .filter(|lane| lane.name == handle)
        .collect();
    if named.len() == 1 {
        return Ok(named[0]);
    }
    let labelled: Vec<&Lane> = registry
        .lanes
        .iter()
        .filter(|lane| lane.label == handle)
        .collect();
    match labelled.len() {
        1 => Ok(labelled[0]),
        0 => bail!("no lane `{handle}` in this project; `hp lane list` shows them"),
        _ => bail!(
            "`--lane {handle}` matches several lanes' labels ({}); use the lane name or id",
            labelled
                .iter()
                .map(|lane| format!("{} ({})", lane.label, lane.id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn guard_task_lane(
    registry: Option<&Registry>,
    task_lane: Option<&str>,
    caller: Option<&str>,
    title: &str,
    verb: &str,
) -> Result<()> {
    let Some(lane_id) = task_lane else {
        return Ok(());
    };
    if Some(lane_id) == caller {
        return Ok(());
    }
    let Some(registry) = registry else {
        return Ok(());
    };
    let label = registry.get(lane_id).map(lane_label).unwrap_or(lane_id);
    let run_as = caller
        .and_then(|id| registry.get(id))
        .map(|lane| {
            format!(
                "this command runs as lane `{}` ({})",
                lane_label(lane),
                lane.id
            )
        })
        .unwrap_or_else(|| "this command runs outside a lane".to_string());
    bail!(
        "task \"{title}\" belongs to lane `{label}` ({lane_id}); a coordinator writes only its own lane's lists ({run_as}), so `hp task {verb}` is refused — run it from that lane's coordinator, or ask the user"
    );
}

fn guard_target_lane(
    registry: Option<&Registry>,
    target_lane: Option<&str>,
    caller: Option<&str>,
    list: &str,
) -> Result<()> {
    let Some(lane_id) = target_lane else {
        return Ok(());
    };
    if Some(lane_id) == caller {
        return Ok(());
    }
    let Some(registry) = registry else {
        return Ok(());
    };
    let label = registry.get(lane_id).map(lane_label).unwrap_or(lane_id);
    let run_as = caller
        .and_then(|id| registry.get(id))
        .map(|lane| {
            format!(
                "this command runs as lane `{}` ({})",
                lane_label(lane),
                lane.id
            )
        })
        .unwrap_or_else(|| "this command runs outside a lane".to_string());
    bail!(
        "list \"{list}\" belongs to lane `{label}` ({lane_id}); a coordinator writes only its own lane's lists ({run_as}), so moving a task there is refused"
    );
}

fn task_block(
    title: &str,
    owner: Option<&Owner>,
    notes: Option<&str>,
    newline: &str,
) -> Result<Vec<RawLine>> {
    let mut line = format!("- [ ] {title}");
    if let Some(owner) = owner {
        line.push_str(&format!(" ({owner})"));
    }
    let mut lines = vec![RawLine {
        text: line,
        ending: newline.to_string(),
    }];
    if let Some(notes) = notes {
        lines.extend(normalize_note_lines(notes, true, "  ", newline)?);
    }
    Ok(lines)
}

/// TASKS.md as its bytes are; a missing file is an empty one.
fn read_file(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => bail!("could not read {}: {error}", path.display()),
    }
}

/// Preserve a missing final newline when the write appended at EOF: the
/// separator before the new content still has to be added, but the file's own
/// "does it end with a newline" property is part of its bytes.
fn preserve_last_newline(original: &str, updated: &mut String) {
    if !original.trim().is_empty() && !original.ends_with('\n') && updated.ends_with('\n') {
        if updated.ends_with("\r\n") {
            updated.truncate(updated.len() - 2);
        } else {
            updated.pop();
        }
    }
}

fn with_tasks<T>(project: &Project, change: impl FnOnce(&mut Document) -> Result<T>) -> Result<T> {
    let _lock = project.lock()?;
    let path = project.dir().join("TASKS.md");
    // Read *inside* the lock: a write never starts from a copy read before it.
    let original = read_file(&path)?;
    let mut document = Document::parse(&original);
    let answer = change(&mut document)?;
    let mut updated = document.render();
    preserve_last_newline(&original, &mut updated);
    if updated != original {
        crate::project::write_atomic(&path, updated.as_bytes())?;
    }
    Ok(answer)
}

/// One physical line with its exact terminator, so CRLF files stay CRLF and a
/// last line without `\n` stays without one when it is not the line changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawLine {
    text: String,
    ending: String,
}

/// The file's own line ending: the first one it uses, else LF.
fn newline_of(lines: &[RawLine]) -> String {
    lines
        .iter()
        .find(|line| !line.ending.is_empty())
        .map(|line| line.ending.clone())
        .unwrap_or_else(|| "\n".to_string())
}

#[derive(Debug, Clone)]
struct Document {
    lines: Vec<RawLine>,
}

impl Document {
    fn parse(text: &str) -> Document {
        let mut lines = Vec::new();
        let mut rest = text;
        while !rest.is_empty() {
            if let Some(at) = rest.find('\n') {
                let chunk = &rest[..=at];
                let (text, ending) = match chunk.strip_suffix("\r\n") {
                    Some(text) => (text, "\r\n"),
                    None => (chunk.strip_suffix('\n').expect("found above"), "\n"),
                };
                lines.push(RawLine {
                    text: text.to_string(),
                    ending: ending.to_string(),
                });
                rest = &rest[at + 1..];
            } else {
                lines.push(RawLine {
                    text: rest.to_string(),
                    ending: String::new(),
                });
                break;
            }
        }
        Document { lines }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            out.push_str(&line.text);
            out.push_str(&line.ending);
        }
        out
    }

    fn newline(&self) -> String {
        newline_of(&self.lines)
    }

    fn blank(&self) -> bool {
        self.lines.iter().all(|line| line.text.trim().is_empty())
    }

    fn start_skeleton(&mut self, heading: &str) {
        let newline = self.newline();
        self.lines = vec![
            RawLine {
                text: "# Tasks".into(),
                ending: newline.clone(),
            },
            RawLine {
                text: String::new(),
                ending: newline.clone(),
            },
            RawLine {
                text: format!("## {heading}"),
                ending: newline,
            },
        ];
    }

    fn append_section(&mut self, heading: &str) {
        let newline = self.newline();
        if self.lines.is_empty() {
            self.start_skeleton(heading);
            return;
        }
        let last = self.lines.len() - 1;
        if self.lines[last].ending.is_empty() {
            self.lines[last].ending = newline.clone();
        }
        if !self.lines[last].text.trim().is_empty() {
            self.lines.push(RawLine {
                text: String::new(),
                ending: newline.clone(),
            });
        }
        self.lines.push(RawLine {
            text: format!("## {heading}"),
            ending: newline,
        });
    }

    fn sections(&self, registry: Option<&Registry>) -> Vec<Section> {
        let mut sections = Vec::new();
        let mut i = 0;
        while i < self.lines.len() {
            if let Some(heading) = self.lines[i].text.strip_prefix("## ") {
                let (lane, list) = heading_owner(heading, registry);
                let mut end = i + 1;
                while end < self.lines.len() && !self.lines[end].text.starts_with("## ") {
                    end += 1;
                }
                sections.push(Section {
                    heading: i,
                    end,
                    lane,
                    list,
                });
                i = end;
            } else {
                i += 1;
            }
        }
        sections
    }

    fn insert_at_section_end(&mut self, section: &Section, block: Vec<RawLine>) {
        let mut at = section.heading + 1;
        for i in section.heading + 1..section.end {
            if !self.lines[i].text.trim().is_empty() {
                at = i + 1;
            }
        }
        self.insert_lines(at, block);
    }

    fn insert_lines(&mut self, at: usize, block: Vec<RawLine>) {
        let newline = self.newline();
        if at > 0 && self.lines[at - 1].ending.is_empty() {
            self.lines[at - 1].ending = newline.clone();
        }
        let block_len = block.len();
        self.lines.splice(at..at, block);
        // Only the final line of the file may have no terminator. A block
        // moved from the end therefore gets one when it lands in the middle.
        let last = at + block_len - 1;
        if last + 1 < self.lines.len() && self.lines[last].ending.is_empty() {
            self.lines[last].ending = newline;
        }
    }
}

#[derive(Debug, Clone)]
struct Section {
    heading: usize,
    end: usize,
    lane: Option<String>,
    list: String,
}

impl Section {
    fn display(&self, registry: Option<&Registry>) -> String {
        match (&self.lane, registry) {
            (Some(id), Some(registry)) => {
                let label = registry.get(id).map(lane_label).unwrap_or(id);
                format!("{label}/{}", self.list)
            }
            _ => self.list.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct LocatedTask {
    start: usize,
    end: usize,
    lane: Option<String>,
    list: String,
    title: String,
}

impl LocatedTask {
    fn display_list(&self, registry: Option<&Registry>) -> String {
        match (&self.lane, registry) {
            (Some(id), Some(registry)) => {
                let label = registry.get(id).map(lane_label).unwrap_or(id);
                format!("{label}/{}", self.list)
            }
            _ => self.list.clone(),
        }
    }
}

fn located_tasks(lines: &[RawLine], registry: Option<&Registry>) -> Vec<LocatedTask> {
    let mut tasks = Vec::new();
    let mut lane: Option<String> = None;
    let mut list = String::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some(heading) = lines[i].text.strip_prefix("## ") {
            (lane, list) = heading_owner(heading, registry);
            i += 1;
            continue;
        }
        if !is_task_line(&lines[i].text) {
            i += 1;
            continue;
        }
        let rest = lines[i].text.trim_start()[5..].trim();
        let (title, _, _) = split_line(rest);
        let end = block_end(lines, i);
        tasks.push(LocatedTask {
            start: i,
            end,
            lane: lane.clone(),
            list: list.clone(),
            title,
        });
        i = end;
    }
    tasks
}

fn block_end(lines: &[RawLine], index: usize) -> usize {
    let base = indent(&lines[index].text);
    let mut end = index + 1;
    let mut last = index;
    while end < lines.len() {
        let text = &lines[end].text;
        if text.trim().is_empty() {
            end += 1;
            continue;
        }
        if indent(text) <= base || is_task_line(text) || text.starts_with('#') {
            break;
        }
        last = end;
        end += 1;
    }
    last + 1
}

fn unique_task<'a>(
    tasks: &'a [LocatedTask],
    title: &str,
    registry: Option<&Registry>,
) -> Result<&'a LocatedTask> {
    let wanted = title.to_lowercase();
    let found: Vec<&LocatedTask> = tasks.iter().filter(|task| task.title.to_lowercase() == wanted).collect();
    match found.len() {
        1 => Ok(found[0]),
        0 => {
            let wanted = title.to_lowercase();
            let mut close: Vec<&LocatedTask> = tasks
                .iter()
                .filter(|task| {
                    task.title.to_lowercase().contains(&wanted)
                        || wanted.contains(&task.title.to_lowercase())
                })
                .collect();
            if close.is_empty() {
                close = tasks.iter().collect();
            }
            let known: Vec<String> = close
                .iter()
                .take(12)
                .map(|task| format!("\"{}\" ({})", task.title, task.display_list(registry)))
                .collect();
            if known.is_empty() {
                bail!("TASKS.md has no task titled \"{title}\"")
            }
            bail!(
                "TASKS.md has no task titled \"{title}\"; known titles: {}",
                known.join(", ")
            )
        }
        _ => {
            let mut places: Vec<String> = found
                .iter()
                .map(|task| {
                    format!(
                        "\"{}\" in \"{}\" (line {})",
                        task.title,
                        task.display_list(registry),
                        task.start + 1
                    )
                })
                .collect();
            places.sort();
            bail!(
                "TASKS.md has {} tasks titled \"{title}\": {}; `hp task` needs a unique title",
                found.len(),
                places.join(", ")
            )
        }
    }
}

fn checkbox_state(text: &str) -> Option<char> {
    let bytes = text.trim_start().as_bytes();
    if bytes.len() >= 5
        && bytes[0] == b'-'
        && bytes[1] == b' '
        && bytes[2] == b'['
        && bytes[4] == b']'
    {
        Some(bytes[3] as char)
    } else {
        None
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# Tasks\n\n## Backlog\n- [ ] Write the docs (me)\n- [ ] Fix login (agent → t-0007)\n  Users on Safari get logged out.\n\n  Bugs:\n    - cookie is dropped\n  See https://example.com/issue/4\n- [ ] Plain line\n\n## Later\n- [x] Old (agent)\n  - [ ] A subtask stays a task\n";

    fn agent(profile: Option<&str>) -> Owner {
        Owner::Agent { profile: profile.map(str::to_string) }
    }

    #[test]
    fn one_line_tasks_keep_parsing_as_before() {
        let tasks = parse("# Tasks\n\n## Backlog\n- [ ] Write the docs (me)\n- [ ] Plain line\n");
        assert_eq!(tasks.len(), 2);
        assert_eq!((tasks[0].title.as_str(), &tasks[0].owner, tasks[0].description.as_str()), ("Write the docs", &Owner::Me, ""));
        assert_eq!(tasks[1].owner, Owner::Unassigned);
    }

    #[test]
    fn owners_are_a_profile_or_a_person_and_the_thread_stands_apart() {
        let tasks = parse("## A\n- [ ] One (codex-fast)\n- [ ] Two (@m1)\n- [ ] Three (codex-fast@m1) · t-0007\n- [ ] Four (me)\n- [ ] Five\n- [ ] Six (Priya Rao)\n- [ ] Fix (the) login (claude)\n- [ ] Unassigned but running · t-0009\n");
        let owners: Vec<&Owner> = tasks.iter().map(|t| &t.owner).collect();
        assert_eq!(
            owners,
            [
                &agent(Some("codex-fast")),
                &Owner::Machine("@m1".into()),
                &Owner::Machine("codex-fast@m1".into()),
                &Owner::Me,
                &Owner::Unassigned,
                &Owner::Person("Priya Rao".into()),
                &agent(Some("claude")),
                &Owner::Unassigned
            ]
        );
        assert_eq!(tasks[2].thread.as_deref(), Some("t-0007"));
        assert_eq!(tasks[2].title, "Three");
        assert_eq!(tasks[6].title, "Fix (the) login");
        assert_eq!((tasks[7].title.as_str(), tasks[7].thread.as_deref()), ("Unassigned but running", Some("t-0009")));
        let shown: Vec<String> = tasks.iter().map(|t| t.owner.to_string()).collect();
        assert_eq!(shown, ["codex-fast", "@m1", "codex-fast@m1", "me", "", "Priya Rao", "claude", ""]);
        assert!(matches!(Owner::parse("a@"), Owner::Person(_)));
        assert!(matches!(Owner::parse("@"), Owner::Person(_)));
        assert!(matches!(Owner::parse("a@b@c"), Owner::Person(_)));
    }

    #[test]
    fn old_agent_owners_still_read() {
        let tasks = parse("## A\n- [ ] Old (agent)\n- [ ] Running (agent → t-0007)\n");
        assert_eq!(tasks[0].owner, Owner::Unassigned);
        assert_eq!((&tasks[1].owner, tasks[1].thread.as_deref()), (&agent(None), Some("t-0007")));
        assert_eq!(tasks[1].owner.to_string(), "default profile");
    }

    #[test]
    fn delegation_takes_the_profile_from_the_owner() {
        let tasks = parse("## A\n- [ ] P (fast)\n- [ ] M (@m1)\n- [ ] PM (fast@m1)\n- [ ] U\n- [ ] Me (me)\n- [ ] X (Bob Smith)\n");
        let s = |v: &str| Some(v.to_string());
        assert_eq!(launch_for(&tasks[0], None).unwrap(), s("fast"));
        assert_eq!(launch_for(&tasks[3], s("deep")).unwrap(), s("deep"));
        assert!(launch_for(&tasks[0], s("deep")).unwrap_err().to_string().contains("assigned to profile `fast`"));
        // A machine owner is refused by name: it is not a person's task and
        // nothing starts on another machine any more.
        for machine in [&tasks[1], &tasks[2]] {
            let error = launch_for(machine, None).unwrap_err().to_string();
            assert!(error.contains("only start on this machine"), "{error}");
        }
        assert!(launch_for(&tasks[4], None).is_err());
        assert!(launch_for(&tasks[5], None).unwrap_err().to_string().contains("a person"));
    }

    #[test]
    fn a_bare_name_that_is_no_profile_is_a_person() {
        let known = |p: &str| p == "claude";
        assert!(Owner::parse("Priya").is_person(known));
        assert!(Owner::parse("Priya Rao").is_person(known));
        assert!(!Owner::parse("claude").is_person(known));
        assert!(!Owner::parse("Priya@m1").is_person(known));
        assert!(!Owner::parse("@m1").is_person(known));
        assert!(!Owner::parse("me").is_person(known));
        assert!(!Owner::parse("").is_person(known));
        let tasks = parse("## A\n- [ ] Call the bank (Elias)\n");
        assert_eq!(tasks[0].owner.to_string(), "Elias");
    }

    #[test]
    fn indented_lines_under_a_task_are_its_description() {
        let tasks = parse(TEXT);
        assert_eq!(tasks.len(), 5);
        assert_eq!(tasks[1].thread.as_deref(), Some("t-0007"));
        assert_eq!(tasks[1].description, "Users on Safari get logged out.\n\nBugs:\n  - cookie is dropped\nSee https://example.com/issue/4");
        assert_eq!(tasks[2].description, "");
        assert_eq!(tasks[3].list, "Later");
        assert_eq!(tasks[4].title, "A subtask stays a task");
        assert_eq!(tasks[3].description, "");
    }

    #[test]
    fn a_blank_line_ends_the_description_when_nothing_indented_follows() {
        let tasks = parse("## A\n- [ ] One\n  note\n\nloose text\n- [ ] Two\n");
        assert_eq!(tasks[0].description, "note");
        assert_eq!(tasks[1].description, "");
    }

    #[test]
    fn compact_folds_each_description_into_one_line() {
        let text = compact(TEXT);
        assert!(text.contains("- [ ] Fix login (agent → t-0007)\n  notes: Users on Safari get logged out. (+3 more lines in TASKS.md)\n- [ ] Plain line"), "{text}");
        assert!(!text.contains("cookie"));
        assert!(text.contains("- [ ] Write the docs (me)\n- [ ] Fix login"));
        assert_eq!(compact("## B\n- [ ] One\n"), "## B\n- [ ] One");
        let long = compact(&format!("- [ ] T\n  {}\n", "x".repeat(80)));
        assert!(long.ends_with(&format!("notes: {}…", "x".repeat(60))), "{long}");
    }

    #[test]
    fn compact_skips_done_tasks_and_collapses_all_done_sections() {
        let md = "\
# Tasks

## Done Only
- [x] Finished one
  indented note for finished one
- [X] Finished two

## Mixed
- [x] Already shipped
  shipped note
- [ ] Still open
  open note
- [x] Another done

## Empty Skeleton

## Open Only
- [ ] Active task
";
        let slim = compact(md);
        assert!(slim.contains("## Done Only (all done, 2)"), "{slim}");
        assert!(!slim.contains("Finished one"), "{slim}");
        assert!(!slim.contains("indented note for finished one"), "{slim}");
        assert!(!slim.contains("Finished two"), "{slim}");
        assert!(slim.contains("## Mixed\n- [ ] Still open\n  notes: open note\n_2 done hidden_"), "{slim}");
        assert!(!slim.contains("Already shipped"), "{slim}");
        assert!(!slim.contains("shipped note"), "{slim}");
        assert!(slim.contains("## Empty Skeleton"), "{slim}");
        assert!(!slim.contains("## Empty Skeleton (all done"), "{slim}");
        assert!(slim.contains("## Open Only\n- [ ] Active task"), "{slim}");

        // `compact_all` keeps every completed task and section intact.
        let full = compact_all(md);
        assert!(full.contains("- [x] Finished one"), "{full}");
        assert!(full.contains("notes: indented note for finished one"), "{full}");
        assert!(full.contains("- [x] Already shipped"), "{full}");
        assert!(!full.contains("all done"), "{full}");
        assert!(!full.contains("done hidden"), "{full}");
    }

    #[test]
    fn delegation_appends_the_description_to_the_task() {
        let task = delegated(TEXT, "fix login", "Fix the Safari logout.\n").unwrap();
        assert_eq!(task, "Fix the Safari logout.\n\n## Notes from the task list\n\nUsers on Safari get logged out.\n\nBugs:\n  - cookie is dropped\nSee https://example.com/issue/4\n");
        assert_eq!(delegated(TEXT, "Plain line", "Do it.").unwrap(), "Do it.");
        assert!(delegated(TEXT, "Nope", "x").is_err());
    }
    // ------------------------------------------------------- lane headings

    fn temp_project(name: &str) -> (tempfile::TempDir, Project) {
        let home = tempfile::tempdir().unwrap();
        let project = crate::project::create(&home.path().join("root"), name, vec![]).unwrap();
        (home, project)
    }

    fn two_lanes(project: &Project) -> Registry {
        let registry = Registry {
            lanes: vec![
                Lane { id: "c-1".into(), name: "fix".into(), label: "抢修".into(), ..Default::default() },
                Lane { id: "c-2".into(), name: "books".into(), label: "收藏".into(), ..Default::default() },
            ],
            default: "c-1".into(),
            next: 3,
        };
        registry.save(project).unwrap();
        registry
    }

    fn write_tasks(project: &Project, text: &str) {
        std::fs::write(project.dir().join("TASKS.md"), text).unwrap();
    }

    fn read_tasks(project: &Project) -> String {
        std::fs::read_to_string(project.dir().join("TASKS.md")).unwrap_or_default()
    }

    #[test]
    fn heading_prefixes_match_a_lane_name_or_label_and_closed_lanes_stay_attributed() {
        let (_home, project) = temp_project("demo");
        let mut registry = two_lanes(&project);
        registry.lanes.push(Lane { id: "c-3".into(), name: "old".into(), label: "归档".into(), status: crate::lanes::Status::Closed, ..Default::default() });
        registry.save(&project).unwrap();
        let text = "# Tasks\n\n## Backlog\n- [ ] Shared\n\n## 抢修/Doing\n- [ ] By label\n\n## books/Later\n- [ ] By name\n\n## 归档/Old\n- [ ] Closed lane\n\n## unknown/Thing\n- [ ] Unknown prefix\n";
        let tasks = parse_with(text, Some(&registry));
        let got: Vec<(&str, Option<&str>, &str)> = tasks.iter().map(|task| (task.title.as_str(), task.lane.as_deref(), task.list.as_str())).collect();
        assert_eq!(
            got,
            [
                ("Shared", None, "Backlog"),
                ("By label", Some("c-1"), "抢修/Doing"),
                ("By name", Some("c-2"), "books/Later"),
                ("Closed lane", Some("c-3"), "归档/Old"),
                ("Unknown prefix", None, "unknown/Thing"),
            ]
        );
        // `parse` without a registry keeps the old shape: no lane, headings
        // with a slash are just list names.
        let plain = parse(text);
        assert!(plain.iter().all(|task| task.lane.is_none()));
        assert_eq!(plain[1].list, "抢修/Doing");
    }

    #[test]
    fn colliding_labels_leave_the_heading_shared_and_ambiguous_lane_flags_refuse() {
        let (_home, project) = temp_project("demo");
        let registry = Registry {
            lanes: vec![
                Lane { id: "c-1".into(), name: "one".into(), label: "同名".into(), ..Default::default() },
                Lane { id: "c-2".into(), name: "two".into(), label: "同名".into(), ..Default::default() },
            ],
            default: "c-1".into(),
            next: 3,
        };
        registry.save(&project).unwrap();
        let tasks = parse_with("# Tasks\n\n## 同名/Backlog\n- [ ] Which lane?\n", Some(&registry));
        assert_eq!((tasks[0].lane.as_deref(), tasks[0].list.as_str()), (None, "同名/Backlog"), "a label collision must not pick a lane");
        write_tasks(&project, "# Tasks\n\n## Backlog\n");
        let error = add(&project, "Backlog", "T", &AddOptions { lane: Some("同名"), ..Default::default() }).unwrap_err().to_string();
        assert!(error.contains("matches several lanes' labels"), "{error}");
        // By unique name it works, and the new heading uses the name because
        // the readable label is ambiguous.
        add(&project, "Backlog", "By name", &AddOptions { lane: Some("one"), ..Default::default() }).unwrap();
        assert!(read_tasks(&project).contains("## one/Backlog\n- [ ] By name"), "{}", read_tasks(&project));
    }

    #[test]
    fn compact_for_prints_shared_and_only_the_readers_lane_and_hides_closed_lanes() {
        let (_home, project) = temp_project("demo");
        let mut registry = two_lanes(&project);
        registry.lanes.push(Lane { id: "c-3".into(), name: "old".into(), label: "归档".into(), status: crate::lanes::Status::Closed, ..Default::default() });
        registry.save(&project).unwrap();
        let text = "# Tasks\n\n## Backlog\n- [ ] Shared task\n\n## 抢修/Doing\n- [ ] Fix the leak\n\n## 收藏/Backlog\n- [ ] Sort the books\n\n## 归档/Backlog\n- [ ] Old archived task\n";
        let one = compact_for(text, &registry, "c-1");
        assert!(one.contains("- [ ] Shared task") && one.contains("- [ ] Fix the leak"), "{one}");
        assert!(!one.contains("Sort the books") && !one.contains("Old archived task"), "{one}");
        assert!(!one.contains("## 收藏/Backlog") && !one.contains("## 归档/Backlog"), "{one}");
        let two = compact_for(text, &registry, "c-2");
        assert!(two.contains("- [ ] Shared task") && two.contains("- [ ] Sort the books"), "{two}");
        assert!(!two.contains("Fix the leak") && !two.contains("Old archived task"), "{two}");
        // Reopening the lane brings its section back without touching the file.
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n", "the fixture above is only in memory");
        let mut reopened = registry.clone();
        reopened.lanes[2].status = crate::lanes::Status::Open;
        assert!(compact_for(text, &reopened, "c-3").contains("- [ ] Old archived task"));
    }

    const DIRTY: &str = concat!(
        "# Tasks\n",
        "\n",
        "<!-- file comment: keep me -->\n",
        "\n",
        "## Backlog                 <!-- shared list -->\n",
        "- [ ] Write the docs (me)\n",
        "  Keep the tone.   \n",
        "\n",
        "- [ ] Fix login (agent → t-0007) · t-0007\n",
        "  Users on Safari get logged out.\n",
        "\n",
        "  Bugs:\n",
        "    - cookie is dropped\n",
        "\n",
        "## 抢修/Backlog\n",
        "- [ ] Rotate the leaked signing key (me)\n",
        "- [ ] Truncated log lines hide the 500 (codex-fast@m1) · t-0171\n",
        "  codex logs line 1\n",
        "  line 2\n",
        "\n",
        "## 抢修/Doing\n",
        "\n",
        "\n",
        "## 收藏/Backlog\n",
        "- [x] Old books\n",
        "\n",
        "## Archive/Odd\n",
        "  keep this tail without a task"
    );

    /// A real line diff over the two strings (no structural re-rendering): the
    /// only removed and added lines may be the ones the test names. A blank
    /// line, trailing space, CRLF or missing final newline elsewhere therefore
    /// fails the comparison even though `parse` would look identical.
    fn assert_only_changed(before: &str, after: &str, removed: &[&str], added: &[&str]) {
        let a: Vec<&str> = before.split('\n').collect();
        let b: Vec<&str> = after.split('\n').collect();
        let mut dp = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                dp[i][j] = if a[i] == b[j] { dp[i + 1][j + 1] + 1 } else { dp[i + 1][j].max(dp[i][j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        let mut removed_seen: Vec<&str> = Vec::new();
        let mut added_seen: Vec<&str> = Vec::new();
        while i < a.len() && j < b.len() {
            if a[i] == b[j] {
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                removed_seen.push(a[i]);
                i += 1;
            } else {
                added_seen.push(b[j]);
                j += 1;
            }
        }
        removed_seen.extend(a[i..].iter().copied());
        added_seen.extend(b[j..].iter().copied());
        let sorted = |lines: &[&str]| {
            let mut out: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
            out.sort();
            out
        };
        assert_eq!(sorted(&removed_seen), sorted(removed), "removed lines differ\nbefore:\n{before}\nafter:\n{after}");
        assert_eq!(sorted(&added_seen), sorted(added), "added lines differ\nbefore:\n{before}\nafter:\n{after}");
    }

    #[test]
    fn add_preserves_every_other_byte() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, DIRTY);
        let message = add(
            &project,
            "Backlog",
            "New task",
            &AddOptions { owner: Some("me"), lane: None, notes: Some("first note\nsecond note") },
        )
        .unwrap();
        assert!(message.contains("New task"), "{message}");
        let after = read_tasks(&project);
        assert_only_changed(DIRTY, &after, &[], &["- [ ] New task (me)", "  first note", "  second note"]);
        let new = after.find("- [ ] New task (me)").unwrap();
        assert!(after.find("## Backlog").unwrap() < new && new < after.find("## 抢修/Backlog").unwrap(), "{after}");
    }

    #[test]
    fn add_creates_a_missing_list_at_the_end_without_touching_other_bytes() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, DIRTY);
        add(&project, "NewList", "Appended task", &AddOptions::default()).unwrap();
        let after = read_tasks(&project);
        assert_eq!(after, format!("{DIRTY}\n\n## NewList\n- [ ] Appended task"));
    }

    #[test]
    fn add_creates_the_skeleton_for_a_missing_or_empty_file() {
        let (_home, project) = temp_project("demo");
        std::fs::remove_file(project.dir().join("TASKS.md")).unwrap();
        add(&project, "Backlog", "First task", &AddOptions::default()).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [ ] First task\n");
        write_tasks(&project, "");
        add(&project, "Later", "Second task", &AddOptions::default()).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Later\n- [ ] Second task\n");
    }

    #[test]
    fn move_preserves_every_other_byte() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, DIRTY);
        let message = move_task(&project, "Fix login", "抢修/Doing", Some("c-1")).unwrap();
        assert!(message.contains("moved"), "{message}");
        let after = read_tasks(&project);
        let block = [
            "- [ ] Fix login (agent → t-0007) · t-0007",
            "  Users on Safari get logged out.",
            "",
            "  Bugs:",
            "    - cookie is dropped",
        ];
        assert_only_changed(DIRTY, &after, &block, &block);
        let moved = after.find("- [ ] Fix login").unwrap();
        assert!(after.find("## 抢修/Doing").unwrap() < moved && moved < after.find("## 收藏/Backlog").unwrap(), "{after}");
        // A bare list name resolves to the caller's own lane when no shared
        // list of that name exists: `Doing` is c-1's `## 抢修/Doing`.
        move_task(&project, "Write the docs", "Doing", Some("c-1")).unwrap();
        let after = read_tasks(&project);
        let moved = after.find("- [ ] Write the docs").unwrap();
        assert!(after.find("## 抢修/Doing").unwrap() < moved && moved < after.find("## 收藏/Backlog").unwrap(), "{after}");
    }

    #[test]
    fn done_preserves_every_other_byte() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, DIRTY);
        let message = done(&project, "Write the docs", Some("c-1")).unwrap();
        assert!(message.contains("done"), "{message}");
        let after = read_tasks(&project);
        assert_only_changed(DIRTY, &after, &["- [ ] Write the docs (me)"], &["- [x] Write the docs (me)"]);
    }

    #[test]
    fn delete_preserves_every_other_byte() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, DIRTY);
        delete(&project, "Old books", Some("c-2")).unwrap();
        let after = read_tasks(&project);
        assert_only_changed(DIRTY, &after, &["- [x] Old books"], &[]);
        assert!(after.contains("## 收藏/Backlog\n\n## Archive/Odd"), "an empty section keeps its heading: {after}");

        write_tasks(&project, DIRTY);
        delete(&project, "Truncated log lines hide the 500", Some("c-1")).unwrap();
        let after = read_tasks(&project);
        assert_only_changed(
            DIRTY,
            &after,
            &["- [ ] Truncated log lines hide the 500 (codex-fast@m1) · t-0171", "  codex logs line 1", "  line 2"],
            &[],
        );
        assert!(after.contains("- [ ] Rotate the leaked signing key (me)"), "the other task stays: {after}");
    }

    #[test]
    fn thread_preserves_every_other_byte() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, DIRTY);
        let options = ThreadOptions { thread: Some("t-0012"), owner: Some("codex-fast"), clear: false };
        let message = record_thread(&project, "Write the docs", &options, Some("c-1")).unwrap();
        assert!(message.contains("t-0012"), "{message}");
        let after = read_tasks(&project);
        assert_only_changed(DIRTY, &after, &["- [ ] Write the docs (me)"], &["- [ ] Write the docs (codex-fast) · t-0012"]);

        // The same write again is a no-op; a different id is refused until the
        // old one is cleared.
        let once = read_tasks(&project);
        let again = record_thread(&project, "Write the docs", &options, Some("c-1")).unwrap();
        assert!(again.contains("already records"), "{again}");
        assert_eq!(read_tasks(&project), once);
        let other = ThreadOptions { thread: Some("t-0099"), owner: None, clear: false };
        let error = record_thread(&project, "Write the docs", &other, Some("c-1")).unwrap_err().to_string();
        assert!(error.contains("already records thread t-0012") && error.contains("--clear"), "{error}");
        assert_eq!(read_tasks(&project), once, "a refused thread write must not write");

        let cleared = ThreadOptions { thread: None, owner: None, clear: true };
        record_thread(&project, "Write the docs", &cleared, Some("c-1")).unwrap();
        let after = read_tasks(&project);
        assert_only_changed(&once, &after, &["- [ ] Write the docs (codex-fast) · t-0012"], &["- [ ] Write the docs (codex-fast)"]);
    }

    #[test]
    fn delete_and_thread_refuse_duplicate_titles() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        let text = "# Tasks\n\n## Backlog\n- [ ] Same title\n\n## 抢修/Backlog\n- [ ] Same title\n";
        write_tasks(&project, text);
        let error = delete(&project, "Same title", Some("c-1")).unwrap_err().to_string();
        assert!(error.contains("2 tasks titled"), "{error}");
        let options = ThreadOptions { thread: Some("t-0001"), owner: None, clear: false };
        let error = record_thread(&project, "Same title", &options, Some("c-1")).unwrap_err().to_string();
        assert!(error.contains("2 tasks titled"), "{error}");
        assert_eq!(read_tasks(&project), text, "a refused write must not write");
    }

    #[test]
    fn delete_and_thread_work_without_a_registry() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, "# Tasks\n\n## Backlog\n- [ ] One\n- [ ] Two\n");
        record_thread(&project, "Two", &ThreadOptions { thread: Some("t-0003"), owner: None, clear: false }, None).unwrap();
        assert!(read_tasks(&project).contains("- [ ] Two · t-0003"));
        delete(&project, "One", None).unwrap();
        assert!(!read_tasks(&project).contains("- [ ] One"));
        assert!(!project.state_dir().join("lanes.json").exists(), "hp task must not create a registry");
    }

    #[test]
    fn repeating_a_command_is_a_clear_error_or_a_no_op_never_a_second_copy() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, DIRTY);
        add(&project, "Backlog", "Once", &AddOptions::default()).unwrap();
        let once = read_tasks(&project);
        let error = add(&project, "Backlog", "Once", &AddOptions::default()).unwrap_err().to_string();
        assert!(error.contains("already has a task"), "{error}");
        assert_eq!(read_tasks(&project), once, "a refused add must not write");

        move_task(&project, "Fix login", "抢修/Doing", Some("c-1")).unwrap();
        let moved = read_tasks(&project);
        let again = move_task(&project, "Fix login", "抢修/Doing", Some("c-1")).unwrap();
        assert!(again.contains("already in list"), "{again}");
        assert_eq!(read_tasks(&project), moved, "a repeated move must not write");

        done(&project, "Write the docs", Some("c-1")).unwrap();
        let ticked = read_tasks(&project);
        let again = done(&project, "Write the docs", Some("c-1")).unwrap();
        assert!(again.contains("already done"), "{again}");
        assert_eq!(read_tasks(&project), ticked, "a repeated done must not write");
    }

    #[test]
    fn move_refuses_duplicate_titles_and_lists_every_match() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, "# Tasks\n\n## Backlog\n- [ ] Same title\n\n## 抢修/Backlog\n- [ ] Same title\n");
        let error = move_task(&project, "Same title", "Later", Some("c-1")).unwrap_err().to_string();
        assert!(error.contains("2 tasks titled"), "{error}");
        assert!(error.contains("Backlog") && error.contains("抢修/Backlog"), "{error}");
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [ ] Same title\n\n## 抢修/Backlog\n- [ ] Same title\n");
    }

    #[test]
    fn crlf_and_a_missing_final_newline_survive_a_write() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        let crlf = DIRTY.replace('\n', "\r\n");
        write_tasks(&project, &crlf);
        add(&project, "Backlog", "Crlf task", &AddOptions { notes: Some("note"), ..Default::default() }).unwrap();
        let after = read_tasks(&project);
        let inserted = "- [ ] Crlf task\r\n  note\r\n";
        assert!(after.contains(inserted), "{after:?}");
        assert_eq!(after.replacen(inserted, "", 1), crlf, "every other byte must be the CRLF original");
        assert!(!after.split("\r\n").any(|line| line.contains('\n')), "no line ending changed to bare LF");
    }

    #[test]
    fn two_adds_from_two_threads_keep_both_tasks() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, "# Tasks\n\n## Backlog\n");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let first = project.clone();
        let second = project.clone();
        let one = {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                add(&first, "Backlog", "First task", &AddOptions::default())
            })
        };
        let two = {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                add(&second, "Backlog", "Second task", &AddOptions::default())
            })
        };
        barrier.wait();
        one.join().unwrap().unwrap();
        two.join().unwrap().unwrap();
        let after = read_tasks(&project);
        assert!(after.contains("- [ ] First task") && after.contains("- [ ] Second task"), "{after}");
        assert_eq!(after.matches("- [ ]").count(), 2, "no update may be lost: {after}");
    }

    #[test]
    fn a_write_reads_again_inside_the_lock_so_an_external_edit_is_not_overwritten() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, "# Tasks\n\n## Backlog\n");
        // What a caller could have read before taking the lock.
        let baseline = read_tasks(&project);
        // An editor does not take `project.lock()`, so this lands in between.
        write_tasks(&project, &format!("{baseline}- [ ] Typed by hand\n"));
        add(&project, "Backlog", "From the command", &AddOptions::default()).unwrap();
        let after = read_tasks(&project);
        assert!(after.contains("- [ ] Typed by hand"), "the external edit must survive: {after}");
        assert!(after.contains("- [ ] From the command"), "{after}");
    }

    #[test]
    fn a_project_without_a_registry_keeps_every_list_shared_and_hp_task_usable() {
        let (_home, project) = temp_project("demo");
        assert!(!project.state_dir().join("lanes.json").exists());
        write_tasks(&project, DIRTY);
        // No registry: lane-looking headings are ordinary shared lists,
        // printed whole by `compact`, exactly as before commit 5.
        let digest = compact(&read_tasks(&project));
        assert!(digest.contains("## 抢修/Backlog") && digest.contains("- [ ] Rotate the leaked signing key (me)"), "{digest}");
        add(&project, "Backlog", "No lane task", &AddOptions::default()).unwrap();
        let after = read_tasks(&project);
        let tasks = parse(&after);
        assert!(tasks.iter().any(|task| task.title == "No lane task" && task.lane.is_none()));
        let error = add(&project, "Backlog", "Bad lane", &AddOptions { lane: Some("fix"), ..Default::default() }).unwrap_err().to_string();
        assert!(error.contains("no `.state/lanes.json`"), "{error}");
        assert!(!project.state_dir().join("lanes.json").exists(), "hp task must not create a registry");
    }

    #[test]
    fn add_writes_another_lane_only_when_the_lane_is_explicit_and_move_done_guard_it() {
        let (_home, project) = temp_project("demo");
        two_lanes(&project);
        write_tasks(&project, "# Tasks\n\n## Backlog\n- [ ] Shared task\n");
        add(&project, "Backlog", "Books task", &AddOptions { lane: Some("books"), ..Default::default() }).unwrap();
        let after = read_tasks(&project);
        assert!(after.contains("## 收藏/Backlog\n- [ ] Books task"), "{after}");
        let tasks = parse_with(&after, Some(&two_lanes(&project)));
        let books = tasks.iter().find(|task| task.title == "Books task").unwrap();
        assert_eq!((books.lane.as_deref(), books.list.as_str()), (Some("c-2"), "收藏/Backlog"));
        // A list that names a lane without --lane is refused rather than
        // quietly writing another lane's section.
        let error = add(&project, "收藏/Other", "Bad", &AddOptions::default()).unwrap_err().to_string();
        assert!(error.contains("--lane"), "{error}");
        // Moving/ticking another lane's task is refused for c-1's coordinator.
        let error = move_task(&project, "Books task", "Backlog", Some("c-1")).unwrap_err().to_string();
        assert!(error.contains("belongs to lane"), "{error}");
        assert!(done(&project, "Books task", Some("c-1")).unwrap_err().to_string().contains("belongs to lane"));
        // The owning lane may move it to a shared list.
        move_task(&project, "Books task", "Backlog", Some("c-2")).unwrap();
        assert!(!read_tasks(&project).contains("## 收藏/Backlog\n- [ ] Books task"));
    }

    #[test]
    fn from_task_finds_a_task_under_a_lane_heading() {
        let (_home, project) = temp_project("demo");
        let registry = two_lanes(&project);
        let text = "# Tasks\n\n## 抢修/Backlog\n- [ ] Rotate the leaked signing key (me)\n  Key id 42.\n";
        let found = find_in(text, "Rotate the leaked signing key", Some(&registry), Some("c-1")).unwrap();
        assert_eq!((found.lane.as_deref(), found.list.as_str()), (Some("c-1"), "抢修/Backlog"));
        let brief = delegated_from(&found, "Do it.\n");
        assert!(brief.contains("Key id 42."), "{brief}");
        // The old global path still works for unique and lane headings.
        assert!(delegated(text, "rotate the leaked SIGNING key", "Do it.\n").unwrap().contains("Key id 42."));
    }

    // ------------------------------------------------------------ tidy

    /// The shape law's TASKS.md was found in: `hp task delete` empties a list
    /// and leaves its blank lines behind, and no command may touch them.
    const LAW: &str = "# Tasks\n\n## Backlog\n\n\n\n- [x] A\n";

    #[test]
    fn tidy_removes_the_blank_lines_left_under_a_heading_and_nothing_else() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, LAW);
        let before = parse(LAW);
        let message = tidy(&project, false, false).unwrap();
        assert_eq!(message, "tidied \"demo\": removed 3 blank line(s) under \"## Backlog\"; nothing else changed");
        let after = read_tasks(&project);
        assert_eq!(after, "# Tasks\n\n## Backlog\n- [x] A\n");
        // The tasks are the same tasks: nothing but blank lines moved.
        assert_eq!(parse(&after), before);
        // A second run finds nothing and writes nothing.
        assert_eq!(tidy(&project, false, false).unwrap(), "TASKS.md is already tidy; nothing was changed");
        assert_eq!(read_tasks(&project), after);
    }

    #[test]
    fn tidy_trims_the_header_the_section_tails_and_the_end_of_the_file() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, "# Tasks\n\n\n\n## Backlog\n- [ ] A\n\n\n## Later\n- [ ] B\n\n\n");
        let message = tidy(&project, false, false).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [ ] A\n\n## Later\n- [ ] B\n");
        assert!(message.contains("removed 2 blank line(s) under \"# Tasks\""), "{message}");
        assert!(message.contains("removed 1 blank line(s) before \"## Later\""), "{message}");
        assert!(message.contains("removed 2 blank line(s) at the end of the file"), "{message}");
        assert!(message.contains("tidied \"demo\": removed 5 blank line(s); nothing else changed"), "{message}");
    }

    #[test]
    fn tidy_keeps_blank_lines_that_are_part_of_a_task_s_notes() {
        let (_home, project) = temp_project("demo");
        let text = "# Tasks\n\n## Backlog\n- [ ] A\n  first\n\n  second\n\n\n## Later\n- [ ] B\n";
        write_tasks(&project, text);
        let before = parse(text).remove(0).description;
        tidy(&project, false, false).unwrap();
        let after = read_tasks(&project);
        // The note's own blank line stays; the two blanks after it are the
        // section's tail and become one.
        assert!(after.contains("- [ ] A\n  first\n\n  second\n\n## Later"), "{after:?}");
        assert_eq!(parse(&after).remove(0).description, before);
    }

    #[test]
    fn tidy_with_prune_empty_removes_a_section_and_keeps_one_blank_line_between_its_neighbours() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, "# Tasks\n\n## Backlog\n- [ ] A\n## Empty\n\n\n## Later\n- [ ] B\n");
        let message = tidy(&project, false, true).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [ ] A\n\n## Later\n- [ ] B\n");
        assert!(message.contains("removed empty section \"## Empty\""), "{message}");
        assert!(parse(&read_tasks(&project)).iter().all(|task| task.list != "Empty"), "no task may be invented");
    }

    /// `# Tasks\n\n## Backlog\n` is the file `hp new` writes and `hp task add`
    /// rebuilds. It is the house's own skeleton, not litter: default `tidy`
    /// leaves it byte for byte, so it never fights the command that put it
    /// there.
    #[test]
    fn tidy_leaves_the_house_skeleton_and_its_empty_backlog_alone() {
        let (_home, project) = temp_project("demo");
        let template = crate::project::TASKS_TEMPLATE;
        write_tasks(&project, template);
        assert!(untidiness(template, false).is_empty(), "{:?}", untidiness(template, false));
        assert_eq!(tidy(&project, false, false).unwrap(), "TASKS.md is already tidy; nothing was changed");
        assert_eq!(read_tasks(&project).as_bytes(), template.as_bytes());
        // `doctor` reads the same function with pruning off: the skeleton is tidy.
        assert!(untidiness(template, false).is_empty());
    }

    #[test]
    fn tidy_dry_run_with_prune_empty_names_the_section_and_writes_nothing() {
        let (_home, project) = temp_project("demo");
        let template = crate::project::TASKS_TEMPLATE;
        write_tasks(&project, template);
        let path = project.dir().join("TASKS.md");
        let before = std::fs::read(&path).unwrap();
        let message = tidy(&project, true, true).unwrap();
        assert_eq!(message.lines().next().unwrap(), "line 2-3: empty section \"## Backlog\"");
        assert!(message.contains("--dry-run"), "{message}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // Default `tidy` (no pruning) has nothing to say about the same file.
        assert_eq!(tidy(&project, true, false).unwrap(), "TASKS.md is already tidy; nothing was changed");
    }

    #[test]
    fn tidy_prune_empty_removes_the_backlog_and_add_puts_it_back() {
        let (_home, project) = temp_project("demo");
        let template = crate::project::TASKS_TEMPLATE;
        write_tasks(&project, template);
        let message = tidy(&project, false, true).unwrap();
        assert!(message.contains("removed empty section \"## Backlog\""), "{message}");
        assert!(!message.contains("end of the file"), "the heading took its blank line: {message}");
        assert_eq!(read_tasks(&project), "# Tasks\n");
        // `hp task add` owns that heading: it comes back, one blank line and all.
        add(&project, "Backlog", "After the prune", &AddOptions::default()).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [ ] After the prune\n");
    }

    #[test]
    fn tidy_dry_run_names_the_lines_and_writes_nothing() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, LAW);
        let path = project.dir().join("TASKS.md");
        let before = std::fs::read(&path).unwrap();
        let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
        let message = tidy(&project, true, false).unwrap();
        assert_eq!(message.lines().next().unwrap(), "line 4-6: 3 blank line(s) under \"## Backlog\"");
        assert!(message.contains("--dry-run"), "{message}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), stamp);
    }

    #[test]
    fn tidy_keeps_the_crlf_line_ending() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, "# Tasks\r\n\r\n## Backlog\r\n\r\n\r\n- [ ] A\r\n");
        tidy(&project, false, false).unwrap();
        let after = read_tasks(&project);
        assert_eq!(after, "# Tasks\r\n\r\n## Backlog\r\n- [ ] A\r\n");
        assert!(!after.split("\r\n").any(|line| line.contains('\n')), "{after:?}");
    }

    #[test]
    fn tidy_leaves_a_tidy_file_alone_and_puts_the_header_s_blank_line_back() {
        let (_home, project) = temp_project("demo");
        let tidy_text = "# Tasks\n\n## Backlog\n- [ ] A\n\n## Later\n- [ ] B\n";
        write_tasks(&project, tidy_text);
        assert!(untidiness(tidy_text, false).is_empty(), "{:?}", untidiness(tidy_text, false));
        assert_eq!(tidy(&project, false, false).unwrap(), "TASKS.md is already tidy; nothing was changed");
        assert_eq!(read_tasks(&project), tidy_text);
        // `# Tasks` sits straight on its list: that one blank line comes back.
        write_tasks(&project, "# Tasks\n## Backlog\n- [ ] A\n");
        let message = tidy(&project, false, false).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [ ] A\n");
        assert!(message.contains("added the blank line after \"# Tasks\""), "{message}");
        // And the file it wrote keeps every other command working on it.
        add(&project, "Backlog", "After the tidy", &AddOptions::default()).unwrap();
        done(&project, "After the tidy", Some("c-1")).unwrap();
        delete(&project, "A", None).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [x] After the tidy\n");
    }

    #[test]
    fn untidiness_names_each_place_in_file_order() {
        let found = untidiness("# Tasks\n\n\n## Backlog\n- [ ] A\n\n\n## Later\n- [ ] B\n", false);
        let places: Vec<String> = found.iter().map(Finding::summary).collect();
        assert_eq!(places, ["1 blank line(s) under \"# Tasks\"", "1 blank line(s) before \"## Later\""]);
        // The run's first blank line stays, so the reported line is the one
        // that goes: the second blank of each pair.
        assert_eq!((found[0].line, found[0].last), (3, 3));
        assert_eq!((found[1].line, found[1].last), (7, 7));
    }

    #[test]
    fn untidiness_reports_an_empty_section_only_when_pruning() {
        let text = "# Tasks\n\n## Backlog\n- [ ] A\n\n## Old\n## Later\n- [ ] B\n";
        // The empty heading is the caller's business, never `doctor`'s.
        assert!(untidiness(text, false).is_empty(), "{:?}", untidiness(text, false));
        let found = untidiness(text, true);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].summary(), "empty section \"## Old\"");
        assert_eq!((found[0].line, found[0].last), (6, 6));
        // The shared fixture's one stale area is that same empty section: its
        // notes, comments and headings are all already tidy.
        let places: Vec<String> = untidiness(DIRTY, true).iter().map(Finding::summary).collect();
        assert_eq!(places, ["empty section \"## 抢修/Doing\""]);
    }

    #[test]
    fn rename_lane_headings_rewrites_old_label_and_preserves_other_sections() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(root.path(), "demo", vec![]).unwrap();
        let initial = "# Tasks\n\n## Backlog\n- [ ] Shared\n\n## 抢修/Backlog <!-- keep -->\n- [ ] Hotfix A\n\n## 抢修/Doing\n- [ ] Hotfix B\n\n## 收藏/Backlog\n- [ ] Other lane\n";
        write_tasks(&project, initial);

        let mut reg = crate::lanes::Registry::for_project(&project);
        let fix_id = reg.create("fix", "抢修").id.clone();
        reg.create("books", "收藏");
        let rewritten = rename_lane_headings_locked(&project, &reg, &fix_id, "应急", "fix").unwrap();
        assert_eq!(rewritten, 2);
        let after = read_tasks(&project);
        assert!(after.contains("## 应急/Backlog <!-- keep -->\n"), "{after}");
        assert!(after.contains("## 应急/Doing\n"), "{after}");
        assert!(after.contains("## Backlog\n- [ ] Shared\n"), "{after}");
        assert!(after.contains("## 收藏/Backlog\n- [ ] Other lane\n"), "{after}");
        assert!(!after.contains("## 抢修/"), "{after}");
    }

    #[test]
    fn rename_lane_headings_respects_heading_owner_on_colliding_name_or_label() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(root.path(), "demo", vec![]).unwrap();
        let mut reg = crate::lanes::Registry::for_project(&project);
        // Lane A has name "books", label "A"; Lane B has name "other", label "books".
        // `heading_owner` gives `## books/Doing` to Lane A (name beats label).
        let _a_id = reg.create("books", "A").id.clone();
        let b_id = reg.create("other", "books").id.clone();

        let initial = "# Tasks\n\n## books/Doing\n- [ ] Owned by A\n\n## other/Backlog\n- [ ] Owned by B\n";
        write_tasks(&project, initial);

        // Renaming Lane B's label from "books" to "renamed-b" must NOT hijack Lane A's `## books/Doing`.
        let rewritten = rename_lane_headings_locked(&project, &reg, &b_id, "renamed-b", "other").unwrap();
        assert_eq!(rewritten, 0);
        let after = read_tasks(&project);
        assert!(after.contains("## books/Doing\n"), "{after}");
        assert!(after.contains("## other/Backlog\n"), "{after}");
    }

    #[test]
    fn compact_preserves_prose_lines_in_all_done_section() {
        let md = "# Tasks\n\n## Notes\nKeep this explanation.\n### Details\n- [x] Done task\n\n## Pure Done\n- [x] Finished\n\n## Backlog\n- [ ] Open\n";
        let slim = compact(md);
        assert!(slim.contains("## Notes\nKeep this explanation.\n### Details\n_1 done hidden_"), "{slim}");
        assert!(slim.contains("## Pure Done (all done, 1)\n\n## Backlog"), "{slim}");
    }

    #[test]
    fn task_notes_set_append_clear_and_lane_guard() {
        let (_home, project) = temp_project("demo");
        crate::lanes::Registry::ensure_written(&project).unwrap();
        let mut reg = crate::lanes::Registry::load(&project).unwrap();
        reg.create("books", "收藏");
        reg.save(&project).unwrap();
        write_tasks(
            &project,
            "# Tasks\n\n## Backlog\n- [ ] Shared task\n\n## 收藏/Backlog\n- [ ] Book task\n  old note\n",
        );

        // Set notes on a shared task.
        let msg = notes(&project, "Shared task", NotesChange::Set("first\\nsecond"), Some("c-1")).unwrap();
        assert!(msg.contains("updated notes"), "{msg}");
        assert!(read_tasks(&project).contains("- [ ] Shared task\n  first\n  second\n"), "{}", read_tasks(&project));

        // Append notes on the same task.
        notes(&project, "Shared task", NotesChange::Append("third"), Some("c-1")).unwrap();
        assert!(
            read_tasks(&project).contains("- [ ] Shared task\n  first\n  second\n  third\n"),
            "{}",
            read_tasks(&project)
        );

        // Clear notes.
        notes(&project, "Shared task", NotesChange::Clear, Some("c-1")).unwrap();
        assert!(!read_tasks(&project).contains("  first"), "{}", read_tasks(&project));
        assert!(read_tasks(&project).contains("- [ ] Shared task\n"), "{}", read_tasks(&project));

        // Cross-lane guard: c-1 cannot edit c-2's task, c-2 can.
        assert!(notes(&project, "Book task", NotesChange::Append("nope"), Some("c-1")).is_err());
        notes(&project, "Book task", NotesChange::Set("new note"), Some("c-2")).unwrap();
        assert!(read_tasks(&project).contains("- [ ] Book task\n  new note\n"), "{}", read_tasks(&project));

        // Checkbox inside notes is refused.
        assert!(notes(&project, "Shared task", NotesChange::Set("- [ ] nested"), Some("c-1")).is_err());

        // Escaped blank-only `--set` is rejected; trailing blank lines are stripped.
        assert!(notes(&project, "Shared task", NotesChange::Set("\\n\\n"), Some("c-1")).is_err());
        notes(&project, "Shared task", NotesChange::Set("\\nkept\\n\\n"), Some("c-1")).unwrap();
        assert!(read_tasks(&project).contains("- [ ] Shared task\n  kept\n\n## 收藏/Backlog"), "{}", read_tasks(&project));

        // Verbatim notes preserve literal `\n` and strip trailing blank lines.
        notes(&project, "Shared task", NotesChange::SetVerbatim("literal \\n stays\nsecond line\n\n"), Some("c-1")).unwrap();
        assert!(
            read_tasks(&project).contains("- [ ] Shared task\n  literal \\n stays\n  second line\n\n## 收藏/Backlog"),
            "{}",
            read_tasks(&project)
        );
    }

    #[test]
    fn task_add_notes_expands_newlines_strips_trailing_blanks_and_rejects_checkboxes() {
        let (_home, project) = temp_project("demo");
        write_tasks(&project, "# Tasks\n\n## Backlog\n");

        // Checkbox injection via `task add --notes` is rejected.
        assert!(add(&project, "Backlog", "Bad task", &AddOptions { owner: None, lane: None, notes: Some("ok\\n- [ ] injected") }).is_err());

        // Literal `\n` expands and trailing blank lines are stripped.
        add(&project, "Backlog", "Good task", &AddOptions { owner: None, lane: None, notes: Some("line 1\\nline 2\\n\\n") }).unwrap();
        assert_eq!(read_tasks(&project), "# Tasks\n\n## Backlog\n- [ ] Good task\n  line 1\n  line 2\n");
    }

    #[test]
    fn compact_budgeted_caps_large_tasks_md_to_budget_with_hint() {
        let small = "# Tasks\n\n## Backlog\n- [ ] Small item\n";
        assert_eq!(compact_budgeted(small, "demo", CONTEXT_TASKS_BUDGET_BYTES), compact(small));

        let mut large = String::from("# Tasks\n\n## Backlog\n");
        for i in 0..300 {
            large.push_str(&format!("- [ ] Task number {i:03} with enough text to easily exceed sixteen kilobytes of output\n"));
        }
        let budgeted = compact_budgeted(&large, "demo", CONTEXT_TASKS_BUDGET_BYTES);
        assert!(budgeted.len() <= CONTEXT_TASKS_BUDGET_BYTES, "len={}", budgeted.len());
        assert!(
            budgeted.contains("more in TASKS.md (use hp context demo --full)_"),
            "{budgeted}"
        );
        // Full compact digest keeps every task.
        let full = compact_all(&large);
        assert!(full.contains("Task number 299"));
    }
}
