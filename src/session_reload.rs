//! Batch-reload idle live panes for a specific harness (currently `agy`) and
//! resume their exact existing conversations without modifying `PROJECT.md`,
//! profile defaults, or generating handoff prompts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args;
use serde::Serialize;

use crate::core::{self, Agent, Core};
use crate::harness;
use crate::paths::Ctx;
use crate::profiles::{self, Config, Role};
use crate::project::{self, Coordinator, Project};
use crate::prompt_box::{self, Draft};
use crate::switch_history;
use crate::{lanes, thread};

const STALE_PLAN: &str =
    "session reload plan changed; run --preview --preview-json and confirm again";
const EXIT_TIMEOUT: Duration = Duration::from_secs(8);
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const SELF_WAIT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Args)]
pub struct Options {
    /// Target harness to reload (currently only `agy` is supported).
    #[arg(long, value_name = "HARNESS")]
    pub harness: String,
    /// Target all projects in the root (closed projects are skipped and never reopened).
    #[arg(long, conflicts_with = "projects")]
    pub all_projects: bool,
    /// Restrict reload to one or more projects (repeatable).
    #[arg(long = "project", value_name = "SLUG", conflicts_with = "all_projects")]
    pub projects: Vec<String>,
    /// Include live thread panes (enabled by default).
    #[arg(long, conflicts_with = "no_threads")]
    pub include_threads: bool,
    /// Exclude thread panes and reload only coordinator panes.
    #[arg(long, conflicts_with = "include_threads")]
    pub no_threads: bool,
    /// Print the reload plan without restarting any panes.
    #[arg(long, conflicts_with_all = ["yes", "expect_plan"])]
    pub preview: bool,
    /// Output the read-only reload plan as JSON (requires --preview).
    #[arg(long, requires = "preview", conflicts_with_all = ["yes", "expect_plan"])]
    pub preview_json: bool,
    /// Execute without interactive confirmation.
    #[arg(long, conflicts_with_all = ["preview", "preview_json"])]
    pub yes: bool,
    /// Execute only if the freshly computed plan matches this preview token.
    #[arg(long, value_name = "TOKEN", requires = "yes", conflicts_with_all = ["preview", "preview_json"])]
    pub expect_plan: Option<String>,
}

impl Options {
    fn include_threads(&self) -> bool {
        !self.no_threads
    }
}

/// Internal detached helper arguments for safely reloading the caller's own
/// pane after the rest of the batch has completed and the caller's turn ends.
#[derive(Args)]
pub struct ReloadSelfOptions {
    #[arg(long)]
    pub harness: String,
    #[arg(long)]
    pub slug: String,
    #[arg(long)]
    pub role: String,
    #[arg(long)]
    pub label: String,
    #[arg(long)]
    pub pane_id: String,
    #[arg(long)]
    pub terminal_id: String,
    #[arg(long)]
    pub socket: String,
    #[arg(long)]
    pub agent_name: String,
    #[arg(long)]
    pub profile: String,
    #[arg(long)]
    pub session_id: String,
    #[arg(long)]
    pub cwd: String,
    #[arg(long)]
    pub shell_pid: u32,
    #[arg(long)]
    pub source_pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct TargetView {
    project: String,
    slug: String,
    role: String,
    label: String,
    pane_id: String,
    profile: String,
    session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct SkippedView {
    project: String,
    slug: String,
    role: String,
    label: String,
    pane_id: String,
    reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct PreviewJson {
    plan_token: String,
    text: String,
    noop: bool,
    targets: Vec<TargetView>,
    skipped: Vec<SkippedView>,
}

#[derive(Clone, Debug)]
struct Target {
    project: String,
    slug: String,
    role: Role,
    label: String,
    pane_id: String,
    terminal_id: String,
    socket: String,
    agent_name: String,
    profile: String,
    session_id: String,
    cwd: String,
    shell_pid: u32,
    source_pid: u32,
    launch_args: Vec<String>,
    is_self: bool,
}

impl Target {
    fn role_str(&self) -> &'static str {
        match self.role {
            Role::Coordinator => "coordinator",
            Role::Thread => "thread",
        }
    }

    fn view(&self) -> TargetView {
        TargetView {
            project: self.project.clone(),
            slug: self.slug.clone(),
            role: self.role_str().to_string(),
            label: self.label.clone(),
            pane_id: self.pane_id.clone(),
            profile: self.profile.clone(),
            session_id: self.session_id.clone(),
        }
    }
}

#[derive(Clone, Debug)]
struct Plan {
    harness: String,
    include_threads: bool,
    targets: Vec<Target>,
    skipped: Vec<SkippedView>,
    plan_token: String,
}

impl Plan {
    fn preview_text(&self) -> String {
        let mut out = String::new();
        let threads_mode = if self.include_threads { "included" } else { "excluded" };
        out.push_str(&format!(
            "Session reload plan (harness: {}, threads: {threads_mode})\n\n",
            self.harness
        ));
        out.push_str(&format!("Targets to reload ({}):\n", self.targets.len()));
        if self.targets.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for t in &self.targets {
                let self_note = if t.is_self {
                    " (caller pane; will reload last)"
                } else {
                    ""
                };
                out.push_str(&format!(
                    "  - {} ({}) [{} {}] pane={} profile={} session={}{}\n",
                    t.project,
                    t.slug,
                    t.role_str(),
                    t.label,
                    t.pane_id,
                    t.profile,
                    t.session_id,
                    self_note
                ));
            }
        }
        if !self.skipped.is_empty() {
            out.push_str(&format!("\nSkipped ({}):\n", self.skipped.len()));
            for s in &self.skipped {
                let role_part = if s.label.is_empty() {
                    format!("[{}]", s.role)
                } else {
                    format!("[{} {}]", s.role, s.label)
                };
                let pane_part = if s.pane_id.is_empty() {
                    String::new()
                } else {
                    format!(" pane={}", s.pane_id)
                };
                out.push_str(&format!(
                    "  - {} ({}) {}{} reason={}\n",
                    s.project, s.slug, role_part, pane_part, s.reason
                ));
            }
        }
        out.push('\n');
        if self.targets.is_empty() {
            out.push_str("Action: nothing to reload.\n");
        } else {
            out.push_str(&format!(
                "Action: gracefully restart {} idle {} pane(s) and resume their existing conversations. No PROJECT.md or profile defaults will be modified.\n",
                self.targets.len(),
                self.harness
            ));
        }
        out
    }

    fn preview_json(&self) -> PreviewJson {
        PreviewJson {
            plan_token: self.plan_token.clone(),
            text: self.preview_text(),
            noop: self.targets.is_empty(),
            targets: self.targets.iter().map(Target::view).collect(),
            skipped: self.skipped.clone(),
        }
    }
}

fn normalize_harness(raw: &str) -> Result<String> {
    let canonical = harness::canonical_kind(raw.trim());
    if canonical != "agy" {
        bail!("unsupported harness `{raw}`: currently only `--harness agy` is supported");
    }
    Ok(canonical.to_string())
}

fn validate_projects(ctx: &Ctx, slugs: &[String]) -> Result<()> {
    if slugs.is_empty() {
        return Ok(());
    }
    let known = project::list_slugs(&ctx.root);
    let mut missing: Vec<&str> = Vec::new();
    for slug in slugs {
        if !known.iter().any(|k| k == slug) && !missing.contains(&slug.as_str()) {
            missing.push(slug);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let available = if known.is_empty() {
        "(none)".to_string()
    } else {
        known.join(", ")
    };
    bail!(
        "unknown project{}: {}\navailable projects: {}",
        if missing.len() == 1 { "" } else { "s" },
        missing.join(", "),
        available
    );
}

fn resolve_slugs(ctx: &Ctx, options: &Options) -> Result<Vec<String>> {
    if !options.all_projects && options.projects.is_empty() {
        bail!("pass --all-projects or --project <slug>");
    }
    if options.all_projects {
        return Ok(project::list_slugs(&ctx.root));
    }
    validate_projects(ctx, &options.projects)?;
    let normalized: BTreeSet<String> = options.projects.iter().cloned().collect();
    Ok(normalized.into_iter().collect())
}

fn is_shell(fate: &core::TerminalFate, pid: Option<u32>) -> bool {
    fate.live()
        && pid.is_some()
        && fate.pid == pid
        && fate.foreground_pid == pid
        && matches!(
            fate.foreground_name.as_str(),
            "bash" | "zsh" | "fish" | "sh" | "dash" | "ksh" | "tcsh" | "nu"
        )
}

fn live_source(fate: &core::TerminalFate) -> bool {
    fate.live() && fate.reported && fate.foreground_pid.is_some() && fate.foreground_pid != fate.pid
}

fn can_exit_status(state: &str) -> bool {
    core::ready_state(state) || state == "error"
}

fn is_self_pane(ctx: &Ctx, socket: &str, terminal_id: &str) -> bool {
    !terminal_id.is_empty()
        && ctx.env.this_terminal() == Some(terminal_id)
        && core::same_session(socket, ctx.env.this_session())
}

fn resolve_agy_session_id(
    ctx: &Ctx,
    agent: &Agent,
    fate: &core::TerminalFate,
    cwd: &str,
    fallback_recorded: &str,
    is_self: bool,
) -> Option<String> {
    let reported = agent.session_id();
    if crate::agents::is_agy_session_id(reported) {
        return Some(reported.to_string());
    }
    if is_self
        && let Ok(env_id) = std::env::var("ANTIGRAVITY_CONVERSATION_ID")
        && crate::agents::is_agy_session_id(env_id.trim())
    {
        return Some(env_id.trim().to_string());
    }
    if let Some(pid) = fate.foreground_pid {
        let store = switch_history::running_store(ctx, "agy", cwd, &fate.foreground_args);
        if let Some(id) = switch_history::running_agy_id(
            ctx,
            store.as_ref(),
            cwd,
            pid,
            &fate.foreground_args,
        ) && crate::agents::is_agy_session_id(&id)
        {
            return Some(id);
        }
    }
    if crate::agents::is_agy_session_id(fallback_recorded) {
        return Some(fallback_recorded.to_string());
    }
    None
}

fn effective_profile_name(
    config: &Config,
    recorded_profile: &str,
    project_default: &str,
) -> String {
    if !recorded_profile.is_empty() {
        return recorded_profile.to_string();
    }
    if !project_default.is_empty()
        && config
            .get(project_default)
            .is_some_and(|p| p.agent() == "agy")
    {
        return project_default.to_string();
    }
    "agy".to_string()
}

fn build_launch_args(
    ctx: &Ctx,
    project: &Project,
    config: &Config,
    role: Role,
    profile_name: &str,
    legacy_thread_args: &[String],
    cwd: &str,
    session_id: &str,
) -> Result<Vec<String>> {
    let (settings, _) = project.read_project_md()?;
    let safety = project.safety(&ctx.config_dir)?;
    let role_args = match role {
        Role::Coordinator => &safety.coordinator_agent_args,
        Role::Thread => &safety.thread_agent_args,
    };
    let legacy = profiles::legacy_agent(config, &settings, role);
    let base_args = if role == Role::Thread
        && profile_name == "agy"
        && !legacy_thread_args.is_empty()
    {
        let (model, _) = crate::agents::split_model_args("agy", legacy_thread_args);
        let builtin = config
            .get("agy")
            .filter(|p| p.builtin)
            .map(|p| profiles::launch_args(&p, role_args, &legacy))
            .unwrap_or_default();
        [builtin, model].concat()
    } else {
        let profile = config
            .get(profile_name)
            .filter(|p| p.agent() == "agy")
            .with_context(|| {
                format!("agy profile `{profile_name}` is not available in configuration")
            })?;
        profiles::launch_args(&profile, role_args, &legacy)
    };
    let expanded = profiles::expand_home(&base_args, &ctx.env.home);
    let mut launch = safety.launch_args("agy", &expanded, Some(Path::new(cwd)));
    if crate::coordinator::names_a_session(&launch) {
        bail!("launch arguments already specify a session");
    }
    let resume = crate::agents::resume_args("agy", session_id)
        .context("session ID is not a valid agy UUIDv4")?;
    launch.extend(resume);
    Ok(launch)
}

fn role_order(role: &str) -> u8 {
    match role {
        "coordinator" => 0,
        "thread" => 1,
        _ => 2,
    }
}

fn compute_plan_token(
    harness_kind: &str,
    all_projects: bool,
    include_threads: bool,
    slugs: &[String],
    targets: &[Target],
    skipped: &[SkippedView],
) -> Result<String> {
    #[derive(Serialize)]
    struct TargetToken<'a> {
        slug: &'a str,
        role: &'a str,
        label: &'a str,
        pane_id: &'a str,
        terminal_id: &'a str,
        shell_pid: u32,
        source_pid: u32,
        profile: &'a str,
        session_id: &'a str,
        cwd: &'a str,
        launch_args: &'a [String],
        is_self: bool,
    }

    let target_tokens: Vec<TargetToken<'_>> = targets
        .iter()
        .map(|t| TargetToken {
            slug: &t.slug,
            role: t.role_str(),
            label: &t.label,
            pane_id: &t.pane_id,
            terminal_id: &t.terminal_id,
            shell_pid: t.shell_pid,
            source_pid: t.source_pid,
            profile: &t.profile,
            session_id: &t.session_id,
            cwd: &t.cwd,
            launch_args: &t.launch_args,
            is_self: t.is_self,
        })
        .collect();
    let payload = serde_json::to_vec(&(
        harness_kind,
        all_projects,
        include_threads,
        slugs,
        &target_tokens,
        skipped,
    ))?;
    Ok(format!("hp-reload-v1-{}", thread::sha256_hex(&payload)))
}

struct Candidate<'a> {
    role: Role,
    label: String,
    profile_name: String,
    legacy_thread_args: Vec<String>,
    fallback_session: String,
    pre_skip_reason: Option<&'static str>,
    agent: &'a Agent,
}

fn evaluate_candidate(
    ctx: &Ctx,
    config: &Config,
    project: &Project,
    project_name: &str,
    socket: &str,
    herdr: &Core,
    target_harness: &str,
    cand: Candidate<'_>,
    targets: &mut Vec<Target>,
    skipped: &mut Vec<SkippedView>,
) -> Result<()> {
    let agent = cand.agent;
    if harness::canonical_kind(&agent.agent) != target_harness {
        return Ok(());
    }
    let fate = match herdr.terminal_fate(&agent.pane_id) {
        Ok(fate) => fate,
        Err(_) => {
            skipped.push(SkippedView {
                project: project_name.to_string(),
                slug: project.slug.clone(),
                role: match cand.role {
                    Role::Coordinator => "coordinator",
                    Role::Thread => "thread",
                }
                .to_string(),
                label: cand.label,
                pane_id: agent.pane_id.clone(),
                reason: "unreadable_terminal".to_string(),
            });
            return Ok(());
        }
    };
    if is_shell(&fate, fate.pid) {
        return Ok(());
    }

    let role_str = match cand.role {
        Role::Coordinator => "coordinator",
        Role::Thread => "thread",
    };
    let push_skip = |skipped: &mut Vec<SkippedView>, reason: &str| {
        skipped.push(SkippedView {
            project: project_name.to_string(),
            slug: project.slug.clone(),
            role: role_str.to_string(),
            label: cand.label.clone(),
            pane_id: agent.pane_id.clone(),
            reason: reason.to_string(),
        });
    };

    if let Some(reason) = cand.pre_skip_reason {
        push_skip(skipped, reason);
        return Ok(());
    }

    let cwd = core::own_dir(&agent.cwd, &agent.foreground_cwd).to_string();
    if !live_source(&fate)
        || harness::canonical_kind(&fate.status_app) != target_harness
        || agent.name.is_empty()
        || agent.terminal_id.is_empty()
        || cwd.is_empty()
    {
        push_skip(skipped, "unverified_process");
        return Ok(());
    }

    let is_self = is_self_pane(ctx, socket, &agent.terminal_id);

    // (a) Verify pane is idle (not working / mid-turn). The caller's own pane
    // is expected to be `working` while executing this command; it will be
    // handled last via a detached worker that waits for the turn to settle.
    if !is_self && !can_exit_status(&agent.agent_status) {
        let reason = match agent.agent_status.as_str() {
            "working" => "working",
            "blocked" => "blocked",
            "" => "not_idle",
            other => other,
        };
        push_skip(skipped, reason);
        return Ok(());
    }

    // (b) Verify no unsaved human draft in input box (and no trust screen).
    let screen = herdr.agent_screen(&agent.pane_id).ok();
    if let Some(screen) = screen.as_deref()
        && crate::trust_screen::detect(target_harness, screen).is_some()
    {
        push_skip(skipped, "trust_screen");
        return Ok(());
    }
    let draft = screen
        .as_deref()
        .map_or(Draft::Unknown, |s| prompt_box::check(target_harness, s));
    match draft {
        Draft::Empty => {}
        Draft::Typed => {
            push_skip(skipped, "has_draft");
            return Ok(());
        }
        Draft::Unknown => {
            push_skip(skipped, "unreadable_input_box");
            return Ok(());
        }
    }

    // (c) Verify valid agy conversation UUIDv4.
    let Some(session_id) =
        resolve_agy_session_id(ctx, agent, &fate, &cwd, &cand.fallback_session, is_self)
    else {
        push_skip(skipped, "missing_session_id");
        return Ok(());
    };

    let launch_args = match build_launch_args(
        ctx,
        project,
        config,
        cand.role,
        &cand.profile_name,
        &cand.legacy_thread_args,
        &cwd,
        &session_id,
    ) {
        Ok(args) => args,
        Err(_) => {
            push_skip(skipped, "profile_unavailable");
            return Ok(());
        }
    };

    let (Some(shell_pid), Some(source_pid)) = (fate.pid, fate.foreground_pid) else {
        push_skip(skipped, "unverified_process");
        return Ok(());
    };

    targets.push(Target {
        project: project_name.to_string(),
        slug: project.slug.clone(),
        role: cand.role,
        label: cand.label,
        pane_id: agent.pane_id.clone(),
        terminal_id: agent.terminal_id.clone(),
        socket: socket.to_string(),
        agent_name: agent.name.clone(),
        profile: cand.profile_name,
        session_id,
        cwd,
        shell_pid,
        source_pid,
        launch_args,
        is_self,
    });
    Ok(())
}

fn build_plan(ctx: &Ctx, options: &Options) -> Result<Plan> {
    let target_harness = normalize_harness(&options.harness)?;
    let slugs = resolve_slugs(ctx, options)?;
    let include_threads = options.include_threads();
    let config = profiles::load(&ctx.config_dir)?;

    let mut views: BTreeMap<String, Option<(Vec<Agent>, Vec<core::Pane>)>> = BTreeMap::new();
    let mut targets = Vec::new();
    let mut skipped = Vec::new();

    for slug in &slugs {
        let project = Project::load(&ctx.root, slug)?;
        let (settings, _) = project.read_project_md()?;
        let project_name = if settings.name.trim().is_empty() {
            project.slug.clone()
        } else {
            settings.name.clone()
        };

        match crate::lifecycle::launch_paused(&project) {
            Ok(true) => {
                skipped.push(SkippedView {
                    project: project_name,
                    slug: slug.clone(),
                    role: "project".to_string(),
                    label: String::new(),
                    pane_id: String::new(),
                    reason: "closed_project".to_string(),
                });
                continue;
            }
            Ok(false) => {}
            Err(_) => {
                skipped.push(SkippedView {
                    project: project_name,
                    slug: slug.clone(),
                    role: "project".to_string(),
                    label: String::new(),
                    pane_id: String::new(),
                    reason: "close_state_unreadable".to_string(),
                });
                continue;
            }
        }

        if crate::lifecycle::profile_switch_pending(&project) {
            skipped.push(SkippedView {
                project: project_name,
                slug: slug.clone(),
                role: "project".to_string(),
                label: String::new(),
                pane_id: String::new(),
                reason: "profile_switch_pending".to_string(),
            });
            continue;
        }

        let record = project.coordinator().unwrap_or_else(|| Coordinator {
            socket: ctx.env.this_session().into(),
            ..Default::default()
        });
        let socket = core::session_key(&record.socket);
        let herdr = Core::new(ctx.env.hc_bin(), &socket, ctx.runner);
        let view = views.entry(socket.clone()).or_insert_with(|| {
            if !herdr.reachable() {
                return None;
            }
            herdr.lists().ok()
        });
        let Some((base_agents, panes)) = view.as_ref() else {
            continue;
        };

        let mut agents: Vec<Agent> = base_agents
            .iter()
            .filter(|a| a.reporting())
            .cloned()
            .collect();
        let registry = lanes::Registry::for_project(&project);
        let project_threads = thread::list(&project);
        let recorded_panes: BTreeSet<String> = registry
            .lanes
            .iter()
            .filter(|l| l.is_open())
            .map(|l| l.pane_id.clone())
            .chain(
                project_threads
                    .iter()
                    .filter(|t| t.status != thread::Status::Resolved && !t.is_queued())
                    .map(|t| t.pane_id.clone()),
            )
            .chain(std::iter::once(record.pane_id.clone()))
            .filter(|p| !p.is_empty())
            .collect();

        for pane in panes.iter().filter(|p| recorded_panes.contains(&p.pane_id)) {
            if !agents.iter().any(|a| a.pane_id == pane.pane_id)
                && let Ok(Some(agent)) = herdr.terminal_agent(&pane.pane_id)
                && agent.reporting()
            {
                agents.push(agent);
            }
        }

        let mut seen_panes: BTreeSet<String> = BTreeSet::new();

        // 1. Live coordinator panes across open lanes.
        let resolutions = lanes::classify_all(&project, &record, &agents);
        for (agent, resolution) in agents.iter().zip(&resolutions) {
            let Some(lane_id) = resolution.lane_id() else {
                continue;
            };
            let Some(lane) = registry.get(lane_id).filter(|l| l.is_open()) else {
                continue;
            };
            if !seen_panes.insert(agent.pane_id.clone()) {
                continue;
            }
            let instance = registry.coordinator_for(&project, lane);
            let count = resolutions
                .iter()
                .filter(|r| r.lane_id() == Some(lane_id))
                .count();
            let pre_skip_reason = if count != 1 {
                Some("ambiguous_lane_instance")
            } else {
                None
            };
            let label = if !lane.name.is_empty() {
                lane.name.clone()
            } else {
                lane.id.clone()
            };
            let profile_name =
                effective_profile_name(&config, &instance.profile, &settings.coordinator_profile);
            let fallback_session = if instance.agent_session_kind.is_empty()
                || harness::canonical_kind(&instance.agent_session_kind) == target_harness
            {
                instance.agent_session.clone()
            } else {
                String::new()
            };
            evaluate_candidate(
                ctx,
                &config,
                &project,
                &project_name,
                &socket,
                &herdr,
                &target_harness,
                Candidate {
                    role: Role::Coordinator,
                    label,
                    profile_name,
                    legacy_thread_args: Vec::new(),
                    fallback_session,
                    pre_skip_reason,
                    agent,
                },
                &mut targets,
                &mut skipped,
            )?;
        }

        // 2. Live thread panes when --include-threads is enabled (default).
        if include_threads {
            for t in &project_threads {
                if !matches!(
                    t.status,
                    thread::Status::Open | thread::Status::Starting | thread::Status::Failed
                ) || t.is_queued()
                {
                    continue;
                }
                let Some(agent) = agents.iter().find(|a| thread::agent_matches(t, a)) else {
                    continue;
                };
                if !seen_panes.insert(agent.pane_id.clone()) {
                    continue;
                }
                let pre_skip_reason = if t.kind == thread::Kind::Adopted {
                    Some("adopted_thread")
                } else if t.prompt_pending || t.status == thread::Status::Starting {
                    Some("thread_starting")
                } else {
                    None
                };
                let profile_name = if !t.profile.is_empty() {
                    t.profile.clone()
                } else if !t.agent_args.is_empty() {
                    "agy".to_string()
                } else {
                    effective_profile_name(&config, "", &settings.thread_profile)
                };
                let fallback_session = t
                    .native_session
                    .as_ref()
                    .filter(|s| harness::canonical_kind(&s.kind) == target_harness)
                    .map(|s| s.id.clone())
                    .unwrap_or_default();
                evaluate_candidate(
                    ctx,
                    &config,
                    &project,
                    &project_name,
                    &socket,
                    &herdr,
                    &target_harness,
                    Candidate {
                        role: Role::Thread,
                        label: t.id.clone(),
                        profile_name,
                        legacy_thread_args: t.agent_args.clone(),
                        fallback_session,
                        pre_skip_reason,
                        agent,
                    },
                    &mut targets,
                    &mut skipped,
                )?;
            }
        }
    }

    // Deterministic ordering: non-self targets first, caller's own pane ALWAYS last.
    targets.sort_by(|a, b| {
        a.is_self
            .cmp(&b.is_self)
            .then_with(|| a.slug.cmp(&b.slug))
            .then_with(|| role_order(a.role_str()).cmp(&role_order(b.role_str())))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.pane_id.cmp(&b.pane_id))
    });
    skipped.sort_by(|a, b| {
        a.slug
            .cmp(&b.slug)
            .then_with(|| role_order(&a.role).cmp(&role_order(&b.role)))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.pane_id.cmp(&b.pane_id))
            .then_with(|| a.reason.cmp(&b.reason))
    });

    let plan_token = compute_plan_token(
        &target_harness,
        options.all_projects,
        include_threads,
        &slugs,
        &targets,
        &skipped,
    )?;

    Ok(Plan {
        harness: target_harness,
        include_threads,
        targets,
        skipped,
        plan_token,
    })
}

fn acquire_gate(project: &Project) -> Result<File> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match project.try_terminal_transition(true) {
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(150)),
            result => return result,
        }
    }
}

fn wait_reloaded_ready(herdr: &Core, target: &Target, harness_kind: &str) -> Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut settled_since: Option<(u32, Instant)> = None;
    loop {
        let terminal = herdr.fresh_terminal(&target.pane_id)?;
        let fate = Core::term_to_fate(&terminal);
        let agent = Core::term_to_agent(&terminal);
        let matches = agent.terminal_id == target.terminal_id
            && agent.name == target.agent_name
            && harness::canonical_kind(&agent.agent) == harness_kind
            && fate.pid == Some(target.shell_pid)
            && fate.foreground_pid != Some(target.source_pid)
            && live_source(&fate)
            && harness::canonical_kind(&fate.status_app) == harness_kind;

        if matches
            && let Some(pid) = fate.foreground_pid
            && let Ok(screen) = herdr.agent_screen(&target.pane_id)
        {
            if let Some(reason) = crate::trust_screen::detect(harness_kind, &screen) {
                bail!("reloaded pane is waiting at a trust dialog: {reason}");
            }
            if screen.contains(&format!("conversation {:?} not found", target.session_id)) {
                bail!(
                    "agy reported conversation `{}` not found",
                    target.session_id
                );
            }
            if agent.ready() && prompt_box::check(harness_kind, &screen) == Draft::Empty {
                match settled_since {
                    Some((prev_pid, since)) if prev_pid == pid => {
                        if since.elapsed() >= Duration::from_secs(1) {
                            return Ok(());
                        }
                    }
                    _ => settled_since = Some((pid, Instant::now())),
                }
            } else {
                settled_since = None;
            }
        } else {
            settled_since = None;
        }

        if Instant::now() >= deadline {
            bail!("reloaded agy process did not settle at an empty input box in time");
        }
        std::thread::sleep(Duration::from_millis(350));
    }
}

fn reload_one_pane(
    ctx: &Ctx,
    target: &Target,
    harness_kind: &str,
    wait_for_idle: bool,
) -> Result<()> {
    let project = Project::load(&ctx.root, &target.slug)?;
    if crate::lifecycle::launch_paused(&project)? {
        bail!("project was closed before reload");
    }
    if crate::lifecycle::profile_switch_pending(&project) {
        bail!("project has a profile switch in progress");
    }
    let _gate = acquire_gate(&project)?;

    let herdr = Core::new(ctx.env.hc_bin(), &target.socket, ctx.runner);

    // If waiting for the caller pane's turn to end, poll until it becomes idle
    // with an empty prompt box before sending `/exit`.
    let agent = if wait_for_idle {
        let deadline = Instant::now() + SELF_WAIT_IDLE_TIMEOUT;
        loop {
            let fate = herdr.terminal_fate(&target.pane_id)?;
            let pane = herdr.pane_get(&target.pane_id)?;
            if !fate.live()
                || pane.terminal_id != target.terminal_id
                || fate.pid != Some(target.shell_pid)
                || fate.foreground_pid != Some(target.source_pid)
            {
                bail!("caller pane changed or exited before reload");
            }
            let Some(agent) = herdr.terminal_agent(&target.pane_id)? else {
                bail!("caller pane disappeared");
            };
            if can_exit_status(&agent.agent_status) {
                let screen = herdr.agent_screen(&target.pane_id).ok();
                if let Some(screen) = screen.as_deref()
                    && crate::trust_screen::detect(harness_kind, screen).is_none()
                    && prompt_box::check(harness_kind, screen) == Draft::Empty
                {
                    break agent;
                }
            }
            if Instant::now() >= deadline {
                bail!("caller pane did not become idle in time");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    } else {
        let fate = herdr.terminal_fate(&target.pane_id)?;
        let pane = herdr.pane_get(&target.pane_id)?;
        if !fate.live()
            || pane.terminal_id != target.terminal_id
            || fate.pid != Some(target.shell_pid)
        {
            bail!("pane closed or was reassigned");
        }
        let agent = herdr
            .terminal_agent(&target.pane_id)?
            .context("pane disappeared")?;
        if agent.terminal_id != target.terminal_id
            || agent.name != target.agent_name
            || harness::canonical_kind(&agent.agent) != harness_kind
            || fate.foreground_pid != Some(target.source_pid)
            || !live_source(&fate)
            || harness::canonical_kind(&fate.status_app) != harness_kind
        {
            bail!("running process or pane identity changed since preview");
        }
        if !can_exit_status(&agent.agent_status) {
            bail!("pane became busy ({})", agent.agent_status);
        }
        let screen = herdr.agent_screen(&target.pane_id).ok();
        if let Some(screen) = screen.as_deref()
            && crate::trust_screen::detect(harness_kind, screen).is_some()
        {
            bail!("pane is showing a trust prompt");
        }
        match screen
            .as_deref()
            .map_or(Draft::Unknown, |s| prompt_box::check(harness_kind, s))
        {
            Draft::Empty => {}
            Draft::Typed => bail!("pane has an unsent draft"),
            Draft::Unknown => bail!("pane input box could not be verified"),
        }
        agent
    };

    if !Path::new(&target.cwd).is_dir() {
        bail!("working directory `{}` is unavailable", target.cwd);
    }

    // Gracefully exit running agy.
    herdr.switch_exit(&target.pane_id, "/exit", &agent.agent_status)?;
    let exit_deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        let fate = herdr.terminal_fate(&target.pane_id)?;
        if is_shell(&fate, Some(target.shell_pid)) {
            break;
        }
        if Instant::now() >= exit_deadline {
            bail!("agy did not return to its shell within {}s", EXIT_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // Re-launch agy with the exact existing profile/model/settings/cwd and
    // `--conversation <same-uuid>`, preserving `hp_session`.
    let session_label = [(core::L_SESSION.to_string(), target.session_id.clone())];
    let _ = herdr.set_labels(&target.pane_id, &session_label);
    herdr.agent_start_in(
        &target.agent_name,
        harness_kind,
        &target.pane_id,
        &target.launch_args,
        Some(&target.cwd),
    )?;
    wait_reloaded_ready(&herdr, target, harness_kind)?;
    let _ = herdr.set_labels(&target.pane_id, &session_label);
    Ok(())
}

#[cfg(unix)]
unsafe extern "C" {
    fn setsid() -> i32;
}

fn spawn_detached_self_reload(ctx: &Ctx, target: &Target, harness_kind: &str) -> Result<()> {
    let binary = crate::paths::binary()?;
    let mut command = Command::new(binary);
    command
        .arg("--root")
        .arg(&ctx.root)
        .args([
            "session",
            "reload-self",
            "--harness",
            harness_kind,
            "--slug",
            &target.slug,
            "--role",
            target.role_str(),
            "--label",
            &target.label,
            "--pane-id",
            &target.pane_id,
            "--terminal-id",
            &target.terminal_id,
            "--socket",
            &target.socket,
            "--agent-name",
            &target.agent_name,
            "--profile",
            &target.profile,
            "--session-id",
            &target.session_id,
            "--cwd",
            &target.cwd,
            "--shell-pid",
            &target.shell_pid.to_string(),
            "--source-pid",
            &target.source_pid.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in [
        "HERDR_SOCKET_PATH",
        "HERDR_SESSION",
        "HERDR_PANE_ID",
        "HERDR_TAB_ID",
        "HERDR_WORKSPACE_ID",
        "HC_TERMINAL_ID",
        "ANTIGRAVITY_CONVERSATION_ID",
    ] {
        command.env_remove(key);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
    }
    command
        .spawn()
        .context("could not spawn detached self-pane reload helper")?;
    Ok(())
}

fn confirm_interactive(count: usize, harness_kind: &str) -> Result<bool> {
    profiles::require_person()?;
    print!("Reload {count} idle {harness_kind} pane(s)? [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

pub fn run(ctx: &Ctx, options: Options) -> Result<()> {
    let plan = build_plan(ctx, &options)?;

    if options.preview_json {
        println!("{}", serde_json::to_string(&plan.preview_json())?);
        return Ok(());
    }
    if options.preview {
        print!("{}", plan.preview_text());
        return Ok(());
    }

    if let Some(expected) = options.expect_plan.as_deref()
        && plan.plan_token != expected
    {
        bail!("{STALE_PLAN}");
    }

    if plan.targets.is_empty() {
        println!("Session reload summary (harness: {}):", plan.harness);
        println!("Reloaded (0): no eligible {} panes to reload.", plan.harness);
        if !plan.skipped.is_empty() {
            println!("Skipped ({}):", plan.skipped.len());
            for s in &plan.skipped {
                let role_part = if s.label.is_empty() {
                    format!("[{}]", s.role)
                } else {
                    format!("[{} {}]", s.role, s.label)
                };
                let pane_part = if s.pane_id.is_empty() {
                    String::new()
                } else {
                    format!(" pane={}", s.pane_id)
                };
                println!(
                    "  - {} ({}) {}{} reason={}",
                    s.project, s.slug, role_part, pane_part, s.reason
                );
            }
        }
        return Ok(());
    }

    if !options.yes {
        print!("{}", plan.preview_text());
        if !confirm_interactive(plan.targets.len(), &plan.harness)? {
            println!("Cancelled.");
            return Ok(());
        }
    }

    let mut reloaded: Vec<(&Target, bool)> = Vec::new();
    let mut failed: Vec<(&Target, String)> = Vec::new();

    for target in &plan.targets {
        if target.is_self {
            match spawn_detached_self_reload(ctx, target, &plan.harness) {
                Ok(()) => reloaded.push((target, true)),
                Err(err) => failed.push((target, format!("{err:#}"))),
            }
        } else {
            match reload_one_pane(ctx, target, &plan.harness, false) {
                Ok(()) => reloaded.push((target, false)),
                Err(err) => failed.push((target, format!("{err:#}"))),
            }
        }
    }

    println!("Session reload summary (harness: {}):", plan.harness);
    println!("Reloaded ({}):", reloaded.len());
    for (t, deferred) in &reloaded {
        let note = if *deferred {
            " (deferred: caller pane will reload once this turn finishes)"
        } else {
            ""
        };
        println!(
            "  - {} ({}) [{} {}] pane={} session={}{}",
            t.project,
            t.slug,
            t.role_str(),
            t.label,
            t.pane_id,
            t.session_id,
            note
        );
    }
    println!("Skipped ({}):", plan.skipped.len());
    for s in &plan.skipped {
        let role_part = if s.label.is_empty() {
            format!("[{}]", s.role)
        } else {
            format!("[{} {}]", s.role, s.label)
        };
        let pane_part = if s.pane_id.is_empty() {
            String::new()
        } else {
            format!(" pane={}", s.pane_id)
        };
        println!(
            "  - {} ({}) {}{} reason={}",
            s.project, s.slug, role_part, pane_part, s.reason
        );
    }
    if !failed.is_empty() {
        println!("Failed ({}):", failed.len());
        for (t, reason) in &failed {
            println!(
                "  - {} ({}) [{} {}] pane={} error={}",
                t.project,
                t.slug,
                t.role_str(),
                t.label,
                t.pane_id,
                reason
            );
        }
        bail!(
            "{} pane(s) failed to reload; see summary above",
            failed.len()
        );
    }
    Ok(())
}

pub fn run_self(ctx: &Ctx, options: ReloadSelfOptions) -> Result<()> {
    let harness_kind = normalize_harness(&options.harness)?;
    let role = Role::parse(&options.role)?;
    let project = Project::load(&ctx.root, &options.slug)?;
    let config = profiles::load(&ctx.config_dir)?;
    let legacy_thread_args = if role == Role::Thread {
        thread::load(&project, &options.label)
            .map(|t| t.agent_args)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let launch_args = build_launch_args(
        ctx,
        &project,
        &config,
        role,
        &options.profile,
        &legacy_thread_args,
        &options.cwd,
        &options.session_id,
    )?;
    let target = Target {
        project: options.slug.clone(),
        slug: options.slug,
        role,
        label: options.label,
        pane_id: options.pane_id,
        terminal_id: options.terminal_id,
        socket: options.socket,
        agent_name: options.agent_name,
        profile: options.profile,
        session_id: options.session_id,
        cwd: options.cwd,
        shell_pid: options.shell_pid,
        source_pid: options.source_pid,
        launch_args,
        is_self: true,
    };
    reload_one_pane(ctx, &target, &harness_kind, true)
}
