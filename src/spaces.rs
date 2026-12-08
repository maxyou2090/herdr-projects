//! Empty Spaces left behind. A project's two Spaces are its own (holding the
//! `coordinator` tab) and its threads' (`<display name> Threads`, holding one
//! tab per thread): every kind of thread lands in the second one, so nothing
//! makes a Space per thread or per worktree any more (`docs/thread-space.md`).
//! What can still be found empty is an orphan home Space — the twin a thread
//! made by reopening the project next to its old one — and the thread Space
//! itself once its last thread and shell are gone. Both are closed here, once
//! nothing runs in them and nobody looks at them.

use std::collections::{HashMap, HashSet};

use crate::core::{Core, L_APP_SPACE, L_APP_TAB, L_TAB, L_TAB_LABEL, L_WS, L_WS_LABEL, Pane, Workspace};
use crate::paths::Ctx;
use crate::project::{self, Project};
use crate::runner::Runner;
use crate::steps::{HeadlessAttachAttempt, ThreadCache};
use crate::thread::{self, Status, Thread};

/// An empty Space that nothing uses any more.
#[derive(Debug, Clone, PartialEq)]
pub struct Space {
    pub id: String,
    pub label: String,
}

/// Spaces safe to close: orphan home Spaces (plain Spaces still carrying the
/// project's home label that no open thread and no coordinator uses) and the
/// project's thread Space once nothing is left in it. None of them may hold an
/// agent, and every pane must be an idle shell.
///
/// A Space is "in use" when a live thread's **pane** is in it, and a pane says
/// that two ways: a record names it (`pane_id`, `tab_id`), or the pane names
/// itself (`hp_tab_label` is that thread's tab). Both are needed — the record is
/// written after `tab_create`, and until it is, the pane is all there is
/// (`docs/thread-space.md` §5). A coordinator's tab says its own name the same
/// way (`hp_tab_label` is `c-1`, `c-3 · fixbug`, or legacy `coordinator`),
/// which is what keeps the Space it was made
/// in from being judged empty before `open` has written its record.
///
/// Takes no lock: [`close_empty`] takes it around this call and the close, and
/// `hp sweep` reads without one.
pub fn empty(ctx: &Ctx, project: &Project, herdr: &Core) -> Vec<Space> {
    let mut threads = ThreadCache::new();
    empty_with(ctx, project, herdr, &mut threads)
}

/// [`empty`] reusing a per-round [`ThreadCache`] so a ticker round does not
/// re-scan and re-parse every project's thread records for every project whose
/// `twins` check is true.
pub fn empty_with(ctx: &Ctx, project: &Project, herdr: &Core, threads: &mut ThreadCache) -> Vec<Space> {
    // A twin, or a thread Space, can only exist where a thread was placed
    // outside the home: without one, the cheap early return spares every
    // project's tick three lists it cannot need.
    let home_id = project.coordinator().map(|c| c.workspace_id).unwrap_or_default();
    let twins = threads.get(project).iter().any(|t| !t.workspace_id.is_empty() && t.workspace_id != home_id);
    if !twins {
        return Vec::new();
    }
    let (Ok(workspaces), Ok(panes), Ok(agents)) = (herdr.workspace_list(), herdr.pane_list(), herdr.agent_list()) else {
        return Vec::new();
    };
    // Re-read only the *current* project's thread records from disk **after**
    // the three listings so a placement that finished while they ran — or since
    // an earlier tick stage — is seen rather than missed, while reusing the
    // caller's `ThreadCache` for all other projects to avoid O(P²) TOML rescans.
    threads.invalidate(&project.slug);
    let mut in_use = Vec::new();
    // The panes of open threads, across every project: the project's thread
    // Space is shared by all of them, so a Space is "in use" when one of **their
    // panes** is in it, not when a record merely names it (`docs/thread-space.md`).
    let mut open_panes: Vec<String> = Vec::new();
    let mut open_tabs: Vec<String> = Vec::new();
    let mut open_tab_labels: Vec<String> = Vec::new();
    let mut coordinators = Vec::new();
    for slug in project::list_slugs(&ctx.root) {
        let Ok(other) = Project::load(&ctx.root, &slug) else {
            continue;
        };
        for t in threads.get(&other).iter().filter(|t| t.status != Status::Resolved) {
            if !t.workspace_id.is_empty() {
                in_use.push(t.workspace_id.clone());
            }
            if !t.pane_id.is_empty() {
                open_panes.push(t.pane_id.clone());
            }
            if !t.tab_id.is_empty() {
                open_tabs.push(t.tab_id.clone());
            }
            open_tab_labels.push(crate::labels::thread_tab_label(&t.id));
        }
        // Every open lane's Space, not just the default lane's (§9): a lane
        // whose coordinator still lives in a home Space keeps it from the
        // orphan sweep. A closed lane protects nothing (§6.4).
        coordinators.extend(crate::lanes::open_spaces(&other));
    }
    // A pane a live thread runs in, however that is known. The second half is
    // what covers the window between `tab_create` and the record write: such a
    // pane used to look exactly like a shell somebody left behind, which is how
    // a Space was closed under a thread that had just been placed (2026-11-20).
    let live_thread_pane = |p: &Pane| {
        open_panes.contains(&p.pane_id)
            || (!p.tab_id.is_empty() && open_tabs.contains(&p.tab_id))
            || p.tokens.get(L_TAB_LABEL).is_some_and(|label| open_tab_labels.contains(label))
    };
    let mut found = Vec::new();
    // Orphan home Spaces: plain Spaces still carrying the project's home
    // label that no open thread and no coordinator uses — the twins left
    // behind when a thread reopened the project's workspace next to its old
    // one. A Space that is one worktree is not one of these: it is a thread's
    // own Space from before t-0062, closed with its last tab at resolve.
    if let Ok((settings, _)) = project.read_project_md() {
        let home = project::home_label(&settings.name, &project.slug);
        // The registry is read here, under the caller's lock, and only when a
        // home Space of this project is a candidate at all.
        let lanes = crate::lanes::Registry::load(project);
        for w in workspaces.iter().filter(|w| {
            w.worktree.is_none()
                && w.label == home
                && w.label != crate::shell::SHELLS_SPACE_NAME
                && !in_use.contains(&w.workspace_id)
                && !coordinators.contains(&w.workspace_id)
        }) {
            let own: Vec<_> = panes.iter().filter(|p| p.workspace_id == w.workspace_id).collect();
            if own.is_empty()
                || own.len() != w.pane_count
                || own.iter().any(|p| is_shell_pane(p))
                || own.iter().any(|p| live_thread_pane(p))
                || own.iter().any(|p| coordinator_pane(project, lanes.as_ref(), p))
                || agents.iter().any(|a| a.workspace_id == w.workspace_id)
                || !own.iter().all(|p| herdr.pane_idle_shell(&p.pane_id))
            {
                continue;
            }
            found.push(Space { id: w.workspace_id.clone(), label: w.label.clone() });
        }
    }
    // The project's thread Space (`docs/thread-space.md`): shared by every
    // thread, so it is never "in use" for one of them and is closed only when
    // nothing is left in it. A Space that still holds a pane of an **open**
    // thread is that thread's: it stays, whatever the Space is called.
    if let Some(id) = crate::threads::threads_space(project, &workspaces, &panes, &agents, None)
        && let Some(space) = workspaces.iter().find(|w| w.workspace_id == id)
        && space.label != crate::shell::SHELLS_SPACE_NAME
    {
        let own_panes: Vec<_> = panes.iter().filter(|p| p.workspace_id == id).collect();
        if !coordinators.contains(&id)
            && own_panes.len() == space.pane_count
            && !own_panes.iter().any(|p| is_shell_pane(p))
            && !own_panes.iter().any(|p| live_thread_pane(p))
            && !agents.iter().any(|a| a.workspace_id == id)
            && own_panes.iter().all(|p| herdr.pane_idle_shell(&p.pane_id))
        {
            found.push(Space { id: id.clone(), label: space.label.clone() });
        }
    }
    found
}

/// Whether `pane` is a shell terminal opened via `hp shell` (`hp_role=shell`).
fn is_shell_pane(p: &Pane) -> bool {
    crate::shell::is_shell_pane(p)
}

/// Whether a pane's own labels say it is this project's `coordinator` tab, in a
/// lane that is still open. `open` names the Space and the tab seconds before it
/// writes `coordinator.json` and the lane instance (`keep_names`, then the
/// records), and until then a home Space holding only that pane looked exactly
/// like a leftover nobody uses: the tick closed it under the new coordinator
/// 2.8s after it was made (my-net, 2026-11-21). The pane's own `hp_tab_label` is
/// the same evidence the thread rule reads, for the same reason — it is written
/// first, the record last. A lane that has been closed protects nothing
/// (`docs/lanes.md` §6.4), and one the pane does not name yet is the window
/// itself.
fn coordinator_pane(project: &Project, lanes: Option<&crate::lanes::Registry>, pane: &Pane) -> bool {
    pane.tokens.get(L_TAB_LABEL).is_some_and(|label| crate::labels::is_coordinator_tab_label(label))
        && pane.tokens.get(crate::labels::PROJECT_TOKEN).is_none_or(|slug| slug == &project.slug)
        && pane
            .tokens
            .get(crate::lanes::TOKEN)
            .is_none_or(|lane| lanes.is_some_and(|registry| registry.lane_of(lane).is_some_and(|lane| lane.is_open())))
}

/// Closes a Space. Never `--group`: herdr refuses a Space with worktree
/// Spaces under it.
pub fn close(herdr: &Core, space: &Space) -> Result<(), crate::core::CoreError> {
    herdr.workspace_close(&space.id)
}

/// Forgets a Space on every thread of `project` that names it. The Space is
/// gone, so a record that says its tab is there is stale — every kind now
/// shares one Space, so the next placement makes a new one instead of writing
/// into an id nobody lists. The caller holds the project lock.
fn forget(project: &Project, id: &str) {
    for t in thread::list(project).into_iter().filter(|t| t.workspace_id == id && t.status != Status::Resolved) {
        let _ = thread::update_locked(project, &t.id, |t| t.workspace_id.clear());
    }
}

/// Outcome of [`close_empty_with`]: how many Spaces were closed and any errors.
#[derive(Debug, Default)]
pub struct CloseOutcome {
    pub closed: usize,
    pub errors: Vec<anyhow::Error>,
}

/// Closes `project`'s empty Spaces, one inbox item each. A Space kept because
/// something is busy is retried on a later tick, silently.
///
/// The listings, the judgement and the closes are one step, under the project
/// lock: a `thread start` holds the same lock from its Space lookup to the
/// record that names its pane, so a tick cannot judge a Space on a snapshot
/// older than a placement and then close it under the new tab (2026-11-20,
/// `docs/thread-space.md` §5). The lock is the cost of that: three `hc` listings
/// (about 0.6s here) are held while a placement waits.
pub fn close_empty(ctx: &Ctx, project: &Project, herdr: &Core) -> Vec<anyhow::Error> {
    let mut threads = ThreadCache::new();
    close_empty_with(ctx, project, herdr, &mut threads).errors
}

pub fn close_empty_with(ctx: &Ctx, project: &Project, herdr: &Core, threads: &mut ThreadCache) -> CloseOutcome {
    let mut errors = Vec::new();
    let mut closed: Vec<Space> = Vec::new();
    {
        let _lock = match project.lock() {
            Ok(lock) => lock,
            Err(error) => {
                errors.push(error);
                return CloseOutcome { closed: 0, errors };
            }
        };
        // Invalidate only the current project's cached threads under
        // `project.lock()` so a `thread start` that landed before we acquired
        // the lock is never missed, while reusing the caller's `ThreadCache`
        // for all other projects.
        threads.invalidate(&project.slug);
        for space in empty_with(ctx, project, herdr, threads) {
            match close(herdr, &space) {
                Ok(()) => {
                    forget(project, &space.id);
                    threads.invalidate(&project.slug);
                    closed.push(space);
                }
                Err(error) if error.code == "workspace_group_close_required" => {}
                Err(error) => errors.push(anyhow::anyhow!("could not close empty Space {}: {error}", space.id)),
            }
        }
    }
    let closed_count = closed.len();
    // The items go out after the lock is released: `inbox::write` takes it too.
    for space in closed {
        errors.extend(crate::inbox::write(project, "space", &space.id, "closed empty Space", &format!("closed empty Space {} ({})", space.label, space.id), "").err());
    }
    CloseOutcome { closed: closed_count, errors }
}

/// Closes the Space at `id` when it is still empty **now**, under the project
/// lock. `hp sweep` lists its orphans once and removes them after a
/// confirmation, so its listing can be minutes old by the time one is removed;
/// this is the same judgement the tick makes, made again at the close. Says
/// whether it closed it. No inbox item: `sweep` prints its own line.
pub fn close_one(ctx: &Ctx, project: &Project, herdr: &Core, id: &str) -> anyhow::Result<bool> {
    let _lock = project.lock()?;
    let Some(space) = empty(ctx, project, herdr).into_iter().find(|space| space.id == id) else {
        return Ok(false);
    };
    close(herdr, &space).map_err(|error| anyhow::anyhow!("{error}"))?;
    forget(project, &space.id);
    Ok(true)
}

/// Renames the project's thread Space to `<display name> Threads` when the
/// display name changed (`hp set <project> name …`, or a `rename`). Silent, like
/// [`sync_home_label`]: the ticker runs it every tick, so it reads one Space
/// list and does nothing else unless the label is wrong.
///
/// It finds the Space the way placement does — `threads::threads_space`, the one
/// judgement — with the panes left out: this runs on a ticker tick and cannot
/// afford a pane listing (`docs/thread-space.md` §4.2). So it can be answered by
/// two sources only, "a record of this project names that Space" (which covers a
/// Space with no name yet, and one named under a display name that has since
/// changed) and "the Space carries today's name, exactly". It cannot answer with
/// another project's `<other display name> Threads`: a name ending in ` Threads`
/// alone is not this project's, and there is deliberately no second, laxer look
/// after this one — that second look is how ten projects' ticks took turns
/// renaming one Space (2026-11-20).
/// Syncs both the home Space's label and the thread Space's label using one
/// `workspace_list()` call.
pub fn sync_labels(project: &Project, herdr: &Core) {
    let Ok(workspaces) = herdr.workspace_list() else {
        return;
    };
    sync_home_label_in(project, herdr, &workspaces);
    sync_threads_label_in(project, herdr, &workspaces);
}

pub fn sync_threads_label(project: &Project, herdr: &Core) {
    let Ok(workspaces) = herdr.workspace_list() else {
        return;
    };
    sync_threads_label_in(project, herdr, &workspaces);
}

fn sync_threads_label_in(project: &Project, herdr: &Core, workspaces: &[Workspace]) {
    let label = crate::labels::threads_space_label(&project.display_name());
    let homes = crate::coordinator::coordinator_space_ids(project);
    let Some(id) = crate::threads::threads_space(project, workspaces, &[], &[], None).filter(|id| !homes.contains(id)) else {
        return;
    };
    if workspaces.iter().find(|w| w.workspace_id == id).is_some_and(|w| w.label != label) {
        let _ = herdr.name_space(&id, &label);
    }
}

/// Renames the project's home Space to the label its `PROJECT.md` name spells:
/// a name changed outside `herdr-projects rename` would otherwise leave the
/// old label in the sidebar until the next `open`. Silent, so a ticker tick
/// never prints.
#[cfg(test)]
pub fn sync_home_label(project: &Project, herdr: &Core) {
    let Ok(workspaces) = herdr.workspace_list() else {
        return;
    };
    sync_home_label_in(project, herdr, &workspaces);
}

fn sync_home_label_in(project: &Project, herdr: &Core, workspaces: &[Workspace]) {
    let space_ids = crate::lanes::open_spaces(project);
    if space_ids.is_empty() {
        return;
    }
    let Ok((settings, _)) = project.read_project_md() else {
        return;
    };
    let label = project::home_label(&settings.name, &project.slug);
    for space_id in space_ids {
        if workspaces.iter().find(|w| w.workspace_id == space_id).is_some_and(|w| w.label != label) {
            let _ = herdr.name_space(&space_id, &label);
        }
    }
}

/// Cooldown between failed headless-thread attach retries for the same thread.
const HEADLESS_ATTACH_COOLDOWN_SECS: i64 = 120;
/// Maximum consecutive failed attach attempts per thread in one ticker lifetime.
const HEADLESS_ATTACH_MAX_ATTEMPTS: u32 = 5;

/// One headless-fallback (`hpw-*`) thread that was attached into a real `herdr-app` Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedThread {
    pub thread_id: String,
    pub space_id: String,
    pub tab_id: String,
}

/// Outcome of [`attach_headless_threads`].
#[derive(Debug, Default)]
pub struct AttachOutcome {
    pub attached: Vec<AttachedThread>,
    pub errors: Vec<anyhow::Error>,
}

fn record_attach_failure(attempts: &mut HashMap<String, HeadlessAttachAttempt>, key: &str, now: jiff::Timestamp) {
    let entry = attempts.entry(key.to_string()).or_insert(HeadlessAttachAttempt { attempts: 0, last_attempt: now });
    entry.attempts = entry.attempts.saturating_add(1);
    entry.last_attempt = now;
}

fn attach_backoff_active(attempts: &HashMap<String, HeadlessAttachAttempt>, key: &str, now: jiff::Timestamp) -> bool {
    attempts.get(key).is_some_and(|prev| {
        prev.attempts >= HEADLESS_ATTACH_MAX_ATTEMPTS || now.as_second() - prev.last_attempt.as_second() < HEADLESS_ATTACH_COOLDOWN_SECS
    })
}

fn ls_contains_terminal(ls: &serde_json::Value, terminal: &str) -> bool {
    ls["spaces"].as_array().is_some_and(|spaces| {
        spaces.iter().any(|space| {
            space["tabs"].as_array().is_some_and(|tabs| {
                tabs.iter().any(|tab| {
                    tab["terminals"]
                        .as_array()
                        .is_some_and(|terms| terms.iter().any(|t| t["terminal"].as_str() == Some(terminal)))
                })
            })
        })
    })
}

fn find_existing_threads_space(
    open: &[Thread],
    ls_spaces: &[(String, String)],
    ws_label: &str,
    homes: &[String],
) -> Option<String> {
    // 1. Reuse a real local `sp...` Space already named by another open thread of this project.
    for t in open {
        if crate::core::is_app_space(&t.workspace_id)
            && !homes.contains(&t.workspace_id)
            && ls_spaces
                .iter()
                .any(|(id, name)| id == &t.workspace_id && name != crate::shell::SHELLS_SPACE_NAME)
        {
            return Some(t.workspace_id.clone());
        }
    }
    // 2. Reuse a real Space currently named `<display_name> Threads`.
    ls_spaces
        .iter()
        .find(|(id, name)| name == ws_label && !homes.contains(id))
        .map(|(id, _)| id.clone())
}

/// Self-healing step for threads placed while `herdr-app` was unavailable:
/// when `herdr-app` is running again, attaches live headless-fallback (`hpw-*`
/// or missing `herdr.space`) open threads into the project's real
/// `<display_name> Threads` Space without interrupting their terminals.
///
/// Zero overhead when every live open thread already carries a real Space:
/// neither `herdr-app status` nor `herdr-app ls` is invoked on the fast path.
/// Never holds `project.lock()` across `herdr-app` or `hc` calls.
pub fn attach_headless_threads(
    project: &Project,
    herdr: &Core,
    runner: &dyn Runner,
    panes: &[Pane],
    threads: &mut ThreadCache,
    attempts: &mut HashMap<String, HeadlessAttachAttempt>,
    now: jiff::Timestamp,
) -> AttachOutcome {
    let mut outcome = AttachOutcome::default();
    let open: Vec<Thread> = threads
        .get(project)
        .iter()
        .filter(|t| t.status == Status::Open && !t.pane_id.is_empty())
        .cloned()
        .collect();
    if open.is_empty() {
        return outcome;
    }

    // Fast path: collect only live open threads that could possibly be headless.
    let mut candidates: Vec<(&Thread, &Pane)> = Vec::new();
    for t in &open {
        let Some(pane) = panes.iter().find(|p| p.pane_id == t.pane_id) else {
            continue;
        };
        let key = format!("{}\0{}", project.slug, t.id);
        if attach_backoff_active(attempts, &key, now) {
            continue;
        }
        let has_app_space = pane.tokens.get(L_APP_SPACE).is_some_and(|v| !v.is_empty());
        if !t.workspace_id.starts_with("hpw-") && has_app_space {
            continue;
        }
        candidates.push((t, pane));
    }
    if candidates.is_empty() {
        return outcome;
    }

    if !crate::app::running(runner) {
        return outcome;
    }
    let Some(ls) = crate::app::ls(runner) else {
        return outcome;
    };
    let ls_spaces: Vec<(String, String)> = ls["spaces"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| Some((s["id"].as_str()?.to_string(), s["name"].as_str().unwrap_or_default().to_string())))
        .collect();
    let ls_space_ids: HashSet<&str> = ls_spaces.iter().map(|(id, _)| id.as_str()).collect();

    let mut to_attach: Vec<(&Thread, &Pane)> = Vec::new();
    for (t, pane) in candidates {
        let terminal = if !pane.terminal_id.is_empty() { pane.terminal_id.as_str() } else { pane.pane_id.as_str() };
        if ls_contains_terminal(&ls, terminal) {
            continue;
        }
        let has_app_space = pane.tokens.get(L_APP_SPACE).is_some_and(|v| !v.is_empty());
        let hp_ws = pane
            .tokens
            .get(L_WS)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(pane.workspace_id.as_str());
        let is_headless = t.workspace_id.starts_with("hpw-")
            || (!has_app_space && (hp_ws.starts_with("hpw-") || hp_ws.is_empty() || !ls_space_ids.contains(hp_ws)));
        if is_headless {
            to_attach.push((t, pane));
        }
    }
    if to_attach.is_empty() {
        return outcome;
    }

    let ws_label = crate::labels::threads_space_label(&project.display_name());
    let homes = crate::coordinator::coordinator_space_ids(project);
    let mut target_space = find_existing_threads_space(&open, &ls_spaces, &ws_label, &homes);

    for (t, pane) in to_attach {
        let key = format!("{}\0{}", project.slug, t.id);
        let terminal = if !pane.terminal_id.is_empty() { pane.terminal_id.as_str() } else { pane.pane_id.as_str() };
        let tab_label = crate::labels::thread_tab_label(&t.id);

        let (space_id, placeholder_tab) = match target_space.as_ref() {
            Some(existing) => (existing.clone(), None),
            None => {
                let project_dir = project.dir();
                let cwd = if !pane.cwd.is_empty() {
                    pane.cwd.as_str()
                } else if !t.cwd.is_empty() {
                    t.cwd.as_str()
                } else {
                    project_dir.to_str().unwrap_or("")
                };
                let Some(placed) = crate::app::space_new(runner, &ws_label, cwd) else {
                    record_attach_failure(attempts, &key, now);
                    continue;
                };
                (placed.space, Some(placed.tab))
            }
        };

        let where_label = format!("{ws_label} / {tab_label}");
        let label_pairs = vec![
            (L_APP_SPACE.to_string(), space_id.clone()),
            (L_WS.to_string(), space_id.clone()),
            (L_WS_LABEL.to_string(), ws_label.clone()),
            (L_TAB_LABEL.to_string(), tab_label.clone()),
            ("where".to_string(), where_label),
        ];
        if herdr.set_labels(&t.pane_id, &label_pairs).is_err() {
            if placeholder_tab.is_some() {
                let _ = crate::app::space_close(runner, &space_id);
            }
            record_attach_failure(attempts, &key, now);
            continue;
        }

        let mut adopted_tab: Option<String> = None;
        let _ = crate::app::retry(|| {
            if let Some(tab) = crate::app::tab_of(runner, terminal) {
                adopted_tab = Some(tab);
                true
            } else {
                false
            }
        });
        let Some(adopted_tab) = adopted_tab else {
            record_attach_failure(attempts, &key, now);
            continue;
        };

        // Space now holds our adopted terminal: safe to reuse for subsequent
        // headless threads in this project and safe to close the placeholder tab.
        target_space = Some(space_id.clone());
        let _ = crate::app::retry(|| crate::app::tab_rename(runner, &adopted_tab, &tab_label));
        if let Some(placeholder) = placeholder_tab.as_deref() {
            let _ = crate::app::retry(|| crate::app::tab_close(runner, placeholder));
        }
        let _ = herdr.set_labels(
            &t.pane_id,
            &[
                (L_APP_TAB.to_string(), adopted_tab.clone()),
                (L_TAB.to_string(), adopted_tab.clone()),
            ],
        );

        // Persist updated Space/tab ids under `project.lock()` only if the thread
        // is still Open with the same pane_id (never clobber a concurrent resolve).
        let persist: anyhow::Result<Option<Thread>> = (|| {
            let _lock = project.lock()?;
            let current = thread::load(project, &t.id)?;
            if current.status == Status::Open && current.pane_id == t.pane_id {
                let updated = thread::update_locked(project, &t.id, |rec| {
                    rec.workspace_id = space_id.clone();
                    rec.tab_id = adopted_tab.clone();
                })?;
                Ok(Some(updated))
            } else {
                Ok(None)
            }
        })();
        match persist {
            Ok(Some(updated)) => {
                threads.put_thread(&project.slug, updated);
                attempts.remove(&key);
                outcome.attached.push(AttachedThread {
                    thread_id: t.id.clone(),
                    space_id: space_id.clone(),
                    tab_id: adopted_tab,
                });
            }
            Ok(None) => {
                attempts.remove(&key);
            }
            Err(error) => {
                record_attach_failure(attempts, &key, now);
                outcome.errors.push(error.context(format!("{}: persist attached Space", t.id)));
            }
        }
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::L_WS_LABEL;
    use crate::fake_hc::{FakeApp, FakeCore};

    /// The home Space is named by the project's display name (`REXA`), and on a
    /// Space the Herdr app draws the rename goes through the app — PR #41's host
    /// rule — as well as through hp's label, which is the record.
    #[test]
    fn a_drifted_home_space_is_renamed_to_the_display_name_on_the_app_that_draws_it() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(root.path(), "REXA", vec![]).unwrap();
        let dir = project.canonical_dir().to_string_lossy().into_owned();
        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let space = app.shown_space("rexa");
        core.terminal("hpc-rexa", &dir, &[("hp_ws", space.as_str()), (L_WS_LABEL, "rexa")]);
        project
            .update_coordinator(|c| {
                c.socket = "fake-session".into();
                c.workspace_id = space.clone();
                c.cwd = dir.clone();
            })
            .unwrap();

        let herdr = Core::new("hc", "", &app);
        sync_home_label(&project, &herdr);

        assert_eq!(app.spaces.borrow()[0].1, "REXA", "the app draws the display name");
        let labels = core.terminals.borrow()[0].labels.clone();
        assert_eq!(labels.get(L_WS_LABEL).map(String::as_str), Some("REXA"), "hp's label says the same, so one name");
        assert_eq!(project.display_name(), "REXA", "not the slug");
    }

    /// A Space already showing the display name is left alone: the ticker runs
    /// this every tick.
    #[test]
    fn a_home_space_already_named_right_is_not_renamed() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(root.path(), "herdr-projects", vec![]).unwrap();
        let dir = project.canonical_dir().to_string_lossy().into_owned();
        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let space = app.shown_space("Herdr Projects");
        core.terminal("hpc-herdr-projects", &dir, &[("hp_ws", space.as_str()), (L_WS_LABEL, "Herdr Projects")]);
        project
            .update_coordinator(|c| {
                c.socket = "fake-session".into();
                c.workspace_id = space.clone();
                c.cwd = dir.clone();
            })
            .unwrap();

        let herdr = Core::new("hc", "", &app);
        sync_home_label(&project, &herdr);

        let calls = app.calls.borrow().clone();
        assert!(!calls.iter().any(|c| c.contains("space.rename")), "nothing to rename: {calls:?}");
    }

    #[test]
    fn sync_labels_reuses_one_workspace_list_for_home_and_threads() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(root.path(), "REXA", vec![]).unwrap();
        let dir = project.canonical_dir().to_string_lossy().into_owned();
        let core = FakeCore::new();
        core.terminal("hpc-rexa", &dir, &[("hp_ws", "sp-home"), (L_WS_LABEL, "REXA")]);
        core.terminal("hp-rexa-t1", &dir, &[("hp_ws", "sp-threads"), (L_WS_LABEL, "REXA Threads")]);
        project
            .update_coordinator(|c| {
                c.socket = "fake-session".into();
                c.workspace_id = "sp-home".into();
                c.cwd = dir.clone();
            })
            .unwrap();

        let herdr = Core::new("hc", "", &core);
        sync_labels(&project, &herdr);

        let list_calls = core.calls.borrow().iter().filter(|c| c.as_str() == "hc connect").count();
        assert_eq!(list_calls, 1, "sync_labels must share one workspace_list call: {:?}", core.calls.borrow());
    }

    #[test]
    fn sync_home_label_renames_all_open_lane_spaces_and_skips_closed_lanes() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(root.path(), "REXA", vec![]).unwrap();
        let dir = project.canonical_dir().to_string_lossy().into_owned();
        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let sp1 = app.shown_space("old-1");
        let sp2 = app.shown_space("old-2");
        let sp3 = app.shown_space("closed-3");
        core.terminal("p-1", &dir, &[("hp_ws", sp1.as_str()), (L_WS_LABEL, "old-1")]);
        core.terminal("p-2", &dir, &[("hp_ws", sp2.as_str()), (L_WS_LABEL, "old-2")]);
        core.terminal("p-3", &dir, &[("hp_ws", sp3.as_str()), (L_WS_LABEL, "closed-3")]);

        project
            .update_coordinator(|c| {
                c.socket = "fake-session".into();
                c.workspace_id = sp1.clone();
                c.cwd = dir.clone();
            })
            .unwrap();
        let registry = crate::lanes::Registry {
            lanes: vec![
                crate::lanes::Lane {
                    id: "c-1".into(),
                    name: "default".into(),
                    label: "REXA".into(),
                    status: crate::lanes::Status::Open,
                    pane_id: "p-1".into(),
                    ..crate::lanes::Lane::default()
                },
                crate::lanes::Lane {
                    id: "c-2".into(),
                    name: "side".into(),
                    label: "side".into(),
                    status: crate::lanes::Status::Open,
                    pane_id: "p-2".into(),
                    ..crate::lanes::Lane::default()
                },
                crate::lanes::Lane {
                    id: "c-3".into(),
                    name: "retired".into(),
                    label: "retired".into(),
                    status: crate::lanes::Status::Closed,
                    pane_id: "p-3".into(),
                    ..crate::lanes::Lane::default()
                },
            ],
            default: "c-1".into(),
            next: 4,
        };
        registry.save(&project).unwrap();
        let live = vec![
            crate::coordinator::LivePane { pane_id: "p-1".into(), workspace_id: sp1.clone(), lane: "c-1".into(), ..Default::default() },
            crate::coordinator::LivePane { pane_id: "p-2".into(), workspace_id: sp2.clone(), lane: "c-2".into(), ..Default::default() },
            crate::coordinator::LivePane { pane_id: "p-3".into(), workspace_id: sp3.clone(), lane: "c-3".into(), ..Default::default() },
        ];
        project::write_json(&project.state_dir().join("coordinators.json"), &live).unwrap();

        let herdr = Core::new("hc", "", &app);
        sync_home_label(&project, &herdr);

        let spaces = app.spaces.borrow();
        assert_eq!(spaces.iter().find(|(id, _)| id == &sp1).map(|(_, n)| n.as_str()), Some("REXA"));
        assert_eq!(spaces.iter().find(|(id, _)| id == &sp2).map(|(_, n)| n.as_str()), Some("REXA"));
        assert_eq!(spaces.iter().find(|(id, _)| id == &sp3).map(|(_, n)| n.as_str()), Some("closed-3"), "closed lane Space is untouched");
    }

    #[test]
    fn close_empty_with_ignores_stale_thread_cache_and_keeps_new_thread_space() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "rexa", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let home_space = app.shown_space("REXA");
        let thread_space = app.shown_space("REXA Threads");
        core.terminal("t-new", &home_dir, &[("hp_ws", thread_space.as_str()), (L_WS_LABEL, "REXA Threads")]);

        project
            .update_coordinator(|c| {
                c.socket = "fake-session".into();
                c.workspace_id = home_space.clone();
                c.cwd = home_dir.clone();
            })
            .unwrap();

        // Populate `stale_cache` with a resolved thread pointing at `thread_space`
        // BEFORE a new open thread is written to disk.
        thread::allocate(&project, |t| {
            t.title = "Old resolved".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Resolved;
            t.workspace_id = thread_space.clone();
        })
        .unwrap();

        let mut stale_cache = ThreadCache::new();
        let _ = stale_cache.get(&project);

        // Now a new open thread lands in `thread_space` on disk (not in `stale_cache`).
        thread::allocate(&project, |t| {
            t.title = "Just started".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = thread_space.clone();
            t.pane_id = "t-new".into();
        })
        .unwrap();

        let env = crate::paths::Env::for_test(dir.path(), &[]);
        let ctx = Ctx {
            env: &env,
            root,
            config_dir: dir.path().join("cfg"),
            runner: &app,
            detached_ticker: false,
        };
        let herdr = Core::new("hc", "", &app);
        let outcome = close_empty_with(&ctx, &project, &herdr, &mut stale_cache);
        assert_eq!(outcome.closed, 0, "must not close Space used by newly started thread on disk");
        assert!(app.spaces.borrow().iter().any(|(id, _)| id == &thread_space));
    }

    #[test]
    fn empty_with_reuses_caller_cache_for_other_projects_and_refreshes_current_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let p1 = project::create(&root, "alpha", vec![]).unwrap();
        let p2 = project::create(&root, "beta", vec![]).unwrap();
        let home1 = p1.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let sp_home = app.shown_space("alpha");
        let sp_threads = app.shown_space("alpha Threads");
        core.terminal("t-alpha", &home1, &[("hp_ws", sp_threads.as_str()), (L_WS_LABEL, "alpha Threads")]);
        p1.update_coordinator(|c| {
            c.socket = "fake-session".into();
            c.workspace_id = sp_home.clone();
            c.cwd = home1.clone();
        })
        .unwrap();

        thread::allocate(&p1, |t| {
            t.title = "Resolved".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Resolved;
            t.workspace_id = sp_threads.clone();
        })
        .unwrap();
        thread::allocate(&p2, |t| {
            t.title = "Beta thread".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = "sp-beta".into();
        })
        .unwrap();

        // Prime caller cache with both projects.
        let mut cache = ThreadCache::new();
        assert_eq!(cache.get(&p1).len(), 1);
        assert_eq!(cache.get(&p2).len(), 1);

        // Add a second thread to `beta` on disk without invalidating `cache`,
        // and add a new open thread to `alpha` on disk.
        thread::allocate(&p2, |t| {
            t.title = "Beta second".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
        })
        .unwrap();
        thread::allocate(&p1, |t| {
            t.title = "Alpha new".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = sp_threads.clone();
            t.pane_id = "t-alpha".into();
        })
        .unwrap();

        let env = crate::paths::Env::for_test(dir.path(), &[]);
        let ctx = Ctx { env: &env, root, config_dir: dir.path().join("cfg"), runner: &app, detached_ticker: false };
        let herdr = Core::new("hc", "", &app);
        let found = empty_with(&ctx, &p1, &herdr, &mut cache);
        assert!(found.is_empty(), "current project must be refreshed from disk");
        // Current project cache now has 2 threads, while other project's cache
        // entry was reused (still 1, not re-parsed from disk).
        assert_eq!(cache.get(&p1).len(), 2);
        assert_eq!(cache.get(&p2).len(), 1, "other projects must reuse caller ThreadCache instead of rescanning disk");
    }

    #[test]
    fn headless_hpw_thread_attaches_to_new_threads_space_and_updates_record() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "REXA", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        // Simulate a thread created while `herdr-app` was restarting:
        // synthetic `hpw-...` workspace and no `herdr.space` label.
        let term = core.terminal(
            "hp-rexa-threads-1",
            &home_dir,
            &[(L_WS, "hpw-rexa-threads-abc1"), (L_WS_LABEL, "REXA Threads"), (L_TAB, "hpw-rexa-threads-abc1-t"), (L_TAB_LABEL, "t-0001")],
        );
        let rec = thread::allocate(&project, |t| {
            t.title = "Headless task".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = "hpw-rexa-threads-abc1".into();
            t.tab_id = "hpw-rexa-threads-abc1-t".into();
            t.pane_id = term.name.clone();
            t.cwd = home_dir.clone();
        })
        .unwrap();

        let herdr = Core::new("hc", "", &app);
        let panes = herdr.pane_list().unwrap();
        let mut cache = ThreadCache::new();
        let mut attempts = HashMap::new();
        let now = jiff::Timestamp::now();

        let outcome = attach_headless_threads(&project, &herdr, &app, &panes, &mut cache, &mut attempts, now);
        assert!(outcome.errors.is_empty(), "unexpected errors: {:?}", outcome.errors);
        assert_eq!(outcome.attached.len(), 1);
        let attached = &outcome.attached[0];
        assert_eq!(attached.thread_id, rec.id);
        assert!(attached.space_id.starts_with("sp"), "must attach to a real sp... Space: {}", attached.space_id);

        // New Space named `<display> Threads` was created, placeholder tab was closed,
        // and adopted tab was renamed to `<thread_id>`.
        let spaces = app.spaces.borrow();
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0], (attached.space_id.clone(), "REXA Threads".to_string()));
        let expected_placeholder = format!("tb{}", attached.space_id.trim_start_matches("sp"));
        assert!(
            app.calls.borrow().iter().any(|c| c.contains("tab.close") && c.contains(&expected_placeholder)),
            "placeholder tab must be closed: {:?}",
            app.calls.borrow()
        );
        assert!(
            app.renamed.borrow().iter().any(|(tab, name)| tab == &attached.tab_id && name == &rec.id),
            "adopted tab must be renamed to thread id: {:?}",
            app.renamed.borrow()
        );

        // Terminal labels in herdr-core are updated.
        let labels = core.terminals.borrow()[0].labels.clone();
        assert_eq!(labels.get(L_APP_SPACE).map(String::as_str), Some(attached.space_id.as_str()));
        assert_eq!(labels.get(L_WS).map(String::as_str), Some(attached.space_id.as_str()));
        assert_eq!(labels.get(L_APP_TAB).map(String::as_str), Some(attached.tab_id.as_str()));
        assert_eq!(labels.get(L_TAB).map(String::as_str), Some(attached.tab_id.as_str()));
        assert_eq!(labels.get("where").map(String::as_str), Some(format!("REXA Threads / {}", rec.id).as_str()));

        // Thread record on disk and in cache is updated.
        let reloaded = thread::load(&project, &rec.id).unwrap();
        assert_eq!(reloaded.workspace_id, attached.space_id);
        assert_eq!(reloaded.tab_id, attached.tab_id);
        let cached = cache.get(&project).iter().find(|t| t.id == rec.id).unwrap();
        assert_eq!(cached.workspace_id, attached.space_id);
        assert_eq!(cached.tab_id, attached.tab_id);
    }

    #[test]
    fn second_headless_thread_reuses_existing_threads_space_without_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "REXA", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let existing_space = app.shown_space("REXA Threads");
        let t1 = core.terminal(
            "hp-rexa-threads-1",
            &home_dir,
            &[(L_WS, "hpw-rexa-threads-1111"), (L_WS_LABEL, "REXA Threads"), (L_TAB, "hpw-1-t"), (L_TAB_LABEL, "t-0001")],
        );
        let t2 = core.terminal(
            "hp-rexa-threads-2",
            &home_dir,
            &[(L_WS, "hpw-rexa-threads-2222"), (L_WS_LABEL, "REXA Threads"), (L_TAB, "hpw-2-t"), (L_TAB_LABEL, "t-0002")],
        );
        let r1 = thread::allocate(&project, |t| {
            t.title = "First headless".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = "hpw-rexa-threads-1111".into();
            t.tab_id = "hpw-1-t".into();
            t.pane_id = t1.name.clone();
            t.cwd = home_dir.clone();
        })
        .unwrap();
        let r2 = thread::allocate(&project, |t| {
            t.title = "Second headless".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = "hpw-rexa-threads-2222".into();
            t.tab_id = "hpw-2-t".into();
            t.pane_id = t2.name.clone();
            t.cwd = home_dir.clone();
        })
        .unwrap();

        let herdr = Core::new("hc", "", &app);
        let panes = herdr.pane_list().unwrap();
        let mut cache = ThreadCache::new();
        let mut attempts = HashMap::new();
        let now = jiff::Timestamp::now();

        let outcome = attach_headless_threads(&project, &herdr, &app, &panes, &mut cache, &mut attempts, now);
        assert!(outcome.errors.is_empty());
        assert_eq!(outcome.attached.len(), 2);
        assert!(outcome.attached.iter().all(|a| a.space_id == existing_space));
        assert_eq!(app.spaces.borrow().len(), 1, "must reuse existing REXA Threads Space");
        assert!(
            !app.calls.borrow().iter().any(|c| c.contains("space.new")),
            "must not call space.new when REXA Threads already exists: {:?}",
            app.calls.borrow()
        );
        assert_eq!(thread::load(&project, &r1.id).unwrap().workspace_id, existing_space);
        assert_eq!(thread::load(&project, &r2.id).unwrap().workspace_id, existing_space);
    }

    #[test]
    fn already_visible_threads_are_untouched_with_zero_space_new_calls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "REXA", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let real_space = app.shown_space("REXA Threads");
        let term = core.terminal(
            "hp-rexa-threads-1",
            &home_dir,
            &[(L_WS, real_space.as_str()), (L_APP_SPACE, real_space.as_str()), (L_WS_LABEL, "REXA Threads"), (L_TAB, "tb1"), (L_TAB_LABEL, "t-0001")],
        );
        let rec = thread::allocate(&project, |t| {
            t.title = "Already visible".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = real_space.clone();
            t.tab_id = "tb1".into();
            t.pane_id = term.name.clone();
            t.cwd = home_dir.clone();
        })
        .unwrap();

        let herdr = Core::new("hc", "", &app);
        let panes = herdr.pane_list().unwrap();
        app.calls.borrow_mut().clear();
        let mut cache = ThreadCache::new();
        let mut attempts = HashMap::new();
        let now = jiff::Timestamp::now();

        let outcome = attach_headless_threads(&project, &herdr, &app, &panes, &mut cache, &mut attempts, now);
        assert!(outcome.attached.is_empty());
        assert!(outcome.errors.is_empty());
        assert!(
            app.calls.borrow().is_empty(),
            "fast path must make zero herdr-app calls when all threads already have real Spaces: {:?}",
            app.calls.borrow()
        );
        let reloaded = thread::load(&project, &rec.id).unwrap();
        assert_eq!(reloaded.workspace_id, real_space);
        assert_eq!(reloaded.tab_id, "tb1");
    }

    #[test]
    fn attach_headless_threads_is_noop_when_herdr_app_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "REXA", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        // Plain `FakeCore` does not answer `herdr-app status`, simulating no app running.
        let core = FakeCore::new();
        let term = core.terminal(
            "hp-rexa-threads-1",
            &home_dir,
            &[(L_WS, "hpw-rexa-threads-abc1"), (L_WS_LABEL, "REXA Threads"), (L_TAB, "hpw-abc1-t"), (L_TAB_LABEL, "t-0001")],
        );
        let rec = thread::allocate(&project, |t| {
            t.title = "Headless while app down".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = "hpw-rexa-threads-abc1".into();
            t.tab_id = "hpw-abc1-t".into();
            t.pane_id = term.name.clone();
            t.cwd = home_dir.clone();
        })
        .unwrap();

        let herdr = Core::new("hc", "", &core);
        let panes = herdr.pane_list().unwrap();
        let mut cache = ThreadCache::new();
        let mut attempts = HashMap::new();
        let now = jiff::Timestamp::now();

        let outcome = attach_headless_threads(&project, &herdr, &core, &panes, &mut cache, &mut attempts, now);
        assert!(outcome.attached.is_empty());
        assert!(outcome.errors.is_empty());
        assert!(attempts.is_empty(), "app-not-running is not a per-thread failure");
        let reloaded = thread::load(&project, &rec.id).unwrap();
        assert_eq!(reloaded.workspace_id, "hpw-rexa-threads-abc1");
        assert!(core.terminals.borrow()[0].labels.get(L_APP_SPACE).is_none());
    }

    #[test]
    fn failed_attach_backs_off_before_retrying() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "REXA", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        *app.refuse.borrow_mut() = Some("space.new".into());
        let term = core.terminal(
            "hp-rexa-threads-1",
            &home_dir,
            &[(L_WS, "hpw-rexa-threads-abc1"), (L_WS_LABEL, "REXA Threads"), (L_TAB, "hpw-abc1-t"), (L_TAB_LABEL, "t-0001")],
        );
        let rec = thread::allocate(&project, |t| {
            t.title = "Headless retry".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Open;
            t.workspace_id = "hpw-rexa-threads-abc1".into();
            t.tab_id = "hpw-abc1-t".into();
            t.pane_id = term.name.clone();
            t.cwd = home_dir.clone();
        })
        .unwrap();

        let herdr = Core::new("hc", "", &app);
        let panes = herdr.pane_list().unwrap();
        let mut cache = ThreadCache::new();
        let mut attempts = HashMap::new();
        let t0 = jiff::Timestamp::from_second(1_700_000_000).unwrap();

        // First attempt fails (`space.new` refused) and records backoff.
        let out1 = attach_headless_threads(&project, &herdr, &app, &panes, &mut cache, &mut attempts, t0);
        assert!(out1.attached.is_empty());
        assert_eq!(app.calls.borrow().iter().filter(|c| c.contains("space.new")).count(), 1);
        assert_eq!(attempts.get(&format!("{}\0{}", project.slug, rec.id)).map(|a| a.attempts), Some(1));

        // Immediate retry within cooldown is skipped (no tight loop).
        let t1 = jiff::Timestamp::from_second(1_700_000_030).unwrap();
        let out2 = attach_headless_threads(&project, &herdr, &app, &panes, &mut cache, &mut attempts, t1);
        assert!(out2.attached.is_empty());
        assert_eq!(app.calls.borrow().iter().filter(|c| c.contains("space.new")).count(), 1);

        // After cooldown elapses and app recovers, retry succeeds.
        *app.refuse.borrow_mut() = None;
        let t2 = jiff::Timestamp::from_second(1_700_000_200).unwrap();
        let out3 = attach_headless_threads(&project, &herdr, &app, &panes, &mut cache, &mut attempts, t2);
        assert_eq!(out3.attached.len(), 1);
        assert!(attempts.is_empty(), "successful attach clears backoff entry");
    }

    #[test]
    fn find_existing_threads_space_ignores_remote_space_ids() {
        let remote_thread = Thread {
            id: "t-0001".into(),
            status: Status::Open,
            workspace_id: "sp-remote/sub".into(),
            ..Thread::default()
        };
        let ls_spaces = vec![("sp-remote/sub".to_string(), "Other".to_string()), ("sp-local".to_string(), "Demo Threads".to_string())];
        let found = find_existing_threads_space(&[remote_thread], &ls_spaces, "Demo Threads", &[]);
        assert_eq!(found.as_deref(), Some("sp-local"));
    }

    #[test]
    fn empty_with_never_closes_shells_space_with_project_shell_panes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "law", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let home_space = app.shown_space("Law");
        let shells_space = app.shown_space(crate::shell::SHELLS_SPACE_NAME);

        // Two running dev servers opened via `hp shell law --name ...`:
        // `reported` stays false (not an agent), so `pane_idle_shell` returns true!
        for (name, tab) in [("p-api", "law:api-dev"), ("p-web", "law:web-dev")] {
            core.terminal(
                name,
                &home_dir,
                &[
                    (L_WS, shells_space.as_str()),
                    (L_WS_LABEL, crate::shell::SHELLS_SPACE_NAME),
                    (crate::labels::PROJECT_TOKEN, "law"),
                    (crate::core::L_ROLE, crate::shell::SHELL_ROLE),
                    (L_TAB_LABEL, tab),
                ],
            );
        }

        project
            .update_coordinator(|c| {
                c.socket = "fake-session".into();
                c.workspace_id = home_space.clone();
                c.cwd = home_dir.clone();
            })
            .unwrap();

        // A resolved thread outside `home_space` makes `twins == true` in `empty_with`.
        thread::allocate(&project, |t| {
            t.title = "Resolved thread".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Resolved;
            t.workspace_id = "sp-old-threads".into();
        })
        .unwrap();

        let env = crate::paths::Env::for_test(dir.path(), &[]);
        let ctx = Ctx {
            env: &env,
            root,
            config_dir: dir.path().join("cfg"),
            runner: &app,
            detached_ticker: false,
        };
        let herdr = Core::new("hc", "", &app);
        let mut cache = ThreadCache::new();
        let found = empty_with(&ctx, &project, &herdr, &mut cache);
        assert!(found.is_empty(), "must never classify Shells Space as empty: {found:?}");
    }

    #[test]
    fn empty_with_skips_orphan_or_thread_space_containing_shell_role_pane() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = project::create(&root, "law", vec![]).unwrap();
        let home_dir = project.canonical_dir().to_string_lossy().into_owned();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let home_space = app.shown_space("law");
        let orphan_home = app.shown_space("law");
        let threads_ws = app.shown_space("law Threads");

        // Orphan home Space containing an `hp_role=shell` pane.
        core.terminal(
            "p-orphan-shell",
            &home_dir,
            &[
                (L_WS, orphan_home.as_str()),
                (L_WS_LABEL, "law"),
                (crate::labels::PROJECT_TOKEN, "law"),
                (crate::core::L_ROLE, crate::shell::SHELL_ROLE),
            ],
        );
        // Thread Space containing an `hp_role=shell` pane.
        core.terminal(
            "p-thread-shell",
            &home_dir,
            &[
                (L_WS, threads_ws.as_str()),
                (L_WS_LABEL, "law Threads"),
                (crate::labels::PROJECT_TOKEN, "law"),
                (crate::core::L_ROLE, crate::shell::SHELL_ROLE),
            ],
        );

        project
            .update_coordinator(|c| {
                c.socket = "fake-session".into();
                c.workspace_id = home_space.clone();
                c.cwd = home_dir.clone();
            })
            .unwrap();

        thread::allocate(&project, |t| {
            t.title = "Resolved thread".into();
            t.kind = thread::Kind::Local;
            t.status = Status::Resolved;
            t.workspace_id = threads_ws.clone();
        })
        .unwrap();

        let env = crate::paths::Env::for_test(dir.path(), &[]);
        let ctx = Ctx {
            env: &env,
            root,
            config_dir: dir.path().join("cfg"),
            runner: &app,
            detached_ticker: false,
        };
        let herdr = Core::new("hc", "", &app);
        let mut cache = ThreadCache::new();
        let found = empty_with(&ctx, &project, &herdr, &mut cache);
        assert!(found.is_empty(), "must not close orphan or thread Space holding hp_role=shell pane: {found:?}");
    }
}
