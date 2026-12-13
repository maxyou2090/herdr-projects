//! `doctor`: what is installed, where things resolve, and whether it fits.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;

use crate::core::{self, Core};
use crate::paths::{self, Ctx, Env, SessionFlags};
use crate::project;
use crate::runner::{Cmd, Runner};

const TOOL_TIMEOUT: Duration = Duration::from_secs(10);

/// GitHub hosts of the `origin` remotes of this directory's repository and
/// of each project's local repositories, with one `owner/repo` on each.
fn github_hosts(root: &Path, runner: &dyn Runner) -> std::collections::BTreeMap<String, String> {
    let mut dirs: Vec<String> = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).into_iter().collect();
    for slug in project::list_slugs(root) {
        if let Ok((settings, _)) = project::Project::load(root, &slug).and_then(|p| p.read_project_md()) {
            dirs.extend(settings.repos.into_iter().map(|r| r.path));
        }
    }
    let mut hosts = std::collections::BTreeMap::new();
    for dir in dirs {
        let Ok(out) = runner.run(&Cmd::new("git", TOOL_TIMEOUT).args(["-C", &dir, "remote", "get-url", "origin"])) else {
            continue;
        };
        if let Some(remote) = out.success().then(|| crate::pr::parse_remote(&out.stdout)).flatten() {
            hosts.entry(remote.host).or_insert(remote.repo);
        }
    }
    hosts
}

/// Prints the report and returns whether every required check passed. With
/// `fix`, repairs what the binary owns: the `herdr-projects` link on `PATH`, priming files, `uploads/`, the
/// absolute binary path they carry, and the skill link for a configured harness. Never edits another plugin's entries.
pub fn run(ctx: &Ctx, session: &SessionFlags, fix: bool) -> Result<bool> {
    let (text, healthy) = report(ctx.env, &ctx.root, &ctx.config_dir, session, ctx.runner, fix);
    print!("{text}");
    Ok(healthy)
}

/// §5.4's promise for `doctor`: a pane that is alive but cannot be tied to its
/// lane — an `Ambiguous` pane, or a lane whose recorded pane is alive but no
/// rule recognizes it (`degraded`) — is reported with the command that fixes
/// it. Empty without a lane registry, so a pre-lane project's report is byte
/// for byte what it was.
fn lane_notes(project: &project::Project, agents: &[crate::core::Agent]) -> Vec<String> {
    if !crate::lanes::exists(project) {
        return Vec::new();
    }
    let view = crate::lanes::View {
        registry: crate::lanes::Registry::for_project(project),
        agents: agents.to_vec(),
        home: crate::lanes::project_home(project),
        slug: project.slug.clone(),
        this_pane: String::new(),
        reachable: true,
        counts: Default::default(),
    };
    let mut notes: Vec<String> = view
        .sightings()
        .iter()
        .filter_map(|sighting| match &sighting.resolution {
            crate::lanes::LaneResolution::Ambiguous { reason } => {
                Some(format!("pane {} is ambiguous: {reason}", sighting.pane_id))
            }
            _ => None,
        })
        .collect();
    for status in view.lane_statuses().iter().filter(|s| !s.orphan && !s.shown) {
        let name = view
            .registry
            .get(&status.lane_id)
            .map(|lane| if lane.label.is_empty() { lane.name.clone() } else { lane.label.clone() })
            .unwrap_or_default();
        let lane = if name.is_empty() { status.lane_id.clone() } else { format!("{} ({name})", status.lane_id) };
        notes.push(format!(
            "lane {lane} is alive in pane {} but unrecognized ({}); run `hp lane adopt {}` in it",
            status.pane_id.as_deref().unwrap_or(""),
            status.why,
            status.lane_id,
        ));
    }
    notes
}

const TASKS_COMPACT_WARN_BYTES: usize = 20 * 1024;
const MEMORY_WARN_BYTES: usize = 16 * 1024;
const MEMORY_FAIL_BYTES: usize = 45 * 1024;
const MEMORY_TOPICS_WARN_BYTES: usize = 128 * 1024;

fn tasks_size_line(project: &project::Project) -> Option<(Option<bool>, String)> {
    let text = crate::tasks::read(&project.dir());
    let compact_bytes = crate::tasks::compact(&text).len();
    if compact_bytes > TASKS_COMPACT_WARN_BYTES {
        Some((
            None,
            format!(
                "TASKS.md compact digest is {:.1} KB (over 20 KB); consider archiving completed or stale tasks",
                compact_bytes as f64 / 1024.0
            ),
        ))
    } else {
        None
    }
}

fn memory_size_line(project: &project::Project) -> Option<(Option<bool>, String)> {
    let stats = project::memory_stats(project);
    let summary = format!(
        "MEMORY.md {} bytes ({:.1} KB), {} topic file(s) ({} bytes, {:.1} KB)",
        stats.index_bytes,
        stats.index_bytes as f64 / 1024.0,
        stats.topic_files,
        stats.topic_bytes,
        stats.topic_bytes as f64 / 1024.0,
    );
    if stats.index_bytes > MEMORY_FAIL_BYTES {
        Some((
            Some(false),
            format!("{summary}; MEMORY.md is over 45 KB limit — trim or archive index entries"),
        ))
    } else if stats.index_bytes > MEMORY_WARN_BYTES && stats.topic_bytes > MEMORY_TOPICS_WARN_BYTES {
        Some((
            None,
            format!("{summary}; MEMORY.md is over 16 KB and memory/ is over 128 KB — consider trimming or archiving"),
        ))
    } else if stats.index_bytes > MEMORY_WARN_BYTES {
        Some((
            None,
            format!("{summary}; MEMORY.md is over 16 KB — consider trimming summaries to keep context lean"),
        ))
    } else if stats.topic_bytes > MEMORY_TOPICS_WARN_BYTES {
        Some((
            None,
            format!("{summary}; memory/ is over 128 KB — consider archiving stale topic files"),
        ))
    } else {
        None
    }
}

/// `tasks <slug>`: the blank lines that `hp task add`, `move` and `delete`
/// leave behind, since they only ever move whole task blocks. Read only and a
/// hint, never a failure: the file still parses, and only `hp task tidy` may
/// change it. Pruning is off here: an empty `## Backlog` is the skeleton `hp
/// task add` writes, so reporting it would warn on every fresh project (and
/// `tidy` would then delete what `add` puts back).
fn tasks_line(project: &project::Project) -> (Option<bool>, String) {
    let findings = crate::tasks::untidiness(&crate::tasks::read(&project.dir()), false);
    if findings.is_empty() {
        return (Some(true), "TASKS.md is tidy".into());
    }
    let shown: Vec<String> = findings.iter().take(2).map(crate::tasks::Finding::summary).collect();
    let more = if findings.len() > 2 { format!(" (and {} more)", findings.len() - 2) } else { String::new() };
    (None, format!("{}{more}; `hp task tidy {}` cleans them", shown.join("; "), project.slug))
}

/// How long `doctor --fix` waits for the ticker it just loaded to take the lock.
const AGENT_WAIT: Duration = Duration::from_secs(10);

/// `ticker agent`: the LaunchAgent that starts the ticker after a reboot and
/// after any exit, and the loop it is supposed to be starting. `None` where this
/// machine has no LaunchAgents, so `doctor` there prints exactly what it printed
/// before.
///
/// `Some((None, …))` is the warning the 2026-11-17 accident asks for: the ticker
/// may be running right now, but nothing will start it again — or launchd has
/// the plist and never loaded it, which is the state the second disappearance
/// left behind (`launchctl print` empty while the file sat on disk). `fix`
/// rewrites and loads the plist, and checks that a process really took the
/// lock rather than trusting `launchctl bootstrap` alone. It never unloads a
/// job a running ticker holds (2026-11-19: that SIGTERM cost seven hours), so
/// where the job is not loaded it says so instead of killing the loop.
fn ticker_agent_line(env: &Env, root: &Path, runner: &dyn Runner, fix: bool, running: bool) -> Option<(Option<bool>, String)> {
    let binary = paths::binary().ok()?;
    let state = crate::ticker::agent_state(&env.home, &binary, root, runner)?;
    let path = state.path.display();
    if fix && !(state.installed && state.current && state.loaded && running) {
        return Some(match crate::ticker::reload_agent(&env.home, &binary, root, runner) {
            Ok(report) if report.kept_running => {
                let what = if report.wrote_plist { format!("wrote {path}") } else { format!("{path} is written") };
                (
                    Some(true),
                    format!("{what}; the ticker that is running was left alone, so launchd has no job for it until it next starts one — `hp ticker start` after it stops"),
                )
            }
            Ok(_) => {
                let loaded = crate::ticker::agent_state(&env.home, &binary, root, runner).is_some_and(|after| after.installed && after.current && after.loaded);
                let started = running || crate::ticker::wait_for_ticker(root, AGENT_WAIT);
                match (loaded, started) {
                    (true, true) => (Some(true), format!("fixed: {path} is written (KeepAlive is unconditional), loaded, and a ticker holds the lock")),
                    (true, false) => (
                        Some(false),
                        format!("reloaded {path}, but no ticker took the lock within {}s; read {}", AGENT_WAIT.as_secs(), root.join(".ticker.log").display()),
                    ),
                    (false, _) => (Some(false), format!("wrote {path} but launchd did not load it; run `hp ticker start`")),
                }
            }
            Err(error) => (Some(false), format!("could not install {path}: {error:#}")),
        });
    }
    if !state.installed {
        // Between the two labels: this root still runs under the shared
        // `dev.hp.ticker` job, which keeps the ticker alive exactly as the
        // derived one would. Not a warning, and named, because `ticker stop`
        // and `ticker start` is what moves it (t-0083).
        if let Some(legacy) = &state.legacy {
            return Some((
                state.loaded.then_some(true),
                if state.loaded {
                    format!(
                        "{path} is not written yet; this root still runs under the old shared LaunchAgent {}, and `hp ticker stop && hp ticker start` moves it to the label `{}`",
                        legacy.display(),
                        crate::ticker::agent_label(root)
                    )
                } else {
                    format!(
                        "{} is this root's old shared LaunchAgent but launchd has not loaded it, and {path} is not written; run `hp ticker stop && hp ticker start`",
                        legacy.display()
                    )
                },
            ));
        }
        return Some((
            None,
            format!(
                "no LaunchAgent at {path}: the ticker dies with its terminal and is not started after a reboot; run `hp ticker start` (or `hp doctor --fix`), which writes the plist and loads it"
            ),
        ));
    }
    if !state.current {
        return Some((
            None,
            format!(
                "{path} is out of date (not the plist this binary writes: an older one can run the loop in launchd's throttled background policy); run `hp doctor --fix` (or `hp ticker start`), which rewrites the plist and loads it again"
            ),
        ));
    }
    if !state.loaded {
        return Some((
            None,
            format!(
                "{path} is written (label `{}`) but launchd has not loaded it, so nothing starts the ticker; run `hp doctor --fix` or `hp ticker start` to load it (`launchctl bootstrap gui/<uid> {path}`)",
                crate::ticker::agent_label(root)
            ),
        ));
    }
    Some((Some(true), format!("{path} is written (KeepAlive is unconditional) and loaded")))
}

/// The whole report, as text, and whether every required check passed.
fn report(
    env: &Env,
    root: &Path,
    config_dir: &Path,
    session: &SessionFlags,
    runner: &dyn Runner,
    fix: bool,
) -> (String, bool) {
    let mut out = String::new();
    let mut healthy = true;
    let mut check = |out: &mut String, ok: Option<bool>, label: &str, detail: String| {
        let mark = match ok {
            Some(true) => "ok  ",
            Some(false) => {
                healthy = false;
                "FAIL"
            }
            None => "warn",
        };
        let _ = writeln!(out, "[{mark}] {label}: {detail}");
    };

    let binary = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|e| format!("unknown ({e})"));
    let _ = writeln!(out, "binary:     {binary}");
    let _ = writeln!(out, "version:    {}", crate::VERSION);
    let _ = writeln!(out, "root:       {}", root.display());
    let _ = writeln!(out, "config dir: {}", config_dir.display());
    // Which LaunchAgent belongs to this root: the label is derived from the
    // canonical root (t-0083), so naming both halves here is what lets a
    // person tell two roots' jobs apart — the real root's and a scratch
    // root's (`scripts/dev-hp`) now have one each.
    if cfg!(target_os = "macos") {
        let _ = writeln!(
            out,
            "ticker:     label {}, plist {}",
            crate::ticker::agent_label(root),
            crate::ticker::agent_path(&env.home, root).display()
        );
    }
    let _ = writeln!(out);

    let app = env.herdr_app_bin();
    if crate::app::running(runner) {
        check(&mut out, Some(true), "app", format!("{app}: this project's terminals are shown in its spaces and tabs"));
    } else {
        check(&mut out, None, "app", format!("{app} is not running: terminals start in core and are reached with `hc attach`"));
    }

    let bin = env.hc_bin();
    match core::version(&bin, runner) {
        Ok(version) if version >= core::MIN_VERSION => {
            check(&mut out, Some(true), "herdr", format!("{version} ({bin})"))
        }
        Ok(version) => check(
            &mut out,
            Some(false),
            "herdr",
            format!("{version} ({bin}); {} or later is required", core::MIN_VERSION),
        ),
        Err(error) => check(&mut out, Some(false), "herdr", format!("{error:#}")),
    }

    {
        let binary = paths::binary().unwrap_or_default();
        let path_var = crate::USER_PATH.get().map(String::as_str).or(env.var("PATH")).unwrap_or("");
        let (ok, detail) = crate::command_link::check(env, &binary, path_var, fix);
        check(&mut out, ok, "command", detail);
    }

    {
        let drift = crate::skill::check_drift();
        if drift.is_empty() {
            check(&mut out, Some(true), "skill", "COORDINATOR.md matches CLI".into());
        } else {
            let preview: Vec<&str> = drift.iter().take(3).map(String::as_str).collect();
            let more = if drift.len() > 3 { format!(" (+{} more)", drift.len() - 3) } else { String::new() };
            check(
                &mut out,
                None,
                "skill",
                format!(
                    "COORDINATOR.md is missing {} CLI item(s): {}{more}; run `hp skill --check`",
                    drift.len(),
                    preview.join(", ")
                ),
            );
        }
    }

    match paths::resolve_session(session, env) {
        Ok(found) => {
            let reachable = Core::new(&bin, &found.socket, runner).reachable();
            // Never print an empty name: the default core is a real session, it
            // just has no `HC_SESSION` to be named by.
            let (label, origin) = match found.name.as_deref() {
                Some(name) => (name.to_string(), "named session"),
                None => ("default".to_string(), "the default core; --session or HC_SESSION names another"),
            };
            check(
                &mut out,
                if reachable { Some(true) } else { None },
                "session",
                format!(
                    "{label} ({origin}){}",
                    if reachable { "" } else { "; not reachable" }
                ),
            );
        }
        Err(error) => check(&mut out, Some(false), "session", format!("{error:#}")),
    }

    for (tool, args, required) in [
        ("git", vec!["--version"], true),
        ("rsync", vec!["--version"], false),
        ("gh", vec!["--version"], false),
    ] {
        let result = runner.run(&Cmd::new(tool, TOOL_TIMEOUT).args(args));
        match result {
            Ok(o) if o.success() => {
                let text = if o.stdout.trim().is_empty() { &o.stderr } else { &o.stdout };
                let line = text.lines().next().unwrap_or("").trim().to_string();
                check(&mut out, Some(true), tool, line);
            }
            Ok(o) => check(&mut out, required.then_some(false), tool, o.error_text()),
            Err(error) => check(&mut out, required.then_some(false), tool, format!("{error:#}")),
        }
    }
    // `gh` per GitHub host the repositories use: the one in this directory
    // and each project's local ones. Off `github.com` the check runs as the
    // pull request follow-up does, with `GH_HOST` set.
    let hosts = github_hosts(root, runner);
    if hosts.is_empty() || hosts.contains_key("github.com") {
        match runner.run(&Cmd::new("gh", TOOL_TIMEOUT).args(["auth", "status"])) {
            Ok(o) if o.success() => check(&mut out, Some(true), "gh auth", "logged in".into()),
            Ok(o) => check(
                &mut out,
                None,
                "gh auth",
                format!(
                    "{}; pull request follow-up will not work",
                    o.error_text().lines().next().unwrap_or("not logged in")
                ),
            ),
            Err(_) => check(&mut out, None, "gh auth", "gh is not installed".into()),
        }
    }
    for (host, repo) in hosts.iter().filter(|(host, _)| host.as_str() != "github.com") {
        let label = format!("github {host}");
        let result = runner.run(&crate::pr::gh(host).args(["api", "user", "--jq", ".login"]));
        match result {
            Ok(o) if o.success() => check(&mut out, Some(true), &label, format!("reachable as {} (GH_HOST={host}, used for {repo})", crate::pr::sanitize(o.stdout.trim()))),
            Ok(o) => check(
                &mut out,
                None,
                &label,
                format!(
                    "gh cannot reach {host} ({}); pull requests of {repo} are not followed. Try `GH_HOST={host} gh auth status`",
                    o.error_text().lines().next().unwrap_or("failed")
                ),
            ),
            Err(error) => check(&mut out, None, &label, format!("gh cannot reach {host} ({error:#}); pull requests of {repo} are not followed")),
        }
    }

    if root.is_dir() {
        let count = project::list_slugs(root).len();
        check(&mut out, Some(true), "root", format!("{count} project(s)"));
    } else {
        check(
            &mut out,
            None,
            "root",
            "does not exist yet; `new` creates it".into(),
        );
    }

    let running = match crate::ticker::lock_state(root) {
        crate::ticker::LockState::Free => {
            check(
                &mut out,
                None,
                "ticker",
                "not running; run `hp ticker start` (it installs the LaunchAgent and starts the loop)".into(),
            );
            false
        }
        crate::ticker::LockState::Held(info) => {
            check(
                &mut out,
                Some(true),
                "ticker",
                format!(
                    "running, version {} (this binary: {}), root {}",
                    info.version,
                    crate::VERSION,
                    info.root
                ),
            );
            true
        }
    };

    // A running ticker is not enough: without a loaded LaunchAgent it dies with
    // its terminal and nothing starts it again (2026-11-17: the loop vanished
    // with no stop line as well). Worth a warning even while it runs.
    if let Some((ok, detail)) = ticker_agent_line(env, root, runner, fix, running) {
        check(&mut out, ok, "ticker agent", detail);
    }

    // How long a round takes, which is the one number that says whether the loop
    // keeps up with its own 5 seconds: a slow round pushes every start, brief
    // and nudge to the next one. A warning, never a failure — the ticker still
    // works, and the line itself names the stages the last round spent most of
    // its time in (`round_stages` in the root's `.state/ticker.json`, recorded
    // every round; `HP_TICK_TIMINGS=1` is the per-project breakdown).
    {
        let (health, detail) = crate::ticker::round_line(root);
        let ok = match health {
            crate::ticker::RoundHealth::Slow => None,
            crate::ticker::RoundHealth::NoData | crate::ticker::RoundHealth::Fine => Some(true),
        };
        check(&mut out, ok, "ticker round", detail);
    }

    // Every project's priming files, and the binary path they carry: a
    // `plugin link` from another checkout or a moved plugin root breaks them
    // silently, and `--fix` rewrites them.
    let prefix = crate::coordinator::current_prefix(root).unwrap_or_default();
    let slugs = project::list_slugs(root);
    for slug in &slugs {
        let Ok(project) = project::Project::load(root, slug) else {
            continue;
        };
        let label = format!("files {slug}");
        let problems = project::priming_problems(&project, &prefix);
        if problems.is_empty() {
            check(&mut out, Some(true), &label, "AGENTS.md, CLAUDE.md link and uploads/ are in place".into());
        } else if fix {
            match project::write_priming(&project, &prefix, "doctor-fix") {
                Ok(()) => check(&mut out, Some(true), &label, format!("fixed: {}", problems.join("; "))),
                Err(error) => check(&mut out, Some(false), &label, format!("could not fix ({error:#}): {}", problems.join("; "))),
            }
        } else {
            check(&mut out, None, &label, format!("{}; `doctor --fix` repairs this", problems.join("; ")));
        }
        let (mark, detail) = tasks_line(&project);
        check(&mut out, mark, &format!("tasks {slug}"), detail);
        if let Some((mark, detail)) = tasks_size_line(&project) {
            check(&mut out, mark, &format!("tasks size {slug}"), detail);
        }
        if let Some((mark, detail)) = memory_size_line(&project) {
            check(&mut out, mark, &format!("memory {slug}"), detail);
        }
        if let Some((mark, detail)) = lanes_registry_line(&project, fix) {
            check(&mut out, mark, &format!("lanes {slug}"), detail);
        }
        // The routine journal is append-only and never rotated: a hint, never a
        // failure, once it is long enough that a person may want to clean it.
        if let Some(lines) = crate::routine::journal_lines(&project).filter(|lines| *lines > 2000) {
            check(&mut out, None, &format!("journal {slug}"), format!("routine-journal.log has {lines} lines; it is never rotated, so delete it once the history is no longer needed"));
        }
        for other in &slugs {
            if other > slug && crate::names::collide(slug, other) {
                check(&mut out, Some(false), &format!("names {slug}"), format!("its agent names collide with `{other}` after truncation to 32 characters; rename one project"));
            }
        }
    }

    // Profiles: config.toml loads, and each project's defaults exist and are
    // allowed, or its threads and coordinator do not start.
    match crate::profiles::load(config_dir) {
        Err(error) => check(&mut out, Some(false), "profiles", format!("{error:#}")),
        Ok(config) => {
            let detected = crate::profiles::detect(env);
            check(&mut out, Some(true), "profiles", format!("{} of yours; built-ins (installed and signed in): {}", config.profiles.len(), if detected.is_empty() { "none".to_string() } else { detected.join(", ") }));
            for slug in &slugs {
                let Ok(project) = project::Project::load(root, slug) else {
                    continue;
                };
                let (Ok((settings, _)), Ok(safety)) = (project.read_project_md(), project.safety(config_dir)) else {
                    continue;
                };
                let mut coordinator_kind = None;
                for role in [crate::profiles::Role::Thread, crate::profiles::Role::Coordinator] {
                    match crate::profiles::resolve(&config, &safety, &settings, role, None, slug) {
                        Ok(resolved) if role == crate::profiles::Role::Coordinator => {
                            coordinator_kind = Some(resolved.agent().to_string());
                        }
                        Ok(_) => {}
                        Err(error) => {
                            check(&mut out, Some(false), &format!("profiles {slug}"), format!("{} {error:#}", role.default_key()));
                        }
                    }
                }
                if let Some((mark, detail)) = stale_sessions_line(&project, &config, coordinator_kind.as_deref(), fix) {
                    check(&mut out, mark, &format!("sessions {slug}"), detail);
                }
            }
        }
    }

    // Orphans, as `sweep --dry-run` would list them, sharing one SessionCache
    // across `sweep::find_with_cache` and the per-project health checks below.
    let ctx = Ctx { env, root: root.to_path_buf(), config_dir: config_dir.to_path_buf(), runner, detached_ticker: false };
    let mut sessions = crate::threads::SessionCache::new();
    for slug in &slugs {
        let Ok(project) = project::Project::load(root, slug) else {
            continue;
        };
        let orphans = crate::sweep::find_with_cache(&ctx, &project, &mut sessions);
        if !orphans.is_empty() {
            let list: Vec<String> = orphans.iter().map(|o| o.describe()).collect();
            check(&mut out, None, &format!("sweep {slug}"), format!("{}; `sweep {slug}` removes them", list.join("; ")));
        }
    }

    // What the window draws, read once: a coordinator's Space and tab names are
    // the app's to set, and a name that never landed is silent otherwise
    // (t-0051). The ticker renames both on every tick, so this warns rather
    // than fails.
    let app_view = crate::app::running(runner).then(|| crate::app::ls(runner)).flatten();

    for slug in &slugs {
        let Ok(project) = project::Project::load(root, slug) else {
            continue;
        };
        let label = format!("project {slug}");
        let none = format!("no coordinator running (start any agent in {}, or `open {slug}`)", project.dir().display());
        // With no usable record, the agents the ticker would discover: the
        // ones working in the project folder in this session.
        let (record, mut notes) = match project.coordinator() {
            Some(record) if sessions.for_socket(&ctx, &record.socket).is_some() => (Some(record), Vec::new()),
            Some(record) => (None, vec![format!("recorded session `{}` no longer runs", record.socket)]),
            None => (None, Vec::new()),
        };
        let socket = match (&record, paths::resolve_session(session, env)) {
            (Some(record), _) => record.socket.clone(),
            (None, Ok(found)) => found.socket,
            (None, Err(_)) => {
                notes.push(none);
                check(&mut out, Some(true), &label, notes.join("; "));
                continue;
            }
        };
        match sessions.for_socket(&ctx, &socket) {
            Some(view) => {
                let herdr = &view.herdr;
                let panes = &view.panes;
                let agents = &view.agents;
                let dir = project.canonical_dir().to_string_lossy().into_owned();
                let coordinators = coordinator_rows(&project, record.as_ref(), agents, &dir);
                if let Some(record) = &record {
                    let workspace = crate::coordinator::workspace_open(record, panes);
                    notes.push(format!("socket {}; workspace {} {}", record.socket, record.workspace_id, if workspace { "open" } else { "closed" }));
                }
                if coordinators.is_empty() {
                    // Why it is empty matters: a coordinator whose terminal core
                    // reaped is invisible to every list, and the difference
                    // between "you closed the tab" and "the ticker can never
                    // prompt it again" is the whole 2026-11-18 incident.
                    if let Some(record) = &record
                        && !record.pane_id.is_empty()
                        && let fate = crate::coordinator::fate(herdr, &project, record, agents, &crate::lanes::default_lane_id(&project))
                        && !matches!(fate, crate::coordinator::Fate::Running)
                    {
                        let detail = match &fate {
                            // Named pane and named missing labels on purpose: "no
                            // coordinator running" sends a person to `open`, which
                            // would start a second coordinator beside this live one.
                            crate::coordinator::Fate::Unlabeled { .. } => format!(
                                "pane {} belongs to `{slug}` and its program reports a status, but it carries no `hp_agent`/`hp_kind`, so it does not count as an agent anywhere in hp. The ticker writes both labels on its next tick (about 5 seconds); do not `open` a second coordinator before that",
                                record.pane_id
                            ),
                            crate::coordinator::Fate::Lost { detail } => format!(
                                "{detail}; the ticker holds its inbox items instead of prompting, so `open {slug}` is the fix (its records are not rewritten here)"
                            ),
                            crate::coordinator::Fate::Moved(agent) => format!(
                                "its agent is running in pane {} while the record still names {}; the ticker follows it on its next tick",
                                agent.pane_id, record.pane_id
                            ),
                            crate::coordinator::Fate::Running => String::new(),
                        };
                        notes.push(detail);
                    }
                    notes.push(none);
                } else {
                    notes.push(format!("coordinator: {}", coordinators.join(", ")));
                    if record.is_none() {
                        notes.push("the ticker records it on its next tick".into());
                    }
                }
                check(
                    &mut out,
                    if coordinators.is_empty() && record.is_some() { None } else { Some(true) },
                    &label,
                    notes.join("; "),
                );
                for (status, note) in sync_coordinator_names(herdr, &project, app_view.as_ref(), record.as_ref(), fix, runner) {
                    check(&mut out, status, &format!("names {slug}"), note);
                }
                // §5.4: a lane pane that is alive but unrecognizable is a
                // warning, never a FAIL — the project still works, but the
                // alternative is the silent stall this line exists to end.
                for note in lane_notes(&project, agents) {
                    check(&mut out, None, &format!("lanes {slug}"), note);
                }
            }
            None => check(&mut out, None, &label, format!("session at {socket} unreachable")),
        }
    }

    // Scheduled routines whose last due run did nothing: no coordinator ran.
    for slug in &slugs {
        let Ok(project) = project::Project::load(root, slug) else {
            continue;
        };
        let states = crate::steps::load_state(&project).routines;
        let now = jiff::Zoned::now();
        let skipped = routine_no_coordinator_notes(&project, &states, &now);
        if !skipped.is_empty() {
            check(&mut out, None, &format!("routines {slug}"), format!("{}; routines run only while a coordinator runs", skipped.join("; ")));
        }
    }

    (out, healthy)
}

fn routine_no_coordinator_notes(project: &project::Project, states: &crate::routine::States, now: &jiff::Zoned) -> Vec<String> {
    let mut skipped = Vec::new();
    for r in crate::routine::load_all(project).0.iter().filter(|r| r.enabled) {
        for (lane, state) in crate::routine::matching_states(r, states) {
            if state.no_coordinator > 0 {
                let composite = states.contains_key(&format!("{}:{lane}", r.name));
                let label = if r.lane.as_deref() == Some(crate::routine::ALL_OPEN_LANES) || composite {
                    format!("{} ({lane})", r.name)
                } else {
                    r.name.clone()
                };
                skipped.push(format!("{label}: {}", crate::routine::when_text(r, Some(state), now)));
            }
        }
    }
    skipped
}

/// A recorded session id that cannot belong to the harness configured for its
/// lane or coordinator record — for example a leftover `pi` UUIDv7 or `hp-*`
/// minted id after switching a lane to `agy`.
fn stale_session_reason(session: &str, session_kind: &str, target_kind: &str) -> Option<String> {
    if session.is_empty() || target_kind.is_empty() {
        return None;
    }
    let session_kind = crate::agents::canonical_kind(session_kind);
    let target_kind = crate::agents::canonical_kind(target_kind);
    if !session_kind.is_empty() && session_kind != target_kind {
        return Some(format!("session `{session}` belongs to `{session_kind}`, not `{target_kind}`"));
    }
    if target_kind == "agy" && !crate::agents::is_agy_session_id(session) {
        return Some(format!("session `{session}` is not a valid agy UUIDv4"));
    }
    None
}

fn profile_kind(config: &crate::profiles::Config, profile_name: &str) -> Option<String> {
    if profile_name.is_empty() {
        return None;
    }
    config
        .get(profile_name)
        .map(|profile| crate::agents::canonical_kind(profile.agent()).to_string())
        .or_else(|| {
            let kind = crate::agents::canonical_kind(profile_name);
            crate::agents::is_kind(kind).then(|| kind.to_string())
        })
}

fn lanes_registry_line(project: &project::Project, fix: bool) -> Option<(Option<bool>, String)> {
    if crate::lanes::exists(project) {
        if crate::lanes::Registry::load(project).is_none() {
            return Some((Some(false), ".state/lanes.json is unreadable; fix or remove it before running `open`".into()));
        }
        return None;
    }
    if !fix {
        return Some((None, "no .state/lanes.json; `doctor --fix` initializes default lane c-1".into()));
    }
    match crate::lanes::Registry::ensure_written(project) {
        Ok(true) => Some((Some(true), "fixed: initialized .state/lanes.json with default lane c-1".into())),
        Ok(false) => None,
        Err(error) => Some((Some(false), format!("could not initialize .state/lanes.json ({error:#})"))),
    }
}

fn stale_sessions_line(
    project: &project::Project,
    config: &crate::profiles::Config,
    default_kind: Option<&str>,
    fix: bool,
) -> Option<(Option<bool>, String)> {
    let mut problems: Vec<String> = Vec::new();
    if let Some(registry) = crate::lanes::Registry::load(project) {
        for lane in &registry.lanes {
            let target = profile_kind(config, &lane.profile).or_else(|| default_kind.map(str::to_string));
            if let Some(kind) = target.as_deref()
                && let Some(reason) = stale_session_reason(&lane.agent_session, &lane.agent_session_kind, kind)
            {
                problems.push(format!("lane `{}`: {reason}", lane.id));
            }
        }
    }
    if let Some(record) = project::read_json::<project::Coordinator>(&project.state_dir().join("coordinator.json")) {
        let target = profile_kind(config, &record.profile)
            .or_else(|| (!record.agent.is_empty()).then(|| crate::agents::canonical_kind(&record.agent).to_string()))
            .or_else(|| default_kind.map(str::to_string));
        if let Some(kind) = target.as_deref()
            && let Some(reason) = stale_session_reason(&record.agent_session, &record.agent_session_kind, kind)
        {
            problems.push(format!("coordinator.json: {reason}"));
        }
    }
    if problems.is_empty() {
        return None;
    }
    if !fix {
        return Some((None, format!("{}; `doctor --fix` clears stale session ids", problems.join("; "))));
    }
    // Re-read and re-verify both files under a single project lock so a valid
    // session id refreshed by the ticker after the initial check is never
    // clobbered, and `lanes.json` and `coordinator.json` stay in sync.
    let _lock = match project.lock() {
        Ok(lock) => lock,
        Err(error) => {
            return Some((Some(false), format!("could not lock project to clear stale sessions ({error:#}): {}", problems.join("; "))));
        }
    };
    let mut cleared: Vec<String> = Vec::new();
    if let Some(mut registry) = crate::lanes::Registry::load(project) {
        let mut changed = false;
        for lane in &mut registry.lanes {
            let target = profile_kind(config, &lane.profile).or_else(|| default_kind.map(str::to_string));
            if let Some(kind) = target.as_deref()
                && let Some(reason) = stale_session_reason(&lane.agent_session, &lane.agent_session_kind, kind)
            {
                cleared.push(format!("lane `{}`: {reason}", lane.id));
                lane.agent_session.clear();
                lane.agent_session_kind.clear();
                changed = true;
            }
        }
        if changed && let Err(error) = registry.save(project) {
            return Some((Some(false), format!("could not clear stale lane sessions ({error:#}): {}", cleared.join("; "))));
        }
    }
    let coord_path = project.state_dir().join("coordinator.json");
    if let Some(record) = project::read_json::<project::Coordinator>(&coord_path) {
        let target = profile_kind(config, &record.profile)
            .or_else(|| (!record.agent.is_empty()).then(|| crate::agents::canonical_kind(&record.agent).to_string()))
            .or_else(|| default_kind.map(str::to_string));
        if let Some(kind) = target.as_deref()
            && let Some(reason) = stale_session_reason(&record.agent_session, &record.agent_session_kind, kind)
        {
            if let Err(error) = project.update_coordinator_locked(|current| {
                current.agent_session.clear();
                current.agent_session_kind.clear();
            }) {
                return Some((Some(false), format!("could not clear stale coordinator session ({error:#}): {reason}")));
            }
            cleared.push(format!("coordinator.json: {reason}"));
        }
    }
    if cleared.is_empty() {
        return None;
    }
    Some((Some(true), format!("fixed: cleared stale session ids ({})", cleared.join("; "))))
}

/// The coordinators of one project, as its `project <slug>` line names them:
/// the lane resolver's answer first (token, record + session, folder), then a
/// hand-started agent working in the project folder that claims no other
/// project.
///
/// **Not** the folder alone. A coordinator's shell sits wherever it last `cd`-ed
/// to: law's pane t5h has a shell in rexa's folder while the pane says
/// `hp_project=law`, and judging by the folder put law's coordinator in rexa's
/// row and left law's own row saying "no coordinator running" — two lies from
/// one line, each pointing at the wrong fix (2026-11-18, t-0053). A pane whose
/// `hp_project` names another project is that project's, whatever its shell's
/// directory says; the folder stays only as the weakest signal, for an agent hp
/// never labelled at all.
fn coordinator_rows(project: &project::Project, record: Option<&project::Coordinator>, agents: &[crate::core::Agent], dir: &str) -> Vec<String> {
    let identity = crate::lanes::classify_all(project, &record.cloned().unwrap_or_default(), agents);
    agents
        .iter()
        .zip(&identity)
        .filter(|(agent, resolution)| resolution.counts_as_coordinator() || (agent.works_in(dir) && crate::lanes::ours(agent, &project.slug)))
        .map(|(agent, _)| {
            if agent.name.starts_with("hpc-") {
                format!("{} ({})", agent.pane_id, agent.agent)
            } else {
                format!("{} ({}, started by hand)", agent.pane_id, agent.agent)
            }
        })
        .collect()
}

fn coordinator_panes_with_lanes(
    project: &project::Project,
    record: Option<&project::Coordinator>,
) -> std::collections::BTreeMap<String, Option<String>> {
    let mut panes = std::collections::BTreeMap::new();
    if let Some(registry) = crate::lanes::Registry::load(project) {
        for lane in registry.open_lanes().into_iter().filter(|lane| !lane.pane_id.is_empty()) {
            panes.insert(lane.pane_id.clone(), Some(lane.id.clone()));
        }
        if let Some(record) = record
            && !record.pane_id.is_empty()
        {
            panes.entry(record.pane_id.clone()).or_insert_with(|| registry.default_lane().map(|lane| lane.id.clone()));
        }
    } else if let Some(record) = record
        && !record.pane_id.is_empty()
    {
        panes.insert(record.pane_id.clone(), None);
    }
    panes
}

fn coordinator_name_issue(
    project: &project::Project,
    pane: &str,
    address: &str,
    space: &str,
    tab: &str,
    current_tab_label: &str,
    label: &str,
    tab_label: &str,
    view: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(view) = view {
        if space.is_empty() || tab.is_empty() {
            return Some(format!(
                "coordinator {pane} carries no `hp_ws`/`hp_tab` and the app knows no Space for it; `open {}` names it",
                project.slug
            ));
        }
        match crate::app::shown_in(view, space, address) {
            Some(shown) if shown.space == label && shown.tab_name == tab_label && current_tab_label == tab_label => None,
            Some(shown) if shown.space == label && shown.tab_name == tab_label => Some(format!(
                "coordinator {pane} carries `hp_tab_label` `{current_tab_label}`, not `{tab_label}`; `doctor --fix` or `open {}` updates it (the ticker does it every tick too)",
                project.slug
            )),
            Some(shown) => Some(format!(
                "coordinator {pane} sits in the app's Space `{}` tab `{}`, not `{label}` / `{tab_label}`; `open {}` renames both (the ticker does it every tick too)",
                shown.space, shown.tab_name, project.slug
            )),
            None => Some(format!(
                "the app does not show coordinator {pane} ({address}) in Space {space}; `open {}` puts its Space and tab names on it",
                project.slug
            )),
        }
    } else if current_tab_label != tab_label {
        Some(format!(
            "coordinator {pane} carries `hp_tab_label` `{current_tab_label}`, not `{tab_label}`; `doctor --fix` or `open {}` updates it (the ticker does it every tick too)",
            project.slug
        ))
    } else {
        None
    }
}

/// Checks (and with `fix`, refreshes) every live coordinator's Space name,
/// `hp_tab_label`, and herdr app tab title against the lane handle alone (the
/// default line's id `c-1`, a person-named lane's word, an automatic lane's
/// `coordinator<N>` — never the project's display name, t-0235).
fn sync_coordinator_names(
    herdr: &Core,
    project: &project::Project,
    view: Option<&serde_json::Value>,
    record: Option<&project::Coordinator>,
    fix: bool,
    runner: &dyn Runner,
) -> Vec<(Option<bool>, String)> {
    let label = project.display_name();
    let mut out = Vec::new();
    for (pane, lane_id) in coordinator_panes_with_lanes(project, record) {
        let tab_label = crate::labels::coordinator_tab_label(project, lane_id.as_deref());
        let (Ok((space, tab)), Ok(pane_info)) = (herdr.locate(&pane), herdr.pane_get(&pane)) else {
            continue;
        };
        let address = pane_info.terminal_id;
        let current_tab_label = pane_info.tokens.get(crate::core::L_TAB_LABEL).map(String::as_str).unwrap_or("");
        let Some(issue) = coordinator_name_issue(project, &pane, &address, &space, &tab, current_tab_label, &label, &tab_label, view) else {
            continue;
        };
        if !fix {
            out.push((None, issue));
            continue;
        }
        crate::coordinator::keep_names_for_lane(herdr, project, &pane, lane_id.as_deref());
        let refreshed_view = view.and_then(|_| crate::app::ls(runner));
        let (new_space, new_tab) = herdr.locate(&pane).unwrap_or((space, tab));
        let new_tab_label = herdr
            .pane_get(&pane)
            .ok()
            .and_then(|p| p.tokens.get(crate::core::L_TAB_LABEL).cloned())
            .unwrap_or_default();
        match coordinator_name_issue(
            project,
            &pane,
            &address,
            &new_space,
            &new_tab,
            &new_tab_label,
            &label,
            &tab_label,
            refreshed_view.as_ref().or(view),
        ) {
            None => out.push((Some(true), format!("fixed: coordinator {pane} named `{label}` / `{tab_label}`"))),
            Some(still) => out.push((None, still)),
        }
    }
    out
}

/// The app's names against the ones a coordinator's Space and tab must show.
/// `Core::name_place` (run by `open` and by the ticker every tick) is what
/// makes them match, so a line here means the rename keeps failing, or the
/// terminal is not in the window at all — a warning with the command that
/// redoes it, never a FAIL.
#[cfg(test)]
fn coordinator_name_notes(
    herdr: &Core,
    project: &project::Project,
    view: &serde_json::Value,
    record: Option<&project::Coordinator>,
) -> Vec<String> {
    let label = project.display_name();
    let mut notes = Vec::new();
    for (pane, lane_id) in coordinator_panes_with_lanes(project, record) {
        let tab_label = crate::labels::coordinator_tab_label(project, lane_id.as_deref());
        let (Ok((space, tab)), Ok(pane_info)) = (herdr.locate(&pane), herdr.pane_get(&pane)) else {
            continue;
        };
        let current_tab_label = pane_info.tokens.get(crate::core::L_TAB_LABEL).map(String::as_str).unwrap_or("");
        if let Some(issue) = coordinator_name_issue(project, &pane, &pane_info.terminal_id, &space, &tab, current_tab_label, &label, &tab_label, Some(view)) {
            notes.push(issue);
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::{FakeRunner, fail, ok};

    /// A coordinator the window shows under its own default names: the Space
    /// keeps whatever name the person gave it and the tab is `1`, because hp
    /// never wrote `hp_ws`/`hp_tab` for it (t-0051). Doctor says so, with the
    /// command that renames both.
    #[test]
    fn doctor_warns_about_a_coordinator_whose_app_tab_is_not_named() {
        let home = tempfile::tempdir().unwrap();
        let project = project::create(home.path(), "REXA", vec![]).unwrap();
        let fake = crate::fake_hc::FakeCore::new();
        let app = crate::fake_hc::FakeApp::new(&fake);
        let herdr = Core::new("hc", "", &app);
        let space = app.shown_space("rexa");
        let term = fake.terminal("t52", "/r/rexa", &[(crate::core::L_APP_SPACE, space.as_str())]);
        let tab = format!("apptab-{}", term.address);
        fake.terminals.borrow_mut().iter_mut().find(|t| t.address == term.address).unwrap().labels.insert(crate::core::L_APP_TAB.into(), tab.clone());
        app.tab_names.borrow_mut().insert(tab.clone(), "1".into());
        let record = project.update_coordinator(|c| {
            c.pane_id = term.address.clone();
            c.workspace_id = space.clone();
            c.tab_id = tab.clone();
        }).unwrap();
        let view = crate::app::ls(&app).unwrap();

        let notes = coordinator_name_notes(&herdr, &project, &view, Some(&record));
        assert!(notes.iter().any(|note| note.contains("tab `1`") && note.contains("`REXA`") && note.contains("open rexa")), "{notes:?}");

        // Once the names are put right the line is gone: the check is about a
        // name that is wrong, not about the app being used.
        let (found_space, found_tab) = crate::coordinator::keep_names(&herdr, &project, &term.address);
        assert_eq!((found_space.as_str(), found_tab.as_str()), (space.as_str(), tab.as_str()));
        let view = crate::app::ls(&app).unwrap();
        assert!(coordinator_name_notes(&herdr, &project, &view, Some(&record)).is_empty());
    }

    #[test]
    fn doctor_fix_refreshes_legacy_coordinator_tab_names_per_lane() {
        let home = tempfile::tempdir().unwrap();
        let project = project::create(home.path(), "Law", vec![]).unwrap();
        let fake = crate::fake_hc::FakeCore::new();
        let app = crate::fake_hc::FakeApp::new(&fake);
        let herdr = Core::new("hc", "", &app);
        let space = app.shown_space("Law");
        let t1 = fake.terminal("t1", "/r/law", &[(crate::core::L_APP_SPACE, space.as_str()), (crate::core::L_TAB_LABEL, "coordinator")]);
        let t2 = fake.terminal("t2", "/r/law", &[(crate::core::L_APP_SPACE, space.as_str()), (crate::core::L_TAB_LABEL, "coordinator2")]);
        let t3 = fake.terminal("t3", "/r/law", &[(crate::core::L_APP_SPACE, space.as_str()), (crate::core::L_TAB_LABEL, "coordinator")]);
        for (term, legacy) in [(&t1, "coordinator"), (&t2, "coordinator2"), (&t3, "coordinator")] {
            let tab = format!("apptab-{}", term.address);
            fake.terminals.borrow_mut().iter_mut().find(|t| t.address == term.address).unwrap().labels.insert(crate::core::L_APP_TAB.into(), tab.clone());
            app.tab_names.borrow_mut().insert(tab, legacy.into());
        }
        crate::lanes::Registry {
            lanes: vec![
                crate::lanes::Lane { id: "c-1".into(), name: "default".into(), pane_id: t1.address.clone(), ..Default::default() },
                crate::lanes::Lane { id: "c-2".into(), name: "coordinator2".into(), pane_id: t2.address.clone(), ..Default::default() },
                crate::lanes::Lane { id: "c-3".into(), name: "fixbug".into(), pane_id: t3.address.clone(), ..Default::default() },
            ],
            default: "c-1".into(),
            next: 4,
        }
        .save(&project)
        .unwrap();

        let view = crate::app::ls(&app).unwrap();
        let notes = coordinator_name_notes(&herdr, &project, &view, None);
        // All three legacy tabs (`coordinator`, `coordinator2`, `coordinator`)
        // differ from the current titles (`c-1`, `c-2`, `fixbug`).
        assert_eq!(notes.len(), 3, "all legacy tabs that differ should be flagged: {notes:?}");
        assert!(notes.iter().any(|n| n.contains("`c-1`")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("`c-2`")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("`fixbug`")), "{notes:?}");

        let fixed = sync_coordinator_names(&herdr, &project, Some(&view), None, true, &app);
        assert_eq!(fixed.len(), 3, "{fixed:?}");
        assert!(fixed.iter().all(|(ok, msg)| *ok == Some(true) && msg.starts_with("fixed:")), "{fixed:?}");
        assert_eq!(app.tab_names.borrow()[&format!("apptab-{}", t1.address)], "c-1", "the default lane's tab is its id, not `Law` (t-0235)");
        assert_eq!(app.tab_names.borrow()[&format!("apptab-{}", t2.address)], "c-2", "an automatic lane's title is its id, matching c-1 (t-0339)");
        assert_eq!(app.tab_names.borrow()[&format!("apptab-{}", t3.address)], "fixbug");

        let refreshed_view = crate::app::ls(&app).unwrap();
        assert!(coordinator_name_notes(&herdr, &project, &refreshed_view, None).is_empty());
    }

    /// A plist written by `install_agent`, under a temporary HOME, and the root
    /// it points at. `print` answers whether launchd has the job loaded.
    fn installed(home: &Path, root: &Path, runner: &FakeRunner) {
        let binary = paths::binary().unwrap();
        crate::ticker::install_agent(home, &binary, root, runner).unwrap();
    }

    fn plist_path(home: &Path, root: &Path) -> std::path::PathBuf {
        crate::ticker::agent_path(home, root)
    }

    /// 2026-11-18: law's coordinator pane (t5h) has a shell sitting in rexa's
    /// folder while the pane says `hp_project=law`. Judging by the folder put it
    /// in rexa's row and left law's row saying "no coordinator running".
    #[test]
    fn a_coordinator_is_named_by_its_own_claim_not_by_its_shells_folder() {
        let root = tempfile::tempdir().unwrap();
        let rexa = project::create(root.path(), "rexa", vec![]).unwrap();
        let law = project::create(root.path(), "law", vec![]).unwrap();
        let rexa_dir = rexa.canonical_dir().to_string_lossy().into_owned();
        let law_dir = law.canonical_dir().to_string_lossy().into_owned();
        let mut agent = crate::core::Agent {
            pane_id: "t5h".into(),
            cwd: rexa_dir.clone(),
            name: "hpc-law".into(),
            agent: "pi".into(),
            ..Default::default()
        };
        agent.tokens.insert(crate::labels::PROJECT_TOKEN.into(), "law".into());
        agent.tokens.insert(crate::lanes::TOKEN.into(), "c-1".into());
        let law_record = law
            .update_coordinator(|c| {
                c.pane_id = "t5h".into();
                c.cwd = law_dir.clone();
            })
            .unwrap();

        let one = std::slice::from_ref(&agent);
        assert!(
            coordinator_rows(&rexa, None, one, &rexa_dir).is_empty(),
            "another project's agent is not rexa's, whatever its shell's directory says"
        );
        assert_eq!(coordinator_rows(&law, Some(&law_record), one, &law_dir), vec!["t5h (pi)".to_string()]);

        // A hand-started agent in the folder, claiming no project, is still
        // worth showing: nothing else would name it.
        let hand = crate::core::Agent { pane_id: "t9".into(), cwd: rexa_dir.clone(), agent: "claude".into(), ..Default::default() };
        assert_eq!(coordinator_rows(&rexa, None, std::slice::from_ref(&hand), &rexa_dir), vec!["t9 (claude, started by hand)".to_string()]);
    }

    /// The blank lines `hp task delete` leaves behind sit in no task, so until
    /// `hp task tidy` existed only a person could clean them up (`doctor` is the
    /// reminder, never the repair).
    #[test]
    fn doctor_points_at_blank_lines_the_task_list_kept() {
        let home = tempfile::tempdir().unwrap();
        let project = project::create(home.path(), "demo", vec![]).unwrap();
        std::fs::write(project.dir().join("TASKS.md"), "# Tasks\n\n## Backlog\n\n\n\n- [x] A\n").unwrap();
        let (mark, detail) = tasks_line(&project);
        assert_eq!(mark, None, "a hint, never a failure: {detail}");
        assert!(detail.contains("3 blank line(s) under \"## Backlog\""), "{detail}");
        assert!(detail.contains("`hp task tidy demo` cleans them"), "{detail}");

        // More places than the line shows are counted, not listed.
        std::fs::write(
            project.dir().join("TASKS.md"),
            "# Tasks\n\n\n## Backlog\n- [ ] A\n\n\n## Later\n- [ ] B\n\n\n## Empty\n\n",
        )
        .unwrap();
        let (mark, detail) = tasks_line(&project);
        assert_eq!(mark, None, "{detail}");
        assert!(detail.contains("(and 2 more)"), "{detail}");

        // Tidied, the line is an ordinary ok line.
        crate::tasks::tidy(&project, false, false).unwrap();
        assert_eq!(tasks_line(&project), (Some(true), "TASKS.md is tidy".to_string()));
    }

    /// The skeleton `hp new` writes (`# Tasks\n\n## Backlog\n`) is tidy, and
    /// so is what `hp task tidy` leaves behind: `doctor` never warns about an
    /// empty heading, because `hp task add` keeps writing that heading back.
    #[test]
    fn doctor_calls_the_house_skeleton_tidy() {
        let home = tempfile::tempdir().unwrap();
        let project = project::create(home.path(), "demo", vec![]).unwrap();
        assert_eq!(tasks_line(&project), (Some(true), "TASKS.md is tidy".to_string()));
        // An empty `## Backlog` under a blank line or two is a blank-line
        // finding only; the heading itself is never the complaint.
        std::fs::write(project.dir().join("TASKS.md"), "# Tasks\n\n## Backlog\n\n\n- [ ] A\n").unwrap();
        let (mark, detail) = tasks_line(&project);
        assert_eq!(mark, None, "{detail}");
        assert!(detail.contains("2 blank line(s) under \"## Backlog\""), "{detail}");
        assert!(!detail.contains("empty section"), "{detail}");
    }

    #[test]
    fn doctor_warns_about_a_missing_launch_agent() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        runner.on("launchctl print", fail(113, "Could not find service"));
        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, false, true).unwrap();
        assert_eq!(mark, None, "{detail}");
        assert!(detail.contains("no LaunchAgent"), "{detail}");
        assert!(detail.contains("hp ticker start"), "{detail}");
    }

    /// Between the two labels (t-0083): this root's own plist is not written
    /// yet and the job keeping the ticker alive is the shared `dev.hp.ticker`
    /// one. That is the state after an upgrade and before the ticker's next
    /// start, so it is not a warning — and the line names the command that
    /// moves it.
    #[test]
    fn doctor_accepts_the_old_shared_agent_until_the_next_start() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        runner.on("launchctl print", ok(""));
        runner.on("launchctl bootout", ok(""));
        runner.on("launchctl bootstrap", ok(""));
        installed(home.path(), root.path(), &runner);
        // The same plist, moved back to the shared label the old release wrote.
        let derived = crate::ticker::agent_path(home.path(), root.path());
        let legacy = home.path().join("Library/LaunchAgents/dev.hp.ticker.plist");
        let text = std::fs::read_to_string(&derived).unwrap();
        std::fs::write(&legacy, text.replace(&crate::ticker::agent_label(root.path()), crate::ticker::LEGACY_AGENT_LABEL)).unwrap();
        std::fs::remove_file(&derived).unwrap();

        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, false, true).unwrap();
        assert_eq!(mark, Some(true), "{detail}");
        assert!(detail.contains("old shared LaunchAgent"), "{detail}");
        assert!(detail.contains("dev.hp.ticker.plist"), "{detail}");
        assert!(detail.contains("hp ticker stop"), "{detail}");

        // launchd does not have it either: now nothing keeps the ticker alive.
        let orphan = FakeRunner::new();
        orphan.on("launchctl print", fail(113, "Could not find service"));
        let (mark, detail) = ticker_agent_line(&env, root.path(), &orphan, false, true).unwrap();
        assert_eq!(mark, None, "{detail}");
        assert!(detail.contains("has not loaded it"), "{detail}");
    }

    #[test]
    fn doctor_warns_about_a_plist_launchd_did_not_load() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        runner.on("launchctl print", fail(113, "Could not find service"));
        runner.on("launchctl bootout", ok(""));
        runner.on("launchctl bootstrap", ok(""));
        installed(home.path(), root.path(), &runner);
        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, false, true).unwrap();
        assert_eq!(mark, None, "{detail}");
        assert!(detail.contains("has not loaded it"), "{detail}");
        // It names this root's own label, which is what `launchctl bootstrap`
        // needs and what tells two roots' jobs apart (t-0083).
        assert!(detail.contains(&crate::ticker::agent_label(root.path())), "{detail}");
    }

    #[test]
    fn doctor_warns_about_the_plist_the_accident_left_behind() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        runner.on("launchctl print", ok(""));
        let path = plist_path(home.path(), root.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "<plist><dict><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict></dict></plist>").unwrap();
        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, false, true).unwrap();
        assert_eq!(mark, None, "{detail}");
        assert!(detail.contains("out of date"), "{detail}");
        assert!(detail.contains("hp doctor --fix"), "{detail}");

        // `--fix` rewrites it and loads it again.
        runner.on("launchctl bootout", ok(""));
        runner.on("launchctl bootstrap", ok(""));
        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, true, true).unwrap();
        assert_eq!(mark, Some(true), "{detail}");
        assert!(detail.contains("fixed:"), "{detail}");
        assert!(std::fs::read_to_string(&path).unwrap().contains("<key>KeepAlive</key><true/>"));
    }

    /// A stand-in for the loop a fix starts: it takes the root's lock a moment
    /// later, which is the only thing that shows a ticker really runs.
    fn pretend_ticker(root: &Path) -> std::thread::JoinHandle<()> {
        let path = root.join(".ticker.lock");
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let file = std::fs::File::options().create(true).truncate(false).read(true).write(true).open(&path).unwrap();
            file.lock().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(3));
            drop(file);
        })
    }

    #[test]
    fn doctor_fix_starts_the_loop_it_loads() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        runner.on("launchctl print", ok(""));
        runner.on("launchctl bootout", ok(""));
        runner.on("launchctl bootstrap", ok(""));
        installed(home.path(), root.path(), &runner);
        // Written and loaded, and still no ticker: the second disappearance.
        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, false, false).unwrap();
        assert_eq!(mark, Some(true), "{detail}");

        let ticker = pretend_ticker(root.path());
        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, true, false).unwrap();
        assert_eq!(mark, Some(true), "{detail}");
        assert!(detail.contains("a ticker holds the lock"), "{detail}");
        ticker.join().unwrap();
    }

    #[test]
    fn doctor_is_happy_with_a_written_and_loaded_launch_agent() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        runner.on("launchctl print", ok(""));
        runner.on("launchctl bootout", ok(""));
        runner.on("launchctl bootstrap", ok(""));
        installed(home.path(), root.path(), &runner);
        let (mark, detail) = ticker_agent_line(&env, root.path(), &runner, false, true).unwrap();
        assert_eq!(mark, Some(true), "{detail}");
        assert!(detail.contains("KeepAlive is unconditional"), "{detail}");
    }

    /// `doctor` answers "how long is a round" on every root, from the file the
    /// ticker writes every round — no environment variable, no real ticker.
    #[test]
    fn doctor_says_how_long_the_last_round_took() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        let session = SessionFlags { session: None };
        let lines = |root: &Path| report(&env, root, &home.path().join("cfg"), &session, &runner, false);
        let (text, healthy) = lines(&root);
        assert!(text.contains("[ok  ] ticker round: no round recorded yet"), "{text}");
        let write = |rounds: &crate::ticker::Rounds| {
            std::fs::create_dir_all(root.join(".state")).unwrap();
            crate::project::write_json(&crate::ticker::rounds_path(&root), rounds).unwrap();
        };
        write(&crate::ticker::Rounds { round_ms: 93, round_ms_recent: vec![110; 10], ..crate::ticker::Rounds::default() });
        let (text, fast) = lines(&root);
        assert!(text.contains("[ok  ] ticker round: last 93ms, median of 10 110ms (TICK 5000ms)"), "{text}");
        assert_eq!(fast, healthy, "a healthy round changes nothing else");

        // Over the tick: a warning naming the stages the last round spent most
        // of its time in (the ticker records them every round, so the deployed
        // one — whose environment nobody can add a variable to — answers too),
        // and the same verdict as before: a slow ticker is news, not a broken
        // install.
        write(&crate::ticker::Rounds {
            round_ms: 21840,
            round_ms_recent: vec![19300; 10],
            round_stages: vec![
                crate::ticker::Stage { stage: "housekeeping".into(), ms: 12000 },
                crate::ticker::Stage { stage: "lists".into(), ms: 6100 },
            ],
        });
        let (text, slow) = lines(&root);
        assert!(
            text.contains(
                "[warn] ticker round: last 21840ms, median of 10 19300ms (TICK 5000ms) — over the 5000ms TICK; most of it: housekeeping 12000ms, lists 6100ms"
            ),
            "{text}"
        );
        assert_eq!(slow, healthy, "a slow round does not fail doctor");
    }

    #[test]
    fn doctor_warns_and_fixes_stale_cross_harness_sessions() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let cfg = home.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("config.toml"),
            "[profiles.agy-neon]\nagent = \"agy\"\nmodel = \"gemini-4-neon-medium\"\n",
        )
        .unwrap();
        let project = project::create(&root, "demo", vec![]).unwrap();
        let stale_pi_v7 = "01a1fc05-6265-740e-b957-dd416decd412";
        let valid_agy_v4 = "cdc0a506-f69e-4fa1-85e6-714da113562b";
        project
            .update_coordinator(|c| {
                c.profile = "agy-neon".into();
                c.agent = "agy".into();
                c.agent_session = stale_pi_v7.into();
            })
            .unwrap();
        crate::lanes::Registry::ensure_written(&project).unwrap();
        crate::lanes::Registry::update(&project, |registry| {
            registry.lanes[0].profile = "agy-neon".into();
            registry.lanes[0].agent_session = stale_pi_v7.into();
            let second = registry.create("second", "second");
            second.profile = "agy-neon".into();
            second.agent_session = valid_agy_v4.into();
            second.agent_session_kind = "agy".into();
        })
        .unwrap();

        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        let session = SessionFlags { session: None };

        let (text, _) = report(&env, &root, &cfg, &session, &runner, false);
        assert!(text.contains("[warn] sessions demo:"), "doctor warns about stale pi UUIDv7 on agy lane: {text}");
        assert!(text.contains(stale_pi_v7), "{text}");
        assert!(!text.contains(valid_agy_v4), "valid agy UUIDv4 must not be flagged: {text}");

        let (fixed_text, _) = report(&env, &root, &cfg, &session, &runner, true);
        assert!(fixed_text.contains("[ok  ] sessions demo: fixed:"), "doctor --fix clears stale sessions: {fixed_text}");

        let registry = crate::lanes::Registry::load(&project).unwrap();
        assert_eq!(registry.get("c-1").unwrap().agent_session, "");
        assert_eq!(registry.get("c-1").unwrap().agent_session_kind, "");
        assert_eq!(registry.get("c-2").unwrap().agent_session, valid_agy_v4, "valid agy session is preserved");
        let coord: project::Coordinator = project::read_json(&project.state_dir().join("coordinator.json")).unwrap();
        assert_eq!(coord.agent_session, "");
        assert_eq!(coord.agent_session_kind, "");
    }

    #[test]
    fn doctor_normalizes_antigravity_record_agent_in_stale_sessions() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let cfg = home.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let config = crate::profiles::load(&cfg).unwrap();
        let project = project::create(&root, "demo", vec![]).unwrap();
        let stale_pi_v7 = "01a1fc05-6265-740e-b957-dd416decd412";
        let valid_agy_v4 = "cdc0a506-f69e-4fa1-85e6-714da113562b";

        // Legacy coordinator.json with empty profile and agent="antigravity" + stale pi UUIDv7.
        project
            .update_coordinator(|c| {
                c.profile.clear();
                c.agent = "antigravity".into();
                c.agent_session = stale_pi_v7.into();
                c.agent_session_kind.clear();
            })
            .unwrap();
        let (mark, detail) = stale_sessions_line(&project, &config, None, false).expect("stale pi session must be detected");
        assert_eq!(mark, None);
        assert!(detail.contains("not a valid agy UUIDv4"), "{detail}");

        let (mark, detail) = stale_sessions_line(&project, &config, None, true).expect("fix must clear stale session");
        assert_eq!(mark, Some(true));
        assert!(detail.contains("fixed:"), "{detail}");
        let coord: project::Coordinator = project::read_json(&project.state_dir().join("coordinator.json")).unwrap();
        assert_eq!(coord.agent_session, "");

        // Valid agy UUIDv4 with agent="antigravity" and agent_session_kind="antigravity" must not warn.
        project
            .update_coordinator(|c| {
                c.profile.clear();
                c.agent = "antigravity".into();
                c.agent_session = valid_agy_v4.into();
                c.agent_session_kind = "antigravity".into();
            })
            .unwrap();
        assert!(stale_sessions_line(&project, &config, None, false).is_none());
    }

    #[test]
    fn doctor_warns_on_large_tasks_and_memory_files() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let cfg = home.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let project = project::create(&root, "demo", vec![]).unwrap();

        // Small files produce no size warnings.
        assert!(tasks_size_line(&project).is_none());
        assert!(memory_size_line(&project).is_none());

        // Raw TASKS.md > 20 KB but all [x] done compacts well under 20 KB -> no warning.
        let mut all_done = String::from("# Tasks\n\n## Archive\n");
        for i in 0..400 {
            all_done.push_str(&format!("- [x] Completed task {i:04} with a reasonably long description line\n"));
        }
        assert!(all_done.len() > TASKS_COMPACT_WARN_BYTES);
        std::fs::write(project.dir().join("TASKS.md"), &all_done).unwrap();
        assert!(tasks_size_line(&project).is_none(), "collapsed done tasks must not trigger size warn");

        // Open tasks > 20 KB after compact -> [warn].
        let mut big_open = String::from("# Tasks\n\n## Backlog\n");
        for i in 0..400 {
            big_open.push_str(&format!("- [ ] Open task {i:04} with a reasonably long description line here\n"));
        }
        std::fs::write(project.dir().join("TASKS.md"), &big_open).unwrap();
        let (mark, detail) = tasks_size_line(&project).expect("large compact TASKS.md must warn");
        assert_eq!(mark, None);
        assert!(detail.contains("over 20 KB"), "{detail}");

        // Large memory/ topic footprint with small MEMORY.md -> non-fatal [warn] with stats.
        std::fs::create_dir_all(project.dir().join("memory")).unwrap();
        std::fs::write(project.dir().join("memory/big.md"), "t".repeat(MEMORY_TOPICS_WARN_BYTES + 100)).unwrap();
        let (mark, detail) = memory_size_line(&project).expect("memory/ > 128 KB must warn");
        assert_eq!(mark, None);
        assert!(detail.contains("1 topic file(s)"), "{detail}");
        assert!(detail.contains("over 128 KB"), "{detail}");

        // MEMORY.md > 16 KB -> [warn] (not FAIL), with clear stats.
        std::fs::write(project.dir().join("MEMORY.md"), "m".repeat(MEMORY_WARN_BYTES + 100)).unwrap();
        let (mark, detail) = memory_size_line(&project).expect("MEMORY.md > 16 KB must warn");
        assert_eq!(mark, None);
        assert!(detail.contains("over 16 KB"), "{detail}");
        assert!(detail.contains("1 topic file(s)"), "{detail}");

        // MEMORY.md > 45 KB -> [FAIL].
        std::fs::write(project.dir().join("MEMORY.md"), "m".repeat(MEMORY_FAIL_BYTES + 100)).unwrap();
        let (mark, detail) = memory_size_line(&project).expect("MEMORY.md > 45 KB must fail");
        assert_eq!(mark, Some(false));
        assert!(detail.contains("over 45 KB"), "{detail}");

        // Verify report() surfaces both lines and marks healthy=false on >45 KB MEMORY.md.
        let env = Env::for_test(home.path(), &[]);
        let runner = FakeRunner::new();
        let session = SessionFlags { session: None };
        let (text, healthy) = report(&env, &root, &cfg, &session, &runner, false);
        assert!(text.contains("[warn] tasks size demo:"), "{text}");
        assert!(text.contains("[FAIL] memory demo:"), "{text}");
        assert!(!healthy);
    }

    #[test]
    fn doctor_fix_initializes_missing_lanes_json_and_preserves_inbox_seen() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "Legacy", vec![]).unwrap();
        assert!(!crate::lanes::exists(&project));
        project
            .update_coordinator(|c| {
                c.pane_id = "p-1".into();
                c.agent_name = "hpc-legacy".into();
                c.agent_session = "sess-legacy".into();
                c.profile = "agy".into();
            })
            .unwrap();
        let seen = std::collections::BTreeSet::from(["item-1".to_string(), "item-2".to_string()]);
        project::write_json(&project.state_dir().join("inbox-seen.json"), &seen).unwrap();

        // Read-only doctor warns and does not write lanes.json.
        let (mark, detail) = lanes_registry_line(&project, false).expect("missing lanes.json warns");
        assert_eq!(mark, None);
        assert!(detail.contains("doctor --fix"), "{detail}");
        assert!(!crate::lanes::exists(&project));

        // doctor --fix initializes default lane c-1 and carries inbox-seen.json.
        let (mark, detail) = lanes_registry_line(&project, true).expect("doctor --fix writes lanes.json");
        assert_eq!(mark, Some(true));
        assert!(detail.contains("fixed:"), "{detail}");
        let reg = crate::lanes::Registry::load(&project).expect("lanes.json written");
        assert_eq!(reg.default, "c-1");
        assert_eq!(reg.lanes.len(), 1);
        assert_eq!(reg.lanes[0].pane_id, "p-1");
        assert_eq!(reg.lanes[0].agent_session, "sess-legacy");
        assert_eq!(reg.lanes[0].profile, "agy");
        assert_eq!(crate::inbox::seen_in(&project, "c-1"), seen, "pre-lane inbox-seen carries over to c-1");

        // Second check is clean (no output).
        assert!(lanes_registry_line(&project, false).is_none());
        assert!(lanes_registry_line(&project, true).is_none());
    }

    #[test]
    fn doctor_reports_no_coordinator_for_all_open_routine_composite_keys() {
        let dir = tempfile::tempdir().unwrap();
        let project = project::create(dir.path(), "demo", vec![]).unwrap();
        std::fs::create_dir_all(project.dir().join("routines")).unwrap();
        std::fs::write(
            project.dir().join("routines/sweep.md"),
            "+++\nschedule = \"every 20m\"\nlane = \"all-open\"\n+++\nCheck.\n",
        )
        .unwrap();
        let mut states = crate::routine::States::new();
        states.insert(
            "sweep:c-1".into(),
            crate::routine::State { last_run: "2026-09-24T09:50:00Z".into(), no_coordinator: 0, ..Default::default() },
        );
        states.insert(
            "sweep:c-2".into(),
            crate::routine::State { last_run: "2026-09-24T09:40:00Z".into(), no_coordinator: 3, ..Default::default() },
        );
        let now: jiff::Zoned = "2026-09-24T10:00:00+00:00[UTC]".parse().unwrap();
        let notes = routine_no_coordinator_notes(&project, &states, &now);
        assert_eq!(notes.len(), 1, "{notes:#?}");
        assert!(notes[0].starts_with("sweep (c-2): "), "{}", notes[0]);
        assert!(notes[0].contains("skipped: no coordinator (3 run(s))"), "{}", notes[0]);
    }

    #[test]
    fn doctor_fix_re_verifies_stale_sessions_under_lock_and_preserves_valid_lanes() {
        let dir = tempfile::tempdir().unwrap();
        let project = project::create(dir.path(), "demo", vec![]).unwrap();
        let valid_agy = "cdc0a506-f69e-4fa1-85e6-714da113562b";
        let stale_pi = "01a1fc05-6265-740e-b957-dd416decd412";

        crate::lanes::Registry::ensure_written(&project).unwrap();
        crate::lanes::Registry::update(&project, |reg| {
            reg.lanes[0].profile = "agy".into();
            reg.lanes[0].agent_session = stale_pi.into();
            reg.lanes[0].agent_session_kind = "pi".into();
            reg.lanes.push(crate::lanes::Lane {
                id: "c-2".into(),
                name: "valid".into(),
                label: "valid".into(),
                profile: "agy".into(),
                agent_session: valid_agy.into(),
                agent_session_kind: "agy".into(),
                ..Default::default()
            });
        })
        .unwrap();
        project
            .update_coordinator(|c| {
                c.profile = "agy".into();
                c.agent = "agy".into();
                c.agent_session = stale_pi.into();
                c.agent_session_kind = "pi".into();
            })
            .unwrap();

        let config = crate::profiles::Config::default();
        let (mark, detail) = stale_sessions_line(&project, &config, Some("agy"), true).expect("stale c-1 and coordinator.json must be cleared");
        assert_eq!(mark, Some(true));
        assert!(detail.contains("lane `c-1`"), "{detail}");
        assert!(detail.contains("coordinator.json"), "{detail}");

        let reg = crate::lanes::Registry::load(&project).unwrap();
        assert_eq!(reg.lanes[0].agent_session, "", "stale c-1 session cleared");
        assert_eq!(reg.lanes[1].agent_session, valid_agy, "valid c-2 agy session preserved");
        assert_eq!(reg.lanes[1].agent_session_kind, "agy");
        let coord = project::read_json::<project::Coordinator>(&project.state_dir().join("coordinator.json")).unwrap();
        assert_eq!(coord.agent_session, "", "stale coordinator.json session cleared");
    }
}
