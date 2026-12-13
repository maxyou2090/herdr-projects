//! Routines: scheduled prompts. A routine file that still names a `command`
//! keeps its prompt; the command is never run. Command routines were removed
//! (t-0039): the approval chain behind them was never exercised, so the ticker
//! writes a `config-error` item about the ignored line instead of running it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::project::{self, Project};
use crate::thread::sha256_hex;

#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    /// `every <N>m|h|d`, in seconds.
    Every(i64),
    /// `daily HH:MM`, local time.
    Daily(i8, i8),
    /// `at YYYY-MM-DD HH:MM`, local time.
    AtLocal(jiff::civil::DateTime),
    /// `at <RFC3339>`, absolute timestamp.
    AtTimestamp(jiff::Timestamp),
}

impl Schedule {
    /// Returns the target timestamp for one-shot `at ...` schedules in `now`'s
    /// local time zone, or `None` for recurring schedules (`every`, `daily`).
    pub fn at_timestamp(&self, now: &jiff::Zoned) -> Option<jiff::Timestamp> {
        match self {
            Schedule::AtLocal(dt) => dt.to_zoned(now.time_zone().clone()).ok().map(|z| z.timestamp()),
            Schedule::AtTimestamp(ts) => Some(*ts),
            Schedule::Every(_) | Schedule::Daily(_, _) => None,
        }
    }
}

pub fn parse_schedule(text: &str) -> Result<Schedule> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("every ") {
        let rest = rest.trim();
        let Some((idx, unit)) = rest.char_indices().next_back() else {
            bail!("bad schedule `{text}`");
        };
        let digits = &rest[..idx];
        let n: i64 = digits.parse().ok().filter(|n| *n > 0).with_context(|| format!("bad schedule `{text}`"))?;
        let seconds: i64 = match unit {
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => bail!("bad schedule `{text}`: use `every <N>m`, `<N>h` or `<N>d`"),
        };
        let total = n.checked_mul(seconds).with_context(|| format!("bad schedule `{text}`: interval overflow"))?;
        return Ok(Schedule::Every(total));
    }
    if let Some(rest) = text.strip_prefix("daily ") {
        let (h, m) = rest.trim().split_once(':').with_context(|| format!("bad schedule `{text}`"))?;
        let (h, m): (i8, i8) = (h.parse().ok().context("bad hour")?, m.parse().ok().context("bad minute")?);
        if !(0..24).contains(&h) || !(0..60).contains(&m) {
            bail!("bad schedule `{text}`: the time must be 00:00 to 23:59");
        }
        return Ok(Schedule::Daily(h, m));
    }
    if let Some(rest) = text.strip_prefix("at ") {
        let rest = rest.trim();
        if let Ok(ts) = rest.parse::<jiff::Timestamp>() {
            return Ok(Schedule::AtTimestamp(ts));
        }
        let Some((date_str, time_str)) = rest.split_once(' ') else {
            bail!("bad schedule `{text}`: use `at YYYY-MM-DD HH:MM` (local time) or RFC3339");
        };
        let date: jiff::civil::Date = date_str
            .trim()
            .parse()
            .with_context(|| format!("bad schedule `{text}`: invalid date (use YYYY-MM-DD)"))?;
        let (h_str, m_str) = time_str
            .trim()
            .split_once(':')
            .with_context(|| format!("bad schedule `{text}`: invalid time (use HH:MM)"))?;
        if h_str.len() != 2 || m_str.len() != 2 {
            bail!("bad schedule `{text}`: the time must be HH:MM (00:00 to 23:59)");
        }
        let (h, m): (i8, i8) = (
            h_str.parse().ok().context("bad hour")?,
            m_str.parse().ok().context("bad minute")?,
        );
        if !(0..24).contains(&h) || !(0..60).contains(&m) {
            bail!("bad schedule `{text}`: the time must be 00:00 to 23:59");
        }
        return Ok(Schedule::AtLocal(date.at(h, m, 0, 0)));
    }
    bail!("bad schedule `{text}`: use `every <N>m|h|d`, `daily HH:MM` or `at YYYY-MM-DD HH:MM`")
}

const WEEKDAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub fn weekday_matches(weekdays: &[u8], zoned: &jiff::Zoned) -> bool {
    weekdays.is_empty() || weekdays.contains(&(zoned.weekday().to_monday_one_offset() as u8))
}

/// Concise human-readable label for sorted ISO weekdays (`1` = Mon .. `7` = Sun),
/// e.g. `[1, 2, 3, 4, 5]` -> `"Mon-Fri"`, `[1, 3, 5]` -> `"Mon,Wed,Fri"`.
pub fn format_weekdays(weekdays: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < weekdays.len() {
        let start = weekdays[i];
        if !(1..=7).contains(&start) {
            i += 1;
            continue;
        }
        let mut end = start;
        while i + 1 < weekdays.len() && weekdays[i + 1] == end + 1 && weekdays[i + 1] <= 7 {
            i += 1;
            end = weekdays[i];
        }
        let name = |d: u8| WEEKDAY_NAMES[(d - 1) as usize];
        if end >= start + 2 {
            parts.push(format!("{}-{}", name(start), name(end)));
        } else if end == start + 1 {
            parts.push(format!("{},{}", name(start), name(end)));
        } else {
            parts.push(name(start).to_string());
        }
        i += 1;
    }
    parts.join(",")
}

/// Whether a routine is due, comparing with its stored last run. The time zone
/// is read on each use, so `daily HH:MM` stays right across a daylight-saving
/// change in a long-running ticker. When `weekdays` is non-empty, only matching
/// local ISO weekdays (`1` = Monday .. `7` = Sunday) are eligible.
pub fn is_due(schedule: &Schedule, weekdays: &[u8], last_run: jiff::Timestamp, now: &jiff::Zoned) -> bool {
    if !weekday_matches(weekdays, now) {
        return false;
    }
    match schedule {
        Schedule::Every(seconds) => now.timestamp().as_second() - last_run.as_second() >= *seconds,
        Schedule::Daily(hour, minute) => {
            let Ok(today) = now.with().hour(*hour).minute(*minute).second(0).subsec_nanosecond(0).build() else {
                return false;
            };
            // The most recent eligible occurrence of HH:MM at or before now.
            let mut latest = if today.timestamp() <= now.timestamp() {
                today
            } else {
                match today.yesterday() {
                    Ok(yesterday) => yesterday,
                    Err(_) => return false,
                }
            };
            if !weekdays.is_empty() {
                for _ in 0..7 {
                    if weekday_matches(weekdays, &latest) {
                        break;
                    }
                    latest = match latest.yesterday() {
                        Ok(prev) => prev,
                        Err(_) => return false,
                    };
                }
                if !weekday_matches(weekdays, &latest) {
                    return false;
                }
            }
            last_run < latest.timestamp()
        }
        Schedule::AtLocal(_) | Schedule::AtTimestamp(_) => {
            let Some(target) = schedule.at_timestamp(now) else {
                return false;
            };
            now.timestamp() >= target && last_run < target
        }
    }
}

/// When a routine is next due: the interval after its last run, or the first
/// `HH:MM` after it. With no last run yet, the ticker's first look only
/// records one, so the next run is a schedule from now. When `weekdays` is
/// non-empty, non-matching local weekdays are skipped.
pub fn next_run(schedule: &Schedule, weekdays: &[u8], last_run: Option<jiff::Timestamp>, now: &jiff::Zoned) -> Option<jiff::Timestamp> {
    let last = last_run.unwrap_or(now.timestamp());
    match schedule {
        Schedule::Every(seconds) => {
            let candidate = last.checked_add(jiff::SignedDuration::from_secs(*seconds)).ok()?;
            if weekdays.is_empty() {
                return Some(candidate);
            }
            let probe = if candidate <= now.timestamp() {
                now.clone()
            } else {
                candidate.to_zoned(now.time_zone().clone())
            };
            if weekday_matches(weekdays, &probe) {
                return Some(candidate);
            }
            let mut day = probe.with().hour(0).minute(0).second(0).subsec_nanosecond(0).build().ok()?;
            for _ in 0..7 {
                day = day.tomorrow().ok()?;
                if weekday_matches(weekdays, &day) {
                    return Some(day.timestamp());
                }
            }
            None
        }
        Schedule::Daily(hour, minute) => {
            let mut at = last.to_zoned(now.time_zone().clone()).with().hour(*hour).minute(*minute).second(0).subsec_nanosecond(0).build().ok()?;
            if at.timestamp() <= last {
                at = at.tomorrow().ok()?;
            }
            if !weekdays.is_empty() {
                for _ in 0..7 {
                    if weekday_matches(weekdays, &at) {
                        break;
                    }
                    at = at.tomorrow().ok()?;
                }
                if !weekday_matches(weekdays, &at) {
                    return None;
                }
            }
            Some(at.timestamp())
        }
        Schedule::AtLocal(_) | Schedule::AtTimestamp(_) => {
            let target = schedule.at_timestamp(now)?;
            match last_run {
                Some(lr) if lr >= target => None,
                _ => Some(target),
            }
        }
    }
}

/// `last <time> · next <time>` for a scheduled routine, in local time.
pub fn when_text(routine: &Routine, state: Option<&State>, now: &jiff::Zoned) -> String {
    let Trigger::Schedule(schedule) = &routine.trigger else {
        return String::new();
    };
    let local = |t: jiff::Timestamp| t.to_zoned(now.time_zone().clone()).strftime("%Y-%m-%d %H:%M").to_string();
    let last = state.and_then(|s| s.last_run.parse::<jiff::Timestamp>().ok());
    let next = match next_run(schedule, &routine.weekdays, last, now) {
        _ if !routine.enabled => "- (disabled)".to_string(),
        Some(t) if t <= now.timestamp() => "due now".to_string(),
        Some(t) => local(t),
        None => "-".to_string(),
    };
    let skipped = state.map(|s| s.skipped).filter(|n| *n > 0).map(|n| format!(" · {n} run(s) skipped while its item was unhandled")).unwrap_or_default();
    let alone = state.map(|s| s.no_coordinator).filter(|n| *n > 0).map(|n| format!(" · skipped: no coordinator ({n} run(s))")).unwrap_or_default();
    let quiet = state.map(|s| s.quiet).filter(|n| *n > 0).map(|n| format!(" · {n} quiet run(s): nothing needed a person since its last item")).unwrap_or_default();
    format!("last {} · next {next}{skipped}{alone}{quiet}", last.map(local).unwrap_or_else(|| "never".into()))
}

/// Special `lane` value in a routine's front matter: run and maintain state
/// independently for every open lane.
pub const ALL_OPEN_LANES: &str = "all-open";

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
struct Front {
    schedule: String,
    command: String,
    enabled: bool,
    /// `"pr"`: fired by the ticker's pull request poll instead of a schedule.
    on: String,
    events: Vec<String>,
    /// Optional lane routing: a lane id/name/label, or `"all-open"` to target
    /// every open lane independently. Unset keeps the default-lane behavior.
    lane: Option<String>,
    /// When `true`, bypasses the quiet-run fingerprint suppression so the
    /// routine fires on every due run even when nothing new needs a person.
    always: bool,
    /// When `true`, fires once (skipping quiet suppression) and automatically
    /// sets `enabled = false` in the routine file after firing. Implicitly
    /// `true` for `schedule = "at ..."`.
    once: bool,
    /// Optional ISO weekday filter (`1` = Monday .. `7` = Sunday). Empty means
    /// every day.
    weekdays: Vec<u8>,
    /// When `true`, the ticker opens an offline target lane's coordinator in
    /// the background (without stealing focus) when this routine is due.
    auto_open: bool,
}

impl Default for Front {
    fn default() -> Self {
        Front {
            schedule: String::new(),
            command: String::new(),
            enabled: true,
            on: String::new(),
            events: Vec::new(),
            lane: None,
            always: false,
            once: false,
            weekdays: Vec::new(),
            auto_open: false,
        }
    }
}

/// The pull request events a `pr` routine can fire on.
pub const PR_EVENTS: [&str; 4] = ["opened", "checks-failed", "review", "merged"];

#[derive(Debug, Clone, PartialEq)]
pub enum Trigger {
    Schedule(Schedule),
    /// `on = "pr"`, with the events it fires on (all of them when none are named).
    Pr(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Routine {
    pub name: String,
    pub trigger: Trigger,
    /// The schedule as written, or `on pr: <events>`.
    pub schedule_text: String,
    /// The `command` line as written. It is never run; a non-empty value only
    /// makes the ticker report that command routines are gone.
    pub command: String,
    pub enabled: bool,
    pub prompt: String,
    /// Optional lane target (`id`/`name`/`label` or `"all-open"`). `None` keeps
    /// the default-lane behavior.
    pub lane: Option<String>,
    /// When `true`, bypasses quiet-run fingerprint suppression.
    pub always: bool,
    /// When `true`, fires once (skipping quiet suppression) and automatically
    /// sets `enabled = false` after firing. Always `true` for `at ...` schedules.
    pub once: bool,
    /// Optional sorted, deduplicated ISO weekdays (`1` = Mon .. `7` = Sun).
    /// Empty means every day.
    pub weekdays: Vec<u8>,
    /// When `true`, the ticker opens an offline target lane's coordinator in
    /// the background (without stealing focus) when this routine is due.
    pub auto_open: bool,
}

impl Routine {
    /// Explicit wake-mode label for scheduled routines: `"once"`, `"always"`,
    /// or `"quiet-when-unchanged"`. Returns `None` for event-driven (`on = "pr"`)
    /// routines.
    pub fn wake_mode(&self) -> Option<&'static str> {
        match self.trigger {
            Trigger::Schedule(_) => Some(if self.once {
                "once"
            } else if self.always {
                "always"
            } else {
                "quiet-when-unchanged"
            }),
            Trigger::Pr(_) => None,
        }
    }
}

/// A routine file that could not be used, keyed by its content hash so an
/// unfixed file is reported once.
#[derive(Debug, Clone, PartialEq)]
pub struct Broken {
    pub file: String,
    pub hash: String,
    pub error: String,
}

pub fn parse(name: &str, text: &str) -> Result<Routine> {
    project::validate_slug(name).context("a routine's file name must follow the slug rule")?;
    let rest = text.strip_prefix("+++\n").context("a routine must start with a `+++` line")?;
    let (front, body) = rest.split_once("\n+++\n").or_else(|| rest.strip_suffix("\n+++").map(|f| (f, ""))).context("no closing `+++` line")?;
    let front: Front = toml::from_str(front).context("front matter does not parse")?;
    let (trigger, schedule_text) = match front.on.as_str() {
        "" => (Trigger::Schedule(parse_schedule(&front.schedule)?), front.schedule.trim().to_string()),
        "pr" => {
            for event in &front.events {
                if !PR_EVENTS.contains(&event.as_str()) {
                    bail!("unknown pr event `{event}`; use {}", PR_EVENTS.join(", "));
                }
            }
            let events = if front.events.is_empty() { PR_EVENTS.iter().map(|e| e.to_string()).collect() } else { front.events.clone() };
            let text = format!("on pr: {}", events.join(", "));
            (Trigger::Pr(events), text)
        }
        other => bail!("`on = \"{other}\"` is not a trigger; use `on = \"pr\"` or a `schedule`"),
    };
    for &day in &front.weekdays {
        if !(1..=7).contains(&day) {
            bail!("bad weekday `{day}`; use 1 (Mon) to 7 (Sun)");
        }
    }
    let mut weekdays = front.weekdays;
    weekdays.sort_unstable();
    weekdays.dedup();
    let lane = front
        .lane
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let once = front.once || matches!(trigger, Trigger::Schedule(Schedule::AtLocal(_) | Schedule::AtTimestamp(_)));
    Ok(Routine {
        name: name.to_string(),
        trigger,
        schedule_text,
        command: front.command.trim().to_string(),
        enabled: front.enabled,
        prompt: body.trim().to_string(),
        lane,
        always: front.always,
        once,
        weekdays,
        auto_open: front.auto_open,
    })
}

pub fn load_all(project: &Project) -> (Vec<Routine>, Vec<Broken>) {
    let mut routines = Vec::new();
    let mut broken = Vec::new();
    let Ok(entries) = std::fs::read_dir(project.dir().join("routines")) else {
        return (routines, broken);
    };
    let mut files: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".md") && !n.starts_with('.')).collect();
    files.sort();
    for file in files {
        let path = project.dir().join("routines").join(&file);
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match parse(file.trim_end_matches(".md"), &text) {
            Ok(routine) => routines.push(routine),
            Err(error) => broken.push(Broken { file: format!("routines/{file}"), hash: sha256_hex(text.as_bytes()), error: format!("{error:#}") }),
        }
    }
    (routines, broken)
}

// ----------------------------------------------------------------- journal

/// The append-only record of routine changes, in the project's `.state/`.
/// Nothing else reads it: it is not part of `context`, of `doctor`'s pass/fail
/// checks or of routine parsing, so a project's behaviour never depends on it.
pub fn journal_path(project: &Project) -> std::path::PathBuf {
    project.state_dir().join("routine-journal.log")
}

/// Where a `routine toggle` came from: a core terminal, or a plain one (the
/// ticker, a script). A file that changed on its own can be traced to the kind
/// of caller that changed it; the terminal address names the pane, which a pane
/// id cannot (core renames panes).
pub fn journal_source(env: &crate::paths::Env) -> String {
    match env.this_terminal() {
        Some(terminal) => format!("core-terminal:{terminal}"),
        None => "terminal".to_string(),
    }
}

/// One line for a journal entry: time, event, routine, resulting state,
/// source, binary and root. `binary` and `root` are what tell the installed
/// copy from a throwaway build at a scratch root.
pub fn journal_line(project: &Project, action: &str, name: &str, state: &str, source: &str) -> String {
    let binary = crate::paths::binary().map(|p| p.display().to_string()).unwrap_or_else(|_| "unknown".into());
    format!("{}  {action}  {name}  {state}  source={source}  binary={binary}  root={}\n", project::now(), project.root.display())
}

/// Appends one line; the caller holds the project lock. The file is tiny and
/// never rotated, so it is read whole and rewritten atomically.
pub fn journal_locked(project: &Project, action: &str, name: &str, state: &str, source: &str) -> Result<()> {
    let path = journal_path(project);
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("could not read {}", path.display())),
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&journal_line(project, action, name, state, source));
    project::write_atomic(&path, text.as_bytes())
}

/// The append for changes that must land even if the record cannot be written:
/// a command that already changed a file stays changed, and the failure is
/// said on stderr instead of turning into an error.
pub fn journal_locked_or_warn(project: &Project, action: &str, name: &str, state: &str, source: &str) {
    if let Err(error) = journal_locked(project, action, name, state, source) {
        eprintln!("warning: could not record the routine change in {}: {error:#}", journal_path(project).display());
    }
}

/// The journal's line count, for `doctor`'s "you may clean this up" hint.
pub fn journal_lines(project: &Project) -> Option<usize> {
    std::fs::read_to_string(journal_path(project)).ok().map(|text| text.lines().count())
}

/// Returns all `(lane_label, &State)` entries matching routine `r`.
/// When per-lane composite state keys (`"<name>:<lane_id>"`) exist — such as
/// for `lane = "all-open"` — returns every matching per-lane entry. Otherwise
/// returns the bare `&r.name` entry (if any) with the routine's lane label.
pub fn matching_states<'a>(r: &Routine, states: &'a States) -> Vec<(String, &'a State)> {
    let prefix = format!("{}:", r.name);
    let per_lane: Vec<(String, &'a State)> = states
        .iter()
        .filter_map(|(key, state)| key.strip_prefix(&prefix).map(|lane| (lane.to_string(), state)))
        .collect();
    if !per_lane.is_empty() {
        return per_lane;
    }
    if let Some(state) = states.get(&r.name) {
        let lane = r.lane.as_deref().unwrap_or("default").to_string();
        return vec![(lane, state)];
    }
    Vec::new()
}

pub fn format_list_lines(routines: &[Routine], broken: &[Broken], states: &States, now: &jiff::Zoned) -> Vec<String> {
    let mut lines = Vec::new();
    if routines.is_empty() && broken.is_empty() {
        lines.push("no routines".to_string());
        return lines;
    }
    for r in routines {
        // A leftover `command` line is reported, never run (t-0039).
        let mut tags = vec!["prompt only"];
        if let Some(mode) = r.wake_mode() {
            tags.push(mode);
        }
        if r.auto_open {
            tags.push("auto_open");
        }
        let base_kind = tags.join(", ");
        let kind = if r.command.is_empty() {
            base_kind
        } else {
            format!("{base_kind} (its `command` is ignored: command routines were removed)")
        };
        let schedule_col = if r.weekdays.is_empty() {
            r.schedule_text.clone()
        } else {
            format!("{} ({})", r.schedule_text, format_weekdays(&r.weekdays))
        };
        let status = if r.enabled { "enabled" } else { "disabled" };
        let entries = matching_states(r, states);
        if entries.is_empty() {
            let lane_col = r.lane.as_deref().unwrap_or("default");
            let when = when_text(r, None, now);
            lines.push(format!("{}\t{lane_col}\t{schedule_col}\t{status}\t{kind}\t{when}", r.name));
        } else {
            for (lane_col, state) in entries {
                let when = when_text(r, Some(state), now);
                lines.push(format!("{}\t{lane_col}\t{schedule_col}\t{status}\t{kind}\t{when}", r.name));
            }
        }
    }
    for b in broken {
        lines.push(format!("{}\tconfig-error: {}", b.file, b.error));
    }
    lines
}

pub fn print_list(project: &Project) {
    let (routines, broken) = load_all(project);
    let states = crate::steps::load_state(project).routines;
    let now = jiff::Zoned::now();
    for line in format_list_lines(&routines, &broken, &states, &now) {
        println!("{line}");
    }
}

/// Drops per-lane routine state keys (`"<routine>:<lane_id>"`) for lanes that
/// are no longer open, while preserving bare `<routine>` state entries.
pub fn prune_closed_lane_states(states: &mut BTreeMap<String, State>, open_lane_ids: &BTreeSet<String>) {
    states.retain(|key, _| match key.rsplit_once(':') {
        Some((_, lane_id)) => open_lane_ids.contains(lane_id),
        None => true,
    });
}

/// Per-routine ticker state, stored in `.state/ticker.json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct State {
    pub last_run: String,
    /// SHA-256 of the routine's prompt text at its last fire. Changing the
    /// prompt re-arms the routine.
    pub output_hash: String,
    /// `"<thread_id> <group>"` entries of the needs-you threads a prompt-only
    /// routine saw at its last fire (`steps::prompt_threads`). A due run fires
    /// on a `(thread, group)` not in here, so resolving a thread or returning
    /// it to `working` does not bounce an empty sweep; quiet runs intersect
    /// this set with the current needs-you threads so a thread that later
    /// enters `ready-for-review` or `waiting-on-you` again re-arms the sweep
    /// (t-0139).
    #[serde(default)]
    pub seen_threads: BTreeSet<String>,
    /// Ids of the unhandled items a prompt-only routine saw at its last fire
    /// (`steps::prompt_items`). A due run fires on an id that is not in here,
    /// so an item the coordinator archived afterwards is not news a second
    /// time: handling an item must not be what calls the sweep back (t-0029).
    /// Written by the prompt-only branch only; an older file reads as empty.
    pub seen_items: BTreeSet<String>,
    /// Due runs of a prompt-only routine that wrote nothing because nothing
    /// that needs a person had changed since the item it last fired on.
    pub quiet: u32,
    /// Runs of a prompt-only routine that wrote nothing because its last item
    /// was still unhandled.
    pub skipped: u32,
    /// Due runs that did nothing because the project had no live
    /// coordinator; back to 0 once one runs.
    pub no_coordinator: u32,
}

pub type States = BTreeMap<String, State>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_run_follows_the_schedule_and_says_when_it_is_due() {
        let now: jiff::Zoned = "2026-09-24T10:00:00+00:00[UTC]".parse().unwrap();
        let at = |t: &str| t.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(next_run(&Schedule::Every(300), &[], Some(at("2026-09-24T09:58:00Z")), &now), Some(at("2026-09-24T10:03:00Z")));
        assert_eq!(next_run(&Schedule::Every(300), &[], None, &now), Some(at("2026-09-24T10:05:00Z")));
        assert_eq!(next_run(&Schedule::Daily(9, 0), &[], Some(at("2026-09-24T09:00:00Z")), &now), Some(at("2026-09-25T09:00:00Z")));
        assert_eq!(next_run(&Schedule::Daily(9, 0), &[], Some(at("2026-09-23T08:00:00Z")), &now), Some(at("2026-09-23T09:00:00Z")));
        let r = parse("autopilot", "+++\nschedule = \"every 5m\"\n+++\nGo.\n").unwrap();
        let state = State { last_run: "2026-09-24T09:00:00Z".into(), skipped: 2, ..State::default() };
        assert_eq!(when_text(&r, Some(&state), &now), "last 2026-09-24 09:00 · next due now · 2 run(s) skipped while its item was unhandled");
        assert_eq!(when_text(&r, None, &now), "last never · next 2026-09-24 10:05");
        let alone = State { last_run: "2026-09-24T09:58:00Z".into(), no_coordinator: 3, ..State::default() };
        assert_eq!(when_text(&r, Some(&alone), &now), "last 2026-09-24 09:58 · next 2026-09-24 10:03 · skipped: no coordinator (3 run(s))");
    }

    fn zoned(text: &str) -> jiff::Zoned {
        text.parse().unwrap()
    }

    #[test]
    fn schedule_parsing() {
        assert_eq!(parse_schedule("every 5m").unwrap(), Schedule::Every(300));
        assert_eq!(parse_schedule(" every 2h ").unwrap(), Schedule::Every(7200));
        assert_eq!(parse_schedule("every 1d").unwrap(), Schedule::Every(86_400));
        assert_eq!(parse_schedule("daily 07:30").unwrap(), Schedule::Daily(7, 30));
        for bad in [
            "",
            "every",
            "every ",
            "every 0m",
            "every -1h",
            "every 5x",
            "every 5分",
            "every 分",
            "every 999999999999999999d",
            "every 9223372036854775807m",
            "every m",
            "daily 24:00",
            "daily 7",
            "daily 07:60",
            "hourly",
            "* * * * *",
        ] {
            assert!(parse_schedule(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_is_due_after_its_interval() {
        let now = zoned("2026-09-17T12:00:00+02:00[Europe/Stockholm]");
        let schedule = Schedule::Every(3600);
        assert!(!is_due(&schedule, &[], "2026-09-17T09:30:00Z".parse().unwrap(), &now));
        assert!(is_due(&schedule, &[], "2026-09-17T09:00:00Z".parse().unwrap(), &now));
    }

    #[test]
    fn daily_is_due_once_per_local_day() {
        let schedule = Schedule::Daily(7, 30);
        let before = zoned("2026-09-17T07:29:00+02:00[Europe/Stockholm]");
        let after = zoned("2026-09-17T07:31:00+02:00[Europe/Stockholm]");
        let ran_yesterday: jiff::Timestamp = "2026-09-16T05:30:10Z".parse().unwrap();
        assert!(!is_due(&schedule, &[], ran_yesterday, &before));
        assert!(is_due(&schedule, &[], ran_yesterday, &after));
        let ran_today: jiff::Timestamp = "2026-09-17T05:30:10Z".parse().unwrap();
        assert!(!is_due(&schedule, &[], ran_today, &after));
        // A ticker that was down over 07:30 still runs it once when it is back.
        let late = zoned("2026-09-17T23:00:00+02:00[Europe/Stockholm]");
        assert!(is_due(&schedule, &[], ran_yesterday, &late));
    }

    #[test]
    fn daily_follows_local_time_across_a_daylight_saving_change() {
        // Stockholm leaves summer time on 2026-10-25: 07:30 local moves from
        // 05:30Z to 06:30Z.
        let schedule = Schedule::Daily(7, 30);
        let ran: jiff::Timestamp = "2026-10-24T05:30:05Z".parse().unwrap();
        assert!(!is_due(&schedule, &[], ran, &zoned("2026-10-25T06:45:00+01:00[Europe/Stockholm]")));
        assert!(is_due(&schedule, &[], ran, &zoned("2026-10-25T07:30:00+01:00[Europe/Stockholm]")));
    }

    #[test]
    fn routine_parsing_and_name_validation() {
        let pr = parse("follow", "+++\non = \"pr\"\nevents = [\"checks-failed\", \"review\"]\n+++\nFix it.\n").unwrap();
        assert_eq!(pr.trigger, Trigger::Pr(vec!["checks-failed".into(), "review".into()]));
        assert_eq!(pr.schedule_text, "on pr: checks-failed, review");
        assert!(matches!(parse("all", "+++\non = \"pr\"\n+++\nx").unwrap().trigger, Trigger::Pr(e) if e.len() == 4));
        assert!(parse("bad", "+++\non = \"pr\"\nevents = [\"pushed\"]\n+++\n").is_err());
        // A leftover `command` on a `pr` routine parses too; it is ignored.
        assert!(parse("ok", "+++\non = \"pr\"\ncommand = \"x\"\n+++\n").unwrap().command == "x");
        assert!(parse("bad", "+++\non = \"slack\"\n+++\n").is_err());
        // A leftover `command` line still parses: its prompt runs and the
        // ticker reports the ignored line (t-0039).
        let r = parse("nightly", "+++\nschedule = \"daily 02:00\"\ncommand = \"./check.sh\"\n+++\n\nLook at the output.\n").unwrap();
        assert_eq!((r.name.as_str(), r.command.as_str(), r.enabled, r.prompt.as_str()), ("nightly", "./check.sh", true, "Look at the output."));
        let r = parse("p", "+++\nschedule = \"every 1h\"\nenabled = false\n+++\nPrompt").unwrap();
        assert!(r.command.is_empty() && !r.enabled);
        assert!(parse("Bad_Name", "+++\nschedule = \"every 1h\"\n+++\n").is_err());
        assert!(parse("../x", "+++\nschedule = \"every 1h\"\n+++\n").is_err());
        assert!(parse("ok", "+++\nschedule = \"sometimes\"\n+++\n").is_err());
        assert!(parse("ok", "no front matter").is_err());
    }

    #[test]
    fn broken_files_are_reported_with_their_hash() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", vec![]).unwrap();
        std::fs::write(project.dir().join("routines/good.md"), "+++\nschedule = \"every 1h\"\n+++\nP").unwrap();
        std::fs::write(project.dir().join("routines/Bad Name.md"), "+++\nschedule = \"every 1h\"\n+++\nP").unwrap();
        std::fs::write(project.dir().join("routines/broken.md"), "+++\nschedule = \n+++\n").unwrap();
        let (routines, broken) = load_all(&project);
        // Theirs plus the two default routines.
        assert_eq!(routines.len(), 3);
        assert_eq!(broken.len(), 2);
        assert!(broken.iter().all(|b| b.hash.len() == 64));
    }

    #[test]
    fn routine_parses_optional_lane_field() {
        let default_r = parse("a", "+++\nschedule = \"every 1h\"\n+++\nGo.").unwrap();
        assert_eq!(default_r.lane, None);
        let blank_r = parse("b", "+++\nschedule = \"every 1h\"\nlane = \"  \"\n+++\nGo.").unwrap();
        assert_eq!(blank_r.lane, None);
        let named_r = parse("c", "+++\nschedule = \"every 1h\"\nlane = \"books\"\n+++\nGo.").unwrap();
        assert_eq!(named_r.lane.as_deref(), Some("books"));
        let all_r = parse("d", "+++\nschedule = \"every 1h\"\nlane = \"all-open\"\n+++\nGo.").unwrap();
        assert_eq!(all_r.lane.as_deref(), Some(ALL_OPEN_LANES));
    }

    #[test]
    fn prune_closed_lane_states_drops_closed_and_keeps_open_and_bare() {
        let mut states = BTreeMap::new();
        states.insert("bare".into(), State::default());
        states.insert("sweep:c-1".into(), State::default());
        states.insert("sweep:c-2".into(), State::default());
        let open = BTreeSet::from(["c-1".to_string()]);
        prune_closed_lane_states(&mut states, &open);
        assert!(states.contains_key("bare"));
        assert!(states.contains_key("sweep:c-1"));
        assert!(!states.contains_key("sweep:c-2"));
    }

    #[test]
    fn list_displays_all_open_composite_lane_states() {
        let now: jiff::Zoned = "2026-09-24T10:00:00+00:00[UTC]".parse().unwrap();
        let sweep = parse("sweep", "+++\nschedule = \"every 20m\"\nlane = \"all-open\"\n+++\nCheck.").unwrap();
        let plain = parse("daily", "+++\nschedule = \"every 1h\"\n+++\nCheck.").unwrap();
        let mut states = States::new();
        states.insert(
            "sweep:c-1".into(),
            State { last_run: "2026-09-24T09:50:00Z".into(), quiet: 1, ..State::default() },
        );
        states.insert(
            "sweep:c-2".into(),
            State { last_run: "2026-09-24T09:40:00Z".into(), no_coordinator: 2, ..State::default() },
        );
        let lines = format_list_lines(&[sweep, plain], &[], &states, &now);
        assert_eq!(lines.len(), 3, "{lines:#?}");
        assert!(lines[0].starts_with("sweep\tc-1\t"), "{}", lines[0]);
        assert!(lines[0].contains("2026-09-24 09:50"), "{}", lines[0]);
        assert!(lines[1].starts_with("sweep\tc-2\t"), "{}", lines[1]);
        assert!(lines[1].contains("skipped: no coordinator (2 run(s))"), "{}", lines[1]);
        assert!(lines[2].starts_with("daily\tdefault\t"), "{}", lines[2]);
        assert!(lines[2].contains("last never"), "{}", lines[2]);
    }

    #[test]
    fn routine_parses_always_and_weekdays_and_rejects_invalid_days() {
        let default_r = parse("plain", "+++\nschedule = \"daily 09:00\"\n+++\nGo.").unwrap();
        assert!(!default_r.always);
        assert!(default_r.weekdays.is_empty());

        let r = parse(
            "briefing",
            "+++\nschedule = \"daily 09:00\"\nalways = true\nweekdays = [5, 1, 2, 3, 4, 5]\n+++\nReport.",
        )
        .unwrap();
        assert!(r.always);
        assert_eq!(r.weekdays, vec![1, 2, 3, 4, 5]);

        assert!(parse("zero", "+++\nschedule = \"daily 09:00\"\nweekdays = [0]\n+++\nGo.").is_err());
        assert!(parse("eight", "+++\nschedule = \"daily 09:00\"\nweekdays = [1, 8]\n+++\nGo.").is_err());
    }

    #[test]
    fn daily_with_weekdays_skips_weekend_and_lands_on_monday() {
        // 2026-09-25 is Friday, 2026-09-26 is Saturday, 2026-09-27 is Sunday, 2026-09-28 is Monday.
        let schedule = Schedule::Daily(9, 0);
        let mon_fri = [1, 2, 3, 4, 5];
        let fri_run: jiff::Timestamp = "2026-09-25T09:00:05Z".parse().unwrap();

        let sat = zoned("2026-09-26T10:00:00+00:00[UTC]");
        let sun = zoned("2026-09-27T10:00:00+00:00[UTC]");
        let mon_before = zoned("2026-09-28T08:59:00+00:00[UTC]");
        let mon_at = zoned("2026-09-28T09:00:00+00:00[UTC]");

        assert!(!is_due(&schedule, &mon_fri, fri_run, &sat));
        assert!(!is_due(&schedule, &mon_fri, fri_run, &sun));
        assert!(!is_due(&schedule, &mon_fri, fri_run, &mon_before));
        assert!(is_due(&schedule, &mon_fri, fri_run, &mon_at));

        assert_eq!(
            next_run(&schedule, &mon_fri, Some(fri_run), &sat),
            Some("2026-09-28T09:00:00Z".parse().unwrap())
        );
        assert_eq!(
            next_run(&schedule, &mon_fri, None, &sat),
            Some("2026-09-28T09:00:00Z".parse().unwrap())
        );
    }

    #[test]
    fn every_with_weekdays_checks_local_weekday_and_skips_off_days() {
        let schedule = Schedule::Every(3600);
        let mon_fri = [1, 2, 3, 4, 5];
        let fri_late: jiff::Timestamp = "2026-09-25T23:30:00Z".parse().unwrap();
        let sat = zoned("2026-09-26T10:00:00+00:00[UTC]");
        let mon = zoned("2026-09-28T00:00:00+00:00[UTC]");

        assert!(!is_due(&schedule, &mon_fri, fri_late, &sat));
        assert!(is_due(&schedule, &mon_fri, fri_late, &mon));
        assert_eq!(
            next_run(&schedule, &mon_fri, Some(fri_late), &sat),
            Some("2026-09-28T00:00:00Z".parse().unwrap())
        );
    }

    #[test]
    fn list_displays_always_and_weekdays_without_changing_plain_routines() {
        let now = zoned("2026-09-26T10:00:00+00:00[UTC]");
        let briefing = parse(
            "briefing",
            "+++\nschedule = \"daily 09:00\"\nalways = true\nweekdays = [1, 2, 3, 4, 5]\n+++\nReport.",
        )
        .unwrap();
        let plain = parse("sweep", "+++\nschedule = \"every 20m\"\n+++\nCheck.").unwrap();
        let lines = format_list_lines(&[briefing, plain], &[], &States::new(), &now);
        assert_eq!(
            lines[0],
            "briefing\tdefault\tdaily 09:00 (Mon-Fri)\tenabled\tprompt only, always\tlast never · next 2026-09-28 09:00"
        );
        assert_eq!(
            lines[1],
            "sweep\tdefault\tevery 20m\tenabled\tprompt only, quiet-when-unchanged\tlast never · next 2026-09-26 10:20"
        );
    }
}
