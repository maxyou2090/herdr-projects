//! Project launch intent and terminal lifecycle.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::{self, Core, Term};
use crate::paths::{self, Ctx, SessionFlags};
use crate::project::{self, Coordinator, Project};
use crate::thread;
use crate::threads::{self, SessionView};
use crate::coordinator;

#[derive(Default, Deserialize, Serialize)]
struct LaunchIntent {
    paused: bool,
    session: String,
}

fn launch_intent(project: &Project) -> Result<LaunchIntent> {
    let path = project.state_dir().join("launch-intent.json");
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("could not read {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LaunchIntent::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

pub(crate) fn launch_paused(project: &Project) -> Result<bool> {
    Ok(launch_intent(project)?.paused)
}

pub(crate) fn profile_switch_pending(project: &Project) -> bool {
    !matches!(project.state_dir().join("profile-switch.pending").symlink_metadata(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

pub(crate) fn clear_profile_switch_pending(project: &Project) -> Result<()> {
    let path = project.state_dir().join("profile-switch.pending");
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("could not remove {}", path.display())),
    }
}

pub(crate) fn require_no_profile_switch(project: &Project) -> Result<()> {
    if profile_switch_pending(project) {
        bail!("a profile switch is pending for `{}`; review its journal and release or retry the switch", project.slug);
    }
    Ok(())
}

pub(crate) fn require_launch_enabled(project: &Project) -> Result<()> {
    require_no_profile_switch(project)?;
    if launch_paused(project)? {
        bail!("`{}` was closed; run `hp open {}` first", project.slug, project.slug);
    }
    Ok(())
}

pub(crate) fn resume_launches(project: &Project, _lock: &std::fs::File) -> Result<()> {
    if launch_paused(project)? {
        project::write_json(&project.state_dir().join("launch-intent.json"), &LaunchIntent::default())?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct CloseResult {
    pub ok: bool,
    pub paused: bool,
    pub verified: bool,
    pub slug: String,
    pub session: String,
    pub closed: Vec<String>,
    pub remaining: Vec<String>,
    pub failures: Vec<CloseFailure>,
    pub session_warnings: Vec<String>,
}

#[derive(Serialize)]
pub struct CloseFailure {
    pub address: Option<String>,
    pub message: String,
}

impl CloseResult {
    fn failure(&mut self, address: Option<&str>, error: impl std::fmt::Display) {
        self.failures.push(CloseFailure { address: address.map(str::to_string), message: error.to_string() });
    }
}

struct Ownership<'a> {
    project: &'a Project,
    threads: Vec<thread::Thread>,
    coordinators: Vec<(String, Coordinator)>,
    home: String,
}

impl<'a> Ownership<'a> {
    fn new(project: &'a Project) -> Self {
        let registry = crate::lanes::Registry::for_project(project);
        let coordinators = if crate::lanes::exists(project) {
            registry.lanes.iter().map(|lane| (lane.id.clone(), registry.coordinator_for(project, lane))).collect()
        } else {
            project.coordinator().map(|record| (String::new(), record)).into_iter().collect()
        };
        Self { project, threads: thread::list(project), coordinators, home: project.canonical_dir().to_string_lossy().into_owned() }
    }

    fn pane(term: &Term) -> core::Pane {
        let mut pane = Core::term_to_pane(term);
        (pane.workspace_id, pane.tab_id) = core::space_and_tab(term);
        pane
    }

    fn thread(&self, pane: &core::Pane, agent: &core::Agent) -> Option<&thread::Thread> {
        self.threads.iter().find(|record| {
            if record.pane_id != pane.pane_id || record.pane_id.is_empty() {
                return false;
            }
            let named = !agent.name.is_empty() && !record.agent_name.is_empty() && agent.name == record.agent_name;
            let same_tab = !record.tab_id.is_empty() && pane.tab_id == record.tab_id && pane.workspace_id == record.workspace_id;
            (named && (thread::agent_matches(record, agent) || same_tab))
                || (agent.name.is_empty() && same_tab && thread::pane_matches(record, pane))
        })
    }

    fn coordinator(&self, pane: &core::Pane, agent: &core::Agent) -> Option<&(String, Coordinator)> {
        self.coordinators.iter().find(|(_, record)| {
            if record.pane_id.is_empty() || record.pane_id != pane.pane_id {
                return false;
            }
            (!record.agent_name.is_empty() && record.agent_name == agent.name)
                || (!record.agent_session.is_empty() && record.agent_session == agent.session_id())
                || (agent.name.is_empty() && !record.tab_id.is_empty() && coordinator::pane_matches(record, pane))
        })
    }

    fn owns(&self, term: &Term) -> bool {
        use crate::labels::PROJECT_TOKEN;
        if term.label(core::L_ROLE) == "shell" || term.label(core::L_WS_LABEL) == crate::shell::SHELLS_SPACE_NAME {
            return false;
        }
        let owner = term.label(PROJECT_TOKEN);
        if !owner.is_empty() {
            return owner == self.project.slug;
        }
        if core::is_remote_address(&term.address) {
            return false;
        }
        let pane = Self::pane(term);
        let agent = Core::term_to_agent(term);
        self.thread(&pane, &agent).is_some()
            || self.coordinator(&pane, &agent).is_some()
            || (crate::names::is_coordinator_name(&self.project.slug, &agent.name) && agent.works_in(&self.home))
    }

    fn save_session(&self, term: &Term) -> Result<bool> {
        let pane = Self::pane(term);
        let agent = Core::term_to_agent(term);
        let id = agent.session_id();
        let kind = &agent.agent;
        if let Some(record) = self.thread(&pane, &agent) {
            if id.is_empty() || kind != &record.agent {
                return Ok(record.native_session.as_ref().is_some_and(|session| session.matches(kind, &record.profile)));
            }
            let _lock = self.project.lock()?;
            let current = thread::load(self.project, &record.id)?;
            if current.pane_id != pane.pane_id || current.agent != *kind || current.profile != record.profile {
                bail!("the thread's launch record changed before close");
            }
            thread::update_locked(self.project, &record.id, |thread| {
                thread.native_session = Some(thread::NativeSession { id: id.to_string(), kind: kind.clone(), profile: thread.profile.clone() });
            })?;
            return Ok(true);
        }
        let Some((lane, record)) = self.coordinator(&pane, &agent) else {
            return Ok(false);
        };
        if id.is_empty() || kind.is_empty() {
            return Ok(!record.agent_session.is_empty());
        }
        let _lock = self.project.lock()?;
        if lane.is_empty() || crate::lanes::writes_default_record(self.project, lane) {
            self.project.update_coordinator_locked(|current| {
                if current.pane_id == pane.pane_id {
                    current.agent_session = id.to_string();
                    current.agent_session_kind = kind.clone();
                }
            })?;
        }
        if !lane.is_empty() {
            let registry = crate::lanes::Registry::for_project(self.project);
            if let Some(current) = registry.get(lane).filter(|current| current.pane_id == pane.pane_id) {
                crate::lanes::sync_instance_locked(self.project, lane, &pane.pane_id, id, kind, &current.profile, &current.agent_name, &current.last_active)?;
            }
        }
        Ok(true)
    }
}

/// Ends only this project's terminals. The intent is written before any core
/// mutation and stays paused if the inventory or any individual close fails.
pub fn close(ctx: &Ctx, slug: &str, flags: &SessionFlags) -> CloseResult {
    let mut result = CloseResult {
        ok: false, paused: false, verified: false, slug: slug.to_string(), session: String::new(),
        closed: Vec::new(), remaining: Vec::new(), failures: Vec::new(), session_warnings: Vec::new(),
    };
    if let Err(error) = close_inner(ctx, slug, flags, &mut result) {
        result.failure(None, format!("{error:#}"));
    }
    result.ok = result.paused && result.verified && result.remaining.is_empty() && result.failures.is_empty();
    result
}

fn close_inner(ctx: &Ctx, slug: &str, flags: &SessionFlags, result: &mut CloseResult) -> Result<()> {
    let project = Project::load(&ctx.root, slug)?;
    let _transition = project.terminal_transition()?;
    let intent = launch_intent(&project)?;
    result.paused = intent.paused;
    let bound = crate::lanes::read_coordinator(&project)
        .map(|record| core::session_key(&record.socket))
        .or_else(|| intent.paused.then_some(intent.session));
    let session = paths::resolve_session(flags, ctx.env)?;
    if let (Some(requested), Some(bound)) = (&flags.session, &bound)
        && !core::same_session(requested, bound)
    {
        bail!("`{slug}` belongs to session `{bound}`, not `{requested}`");
    }
    result.session = bound.unwrap_or(session.socket);
    project::write_json(&project.state_dir().join("launch-intent.json"), &LaunchIntent { paused: true, session: result.session.clone() })?;
    result.paused = true;

    let core = Core::new(ctx.env.hc_bin(), &result.session, ctx.runner);
    let ownership = Ownership::new(&project);
    let mut inventory = core.close_inventory().context("could not list project terminals")?;
    let initial: BTreeMap<_, _> = inventory.iter().filter(|term| ownership.owns(term))
        .map(|term| (term.address.clone(), term.created_ms)).collect();
    let mut pending: BTreeSet<_> = initial.keys().cloned().collect();
    if core::same_session(&result.session, ctx.env.this_session())
        && let Some(caller) = ctx.env.this_terminal().filter(|caller| pending.remove(*caller))
    {
        result.failure(Some(caller), "run Close from outside this project's terminal so the command can finish");
    }

    loop {
        result.remaining = inventory.iter().filter(|term| ownership.owns(term)).map(|term| term.address.clone()).collect();
        result.remaining.sort();
        let live: BTreeSet<_> = inventory.iter().map(|term| &term.address).collect();
        result.closed = initial.keys().filter(|address| !live.contains(address)).cloned().collect();
        if pending.is_empty() {
            break;
        }
        // Close children first. A failed or protected child keeps its parent
        // out of the kill list, as core cascades the parent's exit.
        let eligible = inventory.iter().find(|term| {
            pending.contains(&term.address) && !dependent(&inventory, &term.address)
        });
        let Some(term) = eligible else {
            for address in &pending {
                if inventory.iter().any(|term| &term.address == address) {
                    result.failure(Some(address), "a live child terminal depends on this terminal");
                }
            }
            break;
        };
        let address = term.address.clone();
        pending.remove(&address);
        if let Err(error) = close_terminal(&core, &ownership, &address, initial[&address], result) {
            result.failure(Some(&address), format!("{error:#}"));
        }
        inventory = core.close_inventory().context("could not refresh project terminals")?;
    }
    result.verified = true;
    if result.remaining.is_empty() && result.failures.is_empty() {
        // Clear any stale switch freeze once close succeeds with no panes remaining
        // under the exclusive terminal transition lock, preventing a close+switch deadlock.
        clear_profile_switch_pending(&project)?;
    }
    Ok(())
}

fn dependent(inventory: &[Term], parent: &str) -> bool {
    inventory.iter().any(|term| term.parent.as_deref() == Some(parent) && term.die_with_parent != Some(false))
}

fn close_terminal(core: &Core, ownership: &Ownership<'_>, address: &str, created_ms: Option<u64>, result: &mut CloseResult) -> Result<()> {
    if core::is_remote_address(address) {
        bail!("close this terminal on its owning core");
    }
    let current = match core.fresh_terminal(address) {
        Ok(current) if current.live() => current,
        Ok(_) => return Ok(()),
        Err(error) if error.code == "pane_not_found" => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if current.address != address || current.created_ms.is_none() || current.created_ms != created_ms || !ownership.owns(&current) {
        bail!("terminal identity or ownership changed before close");
    }
    if !ownership.save_session(&current)? && !current.label(core::L_KIND).is_empty() {
        result.session_warnings.push(address.to_string());
    }
    core.kill_terminal(address)?;
    Ok(())
}

/// (what, pane id) of every recorded pane that is alive in the project's session.
pub(crate) fn alive_panes(project: &Project, view: &SessionView) -> Vec<(String, String, String)> {
    let mut alive = Vec::new();
    if let Some(record) = project.coordinator() {
        if crate::lanes::split_in_use(project) {
            // Every lane can have its own coordinator pane, so no lane may be
            // missed here (§9): `classify_all` names the lane of every live
            // pane, and an `Ambiguous` pane is still somebody (it is counted
            // for liveness, never given a lane — §5.2).
            let answers = crate::lanes::classify_all(project, &record, &view.agents);
            for (agent, answer) in view.agents.iter().zip(answers) {
                if answer.counts_as_coordinator() && !alive.iter().any(|(_, pane, _): &(String, String, String)| pane == &agent.pane_id) {
                    alive.push(("coordinator".to_string(), agent.pane_id.clone(), agent.agent_status.clone()));
                }
            }
            // A lane whose pane is listed but matched no rule still counts as
            // recorded, exactly the old record fallback — per lane.
            let registry = crate::lanes::Registry::for_project(project);
            for lane in &registry.lanes {
                if lane.pane_id.is_empty() || alive.iter().any(|(_, pane, _)| pane == &lane.pane_id) {
                    continue;
                }
                let lane_record = registry.coordinator_for(project, lane);
                if view.panes.iter().any(|p| coordinator::pane_matches(&lane_record, p)) {
                    alive.push(("coordinator".to_string(), lane.pane_id.clone(), String::new()));
                }
            }
        } else {
            let mut any = false;
            for agent in view.agents.iter().filter(|a| coordinator::is_coordinator(&record, a)) {
                any = true;
                alive.push(("coordinator".to_string(), agent.pane_id.clone(), agent.agent_status.clone()));
            }
            if !any && view.panes.iter().any(|p| coordinator::pane_matches(&record, p)) {
                alive.push(("coordinator".to_string(), record.pane_id.clone(), String::new()));
            }
        }
    }
    let now = jiff::Timestamp::now();
    for t in thread::list(project) {
        if t.status == thread::Status::Resolved {
            continue;
        }
        let live = thread::live_state(&t, &view.agents, &view.panes, now);
        if live.pane_exists {
            alive.push((t.id.clone(), t.pane_id.clone(), live.agent_state.unwrap_or_default()));
        }
    }
    alive
}

/// Moves the project folder to `<root>/.trash/<slug>-<timestamp>/`. Touches no
/// worktree, branch or pull request.
pub fn delete(ctx: &Ctx, slug: &str, force: bool) -> Result<()> {
    let project = Project::load(&ctx.root, slug)?;
    let _transition = project.terminal_transition()?;
    if !force
        && let Some(view) = threads::session_view(ctx, &project)
    {
        let alive = alive_panes(&project, &view);
        if !alive.is_empty() {
            let list: Vec<String> = alive.iter().map(|(what, pane, _)| format!("{what} (pane {pane})")).collect();
            bail!("`{slug}` still has live panes: {}. Close them, or pass --force.", list.join(", "));
        }
    }
    let threads = thread::list(&project);
    let canonical = project.canonical_dir();

    let trash = ctx.root.join(".trash");
    std::fs::create_dir_all(&trash)?;
    let stamp = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();
    let target = trash.join(format!("{slug}-{stamp}"));
    {
        // Held while the folder moves, so no writer lands in between; writers
        // re-check PROJECT.md after taking the lock and drop their write.
        let _lock = project.lock()?;
        std::fs::rename(project.dir(), &target).with_context(|| format!("could not move {} to the trash", project.dir().display()))?;
    }
    println!("moved `{slug}` to {}", target.display());

    let left: Vec<&thread::Thread> = threads.iter().filter(|t| !t.worktree_path.is_empty() || !t.branch.is_empty()).collect();
    if !left.is_empty() {
        println!("Left alone (remove them yourself if you no longer want them):");
        for t in left {
            println!("  {}: worktree {}, branch {} in {}", t.id, if t.worktree_path.is_empty() { "-" } else { &t.worktree_path }, if t.branch.is_empty() { "-" } else { &t.branch }, t.repo);
        }
    }
    // Only point at leftovers that actually exist: the per-project safety
    // table lives in the user config and would silently apply to a new project
    // at the same path.
    if crate::safety::project_table_exists(&ctx.config_dir, &canonical) {
        println!(
            "The `[safety.\"{}\"]` table for this path remains in {} and would apply to a new project at the same path.",
            canonical.display(),
            ctx.config_dir.display()
        );
    }
    Ok(())
}
