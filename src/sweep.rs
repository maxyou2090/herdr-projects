//! `sweep`: what a project left behind and nothing uses any more. Worktrees
//! on `hp/<slug>/` branches (or a former slug's) with no open thread, local branches of resolved
//! threads whose pull request merged, tabs of resolved threads, tabs still
//! open on a worktree that is gone, working
//! folders of long-resolved tab threads, handled inbox items older than 30
//! days, and Spaces nothing is left in.
//! `--dry-run` lists; otherwise each is removed after a confirmation.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};

use crate::paths::Ctx;
use crate::project::Project;
use crate::runner::Cmd;
use crate::thread::{self, Kind, Status, Thread};
use crate::threads;

#[derive(Debug, Clone, PartialEq)]
pub enum Orphan {
    /// `thread` is the resolved thread that still owns it, if any: its files
    /// are copied home again, completely, before the worktree may go.
    Worktree { repo: String, path: String, pane: Option<String>, branch: String, thread: Option<String> },
    Branch { repo: String, branch: String },
    Tab { id: String, tab: String },
    /// A resolved worktree thread's tab, still open on a worktree folder that is gone.
    Pane { id: String, pane: String },
    Folder { id: String, path: PathBuf },
    Space(crate::spaces::Space),
    DoneItems { count: usize },
    /// Leftover staged queued brief (`threads/<id>.brief.md`) from older versions.
    StaleBrief { path: PathBuf },
}

impl Orphan {
    pub fn describe(&self) -> String {
        match self {
            Orphan::Worktree { path, branch, pane, .. } => format!("worktree {path} ({branch}){} with no open thread", if pane.is_some() { ", tab open" } else { "" }),
            Orphan::Branch { branch, .. } => format!("branch {branch}: its thread is resolved and its pull request merged"),
            Orphan::Tab { id, tab } => format!("tab {tab} of resolved thread {id}"),
            Orphan::Pane { id, pane } => format!("tab of resolved thread {id} (pane {pane}), its worktree already gone"),
            Orphan::Folder { id, path } => format!("working folder {} of {id}, resolved long ago (its report is home)", path.display()),
            Orphan::Space(space) => format!("empty Space {} ({}), nothing left in it", space.label, space.id),
            Orphan::DoneItems { count } => format!("{count} handled inbox item(s) older than 30 days"),
            Orphan::StaleBrief { path } => format!("stale queued brief {}", path.display()),
        }
    }
}

fn git(ctx: &Ctx, repo: &str, args: &[&str]) -> Option<String> {
    let out = ctx.runner.run(&Cmd::new("git", Duration::from_secs(10)).args(["-C", repo]).args(args.iter().copied())).ok()?;
    out.success().then_some(out.stdout)
}

/// `git worktree list --porcelain`: (path, branch without refs/heads/).
pub fn parse_worktrees(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut path = String::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = p.to_string();
        } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
            found.push((path.clone(), b.to_string()));
        }
    }
    found
}

fn older_than(stamp: &str, days: u32, now: jiff::Timestamp) -> bool {
    days > 0 && thread::seconds_since(stamp, now) > i64::from(days) * 86_400
}

pub fn find_with_cache<'a>(ctx: &'a Ctx, project: &Project, sessions: &mut threads::SessionCache<'a>) -> Vec<Orphan> {
    let prefixes = project.branch_prefixes();
    let threads = thread::list(project);
    let settings = project.read_project_md().map(|(s, _)| s).unwrap_or_default();
    let view = sessions.for_project(ctx, project);
    let state = crate::steps::load_state(project);
    let now = jiff::Timestamp::now();
    let mut orphans = Vec::new();

    // Local repositories this project works in.
    let mut repos: Vec<String> = settings.repos.iter().map(|r| r.path.clone()).collect();
    repos.extend(threads.iter().filter(|t| !t.repo.is_empty() && t.kind == Kind::Worktree).map(|t| t.repo.clone()));
    repos.sort();
    repos.dedup();
    let open = |branch: &str, path: &str| threads.iter().any(|t| t.status != Status::Resolved && (t.branch == branch || t.worktree_path == path));
    for repo in &repos {
        let listed = git(ctx, repo, &["worktree", "list", "--porcelain"]).map(|t| parse_worktrees(&t)).unwrap_or_default();
        let mut with_worktree = Vec::new();
        for (path, branch) in listed {
            if !prefixes.iter().any(|p| branch.starts_with(p)) {
                continue;
            }
            with_worktree.push(branch.clone());
            if open(&branch, &path) {
                continue;
            }
            let owner = threads.iter().find(|t| t.branch == branch || t.worktree_path == path);
            if owner.is_some_and(|t| t.kept_worktree) {
                continue; // resolved with --keep-worktree
            }
            // The pane standing in this worktree, by its own label: a project's
            // threads share one Space, so the Space says nothing about which
            // worktree a pane is in (`docs/thread-space.md`).
            let pane = view.as_ref().and_then(|v| v.panes.iter().find(|p| p.tokens.get(crate::core::L_WORKTREE).is_some_and(|at| *at == path)).map(|p| p.pane_id.clone()));
            orphans.push(Orphan::Worktree { repo: repo.clone(), path, pane, branch, thread: owner.map(|t| t.id.clone()) });
        }
        let refs: Vec<String> = prefixes.iter().map(|p| format!("refs/heads/{p}")).collect();
        let args: Vec<&str> = ["for-each-ref", "--format=%(refname:short)"].into_iter().chain(refs.iter().map(String::as_str)).collect();
        let branches = git(ctx, repo, &args).unwrap_or_default();
        for branch in branches.lines().map(str::trim).filter(|b| !b.is_empty()) {
            if with_worktree.iter().any(|b| b == branch) {
                continue;
            }
            let merged = threads.iter().any(|t| {
                let head_oid = if !t.pr_head_oid.is_empty() {
                    t.pr_head_oid.as_str()
                } else {
                    state.prs.get(&t.id).map(|s| s.head_oid.as_str()).unwrap_or("")
                };
                t.branch == branch && t.status == Status::Resolved && t.pr_state.eq_ignore_ascii_case("merged")
                    // Only when the local tip is what was merged.
                    && !head_oid.is_empty()
                    && git(ctx, repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_some_and(|tip| tip.trim() == head_oid)
            });
            if merged {
                orphans.push(Orphan::Branch { repo: repo.clone(), branch: branch.to_string() });
            }
        }
    }

    for t in threads.iter().filter(|t| t.status == Status::Resolved) {
        if matches!(t.kind, Kind::Local | Kind::Checkout)
            && let Some(view) = &view
            && !t.pane_id.is_empty()
            && thread::live_state(t, &view.agents, &view.panes, now).pane_exists
        {
            orphans.push(Orphan::Tab { id: t.id.clone(), tab: t.tab_id.clone() });
        }
        if t.kind == Kind::Worktree
            && threads::worktree_gone(t)
            && let Some(pane) = view.as_ref().and_then(|v| threads::worktree_pane(t, &v.panes))
        {
            orphans.push(Orphan::Pane { id: t.id.clone(), pane: pane.pane_id.clone() });
        }
        let folder = project.dir().join("threads").join(&t.id);
        if matches!(t.kind, Kind::Local) && folder.is_dir() && older_than(&t.updated, settings.auto_resolve_days.max(1), now) && thread::home_report_path(project, &t.id).is_file() {
            orphans.push(Orphan::Folder { id: t.id.clone(), path: folder });
        }
    }

    if let Some(view) = &view {
        orphans.extend(crate::spaces::empty(ctx, project, &view.herdr).into_iter().map(Orphan::Space));
    }

    let limit = std::time::Duration::from_secs(u64::from(crate::steps::DONE_RETENTION_DAYS as u32) * 86_400);
    let old_done = std::fs::read_dir(project.dir().join("inbox/done"))
        .map(|e| e.flatten().filter(|e| e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > limit)).count())
        .unwrap_or(0);
    if old_done > 0 {
        orphans.push(Orphan::DoneItems { count: old_done });
    }
    if let Ok(entries) = std::fs::read_dir(project.dir().join("threads")) {
        let mut stale_briefs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".brief.md")))
            .collect();
        stale_briefs.sort();
        for path in stale_briefs {
            orphans.push(Orphan::StaleBrief { path });
        }
    }
    orphans
}

fn remove<'a>(ctx: &'a Ctx, project: &Project, orphan: &Orphan, sessions: &mut threads::SessionCache<'a>) -> Result<()> {
    match orphan {
        Orphan::Worktree { repo, path, pane, branch, thread: owner } => {
            if let Some(id) = owner {
                let t = thread::load(project, id)?;
                let copied = threads::final_copy(ctx, project, &Thread { thread_dir: t.thread_dir.clone(), ..t });
                if copied.outcome != thread::CopyOutcome::Complete {
                    bail!("not everything in it could be copied home first");
                }
            }
            // Re-verify under the project lock against fresh thread records
            // from disk so a concurrent `thread start` or `--reopen` cannot
            // race between `find_with_cache` and worktree removal.
            let _lock = project.lock()?;
            let fresh = thread::list(project);
            if let Some(active) = fresh
                .iter()
                .find(|t| t.status != Status::Resolved && (t.branch == *branch || t.worktree_path == *path))
            {
                bail!("now owned by open thread {}", active.id);
            }
            if fresh
                .iter()
                .any(|t| (t.branch == *branch || t.worktree_path == *path) && t.kept_worktree)
            {
                bail!("marked --keep-worktree");
            }
            // The shared `.agents` link must not count as work for either
            // non-forced removal, as in `threads::remove_worktree`.
            let _ = crate::skills::exclude_shared_link_if_present(Path::new(repo), Path::new(path));
            if let (Some(pane), Some(view)) = (pane, sessions.for_project(ctx, project)) {
                return view.herdr.worktree_remove(pane).map_err(|e| anyhow::anyhow!("{e}"));
            }
            git(ctx, repo, &["worktree", "remove", path]).ok_or_else(|| anyhow::anyhow!("git refused to remove {path} (uncommitted changes?)"))?;
            let _ = git(ctx, repo, &["worktree", "prune"]);
            Ok(())
        }
        Orphan::Branch { repo, branch } => {
            let _lock = project.lock()?;
            let fresh = thread::list(project);
            if let Some(active) = fresh.iter().find(|t| t.status != Status::Resolved && t.branch == *branch) {
                bail!("now owned by open thread {}", active.id);
            }
            git(ctx, repo, &["branch", "-D", branch]).map(|_| ()).ok_or_else(|| anyhow::anyhow!("git refused to delete {branch}"))
        }
        Orphan::Tab { tab, .. } => {
            let view = sessions.for_project(ctx, project).ok_or_else(|| anyhow::anyhow!("the session is not reachable"))?;
            view.herdr.tab_close(tab).map_err(|e| anyhow::anyhow!("{e}"))
        }
        Orphan::Pane { id, pane } => {
            let view = sessions.for_project(ctx, project).ok_or_else(|| anyhow::anyhow!("the session is not reachable"))?;
            view.herdr.pane_close(pane).map_err(|e| anyhow::anyhow!("{e}"))?;
            thread::update(project, id, |t| t.worktree_path.clear())?;
            Ok(())
        }
        Orphan::Folder { path, .. } => Ok(std::fs::remove_dir_all(path)?),
        Orphan::Space(space) => {
            let view = sessions.for_project(ctx, project).ok_or_else(|| anyhow::anyhow!("the session is not reachable"))?;
            // Judged again under the project lock: the listing this came from can
            // be minutes old, and a `thread start` may have placed a tab there
            // since.
            if crate::spaces::close_one(ctx, project, &view.herdr, &space.id)? {
                Ok(())
            } else {
                bail!("no longer empty; something is in it now")
            }
        }
        Orphan::DoneItems { .. } => {
            crate::inbox::prune_done(project, crate::steps::DONE_RETENTION_DAYS);
            Ok(())
        }
        Orphan::StaleBrief { path } => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        },
    }
}

/// `sweep <slug> [--dry-run] [--yes]`.
pub fn run(ctx: &Ctx, slug: &str, dry_run: bool, yes: bool) -> Result<()> {
    let project = Project::load(&ctx.root, slug)?;
    let mut sessions = threads::SessionCache::new();
    let orphans = find_with_cache(ctx, &project, &mut sessions);
    if orphans.is_empty() {
        println!("nothing to clean in `{slug}`");
        return Ok(());
    }
    for orphan in &orphans {
        println!("{}", orphan.describe());
    }
    if dry_run {
        return Ok(());
    }
    if !yes {
        use std::io::{BufRead, IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            bail!("pass --yes to remove these (or --dry-run to only list them)");
        }
        print!("Remove all of this? [y/N] ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            println!("nothing was removed");
            return Ok(());
        }
    }
    let mut failed = 0;
    for orphan in &orphans {
        match remove(ctx, &project, orphan, &mut sessions) {
            Ok(()) => println!("removed: {}", orphan.describe()),
            Err(error) => {
                failed += 1;
                println!("kept: {} ({error:#})", orphan.describe());
            }
        }
    }
    println!("swept `{slug}`: {} removed, {failed} kept", orphans.len() - failed);
    Ok(())
}

/// Finds orphans across every project under `ctx.root`, returning only projects
/// that have at least one orphan.
pub fn find_all<'a>(ctx: &'a Ctx, sessions: &mut threads::SessionCache<'a>) -> Vec<(Project, Vec<Orphan>)> {
    let mut found = Vec::new();
    for slug in crate::project::list_slugs(&ctx.root) {
        let Ok(project) = Project::load(&ctx.root, &slug) else {
            continue;
        };
        let orphans = find_with_cache(ctx, &project, sessions);
        if !orphans.is_empty() {
            found.push((project, orphans));
        }
    }
    found
}

/// `sweep --all [--dry-run] [--yes]`.
pub fn run_all(ctx: &Ctx, dry_run: bool, yes: bool) -> Result<()> {
    let slugs = crate::project::list_slugs(&ctx.root);
    if slugs.is_empty() {
        println!("no projects found under {}", ctx.root.display());
        return Ok(());
    }
    let mut sessions = threads::SessionCache::new();
    let found = find_all(ctx, &mut sessions);
    if found.is_empty() {
        println!("nothing to clean across {} project(s)", slugs.len());
        return Ok(());
    }
    for (project, orphans) in &found {
        println!("[{}] ({} item(s)):", project.slug, orphans.len());
        for orphan in orphans {
            println!("  {}", orphan.describe());
        }
    }
    if dry_run {
        return Ok(());
    }
    if !yes {
        use std::io::{BufRead, IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            bail!("pass --yes to remove these (or --dry-run to only list them)");
        }
        print!("Remove all of this across {} project(s)? [y/N] ", found.len());
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            println!("nothing was removed");
            return Ok(());
        }
    }
    let mut total_removed = 0;
    let mut total_failed = 0;
    for (project, orphans) in &found {
        for orphan in orphans {
            match remove(ctx, project, orphan, &mut sessions) {
                Ok(()) => {
                    total_removed += 1;
                    println!("removed: [{}] {}", project.slug, orphan.describe());
                }
                Err(error) => {
                    total_failed += 1;
                    println!("kept: [{}] {} ({error:#})", project.slug, orphan.describe());
                }
            }
        }
    }
    println!("swept {} project(s): {total_removed} removed, {total_failed} kept", found.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_branch_still_found_after_state_prs_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();
        let project = crate::project::create(&root, "demo", vec![crate::project::Repo { path: repo_str.clone(), base: String::new() }]).unwrap();
        thread::allocate(&project, |t| {
            t.title = "Merged work".into();
            t.kind = thread::Kind::Worktree;
            t.repo = repo_str.clone();
            t.branch = "hp/demo/t-0001-merged".into();
            t.status = Status::Resolved;
            t.pr_state = "MERGED".into();
            t.pr_head_oid = "deadbeef1234567890".into();
        })
        .unwrap();

        // Simulate `State::prune_closed_threads`: state.prs has NO entry for t-0001.
        let mut state = crate::steps::State::default();
        state.prune_closed_threads(&std::collections::BTreeSet::new());
        crate::steps::save_state(&project, &state).unwrap();

        let runner = crate::runner::fake::FakeRunner::new();
        runner.on("worktree list --porcelain", crate::runner::fake::ok(""));
        runner.on("for-each-ref", crate::runner::fake::ok("hp/demo/t-0001-merged\n"));
        runner.on("rev-parse --verify --quiet refs/heads/hp/demo/t-0001-merged", crate::runner::fake::ok("deadbeef1234567890\n"));
        runner.on("hc ", crate::runner::fake::fail(1, "no herdr"));

        let env = crate::paths::Env::for_test(dir.path(), &[]);
        let ctx = Ctx {
            env: &env,
            root,
            config_dir: dir.path().join("cfg"),
            runner: &runner,
            detached_ticker: false,
        };
        let mut sessions = threads::SessionCache::new();
        let orphans = find_with_cache(&ctx, &project, &mut sessions);
        assert!(
            orphans.contains(&Orphan::Branch {
                repo: repo_str,
                branch: "hp/demo/t-0001-merged".into(),
            }),
            "expected merged-PR branch orphan after state.prs prune: {orphans:?}"
        );
    }

    #[test]
    fn porcelain_worktrees_are_parsed() {
        let text = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\nworktree /wt/x\nHEAD def\nbranch refs/heads/hp/demo/t-0001-x\n\nworktree /wt/detached\nHEAD 123\ndetached\n";
        assert_eq!(parse_worktrees(text), [("/repo".to_string(), "main".to_string()), ("/wt/x".into(), "hp/demo/t-0001-x".into())]);
    }

    #[test]
    fn sweep_finds_and_removes_stale_queued_brief_files() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let project = crate::project::create(&root, "demo", vec![]).unwrap();
        let stale = project.dir().join("threads/t-0001.brief.md");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "dead brief").unwrap();

        let env = crate::paths::Env::for_test(home.path(), &[]);
        let runner = crate::runner::fake::FakeRunner::new();
        let ctx = Ctx { env: &env, root, config_dir: home.path().join("cfg"), runner: &runner, detached_ticker: false };
        let mut sessions = threads::SessionCache::new();
        let orphans = find_with_cache(&ctx, &project, &mut sessions);
        assert!(orphans.iter().any(|o| matches!(o, Orphan::StaleBrief { path } if path == &stale)), "{orphans:?}");
        for orphan in &orphans {
            remove(&ctx, &project, orphan, &mut sessions).unwrap();
        }
        assert!(!stale.exists(), "stale .brief.md must be deleted by sweep");
    }
}
