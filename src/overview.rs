//! The text overview, and how commands without a slug find their project.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::core::{Core, Pane};
use crate::paths::Ctx;
use crate::profiles;
use crate::project::{self, Project};
use crate::thread::{self, Group};
use crate::threads::{self, Row};

/// Where this command runs, in core's terms: the terminal it sits in
/// (`HC_TERMINAL_ID`) and that terminal's pane among the live panes of this
/// session (`HC_SESSION`, empty for the default core). `None` outside a core
/// terminal — the ticker, the app, a test — or when the session lists no such
/// terminal any more, which is the same answer Herdr 1's variables gave by not
/// being set at all.
fn here(ctx: &Ctx) -> Option<(Pane, Vec<Pane>)> {
    let terminal = ctx.env.this_terminal()?;
    let herdr = Core::new(ctx.env.hc_bin(), ctx.env.this_session(), ctx.runner);
    let panes = herdr.pane_list().ok()?;
    let mine = panes.iter().find(|pane| pane.terminal_id == terminal)?.clone();
    Some((mine, panes))
}

/// The project the pane a command runs in belongs to, without asking.
///
/// This is the one place the port's identity question is answered
/// (t-0040): herdr-core sets neither `HERDR_PANE_ID` nor `HERDR_WORKSPACE_ID`
/// nor `HERDR_SOCKET_PATH`, so every lookup that read them answered `None` and
/// `overview` silently printed the first project by name. Two answers, most
/// precise first:
///
/// 1. the `hp_project` label this binary writes on the panes it starts and
///    reports ([`crate::labels::report_pane`]); it survives a working directory
///    that drifted to `~`, which is exactly where a coordinator usually sits;
/// 2. the Space the pane is in — in core a Space is the set of terminals
///    carrying the same `hp_ws` label — resolved by where its panes work and,
///    failing that, by the ids the projects recorded.
///
/// `None` when neither answers, and never "the first project": an unknown
/// pane must leave `overview` on its picker and `thread audit` on all projects.
/// A pane that is neither a project's nor a thread's (a shell opened in `~`, a
/// terminal of another session) is such a case.
pub fn resolve_slug_quiet(ctx: &Ctx) -> Option<String> {
    let (mine, panes) = here(ctx)?;
    labelled(ctx, &mine).or_else(|| project_for_space(ctx, &panes, &mine))
}

/// The project a pane's `hp_project` label names, when that project is still
/// there. A label naming a deleted project is no answer.
fn labelled(ctx: &Ctx, pane: &Pane) -> Option<String> {
    let slug = pane.tokens.get(crate::labels::PROJECT_TOKEN)?.clone();
    Project::load(&ctx.root, &slug).ok().map(|p| p.slug)
}

/// The project a Space belongs to, only among projects recorded in the same
/// session (space ids repeat across sessions). First by where the Space's
/// panes work (the reader's own pane first): in the project folder or in an
/// open thread's worktree. Recorded ids go stale when a coordinator is
/// reopened or started elsewhere, so they come second: the coordinator's
/// Space, a live coordinator's, or an open local thread's.
fn project_for_space(ctx: &Ctx, panes: &[Pane], mine: &Pane) -> Option<String> {
    let workspace_id = mine.workspace_id.as_str();
    if workspace_id.is_empty() {
        return None;
    }
    let session = crate::core::session_key(ctx.env.this_session());
    let projects: Vec<(Project, crate::project::Coordinator)> = project::list_slugs(&ctx.root)
        .into_iter()
        .filter_map(|slug| Project::load(&ctx.root, &slug).ok())
        .filter_map(|p| p.coordinator().filter(|r| crate::core::session_key(&r.socket) == session).map(|r| (p, r)))
        .collect();
    if projects.is_empty() {
        return None;
    }
    let mut members: Vec<&Pane> = panes.iter().filter(|pane| pane.workspace_id == workspace_id).collect();
    members.sort_by_key(|pane| pane.terminal_id != mine.terminal_id);
    let open_threads = |project: &Project| thread::list(project).into_iter().filter(|t| t.status != thread::Status::Resolved).collect::<Vec<_>>();
    for pane in members {
        for dir in [&pane.foreground_cwd, &pane.cwd].into_iter().filter(|d| !d.is_empty()) {
            let dir = Path::new(dir);
            let found = projects.iter().find(|(project, record)| {
                let home = if record.cwd.is_empty() { project.canonical_dir() } else { PathBuf::from(&record.cwd) };
                dir.starts_with(&home) || open_threads(project).iter().any(|t| t.kind == thread::Kind::Worktree && !t.worktree_path.is_empty() && dir.starts_with(canonical(&t.worktree_path)))
            });
            if let Some((project, _)) = found {
                return Some(project.slug.clone());
            }
        }
    }
    projects
        .iter()
        .find(|(project, record)| {
            record.workspace_id == workspace_id
                || crate::coordinator::live(project).iter().any(|c| c.workspace_id == workspace_id)
                || open_threads(project).iter().any(|t| t.workspace_id == workspace_id)
        })
        .map(|(project, _)| project.slug.clone())
}

/// The path with symlinks resolved when it exists (herdr reports physical
/// working directories).
fn canonical(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    Slug(String),
    /// Nothing resolved and there is no terminal to ask on.
    All,
}

/// An explicit slug, else the project of the terminal this command runs in,
/// else a numbered picker when `interactive` and on a terminal, else every project.
pub fn resolve_slug_with(ctx: &Ctx, slug: Option<&str>, interactive: bool) -> Result<Resolved> {
    if let Some(slug) = slug {
        project::validate_slug(slug)?;
        return Ok(Resolved::Slug(slug.to_string()));
    }
    if let Some(slug) = resolve_slug_quiet(ctx) {
        return Ok(Resolved::Slug(slug));
    }
    if interactive && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return pick(ctx).map(Resolved::Slug);
    }
    Ok(Resolved::All)
}

/// An explicit slug, else the project of the terminal this command runs in,
/// else a numbered picker when on a terminal, else every project.
#[cfg(test)]
pub fn resolve_slug(ctx: &Ctx, slug: Option<&str>) -> Result<Resolved> {
    resolve_slug_with(ctx, slug, true)
}

/// Every project in the root, in listing order.
fn visible_slugs(ctx: &Ctx) -> Vec<String> {
    project::list_slugs(&ctx.root)
}

/// Is this project **in use**? A project has no state of its own: it is either
/// in use or deleted, and "not needed for now" is a closed Space and no
/// coordinator. So the question this view asks is the only one left: is
/// somebody working in it, or is a thread of it still open or starting? Every
/// other project is left out of `overview` and `hp overview --all` is how you
/// see it, exactly as `ls -a` shows what a plain `ls` does not.
fn in_use(ctx: &Ctx, project: &Project) -> bool {
    let open = thread::list(project).iter().any(|t| matches!(t.status, thread::Status::Open | thread::Status::Starting));
    open || coordinator_running(ctx, project)
}

/// A live coordinator: the ticker's own list of coordinator panes
/// (`.state/coordinators.json`, one per lane, written every 5 s), else the
/// pane the project's record names — asked about in the session that record
/// names, so a coordinator in another core session still counts, and asked
/// only when the ticker's file says nothing (a stopped ticker, a root the
/// ticker never saw). A terminal that is alive but reports no status is a
/// shell left behind, not a coordinator (t-0055), so it does not count.
fn coordinator_running(ctx: &Ctx, project: &Project) -> bool {
    if !crate::coordinator::live(project).is_empty() {
        return true;
    }
    let Some(record) = project.coordinator().filter(|r| !r.pane_id.is_empty()) else {
        return false;
    };
    let herdr = Core::new(ctx.env.hc_bin(), &record.socket, ctx.runner);
    herdr.terminal_fate(&record.pane_id).is_ok_and(|terminal| terminal.live() && terminal.reported)
}

/// The numbered project picker.
pub fn pick(ctx: &Ctx) -> Result<String> {
    let slugs = visible_slugs(ctx);
    match slugs.len() {
        0 => bail!("there are no projects in {}", ctx.root.display()),
        1 => return Ok(slugs[0].clone()),
        _ => {}
    }
    for (index, slug) in slugs.iter().enumerate() {
        println!("  {}. {slug}", index + 1);
    }
    print!("Project number: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let choice: usize = line.trim().parse().unwrap_or(0);
    match slugs.get(choice.wrapping_sub(1)) {
        Some(slug) => Ok(slug.clone()),
        None => bail!("no project number {}", line.trim()),
    }
}

/// Threads grouped by state, in the one display order.
pub fn render(project: &Project, rows: &[Row]) -> String {
    // A closed lane leaves every view (§9): its rows — resolved ones included,
    // since a close requires every thread resolved — are not printed. Without
    // a registry `thread_visible` is always true, so nothing changes there.
    let rows: Vec<&Row> = rows.iter().filter(|r| crate::lanes::thread_visible(project, &r.thread.lane)).collect();
    let mut out = String::new();
    let _ = writeln!(out, "{}", project.slug);
    if rows.is_empty() {
        let _ = writeln!(out, "\n  no threads yet");
    }
    for group in Group::DISPLAY_ORDER {
        let members: Vec<&Row> = rows.iter().copied().filter(|r| r.group == group).collect();
        if members.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{} ({})", group.label(), members.len());
        for row in members {
            let t = &row.thread;
            let place = if !t.branch.is_empty() {
                t.branch.clone()
            } else if matches!(t.kind, thread::Kind::Local) {
                "local".to_string()
            } else {
                "-".to_string()
            };
            let _ = writeln!(out, "  {}  {}  [{}]  {}", t.id, t.title, row.note, place);
            if group == Group::WaitingOnYou && !t.pane_id.is_empty() && row.note != "pane closed" {
                let _ = writeln!(out, "          needs you in pane {}", t.pane_id);
            }
        }
    }
    out
}

/// Which projects this call reads. A project named outright is printed whether
/// or not anything runs in it: asking for it is the answer. `--all` and
/// `--needs-you` are about **every** project, so neither is narrowed by the
/// pane a person happens to run the command in (t-0069: `--all` used to be
/// dropped whenever the pane named a project, so `hp overview --all` inside a
/// project printed that one project).
fn chosen_slugs(ctx: &Ctx, slug: Option<&str>, all: bool, needs_you: bool, interactive: bool) -> Result<Vec<String>> {
    if slug.is_none() && (all || needs_you) {
        return Ok(visible_slugs(ctx));
    }
    Ok(match resolve_slug_with(ctx, slug, interactive)? {
        Resolved::Slug(slug) => vec![slug],
        Resolved::All => visible_slugs(ctx).into_iter().filter(|slug| Project::load(&ctx.root, slug).is_ok_and(|p| in_use(ctx, &p))).collect(),
    })
}

const SUMMARY_CHARS: usize = 120;

/// One line, at most [`SUMMARY_CHARS`] characters: an inbox writer may pour a
/// paragraph into `summary` (a session loss does), and this screen is for
/// scanning. The whole text stays in `hp context <slug> --peek`.
fn cut(summary: &str) -> String {
    let summary = summary.trim();
    if summary.chars().count() <= SUMMARY_CHARS {
        return summary.to_string();
    }
    format!("{}…", summary.chars().take(SUMMARY_CHARS).collect::<String>())
}

/// `hp overview --needs-you`: one line per thread that waits on a person — with
/// the project it belongs to, its title and how long it has waited — and each
/// project's unhandled inbox items underneath. A project that is **not in use**
/// ([`in_use`]: no live coordinator, no open or starting thread — a closed
/// Space) contributes no inbox lines: its stale items never nag here, and stay
/// reachable through `hp overview <slug>`, `hp inbox list`, `hp context <slug>
/// --peek` and `hp overview --all` (t-0229). A waiting thread always implies a
/// project in use, so thread lines are never filtered. **Read only**: nothing
/// is marked seen (that is `context`, which writes), no record is touched, and
/// no project is opened. `nothing needs you` when every project is quiet.
///
/// One session view serves every project that lives in the same core session,
/// so ten projects cost two `hc` calls, not twenty. The view is taken from the
/// first project of that session that can be listed — a project with a
/// coordinator record, normally — and every project of the session borrows it:
/// they are the same terminals, and asking per project would repeat the same
/// two calls ten times over.
pub fn needs_you_text(ctx: &Ctx, slugs: &[String]) -> Result<String> {
    let now = jiff::Timestamp::now();
    let projects: Vec<Project> = slugs.iter().map(|slug| Project::load(&ctx.root, slug)).collect::<Result<Vec<_>>>()?;
    let mut sessions = threads::SessionCache::new();
    // (slug, the line without its slug column)
    let mut lines: Vec<(String, String)> = Vec::new();
    let mut details: Vec<(usize, String)> = Vec::new();
    for project in &projects {
        let slug = &project.slug;
        let view = sessions.for_project(ctx, project);
        let rows = threads::rows_with_view(project, view);
        let mut waiting: Vec<Row> = rows
            .into_iter()
            .filter(|row| crate::labels::needs_you(row.group))
            .filter(|row| crate::lanes::thread_visible(project, &row.thread.lane))
            .collect();
        waiting.sort_by_key(|row| (row.group.rank(), row.thread.id.clone()));
        for row in &waiting {
            let t = &row.thread;
            let waited = if !t.last_state_change.is_empty() { &t.last_state_change } else { &t.created };
            let age = crate::audit::duration_text(crate::thread::seconds_since(waited, now));
            lines.push((slug.clone(), format!("{}  [{} · {}]  {}  ({})", t.id, row.group.label(), age, t.title, row.note)));
        }
        let items = crate::inbox::unhandled(project);
        if items.is_empty() || !in_use(ctx, project) {
            continue;
        }
        let oldest = crate::thread::seconds_since(&items[0].created, now);
        lines.push((slug.clone(), format!("inbox  {} unhandled · oldest {}", items.len(), crate::audit::duration_text(oldest))));
        for item in &items {
            details.push((lines.len() - 1, format!("- {}  [{}]  {}", item.id, item.kind, cut(&item.summary))));
        }
    }
    if lines.is_empty() {
        return Ok("nothing needs you\n".to_string());
    }
    let width = slugs.iter().map(|slug| slug.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for (index, (slug, rest)) in lines.iter().enumerate() {
        let _ = writeln!(out, "{slug:<width$}  {rest}");
        for (_, detail) in details.iter().filter(|(after, _)| *after == index) {
            let _ = writeln!(out, "{}  {detail}", " ".repeat(width));
        }
    }
    Ok(out)
}

fn live_coordinator_agent<'a>(
    agents: &'a [crate::core::Agent],
    slug: &str,
    lane_id: &str,
    live: Option<&crate::coordinator::LivePane>,
) -> Option<&'a crate::core::Agent> {
    if let Some(pane_id) = live.map(|c| c.pane_id.as_str()).filter(|id| !id.is_empty())
        && let Some(agent) = agents.iter().find(|a| a.pane_id == pane_id)
    {
        return Some(agent);
    }
    agents
        .iter()
        .filter(|a| {
            a.tokens.get(crate::labels::PROJECT_TOKEN).map(String::as_str) == Some(slug)
                && a.tokens.get(crate::lanes::TOKEN).map(String::as_str) == Some(lane_id)
                && !matches!(
                    a.tokens.get(crate::core::L_ROLE).map(String::as_str),
                    Some("shell") | Some(crate::labels::THREAD_ROLE)
                )
        })
        .max_by_key(|a| a.state_change_seq)
}

/// When this live coordinator last reported `Waiting for you` in its own pane
/// and is not working right now: the progress record's `reported_at`, in epoch
/// seconds. The report is `hp report`'s, so it has to be bound to the same
/// socket, pane and terminal: a record from before a restart, or one left
/// behind by a closed lane, never counts. Only the timestamp is published; the
/// activity text itself stays on disk.
fn coordinator_waiting_since(
    root: &Path,
    socket: &str,
    agents: &[crate::core::Agent],
    slug: &str,
    lane_id: &str,
    live: Option<&crate::coordinator::LivePane>,
) -> Option<i64> {
    let agent = live_coordinator_agent(agents, slug, lane_id, live)?;
    if agent.agent_status == "working" {
        return None;
    }
    if agent.agent_status.is_empty() && live.is_some_and(|c| c.pane_id == agent.pane_id && c.agent_status == "working") {
        return None;
    }
    let record = crate::progress::self_report(root, socket, &agent.pane_id, &agent.terminal_id)?;
    record.waiting().then_some(record.reported_at)
}

/// Model profile metadata resolved for a lane or thread entry in `hp overview --json`.
#[derive(Debug, Default, serde::Serialize)]
struct ResolvedProfile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    profile: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    harness: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    model: String,
}

impl ResolvedProfile {
    fn insert_into(&self, target: &mut serde_json::Value) {
        if let Some(obj) = target.as_object_mut() {
            if !self.profile.is_empty() {
                obj.insert("profile".to_string(), serde_json::json!(self.profile));
            }
            if !self.harness.is_empty() {
                obj.insert("harness".to_string(), serde_json::json!(self.harness));
            }
            if !self.model.is_empty() {
                obj.insert("model".to_string(), serde_json::json!(self.model));
            }
        }
    }
}

/// A model id may include a provider prefix. Exclude explicit paths
/// and URLs even if they pass launch argument validation.
fn valid_model_id(model: &str) -> bool {
    !model.is_empty()
        && !model.starts_with('/')
        && !model.starts_with("file:")
        && !model.contains("://")
        && !model.split('/').any(|part| matches!(part, "." | ".."))
}

/// Resolve a profile name (with an optional fallback harness kind) against
/// `profiles::Config` into canonical `(profile, harness, model)` metadata.
fn resolve_profile_meta(
    config: Option<&profiles::Config>,
    profile_name: &str,
    fallback_harness: &str,
) -> ResolvedProfile {
    let name = if profiles::validate_name(profile_name).is_ok() { profile_name } else { "" };
    let fallback = crate::agents::canonical_kind(fallback_harness);
    if name.is_empty() {
        return ResolvedProfile {
            profile: String::new(),
            harness: fallback.to_string(),
            model: String::new(),
        };
    }
    if let Some(profile) = config.and_then(|c| c.get(name)) {
        let entry = profile.entry;
        let harness = if !entry.agent.is_empty() {
            crate::agents::canonical_kind(&entry.agent).to_string()
        } else {
            fallback.to_string()
        };
        let model = if valid_model_id(&entry.model) { entry.model } else { String::new() };
        return ResolvedProfile {
            profile: name.to_string(),
            harness,
            model,
        };
    }
    let harness = if crate::agents::is_kind(name) {
        crate::agents::canonical_kind(name).to_string()
    } else {
        fallback.to_string()
    };
    ResolvedProfile {
        profile: name.to_string(),
        harness,
        model: String::new(),
    }
}

/// A saved default and its display metadata from the profile registry.
/// The allow-list governs launches, while this view describes the saved name
/// even if a launch would be refused.
fn model_profile_json(config: Option<&profiles::Config>, name: &str) -> serde_json::Value {
    // PROJECT.md can be edited directly. Only expose strings shaped like
    // profile names, including names absent from the registry.
    let name = if profiles::validate_name(name).is_ok() { name } else { "" };
    let mut value = serde_json::json!({ "profile": name });
    if let Some(profile) = config.and_then(|config| config.get(name)) {
        let entry = profile.entry;
        value["harness"] = serde_json::json!(entry.agent);
        if valid_model_id(&entry.model) {
            value["model"] = serde_json::json!(entry.model);
        }
        if !entry.effort.is_empty() {
            value["effort"] = serde_json::json!(entry.effort);
        }
    }
    value
}

/// Structured routine metadata exposed per project in `hp overview --json`.
#[derive(Debug, Clone, Default, serde::Serialize)]
struct RoutineJson {
    name: String,
    title: String,
    kind: &'static str,
    schedule: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    weekdays: Vec<u8>,
    enabled: bool,
    always: bool,
    once: bool,
    auto_open: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_at: Option<i64>,
    quiet_runs: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    skipped_reason: String,
}

const ROUTINE_TITLE_MAX_CHARS: usize = 80;

fn is_numbered_list_item(line: &str) -> bool {
    let digits = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    digits > 0 && matches!(line.get(digits..), Some(rest) if rest.starts_with(". ") || rest.starts_with(") "))
}

/// Optional short human summary derived from the first non-empty plain line of
/// a routine's prompt body when concise, else empty string so frontends can
/// prettify the routine's filename stem.
fn routine_title(prompt: &str) -> String {
    let Some(raw) = prompt.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return String::new();
    };
    if raw.starts_with("```")
        || raw.starts_with('>')
        || raw.starts_with('|')
        || raw.starts_with("---")
        || raw.starts_with("***")
        || raw.starts_with("===")
        || raw.starts_with("- ")
        || raw.starts_with("* ")
        || raw.starts_with("+ ")
        || raw.starts_with("http://")
        || raw.starts_with("https://")
        || is_numbered_list_item(raw)
    {
        return String::new();
    }
    let line = if raw.starts_with('#') {
        raw.trim_start_matches('#').trim()
    } else {
        raw
    };
    let line = line.trim_end_matches([':', '：']).trim();
    if line.is_empty() || line.chars().count() > ROUTINE_TITLE_MAX_CHARS {
        return String::new();
    }
    line.to_string()
}

/// Load routines (`routines/*.md`) and ticker routine state (`.state/ticker.json`)
/// in-process for `hp overview --json`, with zero extra subprocesses or `hc` IPC.
fn routines_json(project: &Project, now: &jiff::Zoned) -> Vec<RoutineJson> {
    let (routines, _) = crate::routine::load_all(project);
    if routines.is_empty() {
        return Vec::new();
    }
    let states = crate::steps::load_state(project).routines;
    routines
        .into_iter()
        .map(|r| {
            let kind = match r.trigger {
                crate::routine::Trigger::Schedule(_) => "scheduled",
                crate::routine::Trigger::Pr(_) => "event",
            };
            let entries = crate::routine::matching_states(&r, &states);
            let last_ts = entries
                .iter()
                .filter_map(|(_, s)| s.last_run.parse::<jiff::Timestamp>().ok())
                .max();
            let next_ts = match &r.trigger {
                crate::routine::Trigger::Schedule(schedule) if r.enabled => {
                    if entries.is_empty() {
                        crate::routine::next_run(schedule, &r.weekdays, None, now)
                    } else {
                        entries
                            .iter()
                            .filter_map(|(_, s)| {
                                let last = s.last_run.parse::<jiff::Timestamp>().ok();
                                crate::routine::next_run(schedule, &r.weekdays, last, now)
                            })
                            .min()
                    }
                }
                _ => None,
            };
            let quiet_runs: u64 = entries.iter().map(|(_, s)| u64::from(s.quiet)).sum();
            let skipped_reason = if entries.iter().any(|(_, s)| s.no_coordinator > 0) {
                "no coordinator".to_string()
            } else if entries.iter().any(|(_, s)| s.skipped > 0) {
                "unhandled item".to_string()
            } else {
                String::new()
            };
            RoutineJson {
                name: r.name,
                title: routine_title(&r.prompt),
                kind,
                schedule: r.schedule_text,
                weekdays: r.weekdays,
                enabled: r.enabled,
                always: r.always,
                once: r.once,
                auto_open: r.auto_open,
                next_at: next_ts.map(|ts| ts.as_millisecond()),
                last_at: last_ts.map(|ts| ts.as_millisecond()),
                quiet_runs,
                skipped_reason,
            }
        })
        .collect()
}

/// Structured JSON summary for `hp overview --json`: projects, saved model
/// defaults, threads, thread group counts, unhandled inbox items, lanes, and
/// routines. Read-only.
pub fn json_value(ctx: &Ctx, slugs: &[String], needs_you: bool) -> Result<serde_json::Value> {
    json_value_with_replies(ctx, slugs, needs_you, None)
}

fn json_value_with_replies(
    ctx: &Ctx,
    slugs: &[String],
    needs_you: bool,
    mut replies: Option<&mut crate::switch_history::ReplyPreviews>,
) -> Result<serde_json::Value> {
    let mut sessions = threads::SessionCache::new();
    let mut projects_json = Vec::new();
    let profile_config = profiles::load(&ctx.config_dir).ok();
    let now = jiff::Zoned::now();
    for slug in slugs {
        let project = Project::load(&ctx.root, slug)?;
        let view = sessions.for_project(ctx, &project);
        let all_rows = threads::rows_with_view(&project, view);
        let mut visible_rows: Vec<Row> = all_rows
            .into_iter()
            .filter(|r| crate::lanes::thread_visible(&project, &r.thread.lane))
            .filter(|r| !needs_you || crate::labels::needs_you(r.group))
            .collect();
        visible_rows.sort_by_key(|r| (r.group.rank(), r.thread.id.clone()));

        let inbox_items = crate::inbox::unhandled(&project);
        // The needs-you projection hides a project whose only entries are inbox
        // items and that nothing runs in (no live coordinator, no open or
        // starting thread): the same rule [`needs_you_text`] applies. A project
        // with waiting rows is always in use — an open thread is what makes a
        // project in use — so only the inbox-only case can be hidden.
        if needs_you && visible_rows.is_empty() && (inbox_items.is_empty() || !in_use(ctx, &project)) {
            continue;
        }

        let mut counts: std::collections::BTreeMap<u8, (&'static str, &'static str, usize)> = std::collections::BTreeMap::new();
        for row in &visible_rows {
            let entry = counts.entry(row.group.rank()).or_insert((row.group.token(), row.group.label(), 0));
            entry.2 += 1;
        }

        let settings = project.read_project_md().ok().map(|(settings, _)| settings);
        let default_coordinator_profile = settings
            .as_ref()
            .map(|s| s.coordinator_profile.as_str())
            .unwrap_or("");
        let default_thread_profile = settings
            .as_ref()
            .map(|s| s.thread_profile.as_str())
            .unwrap_or("");

        let live_coords = crate::coordinator::live(&project);
        let lanes_json: Vec<serde_json::Value> = if let Some(reg) = crate::lanes::Registry::load(&project) {
            let shared_coord: Option<project::Coordinator> = project::read_json(&project.coordinator_path());
            reg.lanes
                .iter()
                .map(|lane| {
                    let is_default = lane.id == reg.default;
                    let live = live_coords.iter().find(|c| c.lane == lane.id);
                    let live_agent = view.and_then(|v| live_coordinator_agent(&v.agents, &project.slug, &lane.id, live));
                    let live_pane = live
                        .map(|c| c.pane_id.as_str())
                        .filter(|id| !id.is_empty())
                        .or_else(|| live_agent.map(|a| a.pane_id.as_str()))
                        .unwrap_or("");
                    let waiting_since = view.and_then(|v| {
                        coordinator_waiting_since(&ctx.root, &v.socket, &v.agents, &project.slug, &lane.id, live)
                    });
                    let lane_profile_name = if !lane.profile.is_empty() {
                        lane.profile.as_str()
                    } else if !default_coordinator_profile.is_empty() {
                        default_coordinator_profile
                    } else if is_default {
                        shared_coord.as_ref().map(|c| c.profile.as_str()).unwrap_or("")
                    } else {
                        ""
                    };
                    let lane_fallback_harness = live_agent
                        .map(|a| a.agent.as_str())
                        .filter(|s| !s.is_empty())
                        .or_else(|| live.map(|c| c.agent.as_str()).filter(|s| !s.is_empty()))
                        .or_else(|| (!lane.agent_session_kind.is_empty()).then_some(lane.agent_session_kind.as_str()))
                        .or_else(|| {
                            is_default
                                .then(|| shared_coord.as_ref().map(|c| c.agent.as_str()).filter(|s| !s.is_empty()))
                                .flatten()
                        })
                        .unwrap_or("");
                    let profile_meta = resolve_profile_meta(
                        profile_config.as_ref(),
                        lane_profile_name,
                        lane_fallback_harness,
                    );
                    let mut lane_json = serde_json::json!({
                        "id": lane.id,
                        "name": lane.name,
                        "label": lane.label,
                        "status": if lane.is_open() { "open" } else { "closed" },
                        "default": is_default,
                        "coordinator_pane": live_pane,
                        "coordinator_waiting": waiting_since.is_some(),
                    });
                    profile_meta.insert_into(&mut lane_json);
                    // The key is omitted rather than null when the coordinator
                    // is not waiting, so a consumer reads its presence alone.
                    if let Some(since) = waiting_since {
                        lane_json["coordinator_waiting_since"] = serde_json::json!(since);
                    }
                    lane_json
                })
                .collect()
        } else {
            Vec::new()
        };

        let threads_json: Vec<serde_json::Value> = visible_rows
            .iter()
            .map(|row| {
                let t = &row.thread;
                let thread_profile_name = if !t.profile.is_empty() {
                    t.profile.as_str()
                } else if !t.agent.is_empty() {
                    crate::agents::canonical_kind(&t.agent)
                } else {
                    default_thread_profile
                };
                let profile_meta = resolve_profile_meta(
                    profile_config.as_ref(),
                    thread_profile_name,
                    &t.agent,
                );
                let mut thread_json = serde_json::json!({
                    "id": t.id,
                    "title": t.title,
                    "group": row.group.token(),
                    "group_label": row.group.label(),
                    "note": row.note,
                    "lane": t.lane,
                    "branch": t.branch,
                    "kind": t.kind,
                    "pane_id": t.pane_id,
                    "queued": t.is_queued(),
                });
                profile_meta.insert_into(&mut thread_json);
                thread_json
            })
            .collect();

        let thread_counts: Vec<serde_json::Value> = counts
            .into_values()
            .map(|(token, label, count)| serde_json::json!({ "token": token, "label": label, "count": count }))
            .collect();

        let inbox_json: Vec<serde_json::Value> = inbox_items
            .iter()
            .map(|item| {
                serde_json::json!({
                    "id": item.id,
                    "kind": item.kind,
                    "subject": item.subject,
                    "lane": item.lane,
                    "created": item.created,
                    "summary": item.summary,
                    "from_project": item.from_project,
                    "from_lane": item.from_lane,
                })
            })
            .collect();

        let memory = project::memory_stats(&project);
        let name = settings
            .as_ref()
            .map(|settings| project::display_name(&settings.name, slug))
            .unwrap_or_else(|| project::humanize(slug));

        let mut entry = serde_json::json!({
            "slug": project.slug,
            "name": name,
            "folder": project.dir().to_string_lossy(),
            "lanes": lanes_json,
            "threads": threads_json,
            "thread_counts": thread_counts,
            "inbox": {
                "unhandled": inbox_json.len(),
                "items": inbox_json,
            },
            "memory": {
                "index_bytes": memory.index_bytes,
                "topic_files": memory.topic_files,
                "topic_bytes": memory.topic_bytes,
            },
        });
        let routines = routines_json(&project, &now);
        if !routines.is_empty() {
            entry["routines"] = serde_json::to_value(&routines)?;
        }
        if let Some(settings) = settings {
            entry["model_profiles"] = serde_json::json!({
                "coordinator": model_profile_json(profile_config.as_ref(), &settings.coordinator_profile),
                "thread": model_profile_json(profile_config.as_ref(), &settings.thread_profile),
            });
        }
        if let Some(replies) = replies.as_deref_mut() {
            let preview = view.and_then(|view| latest_coordinator_reply(ctx, &project, view, replies));
            entry["latest_coordinator_reply"] = serde_json::to_value(preview)?;
        }
        projects_json.push(entry);
    }
    Ok(serde_json::json!({ "projects": projects_json }))
}

fn latest_coordinator_reply(
    ctx: &Ctx,
    project: &Project,
    view: &threads::SessionView<'_>,
    replies: &mut crate::switch_history::ReplyPreviews,
) -> Option<crate::switch_history::ReplyPreview> {
    let cwd = project.canonical_dir();
    let cwd = cwd.to_str()?;
    view.agents
        .iter()
        .filter(|agent| {
            matches!(agent.agent.as_str(), "agy" | "codex" | "pi")
                && agent.reporting()
                && agent.foreground_cwd == cwd
                && !agent.session_id().is_empty()
                && agent.tokens.get(crate::labels::PROJECT_TOKEN) == Some(&project.slug)
                && agent.tokens.get(crate::core::L_ROLE).map(String::as_str) == Some(crate::labels::COORDINATOR_ROLE)
        })
        .filter_map(|agent| {
            let fate = view.herdr.terminal_fate(&agent.pane_id).ok()?;
            if !fate.live()
                || fate.address != agent.terminal_id
                || fate.status_app != agent.agent
                || fate.labels.get(crate::core::L_SESSION).map(String::as_str) != Some(agent.session_id())
            {
                return None;
            }
            replies.latest(ctx, &fate.status_app, agent.session_id(), cwd, &fate.foreground_args)
        })
        .max_by_key(|reply| reply.at)
}

pub fn run(ctx: &Ctx, slug: Option<&str>, all: bool, wait: bool, needs_you: bool, json: bool, reply_previews: bool) -> Result<()> {
    let slugs = chosen_slugs(ctx, slug, all, needs_you, !json)?;
    if json {
        let value = if reply_previews {
            let mut replies = crate::switch_history::ReplyPreviews::default();
            crate::core::view::begin();
            let value = json_value_with_replies(ctx, &slugs, needs_you, Some(&mut replies));
            crate::core::view::end();
            value?
        } else {
            json_value(ctx, &slugs, needs_you)?
        };
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if slugs.is_empty() {
        match all || needs_you {
            true => println!("there are no projects in {}", ctx.root.display()),
            false => println!("no project is in use (nothing runs in any of them; --all lists every project)"),
        }
    } else if needs_you {
        print!("{}", needs_you_text(ctx, &slugs)?);
    } else {
        let mut sessions = threads::SessionCache::new();
        for (index, slug) in slugs.iter().enumerate() {
            let project = Project::load(&ctx.root, slug)?;
            if index > 0 {
                println!();
            }
            let view = sessions.for_project(ctx, &project);
            print!("{}", render(&project, &threads::rows_with_view(&project, view)));
        }
    }
    // `--wait` is for a person reading it; an agent calling this never waits.
    if wait && std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
        print!("\nPress Enter to close ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_hc::FakeCore;
    use crate::core::L_WS;
    use crate::paths::Env;

    /// A projects root plus a fake core that answers `hc`: the two things
    /// identity resolution reads. `HC_SESSION` stays unset, which is the
    /// default core.
    struct World {
        home: tempfile::TempDir,
        core: FakeCore,
    }

    impl World {
        fn new() -> World {
            World { home: tempfile::tempdir().unwrap(), core: FakeCore::new() }
        }

        fn project(&self, name: &str) -> Project {
            project::create(&self.home.path().join("root"), name, vec![]).unwrap()
        }

        fn dir(&self, project: &Project) -> String {
            project.canonical_dir().to_string_lossy().into_owned()
        }

        /// A `Ctx` as the given core terminal would see it; `terminal` empty
        /// stands for a process core started for no terminal at all.
        fn ctx(&self, terminal: &str) -> Ctx<'_> {
            let env = Env::for_test(self.home.path(), &[("HC_TERMINAL_ID", terminal)]);
            Ctx {
                env: Box::leak(Box::new(env)),
                root: self.home.path().join("root"),
                config_dir: self.home.path().join("cfg"),
                runner: &self.core,
                detached_ticker: false,
            }
        }
    }

    #[test]
    fn a_project_line_has_no_goal_tail() {
        let world = World::new();
        let with_old_goal = world.project("alpha");
        let plain = world.project("beta");
        // An older PROJECT.md still carries the line; the line is not a view.
        std::fs::write(with_old_goal.project_md(), "+++\nname = \"alpha\"\ngoal = \"monthly invoices\"\n+++\n").unwrap();
        let text = render(&with_old_goal, &[]);
        assert_eq!(text.lines().next(), Some("alpha"), "{text}");
        assert!(!text.contains("monthly invoices"), "{text}");
        let text = render(&plain, &[]);
        assert_eq!(text.lines().next(), Some("beta"), "{text}");
    }

    #[test]
    fn a_command_in_a_projects_terminal_reads_that_project() {
        let world = World::new();
        let alpha = world.project("alpha");
        let beta = world.project("beta");
        // Alpha is first by name, so reading `beta` back proves the terminal
        // decided it and not the list order — the bug t-0040 fixed.
        let alpha_pane = world.core.terminal("hp-alpha", &world.dir(&alpha), &[(crate::labels::PROJECT_TOKEN, "alpha"), (L_WS, "ws-alpha")]);
        let beta_pane = world.core.terminal("hp-beta", &world.dir(&beta), &[(crate::labels::PROJECT_TOKEN, "beta"), (L_WS, "ws-beta")]);
        let ctx = world.ctx(&beta_pane.address);
        assert_eq!(resolve_slug_quiet(&ctx).as_deref(), Some("beta"));
        assert_eq!(resolve_slug(&ctx, None).unwrap(), Resolved::Slug("beta".into()));
        let ctx = world.ctx(&alpha_pane.address);
        assert_eq!(resolve_slug_quiet(&ctx).as_deref(), Some("alpha"));
        assert_eq!(resolve_slug(&ctx, None).unwrap(), Resolved::Slug("alpha".into()));
    }

    #[test]
    fn a_pane_with_no_label_is_known_by_its_space() {
        let world = World::new();
        let alpha = world.project("alpha");
        world.project("beta");
        let dir = world.dir(&alpha);
        // The project's own record: a coordinator opened in the default
        // session, in this Space.
        alpha
            .update_coordinator(|record| {
                record.socket = String::new();
                record.workspace_id = "ws-alpha".into();
                record.cwd = dir.clone();
            })
            .unwrap();
        // A plain shell in the project folder: it carries no `hp_project`.
        let shell = world.core.terminal("hp-alpha-shell", &dir, &[(L_WS, "ws-alpha")]);
        let ctx = world.ctx(&shell.address);
        assert_eq!(resolve_slug_quiet(&ctx).as_deref(), Some("alpha"));
        // A pane that drifted out of the folder says nothing about a project by
        // where it works (a coordinator often sits in `~`); the Space id it was
        // recorded with still does.
        let drifted = world.core.terminal("hp-alpha-coordinator", world.home.path().to_str().unwrap(), &[(L_WS, "ws-alpha")]);
        let ctx = world.ctx(&drifted.address);
        assert_eq!(resolve_slug_quiet(&ctx).as_deref(), Some("alpha"));
    }

    #[test]
    fn an_unrecognized_terminal_resolves_to_nothing_never_to_one_project() {
        let world = World::new();
        let alpha = world.project("alpha");
        world.core.terminal("hp-alpha", &world.dir(&alpha), &[(crate::labels::PROJECT_TOKEN, "alpha"), (L_WS, "ws-alpha")]);
        // A terminal this session does not list: another session, a closed tab.
        let ctx = world.ctx("t-gone");
        assert_eq!(resolve_slug_quiet(&ctx), None);
        assert_eq!(resolve_slug(&ctx, None).unwrap(), Resolved::All, "an unknown pane reads every project, not the first one");
        // No terminal at all: the ticker, the app, a test.
        let ctx = world.ctx("");
        assert_eq!(resolve_slug_quiet(&ctx), None);
        // A label naming a project that is not there is no answer either.
        let ghost = world.core.terminal("hp-ghost", "/tmp", &[(crate::labels::PROJECT_TOKEN, "ghost"), (L_WS, "ws-ghost")]);
        let ctx = world.ctx(&ghost.address);
        assert_eq!(resolve_slug_quiet(&ctx), None);
    }

    /// A thread record in the group a test wants, waiting since `secs` ago.
    fn thread_record(project: &Project, title: &str, group: Group, secs: i64) -> String {
        let waited = (jiff::Timestamp::now() - jiff::SignedDuration::from_secs(secs)).to_string();
        let record = crate::thread::allocate(project, |t| {
            t.title = title.to_string();
            t.status = if group == Group::Resolved { crate::thread::Status::Resolved } else { crate::thread::Status::Open };
            t.last_group = group.token().to_string();
            t.last_state_change = waited.clone();
            t.created = waited.clone();
        })
        .unwrap();
        record.id
    }

    /// Every file under the project, with its size and modification time: what a
    /// command that changes nothing leaves exactly as it was.
    fn snapshot(project: &Project) -> Vec<(String, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        let mut stack = vec![project.dir().to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.metadata() {
                    Ok(meta) if meta.is_dir() => stack.push(path),
                    Ok(meta) => found.push((path.to_string_lossy().into_owned(), meta.len(), meta.modified().unwrap())),
                    Err(_) => {}
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn needs_you_lists_only_the_two_groups_that_wait_on_a_person() {
        let world = World::new();
        let project = world.project("alpha");
        let ctx = world.ctx("");
        let waiting = thread_record(&project, "api：操作日志分页", Group::WaitingOnYou, 3 * 86400);
        let review = thread_record(&project, "案件操作日志 Tab 改版", Group::ReadyForReview, 3600);
        let working = thread_record(&project, "后台搬砖", Group::Working, 60);
        let resolved = thread_record(&project, "早就完事", Group::Resolved, 86400);
        let text = needs_you_text(&ctx, &["alpha".to_string()]).unwrap();
        assert!(text.contains(&waiting), "{text}");
        assert!(text.contains("api：操作日志分页"), "{text}");
        assert!(text.contains(&review), "{text}");
        assert!(text.contains("案件操作日志 Tab 改版"), "{text}");
        assert!(!text.contains(&working), "a thread that is working is not waiting on anybody: {text}");
        assert!(!text.contains(&resolved), "neither is a resolved one: {text}");
        assert!(text.contains("Waiting on you"), "{text}");
        assert!(text.contains("Ready for review"), "{text}");
        assert!(text.contains("3d"), "how long it has waited, in one word: {text}");
        // Needs-you first, whatever the ids say: the display order of every
        // other view, where a waiting thread outranks one waiting for a review.
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].contains(&waiting) && lines[1].contains(&review), "{text}");
    }

    #[test]
    fn needs_you_reads_every_project_not_only_the_busy_ones() {
        let world = World::new();
        let rexa = world.project("rexa");
        let law = world.project("law");
        let quiet = world.project("ops");
        let ctx = world.ctx("");
        thread_record(&rexa, "RBI drafts", Group::WaitingOnYou, 120);
        thread_record(&law, "操作日志分页", Group::WaitingOnYou, 60);
        let text = needs_you_text(&ctx, &["law".to_string(), "ops".to_string(), "rexa".to_string()]).unwrap();
        assert!(text.contains("rexa") && text.contains("law"), "{text}");
        assert!(text.contains("RBI drafts") && text.contains("操作日志分页"), "{text}");
        assert!(!text.contains("ops"), "a project with nothing waiting costs no line: {text}");
        assert_eq!(quiet.slug, "ops");
    }

    #[test]
    fn needs_you_counts_the_unhandled_inbox_of_each_project() {
        let world = World::new();
        let my_net = world.project("my-net");
        let ctx = world.ctx("");
        // Somebody works here (an open thread, nothing waiting on a person), so
        // the project is in use and its items still count. The not-in-use case
        // is `needs_you_hides_the_inbox_of_a_project_not_in_use` below.
        thread_record(&my_net, "后台搬砖", Group::Working, 60);
        crate::inbox::write(&my_net, "pr", "t-0019", "merged", "t-0019: the pull request merged", "").unwrap();
        crate::inbox::write(&my_net, "thread-error", "t-0020", "failed", "t-0020: the agent did not start", "").unwrap();
        let text = needs_you_text(&ctx, &["my-net".to_string()]).unwrap();
        assert!(text.contains("2 unhandled"), "{text}");
        assert!(text.contains("t-0019: the pull request merged"), "what the items are about: {text}");
        assert!(text.contains("t-0020: the agent did not start"), "{text}");
        // The inbox line is the project's, not a thread's: no thread waits on
        // a person here.
        assert!(!text.contains("Waiting on you"), "{text}");
    }

    #[test]
    fn needs_you_hides_the_inbox_of_a_project_not_in_use() {
        let world = World::new();
        let closed = world.project("web-tpl");
        let law = world.project("law");
        let ctx = world.ctx("");
        thread_record(&law, "合同审查", Group::WaitingOnYou, 120);
        // The shape of a deliberately closed project (t-0226): stale nudge
        // failures and routine-due items keep arriving, nobody is home.
        crate::inbox::write(&closed, "coordinator", "lane c-1", "nudge failed", "Lane c-1's coordinator has no terminal to be prompted in", "").unwrap();
        crate::inbox::write(&closed, "routine", "sweep", "due", "sweep is due", "").unwrap();
        let text = needs_you_text(&ctx, &["law".to_string(), "web-tpl".to_string()]).unwrap();
        assert!(text.contains("law"), "{text}");
        assert!(!text.contains("web-tpl"), "a closed project's stale items never nag here: {text}");
        assert_eq!(needs_you_text(&ctx, &["web-tpl".to_string()]).unwrap(), "nothing needs you\n");
        // Only the needs-you projection narrows: --all (needs_you = false)
        // still lists the closed project with every item it holds.
        let all = json_value(&ctx, &["law".to_string(), "web-tpl".to_string()], false).unwrap();
        assert_eq!(all["projects"].as_array().unwrap().len(), 2);
        let stale = all["projects"].as_array().unwrap().iter().find(|p| p["slug"] == "web-tpl").unwrap();
        assert_eq!(stale["inbox"]["unhandled"], 2);
        // And the needs-you json hides the same project the text hides.
        let needs = json_value(&ctx, &["law".to_string(), "web-tpl".to_string()], true).unwrap();
        let slugs: Vec<&str> = needs["projects"].as_array().unwrap().iter().map(|p| p["slug"].as_str().unwrap()).collect();
        assert_eq!(slugs, vec!["law"]);
    }

    #[test]
    fn needs_you_keeps_a_project_with_a_queued_thread_listed() {
        let world = World::new();
        let queued = world.project("queued");
        let ctx = world.ctx("");
        // What `hp thread start --after <upstream>` leaves while the upstream
        // work runs: an open record, no pane, group `queued`. Still a project
        // in use — the queued work must keep its inbox lines.
        crate::thread::allocate(&queued, |t| {
            t.title = "跟进上游".to_string();
            t.status = crate::thread::Status::Open;
            t.prompt_pending = true;
            t.last_group = Group::Queued.token().to_string();
            t.after = vec!["t-0001".to_string()];
            t.created = (jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60)).to_string();
        })
        .unwrap();
        crate::inbox::write(&queued, "handoff", "上游 t-0001", "sent", "上游把活递过来了", "").unwrap();
        let text = needs_you_text(&ctx, &["queued".to_string()]).unwrap();
        assert!(text.contains("1 unhandled"), "{text}");
        assert!(text.contains("上游把活递过来了"), "{text}");
        let needs = json_value(&ctx, &["queued".to_string()], true).unwrap();
        assert_eq!(needs["projects"].as_array().unwrap().len(), 1);
        assert_eq!(needs["projects"][0]["threads"].as_array().unwrap().len(), 0, "a queued thread waits on work, not on a person; the inbox is what keeps the project listed");
        assert_eq!(needs["projects"][0]["inbox"]["unhandled"], 1);
    }

    #[test]
    fn a_long_inbox_summary_is_one_short_line() {
        let long = "x".repeat(400);
        assert_eq!(cut("  short  "), "short");
        let shortened = cut(&long);
        assert_eq!(shortened.chars().count(), SUMMARY_CHARS + 1, "cut at the budget, with the ellipsis");
        assert!(shortened.ends_with('…'));
        // Chinese counts as characters, not bytes: no cut inside one.
        let chinese = "等等".repeat(100);
        assert!(cut(&chinese).starts_with("等等等等"));
        assert_eq!(cut(&chinese).chars().count(), SUMMARY_CHARS + 1);
    }

    #[test]
    fn a_quiet_root_reads_as_one_line() {
        let world = World::new();
        let project = world.project("alpha");
        let ctx = world.ctx("");
        thread_record(&project, "still working", Group::Working, 30);
        assert_eq!(needs_you_text(&ctx, &["alpha".to_string()]).unwrap(), "nothing needs you\n");
    }

    #[test]
    fn needs_you_writes_nothing() {
        let world = World::new();
        let project = world.project("alpha");
        let ctx = world.ctx("");
        thread_record(&project, "waiting", Group::WaitingOnYou, 600);
        crate::inbox::write(&project, "pr", "t-0019", "merged", "t-0019: merged", "").unwrap();
        let before = snapshot(&project);
        let _ = needs_you_text(&ctx, &["alpha".to_string()]).unwrap();
        assert_eq!(snapshot(&project), before, "no item is marked seen and no record changes: this is not `context`");
    }

    #[test]
    fn all_reads_every_project_even_when_the_pane_names_one() {
        let world = World::new();
        let alpha = world.project("alpha");
        let _beta = world.project("beta");
        let pane = world.core.terminal("hp-alpha", &world.dir(&alpha), &[(crate::labels::PROJECT_TOKEN, "alpha"), (L_WS, "ws-alpha")]);
        let ctx = world.ctx(&pane.address);
        assert_eq!(resolve_slug(&ctx, None).unwrap(), Resolved::Slug("alpha".into()), "the pane does name a project");
        assert_eq!(chosen_slugs(&ctx, None, true, false, true).unwrap(), vec!["alpha".to_string(), "beta".to_string()], "--all lists every project anyway");
        assert_eq!(chosen_slugs(&ctx, None, false, true, true).unwrap(), vec!["alpha".to_string(), "beta".to_string()], "so does --needs-you, from anywhere");
        assert_eq!(chosen_slugs(&ctx, Some("beta"), false, false, true).unwrap(), vec!["beta".to_string()], "a project named outright is still printed alone");
    }

    #[test]
    fn resolve_slug_non_interactive_never_picks() {
        let world = World::new();
        let _alpha = world.project("alpha");
        let _beta = world.project("beta");
        let ctx = world.ctx("");
        assert_eq!(resolve_slug_with(&ctx, None, false).unwrap(), Resolved::All);
    }

    #[test]
    fn overview_json_outputs_structured_projects_lanes_threads_and_inbox() {
        let world = World::new();
        let alpha = world.project("alpha");
        let _quiet = world.project("quiet");
        crate::lanes::Registry::ensure_written(&alpha).unwrap();
        let mut reg = crate::lanes::Registry::load(&alpha).unwrap();
        reg.create("ops", "Ops");
        reg.save(&alpha).unwrap();

        let waiting = thread_record(&alpha, "Waiting task", Group::WaitingOnYou, 120);
        let _resolved = thread_record(&alpha, "Resolved task", Group::Resolved, 30);
        crate::inbox::write(&alpha, "pr", "t-0001", "merged", "PR merged", "").unwrap();
        std::fs::write(alpha.dir().join("MEMORY.md"), "# Memory\n- a\n").unwrap();
        std::fs::create_dir_all(alpha.dir().join("memory")).unwrap();
        std::fs::write(alpha.dir().join("memory/a.md"), "12345").unwrap();
        std::fs::write(alpha.dir().join("memory/b.md"), "6789012").unwrap();

        let ctx = world.ctx("");
        let before = snapshot(&alpha);
        let full = json_value(&ctx, &["alpha".to_string(), "quiet".to_string()], false).unwrap();
        assert_eq!(full["projects"].as_array().unwrap().len(), 2);
        let a = &full["projects"][0];
        assert_eq!(a["slug"], "alpha");
        assert_eq!(a["lanes"].as_array().unwrap().len(), 2);
        assert_eq!(a["threads"].as_array().unwrap().len(), 2);
        assert_eq!(a["inbox"]["unhandled"], 1);
        assert_eq!(a["memory"]["index_bytes"], "# Memory\n- a\n".len());
        assert_eq!(a["memory"]["topic_files"], 2);
        assert_eq!(a["memory"]["topic_bytes"], 12);

        // With needs_you=true, only alpha is included and only the waiting thread appears.
        let filtered = json_value(&ctx, &["alpha".to_string(), "quiet".to_string()], true).unwrap();
        assert_eq!(filtered["projects"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["projects"][0]["threads"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["projects"][0]["threads"][0]["id"], waiting);
        assert_eq!(snapshot(&alpha), before, "overview --json must be read-only");
    }
}
