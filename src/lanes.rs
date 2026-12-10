//! Lanes: several coordinators in one project, and how a pane says which one
//! it is. See `docs/lanes.md`.
//!
//! A **lane** is one line of work inside one project: its own coordinator
//! instance, its own slice of TASKS.md, its own inbox. The registry
//! `.state/lanes.json` is the source of truth; `coordinator.json` is a *view*
//! of its default lane ([`Registry::default_coordinator`], used by
//! [`crate::project::Project::coordinator`]).
//!
//! Identity is **declared, not inferred**. [`resolve`] answers "which lane is
//! this pane?" through the five rules of `docs/lanes.md` §5.2, in order, and
//! it is three-valued: a pane that cannot be classified comes back
//! [`LaneResolution::Ambiguous`] rather than a guess. Rule 4 — several lanes
//! and no positive signal — is a *refusal*, and the `Coordinators:` line of
//! `hp context` ([`identity_line`]) is what makes that refusal visible every
//! turn (§5.4). The failure this exists for was a standing one: both identity
//! signals dead, nudges silently stopped for a week, nothing logged, no
//! transition to catch. So the line is printed whether or not anything
//! resolved, and an ambiguous entry carries the command that fixes it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::Agent;
use crate::paths::Ctx;
use crate::project::{self, Coordinator, Project};

/// The registry file, under the project's `.state/`.
pub const REGISTRY_FILE: &str = "lanes.json";
/// `coordinator.json`, still the store of the shared session and folder
/// fields, and still the only record a pre-lane project has.
pub const COORDINATOR_FILE: &str = "coordinator.json";
/// The handle the synthesized first lane carries.
pub const DEFAULT_NAME: &str = "default";
/// The pane token a coordinator claims its lane with (§5.1). Its value is a
/// lane **id**, so a rename can never make a token lie.
pub const TOKEN: &str = "hp_lane";
/// The lane id a `lane` field means when it is empty (§10): every
/// `Thread.lane` and `inbox::Item.lane` written before lanes existed.
pub const FALLBACK_ID: &str = "c-1";

pub fn registry_path(project: &Project) -> PathBuf {
    project.state_dir().join(REGISTRY_FILE)
}

/// True when the project has a lane registry on disk. Callers ask this before
/// they let lanes change anything, so a project that never used one behaves
/// exactly as it did before lanes existed.
pub fn exists(project: &Project) -> bool {
    registry_path(project).is_file()
}

/// Whether lane-aware code may split this project into lanes. This is the
/// single switch behind the compatibility promise (§10): a project with no
/// `lanes.json` keeps today's single-file, single-value paths byte for byte,
/// and only a project that really has a registry is sharded. Callers must use
/// this instead of repeating `exists()` at every decision point.
pub fn split_in_use(project: &Project) -> bool {
    exists(project)
}

/// The id an empty `lane` field means: the project's default lane (§10).
/// Without a registry this is the synthesized `c-1`, which is what every
/// pre-lane record already means.
pub fn default_lane_id(project: &Project) -> String {
    Registry::for_project(project)
        .default_lane()
        .map(|lane| lane.id.clone())
        .unwrap_or_else(|| FALLBACK_ID.to_string())
}

/// Whether a write belongs in `coordinator.json`: that file is the **default
/// lane's** single-record view (§10) — what an older binary and
/// [`Project::coordinator`](crate::project::Project::coordinator)'s
/// no-registry fallback read — so only the default lane writes it. Every other
/// lane's instance lives in `lanes.json` alone.
///
/// A project with no registry has one lane, and that lane *is* the file: the
/// old behavior, byte for byte. An empty `lane_id` means the default lane,
/// like an empty `Thread.lane`.
///
/// This is the guard that was missing on 2026-11-26: `open law --lane` opened a
/// second coordinator and rewrote the default line's pane, session and profile
/// with its own, so the next `open law` resumed **another coordinator's**
/// conversation and the 4.8MB original was unreachable.
pub fn writes_default_record(project: &Project, lane_id: &str) -> bool {
    if !exists(project) {
        return true;
    }
    lane_id.is_empty() || Registry::for_project(project).is_default(lane_id)
}

/// The project home as an identity question sees it: the folder
/// `coordinator.json` records (the canonical path `open` wrote), else the
/// canonical folder. The same string the old `works_in` test compared against.
pub fn project_home(project: &Project) -> String {
    read_coordinator(project)
        .map(|record| record.cwd)
        .filter(|cwd| !cwd.is_empty())
        .unwrap_or_else(|| project.canonical_dir().to_string_lossy().into_owned())
}

/// The lane label a coordinator row shows after ` · `, or `None` when the row
/// stays the project name. The gate is the **registry**, not the number of
/// lanes (`docs/lanes.md` §9): a project that never wrote `lanes.json` keeps
/// today's row byte for byte, while a project with lanes shows them even when
/// it has only one and even when that one is the default — otherwise two lanes
/// would be two identical rows again. A pane that resolved to no lane (an
/// `Ambiguous` one) gets no label: inventing one would be a guess.
pub fn display_label(project: &Project, lane_id: Option<&str>) -> Option<String> {
    if !split_in_use(project) {
        return None;
    }
    let lane_id = lane_id.filter(|id| !id.is_empty())?;
    let registry = Registry::for_project(project);
    registry.get(lane_id).map(|lane| if lane.label.is_empty() { lane.name.clone() } else { lane.label.clone() })
}

/// The lane's position for `grouping::coordinator_key` (`docs/lanes.md` §9):
/// the default lane first, then the rest in registry order, which is
/// declaration order. Panes break ties inside a lane.
///
/// `None` when the project has no registry, so the key keeps its two-part
/// shape. With a registry, a pane that resolved to no lane (an `Ambiguous`
/// one) ranks after every lane: it is shown, but never claims a lane.
/// Whether a thread's `lane` field belongs to an **open** lane, for the views
/// that leave a closed lane out (`overview`, `needs-you`, the sidebar).
/// Without a registry every thread is visible — the pre-lane answer — and an
/// empty field is the default lane (§10).
pub fn thread_visible(project: &Project, lane: &str) -> bool {
    if !split_in_use(project) {
        return true;
    }
    Registry::for_project(project).lane_of(lane).is_some_and(|lane| lane.is_open())
}

/// Whether a coordinator pane's lane may still have a sidebar row / be counted:
/// every pane when there is no registry; with one, only panes whose lane is
/// open. A pane with no lane is an `Ambiguous` one and stays visible — it is
/// somebody, and `Coordinators:` says what to do about it.
/// Every **open** lane's Space, for `spaces::empty`: a lane protects the Space
/// its coordinator lives in, so the home is never offered for closing while a
/// lane still runs there (`docs/lanes.md` §9). A closed lane protects nothing
/// (§6.4).
///
/// The ticker's live view comes first because it is the only place a lane's own
/// Space can differ from the shared record (every lane lives in the home by
/// decision 1, but a later placement mode may not); the record is the fallback
/// for a lane whose pane is gone. Without a registry this is exactly the one
/// Space `Project::coordinator()` names today.
pub fn open_spaces(project: &Project) -> Vec<String> {
    if !split_in_use(project) {
        return project.coordinator().map(|record| record.workspace_id).filter(|id| !id.is_empty()).into_iter().collect();
    }
    let registry = Registry::for_project(project);
    let live = crate::coordinator::live(project);
    let mut out: Vec<String> = Vec::new();
    for lane in registry.open_lanes() {
        let mut found = false;
        for pane in live.iter().filter(|pane| pane.lane == lane.id || (!lane.pane_id.is_empty() && pane.pane_id == lane.pane_id)) {
            if !pane.workspace_id.is_empty() {
                found = true;
                if !out.contains(&pane.workspace_id) {
                    out.push(pane.workspace_id.clone());
                }
            }
        }
        if !found {
            let space = registry.coordinator_for(project, lane).workspace_id;
            if !space.is_empty() && !out.contains(&space) {
                out.push(space);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Open,
    /// Retired by `hp lane close`: the record, its id and its history stay,
    /// but the lane takes no `context` section, no sidebar row and no nudge.
    /// Closing is not deleting, and a closed lane whose pane still runs stays
    /// on the `Coordinators:` line, marked `closed`.
    Closed,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Closed => "closed",
        }
    }
}

impl Serialize for Status {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Status {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Status, D::Error> {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "closed" => Status::Closed,
            // Anything else — including a value a future version invents —
            // reads as open, the safe direction: an open lane is still nudged.
            _ => Status::Open,
        })
    }
}

/// One lane: the identity of a line of work, and the last place its
/// coordinator was seen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Lane {
    /// `c-<n>`, allocated from [`Registry::next`]. The identity: never reused,
    /// never renumbered, never derived from a name — so an id quoted in an old
    /// report can never point at some other lane.
    pub id: String,
    /// The CLI handle (`--lane fix`). Unique per project among open lanes.
    pub name: String,
    /// The display name: sidebar, tab, Space label.
    pub label: String,
    /// The lane's default coordinator profile. Empty falls back to the
    /// project's own `coordinator_profile`.
    pub profile: String,
    pub status: Status,
    /// The last known coordinator instance. A *hint* for rule 2, refreshed by
    /// the ticker — never the identity itself.
    pub pane_id: String,
    /// The name this lane's coordinator was started under (`hpc-<slug>-N`),
    /// recorded when the lane is opened, adopted or assigned. Without it a lane
    /// whose terminal is gone forgets its own name, and the next lane is
    /// handed the same one: law's `c-3` and `c-4` were both `hpc-law-1` on
    /// 2026-11-26, which is what let a repair read one lane's pane as the
    /// other's. Empty on a record written before this field existed; the
    /// shared `coordinator.json` name stands in for it then.
    pub agent_name: String,
    pub agent_session: String,
    /// The harness kind that produced `agent_session` (e.g. `"pi"`, `"agy"`).
    /// Empty on older records; guards against passing a session from one
    /// harness to another when `profile` changes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_session_kind: String,
    /// When `hp lane close` ran.
    pub closed: String,
    /// When the lane last did anything: the default-lane election of §6.4
    /// keys on it.
    pub last_active: String,
}

impl Lane {
    /// The token value claiming this lane. An empty id reports no token at
    /// all, so a half-written record can never claim lane `c-`.
    pub fn token_value(&self) -> Option<&str> {
        (!self.id.is_empty()).then_some(self.id.as_str())
    }

    pub fn is_open(&self) -> bool {
        self.status == Status::Open
    }
}

/// The registry: every lane of one project, which one is the default, and the
/// counter ids are allocated from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Registry {
    pub lanes: Vec<Lane>,
    /// The id of the default lane.
    pub default: String,
    /// The `c-<n>` counter. It only moves forward: an id is never reused, not
    /// after a close.
    pub next: u32,
}

/// Atomically copies pre-lane `.state/inbox-seen.json` into
/// `.state/inbox-seen/c-1.json` when the per-lane file does not yet exist.
/// Called under `project.lock()` before publishing `lanes.json`.
fn migrate_inbox_seen(project: &Project) -> Result<()> {
    let old_seen = project.state_dir().join("inbox-seen.json");
    let new_seen_dir = project.state_dir().join("inbox-seen");
    let new_seen = new_seen_dir.join(format!("{FALLBACK_ID}.json"));
    if old_seen.is_file() && !new_seen.exists() {
        let bytes = std::fs::read(&old_seen)
            .with_context(|| format!("could not read {}", old_seen.display()))?;
        std::fs::create_dir_all(&new_seen_dir)
            .with_context(|| format!("could not create {}", new_seen_dir.display()))?;
        project::write_atomic(&new_seen, &bytes)
            .with_context(|| format!("could not write {}", new_seen.display()))?;
    }
    Ok(())
}

impl Registry {
    /// Reads `.state/lanes.json`, or `None` when there is no registry — the
    /// project is a pre-lane one — or when the file does not parse. A broken
    /// registry must not make every command fail; it is reported by `doctor`
    /// and reads as "no lanes", which keeps the old identity rules working.
    pub fn load(project: &Project) -> Option<Registry> {
        project::read_json(&registry_path(project))
    }

    /// Writes the registry. The caller holds `project.lock()`: this is the
    /// only writer and the file is written nowhere else.
    pub fn save(&self, project: &Project) -> Result<()> {
        project::write_json(&registry_path(project), self)
    }

    /// The registry as lanes see it: the file when it exists, else one
    /// synthesized **in memory** from `coordinator.json` (§10). The read path
    /// writes nothing — a ticker, a `context` or a `lane list` must not create
    /// state nobody asked for. [`Registry::ensure_written`] is the write path,
    /// called by `open` (and by an explicit `lane adopt`).
    pub fn for_project(project: &Project) -> Registry {
        Registry::load(project).unwrap_or_else(|| Registry::synthesized(project))
    }

    /// The one-lane registry a pre-lane project is treated as having.
    pub fn synthesized(project: &Project) -> Registry {
        Registry::from_coordinator(project, read_coordinator(project).as_ref())
    }

    /// `c-1`, named `default`, labelled with the project's display name,
    /// holding the recorded coordinator's instance hints.
    pub fn from_coordinator(project: &Project, record: Option<&Coordinator>) -> Registry {
        let record = record.cloned().unwrap_or_default();
        Registry {
            lanes: vec![Lane {
                id: FALLBACK_ID.to_string(),
                name: DEFAULT_NAME.to_string(),
                label: project_label(project),
                profile: record.profile.clone(),
                status: Status::Open,
                pane_id: record.pane_id.clone(),
                agent_name: record.agent_name.clone(),
                agent_session: record.agent_session.clone(),
                agent_session_kind: record.agent_session_kind.clone(),
                closed: String::new(),
                last_active: record.updated.clone(),
            }],
            default: FALLBACK_ID.to_string(),
            next: 2,
        }
    }

    /// Writes the synthesized registry once, under the project lock. Returns
    /// whether it wrote. `open` calls this before it acts on a lane; a read
    /// must never be the thing that creates the file.
    pub fn ensure_written(project: &Project) -> Result<bool> {
        if exists(project) {
            return Ok(false);
        }
        let _lock = project.lock()?;
        // Re-read under the lock: another command may have written meanwhile.
        if exists(project) {
            return Ok(false);
        }
        let registry = Registry::synthesized(project);
        // Preserve pre-lane inbox-seen state under the default lane *before*
        // publishing `lanes.json`, so seen items are not nudged a second time.
        migrate_inbox_seen(project)?;
        registry.save(project)?;
        Ok(true)
    }

    /// Read-modify-write of the registry under the project lock, for the
    /// commands that own a lane (`open --lane`, `lane adopt`, ...). Returns
    /// `None` when the project has no registry: creating one is `open`'s job
    /// (or `lane adopt`'s explicit `ensure_written`), never a read path's.
    pub fn update<F>(project: &Project, change: F) -> Result<Option<Registry>>
    where
        F: FnOnce(&mut Registry),
    {
        if !exists(project) {
            return Ok(None);
        }
        let _lock = project.lock()?;
        let Some(mut registry) = Registry::load(project) else {
            return Ok(None);
        };
        change(&mut registry);
        registry.save(project)?;
        Ok(Some(registry))
    }

    /// Elects the default lane of §6.4 over the currently open lanes: newest
    /// `last_active`, ties by lowest id, and when no lane is open, `c-1` is
    /// reopened. Returns the id that is now the default.
    pub fn elect_default(&mut self, project: &Project) -> String {
        if let Some(lane) = self.open_lanes().into_iter().max_by(|a, b| a.last_active.cmp(&b.last_active).then_with(|| b.id.cmp(&a.id))) {
            self.default = lane.id.clone();
            return self.default.clone();
        }
        if let Some(lane) = self.lanes.iter_mut().find(|lane| lane.id == FALLBACK_ID) {
            lane.status = Status::Open;
            self.default = lane.id.clone();
            return self.default.clone();
        }
        let lane = Lane {
            id: FALLBACK_ID.to_string(),
            name: DEFAULT_NAME.to_string(),
            label: project_label(project),
            status: Status::Open,
            ..Lane::default()
        };
        self.default = lane.id.clone();
        self.lanes.insert(0, lane);
        self.next = self.next.max(2);
        self.default.clone()
    }

    pub fn get(&self, id: &str) -> Option<&Lane> {
        self.lanes.iter().find(|l| l.id == id)
    }

    pub fn open_lanes(&self) -> Vec<&Lane> {
        self.lanes.iter().filter(|l| l.is_open()).collect()
    }

    /// The lane a `lane` field means: the id it names when it names one, else
    /// the default lane. An empty field is the default lane, so records
    /// written before lanes existed need no migration (§10).
    pub fn lane_of(&self, field: &str) -> Option<&Lane> {
        if field.is_empty() {
            self.default_lane()
        } else {
            self.get(field)
        }
    }

    /// The default lane: the id the registry names, while it is still an open
    /// lane. A closed or unknown default falls to the open lane with the
    /// newest `last_active`, ties by lowest id; when no lane is open, `c-1` is
    /// the default again — a project always has one (§6.4).
    pub fn default_lane(&self) -> Option<&Lane> {
        if let Some(lane) = self.get(&self.default).filter(|l| l.is_open()) {
            return Some(lane);
        }
        self.open_lanes()
            .into_iter()
            .max_by(|a, b| a.last_active.cmp(&b.last_active).then_with(|| b.id.cmp(&a.id)))
            .or_else(|| self.get(FALLBACK_ID))
    }

    /// The lane `--lane <handle>` names: by `id` first (an id is a handle that
    /// never changes), then by `name`, then by `label`.
    pub fn find(&self, handle: &str) -> Option<&Lane> {
        self.position(handle).map(|index| &self.lanes[index])
    }

    /// The **position** of the lane `handle` names, in [`Registry::find`]'s
    /// order. Positions, not ids, identify one lane: two lanes can share an id
    /// (law has two `c-1` since 2026-11-17, the second empty and created later),
    /// and every operation that compared ids landed on the first of them — so
    /// `lane close coordinator2` counted the default lane's threads and refused,
    /// and `lane open coordinator2` flipped the wrong record.
    pub fn position(&self, handle: &str) -> Option<usize> {
        self.lanes
            .iter()
            .position(|lane| lane.id == handle)
            .or_else(|| self.lanes.iter().position(|lane| lane.name == handle))
            .or_else(|| self.lanes.iter().position(|lane| lane.label == handle))
    }

    pub fn is_default(&self, id: &str) -> bool {
        self.default_lane().is_some_and(|lane| lane.id == id)
    }

    /// The ids more than one lane holds, in registry order, each with the
    /// handles (`name`, else the id) of every lane that holds it. Empty when
    /// the file is sane.
    ///
    /// An id is the identity, so two records answering to `c-1` are not a
    /// tidiness problem: every lookup by id (`get`, `lane_of`, `sync_instance`,
    /// the ticker's route) silently lands on the first of them, and a token
    /// `hp_lane=c-1` names both. law's `lanes.json` held two on 2026-11-26
    /// (a `default` open lane and a `coordinator2` closed one), so this is
    /// reported instead of resolved: `lane list` prints it, `open` refuses, and
    /// the ticker writes one `config-error` item.
    pub fn duplicate_ids(&self) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for lane in self.lanes.iter().filter(|lane| !lane.id.is_empty()) {
            let handle = if lane.name.is_empty() { lane.id.clone() } else { lane.name.clone() };
            match out.iter_mut().find(|(id, _)| id == &lane.id) {
                Some((_, handles)) => handles.push(handle),
                None => out.push((lane.id.clone(), vec![handle])),
            }
        }
        out.retain(|(_, handles)| handles.len() > 1);
        out
    }

    /// The open lanes that record the **same pane**, in registry order, each
    /// with the handles of every lane that records it. Empty when every lane
    /// has its own pane.
    ///
    /// Two lanes pointing at one pane is not a tidiness problem either: the
    /// pane carries one `hp_lane` token, so one of the two lanes has no
    /// coordinator at all while its record says it has one, and a repair pass
    /// that trusts the records writes the label of whichever lane it visits
    /// last. law's `lanes.json` held it on 2026-11-26 (`c-3` and `c-4` both on
    /// `hp-coordinator-3eec69`, after a repair claimed one lane's pane for the
    /// other). Reported, never resolved: which lane the pane serves is the
    /// user's knowledge.
    pub fn duplicate_panes(&self) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for lane in self.lanes.iter().filter(|lane| lane.is_open() && !lane.pane_id.is_empty()) {
            let handle = if lane.name.is_empty() { lane.id.clone() } else { lane.name.clone() };
            match out.iter_mut().find(|(pane, _)| pane == &lane.pane_id) {
                Some((_, handles)) => handles.push(handle),
                None => out.push((lane.pane_id.clone(), vec![handle])),
            }
        }
        out.retain(|(_, handles)| handles.len() > 1);
        out
    }

    /// The ids of every open lane that records a pane another open lane also
    /// records. A repair or a refresh leaves those lanes exactly as they are:
    /// moving the record or rewriting the label of a shared pane is how the
    /// second lane would "win" the pane by accident.
    pub fn lanes_sharing_a_pane(&self) -> BTreeSet<String> {
        let shared: BTreeSet<String> = self.duplicate_panes().into_iter().map(|(pane, _)| pane).collect();
        self.lanes
            .iter()
            .filter(|lane| lane.is_open() && shared.contains(&lane.pane_id))
            .map(|lane| lane.id.clone())
            .collect()
    }

    /// The sentence `lane list` prints for open lanes that record one pane —
    /// `None` when there is nothing to fix. The two fixes are the user's
    /// (`hp lane adopt` in that pane, or `hp lane close`), so this only says
    /// what the file holds.
    pub fn duplicate_pane_message(&self) -> Option<String> {
        let duplicates = self.duplicate_panes();
        if duplicates.is_empty() {
            return None;
        }
        let shown: Vec<String> = duplicates
            .iter()
            .map(|(pane, handles)| format!("{pane} is recorded by {} lanes ({})", handles.len(), handles.join(", ")))
            .collect();
        Some(format!(
            "lane records share a coordinator pane: {}; only the pane's own `{TOKEN}` says which lane runs in it — return the pane to its lane (`hp lane adopt <id>` in that pane) or retire the other (`hp lane close <id>`)",
            shown.join("; ")
        ))
    }

    /// The sentence `lane list`, `context` and `open` print for a registry that
    /// names one id twice — `None` when there is nothing to fix. The fix is
    /// deliberately manual: which of the two records is the real lane is the
    /// user's knowledge, not something a renumbering guess may decide.
    pub fn duplicate_message(&self) -> Option<String> {
        let duplicates = self.duplicate_ids();
        if duplicates.is_empty() {
            return None;
        }
        let shown: Vec<String> = duplicates
            .iter()
            .map(|(id, handles)| {
                let times = if handles.len() == 2 { "twice".to_string() } else { format!("{} times", handles.len()) };
                format!("{id} appears {times} ({})", handles.join(", "))
            })
            .collect();
        Some(format!(
            "lane ids are not unique: {}; fix .state/{REGISTRY_FILE} by hand or with the coordinator's help",
            shown.join("; ")
        ))
    }

    /// Allocate `c-<n>` and append the lane; the caller fills in what a
    /// registry cannot know and holds `project.lock()`.
    ///
    /// The id always comes from [`Registry::alloc_id`]: `next` moves on and an
    /// id the registry already holds is never handed out again, whatever the
    /// new lane's name or label is. A `create` that reused an existing lane by
    /// name would break the one promise ids make (a quoted `c-2` means that
    /// lane forever); it is what produced law's two `c-1` records.
    pub fn create(&mut self, name: &str, label: &str) -> &mut Lane {
        let id = self.alloc_id();
        self.lanes.push(Lane {
            id,
            name: name.to_string(),
            label: label.to_string(),
            ..Lane::default()
        });
        self.lanes.last_mut().expect("just pushed")
    }

    /// The next id. The counter moves past it even if the lane is then thrown
    /// away: an allocated id never comes back.
    ///
    /// An id the registry already holds is skipped, whatever the counter says: a
    /// registry whose counter was never moved on (`"next": 0` beside a live
    /// `c-1`, which `ensure_written` used to leave behind) handed out `c-1` a
    /// second time — law's `lanes.json` has two of them since 2026-11-17, and
    /// `lane list` printed the same lane twice and `routes` nudged it twice.
    pub fn alloc_id(&mut self) -> String {
        loop {
            let n = self.next.max(1);
            self.next = n.saturating_add(1);
            let id = format!("c-{n}");
            if !self.lanes.iter().any(|lane| lane.id == id) {
                return id;
            }
        }
    }

    /// The `Coordinator` a lane's pane is recorded as: the instance fields
    /// (pane, session, profile) from the lane, the shared ones (socket,
    /// session name, Space, tab, agent kind, folder, agent name) from
    /// `coordinator.json`, which still describes the project's session. This
    /// is the compatibility view of §10: it keeps the sixty-odd call sites of
    /// `Project::coordinator()` working while lanes exist.
    pub fn coordinator_for(&self, project: &Project, lane: &Lane) -> Coordinator {
        let shared = read_coordinator(project).unwrap_or_default();
        // The lane's own name when it has one: `coordinator.json` describes the
        // default lane's coordinator, and handing that name to every lane is
        // how two lines came to answer to `hpc-law-1` at once.
        let agent_name = if lane.agent_name.is_empty() { shared.agent_name } else { lane.agent_name.clone() };
        // Prefer the lane's own harness when recorded (`agent_session_kind` or a
        // built-in profile name), and do not inherit the default lane's harness
        // when this lane runs a different profile.
        let agent = if !lane.agent_session_kind.is_empty() {
            crate::agents::canonical_kind(&lane.agent_session_kind).to_string()
        } else if crate::agents::is_kind(&lane.profile) {
            lane.profile.clone()
        } else if lane.id == self.default || lane.profile.is_empty() || lane.profile == shared.profile {
            shared.agent
        } else {
            String::new()
        };
        Coordinator {
            socket: shared.socket,
            workspace_id: shared.workspace_id,
            tab_id: shared.tab_id,
            pane_id: lane.pane_id.clone(),
            agent_name,
            cwd: shared.cwd,
            agent,
            profile: lane.profile.clone(),
            agent_session: lane.agent_session.clone(),
            agent_session_kind: lane.agent_session_kind.clone(),
            updated: lane.last_active.clone(),
        }
    }

    /// The default lane as a `Coordinator`. `None` only when the project has
    /// no lane at all to read as one.
    pub fn default_coordinator(&self, project: &Project) -> Option<Coordinator> {
        self.default_lane().map(|lane| self.coordinator_for(project, lane))
    }

    /// Every pane of this project that looks like a coordinator, with the rule
    /// it claimed a lane by. Read-only: `context` and `lane list` print the
    /// same facts from this (§5.4, §6.3). `agents` is a whole session's list,
    /// so panes of other projects are in it and are filtered out here.
    ///
    /// A pane **working in the project folder** is always kept, even when no
    /// lane claims it: the line's job is to show every pane that looks like a
    /// coordinator, and §5.4 gives that case its own rule word.
    pub fn sightings(&self, agents: &[Agent], project_home: &str, slug: &str) -> Vec<Sighting> {
        agents
            .iter()
            .filter(|agent| ours(agent, slug))
            .filter_map(|agent| {
                let resolution = resolve(self, agent, project_home, slug);
                let in_folder = !project_home.is_empty() && crate::core::own_dir(&agent.cwd, &agent.foreground_cwd) == project_home;
                (!resolution.is_none() || in_folder).then(|| Sighting {
                    pane_id: agent.pane_id.clone(),
                    agent: agent.agent.clone(),
                    agent_status: agent.agent_status.clone(),
                    agent_status_msg: agent.agent_status_msg.clone(),
                    workspace_id: agent.workspace_id.clone(),
                    resolution,
                })
            })
            .collect()
    }
}

/// Reads `coordinator.json` directly, bypassing the delegation in
/// `Project::coordinator()`, which reads the lanes and would recurse.
pub(crate) fn read_coordinator(project: &Project) -> Option<Coordinator> {
    project::read_json(&project.state_dir().join(COORDINATOR_FILE))
}

/// The label the synthesized lane shows: the project's display name, the same
/// one `labels::coordinator_display` and the home Space label use.
fn project_label(project: &Project) -> String {
    project.display_name()
}

/// The rule [`resolve`] answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// The pane's own `hp_lane` token (§5.1): the only signal that means what
    /// it says.
    Token,
    /// The registry's recorded `pane_id` *and* native session id — survives a
    /// restart and a tab move, while a recycled pane id without it fails.
    Record,
    /// The pane works in the project home and the project has exactly one
    /// open lane: the old behaviour, kept for projects that have one lane.
    Dir,
}

impl Rule {
    pub fn as_str(&self) -> &'static str {
        match self {
            Rule::Token => "token",
            Rule::Record => "record",
            Rule::Dir => "dir",
        }
    }
}

/// The three-valued answer to "whose coordinator is this pane?" (§5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneResolution {
    Known { lane: String, rule: Rule },
    /// Several lanes could claim the pane and no positive signal says which.
    /// Never treated as the default lane, never nudged, never prompted, never
    /// assigned — but it *is* a live coordinator, so the project is never
    /// declared coordinator-less.
    Ambiguous { reason: String },
    /// Not a coordinator of this project at all.
    None,
}

impl LaneResolution {
    pub fn is_none(&self) -> bool {
        self == &LaneResolution::None
    }

    #[cfg(test)]
    pub fn is_ambiguous(&self) -> bool {
        matches!(self, LaneResolution::Ambiguous { .. })
    }

    pub fn rule(&self) -> Option<Rule> {
        match self {
            LaneResolution::Known { rule, .. } => Some(*rule),
            _ => None,
        }
    }

    /// The lane id, when the answer names one. An ambiguous answer names
    /// nothing: that is the point of rule 4.
    pub fn lane_id(&self) -> Option<&str> {
        match self {
            LaneResolution::Known { lane, .. } => Some(lane),
            _ => None,
        }
    }

    /// Liveness on its own (`docs/lanes.md` §5.2): an ambiguous pane **is** a
    /// coordinator, so a project is never declared coordinator-less and its
    /// routines and nudges never stall in silence. It is never *given*
    /// anything: routing asks for [`LaneResolution::lane_id`] and refuses on
    /// the ambiguous answer. This is what makes the refusal safe.
    pub fn counts_as_coordinator(&self) -> bool {
        !self.is_none()
    }
}

fn token_of(agent: &Agent) -> Option<&str> {
    agent
        .tokens
        .get(TOKEN)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// True when the pane's own report names no project, or names `slug`: a pane
/// another project owns is never this project's coordinator, whatever its
/// directory says. Lane ids are unique only inside one project — `law` and
/// `rexa` both have a `c-1` — so this is what stops one lane's claim from
/// answering to another project's lane table.
pub(crate) fn ours(agent: &Agent, slug: &str) -> bool {
    agent
        .tokens
        .get(crate::labels::PROJECT_TOKEN)
        .is_none_or(|owner| owner == slug)
}

/// §5.2, all five rules, in order. `project_home` is the project's canonical
/// folder — the same string `Coordinator::cwd` stores — and `slug` its slug.
///
/// A pane whose own report names a **different** project is never ours: a lane
/// id is unique inside one project, not across a session (`law` and `rexa` both
/// have a `c-1`), and every pane of a project carries `hp_project`, so that is
/// the token that says whose claim to read. Without this guard one lane's
/// coordinator would answer to another project's default lane and events would
/// be misfiled again — the very thing lanes exist to stop.
pub fn resolve(registry: &Registry, agent: &Agent, project_home: &str, slug: &str) -> LaneResolution {
    if !ours(agent, slug) {
        return LaneResolution::None;
    }
    // 1. The pane's own token: written by the process that knows.
    if let Some(id) = token_of(agent) {
        return match registry.get(id) {
            Some(lane) => LaneResolution::Known {
                lane: lane.id.clone(),
                rule: Rule::Token,
            },
            // A token naming a lane the registry does not have is a stale or
            // hand-written claim: it says "a coordinator" but not "which".
            // Inventing a lane from it would be a guess, so it refuses.
            None => LaneResolution::Ambiguous {
                reason: format!("token {TOKEN}={id} names no lane — run `hp lane adopt <lane>` in it or fix {}", REGISTRY_FILE),
            },
        };
    }
    // 2. The recorded instance: pane id *and* native session id. The session
    // is what stops a recycled pane id from counting.
    if !agent.pane_id.is_empty() {
        let session = agent.session_id();
        if !session.is_empty()
            && let Some(lane) = registry
                .lanes
                .iter()
                .find(|l| !l.pane_id.is_empty() && l.pane_id == agent.pane_id && l.agent_session == session)
        {
            return LaneResolution::Known {
                lane: lane.id.clone(),
                rule: Rule::Record,
            };
        }
    }
    // 3 and 4. The directory. It carries information only when one open lane
    // exists: every lane's coordinator works in the same home (decision 1),
    // so with two the folder says nothing and the answer is a refusal that
    // names the command which fixes it — not `max_by_key` picking one.
    if !project_home.is_empty() && crate::core::own_dir(&agent.cwd, &agent.foreground_cwd) == project_home {
        let open = registry.open_lanes();
        return match open.len() {
            1 => LaneResolution::Known {
                lane: open[0].id.clone(),
                rule: Rule::Dir,
            },
            // Not exactly one open lane to claim it, and nothing else does:
            // the folder says "a coordinator" and no lane owns the claim. It
            // stays unassigned — printed by [`Registry::sightings`] and by the
            // identity line, never folded into the default lane.
            0 => LaneResolution::None,
            n => LaneResolution::Ambiguous {
                reason: format!("no token, no record match, {n} open lanes share this folder — run `hp lane adopt <lane>` in it"),
            },
        };
    }
    // 5. An agent in a worktree or a thread folder is a thread; an agent
    // nowhere near the project and claimed by no lane is nobody's.
    LaneResolution::None
}

/// Resolve a pane against its project: the registry on disk when there is one,
/// else the synthesized single-lane view (§10). Read-only.
pub fn resolve_in_project(project: &Project, agent: &Agent) -> LaneResolution {
    let registry = Registry::for_project(project);
    resolve(&registry, agent, &project_home(project), &project.slug)
}

/// The three-valued identity answer the ticker's hot path uses (`docs/lanes.md`
/// §5.2 rule 4, §12 commit 3).
///
/// A project **without** `lanes.json` is classified by the old single record
/// ([`crate::coordinator::is_coordinator`]) and nothing else: that is the
/// zero-change promise of §10, and it is why the gate is [`split_in_use`] and
/// not a second opinion about lanes. Its one lane is the synthesized default
/// lane, whose id answers for every pane the old record matched.
///
/// A project **with** a registry goes through [`resolve`], so a second lane's
/// pane is discovered (and its `hp_lane` token refreshed) even though the
/// shared `coordinator.json` never names it. The `rule` word of a `Known`
/// answer is only meaningful for the registry path: nothing on the old path
/// displays it.
///
/// `Ambiguous` counts as a coordinator for liveness and is never a
/// destination: `nudge` and `prompt` ask for a lane id, which it does not
/// have.
pub fn classify(project: &Project, record: &Coordinator, agent: &Agent) -> LaneResolution {
    classify_all(project, record, std::slice::from_ref(agent)).pop().unwrap_or(LaneResolution::None)
}

/// [`classify`] for a whole agent list, with the registry read **once** — the
/// ticker's `discover` asks about every agent in the session every tick, and a
/// per-pane file read on that path is exactly the kind of cost this commit must
/// not add. The answers keep the agents' order.
pub fn classify_all(project: &Project, record: &Coordinator, agents: &[Agent]) -> Vec<LaneResolution> {
    if !split_in_use(project) {
        let lane = default_lane_id(project);
        return agents
            .iter()
            .map(|agent| {
                if agent.tokens.get(crate::core::L_ROLE).map(String::as_str) == Some("shell") {
                    LaneResolution::None
                } else if crate::coordinator::is_coordinator(record, agent) {
                    LaneResolution::Known { lane: lane.clone(), rule: Rule::Dir }
                } else {
                    LaneResolution::None
                }
            })
            .collect();
    }
    let registry = Registry::for_project(project);
    let home = project_home(project);
    agents
        .iter()
        .map(|agent| {
            if agent.tokens.get(crate::core::L_ROLE).map(String::as_str) == Some("shell") {
                LaneResolution::None
            } else {
                resolve(&registry, agent, &home, &project.slug)
            }
        })
        .collect()
}

/// The lanes one tick routes to (`docs/lanes.md` §4.4, §12 commit 3): every
/// **open** lane of the registry, so a closed lane takes no nudge (§6.4), and
/// without a registry the single synthesized default lane — the one nudge run
/// today's ticker makes.
pub fn routes(project: &Project) -> Vec<String> {
    if !split_in_use(project) {
        return vec![default_lane_id(project)];
    }
    Registry::for_project(project).open_lanes().iter().map(|lane| lane.id.clone()).collect()
}

/// §7's orphans: the open lanes that still have live threads and whose live
/// panes no rule resolves to them at all, with the number of `Open`/`Starting`
/// threads each holds. Empty without a registry: a project that never used
/// lanes has no lane to be orphaned.
///
/// A lane whose recorded pane is **alive but unrecognized** is deliberately not
/// included — that is §5.4's `degraded` case, which the `Coordinators:` line
/// reports every turn; its fix is `hp lane adopt`, never `hp open`, because
/// `open` would start a second coordinator beside the running one (§6.4).
pub fn orphan_lanes(project: &Project, agents: &[Agent]) -> Vec<(Lane, usize)> {
    if !split_in_use(project) {
        return Vec::new();
    }
    let registry = Registry::for_project(project);
    let view = View {
        registry: registry.clone(),
        agents: agents.to_vec(),
        home: project_home(project),
        slug: project.slug.clone(),
        this_pane: String::new(),
        reachable: true,
        counts: BTreeMap::new(),
    };
    let threads = crate::thread::list(project);
    view.orphan_ids()
        .into_iter()
        .filter_map(|id| {
            let lane = registry.get(&id)?.clone();
            let count = threads
                .iter()
                .filter(|t| matches!(t.status, crate::thread::Status::Open | crate::thread::Status::Starting))
                .filter(|t| registry.lane_of(&t.lane).map(|l| l.id.as_str()) == Some(lane.id.as_str()))
                .count();
            (count > 0).then_some((lane, count))
        })
        .collect()
}

/// The lane a **new** thread record inherits: the lane the terminal that ran
/// `thread start` / `thread adopt` belongs to (`docs/lanes.md` §4.2). Only a
/// `Known` answer writes a lane id; an ambiguous terminal, an unknown one and
/// no terminal at all all write the empty string, which reads as the default
/// lane. `agents` is the whole agent list of the session the project records —
/// the caller already has it from `threads::session_view` / `adopt`.
pub fn lane_of_initiator(ctx: &Ctx, project: &Project, agents: &[Agent]) -> String {
    // A project that never used lanes keeps writing no lane at all: its new
    // records read as the default lane by being empty (§10), and nothing about
    // its files changes.
    if !split_in_use(project) {
        return String::new();
    }
    let Some(terminal) = ctx.env.this_terminal() else {
        return String::new();
    };
    // `HC_SESSION` is the session the terminal belongs to; read the agent list
    // there rather than trusting a view from another session. A command run
    // outside a core session has no `HC_SESSION` and keeps the caller's `agents`.
    let listed: Vec<Agent>;
    let agents: &[Agent] = if ctx.env.this_session().is_empty() {
        agents
    } else {
        listed = crate::core::Core::new(ctx.env.hc_bin(), ctx.env.this_session(), ctx.runner).agent_list().unwrap_or_default();
        &listed
    };
    let Some(agent) = agents.iter().find(|agent| agent.in_terminal(terminal) && ours(agent, &project.slug)) else {
        return String::new();
    };
    match resolve_in_project(project, agent) {
        LaneResolution::Known { lane, .. } => lane,
        LaneResolution::Ambiguous { .. } | LaneResolution::None => String::new(),
    }
}

/// Resolves the caller's lane identity in `project` via a single `hc get <HC_TERMINAL_ID>`
/// lookup when `lanes.json` is in use, distinguishing `Known`, `Ambiguous`, and `None`
/// (external shell, non-agent pane, other project, or pre-lane project).
pub fn caller_lane_resolution(ctx: &Ctx, project: &Project) -> LaneResolution {
    if !split_in_use(project) {
        return LaneResolution::None;
    }
    let Some(terminal) = ctx.env.this_terminal() else {
        return LaneResolution::None;
    };
    let session = if !ctx.env.this_session().is_empty() {
        ctx.env.this_session().to_string()
    } else {
        project.coordinator().map(|c| c.socket).unwrap_or_default()
    };
    let Ok(pane) = crate::core::Core::new(ctx.env.hc_bin(), &session, ctx.runner).pane_get(terminal) else {
        return LaneResolution::None;
    };
    let agent_name = pane
        .tokens
        .get(crate::core::L_AGENT)
        .map(String::as_str)
        .unwrap_or("");
    if agent_name.is_empty() {
        return LaneResolution::None;
    }
    let agent = Agent {
        pane_id: pane.pane_id,
        tab_id: pane.tab_id,
        workspace_id: pane.workspace_id,
        name: agent_name.to_string(),
        agent: String::new(),
        agent_status: String::new(),
        agent_status_msg: String::new(),
        cwd: pane.cwd,
        foreground_cwd: pane.foreground_cwd,
        terminal_id: pane.terminal_id,
        state_change_seq: 0,
        status_ms: None,
        agent_session: pane
            .tokens
            .get(crate::core::L_SESSION)
            .filter(|s| !s.is_empty())
            .cloned()
            .map(|value| crate::core::AgentSession { value }),
        interactive_ready: false,
        tokens: pane.tokens,
    };
    resolve_in_project(project, &agent)
}

/// Resolves the caller's lane in `project` when `lanes.json` is in use.
/// Returns `""` when the project has no lanes, the caller is not in a core
/// terminal, or the terminal does not resolve to a single known lane.
pub fn caller_lane(ctx: &Ctx, project: &Project) -> String {
    caller_lane_resolution(ctx, project)
        .lane_id()
        .map(str::to_string)
        .unwrap_or_default()
}

/// The lane a `context` is being read from — the reader's terminal
/// (`HC_TERMINAL_ID`) resolved through §5.2, else the default lane — plus the
/// lane an empty `lane` field means.
/// `None` only when the project has no `lanes.json`: then nothing may be split
/// (the zero-change promise for pre-lane projects).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub lane: String,
    pub default_lane: String,
}

impl Scope {
    /// Whether a record's `lane` field belongs to this reader's lane. An
    /// empty field is the default lane (§10), never a third lane.
    pub fn admits(&self, field: &str) -> bool {
        if field.is_empty() { self.lane == self.default_lane } else { field == self.lane }
    }
}

/// The scope of one `context` turn, from the session view the digest already
/// read. A pane that resolves to no lane (ambiguous, unknown, outside Herdr)
/// reads the default lane, as §8 specifies.
pub fn reader_scope(project: &Project, view: &View) -> Option<Scope> {
    if !split_in_use(project) {
        return None;
    }
    let default_lane = view
        .registry
        .default_lane()
        .map(|lane| lane.id.clone())
        .unwrap_or_else(|| FALLBACK_ID.to_string());
    let lane = view
        .agents
        .iter()
        .find(|agent| agent.pane_id == view.this_pane && ours(agent, &view.slug))
        .map(|agent| resolve(&view.registry, agent, &view.home, &view.slug))
        .and_then(|resolution| resolution.lane_id().map(str::to_string))
        .unwrap_or_else(|| default_lane.clone());
    Some(Scope { lane, default_lane })
}

/// The lane id to write as a pane's `hp_lane` token, from the registry on disk
/// only: a project that has never used lanes reports no token at all, which is
/// what keeps commit 1 free of behaviour change. `None` when the pane cannot be
/// tied to exactly one lane — a token must never lie (§5.1).
///
/// `pane_id` is a pane already known to be a coordinator: the caller takes it
/// from `open`'s record (the ticker has the lane its resolver found, in
/// `LivePane.lane`, and writes that instead). With one open lane any
/// coordinator pane claims that lane (the folder rule, and the common case);
/// with several, only the lane whose recorded pane it is claims it.
pub fn token_for_pane(project: &Project, pane_id: &str) -> Option<String> {
    if pane_id.is_empty() {
        return None;
    }
    let registry = Registry::load(project)?;
    if let Some(lane) = registry.lanes.iter().find(|l| l.pane_id == pane_id) {
        return lane.token_value().map(str::to_string);
    }
    let open = registry.open_lanes();
    (open.len() == 1).then(|| open[0].id.clone())
}

/// One live pane as the resolver saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct Sighting {
    pub pane_id: String,
    pub workspace_id: String,
    pub agent: String,
    pub agent_status: String,
    pub agent_status_msg: String,
    pub resolution: LaneResolution,
}

/// The `Coordinators:` line (§5.4): one entry per pane that claims a lane or
/// sits in the project folder, then any lane whose recorded pane is alive but
/// recognizable by no rule, then the default lane. `this_pane` is the reader's
/// own pane (resolved from `HC_TERMINAL_ID`), so a coordinator reading its own
/// digest sees which entry is itself. Every branch prints: an ambiguous entry
/// carries the reason and the command that fixes it, and an unreachable session
/// says so instead of printing nothing.
pub fn identity_line(view: &View) -> String {
    let mut parts: Vec<String> = view.entries();
    if !view.reachable {
        parts.push("session unreachable (no pane checked)".to_string());
    }
    // Only the lanes whose pane is not already on the line: a pane printed as
    // `ambiguous` needs no second entry saying the same about its lane, and a
    // pane that is simply gone is `lane list`'s orphan note, not a degraded one.
    let statuses = view.lane_statuses();
    for status in statuses.iter().filter(|s| !s.orphan && !s.shown) {
        parts.push(format!(
            "{} (degraded, lane {}{}: {}) — run `hp lane adopt {}` in it",
            status.pane_id.clone().unwrap_or_default(),
            status.lane_id,
            if status.this_pane { ", this pane" } else { "" },
            status.why,
            status.lane_id,
        ));
    }
    // And the reader itself, when it is a live agent Herdr lists and nothing
    // above names it: no token, no record, not in the folder. `hp lane adopt`
    // exists for the tab the user opened by hand (§6.2), so the line says the
    // pane they are sitting in is not this project's coordinator — the one
    // verdict a digest could never deliver before, because an unrecognized
    // pane printed no entry at all. A pane outside Herdr, or one that is only a
    // shell, is said nothing about.
    let listed = view.agents.iter().any(|a| a.pane_id == view.this_pane);
    // Only a status this line itself printed counts as naming the pane: an
    // orphan lane leaves its pane unexplained, and that pane is the reader's.
    let named = statuses.iter().any(|s| !s.orphan && s.pane_id.as_deref() == Some(view.this_pane.as_str()));
    let shown = view.entries().iter().any(|e| e.starts_with(&format!("{} ", view.this_pane)));
    if view.reachable && listed && !named && !shown {
        parts.push(format!("this pane {} is no lane's coordinator (run `hp lane adopt <lane>` in it)", view.this_pane));
    }
    parts.push(default_tail(&view.registry));
    format!("Coordinators: {}\n", parts.join(" · "))
}

/// The per-lane counts `hp lane list` prints (§6.3). A thread with an empty
/// `lane` counts for the default lane; an item with an empty lane likewise
/// (§10). Without a registry the synthesized single lane counts everything,
/// which is the same fact the old single-file view had.
fn lane_counts(project: &Project) -> BTreeMap<String, LaneCounts> {
    let registry = Registry::for_project(project);
    let default_lane = registry
        .default_lane()
        .map(|lane| lane.id.clone())
        .unwrap_or_else(|| FALLBACK_ID.to_string());
    let mut counts: BTreeMap<String, LaneCounts> =
        registry.lanes.iter().map(|lane| (lane.id.clone(), LaneCounts::default())).collect();
    let effective = |field: &str| -> String {
        if field.is_empty() { default_lane.clone() } else { field.to_string() }
    };
    for thread in crate::thread::list(project) {
        if let Some(count) = counts.get_mut(&effective(&thread.lane)) {
            count.threads += 1;
        }
    }
    for item in crate::inbox::unhandled(project) {
        if let Some(count) = counts.get_mut(&effective(&item.lane)) {
            count.inbox += 1;
        }
    }
    counts
}

/// One look at a project's live session. The two places §5.4 requires to say
/// the same thing — `hp context`'s identity line and `hp lane list` — render
/// from this one value, so they cannot drift apart. Reading it writes nothing:
/// no registry, no record, no token.
#[derive(Debug, Clone)]
pub struct View {
    pub registry: Registry,
    pub agents: Vec<Agent>,
    pub home: String,
    pub slug: String,
    /// The pane the reader sits in, resolved from `HC_TERMINAL_ID` against the
    /// session's agents and panes. Empty outside a core terminal.
    pub this_pane: String,
    /// False when Herdr could not be asked at all. A line is printed either
    /// way: "nothing printed" is how the week-long stall hid.
    pub reachable: bool,
    /// Per-lane `(threads, unhandled inbox items)`, filled only by
    /// [`View::with_counts`] so the identity line pays no file reads. An empty
    /// map keeps the old row shape (the literal-only tests rely on that).
    pub counts: BTreeMap<String, LaneCounts>,
}

/// The two counts §6.3 promises per lane: every thread record that names the
/// lane (resolved ones included — a closed lane keeps its history), and the
/// unhandled inbox items addressed to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaneCounts {
    pub threads: usize,
    pub inbox: usize,
}

impl View {
    /// Everything lanes need from one session, read once: the registry (never
    /// created here), the agents Herdr lists, and whether Herdr answered at
    /// all. Both renderers take this, so they cannot drift apart.
    pub fn load(ctx: &Ctx, project: &Project) -> View {
        View::with_session(ctx, project, crate::threads::session_view(ctx, project).as_ref())
    }

    /// The same, from a session view the caller already read, so one turn
    /// costs one pair of Herdr lists.
    pub fn with_session(ctx: &Ctx, project: &Project, session: Option<&crate::threads::SessionView>) -> View {
        View {
            registry: Registry::for_project(project),
            agents: session.map(|view| view.agents.clone()).unwrap_or_default(),
            home: project_home(project),
            slug: project.slug.clone(),
            this_pane: session
                .map(|view| crate::core::pane_of_terminal(ctx.env.this_terminal().unwrap_or(""), &view.agents, &view.panes))
                .unwrap_or_default(),
            reachable: session.is_some(),
            counts: BTreeMap::new(),
        }
    }

    /// Fills the per-lane counts for `hp lane list` (§6.3). One registry read
    /// and two directory walks; `context` never calls this.
    pub fn with_counts(mut self, project: &Project) -> View {
        self.counts = lane_counts(project);
        self
    }

    pub fn sightings(&self) -> Vec<Sighting> {
        self.registry.sightings(&self.agents, &self.home, &self.slug)
    }

    fn entries(&self) -> Vec<String> {
        self.sightings()
            .iter()
            .map(|s| {
                let who = if s.pane_id == self.this_pane { "this pane" } else { "other pane" };
                let err_note = if s.agent_status == "error" {
                    let msg = s.agent_status_msg.trim();
                    if msg.is_empty() { ", error".to_string() } else { format!(", error: {msg}") }
                } else {
                    String::new()
                };
                match &s.resolution {
                    LaneResolution::Known { lane, rule } => {
                        let closed = self.registry.get(lane).is_some_and(|l| !l.is_open());
                        format!(
                            "{} ({}, lane {lane}{}, {who}{err_note})",
                            s.pane_id,
                            rule.as_str(),
                            if closed { ", closed" } else { "" }
                        )
                    }
                    LaneResolution::Ambiguous { reason } => format!("{} (ambiguous: {reason})", s.pane_id),
                    // A pane in the project folder no lane can claim: §5.4's
                    // fourth rule word, printed rather than hidden.
                    LaneResolution::None => format!("{} (none, no lane, {who}{err_note})", s.pane_id),
                }
            })
            .collect()
    }

    /// The open lanes whose coordinator is **alive but not recognizable**,
    /// named while the state stands. This is the incident this module exists
    /// for: the lane records a pane, the pane is still listed, but its native
    /// session no longer matches and its directory is outside the project home,
    /// so rules 1, 2 and 3 all miss it. Under a single record the project is
    /// then judged coordinator-less, nudges stop, and that branch logs nothing
    /// at all — `herdr-projects` lost a week to exactly this, and a once-only
    /// item could not have reported it because there was no transition.
    ///
    /// A lane whose recorded pane is *not* listed is not degraded: that is an
    /// orphan, and [`LaneStatus::orphan`] says which is which so `lane list`
    /// never tells a live pane it is gone. `doctor` also reads this list, which
    /// is why it is public.
    pub fn lane_statuses(&self) -> Vec<LaneStatus> {
        if !self.reachable {
            return Vec::new();
        }
        let sightings = self.sightings();
        self.registry
            .lanes
            .iter()
            .filter(|lane| lane.is_open())
            .filter(|lane| !sightings.iter().any(|s| s.resolution.lane_id() == Some(lane.id.as_str())))
            .map(|lane| {
                // Only a pane of *this* project: a neighbour's pane that reuses
                // the id is not our coordinator.
                let agent = self
                    .agents
                    .iter()
                    .find(|a| !lane.pane_id.is_empty() && a.pane_id == lane.pane_id && ours(a, &self.slug));
                let Some(agent) = agent else {
                    // No live pane at all for the lane: the orphan case.
                    return LaneStatus {
                        lane_id: lane.id.clone(),
                        pane_id: (!lane.pane_id.is_empty()).then(|| lane.pane_id.clone()),
                        why: if lane.pane_id.is_empty() {
                            "no pane was ever recorded for it".to_string()
                        } else {
                            format!("its recorded pane {} is not listed", lane.pane_id)
                        },
                        this_pane: false,
                        shown: false,
                        orphan: true,
                    };
                };
                // Why the rules missed it, in the order they missed it.
                let mut why: Vec<String> = Vec::new();
                if !lane.agent_session.is_empty() && agent.session_id() != lane.agent_session {
                    why.push("its recorded session no longer matches".to_string());
                }
                let folder = crate::core::own_dir(&agent.cwd, &agent.foreground_cwd);
                if folder != self.home {
                    why.push(format!("it works in {folder}, outside {}", self.home));
                }
                if why.is_empty() {
                    why.push("it is listed and claims no lane".to_string());
                }
                // A pane the line already prints (ambiguous, or in the folder
                // and unclaimed) needs no second entry about the same pane; it
                // is not an orphan either — the process is running.
                let shown = sightings.iter().any(|s| s.pane_id == agent.pane_id);
                LaneStatus {
                    lane_id: lane.id.clone(),
                    pane_id: Some(lane.pane_id.clone()),
                    why: why.join(" and "),
                    this_pane: lane.pane_id == self.this_pane,
                    shown,
                    orphan: false,
                }
            })
            .collect()
    }

    /// `hp lane list`'s body: the identity line, one row per lane, and a note
    /// for every open lane that no live pane claims (§5.4: "open lanes whose
    /// coordinator is missing entirely").
    pub fn list_text(&self) -> String {
        let mut out = identity_line(self);
        // A registry that names one id twice is broken, not merely untidy: say
        // so before the rows, because the rows themselves look normal (the same
        // id printed twice is easy to read as a rendering quirk).
        if let Some(message) = self.registry.duplicate_message() {
            let _ = writeln!(out, "{message}");
        }
        // Two lanes recording one pane is the *result* of a repair claiming the
        // wrong pane, so it is said here too, before the rows that look right.
        if let Some(message) = self.registry.duplicate_pane_message() {
            let _ = writeln!(out, "{message}");
        }
        let sightings = self.sightings();
        for row in views(&self.registry, &sightings) {
            let panes: Vec<String> = row
                .panes
                .iter()
                .map(|(pane, rule)| format!("{pane}({rule})"))
                .collect();
            let counts = match self.counts.get(&row.lane.id) {
                Some(counts) => format!("\tthreads={}\tinbox={}", counts.threads, counts.inbox),
                None => String::new(),
            };
            let _ = writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}\tlast_active={}\tpanes={}{}",
                row.lane.id,
                if row.is_default { "default" } else { "" },
                row.lane.status.as_str(),
                row.lane.name,
                row.lane.label,
                if row.lane.last_active.is_empty() { "-" } else { &row.lane.last_active },
                if panes.is_empty() { "-".to_string() } else { panes.join(" ") },
                counts,
            );
        }
        if self.registry.lanes.is_empty() {
            let _ = writeln!(out, "no lanes");
        }
        if self.reachable {
            // Only the lanes whose pane really is gone: a live-but-unrecognized
            // pane is on the identity line already, and telling the user its
            // coordinator "is gone" would be a lie that sends them to `open`,
            // which starts a second coordinator beside the one running.
            for status in self.lane_statuses().into_iter().filter(|s| s.orphan) {
                let _ = write!(out, "lane {} ({}) has no live coordinator", status.lane_id, self.lane_label(&status.lane_id));
                if let Some(pane) = status.pane_id {
                    // Not "is gone": core may still list that terminal with a live
                    // program that hp cannot see as an agent (a missing
                    // `hp_agent` label, t-0053). What is true either way is that
                    // no agent of this project is listed there.
                    let _ = write!(out, "; core lists no agent in the pane it last ran in, {pane}");
                }
                let _ = writeln!(out, " — start one with `open {} --lane {}`", self.slug, status.lane_id);
            }
        }
        out
    }

    fn lane_label(&self, id: &str) -> String {
        self.registry.get(id).map(|l| l.label.clone()).unwrap_or_default()
    }

    /// The open lanes whose coordinator is **gone**, as opposed to alive but
    /// unrecognizable: the ids `lane list --json` flags `orphan`.
    pub fn orphan_ids(&self) -> Vec<String> {
        self.lane_statuses().into_iter().filter(|s| s.orphan).map(|s| s.lane_id).collect()
    }
}

/// One open lane that no pane claims, and why. `orphan` is the difference
/// between "its coordinator is gone" and "its coordinator is sitting there
/// unrecognizable": only the first may be told to start a new one.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneStatus {
    pub lane_id: String,
    pub pane_id: Option<String>,
    pub why: String,
    pub this_pane: bool,
    /// The pane is already printed on the line (ambiguous, or in the folder
    /// and claimed by no lane), so no second entry about it is needed.
    pub shown: bool,
    /// No live pane at all for the lane: `lane list` says its coordinator is
    /// gone and offers `open`. A lane whose pane runs unrecognized is not an
    /// orphan, and telling the user to `open` would start a second coordinator
    /// beside the one already running (§6.4).
    pub orphan: bool,
}



fn default_tail(registry: &Registry) -> String {
    let default = registry.default_lane().map(|l| l.id.clone()).unwrap_or_default();
    match registry.lanes.len() {
        0 => "no lane".to_string(),
        1 => format!("default lane {default}"),
        n => {
            let ids: Vec<String> = registry
                .lanes
                .iter()
                .map(|l| if l.is_open() { l.id.clone() } else { format!("{} closed", l.id) })
                .collect();
            format!("lanes {} of {n} (default {default})", ids.join(" "))
        }
    }
}

/// `hp lane list`: one row per lane — record, default, live panes with the
/// rule each matched (§5.4: the same fact `context` prints).
#[derive(Debug, Clone, PartialEq)]
pub struct LaneView {
    pub lane: Lane,
    pub is_default: bool,
    /// `(pane id, rule)`. A pane that resolved to no lane appears in no row:
    /// a pane that *claims* one it cannot be matched to is ambiguous, and the
    /// identity line is where that shows.
    pub panes: Vec<(String, &'static str)>,
}

pub fn views(registry: &Registry, sightings: &[Sighting]) -> Vec<LaneView> {
    let mut claimed: BTreeMap<String, Vec<(String, &'static str)>> = BTreeMap::new();
    for s in sightings {
        if let Some(lane) = s.resolution.lane_id() {
            let rule = s.resolution.rule().map(|r| r.as_str()).unwrap_or("-");
            claimed.entry(lane.to_string()).or_default().push((s.pane_id.clone(), rule));
        }
    }
    let out: Vec<LaneView> = registry
        .lanes
        .iter()
        .map(|lane| LaneView {
            lane: lane.clone(),
            is_default: registry.is_default(&lane.id),
            panes: claimed.remove(lane.id.as_str()).unwrap_or_default(),
        })
        .collect();
    debug_assert!(claimed.is_empty(), "every resolution names a lane the registry has");
    out
}

/// The JSON of `hp lane list --json`: the same lanes, the same panes and the
/// same rules, plus what only a machine reads (profile, recorded pane).
pub fn list_json(view: &View) -> serde_json::Value {
    serde_json::Value::Array(
        views(&view.registry, &view.sightings())
            .iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.lane.id,
                    "name": row.lane.name,
                    "label": row.lane.label,
                    "status": row.lane.status.as_str(),
                    "default": row.is_default,
                    "last_active": row.lane.last_active,
                    "profile": row.lane.profile,
                    "pane_id": row.lane.pane_id,
                    "threads": view.counts.get(&row.lane.id).map(|counts| counts.threads).unwrap_or(0),
                    "inbox": view.counts.get(&row.lane.id).map(|counts| counts.inbox).unwrap_or(0),
                    "orphan": view.orphan_ids().iter().any(|id| id == &row.lane.id),
                    "panes": row
                        .panes
                        .iter()
                        .map(|(pane, rule)| serde_json::json!({ "pane": pane, "rule": rule }))
                        .collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

pub fn lane_list(ctx: &Ctx, slug: &str, json: bool) -> Result<()> {
    let project = Project::load(&ctx.root, slug)?;
    let view = View::load(ctx, &project).with_counts(&project);
    if json {
        println!("{}", serde_json::to_string_pretty(&list_json(&view))?);
        return Ok(());
    }
    print!("{}", view.list_text());
    Ok(())
}

// ---------------------------------------------------------------- commands

/// The registry a lane command needs. A project that never ran `open` has no
/// lane registry and no lane to act on; say what creates one.
fn require_registry(project: &Project) -> Result<Registry> {
    Registry::load(project).with_context(|| format!("`{}` has no lanes yet; run `open {} --lane <name>` first", project.slug, project.slug))
}

/// The lane a `hp lane ...` command names, with a message that lists the
/// existing handles instead of guessing.
fn require_lane(registry: &Registry, handle: &str) -> Result<Lane> {
    registry.find(handle).cloned().with_context(|| no_such_lane(registry, handle))
}

/// The refusal `require_lane` and the positional lookups share, so a missing
/// handle always reads the same.
fn no_such_lane(registry: &Registry, handle: &str) -> String {
    let handles: Vec<String> = registry.lanes.iter().map(|lane| if lane.name.is_empty() { lane.id.clone() } else { lane.name.clone() }).collect();
    let shown = if handles.is_empty() { "none".to_string() } else { handles.join(", ") };
    format!("no lane `{handle}`; lanes: {shown}")
}

/// The position of the lane a thread's `lane` field means: the default lane for
/// an empty field, else the record the handle names. A position, because two
/// lanes can share an id and an id cannot tell them apart (see
/// [`Registry::position`]).
fn thread_lane_position(registry: &Registry, field: &str) -> Option<usize> {
    let lane = if field.is_empty() { registry.default_lane()? } else { registry.find(field)? };
    registry.lanes.iter().position(|record| std::ptr::eq(record, lane))
}

/// The project a lane command means: `--project`, else the project of the
/// terminal the command runs in, else the only project whose registry has that
/// handle.
/// Lane ids repeat across projects (`c-1` everywhere), so silence is never
/// allowed to pick one.
pub fn project_for_command(ctx: &Ctx, handle: &str, explicit: Option<&str>) -> Result<Project> {
    if let Some(slug) = explicit {
        return Project::load(&ctx.root, slug);
    }
    if let Some(slug) = crate::overview::resolve_slug_quiet(ctx)
        && let Ok(project) = Project::load(&ctx.root, &slug)
    {
        return Ok(project);
    }
    let mut found: Vec<Project> = Vec::new();
    for slug in crate::project::list_slugs(&ctx.root) {
        let Ok(project) = Project::load(&ctx.root, &slug) else {
            continue;
        };
        if let Some(registry) = Registry::load(&project)
            && registry.find(handle).is_some()
        {
            found.push(project);
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!("no project has a lane `{handle}`; run `open <project> --lane {handle}` first"),
        _ => bail!(
            "several projects have a lane `{handle}` ({}); pass --project <slug>",
            found.iter().map(|project| project.slug.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Record the instance a lane just ran in (`pane_id`, `agent_session`, the
/// coordinator name it was started under, and the profile it was launched with).
/// Read-modify-write under the project lock, never a whole-file overwrite from a
/// stale copy. An empty `agent_name` leaves the recorded name alone: a caller
/// that does not know it (the ticker's instance refresh) must not clear it.
pub fn sync_instance(
    project: &Project,
    lane_id: &str,
    pane_id: &str,
    agent_session: &str,
    agent_session_kind: &str,
    profile: &str,
    agent_name: &str,
    last_active: &str,
) -> Result<()> {
    Registry::update(project, |registry| {
        set_instance(registry, lane_id, pane_id, agent_session, agent_session_kind, profile, agent_name, last_active)
    })?;
    Ok(())
}

/// The same write, for a caller that already holds `project.lock()` (`open`,
/// which keeps the lock from making its Space to the lane instance that names
/// it). A second `lock()` in one process waits on the first and never returns,
/// so every write inside such a section has a `*_locked` form.
pub fn sync_instance_locked(
    project: &Project,
    lane_id: &str,
    pane_id: &str,
    agent_session: &str,
    agent_session_kind: &str,
    profile: &str,
    agent_name: &str,
    last_active: &str,
) -> Result<()> {
    if !exists(project) {
        return Ok(());
    }
    let Some(mut registry) = Registry::load(project) else {
        return Ok(());
    };
    set_instance(&mut registry, lane_id, pane_id, agent_session, agent_session_kind, profile, agent_name, last_active);
    registry.save(project)
}

fn set_instance(
    registry: &mut Registry,
    lane_id: &str,
    pane_id: &str,
    agent_session: &str,
    agent_session_kind: &str,
    profile: &str,
    agent_name: &str,
    last_active: &str,
) {
    if let Some(lane) = registry.lanes.iter_mut().find(|lane| lane.id == lane_id) {
        lane.pane_id = pane_id.to_string();
        // A new instance with no session yet must clear the previous one,
        // exactly as `coordinator.json` is replaced: otherwise `--new`
        // would inherit a retired coordinator's session id.
        lane.agent_session = agent_session.to_string();
        lane.agent_session_kind = if agent_session.is_empty() { String::new() } else { agent_session_kind.to_string() };
        if !agent_name.is_empty() {
            lane.agent_name = agent_name.to_string();
        }
        if !profile.is_empty() {
            lane.profile = profile.to_string();
        }
        if !last_active.is_empty() {
            lane.last_active = last_active.to_string();
        }
    }
}

/// Every coordinator name this project's records still speak for, whether or
/// not a pane is behind it: the shared `coordinator.json` name, plus each lane's
/// own recorded name (`Lane::agent_name`, else the shared one). A name stays
/// taken while its lane exists, so a lane whose terminal is gone cannot hand its
/// name to the next lane opened — two coordinators answering to one name is what
/// let a repair claim the wrong pane (law, 2026-11-26).
pub fn coordinator_names(project: &Project) -> Vec<String> {
    let registry = Registry::for_project(project);
    let shared = read_coordinator(project).map(|record| record.agent_name).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !name.is_empty() && !out.iter().any(|taken| taken == name) {
            out.push(name.to_string());
        }
    };
    push(&shared);
    for lane in &registry.lanes {
        push(if lane.agent_name.is_empty() { &shared } else { &lane.agent_name });
    }
    out
}

/// The coordinator names **other** lanes speak for, for `open`'s name
/// allocation: every open lane except `lane_id`, plus the shared
/// `coordinator.json` name when `lane_id` is not the default lane (that file is
/// the default lane's view). A lane's own recorded name is not "taken" by
/// itself, so reopening a lane keeps the name it had; a lane with no name of its
/// own reads the shared one, as [`Registry::coordinator_for`] does.
pub fn names_of_other_lanes(project: &Project, lane_id: &str) -> Vec<String> {
    let registry = Registry::for_project(project);
    let shared = read_coordinator(project).map(|record| record.agent_name).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !name.is_empty() && !out.iter().any(|taken| taken == name) {
            out.push(name.to_string());
        }
    };
    if !writes_default_record(project, lane_id) {
        push(&shared);
    }
    for lane in registry.lanes.iter().filter(|lane| lane.is_open() && lane.id != lane_id) {
        push(if lane.agent_name.is_empty() { &shared } else { &lane.agent_name });
    }
    out
}

/// The open lanes other than `except` that record the coordinator name `name`,
/// by the same rule [`Registry::coordinator_for`] reads. Empty when the name
/// says one lane, which is what makes it evidence in [`crate::coordinator::fate`].
pub fn lanes_holding_name(project: &Project, except: &str, name: &str) -> Vec<String> {
    if name.is_empty() {
        return Vec::new();
    }
    let registry = Registry::for_project(project);
    let shared = read_coordinator(project).map(|record| record.agent_name).unwrap_or_default();
    registry
        .lanes
        .iter()
        .filter(|lane| lane.is_open() && lane.id != except)
        .filter(|lane| if lane.agent_name.is_empty() { shared == name } else { lane.agent_name == name })
        .map(|lane| lane.id.clone())
        .collect()
}

/// The ticker's refresh of §4.1's instance hints: for every open lane whose
/// `Known` pane this tick, one read-modify-write of `lanes.json` under the
/// project lock. `pane` is taken from the same resolver that wrote
/// `LivePane.lane`, and when `--new` left several instances of one lane, the
/// one with the highest `state_change_seq` is the record rule 2 should match
/// next ("the last one to speak wins"). The write is skipped when nothing
/// changed.
#[cfg(test)]
pub fn refresh_instances(project: &Project, panes: &[crate::coordinator::LivePane], now: &str) -> Result<bool> {
    refresh_instances_verified(project, panes, None, now)
}

/// Like [`refresh_instances`], but when `expected` is provided (the `Registry`
/// snapshot observed before the tick sampled live agents), any lane whose
/// recorded `pane_id`, `profile`, `agent_session`, or `agent_session_kind`
/// changed on disk before acquiring `project.lock()` is skipped so a stale tick
/// snapshot never clobbers a concurrent `open`, `lane assign`, or `doctor --fix`.
pub fn refresh_instances_verified(
    project: &Project,
    panes: &[crate::coordinator::LivePane],
    expected: Option<&Registry>,
    now: &str,
) -> Result<bool> {
    if !split_in_use(project) {
        return Ok(false);
    }
    let _lock = project.lock()?;
    let Some(mut registry) = Registry::load(project) else {
        return Ok(false);
    };
    let before = registry.clone();
    // Lanes that record a pane another open lane also records are left exactly
    // as they are: with one pane and two records, every refresh moves the same
    // pane id between them (`duplicate_pane_message` is what reports it).
    let shared = registry.lanes_sharing_a_pane();
    let mut newest: BTreeMap<&str, &crate::coordinator::LivePane> = BTreeMap::new();
    for pane in panes.iter().filter(|pane| !pane.lane.is_empty() && !shared.contains(&pane.lane)) {
        match newest.get(pane.lane.as_str()) {
            Some(best) if best.state_change_seq > pane.state_change_seq => {}
            _ => {
                newest.insert(pane.lane.as_str(), pane);
            }
        }
    }
    for (lane_id, pane) in newest {
        // A pane another open lane already records is not this lane's to take:
        // the tick's lane for a pane is a resolution, and a resolution that is
        // wrong must not move a *record* onto a neighbour's pane (`law`'s `c-4`
        // got `c-3`'s pane id this way on 2026-11-26, and kept its own session,
        // which is the shape `lane list` showed). Reported, not reassigned.
        let taken = registry.lanes.iter().any(|other| other.is_open() && other.id != lane_id && !other.pane_id.is_empty() && other.pane_id == pane.pane_id);
        if taken {
            continue;
        }
        let Some(lane) = registry.lanes.iter_mut().find(|lane| lane.id == lane_id && lane.is_open()) else {
            continue;
        };
        if let Some(baseline) = expected.and_then(|reg| reg.get(lane_id))
            && (lane.pane_id != baseline.pane_id
                || lane.profile != baseline.profile
                || lane.agent_session != baseline.agent_session
                || lane.agent_session_kind != baseline.agent_session_kind)
        {
            continue;
        }
        lane.pane_id = pane.pane_id.clone();
        if !pane.agent_session.is_empty() {
            lane.agent_session = pane.agent_session.clone();
            if !pane.agent.is_empty() {
                lane.agent_session_kind = pane.agent.clone();
            }
        }
        lane.last_active = now.to_string();
    }
    if registry == before {
        return Ok(false);
    }
    registry.save(project)?;
    Ok(true)
}

/// Every `Ambiguous` pane in this tick, with the resolver's reason. Empty
/// without a registry: a pre-lane project has no lane ambiguity to report.
pub fn ambiguous_panes(project: &Project, record: &Coordinator, agents: &[Agent]) -> Vec<(String, String)> {
    if !split_in_use(project) {
        return Vec::new();
    }
    classify_all(project, record, agents)
        .into_iter()
        .zip(agents)
        .filter_map(|(resolution, agent)| match resolution {
            LaneResolution::Ambiguous { reason } => Some((agent.pane_id.clone(), reason)),
            _ => None,
        })
        .collect()
}

/// `hp lane adopt <name>` (§6.2): the terminal this command runs in becomes
/// lane `<name>`'s coordinator. The terminal is `HC_TERMINAL_ID` in the session
/// `HC_SESSION` names, run through `adopt::adoptable_agent` (which rejects
/// another project's coordinator, a thread, or a terminal with no agent), and
/// its agent must work in the project home — a thread-like one belongs to
/// `hp thread adopt`.
pub fn lane_adopt(ctx: &Ctx, project: Option<&str>, handle: &str) -> Result<()> {
    let terminal = ctx
        .env
        .this_terminal()
        .context("this is not a core terminal; `lane adopt` must run in the terminal it adopts")?
        .to_string();
    let socket = ctx.env.this_session().to_string();
    let herdr = crate::core::Core::new(ctx.env.hc_bin(), &socket, ctx.runner);
    let listed = herdr.agent_list().map_err(|error| anyhow::anyhow!("the herdr session at {socket} is not reachable: {error}"))?;
    let early = match listed.iter().find(|agent| agent.in_terminal(&terminal)).cloned() {
        Some(agent) => agent,
        // Allow explicitly adopting a manually-started harness (such as `agy`)
        // that natively reports OSC 7501 status even before it carries `hp_*`
        // labels, without loosening `agent_list()` for unrelated terminals.
        None => herdr
            .terminal_agent(&terminal)
            .map_err(|error| anyhow::anyhow!("the herdr session at {socket} is not reachable: {error}"))?
            .with_context(|| format!("no agent is detected in terminal {terminal} of the session at {socket}"))?,
    };
    let pane = early.pane_id.clone();
    let project = match project {
        Some(slug) => Project::load(&ctx.root, slug)?,
        None => project_for_agent(ctx, &early)?,
    };
    let home = project_home(&project);
    let canonical = project.canonical_dir().to_string_lossy().into_owned();
    // Check the directory before the adoption path's "already thread" refusal,
    // so a thread pane always gets the command that belongs to it.
    let dir = crate::core::own_dir(&early.cwd, &early.foreground_cwd);
    if !early.works_in(&home) && !early.works_in(&canonical) {
        bail!(
            "pane {pane} works in {dir}, not in the project home {home}; a lane's coordinator works in the project home — if this is a thread, run `hp thread adopt {} --pane {pane} --title <title>`",
            project.slug
        );
    }
    // Reuses the adoption path's refusals: another project's coordinator, an
    // existing thread. This project's own old-record classification is exempt
    // — that is exactly what `lane adopt` replaces.
    crate::adopt::check_adoptable_agent(ctx, &socket, &early, Some(&project.slug))?;
    let agent = early;
    if !exists(&project) {
        Registry::ensure_written(&project)?;
    }
    let registry = require_registry(&project)?;
    let lane = require_lane(&registry, handle)?;
    if let LaneResolution::Known { lane: claimed, .. } = resolve(&registry, &agent, &home, &project.slug)
        && claimed != lane.id
    {
        let other = registry.get(&claimed).map(|lane| format!("`{}` ({})", lane.label, lane.id)).unwrap_or_else(|| claimed.clone());
        bail!("pane {pane} already belongs to lane {other}; use `hp lane assign {claimed} {pane}` to move it");
    }
    let one_lane = registry.lanes.len() == 1;
    // The name this pane already has, plus the names the project's *other* lanes
    // speak for: a lane whose terminal is gone keeps its name, so the next one
    // cannot be given the same (`names::free_coordinator`). This lane's own name
    // is not taken by itself.
    let mut taken: Vec<String> = listed.into_iter().map(|agent| agent.name).collect();
    taken.extend(names_of_other_lanes(&project, &lane.id));
    let agent_name = if agent.name.is_empty() { crate::names::free_coordinator(&project.slug, &taken) } else { agent.name.clone() };
    if agent.name != agent_name
        && let Err(error) = herdr.agent_rename(&pane, &agent_name)
    {
        eprintln!("could not rename pane {pane} to `{agent_name}` ({error})");
    }
    if !agent.agent.is_empty()
        && agent.tokens.get(crate::core::L_KIND).is_none_or(String::is_empty)
        && let Err(error) = herdr.set_labels(&pane, &[(crate::core::L_KIND.to_string(), agent.agent.clone())])
    {
        eprintln!("could not label pane {pane} with {}={} ({error})", crate::core::L_KIND, agent.agent);
    }
    let mut session_id = agent.session_id().to_string();
    let mut synced_agy_session = false;
    if agent.agent == "agy"
        && !crate::agents::is_agy_session_id(&session_id)
        && let Some(conv) = ctx.env.agy_conversation_id()
        && crate::agents::is_agy_session_id(conv)
    {
        session_id = conv.to_string();
        synced_agy_session = true;
    }
    if synced_agy_session
        && let Err(error) = herdr.set_labels(&pane, &[(crate::core::L_SESSION.to_string(), session_id.clone())])
    {
        eprintln!("could not label pane {pane} with {}={session_id} ({error})", crate::core::L_SESSION);
    }
    let session_kind = if session_id.is_empty() { String::new() } else { agent.agent.clone() };
    let now = project::now();
    Registry::update(&project, |registry| {
        if let Some(record) = registry.lanes.iter_mut().find(|record| record.id == lane.id) {
            record.pane_id = pane.clone();
            record.agent_name = agent_name.clone();
            record.agent_session = session_id.clone();
            record.agent_session_kind = session_kind.clone();
            record.last_active = now.clone();
        }
        if one_lane {
            registry.default = lane.id.clone();
        }
    })?;
    // The single-record view follows too, so an older binary and every
    // `Project::coordinator()` caller keep reading the same pane — but only
    // when this is the default lane: `coordinator.json` is that lane's view,
    // and adopting a second lane used to overwrite it (2026-11-26).
    if writes_default_record(&project, &lane.id) {
        project.update_coordinator(|record| {
            *record = Coordinator {
                socket: socket.clone(),
                workspace_id: agent.workspace_id.clone(),
                tab_id: agent.tab_id.clone(),
                pane_id: pane.clone(),
                agent_name: agent_name.clone(),
                cwd: home.clone(),
                agent: agent.agent.clone(),
                profile: lane.profile.clone(),
                agent_session: session_id.clone(),
                agent_session_kind: session_kind.clone(),
                updated: String::new(),
            }
        })?;
    }
    crate::labels::report_pane(&herdr, &pane, &crate::labels::coordinator_display(&project, Some(&lane.id)), &project.slug, Some(&lane.id), Some(crate::labels::COORDINATOR_ROLE));
    crate::coordinator::keep_names_for_lane(&herdr, &project, &pane, Some(&lane.id));
    let prefix = crate::coordinator::current_prefix(&ctx.root)?;
    println!("lane `{}` ({}) is coordinated by pane {pane}", lane.label, lane.id);
    println!("Commands: {prefix}");
    Ok(())
}

/// The project a pane's own directory belongs to: the exact project home, not
/// a worktree or `threads/<id>/` below it. Several matches are a configuration
/// error worth reporting, not a coin flip.
fn project_for_agent(ctx: &Ctx, agent: &Agent) -> Result<Project> {
    let pane = agent.pane_id.as_str();
    let dir = crate::core::own_dir(&agent.cwd, &agent.foreground_cwd).to_string();
    let mut found: Vec<Project> = Vec::new();
    for slug in crate::project::list_slugs(&ctx.root) {
        let Ok(project) = Project::load(&ctx.root, &slug) else {
            continue;
        };
        let canonical = project.canonical_dir().to_string_lossy().into_owned();
        if dir == canonical || dir == project_home(&project) {
            found.push(project);
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!("pane {pane} works in {dir}, which is not a project home; if it is a thread, use `hp thread adopt <slug> --pane {pane} --title <title>`"),
        _ => bail!("pane {pane} works in {dir}, which is the home of several projects: {}; pass --project <slug>", found.iter().map(|project| project.slug.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

/// `hp lane assign <lane> <pane>` (§6.3, decision 5): the explicit handover.
/// It moves the lane's recorded instance, not its threads: every `Thread.lane`
/// stays exactly where it was, and because threads point at the lane id, they
/// follow the lane to its new pane without a record being rewritten.
pub fn lane_assign(ctx: &Ctx, project: &Project, handle: &str, pane: &str) -> Result<()> {
    let registry = require_registry(project)?;
    let lane = require_lane(&registry, handle)?;
    let session = crate::threads::session_view(ctx, project).with_context(|| format!("the session of `{}` is not reachable; run `open {}` first", project.slug, project.slug))?;
    let agent = session.agents.iter().find(|agent| agent.pane_id == pane).cloned().with_context(|| format!("no live agent in pane {pane} of the session at {}", session.socket))?;
    if !ours(&agent, &project.slug) {
        let owner = agent.tokens.get(crate::labels::PROJECT_TOKEN).map(String::as_str).unwrap_or("");
        bail!("pane {pane} belongs to another project (`{owner}`), not `{}`", project.slug);
    }
    match resolve(&registry, &agent, &project_home(project), &project.slug) {
        LaneResolution::Ambiguous { reason } => bail!("pane {pane} is ambiguous: {reason}; run `hp lane adopt {handle}` in that pane first"),
        LaneResolution::Known { lane: claimed, .. } if claimed != lane.id => {
            let other = registry.get(&claimed).map(|lane| format!("`{}` ({})", lane.label, lane.id)).unwrap_or(claimed);
            bail!("pane {pane} is already the coordinator of lane {other}; `lane assign` moves one lane at a time — assign that lane first, or pick another pane");
        }
        _ => {}
    }
    let old_pane = lane.pane_id.clone();
    let session_id = agent.session_id().to_string();
    let session_kind = if session_id.is_empty() { String::new() } else { agent.agent.clone() };
    let now = project::now();
    Registry::update(project, |registry| {
        if let Some(record) = registry.lanes.iter_mut().find(|record| record.id == lane.id) {
            record.pane_id = pane.to_string();
            if !agent.name.is_empty() {
                record.agent_name = agent.name.clone();
            }
            record.agent_session = session_id.clone();
            record.agent_session_kind = session_kind.clone();
            record.last_active = now.clone();
        }
    })?;
    crate::labels::report_pane(&session.herdr, pane, &crate::labels::coordinator_display(project, Some(&lane.id)), &project.slug, Some(&lane.id), Some(crate::labels::COORDINATOR_ROLE));
    crate::coordinator::keep_names_for_lane(&session.herdr, project, pane, Some(&lane.id));
    if !old_pane.is_empty() && old_pane != pane {
        // Clear only the lane claim: the old pane may still be a shell or an
        // agent the user is using for something else. It must not keep saying
        // it is this lane's coordinator.
        if let Err(error) = session.herdr.clear_labels(old_pane.as_str(), &[TOKEN]) {
            println!("could not clear `{TOKEN}` on old pane {old_pane}: {error}");
        }
    }
    // If the moved lane is the default, the single-file view must follow it.
    if registry.is_default(&lane.id) {
        let agent_name = agent.name.clone();
        let session_id = agent.session_id().to_string();
        let session_kind = if session_id.is_empty() { String::new() } else { agent.agent.clone() };
        project.update_coordinator(|record| {
            record.pane_id = pane.to_string();
            record.agent_name = agent_name;
            record.agent_session = session_id;
            record.agent_session_kind = session_kind;
            if !agent.agent.is_empty() {
                record.agent = agent.agent.clone();
            }
        })?;
    }
    let following: Vec<String> = crate::thread::list(project)
        .into_iter()
        .filter(|thread| registry.lane_of(&thread.lane).map(|record| record.id.as_str()) == Some(lane.id.as_str()))
        .map(|thread| thread.id)
        .collect();
    println!("lane `{}` ({}) is now coordinated from pane {pane}", lane.label, lane.id);
    if following.is_empty() {
        println!("threads following the lane: none");
    } else {
        println!("threads following the lane ({}): {}", following.len(), following.join(" "));
    }
    if old_pane.is_empty() {
        println!("the lane had no recorded pane before");
    } else if old_pane == pane {
        println!("the lane already pointed at pane {pane}");
    } else if session.agents.iter().any(|agent| agent.pane_id == old_pane) {
        println!("old pane {old_pane} is still running; its `{TOKEN}` claim was cleared");
    } else {
        println!("old pane {old_pane} is gone");
    }
    Ok(())
}

/// `hp lane rename <lane> <label> [--name <name>]` (§4.1, §6.3). Only the
/// display label (and, with `--name`, the CLI handle) changes. The id never
/// does, so every `Thread.lane`, inbox item and `hp_lane` token keeps naming
/// the same lane.
pub fn lane_rename(ctx: &Ctx, project: &Project, handle: &str, label: &str, name: Option<&str>) -> Result<()> {
    if label.trim().is_empty() {
        bail!("the label may not be empty");
    }
    if let Some(name) = name {
        crate::profiles::validate_name(name)?;
    }
    let _lock = project.lock()?;
    let mut registry = require_registry(project)?;
    let index = registry
        .lanes
        .iter()
        .position(|lane| lane.id == handle || lane.name == handle || lane.label == handle)
        .with_context(|| format!("no lane `{handle}`"))?;
    let id = registry.lanes[index].id.clone();
    let old_label = registry.lanes[index].label.clone();
    let old_name = registry.lanes[index].name.clone();
    if let Some(new) = name
        && new != old_name
        && registry.lanes.iter().any(|lane| lane.id != id && lane.name == new)
    {
        bail!("another lane already uses the name `{new}`");
    }
    let before_registry = registry.clone();
    if let Some(new) = name {
        registry.lanes[index].name = new.to_string();
    }
    registry.lanes[index].label = label.to_string();
    let new_name = registry.lanes[index].name.clone();
    let renamed = registry.lanes[index].clone();
    registry.save(project)?;
    let rewritten = crate::tasks::rename_lane_headings_locked(project, &before_registry, &id, label, &new_name)?;
    drop(_lock);

    // Refresh the running coordinator tab label if a live pane serves this lane.
    if let Some(session) = crate::threads::session_view(ctx, project) {
        let view = View::with_session(ctx, project, Some(&session));
        if let Some(pane) = running_pane_for(&view, &renamed) {
            crate::labels::report_pane(
                &session.herdr,
                &pane,
                &crate::labels::coordinator_display(project, Some(&id)),
                &project.slug,
                Some(&id),
                Some(crate::labels::COORDINATOR_ROLE),
            );
            crate::coordinator::keep_names_for_lane(&session.herdr, project, &pane, Some(&id));
        }
    }

    println!("lane {id}: label `{old_label}` -> `{label}`{}", match name {
        Some(new) if new != old_name => format!(", name `{old_name}` -> `{new}`"),
        _ => String::new(),
    });
    if rewritten > 0 {
        println!("rewrote {rewritten} heading(s) in TASKS.md");
    }
    println!("id {id} is unchanged, so threads and inbox items keep pointing at it");
    Ok(())
}

/// The pane a lane's coordinator is actually running in, if it is: a pane the
/// resolver names for the lane, or the lane's recorded pane when its native
/// session still matches (the §5.4 `degraded` case: alive but unrecognized).
fn running_pane_for(view: &View, lane: &Lane) -> Option<String> {
    if let Some(sighting) = view.sightings().iter().find(|sighting| sighting.resolution.lane_id() == Some(lane.id.as_str())) {
        return Some(sighting.pane_id.clone());
    }
    if lane.pane_id.is_empty() {
        return None;
    }
    view.agents
        .iter()
        .find(|agent| {
            agent.pane_id == lane.pane_id
                && ours(agent, &view.slug)
                && (lane.agent_session.is_empty() || agent.session_id() == lane.agent_session)
        })
        .map(|agent| agent.pane_id.clone())
}

/// `hp lane close <lane>` (§6.4): refused while any thread of the lane is
/// `Open` or `Starting` (the ticker's own `open_threads` predicate), otherwise
/// a pure registry status change. The coordinator process is never touched.
pub fn lane_close(ctx: &Ctx, project: &Project, handle: &str) -> Result<()> {
    let _lock = project.lock()?;
    let mut registry = require_registry(project)?;
    let index = registry.position(handle).with_context(|| no_such_lane(&registry, handle))?;
    let lane = registry.lanes[index].clone();
    let open = crate::ticker::open_threads(project);
    let blockers: Vec<String> = open
        .iter()
        .filter(|thread| thread_lane_position(&registry, &thread.lane) == Some(index))
        .map(|thread| thread.id.clone())
        .collect();
    if !blockers.is_empty() {
        bail!(
            "lane `{}` ({}) still has {} open threads: {}\nresolve them first (`hp thread resolve {} {}`), then run `hp lane close {}`",
            lane.label,
            lane.id,
            blockers.len(),
            blockers.join(", "),
            project.slug,
            blockers[0],
            lane.id
        );
    }
    registry.lanes[index].status = Status::Closed;
    registry.lanes[index].closed = project::now();
    let mut elected = None;
    if registry.default.is_empty() || registry.default == lane.id {
        // Whether an election *reopened* c-1 is a fact about the registry
        // before the election, not after: afterwards c-1 is open either way, and
        // asking then said "no lane was left open" right after electing one
        // that was open all along.
        let had_open = registry.lanes.iter().any(|lane| lane.is_open());
        elected = Some((registry.elect_default(project), !had_open));
    }
    registry.save(project)?;
    // By position: `get(lane.id)` would answer with the *first* lane of that id,
    // which is another lane when two of them share one.
    let closed = registry.lanes[index].clone();
    drop(_lock);
    let session = crate::threads::session_view(ctx, project);
    let view = View::with_session(ctx, project, session.as_ref());
    let running = running_pane_for(&view, &closed).is_some();
    print!("lane `{}` ({}) is closed; its coordinator process was not touched", closed.label, closed.id);
    if running {
        println!(" — it is still running in pane {}, and stays on the `Coordinators:` line marked closed", closed.pane_id);
    } else if !closed.pane_id.is_empty() {
        println!("; pane {} is no longer running", closed.pane_id);
    } else {
        println!();
    }
    if let Some((id, reopened)) = elected {
        let label = registry.get(&id).map(|lane| lane.label.clone()).unwrap_or_default();
        if reopened && id == FALLBACK_ID {
            println!("no lane was left open, so {id} was reopened as the default lane");
        } else {
            println!("default lane is now `{label}` ({id})");
        }
    }
    Ok(())
}

/// `hp lane open <lane>` (§6.4): flips `status` back to open and nothing more.
/// It starts no agent and resumes no session; the output names the next step,
/// or says the old pane is still alive so `open` is not run beside it.
pub fn lane_open(ctx: &Ctx, project: &Project, handle: &str) -> Result<()> {
    let _lock = project.lock()?;
    let mut registry = require_registry(project)?;
    let index = registry.position(handle).with_context(|| no_such_lane(&registry, handle))?;
    let was_open = registry.lanes[index].is_open();
    registry.lanes[index].status = Status::Open;
    registry.save(project)?;
    let lane = registry.lanes[index].clone();
    drop(_lock);
    let session = crate::threads::session_view(ctx, project);
    let view = View::with_session(ctx, project, session.as_ref());
    let running = running_pane_for(&view, &lane);
    print!("{}", lane_open_message(&lane, running.as_deref(), was_open, &project.slug));
    Ok(())
}

/// The two output branches of §6.4. `open` must not be suggested while the
/// old coordinator pane is alive: that would start a second coordinator beside
/// the one already running.
pub fn lane_open_message(lane: &Lane, running: Option<&str>, was_open: bool, slug: &str) -> String {
    let state = if was_open { "is already open" } else { "is open again" };
    match running {
        Some(pane) => format!("lane `{}` ({}) {state}; its coordinator is already running in pane {pane}.\n", lane.label, lane.id),
        None => format!(
            "lane `{}` ({}) {state}; its coordinator is not running.\nStart or resume one with `open {slug} --lane {}`.\n",
            lane.label, lane.id, lane.id
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::AgentSession;

    const HOME: &str = "/r/demo";

    fn agent(pane: &str, cwd: &str) -> Agent {
        Agent {
            pane_id: pane.into(),
            tab_id: "t1".into(),
            workspace_id: "w1".into(),
            // Core addresses a terminal by something other than its pane id;
            // tests name it after the pane so a case can point at it.
            terminal_id: format!("term-{pane}"),
            cwd: cwd.into(),
            agent: "claude".into(),
            agent_status: "idle".into(),
            ..Agent::default()
        }
    }

    fn with_session(pane: &str, cwd: &str, session: &str) -> Agent {
        Agent {
            agent_session: Some(AgentSession { value: session.into() }),
            ..agent(pane, cwd)
        }
    }

    fn claiming(pane: &str, cwd: &str, lane: &str) -> Agent {
        let mut a = agent(pane, cwd);
        a.tokens.insert(TOKEN.into(), lane.into());
        a
    }

    fn lane(id: &str, name: &str) -> Lane {
        Lane {
            id: id.into(),
            name: name.into(),
            label: name.into(),
            ..Lane::default()
        }
    }

    fn lane_at(id: &str, name: &str, pane: &str, session: &str) -> Lane {
        Lane {
            pane_id: pane.into(),
            agent_session: session.into(),
            ..lane(id, name)
        }
    }

    fn closed_lane(id: &str) -> Lane {
        Lane {
            status: Status::Closed,
            ..lane(id, id)
        }
    }

    fn lane_named(id: &str, name: &str, label: &str) -> Lane {
        Lane {
            id: id.into(),
            name: name.into(),
            label: label.into(),
            ..Lane::default()
        }
    }

    fn lane_at_named(id: &str, name: &str, label: &str, pane: &str, session: &str) -> Lane {
        Lane {
            pane_id: pane.into(),
            agent_session: session.into(),
            ..lane_named(id, name, label)
        }
    }

    fn reg(lanes: Vec<Lane>, default: &str, next: u32) -> Registry {
        Registry {
            lanes,
            default: default.into(),
            next,
        }
    }

    /// A rendered view of `agents` as the session's whole list, which is what
    /// both printers take.
    fn view(registry: &Registry, agents: Vec<Agent>, this_pane: &str, reachable: bool) -> View {
        View {
            registry: registry.clone(),
            agents,
            home: HOME.into(),
            slug: "demo".into(),
            this_pane: this_pane.into(),
            reachable,
            counts: BTreeMap::new(),
        }
    }

    fn temp_project(name: &str) -> (tempfile::TempDir, Project) {
        let world = tempfile::tempdir().unwrap();
        let project = project::create(&world.path().join("root"), name, vec![]).unwrap();
        (world, project)
    }

    // ---------------------------------------------------------- id rules

    #[test]
    fn rule_1_the_token_beats_the_record_and_the_folder() {
        let registry = reg(
            vec![lane_at("c-1", "default", "w1:p1", "sess-1"), lane_at("c-2", "books", "w1:p1", "sess-1")],
            "c-1",
            3,
        );
        // The token says c-2, although a record matches and although the pane
        // works in the project home.
        assert_eq!(
            resolve(&registry, &claiming("w1:p1", HOME, "c-2"), HOME, "demo"),
            LaneResolution::Known {
                lane: "c-2".into(),
                rule: Rule::Token
            }
        );
    }

    #[test]
    fn rule_1_needs_a_lane_the_registry_has_and_an_empty_token_claims_nothing() {
        let registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        // A token for a lane that is not there is reported, never honoured and
        // never folded into the default lane.
        let answer = resolve(&registry, &claiming("w1:p1", "/elsewhere", "c-9"), HOME, "demo");
        assert!(answer.is_ambiguous(), "{answer:?}");
        assert!(answer.lane_id().is_none());
        // An empty token value is no claim: the folder rule then applies.
        assert_eq!(
            resolve(&registry, &claiming("w1:p1", HOME, ""), HOME, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Dir
            }
        );
    }

    #[test]
    fn rule_2_needs_pane_id_and_native_session_together() {
        let registry = reg(vec![lane_at("c-1", "default", "w1:p1", "sess-1")], "c-1", 2);
        // It works in no project folder: the recorded instance still is it.
        assert_eq!(
            resolve(&registry, &with_session("w1:p1", "/elsewhere", "sess-1"), HOME, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Record
            }
        );
        // A recycled pane id, a different session: not the lane's coordinator.
        assert_eq!(resolve(&registry, &with_session("w1:p1", "/elsewhere", "sess-2"), HOME, "demo"), LaneResolution::None);
        // The same id with no session at all cannot be vouched for.
        assert_eq!(resolve(&registry, &agent("w1:p1", "/elsewhere"), HOME, "demo"), LaneResolution::None);
        // A lane with no recorded instance matches nothing by rule 2.
        assert_eq!(resolve(&reg(vec![lane("c-2", "x")], "c-2", 3), &with_session("w1:p1", "/elsewhere", "sess-1"), HOME, "demo"), LaneResolution::None);
    }

    #[test]
    fn rule_3_the_folder_when_exactly_one_lane_is_open() {
        let registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        assert_eq!(
            resolve(&registry, &agent("w9:p9", HOME), HOME, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Dir
            }
        );
        // `open` runs a coordinator as a child in a shell pane elsewhere: its
        // foreground directory decides.
        let child = Agent {
            foreground_cwd: HOME.into(),
            ..agent("w5:p1", "/tmp")
        };
        assert_eq!(
            resolve(&registry, &child, HOME, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Dir
            }
        );
        // One open lane and one closed one: the folder still carries one
        // answer.
        let one_closed = reg(vec![lane("c-1", "default"), closed_lane("c-2")], "c-1", 3);
        assert_eq!(
            resolve(&one_closed, &agent("w1:p1", HOME), HOME, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Dir
            }
        );
    }

    #[test]
    fn rule_4_refuses_where_rule_3_would_have_landed() {
        // The same pane, the same folder: the only difference is how many
        // lanes the project has.
        let one = reg(vec![lane("c-1", "default")], "c-1", 2);
        let two = reg(vec![lane("c-1", "default"), lane("c-2", "books")], "c-1", 3);
        assert_eq!(
            resolve(&one, &agent("w1:p1", HOME), HOME, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Dir
            }
        );
        let answer = resolve(&two, &agent("w1:p1", HOME), HOME, "demo");
        assert!(answer.is_ambiguous(), "{answer:?}");
        assert_eq!(answer.lane_id(), None, "an ambiguous answer names no lane");
        assert_eq!(answer.rule(), None);
        assert!(answer.counts_as_coordinator(), "{answer:?}");
        assert!(
            format!("{answer:?}").contains("hp lane adopt"),
            "the refusal names the command that fixes it: {answer:?}"
        );
        // Three open lanes refuse the same way.
        let three = reg(vec![lane("c-1", "a"), lane("c-2", "b"), lane("c-3", "c")], "c-1", 4);
        assert!(resolve(&three, &agent("w1:p1", HOME), HOME, "demo").is_ambiguous());
        // Two open plus one closed still refuses: a closed lane answers nothing.
        let two_closed = reg(vec![lane("c-1", "a"), lane("c-2", "b"), closed_lane("c-3")], "c-1", 4);
        assert!(resolve(&two_closed, &agent("w1:p1", HOME), HOME, "demo").is_ambiguous());
        // No open lane at all: nothing can claim it, so it is nobody's lane —
        // and the identity line still prints it, so this is never a silent
        // "no coordinator" (which is the verdict that stalled nudges).
        let none_open = reg(vec![closed_lane("c-1"), closed_lane("c-2")], "c-1", 3);
        assert_eq!(resolve(&none_open, &agent("w1:p1", HOME), HOME, "demo"), LaneResolution::None);
        assert_eq!(none_open.sightings(&[agent("w1:p1", HOME)], HOME, "demo").len(), 1, "the pane in the folder is shown whatever it resolved to");
        assert!(identity_line(&view(&none_open, vec![agent("w1:p1", HOME)], "", true)).contains("w1:p1 (none, no lane, other pane)"));
    }

    #[test]
    fn rule_5_an_agent_nowhere_near_the_project() {
        let registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        assert_eq!(resolve(&registry, &agent("w2:p1", "/r/demo/threads/t-0001"), HOME, "demo"), LaneResolution::None);
        assert_eq!(resolve(&registry, &agent("w2:p1", "/home/me/repos/elsewhere"), HOME, "demo"), LaneResolution::None);
        assert_eq!(resolve(&registry, &agent("w2:p1", ""), "", "demo"), LaneResolution::None);
        // A thread's own folder under the project home is not the home.
        assert_eq!(resolve(&registry, &agent("w2:p1", &format!("{HOME}/threads/t-0001")), HOME, "demo"), LaneResolution::None);
    }

    #[test]
    fn ambiguous_is_live_but_gets_no_lane_and_no_default() {
        let two = reg(vec![lane("c-1", "default"), lane("c-2", "books")], "c-1", 3);
        let pane = agent("w1:p1", HOME);
        let answer = resolve(&two, &pane, HOME, "demo");
        assert!(answer.is_ambiguous());
        // Liveness: the project is not declared coordinator-less.
        assert!(answer.counts_as_coordinator());
        // But nothing anywhere reads it as a lane.
        assert_eq!(answer.lane_id(), None);
        let seen = two.sightings(&[pane], HOME, "demo");
        assert_eq!(seen.len(), 1);
        let rows = views(&two, &seen);
        assert!(rows.iter().all(|r| r.panes.is_empty()), "no lane claims an ambiguous pane");
        let line = identity_line(&view(&two, vec![agent("w1:p1", HOME)], "w1:p1", true));
        assert!(!line.contains("dir"), "{line}");
        assert!(line.contains("ambiguous: no token, no record match, 2 open lanes"), "{line}");
    }

    // ------------------------------------------------------ ownership input

    #[test]
    fn a_new_thread_inherits_the_lane_of_the_terminal_that_started_it() {
        let (world, project) = temp_project("demo");
        let mut registry = Registry::synthesized(&project);
        registry.create("books", "收藏");
        registry.save(&project).unwrap();
        let mut worker = agent("w2:p1", "/elsewhere");
        worker.tokens.insert(TOKEN.into(), "c-2".into());
        let runner = crate::runner::fake::FakeRunner::new();
        let with_terminal = |terminal: &str| {
            let env = crate::paths::Env::for_test(world.path(), &[("HC_TERMINAL_ID", terminal)]);
            Ctx {
                env: Box::leak(Box::new(env)) as &crate::paths::Env,
                root: world.path().join("root"),
                config_dir: world.path().join("cfg"),
                runner: &runner,
                detached_ticker: false,
            }
        };
        // A known token names the lane.
        assert_eq!(lane_of_initiator(&with_terminal("term-w2:p1"), &project, &[worker.clone()]), "c-2");
        // No `HC_TERMINAL_ID`: the default lane.
        assert_eq!(lane_of_initiator(&with_terminal(""), &project, &[worker.clone()]), "");
        // A terminal the session does not list: the default lane.
        assert_eq!(lane_of_initiator(&with_terminal("term-w9:p9"), &project, &[worker]), "");
        // Ambiguous (two open lanes, an agent in the folder, no token): empty,
        // never a guess.
        let folder_pane = agent("w3:p1", HOME);
        assert_eq!(lane_of_initiator(&with_terminal("term-w3:p1"), &project, &[folder_pane]), "");
    }

    #[test]
    fn a_context_read_from_a_coordinators_terminal_sees_that_lane() {
        // Two lanes, both working in the project folder: the folder says nothing,
        // a token says everything. The reader is the second lane's coordinator,
        // whose terminal id is the only thing a process is told about itself.
        let (world, project) = temp_project("demo");
        let mut registry = Registry::synthesized(&project);
        let books = registry.create("books", "收藏").id.clone();
        registry.save(&project).unwrap();
        let mut shares = agent("w1:p1", HOME);
        shares.tokens.insert(TOKEN.into(), "c-1".into());
        let mut books_pane = agent("w1:p2", HOME);
        books_pane.tokens.insert(TOKEN.into(), books.clone());
        let runner = crate::runner::fake::FakeRunner::new();
        let env = crate::paths::Env::for_test(world.path(), &[("HC_TERMINAL_ID", "term-w1:p2")]);
        let ctx = Ctx {
            env: Box::leak(Box::new(env)) as &crate::paths::Env,
            root: world.path().join("root"),
            config_dir: world.path().join("cfg"),
            runner: &runner,
            detached_ticker: false,
        };
        let session = crate::threads::SessionView {
            herdr: crate::core::Core::new("hc", "", &runner),
            socket: String::new(),
            agents: vec![shares, books_pane],
            panes: Vec::new(),
        };
        let view = View::with_session(&ctx, &project, Some(&session));
        assert_eq!(view.this_pane, "w1:p2", "the terminal names the pane, not the other way round");
        let scope = reader_scope(&project, &view).unwrap();
        assert_eq!(scope.lane, books);
        assert_ne!(scope.lane, scope.default_lane, "a reader in a second lane must not read the default lane");
        // The same project read from a terminal no agent occupies: the default
        // lane, as §8 specifies for a reader with no lane.
        let other = crate::paths::Env::for_test(world.path(), &[("HC_TERMINAL_ID", "term-gone")]);
        let ctx = Ctx {
            env: Box::leak(Box::new(other)) as &crate::paths::Env,
            root: world.path().join("root"),
            config_dir: world.path().join("cfg"),
            runner: &runner,
            detached_ticker: false,
        };
        let view = View::with_session(&ctx, &project, Some(&session));
        assert_eq!(reader_scope(&project, &view).unwrap().lane, view.registry.default_lane().unwrap().id);
    }

    /// A context whose session is a fake core: `lane close`/`lane open` read it
    /// back after the registry write, to say whether the pane is still running.
    fn fake_ctx<'a>(world: &tempfile::TempDir, core: &'a crate::fake_hc::FakeCore) -> Ctx<'a> {
        Ctx {
            env: Box::leak(Box::new(crate::paths::Env::for_test(world.path(), &[]))),
            root: world.path().join("root"),
            config_dir: world.path().join("cfg"),
            runner: core,
            detached_ticker: false,
        }
    }

    /// law's shape since 2026-11-17: two lanes with the id `c-1`, the second
    /// empty and created later. `lane close` used to compare **ids**, so the
    /// default lane's threads counted as the empty lane's and it could never be
    /// closed (`still has 6 open threads: t-0334, …` for a lane with none).
    #[test]
    fn closing_one_of_two_lanes_that_share_an_id_counts_only_its_own_threads() {
        let world = tempfile::tempdir().unwrap();
        let project = project::create(&world.path().join("root"), "law", vec![]).unwrap();
        // The real record, whose `default` is empty: the default lane is then
        // the newest `last_active`, which is law's live lane and not the empty
        // one created later.
        let mut live = lane_at("c-1", "default", "t5h", "");
        live.last_active = "2026-11-18T03:12:43Z".into();
        reg(
            vec![live, Lane { last_active: "2026-11-17T09:45:32Z".into(), ..lane("c-1", "coordinator2") }],
            "",
            2,
        )
        .save(&project)
        .unwrap();
        let blocking = crate::thread::allocate(&project, |t| {
            t.title = "the default lane's".into();
            t.status = crate::thread::Status::Open;
        })
        .unwrap();
        let core = crate::fake_hc::FakeCore::new();
        let ctx = fake_ctx(&world, &core);

        // The empty duplicate goes: the open thread is not its own.
        lane_close(&ctx, &project, "coordinator2").unwrap();
        let after = Registry::load(&project).unwrap();
        assert!(!after.lanes[1].is_open(), "the empty duplicate is closed");
        assert!(after.lanes[0].is_open(), "the lane that really has the thread stays open");

        // And the lane the thread *does* belong to is still refused, with the id.
        let error = lane_close(&ctx, &project, "default").unwrap_err().to_string();
        assert!(error.contains("still has 1 open threads"), "{error}");
        assert!(error.contains(&blocking.id), "{error}");
    }

    /// The regression the guard above must not break: one lane, one open thread,
    /// refused, and nothing written.
    #[test]
    fn a_lane_with_an_open_thread_is_still_refused() {
        let world = tempfile::tempdir().unwrap();
        let project = project::create(&world.path().join("root"), "demo", vec![]).unwrap();
        reg(vec![lane("c-1", "default")], "c-1", 2).save(&project).unwrap();
        let open = crate::thread::allocate(&project, |t| {
            t.title = "still going".into();
            t.status = crate::thread::Status::Starting;
        })
        .unwrap();
        let core = crate::fake_hc::FakeCore::new();
        let ctx = fake_ctx(&world, &core);
        let error = lane_close(&ctx, &project, "c-1").unwrap_err().to_string();
        assert!(error.contains("still has 1 open threads"), "{error}");
        assert!(error.contains(&open.id), "{error}");
        assert!(Registry::load(&project).unwrap().lanes[0].is_open(), "nothing was closed");
    }

    // ---------------------------------------------------------- the store

    #[test]
    fn synthesis_reads_the_record_as_one_lane_and_writes_nothing() {
        let (_world, project) = temp_project("demo");
        project
            .update_coordinator(|c| {
                c.pane_id = "w1:p1".into();
                c.agent_session = "sess-1".into();
                c.profile = "pi-deepseek-flash-high".into();
            })
            .unwrap();
        let registry = Registry::for_project(&project);
        assert!(!exists(&project), "a read must not create {}", registry_path(&project).display());
        assert_eq!(registry.lanes.len(), 1);
        let lane = &registry.lanes[0];
        assert_eq!(lane.id, "c-1");
        assert_eq!(lane.name, DEFAULT_NAME);
        assert_eq!(lane.label, "Demo", "the display name, not the slug");
        assert_eq!(lane.status, Status::Open);
        assert_eq!(lane.pane_id, "w1:p1");
        assert_eq!(lane.agent_session, "sess-1");
        assert_eq!(lane.profile, "pi-deepseek-flash-high");
        assert_eq!(registry.default, "c-1");
        assert_eq!(registry.next, 2);
        assert!(!exists(&project));
    }

    #[test]
    fn synthesis_without_any_record_still_gives_one_open_lane() {
        let (_world, project) = temp_project("demo");
        let registry = Registry::for_project(&project);
        assert_eq!(registry.lanes.len(), 1);
        assert!(registry.lanes[0].pane_id.is_empty());
        assert_eq!(registry.default, "c-1");
        let home = project_home(&project);
        assert_eq!(
            resolve(&registry, &agent("w1:p1", &home), &home, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Dir
            }
        );
        assert!(!exists(&project));
    }

    #[test]
    fn ensure_written_creates_the_file_once_and_never_twice() {
        let (_world, project) = temp_project("demo");
        project.update_coordinator(|c| c.pane_id = "w1:p1".into()).unwrap();
        assert!(Registry::ensure_written(&project).unwrap());
        assert!(exists(&project));
        let text = std::fs::read_to_string(registry_path(&project)).unwrap();
        assert!(text.contains("\"id\": \"c-1\""), "{text}");
        assert!(text.contains("\"name\": \"default\""));
        assert!(text.contains("\"next\": 2"));
        // A second call leaves the file alone: a hand-edit survives.
        std::fs::write(registry_path(&project), text.replace("\"next\": 2", "\"next\": 9")).unwrap();
        assert!(!Registry::ensure_written(&project).unwrap());
        assert_eq!(Registry::load(&project).unwrap().next, 9);
        assert!(exists(&project));
    }

    #[test]
    fn ensure_written_migrates_inbox_seen_atomically() {
        let (_world, project) = temp_project("demo");
        let old_seen = project.state_dir().join("inbox-seen.json");
        std::fs::create_dir_all(project.state_dir()).unwrap();
        std::fs::write(&old_seen, r#"{"seen":["item-1"]}"#).unwrap();

        assert!(Registry::ensure_written(&project).unwrap());
        let new_seen = project.state_dir().join("inbox-seen").join(format!("{FALLBACK_ID}.json"));
        assert!(new_seen.is_file(), "pre-lane inbox-seen.json must be migrated to c-1.json");
        assert_eq!(std::fs::read_to_string(&new_seen).unwrap(), r#"{"seen":["item-1"]}"#);
    }

    #[test]
    fn ids_come_from_the_counter_and_never_come_back() {
        let mut registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        assert_eq!(registry.create("fix", "抢修").id, "c-2");
        assert_eq!(registry.create("books", "收藏").id, "c-3");
        assert_eq!(registry.next, 4);
        // A close releases no id: c-2 stays c-2 forever.
        registry.lanes.iter_mut().find(|l| l.id == "c-2").unwrap().status = Status::Closed;
        assert_eq!(registry.create("other", "Other").id, "c-4");
        assert_eq!(registry.get("c-2").unwrap().status, Status::Closed);
        // A registry written by hand with no counter still allocates c-1 and
        // then moves past it.
        let mut fresh = Registry::default();
        assert_eq!(fresh.alloc_id(), "c-1");
        assert_eq!(fresh.alloc_id(), "c-2");
        assert_eq!(fresh.next, 3);
        // A registry whose counter was never moved on (how law got two `c-1`
        // lanes on 2026-11-17) skips the id it already holds instead of handing
        // it out twice.
        let mut stale = reg(vec![lane("c-1", "default")], "c-1", 0);
        assert_eq!(stale.alloc_id(), "c-2");
        assert_eq!(stale.next, 3);
    }

    #[test]
    fn create_never_reuses_an_id_whatever_the_name_or_label_says() {
        // Two lanes with the same name and label are two lanes: the id is what
        // identifies one, so `create` must allocate, never match. Reusing an id
        // here is how law ended up with two `c-1` records.
        let mut registry = reg(vec![lane_named("c-1", "default", "Demo")], "c-1", 2);
        let first = registry.create("books", "收藏").id.clone();
        let second = registry.create("books", "收藏").id.clone();
        assert_eq!((first.as_str(), second.as_str()), ("c-2", "c-3"));
        assert_eq!(registry.next, 4);
        assert_eq!(registry.lanes.len(), 3);
        for id in ["c-1", "c-2", "c-3"] {
            assert_eq!(registry.lanes.iter().filter(|lane| lane.id == id).count(), 1, "{id}");
        }
        assert!(registry.duplicate_ids().is_empty());
    }

    #[test]
    fn a_registry_that_names_one_id_twice_is_reported_and_never_silently_resolved() {
        let duplicate = reg(
            vec![
                lane_named("c-1", "default", "Demo"),
                Lane { status: Status::Closed, ..lane_named("c-1", "coordinator2", "coordinator2") },
            ],
            "c-1",
            2,
        );
        assert_eq!(
            duplicate.duplicate_ids(),
            vec![("c-1".to_string(), vec!["default".to_string(), "coordinator2".to_string()])]
        );
        let message = duplicate.duplicate_message().expect("a duplicate is reported");
        assert!(message.starts_with("lane ids are not unique: c-1 appears twice (default, coordinator2);"), "{message}");
        assert!(message.contains("fix .state/lanes.json by hand or with the coordinator's help"), "{message}");
        // A sane registry says nothing, and names every handle that collides.
        assert!(reg(vec![lane("c-1", "default"), lane("c-2", "books")], "c-1", 3).duplicate_message().is_none());
        let three = reg(
            vec![lane_named("c-1", "a", "A"), lane_named("c-1", "b", "B"), lane_named("c-1", "c", "C")],
            "c-1",
            2,
        );
        assert!(three.duplicate_message().unwrap().contains("c-1 appears 3 times (a, b, c)"));
    }

    #[test]
    fn lane_list_prints_the_duplicate_verdict_before_its_rows() {
        let duplicate = reg(
            vec![
                lane_named("c-1", "default", "Demo"),
                Lane { status: Status::Closed, ..lane_named("c-1", "coordinator2", "coordinator2") },
            ],
            "c-1",
            2,
        );
        let text = view(&duplicate, vec![], "", false).list_text();
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.iter().any(|line| line.starts_with("lane ids are not unique: c-1 appears twice (default, coordinator2)")),
            "{text}"
        );
        // Both records are still printed: the point is to expose them, not to
        // hide one behind the other.
        assert_eq!(lines.iter().filter(|line| line.starts_with("c-1\t")).count(), 2, "{text}");
    }

    #[test]
    fn a_lane_file_that_names_one_id_twice_loads_and_says_so() {
        let (_world, project) = temp_project("demo");
        std::fs::write(
            registry_path(&project),
            r#"{"lanes":[{"id":"c-1","name":"default"},{"id":"c-1","name":"coordinator2","status":"closed"}],"default":"c-1","next":2}"#,
        )
        .unwrap();
        let loaded = Registry::load(&project).expect("a duplicate id still reads");
        assert!(loaded.duplicate_message().is_some(), "the file is reported, not repaired in memory");
        // Reading it writes nothing: the fix is the user's decision.
        assert_eq!(std::fs::read_to_string(registry_path(&project)).unwrap().matches("\"id\":\"c-1\"").count(), 2);
    }

    #[test]
    fn a_lane_serializes_no_goal() {
        let json = serde_json::to_value(Lane::default()).unwrap();
        assert!(json.get("goal").is_none(), "{json}");
    }

    /// A lane whose coordinator terminal is gone keeps its name: the next
    /// `open --lane` must not be handed `hpc-demo-1` again, which is how law's
    /// `c-3` and `c-4` came to answer to one name (2026-11-26).
    #[test]
    fn a_recorded_coordinator_name_stays_taken_while_its_lane_exists() {
        let (_world, project) = temp_project("demo");
        let mut registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        registry.lanes[0].agent_name = "hpc-demo".into();
        // c-2 was opened and its pane is gone: the record keeps the name.
        let second = registry.create("coordinator2", "coordinator2");
        second.id = "c-2".into();
        second.agent_name = "hpc-demo-1".into();
        registry.next = 3;
        registry.save(&project).unwrap();
        let record = Coordinator { agent_name: "hpc-demo".into(), ..Coordinator::default() };
        crate::project::write_json(&project.state_dir().join(COORDINATOR_FILE), &record).unwrap();

        let taken = coordinator_names(&project);
        assert_eq!(taken, vec!["hpc-demo".to_string(), "hpc-demo-1".to_string()], "both names are in use");
        assert_eq!(crate::names::free_coordinator("demo", &taken), "hpc-demo-2");
        // `open` asks about the *other* lanes only: a lane reopening keeps the
        // name its own record holds, and a new lane gets the free one.
        assert_eq!(names_of_other_lanes(&project, "c-2"), vec!["hpc-demo".to_string()]);
        assert_eq!(names_of_other_lanes(&project, "c-1"), vec!["hpc-demo-1".to_string()]);
        let mut fresh = vec!["hpc-demo".to_string(), "hpc-demo-1".to_string()];
        assert_eq!(crate::names::free_coordinator("demo", &fresh), "hpc-demo-2");
        fresh.truncate(1);
        assert_eq!(crate::names::free_coordinator("demo", &fresh), "hpc-demo-1", "a lane may keep its own name");
        // A name one lane answers to is not evidence for another lane.
        assert_eq!(lanes_holding_name(&project, "c-3", "hpc-demo-1"), vec!["c-2".to_string()]);
        assert!(lanes_holding_name(&project, "c-2", "hpc-demo-1").is_empty());
        assert!(lanes_holding_name(&project, "c-3", "hpc-demo-2").is_empty());
    }

    /// The lane's own recorded name is the one its coordinator record reports;
    /// `coordinator.json` only stands in for a record written before lanes
    /// recorded names.
    #[test]
    fn a_lanes_own_name_beats_the_shared_record() {
        let (_world, project) = temp_project("demo");
        let registry = reg(vec![Lane { agent_name: "hpc-demo-1".into(), ..lane("c-2", "books") }], "c-2", 3);
        let shared = Coordinator { agent_name: "hpc-demo".into(), ..Coordinator::default() };
        crate::project::write_json(&project.state_dir().join(COORDINATOR_FILE), &shared).unwrap();
        let record = registry.get("c-2").unwrap();
        assert_eq!(registry.coordinator_for(&project, record).agent_name, "hpc-demo-1");
        // A record with no name of its own reads the shared one, as before.
        let old = reg(vec![lane("c-2", "books")], "c-2", 3);
        assert_eq!(old.coordinator_for(&project, old.get("c-2").unwrap()).agent_name, "hpc-demo");
    }

    /// Two open lanes recording one pane is what the repair bug left behind:
    /// `lane list` says so before the rows, and the fix stays the user's call.
    #[test]
    fn lane_list_reports_two_lanes_that_record_one_pane() {
        let shared = reg(
            vec![
                Lane { pane_id: "hp-coordinator-3eec69".into(), ..lane("c-3", "coordinator3") },
                Lane { pane_id: "hp-coordinator-3eec69".into(), ..lane("c-4", "coordinator4") },
            ],
            "c-3",
            5,
        );
        let text = view(&shared, vec![], "", false).list_text();
        assert!(text.contains("lane records share a coordinator pane"), "{text}");
        assert!(text.contains("hp-coordinator-3eec69 is recorded by 2 lanes (coordinator3, coordinator4)"), "{text}");
        // Both records are still printed.
        assert_eq!(text.lines().filter(|line| line.starts_with("c-3\t") || line.starts_with("c-4\t")).count(), 2, "{text}");
        // A closed lane's retired pane is not a second claim.
        let retired = reg(
            vec![
                Lane { pane_id: "hp-1".into(), ..lane("c-1", "default") },
                Lane { pane_id: "hp-1".into(), status: Status::Closed, ..lane("c-2", "old") },
            ],
            "c-1",
            3,
        );
        assert!(retired.duplicate_panes().is_empty());
        assert!(retired.duplicate_pane_message().is_none());
    }

    #[test]
    fn round_trip_keeps_every_field_and_loads_a_file_without_them() {
        let (_world, project) = temp_project("demo");
        let mut registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        let lane = registry.create("books", "收藏");
        lane.profile = "pi-deepseek-flash-high".into();
        lane.pane_id = "w1:p3".into();
        lane.agent_session = "sess-3".into();
        lane.last_active = "2026-10-25T10:42:11Z".into();
        registry.save(&project).unwrap();
        assert_eq!(Registry::load(&project).unwrap(), registry);
        // An old-style file with only some fields still loads, and a `goal` a
        // lane carried before that field was removed is ignored.
        std::fs::write(
            registry_path(&project),
            r#"{"lanes":[{"id":"c-1","name":"default","goal":"old goal"}],"default":"c-1","next":2}"#,
        )
        .unwrap();
        let loaded = Registry::load(&project).unwrap();
        assert_eq!(loaded.lanes[0].status, Status::Open);
        assert_eq!(loaded.lanes[0].label, "");
        assert_eq!(loaded.lanes[0].pane_id, "");
        assert_eq!(loaded.next, 2);
        // Unknown keys are ignored, so a newer file loads in this one.
        std::fs::write(
            registry_path(&project),
            r#"{"lanes":[{"id":"c-1","name":"default","status":"closed","future":1}],"default":"c-1","next":2,"later":true}"#,
        )
        .unwrap();
        assert_eq!(Registry::load(&project).unwrap().lanes[0].status, Status::Closed);
        // A file that does not parse reads as "no registry", not as a failure.
        std::fs::write(registry_path(&project), "not json").unwrap();
        assert_eq!(Registry::load(&project), None);
        assert_eq!(Registry::for_project(&project).lanes.len(), 1);
    }

    #[test]
    fn an_empty_lane_field_reads_as_the_default_lane() {
        let registry = reg(vec![lane("c-1", "default"), lane("c-2", "books")], "c-2", 3);
        assert_eq!(registry.lane_of("").unwrap().id, "c-2");
        assert_eq!(registry.lane_of("c-1").unwrap().id, "c-1");
        assert_eq!(registry.lane_of("c-9"), None);
        assert!(registry.is_default("c-2"));
        assert!(!registry.is_default("c-1"));
    }

    #[test]
    fn the_default_lane_survives_a_closed_default_by_election() {
        let mut registry = reg(vec![lane("c-1", "default"), lane("c-2", "books")], "c-1", 3);
        assert_eq!(registry.default_lane().unwrap().id, "c-1");
        // Close the default: the open lane with the newest last_active wins.
        registry.lanes[0].status = Status::Closed;
        registry.lanes[1].last_active = "2026-02-01T00:00:00Z".into();
        assert_eq!(registry.default_lane().unwrap().id, "c-2");
        // Ties break by lowest id.
        let mut a = lane("c-7", "a");
        a.last_active = "2026-02-01T00:00:00Z".into();
        let mut b = lane("c-3", "b");
        b.last_active = "2026-02-01T00:00:00Z".into();
        let elected = reg(vec![closed_lane("c-1"), a, b], "c-1", 8);
        assert_eq!(elected.default_lane().unwrap().id, "c-3");
        // A default id the registry does not know also elects.
        let mut stranger = reg(vec![lane("c-1", "a"), lane("c-2", "b")], "c-9", 3);
        stranger.lanes[1].last_active = "2026-03-01T00:00:00Z".into();
        assert_eq!(stranger.default_lane().unwrap().id, "c-2");
        // Nothing open at all: c-1 is the default again.
        let all_closed = reg(vec![closed_lane("c-1"), closed_lane("c-2")], "c-2", 3);
        assert_eq!(all_closed.default_lane().unwrap().id, "c-1");
        let empty = Registry::default();
        assert_eq!(empty.default_lane(), None);
    }

    // --------------------------------------------------- the view layer

    #[test]
    fn the_default_lane_views_as_the_coordinator_record() {
        let (_world, project) = temp_project("demo");
        let record = project
            .update_coordinator(|c| {
                c.socket = "/s/a.sock".into();
                c.workspace_id = "w1".into();
                c.tab_id = "w1:t1".into();
                c.pane_id = "w1:p1".into();
                c.agent_name = "hp-demo-coordinator".into();
                c.cwd = HOME.into();
                c.agent = "claude".into();
                c.profile = "pi-high".into();
                c.agent_session = "sess-1".into();
            })
            .unwrap();
        // No registry: `Project::coordinator()` is the record itself.
        assert_eq!(project.coordinator().unwrap(), record);
        // With one, the default lane reads back the same record, because the
        // synthesized lane is the record.
        assert_eq!(Registry::for_project(&project).default_coordinator(&project).unwrap(), record);
        assert_eq!(project.coordinator().unwrap(), record);
        // Now the lane disagrees about the pane: the view follows the lane,
        // and keeps the shared session and folder fields from the record.
        let mut registry = Registry::synthesized(&project);
        registry.lanes[0].pane_id = "w7:p3".into();
        registry.lanes[0].agent_session = "sess-9".into();
        registry.lanes[0].profile = "".into();
        registry.save(&project).unwrap();
        let view = project.coordinator().unwrap();
        assert_eq!((view.pane_id.as_str(), view.agent_session.as_str(), view.profile.as_str()), ("w7:p3", "sess-9", ""));
        assert_eq!((view.socket.as_str(), view.cwd.as_str(), view.agent_name.as_str(), view.agent.as_str()), ("/s/a.sock", HOME, "hp-demo-coordinator", "claude"));
        assert_eq!(view.workspace_id, "w1");
        assert_eq!(view.tab_id, "w1:t1");
    }

    #[test]
    fn a_project_with_no_record_at_all_has_no_coordinator_to_lose() {
        let (_world, project) = temp_project("demo");
        assert_eq!(project.coordinator(), None);
        assert_eq!(Registry::for_project(&project).default_coordinator(&project), Some(Coordinator::default()));
    }

    #[test]
    fn the_token_is_written_only_for_a_project_that_has_a_registry() {
        let (_world, project) = temp_project("demo");
        project.update_coordinator(|c| c.pane_id = "w1:p1".into()).unwrap();
        // No lanes.json: no token. Pre-lane projects report exactly what they
        // reported before lanes existed.
        assert_eq!(token_for_pane(&project, "w1:p1"), None);
        Registry::ensure_written(&project).unwrap();
        assert_eq!(token_for_pane(&project, "w1:p1"), Some("c-1".into()));
        assert_eq!(token_for_pane(&project, "w9:p9"), Some("c-1".into()), "one open lane answers for any coordinator pane");
        assert_eq!(token_for_pane(&project, ""), None);
        // Two lanes and a pane no record claims: nothing is written rather
        // than a token that might lie.
        let mut registry = Registry::load(&project).unwrap();
        let id = registry.create("books", "收藏").id.clone();
        registry.lanes.iter_mut().find(|l| l.id == id).unwrap().pane_id = "w2:p2".into();
        registry.save(&project).unwrap();
        assert_eq!(token_for_pane(&project, "w2:p2"), Some("c-2".into()));
        assert_eq!(token_for_pane(&project, "w1:p1"), Some("c-1".into()));
        assert_eq!(token_for_pane(&project, "w5:p5"), None);
    }

    // ------------------------------------------------------- rendering

    #[test]
    fn the_identity_line_of_a_single_lane_project() {
        let registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        assert_eq!(
            identity_line(&view(&registry, vec![agent("w1:p1", HOME)], "w1:p1", true)),
            "Coordinators: w1:p1 (dir, lane c-1, this pane) · default lane c-1\n"
        );
        assert_eq!(
            identity_line(&view(&registry, vec![agent("w1:p1", HOME)], "w9:p9", true)),
            "Coordinators: w1:p1 (dir, lane c-1, other pane) · default lane c-1\n"
        );
        // A token read, in the doc's own shape.
        assert_eq!(
            identity_line(&view(&registry, vec![claiming("w1D3:p1", HOME, "c-1")], "w1D3:p1", true)),
            "Coordinators: w1D3:p1 (token, lane c-1, this pane) · default lane c-1\n"
        );
        // Nothing to report, and still a line: the default is named.
        assert_eq!(identity_line(&view(&registry, vec![], "w1:p1", true), ), "Coordinators: default lane c-1\n");
        assert_eq!(
            identity_line(&view(&registry, vec![], "w1:p1", false)),
            "Coordinators: session unreachable (no pane checked) · default lane c-1\n"
        );
        // A lane with no record of its own still names a default, and an empty
        // registry says there are none rather than printing nothing.
        let no_id = reg(vec![lane("c-1", "default")], "", 2);
        assert!(identity_line(&view(&no_id, vec![], "", true)).ends_with("default lane c-1\n"));
        assert_eq!(identity_line(&view(&Registry::default(), vec![], "", true)), "Coordinators: no lane\n");
    }

    #[test]
    fn an_ambiguous_pane_prints_its_reason_and_the_command_that_fixes_it() {
        let registry = reg(vec![lane_at("c-1", "fix", "w1D3:p1", "sess-1"), lane("c-2", "books")], "c-1", 3);
        let line = identity_line(&view(
            &registry,
            vec![claiming("w1D3:p1", "/elsewhere", "c-1"), agent("w1AB:p1", HOME)],
            "w1D3:p1",
            true,
        ));
        assert_eq!(
            line,
            "Coordinators: w1D3:p1 (token, lane c-1, this pane) · w1AB:p1 (ambiguous: no token, no record match, 2 open lanes share this folder — run `hp lane adopt <lane>` in it) · lanes c-1 c-2 of 2 (default c-1)\n",
            "{line}"
        );
        // Not the word "ambiguous" alone: a coordinator can hand the user a
        // one-line fix.
        assert!(line.contains("hp lane adopt"), "{line}");
    }

    #[test]
    fn a_closed_lane_stays_on_the_line_marked_closed() {
        let registry = reg(vec![lane("c-1", "default"), closed_lane("c-2")], "c-1", 3);
        assert_eq!(
            identity_line(&view(&registry, vec![claiming("w1AB:p1", "/elsewhere", "c-2")], "w1:p1", true)),
            "Coordinators: w1AB:p1 (token, lane c-2, closed, other pane) · lanes c-1 c-2 closed of 2 (default c-1)\n"
        );
    }

    #[test]
    fn views_pair_every_live_pane_with_its_lane() {
        let registry = reg(
            vec![lane_at("c-1", "default", "w1:p1", "sess-1"), lane_at("c-2", "books", "w2:p1", "sess-2")],
            "c-1",
            3,
        );
        let seen = registry.sightings(
            &[
                claiming("w1:p1", "/elsewhere", "c-1"),
                with_session("w2:p1", HOME, "sess-2"),
                agent("w4:p1", HOME),
                agent("w3:p1", "/elsewhere"),
            ],
            HOME,
            "demo",
        );
        let rows = views(&registry, &seen);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].lane.id, "c-1");
        assert!(rows[0].is_default);
        assert_eq!(rows[0].panes, vec![("w1:p1".to_string(), "token")]);
        assert!(!rows[1].is_default);
        assert_eq!(rows[1].panes, vec![("w2:p1".to_string(), "record")]);
        // The pane that refused (w4) belongs to no row — `identity_line` shows
        // it — and a pane nothing resolves (w3) is not a coordinator at all.
        assert!(!seen.iter().any(|s| s.pane_id == "w3:p1"));
        assert!(seen.iter().any(|s| s.pane_id == "w4:p1" && s.resolution.is_ambiguous()));
        // A token for a lane the registry does not have is never turned into a
        // row either: it resolves to `Ambiguous`, which the line prints.
        let seen = registry.sightings(&[claiming("w8:p8", "/elsewhere", "c-4")], HOME, "demo");
        assert_eq!(views(&registry, &seen).len(), 2);
        assert!(seen[0].resolution.is_ambiguous(), "{:?}", seen[0]);
        let line = identity_line(&view(&registry, vec![claiming("w8:p8", "/elsewhere", "c-4")], "", true));
        assert!(line.contains("ambiguous: token hp_lane=c-4 names no lane"), "{line}");
    }

    #[test]
    fn a_pane_another_project_owns_is_never_resolved_here() {
        // Lane ids are unique inside one project, not across a session: every
        // project's first lane is `c-1`. All of this is one Herdr session.
        let registry = reg(vec![lane("c-1", "default")], "c-1", 2);
        let mut mine = agent("w1:p1", "/elsewhere");
        mine.tokens.insert(crate::labels::PROJECT_TOKEN.into(), "demo".into());
        mine.tokens.insert(TOKEN.into(), "c-1".into());
        assert_eq!(
            resolve(&registry, &mine, HOME, "demo"),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Token
            }
        );
        // The very same pane and tokens, asked by another project: nobody's,
        // and not even printed as if it were.
        assert_eq!(resolve(&registry, &mine, HOME, "law"), LaneResolution::None);
        assert!(registry.sightings(&[mine.clone()], HOME, "law").is_empty());
        assert_eq!(registry.sightings(&[mine], HOME, "demo").len(), 1);
        // A pane that names no project at all — a fresh report, an expired
        // TTL, one started by hand — is judged by the rules, not refused for
        // silence.
        let mut blank = agent("w1:p1", "/elsewhere");
        blank.tokens.insert(TOKEN.into(), "c-1".into());
        assert_eq!(resolve(&registry, &blank, HOME, "law").lane_id(), Some("c-1"));
        // With neither a project token nor a lane token it falls to the folder,
        // exactly as it did before lanes: here, nowhere near it, so nobody's.
        blank.tokens = Default::default();
        assert_eq!(resolve(&registry, &blank, HOME, "law"), LaneResolution::None);
    }

    #[test]
    fn an_unrecognized_pane_reading_its_own_digest_says_so() {
        // The `herdr-projects` incident: the coordinator's shell sat in
        // `/Users/maxyou`, its recorded session no longer matched, and so every
        // rule missed. The project was treated as having no coordinator, nudges
        // stopped, and nothing was logged for a week.
        let registry = reg(vec![lane_at("c-1", "default", "w1D3:p1", "old-session")], "c-1", 2);
        let drifted = with_session("w1D3:p1", "/Users/maxyou", "new-session");
        assert_eq!(resolve(&registry, &drifted, HOME, "demo"), LaneResolution::None);
        // Read from that pane, the line names it and gives the fix.
        assert_eq!(
            identity_line(&view(&registry, vec![drifted.clone()], "w1D3:p1", true)),
            "Coordinators: w1D3:p1 (degraded, lane c-1, this pane: its recorded session no longer matches and it works in /Users/maxyou, outside /r/demo) — run `hp lane adopt c-1` in it · default lane c-1\n"
        );
        // A pane that resolves is never also called degraded.
        let matched = identity_line(&view(&registry, vec![with_session("w1D3:p1", "/Users/maxyou", "old-session")], "w1D3:p1", true));
        assert_eq!(matched, "Coordinators: w1D3:p1 (record, lane c-1, this pane) · default lane c-1\n");
        // Another project's pane is not this project's degraded lane either.
        let mut theirs = with_session("w1D3:p1", "/Users/maxyou", "new-session");
        theirs.tokens.insert(crate::labels::PROJECT_TOKEN.into(), "other".into());
        let line = identity_line(&view(&registry, vec![theirs], "w1D3:p1", true));
        assert!(!line.contains("degraded"), "{line}");
        assert!(line.contains("this pane w1D3:p1 is no lane's coordinator"), "{line}");
    }

    #[test]
    fn a_pane_is_named_once_however_many_lanes_point_at_it() {
        // Found by running the real binary: a pane that is already on the line
        // as `ambiguous` must not also appear as a second entry about its lane,
        // or the reader counts two coordinators where one sits.
        let registry = reg(
            vec![lane_at("c-1", "fix", "w1D3:p1", "sess-1"), lane_at("c-2", "books", "w1AB:p1", "sess-old")],
            "c-1",
            3,
        );
        let line = identity_line(&view(
            &registry,
            vec![claiming("w1D3:p1", "/elsewhere", "c-1"), agent("w1AB:p1", HOME)],
            "",
            true,
        ));
        assert_eq!(
            line,
            "Coordinators: w1D3:p1 (token, lane c-1, other pane) · w1AB:p1 (ambiguous: no token, no record match, 2 open lanes share this folder — run `hp lane adopt <lane>` in it) · lanes c-1 c-2 of 2 (default c-1)\n",
            "{line}"
        );
        assert_eq!(line.matches("w1AB:p1").count(), 1, "one entry per pane: {line}");
    }

    #[test]
    fn a_lane_whose_pane_is_alive_is_never_called_gone() {
        // Also found by running it: the orphan note used to say "the pane it
        // last ran in is gone" about a pane that was listed and alive, and told
        // the user to `open`, which starts a second coordinator beside the one
        // already running (§6.4 says exactly that this must not be suggested).
        let registry = reg(vec![lane_at("c-1", "default", "w1:p1", "sess-1")], "c-1", 2);
        // The pane lives outside the folder with a new session: degraded, not
        // gone, and `lane list` must not offer `open` for it.
        let rendered = view(&registry, vec![with_session("w1:p1", "/elsewhere", "sess-2")], "", true);
        let text = rendered.list_text();
        assert!(text.contains("degraded"), "{text}");
        assert!(!text.contains("has no live coordinator"), "{text}");
        assert!(!text.contains("open demo --lane c-1"), "{text}");
        assert_eq!(list_json(&rendered)[0]["orphan"], serde_json::json!(false));
        // The same lane with its pane actually gone: then, and only then, the
        // note appears.
        let gone = view(&registry, vec![with_session("w9:p9", "/elsewhere", "sess-9")], "w9:p9", true);
        let text = gone.list_text();
        assert!(
            text.contains("lane c-1 (default) has no live coordinator; core lists no agent in the pane it last ran in, w1:p1 — start one with `open demo --lane c-1`"),
            "{text}"
        );
        assert_eq!(list_json(&gone)[0]["orphan"], serde_json::json!(true));
        // Never started: no recorded pane, and no claim that one was lost.
        let fresh = view(&reg(vec![lane("c-1", "default")], "c-1", 2), vec![], "", true);
        assert!(fresh.list_text().contains("lane c-1 (default) has no live coordinator — start one with `open demo --lane c-1`"), "{}", fresh.list_text());
    }

    #[test]
    fn an_unclaimed_lane_reports_its_status_without_renaming_its_pane() {
        // A lane whose recorded pane is listed, in the folder, with the very
        // session recorded — and yet another lane's token took it: the folder
        // pane still needs explaining, and "nothing explains it" is a fact.
        let registry = reg(vec![lane_at("c-1", "default", "w1:p1", "sess-1")], "c-1", 2);
        let statuses = view(&registry, vec![with_session("w1:p1", HOME, "sess-1")], "", true).lane_statuses();
        assert!(statuses.is_empty(), "the pane claimed it: {:?}", statuses);
        // A second lane and an unrecorded folder pane: the pane is shown as
        // ambiguous, the other lane is not orphaned by a pane it never had.
        let two = reg(vec![lane_at("c-1", "default", "w1:p1", "sess-1"), lane("c-2", "books")], "c-1", 3);
        let statuses = view(&two, vec![with_session("w1:p1", HOME, "sess-1")], "", true).lane_statuses();
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].orphan, "c-2 never had a pane: {}", statuses[0].why);
        assert_eq!(statuses[0].pane_id, None);
    }

    #[test]
    fn a_handle_resolves_to_a_lane_by_id_then_name_then_label() {
        let registry = reg(
            vec![lane_named("c-1", "fix", "抢修"), lane_named("c-2", "books", "收藏")],
            "c-1",
            3,
        );
        // An id is a handle that never changes, so it answers first: a lane
        // named after another lane's id still resolves to the id's owner.
        assert_eq!(registry.find("c-2").unwrap().name, "books");
        assert_eq!(registry.find("fix").unwrap().id, "c-1");
        // A display label works too, which is what a coordinator quoting the
        // coordinator label typed.
        assert_eq!(registry.find("收藏").unwrap().id, "c-2");
        assert_eq!(registry.find("c-9"), None);
        assert_eq!(registry.find(""), None);
        // A renamed handle is not the old one any more; the id stays.
        let mut renamed = registry.clone();
        renamed.lanes[0].name = "incidents".into();
        assert_eq!(renamed.find("incidents").unwrap().id, "c-1");
        assert_eq!(renamed.find("fix"), None);
    }

    #[test]
    fn resolving_against_a_project_reads_its_registry_and_its_home() {
        let (_world, project) = temp_project("demo");
        let home = project_home(&project);
        project.update_coordinator(|c| c.cwd = home.clone()).unwrap();
        // No registry, one synthesized lane, a pane in the home: the old answer.
        assert_eq!(
            resolve_in_project(&project, &agent("w1:p1", &home)),
            LaneResolution::Known {
                lane: "c-1".into(),
                rule: Rule::Dir
            }
        );
        // Two lanes written by hand: the same pane now refuses.
        let mut registry = Registry::synthesized(&project);
        registry.create("books", "收藏");
        registry.save(&project).unwrap();
        assert!(resolve_in_project(&project, &agent("w1:p1", &home)).is_ambiguous());
        // The lane's own recorded pane is still answerable from any folder.
        let mut agents = agent("w7:p7", "/elsewhere");
        agents.agent_session = Some(AgentSession { value: "s7".into() });
        assert_eq!(resolve_in_project(&project, &agents), LaneResolution::None);
        registry.lanes[1].pane_id = "w7:p7".into();
        registry.lanes[1].agent_session = "s7".into();
        registry.save(&project).unwrap();
        assert_eq!(
            resolve_in_project(&project, &agents),
            LaneResolution::Known {
                lane: "c-2".into(),
                rule: Rule::Record
            }
        );
    }

    #[test]
    fn lane_list_counts_threads_and_unhandled_items_for_each_lane() {
        let (_world, project) = temp_project("demo");
        let mut registry = Registry::synthesized(&project);
        registry.create("books", "收藏");
        registry.save(&project).unwrap();
        crate::thread::allocate(&project, |t| {
            t.title = "one".into();
            t.lane = "c-2".into();
            t.status = crate::thread::Status::Resolved;
        })
        .unwrap();
        crate::thread::allocate(&project, |t| {
            t.title = "two".into();
            t.lane = "c-2".into();
        })
        .unwrap();
        crate::inbox::write_in(&project, "c-2", "thread-state", "t-0001", "idle", "s", "").unwrap();
        crate::inbox::write_in(&project, "c-1", "thread-state", "t-0002", "idle", "s", "").unwrap();
        let counts = lane_counts(&project);
        assert_eq!(counts["c-1"], LaneCounts { threads: 0, inbox: 1 });
        assert_eq!(counts["c-2"], LaneCounts { threads: 2, inbox: 1 }, "resolved threads keep their lane's history");
        let rendered = View {
            registry,
            agents: vec![],
            home: HOME.into(),
            slug: "demo".into(),
            this_pane: "".into(),
            reachable: true,
            counts,
        };
        let text = rendered.list_text();
        assert!(text.contains("c-1\tdefault\topen\tdefault\tDemo\tlast_active=-\tpanes=-\tthreads=0\tinbox=1"), "{text}");
        assert!(text.contains("c-2\t\topen\tbooks\t收藏\tlast_active=-\tpanes=-\tthreads=2\tinbox=1"), "{text}");
        let json = list_json(&rendered);
        assert_eq!(json[1]["threads"], 2);
        assert_eq!(json[1]["inbox"], 1);
    }

    #[test]
    fn lane_list_prints_the_identity_line_and_one_row_per_lane() {
        let registry = reg(
            vec![
                lane_at_named("c-1", "fix", "抢修", "w1D3:p1", "sess-1"),
                Lane {
                    last_active: "2026-10-25T10:42:11Z".into(),
                    ..lane_named("c-2", "books", "收藏")
                },
            ],
            "c-1",
            3,
        );
        let agents = vec![claiming("w1D3:p1", "/elsewhere", "c-1"), agent("w1AB:p1", HOME)];
        let rendered = View {
            registry: registry.clone(),
            agents: agents.clone(),
            home: HOME.into(),
            slug: "demo".into(),
            this_pane: "w1D3:p1".into(),
            reachable: true,
            counts: BTreeMap::new(),
        };
        let text = rendered.list_text();
        let lines: Vec<&str> = text.lines().collect();
        // The listing's first line *is* the digest's line: one function, so
        // the two views §5.4 requires to agree cannot drift.
        assert_eq!(lines[0], identity_line(&rendered).trim_end(), "same facts, same words");
        assert_eq!(lines[1], "c-1\tdefault\topen\tfix\t抢修\tlast_active=-\tpanes=w1D3:p1(token)", "{lines:?}");
        assert_eq!(lines[2], "c-2\t\topen\tbooks\t收藏\tlast_active=2026-10-25T10:42:11Z\tpanes=-", "{lines:?}");
        // c-2 is open with no live coordinator, and the listing says it rather
        // than leaving `panes=-` to be noticed.
        assert_eq!(lines[3], "lane c-2 (收藏) has no live coordinator — start one with `open demo --lane c-2`", "{lines:?}");
        // The ambiguous pane is on the identity line but claims no lane, so it
        // is in no row: that is why both are printed together.
        assert!(!text.contains("w1AB:p1(token)"), "{text}");
        // An empty registry says so instead of printing nothing.
        let nothing = view(&Registry::default(), vec![], "", false);
        assert_eq!(identity_line(&nothing), "Coordinators: session unreachable (no pane checked) · no lane\n");
        // The JSON carries the same pairing, plus the orphan flag.
        let value = list_json(&rendered);
        assert_eq!(value[0]["panes"][0]["rule"], "token");
        assert_eq!(value[0]["panes"][0]["pane"], "w1D3:p1");
        assert_eq!(value[0]["orphan"], false);
        assert_eq!(value[1]["panes"].as_array().unwrap().len(), 0);
        assert_eq!(value[1]["orphan"], true);
        assert_eq!(value[0]["status"], "open");
        assert_eq!(value[0]["default"], true);
        assert_eq!(value[0]["label"], "抢修");
    }

    /// A thread record and an inbox item written before the `lane` field
    /// exists still load, and read as the default lane (§10: zero migration).
    #[test]
    fn old_lane_fields_load_as_the_default_lane() {
        let (_world, project) = temp_project("demo");
        std::fs::write(
            crate::thread::record_path(&project, "t-0001"),
            "id = 't-0001'\ntitle = 'Task'\nstatus = 'open'\nkind = 'worktree'\npane_id = 'w2:p1'\n",
        )
        .unwrap();
        let t = crate::thread::load(&project, "t-0001").expect("a pre-lanes record still loads");
        assert_eq!(t.lane, "");
        let registry = Registry::for_project(&project);
        assert_eq!(registry.lane_of(&t.lane).unwrap().id, FALLBACK_ID, "empty reads as the default lane");
        // And it re-saves with the new key, which an old binary ignores.
        crate::thread::update(&project, "t-0001", |t| t.title = "Task".into()).unwrap();
        let text = std::fs::read_to_string(crate::thread::record_path(&project, "t-0001")).unwrap();
        assert!(text.contains("lane = \"\""), "the new key is written: {text}");
        assert_eq!(crate::thread::load(&project, "t-0001").unwrap().lane, "");
        // An inbox item of the same shape.
        let item: crate::inbox::Item = toml::from_str("id = \"x\"\nkind = \"thread-state\"\nsubject = \"t-0001\"\ncreated = \"2026-10-25T00:00:00Z\"\nsummary = \"s\"\nevent = \"new report\"\n")
            .expect("a pre-lanes item still parses");
        assert_eq!(item.lane, "");
        assert_eq!(registry.lane_of(&item.lane).unwrap().id, FALLBACK_ID);
        let written = toml::to_string(&item).unwrap();
        assert!(written.contains("lane = \"\""), "{written}");
        // A record naming a lane keeps the id, not a name or a label.
        let named: crate::inbox::Item = toml::from_str(&format!("{}lane = \"c-2\"\n", written.replace("lane = \"\"\n", "")))
            .unwrap();
        assert_eq!(named.lane, "c-2");
        assert_eq!(registry.lane_of(&named.lane), None, "a lane the project does not have names nothing");
    }

    /// `lanes.json` is read by `lane list`, `lane close` and the resolver, and
    /// none of them looks at `created`: `lane close` works on the record's
    /// position, and the election of §6.4 keys on `last_active`.
    #[test]
    fn a_lane_record_writes_only_the_fields_something_reads() {
        let (_world, project) = temp_project("demo");
        assert!(Registry::ensure_written(&project).unwrap());
        let text = std::fs::read_to_string(project.state_dir().join("lanes.json")).unwrap();
        assert!(!text.contains("created"), "`created` had no reader and is gone: {text}");
        assert!(text.contains("last_active"), "{text}");
        // A file an older `hp` wrote still reads: the key is ignored.
        std::fs::write(
            project.state_dir().join("lanes.json"),
            r#"{"lanes":[{"id":"c-1","name":"default","created":"2026-10-26T10:08:21Z"}],"default":"c-1","next":2}"#,
        )
        .unwrap();
        let registry = Registry::load(&project).unwrap();
        assert_eq!(registry.lanes[0].id, "c-1");
    }

    #[test]
    fn the_lane_token_is_reported_never_cleared_and_cleared_on_release() {
        assert_eq!(TOKEN, "hp_lane");
        // One report is one label write, and it writes the claim: a token on a
        // clear list would be erased as fast as it is written (§5.1).
        let (_world, project) = temp_project("demo");
        Registry::ensure_written(&project).unwrap();
        let runner = crate::runner::fake::FakeRunner::new();
        runner.on("label", crate::runner::fake::ok("{}"));
        let herdr = crate::core::Core::new("hc", "", &runner);
        crate::coordinator::report_tokens(&herdr, &project, "w1:p1");
        let calls: Vec<String> = runner.calls.borrow().iter().map(|c| c.display()).collect();
        assert_eq!(calls.len(), 1, "one label write per report: {calls:?}");
        assert!(calls[0].contains(&format!("{TOKEN}=c-1")), "{calls:?}");
        assert!(!calls[0].contains(" thread=") && !calls[0].contains(" rank="), "Herdr 1's tokens are neither written nor cleared: {calls:?}");
        runner.calls.borrow_mut().clear();
        crate::labels::clear_pane(&herdr, "w1:p1");
        let cleared: Vec<String> = runner.calls.borrow().iter().map(|c| c.display()).collect();
        assert!(cleared.iter().any(|t| t.contains(&format!("{TOKEN}="))), "{cleared:?}");
        assert_eq!(lane("c-1", "default").token_value(), Some("c-1"));
        assert_eq!(Lane::default().token_value(), None);
    }

    #[test]
    fn classify_keeps_the_old_single_record_for_a_project_without_a_registry() {
        let (_world, project) = temp_project("demo");
        let mut record = crate::project::Coordinator { cwd: project.canonical_dir().to_string_lossy().into_owned(), ..Default::default() };
        let home = record.cwd.clone();
        assert_eq!(
            classify(&project, &record, &agent("w1:p1", &home)),
            LaneResolution::Known {
                lane: FALLBACK_ID.into(),
                rule: Rule::Dir
            }
        );
        assert!(classify(&project, &record, &agent("w1:p1", "/elsewhere")).is_none());
        // The recorded pane counts from anywhere while its session matches,
        // exactly like `is_coordinator`.
        record.pane_id = "w2:p1".into();
        record.agent_session = "sess-2".into();
        assert_eq!(classify(&project, &record, &with_session("w2:p1", "/elsewhere", "sess-2")).lane_id(), Some(FALLBACK_ID));
    }

    #[test]
    fn classify_uses_the_resolver_once_a_registry_exists() {
        let (_world, project) = temp_project("demo");
        reg(vec![lane("c-1", "default"), lane("c-2", "books")], "c-1", 3).save(&project).unwrap();
        let home = project.canonical_dir().to_string_lossy().into_owned();
        // Two open lanes and a pane in the folder: a refusal, not a guess.
        assert!(classify(&project, &crate::project::Coordinator::default(), &agent("w1:p1", &home)).is_ambiguous());
        // A token picks its lane.
        assert_eq!(
            classify(&project, &crate::project::Coordinator::default(), &claiming("w1:p1", "/elsewhere", "c-2")).lane_id(),
            Some("c-2")
        );
    }

    #[test]
    fn routes_are_the_open_lanes_and_the_one_default_lane_without_a_registry() {
        let (_world, project) = temp_project("demo");
        assert_eq!(routes(&project), [FALLBACK_ID]);
        reg(vec![lane("c-1", "default"), closed_lane("c-2")], "c-1", 3).save(&project).unwrap();
        assert_eq!(routes(&project), ["c-1"], "a closed lane takes no nudge");
    }

    #[test]
    fn an_orphan_lane_has_live_threads_and_no_live_pane_but_a_degraded_one_is_not_an_orphan() {
        let (_world, project) = temp_project("demo");
        reg(vec![lane_at("c-1", "default", "w1:p1", "sess-1"), lane_at("c-2", "books", "w2:p1", "sess-2")], "c-1", 3)
            .save(&project)
            .unwrap();
        for lane in ["c-1", "c-2"] {
            crate::thread::allocate(&project, |t| {
                t.title = lane.into();
                t.status = crate::thread::Status::Open;
                t.lane = lane.into();
            })
            .unwrap();
        }
        // Both coordinators are alive: no orphan at all.
        let alive = vec![with_session("w1:p1", "/elsewhere", "sess-1"), with_session("w2:p1", "/elsewhere", "sess-2")];
        assert!(orphan_lanes(&project, &alive).is_empty());
        // c-2's pane is gone, c-1's is there: only c-2 is an orphan, with its
        // open thread count.
        let found = orphan_lanes(&project, &[with_session("w1:p1", "/elsewhere", "sess-1")]);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].0.id.as_str(), found[0].1), ("c-2", 1));
        // c-2's pane is alive but no rule matches it (§5.4's degraded case):
        // not an orphan, because `open` would start a second coordinator
        // beside it.
        let degraded = with_session("w2:p1", "/elsewhere", "other-session");
        assert!(orphan_lanes(&project, &[with_session("w1:p1", "/elsewhere", "sess-1"), degraded]).is_empty());
        // A lane with no live thread is not an orphan either, however gone its
        // coordinator is.
        let threads: Vec<String> = crate::thread::list(&project).into_iter().map(|t| t.id).collect();
        for id in &threads {
            crate::thread::update(&project, id, |t| t.status = crate::thread::Status::Resolved).unwrap();
        }
        assert!(orphan_lanes(&project, &[]).is_empty());
        // Without a registry there is no lane to orphan.
        let (_world2, plain) = temp_project("plain");
        crate::thread::allocate(&plain, |t| t.status = crate::thread::Status::Open).unwrap();
        assert!(orphan_lanes(&plain, &[]).is_empty());
    }

    #[test]
    fn identity_line_shows_coordinator_error_msg_without_changing_normal_states() {
        let registry = reg(vec![lane_at("c-1", "default", "w1:p1", "sess-1")], "c-1", 2);
        let mut agent = claiming("w1:p1", HOME, "c-1");
        agent.agent_status = "error".into();
        agent.agent_status_msg = "FAILED_PRECONDITION (code 400)".into();
        let line = identity_line(&view(&registry, vec![agent], "w1:p1", true));
        assert_eq!(
            line,
            "Coordinators: w1:p1 (token, lane c-1, this pane, error: FAILED_PRECONDITION (code 400)) · default lane c-1\n"
        );
    }

    #[test]
    fn coordinator_for_does_not_leak_default_lane_harness_into_mixed_lane() {
        let (_world, project) = temp_project("demo");
        project
            .update_coordinator(|c| {
                c.agent = "pi".into();
                c.profile = "pi-glm-high".into();
                c.agent_name = "hpc-demo".into();
            })
            .unwrap();
        Registry::ensure_written(&project).unwrap();
        let mut registry = Registry::load(&project).unwrap();
        let mut lane_with_kind = lane_at("c-2", "agy-lane", "w2:p2", "sess-2");
        lane_with_kind.profile = "agy-gemini-neon-medium".into();
        lane_with_kind.agent_session_kind = "antigravity".into();
        let mut lane_custom_profile = lane_at("c-3", "other", "w3:p3", "");
        lane_custom_profile.profile = "agy-gemini-neon-medium".into();
        registry.lanes.push(lane_with_kind.clone());
        registry.lanes.push(lane_custom_profile.clone());

        assert_eq!(registry.coordinator_for(&project, &lane_with_kind).agent, "agy");
        assert_eq!(registry.coordinator_for(&project, &lane_custom_profile).agent, "");
    }

    #[test]
    fn lane_rename_rewrites_tasks_headings_and_keeps_tasks_bound_to_lane() {
        let (home, project) = temp_project("demo");
        Registry::ensure_written(&project).unwrap();
        let mut registry = Registry::load(&project).unwrap();
        registry.create("fix", "抢修");
        registry.save(&project).unwrap();

        std::fs::write(
            project.dir().join("TASKS.md"),
            "# Tasks\n\n## Backlog\n- [ ] Shared\n\n## 抢修/Backlog\n- [ ] Hotfix\n",
        )
        .unwrap();

        let env = crate::paths::Env::for_test(home.path(), &[]);
        let runner = crate::runner::fake::FakeRunner::new();
        let ctx = Ctx {
            env: &env,
            root: home.path().join("root"),
            config_dir: home.path().join("cfg"),
            runner: &runner,
            detached_ticker: false,
        };
        lane_rename(&ctx, &project, "fix", "应急", None).unwrap();

        let tasks_md = std::fs::read_to_string(project.dir().join("TASKS.md")).unwrap();
        assert!(tasks_md.contains("## 应急/Backlog\n"), "{tasks_md}");
        assert!(!tasks_md.contains("## 抢修/Backlog"), "{tasks_md}");
        let updated_reg = Registry::load(&project).unwrap();
        let parsed = crate::tasks::parse_with(&tasks_md, Some(&updated_reg));
        let hotfix = parsed.iter().find(|t| t.title == "Hotfix").unwrap();
        assert_eq!(hotfix.lane.as_deref(), Some("c-2"));
    }

    #[test]
    fn refresh_instances_verified_skips_lane_rebound_after_baseline_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let project = crate::project::create(dir.path(), "demo", vec![]).unwrap();
        Registry::ensure_written(&project).unwrap();
        Registry::update(&project, |reg| {
            reg.lanes[0].pane_id = "p-old".into();
            reg.lanes[0].profile = "agy".into();
            reg.lanes[0].agent_session = "old-sess".into();
            reg.lanes[0].agent_session_kind = "agy".into();
        })
        .unwrap();
        let baseline = Registry::load(&project).unwrap();

        // Simulate concurrent `open` / `lane assign` rebinding c-1 to `p-new`.
        Registry::update(&project, |reg| {
            reg.lanes[0].pane_id = "p-new".into();
            reg.lanes[0].agent_session = "new-sess".into();
        })
        .unwrap();

        let stale_live = crate::coordinator::LivePane {
            pane_id: "p-old".into(),
            lane: "c-1".into(),
            agent: "agy".into(),
            agent_session: "old-sess".into(),
            state_change_seq: 9,
            ..Default::default()
        };
        let wrote = refresh_instances_verified(&project, &[stale_live], Some(&baseline), "2026-12-03T12:00:00Z").unwrap();
        assert!(!wrote, "stale tick snapshot must be discarded when lane was rebound");
        let after = Registry::load(&project).unwrap();
        assert_eq!(after.lanes[0].pane_id, "p-new");
        assert_eq!(after.lanes[0].agent_session, "new-sess");
    }

    #[test]
    fn lane_adopt_adopts_unlabeled_osc_reported_agy_and_syncs_session() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let project = crate::project::create(&root, "demo", vec![]).unwrap();
        let proj_home = project_home(&project);
        let fake = crate::fake_hc::FakeCore::new();
        let conv = "cdc0a506-f69e-4fa1-85e6-714da113562b";

        // Manually started `agy`: no `hp_agent`, no `hp_kind`, only OSC `app=antigravity`.
        let term = fake.terminal("t-manual-agy", &proj_home, &[]);
        fake.set_status(&term.name, "done");
        fake.set_status_app(&term.name, "antigravity");

        // `agent_list()` must still exclude unlabeled standalone terminals.
        let herdr = crate::core::Core::new("hc", "", &fake);
        assert!(herdr.agent_list().unwrap().is_empty(), "agent_list must keep ignoring unlabeled terminals");

        let env = crate::paths::Env::for_test(
            home.path(),
            &[("HC_TERMINAL_ID", term.address.as_str()), ("ANTIGRAVITY_CONVERSATION_ID", conv)],
        );
        let ctx = Ctx {
            env: &env,
            root,
            config_dir: home.path().join("cfg"),
            runner: &fake,
            detached_ticker: false,
        };
        lane_adopt(&ctx, None, "c-1").unwrap();

        let reg = Registry::load(&project).unwrap();
        assert_eq!(reg.lanes[0].pane_id, term.name);
        assert_eq!(reg.lanes[0].agent_session, conv);
        assert_eq!(reg.lanes[0].agent_session_kind, "agy");

        let coord = project.coordinator().unwrap();
        assert_eq!(coord.pane_id, term.name);
        assert_eq!(coord.agent, "agy");
        assert_eq!(coord.agent_session, conv);
        assert_eq!(coord.agent_session_kind, "agy");

        let labels = fake.terminals.borrow().iter().find(|t| t.name == term.name).unwrap().labels.clone();
        assert_eq!(labels.get(crate::core::L_KIND).map(String::as_str), Some("agy"));
        assert_eq!(labels.get(crate::core::L_SESSION).map(String::as_str), Some(conv));
        assert_eq!(labels.get(TOKEN).map(String::as_str), Some("c-1"));
        assert!(!labels.get(crate::core::L_AGENT).map(String::as_str).unwrap_or("").is_empty());
    }
}
