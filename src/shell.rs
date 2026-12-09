//! Shell quoting helpers and the `hp shell` command for opening project-tagged
//! shell tabs inside the shared `"Shells"` Space.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::core::{Core, L_APP_SPACE, L_APP_TAB, L_ROLE, L_TAB_LABEL, L_WS_LABEL};
use crate::labels::PROJECT_TOKEN;
use crate::paths::{self, Ctx, SessionFlags};
use crate::project::Project;

/// Shared Space name holding project shell tabs (`hp shell`).
pub const SHELLS_SPACE_NAME: &str = "Shells";
/// `hp_role` label value marking a shell terminal so coordinator discovery and
/// workspace ownership checks never mistake it for a coordinator or thread.
pub const SHELL_ROLE: &str = "shell";

/// Whether `pane` is a project shell opened via `hp shell` (`hp_role=shell`).
pub fn is_shell_pane(pane: &crate::core::Pane) -> bool {
    pane.tokens.get(L_ROLE).map(String::as_str) == Some(SHELL_ROLE)
}

const PROMPT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const PROMPT_WAIT_POLL: Duration = Duration::from_millis(100);
const PROMPT_SETTLE: Duration = Duration::from_millis(150);

/// Options for `hp shell`.
#[derive(Debug, Clone, Default)]
pub struct ShellOptions {
    pub name: String,
    pub cwd: Option<PathBuf>,
    pub run: Option<String>,
    pub prefill: Option<String>,
    pub focus: bool,
    pub json: bool,
    pub session: SessionFlags,
}

/// Structured output emitted by `hp shell --json`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ShellResult {
    pub slug: String,
    pub tab_name: String,
    pub space_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub cwd: String,
    pub mode: String,
    pub reused: bool,
}

/// Options for `hp shell close`.
#[derive(Debug, Clone, Default)]
pub struct ShellCloseOptions {
    pub name: Option<String>,
    pub all: bool,
    pub json: bool,
    pub session: SessionFlags,
}

/// One shell tab closed by `hp shell close`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ClosedShell {
    pub tab_name: String,
    pub tab_id: String,
    pub pane_id: String,
}

/// Structured output emitted by `hp shell close --json`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ShellCloseResult {
    pub slug: String,
    pub space_id: Option<String>,
    pub closed: Vec<ClosedShell>,
    pub space_closed: bool,
}

/// Entry point for `hp shell <SLUG> ...`.
pub fn run(ctx: &Ctx, slug: &str, opts: &ShellOptions) -> Result<()> {
    let result = open_with(ctx, slug, opts, true)?;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        let verb = if result.reused { "reused" } else { "opened" };
        println!(
            "{verb} shell {} in {} ({}) [{}]",
            result.tab_name, result.space_id, result.pane_id, result.mode
        );
    }
    Ok(())
}

/// Entry point for `hp shell close <SLUG> (--name <TAB> | --all) ...`.
pub fn close(ctx: &Ctx, slug: &str, opts: &ShellCloseOptions) -> Result<()> {
    let result = close_with(ctx, slug, opts)?;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if result.closed.is_empty() {
        if let Some(name) = opts.name.as_deref() {
            println!("no live shell tab {}:{} found", result.slug, name.trim());
        } else {
            println!("no live shell tabs found for {}", result.slug);
        }
    } else {
        for item in &result.closed {
            println!("closed shell {} ({})", item.tab_name, item.pane_id);
        }
        if result.space_closed {
            println!(
                "closed empty \"{SHELLS_SPACE_NAME}\" Space ({})",
                result.space_id.as_deref().unwrap_or_default()
            );
        }
    }
    Ok(())
}

/// Closes matching live `hp_role=shell` tabs in the shared `"Shells"` Space and
/// closes the `"Shells"` Space itself when no live panes remain in it.
pub fn close_with(ctx: &Ctx, slug: &str, opts: &ShellCloseOptions) -> Result<ShellCloseResult> {
    let project = Project::load(&ctx.root, slug)?;
    if opts.all && opts.name.is_some() {
        bail!("--name and --all cannot be used together");
    }
    let target_tab_name = match (opts.all, opts.name.as_deref()) {
        (true, None) => None,
        (false, Some(name)) => {
            let short_name = name.trim();
            if short_name.is_empty() {
                bail!("--name cannot be empty");
            }
            Some(format!("{}:{short_name}", project.slug))
        }
        _ => bail!("pass --name <tab> or --all"),
    };

    let socket = resolve_socket(ctx, &project, &opts.session)?;
    let herdr = Core::new(ctx.env.hc_bin(), &socket, ctx.runner);
    if !herdr.reachable() {
        bail!("herdr-core is not reachable");
    }

    let Some(space_id) = find_shells_space(&herdr, ctx.runner) else {
        return Ok(ShellCloseResult {
            slug: project.slug,
            space_id: None,
            closed: Vec::new(),
            space_closed: false,
        });
    };

    let panes = herdr.pane_list()?;
    let matching: Vec<crate::core::Pane> = panes
        .into_iter()
        .filter(|p| {
            pane_in_space(p, &space_id)
                && is_shell_pane(p)
                && p.tokens.get(PROJECT_TOKEN).map(String::as_str) == Some(project.slug.as_str())
                && match target_tab_name.as_deref() {
                    Some(tab_name) => p.tokens.get(L_TAB_LABEL).map(String::as_str) == Some(tab_name),
                    None => true,
                }
        })
        .collect();

    if matching.is_empty() {
        return Ok(ShellCloseResult {
            slug: project.slug,
            space_id: Some(space_id),
            closed: Vec::new(),
            space_closed: false,
        });
    }

    let mut closed = Vec::with_capacity(matching.len());
    for pane in matching {
        let tab_id = if !pane.tab_id.is_empty() {
            pane.tab_id.clone()
        } else {
            pane.tokens.get(L_APP_TAB).cloned().unwrap_or_default()
        };
        let tab_name = pane.tokens.get(L_TAB_LABEL).cloned().unwrap_or_default();
        if !pane.tab_id.is_empty() {
            herdr.tab_close(&pane.tab_id)?;
        } else {
            herdr.pane_close(&pane.pane_id)?;
        }
        closed.push(ClosedShell {
            tab_name,
            tab_id,
            pane_id: pane.pane_id,
        });
    }

    let remaining = herdr.pane_list().unwrap_or_default();
    let space_empty = !remaining.iter().any(|p| pane_in_space(p, &space_id));
    let space_closed = if space_empty {
        herdr.workspace_close(&space_id)?;
        true
    } else {
        false
    };

    Ok(ShellCloseResult {
        slug: project.slug,
        space_id: Some(space_id),
        closed,
        space_closed,
    })
}

/// Wraps a `--run` command so the interactive shell exits cleanly (closing the
/// tab) when `<cmd>` exits with 0 (normal), 130 (`SIGINT` / `Ctrl+C`), or 143
/// (`SIGTERM`), while staying open at the prompt on any other non-zero crash
/// code so the user can inspect the traceback or error output.
pub fn wrap_run_command(cmd: &str) -> String {
    let clean = cmd.trim_end_matches(['\r', '\n']);
    if clean.trim().is_empty() {
        return clean.to_string();
    }
    format!("( {clean} ); __hp_rc=$?; case $__hp_rc in 0|130|143) exit 0;; esac")
}

/// Opens a shell tab in the shared `"Shells"` Space and returns its metadata.
/// `wait_prompt` waits briefly for the new shell to draw its prompt before
/// sending `--run` or `--prefill` (disabled in fast unit tests).
pub fn open_with(ctx: &Ctx, slug: &str, opts: &ShellOptions, wait_prompt: bool) -> Result<ShellResult> {
    let project = Project::load(&ctx.root, slug)?;
    let short_name = opts.name.trim();
    if short_name.is_empty() {
        bail!("--name cannot be empty");
    }
    if opts.run.is_some() && opts.prefill.is_some() {
        bail!("--run and --prefill cannot be used together");
    }

    let tab_name = format!("{}:{short_name}", project.slug);
    let cwd = resolve_cwd(&project, opts.cwd.as_deref())?;
    let cwd_text = cwd.to_string_lossy().into_owned();
    let mode = if opts.run.is_some() {
        "run"
    } else if opts.prefill.is_some() {
        "prefill"
    } else {
        "interactive"
    };

    let socket = resolve_socket(ctx, &project, &opts.session)?;
    let herdr = Core::new(ctx.env.hc_bin(), &socket, ctx.runner);
    if !herdr.reachable() {
        bail!("herdr-core is not reachable");
    }

    let (space_id, tab_id, pane_id, result_cwd, reused) = match find_shells_space(&herdr, ctx.runner) {
        Some(space_id) => {
            if let Some(existing) = find_existing_shell_pane(&herdr, &space_id, &project.slug, &tab_name) {
                let tab_id = if !existing.tab_id.is_empty() {
                    existing.tab_id
                } else {
                    existing.tokens.get(L_APP_TAB).cloned().unwrap_or_default()
                };
                let existing_cwd = crate::core::own_dir(&existing.cwd, &existing.foreground_cwd);
                let result_cwd = if existing_cwd.is_empty() {
                    cwd_text
                } else {
                    existing_cwd.to_string()
                };
                (space_id, tab_id, existing.pane_id, result_cwd, true)
            } else {
                let created = herdr.tab_create(&space_id, &cwd, &tab_name)?;
                (created.workspace_id, created.tab_id, created.pane_id, cwd_text, false)
            }
        }
        None => {
            let created = herdr.workspace_create(&cwd, SHELLS_SPACE_NAME, &tab_name)?;
            (created.workspace_id, created.tab_id, created.pane_id, cwd_text, false)
        }
    };

    if !reused {
        // Label the shell terminal without setting `hp_lane` or `hp_agent` so
        // `coordinator::discover` and `hp-panel` never treat it as a coordinator
        // or worker thread.
        herdr.set_labels(
            &pane_id,
            &[
                (L_WS_LABEL.to_string(), SHELLS_SPACE_NAME.to_string()),
                (PROJECT_TOKEN.to_string(), project.slug.clone()),
                (L_ROLE.to_string(), SHELL_ROLE.to_string()),
                (L_TAB_LABEL.to_string(), tab_name.clone()),
            ],
        )?;
    }

    if opts.focus {
        let _ = herdr.focus_pane(&pane_id);
    }

    if let Some(cmd) = opts.run.as_deref() {
        if wait_prompt && !reused {
            wait_for_shell_prompt(&herdr, &pane_id);
        }
        let wrapped = wrap_run_command(cmd);
        herdr.pane_send_text(&pane_id, &wrapped)?;
    } else if let Some(cmd) = opts.prefill.as_deref() {
        if wait_prompt && !reused {
            wait_for_shell_prompt(&herdr, &pane_id);
        }
        let clean = cmd.trim_end_matches(['\r', '\n']);
        herdr.pane_write_text(&pane_id, clean)?;
    }

    Ok(ShellResult {
        slug: project.slug,
        tab_name,
        space_id,
        tab_id,
        pane_id,
        cwd: result_cwd,
        mode: mode.to_string(),
        reused,
    })
}

fn resolve_cwd(project: &Project, explicit: Option<&Path>) -> Result<PathBuf> {
    match explicit {
        Some(dir) => {
            if !dir.is_dir() {
                bail!("--cwd {} does not exist or is not a directory", dir.display());
            }
            Ok(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
        }
        None => Ok(project.canonical_dir()),
    }
}

fn resolve_socket(ctx: &Ctx, project: &Project, flags: &SessionFlags) -> Result<String> {
    if flags.session.is_some() {
        return Ok(paths::resolve_session(flags, ctx.env)?.socket);
    }
    if let Some(record) = project.coordinator()
        && !record.socket.is_empty()
    {
        return Ok(record.socket);
    }
    Ok(paths::resolve_session(flags, ctx.env)?.socket)
}

fn pane_in_space(pane: &crate::core::Pane, space_id: &str) -> bool {
    pane.workspace_id == space_id
        || (pane.workspace_id.is_empty()
            && pane.tokens.get(L_APP_SPACE).map(String::as_str) == Some(space_id))
}

/// Finds a live project shell pane inside `space_id` matching `slug` and `tab_name`.
fn find_existing_shell_pane(
    herdr: &Core,
    space_id: &str,
    slug: &str,
    tab_name: &str,
) -> Option<crate::core::Pane> {
    let panes = herdr.pane_list().ok()?;
    panes.into_iter().find(|p| {
        pane_in_space(p, space_id)
            && is_shell_pane(p)
            && p.tokens.get(PROJECT_TOKEN).map(String::as_str) == Some(slug)
            && p.tokens.get(L_TAB_LABEL).map(String::as_str) == Some(tab_name)
    })
}

/// Finds an already-open `"Shells"` Space: first in `herdr-app ls` when the
/// desktop window is running, then among live core workspaces carrying
/// `hp_ws_label == "Shells"`.
fn find_shells_space(herdr: &Core, runner: &dyn crate::runner::Runner) -> Option<String> {
    let app_running = crate::app::running(runner);
    if app_running
        && let Some(space_id) = crate::app::find_space_by_name(runner, SHELLS_SPACE_NAME)
    {
        return Some(space_id);
    }
    let workspaces = herdr.workspace_list().ok()?;
    workspaces
        .into_iter()
        .find(|w| {
            w.label == SHELLS_SPACE_NAME
                && (!app_running
                    || !crate::core::is_app_space(&w.workspace_id)
                    || crate::app::space_name(runner, &w.workspace_id).is_some())
        })
        .map(|w| w.workspace_id)
}

fn wait_for_shell_prompt(herdr: &Core, pane: &str) {
    let deadline = Instant::now() + PROMPT_WAIT_TIMEOUT;
    loop {
        if herdr.agent_screen(pane).is_ok_and(|screen| !screen.trim().is_empty()) {
            std::thread::sleep(PROMPT_SETTLE);
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(PROMPT_WAIT_POLL);
    }
}

/// Single-quote escaping: safe for any value in an `sh` command string. Plain
/// words are left bare so printed commands stay readable and stable.
pub fn quote(value: &str) -> String {
    if is_plain(value) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

/// Only characters that no shell treats specially.
fn is_plain(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '@' | '+' | ','))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Agent, L_AGENT, L_ROLE, L_TAB_LABEL, L_WS_LABEL};
    use crate::fake_hc::{FakeApp, FakeCore};
    use crate::paths::{Ctx, Env};
    use crate::project::{self, Coordinator};

    fn test_ctx<'a>(root: &'a Path, config: &'a Path, env: &'a Env, runner: &'a dyn crate::runner::Runner) -> Ctx<'a> {
        Ctx { root: root.to_path_buf(), config_dir: config.to_path_buf(), env, runner, detached_ticker: false }
    }

    #[test]
    fn plain_values_stay_bare_and_everything_else_is_single_quoted() {
        assert_eq!(quote("/usr/local/bin/hp"), "/usr/local/bin/hp");
        assert_eq!(quote("--root"), "'--root'");
        assert_eq!(quote("/tmp/my dir"), "'/tmp/my dir'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("$(touch /tmp/pwned)"), "'$(touch /tmp/pwned)'");
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn cli_parses_shell_defaults_flags_and_rejects_run_with_prefill() {
        // Defaults: --focus=false, --json=false, no --cwd/--run/--prefill
        let m = crate::cli::command()
            .try_get_matches_from(["hp", "shell", "demo", "--name", "dev"])
            .expect("basic hp shell parses");
        let sub = m.subcommand_matches("shell").expect("shell subcommand");
        assert_eq!(sub.get_one::<String>("slug").map(String::as_str), Some("demo"));
        assert_eq!(sub.get_one::<String>("name").map(String::as_str), Some("dev"));
        assert_eq!(sub.get_one::<PathBuf>("cwd"), None);
        assert_eq!(sub.get_one::<String>("run"), None);
        assert_eq!(sub.get_one::<String>("prefill"), None);
        assert!(!sub.get_flag("focus"));
        assert!(!sub.get_flag("json"));

        // Explicit --run, --cwd, --focus, --json
        let m = crate::cli::command()
            .try_get_matches_from([
                "hp", "shell", "law", "--name", "dev", "--cwd", "/tmp", "--run", "npm run dev", "--focus", "--json",
            ])
            .expect("hp shell --run parses");
        let sub = m.subcommand_matches("shell").unwrap();
        assert_eq!(sub.get_one::<String>("run").map(String::as_str), Some("npm run dev"));
        assert!(sub.get_flag("focus"));
        assert!(sub.get_flag("json"));

        // Explicit --prefill
        let m = crate::cli::command()
            .try_get_matches_from([
                "hp", "shell", "law", "--name", "sudo", "--prefill", "sudo launchctl list | grep hp", "--focus",
            ])
            .expect("hp shell --prefill parses");
        let sub = m.subcommand_matches("shell").unwrap();
        assert_eq!(
            sub.get_one::<String>("prefill").map(String::as_str),
            Some("sudo launchctl list | grep hp")
        );
        assert!(sub.get_flag("focus"));

        // Mutual exclusion: --run and --prefill together must fail
        let conflict = crate::cli::command().try_get_matches_from([
            "hp", "shell", "law", "--name", "both", "--run", "echo a", "--prefill", "echo b",
        ]);
        assert!(conflict.is_err(), "--run and --prefill must be mutually exclusive");

        // Missing required --name must fail
        let missing_name = crate::cli::command().try_get_matches_from(["hp", "shell", "law"]);
        assert!(missing_name.is_err(), "--name must be required");
    }

    #[test]
    fn creates_shells_space_when_absent_and_reuses_existing_shells_space() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let p1 = project::create(&root, "alpha", vec![]).unwrap();
        let p2 = project::create(&root, "beta", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        // First call: no "Shells" Space exists -> creates one.
        let first = open_with(
            &ctx,
            &p1.slug,
            &ShellOptions { name: "dev".into(), ..Default::default() },
            false,
        )
        .unwrap();
        assert_eq!(first.slug, "alpha");
        assert_eq!(first.tab_name, "alpha:dev");
        assert_eq!(first.mode, "interactive");
        assert_eq!(app.spaces.borrow().len(), 1);
        assert_eq!(app.spaces.borrow()[0].1, SHELLS_SPACE_NAME);
        assert_eq!(first.space_id, app.spaces.borrow()[0].0);

        // Second call (different project): reuses the existing "Shells" Space.
        let second = open_with(
            &ctx,
            &p2.slug,
            &ShellOptions { name: "logs".into(), ..Default::default() },
            false,
        )
        .unwrap();
        assert_eq!(second.slug, "beta");
        assert_eq!(second.tab_name, "beta:logs");
        assert_eq!(second.space_id, first.space_id, "must reuse existing Shells Space");
        assert_ne!(second.pane_id, first.pane_id);
        assert_eq!(app.spaces.borrow().len(), 1, "must not create a second Shells Space");

        // Verify labels on both terminals: required labels present, hp_lane/hp_agent absent.
        for (pane_id, slug, tab_name) in [
            (&first.pane_id, "alpha", "alpha:dev"),
            (&second.pane_id, "beta", "beta:logs"),
        ] {
            let term = core
                .terminals
                .borrow()
                .iter()
                .find(|t| &t.name == pane_id || &t.address == pane_id)
                .cloned()
                .expect("terminal exists");
            assert_eq!(term.labels.get(L_WS_LABEL).map(String::as_str), Some(SHELLS_SPACE_NAME));
            assert_eq!(term.labels.get(PROJECT_TOKEN).map(String::as_str), Some(slug));
            assert_eq!(term.labels.get(L_ROLE).map(String::as_str), Some(SHELL_ROLE));
            assert_eq!(term.labels.get(L_TAB_LABEL).map(String::as_str), Some(tab_name));
            assert!(!term.labels.contains_key(crate::lanes::TOKEN), "hp_lane must NOT be set");
            assert!(!term.labels.contains_key(L_AGENT), "hp_agent must NOT be set");
        }
    }

    #[test]
    fn run_submits_with_enter_and_prefill_writes_without_enter() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let proj = project::create(&root, "demo", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        // --run: sends via `hc send` (submits with Enter), does not focus by default.
        let run_res = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions {
                name: "dev".into(),
                run: Some("npm run dev -- --port 3000".into()),
                focus: false,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(run_res.mode, "run");
        assert!(
            core.calls
                .borrow()
                .iter()
                .any(|c| c.contains("send") && c.contains(&run_res.pane_id) && c.contains("npm run dev -- --port 3000")),
            "expected hc send for --run, got: {:?}",
            core.calls.borrow()
        );
        assert!(core.prefilled.borrow().is_empty(), "--run must not use raw prefill");
        assert!(
            !app.calls.borrow().iter().any(|c| c.contains("agent.focus")),
            "focus=false must not call agent.focus"
        );

        // --prefill + --focus: writes raw bytes WITHOUT Enter and focuses the terminal.
        let tricky = r#"sudo sh -c 'echo "a | b" --flag' | tee /tmp/out.log"#;
        let prefill_res = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions {
                name: "sudo".into(),
                prefill: Some(format!("{tricky}\n")),
                focus: true,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(prefill_res.mode, "prefill");
        assert_eq!(
            core.prefilled.borrow().as_slice(),
            &[(prefill_res.pane_id.clone(), tricky.to_string())],
            "--prefill must write exact command without trailing newline / Enter"
        );
        assert!(
            !core.calls.borrow().iter().any(|c| c.contains("send") && c.contains(&prefill_res.pane_id)),
            "--prefill must never call hc send (which presses Enter)"
        );
        assert!(
            app.calls.borrow().iter().any(|c| c.contains("agent.focus")),
            "--focus must focus the opened terminal"
        );
    }

    #[test]
    fn shell_terminals_are_ignored_by_coordinator_discover() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let proj = project::create(&root, "demo", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        let res = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions { name: "dev".into(), ..Default::default() },
            false,
        )
        .unwrap();

        // 1. Live Core::agent_list() does not include the shell terminal at all.
        let herdr = Core::new("hc", "", &app);
        let listed_agents = herdr.agent_list().unwrap();
        assert!(listed_agents.is_empty(), "shell terminal must not appear in agent_list");

        // 2. Even if a synthetic Agent carrying the shell's labels and project cwd
        //    is passed directly to coordinator::discover, it is ignored.
        let canonical = proj.canonical_dir().to_string_lossy().into_owned();
        let record = Coordinator { cwd: canonical.clone(), ..Default::default() };
        let mut tokens = std::collections::BTreeMap::new();
        tokens.insert(L_WS_LABEL.into(), SHELLS_SPACE_NAME.into());
        tokens.insert(PROJECT_TOKEN.into(), proj.slug.clone());
        tokens.insert(L_ROLE.into(), SHELL_ROLE.into());
        tokens.insert(L_TAB_LABEL.into(), res.tab_name.clone());
        let synthetic_shell = Agent {
            pane_id: res.pane_id.clone(),
            workspace_id: res.space_id.clone(),
            cwd: canonical,
            tokens,
            ..Default::default()
        };
        let discovered = crate::coordinator::discover(&proj, &record, &[], &[synthetic_shell], "2026-12-07T00:00:00Z");
        assert!(discovered.is_empty(), "coordinator::discover must ignore hp_role=shell terminals");

        // 3. project_workspace must not mistake the Shells Space for the project's home Space.
        let panes = herdr.pane_list().unwrap();
        assert_eq!(
            crate::coordinator::project_workspace(&record, &panes, &[]),
            None,
            "project_workspace must ignore hp_role=shell panes"
        );
    }

    #[test]
    fn reuses_existing_same_name_shell_tab_without_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let proj = project::create(&root, "alpha", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        // First call creates the Shells Space and the alpha:dev tab.
        let first = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions { name: "dev".into(), ..Default::default() },
            false,
        )
        .unwrap();
        assert!(!first.reused);
        assert_eq!(core.terminals.borrow().len(), 1);
        assert_eq!(app.spaces.borrow().len(), 1);

        // Second call with the same slug + --name reuses the existing tab instead
        // of calling tab_create again, and still honors --run and --focus.
        let second = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions {
                name: "dev".into(),
                run: Some("echo hi".into()),
                focus: true,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert!(second.reused, "same slug + --name must reuse existing shell tab");
        assert_eq!(second.space_id, first.space_id);
        assert_eq!(second.tab_id, first.tab_id);
        assert_eq!(second.pane_id, first.pane_id);
        assert_eq!(second.mode, "run");
        assert_eq!(core.terminals.borrow().len(), 1, "must not create a duplicate terminal");
        assert!(
            !app.calls.borrow().iter().any(|c| c.contains("tab.new")),
            "must not call tab.new when reusing an existing shell tab: {:?}",
            app.calls.borrow()
        );
        assert!(
            core.calls
                .borrow()
                .iter()
                .any(|c| c.contains("send") && c.contains(&first.pane_id) && c.contains("echo hi")),
            "reused pane must receive --run command"
        );
        assert!(
            app.calls.borrow().iter().any(|c| c.contains("agent.focus")),
            "reused pane must honor --focus"
        );

        // Third call with --prefill also reuses the same pane and writes raw bytes.
        let third = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions {
                name: "dev".into(),
                prefill: Some("ls -la\n".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert!(third.reused);
        assert_eq!(third.pane_id, first.pane_id);
        assert_eq!(core.terminals.borrow().len(), 1);
        assert_eq!(
            core.prefilled.borrow().as_slice(),
            &[(first.pane_id.clone(), "ls -la".to_string())]
        );

        // Once the existing shell terminal finishes, a subsequent call creates a fresh tab.
        core.finish(&first.pane_id, "exited");
        let after_exit = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions { name: "dev".into(), ..Default::default() },
            false,
        )
        .unwrap();
        assert!(!after_exit.reused, "finished shell pane must not be reused");
        assert_eq!(after_exit.space_id, first.space_id);
        assert_ne!(after_exit.pane_id, first.pane_id);
    }

    #[test]
    fn different_name_or_slug_creates_new_tab_in_shared_shells_space() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let p1 = project::create(&root, "alpha", vec![]).unwrap();
        let p2 = project::create(&root, "beta", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        let first = open_with(
            &ctx,
            &p1.slug,
            &ShellOptions { name: "dev".into(), ..Default::default() },
            false,
        )
        .unwrap();
        assert!(!first.reused);

        // Different --name under the same slug creates a new tab in the shared Shells Space.
        let diff_name = open_with(
            &ctx,
            &p1.slug,
            &ShellOptions { name: "logs".into(), ..Default::default() },
            false,
        )
        .unwrap();
        assert!(!diff_name.reused);
        assert_eq!(diff_name.space_id, first.space_id);
        assert_ne!(diff_name.tab_id, first.tab_id);
        assert_ne!(diff_name.pane_id, first.pane_id);

        // Same --name under a different slug also creates a new tab in the shared Shells Space.
        let diff_slug = open_with(
            &ctx,
            &p2.slug,
            &ShellOptions { name: "dev".into(), ..Default::default() },
            false,
        )
        .unwrap();
        assert!(!diff_slug.reused);
        assert_eq!(diff_slug.space_id, first.space_id);
        assert_ne!(diff_slug.tab_id, first.tab_id);
        assert_ne!(diff_slug.pane_id, first.pane_id);
        assert_ne!(diff_slug.pane_id, diff_name.pane_id);

        assert_eq!(app.spaces.borrow().len(), 1);
        assert_eq!(core.terminals.borrow().len(), 3);
    }

    #[test]
    fn cli_parses_shell_close_subcommand_and_flags() {
        // `hp shell close <slug> --name <tab>`
        let m = crate::cli::command()
            .try_get_matches_from(["hp", "shell", "close", "demo", "--name", "dev", "--json", "--session", "s1"])
            .expect("hp shell close --name parses");
        let shell = m.subcommand_matches("shell").expect("shell subcommand");
        let close = shell.subcommand_matches("close").expect("close subcommand");
        assert_eq!(close.get_one::<String>("slug").map(String::as_str), Some("demo"));
        assert_eq!(close.get_one::<String>("name").map(String::as_str), Some("dev"));
        assert!(!close.get_flag("all"));
        assert!(close.get_flag("json"));
        assert_eq!(close.get_one::<String>("session").map(String::as_str), Some("s1"));

        // `hp shell close <slug> --all`
        let m = crate::cli::command()
            .try_get_matches_from(["hp", "shell", "close", "demo", "--all"])
            .expect("hp shell close --all parses");
        let close = m.subcommand_matches("shell").unwrap().subcommand_matches("close").unwrap();
        assert_eq!(close.get_one::<String>("slug").map(String::as_str), Some("demo"));
        assert_eq!(close.get_one::<String>("name"), None);
        assert!(close.get_flag("all"));

        // Must require either --name or --all, and reject both together.
        assert!(crate::cli::command().try_get_matches_from(["hp", "shell", "close", "demo"]).is_err());
        assert!(
            crate::cli::command()
                .try_get_matches_from(["hp", "shell", "close", "demo", "--name", "dev", "--all"])
                .is_err()
        );
    }

    #[test]
    fn wrap_run_command_auto_exits_on_clean_sigint_sigterm_and_keeps_prefill_unwrapped() {
        assert_eq!(
            wrap_run_command("FOO=1 npm run dev | tee out.log && echo ok; true\n"),
            "( FOO=1 npm run dev | tee out.log && echo ok; true ); __hp_rc=$?; case $__hp_rc in 0|130|143) exit 0;; esac"
        );
        assert_eq!(wrap_run_command(""), "");

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let proj = project::create(&root, "demo", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        let run_res = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions {
                name: "dev".into(),
                run: Some("PORT=3000 npm run dev".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let expected_wrapped = "( PORT=3000 npm run dev ); __hp_rc=$?; case $__hp_rc in 0|130|143) exit 0;; esac";
        assert!(
            core.calls
                .borrow()
                .iter()
                .any(|c| c.contains("send") && c.contains(&run_res.pane_id) && c.contains(expected_wrapped)),
            "--run must wrap command with case auto-exit on 0|130|143, got: {:?}",
            core.calls.borrow()
        );

        let prefill_res = open_with(
            &ctx,
            &proj.slug,
            &ShellOptions {
                name: "sudo".into(),
                prefill: Some("sudo whoami".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(
            core.prefilled.borrow().as_slice(),
            &[(prefill_res.pane_id, "sudo whoami".to_string())],
            "--prefill must remain unwrapped"
        );
    }

    #[test]
    fn close_by_name_closes_only_target_tab_and_keeps_other_tabs_in_shells() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let p1 = project::create(&root, "alpha", vec![]).unwrap();
        let p2 = project::create(&root, "beta", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        let a_dev = open_with(&ctx, &p1.slug, &ShellOptions { name: "dev".into(), ..Default::default() }, false).unwrap();
        let a_logs = open_with(&ctx, &p1.slug, &ShellOptions { name: "logs".into(), ..Default::default() }, false).unwrap();
        let b_dev = open_with(&ctx, &p2.slug, &ShellOptions { name: "dev".into(), ..Default::default() }, false).unwrap();

        let res = close_with(
            &ctx,
            &p1.slug,
            &ShellCloseOptions { name: Some("dev".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(res.slug, "alpha");
        assert_eq!(res.space_id.as_deref(), Some(a_dev.space_id.as_str()));
        assert!(!res.space_closed, "Shells Space must stay open while other tabs remain");
        assert_eq!(
            res.closed,
            vec![ClosedShell {
                tab_name: "alpha:dev".into(),
                tab_id: a_dev.tab_id,
                pane_id: a_dev.pane_id.clone(),
            }]
        );
        assert_eq!(app.spaces.borrow().len(), 1, "Shells Space still exists");
        let remaining_ids: Vec<String> = core.terminals.borrow().iter().map(|t| t.address.clone()).collect();
        assert_eq!(remaining_ids, vec![a_logs.pane_id, b_dev.pane_id]);
    }

    #[test]
    fn close_last_tab_by_name_or_all_also_closes_shells_space() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let p1 = project::create(&root, "alpha", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        // Case 1: closing the last tab via --name closes "Shells" Space too.
        let solo = open_with(&ctx, &p1.slug, &ShellOptions { name: "dev".into(), ..Default::default() }, false).unwrap();
        let res = close_with(
            &ctx,
            &p1.slug,
            &ShellCloseOptions { name: Some("dev".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(res.closed.len(), 1);
        assert_eq!(res.closed[0].pane_id, solo.pane_id);
        assert!(res.space_closed, "closing last tab via --name must close Shells Space");
        assert!(app.spaces.borrow().is_empty(), "Shells Space must be removed");
        assert!(core.terminals.borrow().is_empty());

        // Case 2: closing multiple tabs via --all when none remain also closes "Shells" Space.
        let one = open_with(&ctx, &p1.slug, &ShellOptions { name: "api".into(), ..Default::default() }, false).unwrap();
        let two = open_with(&ctx, &p1.slug, &ShellOptions { name: "web".into(), ..Default::default() }, false).unwrap();
        assert_eq!(app.spaces.borrow().len(), 1);
        let res_all = close_with(
            &ctx,
            &p1.slug,
            &ShellCloseOptions { all: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(res_all.closed.len(), 2);
        let closed_panes: Vec<&str> = res_all.closed.iter().map(|c| c.pane_id.as_str()).collect();
        assert!(closed_panes.contains(&one.pane_id.as_str()));
        assert!(closed_panes.contains(&two.pane_id.as_str()));
        assert!(res_all.space_closed, "closing all remaining tabs via --all must close Shells Space");
        assert!(app.spaces.borrow().is_empty(), "Shells Space must be removed");
        assert!(core.terminals.borrow().is_empty());
    }

    #[test]
    fn close_when_no_matching_tab_exists_succeeds_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let p1 = project::create(&root, "alpha", vec![]).unwrap();
        let p2 = project::create(&root, "beta", vec![]).unwrap();

        let core = FakeCore::new();
        let app = FakeApp::new(&core);
        let env = Env::for_test(dir.path(), &[]);
        let ctx = test_ctx(&root, &config, &env, &app);

        // No "Shells" Space exists yet.
        let no_space = close_with(
            &ctx,
            &p1.slug,
            &ShellCloseOptions { name: Some("dev".into()), ..Default::default() },
        )
        .unwrap();
        assert!(no_space.closed.is_empty());
        assert_eq!(no_space.space_id, None);
        assert!(!no_space.space_closed);

        // "Shells" Space exists with another project's tab -> closing alpha succeeds cleanly and leaves beta untouched.
        let beta = open_with(&ctx, &p2.slug, &ShellOptions { name: "dev".into(), ..Default::default() }, false).unwrap();
        let no_match = close_with(
            &ctx,
            &p1.slug,
            &ShellCloseOptions { all: true, ..Default::default() },
        )
        .unwrap();
        assert!(no_match.closed.is_empty());
        assert_eq!(no_match.space_id.as_deref(), Some(beta.space_id.as_str()));
        assert!(!no_match.space_closed);
        assert_eq!(core.terminals.borrow().len(), 1);
        assert_eq!(app.spaces.borrow().len(), 1);
    }
}
