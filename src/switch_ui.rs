//! Terminal UI for `hp profile switch`: interactive pickers (`inquire`),
//! single-pass plan preview (`render_plan`), compact execution results
//! (`render_outcome`), and ANSI styling with automatic plain-text fallback.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::IsTerminal as _;

use anyhow::Result;
use crossterm::style::Stylize as _;
use inquire::validator::Validation;
use inquire::{Confirm, InquireError, MultiSelect, Select};

use crate::core::{self, Agent, Core};
use crate::paths::Ctx;
use crate::profile_switch::{
    DefaultEdit, Item, Job, Phase, ProjectPlan, Scope, incomplete, source_can_exit,
};
use crate::profiles::Profile;
use crate::project::{self, Coordinator, Project};
use crate::{lanes, thread};

const RULE: &str = "────────────────────────────────────────────────────────────";

/// Terminal styling helper. Automatically degrades to plain text (no ANSI
/// escape codes) when stdout is not a TTY or `NO_COLOR` is set.
#[derive(Clone, Copy)]
pub(crate) struct Style {
    color: bool,
}

impl Style {
    pub(crate) fn detect() -> Self {
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        Self { color }
    }

    #[cfg(test)]
    pub(crate) fn plain() -> Self {
        Self { color: false }
    }

    pub(crate) fn title(&self, text: &str) -> String {
        if self.color {
            format!("{}", text.cyan().bold())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn heading(&self, text: &str) -> String {
        if self.color {
            format!("{}", text.bold())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn ok(&self, text: &str) -> String {
        if self.color {
            format!("{}", text.green())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn warn(&self, text: &str) -> String {
        if self.color {
            format!("{}", text.yellow())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn err(&self, text: &str) -> String {
        if self.color {
            format!("{}", text.red())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn dim(&self, text: &str) -> String {
        if self.color {
            format!("{}", text.dark_grey())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn accent(&self, text: &str) -> String {
        if self.color {
            format!("{}", text.cyan())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn rule(&self) -> String {
        self.dim(RULE)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ProjectStatus {
    Opened,
    Unopened,
    Closed,
}

impl ProjectStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Opened => "已打开",
            Self::Unopened => "未打开",
            Self::Closed => "已关闭",
        }
    }
}

#[derive(Clone)]
pub(crate) struct ProjectSummary {
    pub(crate) slug: String,
    pub(crate) status: ProjectStatus,
    pub(crate) coordinator_profile: String,
    pub(crate) thread_profile: String,
}

impl ProjectSummary {
    fn profile_note(&self) -> String {
        let coord = if self.coordinator_profile.is_empty() {
            "未设置"
        } else {
            self.coordinator_profile.as_str()
        };
        let thr = if self.thread_profile.is_empty() {
            "未设置"
        } else {
            self.thread_profile.as_str()
        };
        if coord == thr {
            coord.to_string()
        } else {
            format!("coord: {coord} · thread: {thr}")
        }
    }
}

/// Collect lightweight status and default-profile metadata for all registered
/// projects (or a filtered subset when `only` is non-empty).
pub(crate) fn collect_project_summaries(ctx: &Ctx, only: &[String]) -> Vec<ProjectSummary> {
    let slugs: Vec<String> = if only.is_empty() {
        project::list_slugs(&ctx.root)
    } else {
        only.to_vec()
    };
    let mut views: BTreeMap<String, Option<(Vec<Agent>, Vec<core::Pane>)>> = BTreeMap::new();
    let mut out = Vec::new();
    for slug in slugs {
        let Ok(project) = Project::load(&ctx.root, &slug) else {
            continue;
        };
        let (coordinator_profile, thread_profile) = project
            .read_project_md()
            .map(|(s, _)| (s.coordinator_profile, s.thread_profile))
            .unwrap_or_default();
        let closed = matches!(crate::lifecycle::launch_paused(&project), Ok(true));
        let status = if closed {
            ProjectStatus::Closed
        } else {
            let record = project.coordinator().unwrap_or_else(|| Coordinator {
                socket: ctx.env.this_session().into(),
                ..Default::default()
            });
            let socket = core::session_key(&record.socket);
            let herdr = Core::new(ctx.env.hc_bin(), &socket, ctx.runner);
            let view = views
                .entry(socket)
                .or_insert_with(|| herdr.reachable().then(|| herdr.lists().ok()).flatten());
            if let Some((agents, panes)) = view.as_ref() {
                if project_is_open(&project, &record, agents, panes) {
                    ProjectStatus::Opened
                } else {
                    ProjectStatus::Unopened
                }
            } else {
                ProjectStatus::Unopened
            }
        };
        out.push(ProjectSummary {
            slug,
            status,
            coordinator_profile,
            thread_profile,
        });
    }
    out.sort_by(|a, b| a.status.cmp(&b.status).then_with(|| a.slug.cmp(&b.slug)));
    out
}

fn project_is_open(
    project: &Project,
    record: &Coordinator,
    agents: &[Agent],
    panes: &[core::Pane],
) -> bool {
    let registry = lanes::Registry::for_project(project);
    let recorded_panes: BTreeSet<&str> = registry
        .lanes
        .iter()
        .filter(|l| l.is_open())
        .map(|l| l.pane_id.as_str())
        .chain(std::iter::once(record.pane_id.as_str()))
        .filter(|p| !p.is_empty())
        .collect();
    let thread_panes: BTreeSet<String> = thread::list(project)
        .into_iter()
        .filter(|t| t.status != thread::Status::Resolved && !t.is_queued())
        .map(|t| t.pane_id)
        .filter(|p| !p.is_empty())
        .collect();
    let has_pane = panes.iter().any(|p| {
        recorded_panes.contains(p.pane_id.as_str())
            || thread_panes.contains(&p.pane_id)
            || (p.tokens.get(crate::labels::PROJECT_TOKEN) == Some(&project.slug)
                && p.tokens
                    .get(core::L_ROLE)
                    .is_none_or(|role| role != "shell"))
    });
    if has_pane {
        return true;
    }
    let dir = project.canonical_dir();
    let dir_str = dir.to_string_lossy();
    agents.iter().any(|a| a.reporting() && a.works_in(&dir_str))
}

pub(crate) enum ProjectSelection {
    All,
    Selected(Vec<String>),
}

#[derive(Clone)]
enum ProjectChoice {
    All {
        label: String,
    },
    One {
        slug: String,
        label: String,
    },
}

impl fmt::Display for ProjectChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All { label } | Self::One { label, .. } => f.write_str(label),
        }
    }
}

/// Interactive step 1: select one, multiple, or all projects.
/// Returns `Ok(None)` if the user cancels (Esc / Ctrl-C).
pub(crate) fn pick_projects(summaries: &[ProjectSummary]) -> Result<Option<ProjectSelection>> {
    if summaries.is_empty() {
        anyhow::bail!("当前 root 下没有已注册的项目");
    }
    let total = summaries.len();
    let opened = summaries
        .iter()
        .filter(|s| s.status == ProjectStatus::Opened)
        .count();
    let unopened = summaries
        .iter()
        .filter(|s| s.status == ProjectStatus::Unopened)
        .count();
    let closed = total - opened - unopened;
    let mut all_parts = Vec::new();
    if opened > 0 {
        all_parts.push(format!("{opened} 个已打开"));
    }
    if unopened > 0 {
        all_parts.push(format!("{unopened} 个未打开"));
    }
    if closed > 0 {
        all_parts.push(format!("{closed} 个已关闭"));
    }
    let all_label = if all_parts.is_empty() {
        format!("★ 全部项目 ({total} 个)")
    } else {
        format!("★ 全部项目 ({total} 个，{})", all_parts.join(" · "))
    };

    let slug_width = summaries
        .iter()
        .map(|s| s.slug.len())
        .max()
        .unwrap_or(0)
        .min(32);

    let mut options = Vec::with_capacity(summaries.len() + 1);
    options.push(ProjectChoice::All { label: all_label });
    for s in summaries {
        let label = format!(
            "{:<width$}  ({} · {})",
            s.slug,
            s.status.label(),
            s.profile_note(),
            width = slug_width
        );
        options.push(ProjectChoice::One {
            slug: s.slug.clone(),
            label,
        });
    }

    let mut prompt = MultiSelect::new("选择要切换的项目:", options)
        .with_help_message("↑↓ 移动 · Space 勾选 · → 全选 / ← 清空 · 输入过滤 · Enter 确认")
        .with_page_size(14)
        .with_validator(|selected: &[inquire::list_option::ListOption<&ProjectChoice>]| {
            if selected.is_empty() {
                Ok(Validation::Invalid(
                    "请至少勾选一个项目（按 Space 勾选，或勾选顶部「★ 全部项目」）".into(),
                ))
            } else {
                Ok(Validation::Valid)
            }
        });
    if summaries.len() == 1 {
        prompt = prompt.with_default(&[1]);
    }

    match prompt.prompt() {
        Ok(chosen) => {
            if chosen
                .iter()
                .any(|c| matches!(c, ProjectChoice::All { .. }))
            {
                return Ok(Some(ProjectSelection::All));
            }
            let slugs: Vec<String> = chosen
                .into_iter()
                .filter_map(|c| match c {
                    ProjectChoice::One { slug, .. } => Some(slug),
                    ProjectChoice::All { .. } => None,
                })
                .collect();
            Ok(Some(ProjectSelection::Selected(slugs)))
        }
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) struct CurrentProfilesSummary {
    pub(crate) header: String,
    pub(crate) active_names: BTreeSet<String>,
}

impl CurrentProfilesSummary {
    pub(crate) fn from_summaries(summaries: &[ProjectSummary]) -> Self {
        let mut active_names = BTreeSet::new();
        for s in summaries {
            if !s.coordinator_profile.is_empty() {
                active_names.insert(s.coordinator_profile.clone());
            }
            if !s.thread_profile.is_empty() {
                active_names.insert(s.thread_profile.clone());
            }
        }
        let header = match summaries {
            [] => "未检测到当前配置".to_string(),
            [one] => format!("{} ({})", one.slug, one.profile_note()),
            many => {
                let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                for s in many {
                    *counts.entry(s.profile_note()).or_default() += 1;
                }
                if counts.len() == 1 {
                    let (prof, n) = counts.into_iter().next().unwrap();
                    format!("全部 {n} 个项目均为 {prof}")
                } else {
                    let mut pairs: Vec<(String, usize)> = counts.into_iter().collect();
                    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    let shown: Vec<String> = pairs
                        .iter()
                        .take(3)
                        .map(|(p, n)| format!("{p} ({n})"))
                        .collect();
                    let extra = if pairs.len() > 3 {
                        format!(" 等 {} 种", pairs.len())
                    } else {
                        String::new()
                    };
                    format!("{} 个项目：{}{}", many.len(), shown.join(" / "), extra)
                }
            }
        };
        Self {
            header,
            active_names,
        }
    }
}

#[derive(Clone)]
enum ProfileChoice {
    Profile { name: String, label: String },
    ExpandBuiltins { label: String },
    Back,
}

impl fmt::Display for ProfileChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile { label, .. } | Self::ExpandBuiltins { label } => f.write_str(label),
            Self::Back => f.write_str("← 返回配置列表"),
        }
    }
}

fn format_profile_detail(p: &Profile) -> String {
    let mut parts = vec![p.agent().to_string()];
    if !p.entry.model.is_empty() {
        parts.push(p.entry.model.clone());
    }
    if !p.entry.effort.is_empty() {
        parts.push(p.entry.effort.clone());
    }
    let mut detail = parts.join(" · ");
    if !p.entry.description.is_empty() {
        detail.push_str(" — ");
        detail.push_str(&p.entry.description);
    }
    detail
}

fn format_profile_row(
    p: &Profile,
    name_width: usize,
    tag: &str,
    is_current: bool,
) -> ProfileChoice {
    let detail = format_profile_detail(p);
    let mut badges = Vec::new();
    if !tag.is_empty() {
        badges.push(format!("[{tag}]"));
    }
    if is_current {
        badges.push("[当前]".to_string());
    }
    let suffix = if badges.is_empty() {
        String::new()
    } else {
        format!("  {}", badges.join(" "))
    };
    ProfileChoice::Profile {
        name: p.name.clone(),
        label: format!("{:<width$}  {}{}", p.name, detail, suffix, width = name_width),
    }
}

/// Interactive step 2: select target model profile with grouped layout
/// (common -> on-request -> collapsible bare CLIs).
/// Returns `Ok(None)` if the user cancels (Esc / Ctrl-C).
pub(crate) fn pick_profile(
    profiles: &[Profile],
    current: &CurrentProfilesSummary,
) -> Result<Option<String>> {
    let common: Vec<&Profile> = profiles
        .iter()
        .filter(|p| !p.builtin && !p.on_request())
        .collect();
    let on_request: Vec<&Profile> = profiles
        .iter()
        .filter(|p| !p.builtin && p.on_request())
        .collect();
    let builtins: Vec<&Profile> = profiles.iter().filter(|p| p.builtin).collect();

    let has_configured = !common.is_empty() || !on_request.is_empty();
    let name_width = profiles
        .iter()
        .filter(|p| !has_configured || !p.builtin)
        .map(|p| p.name.len())
        .max()
        .unwrap_or(0)
        .min(34);

    let prompt_title = format!("选择目标模型配置 (当前: {})", current.header);

    loop {
        let mut choices = Vec::new();
        for p in &common {
            choices.push(format_profile_row(
                p,
                name_width,
                "常用",
                current.active_names.contains(&p.name),
            ));
        }
        for p in &on_request {
            choices.push(format_profile_row(
                p,
                name_width,
                "on-request",
                current.active_names.contains(&p.name),
            ));
        }
        if has_configured {
            if !builtins.is_empty() {
                let names: Vec<&str> = builtins.iter().map(|p| p.name.as_str()).collect();
                choices.push(ProfileChoice::ExpandBuiltins {
                    label: format!("▸ 展开裸 CLI ({})", names.join(" / ")),
                });
            }
        } else {
            for p in &builtins {
                choices.push(format_profile_row(
                    p,
                    name_width,
                    "裸 CLI",
                    current.active_names.contains(&p.name),
                ));
            }
        }

        if choices.is_empty() {
            anyhow::bail!("当前配置中没有可用的模型配置");
        }

        let answer = Select::new(&prompt_title, choices)
            .with_help_message("↑↓ 选择 · 输入关键字过滤 · Enter 确认")
            .with_page_size(14)
            .prompt();

        match answer {
            Ok(ProfileChoice::Profile { name, .. }) => return Ok(Some(name)),
            Ok(ProfileChoice::ExpandBuiltins { .. }) => {
                let b_width = builtins
                    .iter()
                    .map(|p| p.name.len())
                    .max()
                    .unwrap_or(0)
                    .min(20);
                let mut sub_choices: Vec<ProfileChoice> = builtins
                    .iter()
                    .map(|p| {
                        format_profile_row(
                            p,
                            b_width,
                            "裸 CLI",
                            current.active_names.contains(&p.name),
                        )
                    })
                    .collect();
                sub_choices.push(ProfileChoice::Back);
                let sub_answer = Select::new("选择裸 CLI (无预设模型参数):", sub_choices)
                    .with_help_message("↑↓ 选择 · Enter 确认 · Esc 取消")
                    .prompt();
                match sub_answer {
                    Ok(ProfileChoice::Profile { name, .. }) => return Ok(Some(name)),
                    Ok(ProfileChoice::Back) => continue,
                    Ok(ProfileChoice::ExpandBuiltins { .. }) => continue,
                    Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => {
                        return Ok(None);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Ok(ProfileChoice::Back) => continue,
            Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Interactive step 4: confirm whether to reopen eligible live panes (default Yes).
/// Returns `Ok(None)` if cancelled.
pub(crate) fn confirm_reopen(
    reopenable: usize,
    skipped: usize,
    profile_name: &str,
) -> Result<Option<bool>> {
    let prompt = if skipped > 0 {
        format!(
            "是否重开 {reopenable} 个可重开的活跃窗格并切换为 {profile_name}？（另有 {skipped} 个暂不可重开将跳过）"
        )
    } else {
        format!("是否重开 {reopenable} 个可重开的活跃窗格并切换为 {profile_name}？")
    };
    match Confirm::new(&prompt)
        .with_default(true)
        .with_help_message("回车默认重开，输入 n 仅更新项目默认配置")
        .prompt()
    {
        Ok(yes) => Ok(Some(yes)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Interactive step 5: final apply confirmation (default Yes).
/// Returns `Ok(None)` if cancelled.
pub(crate) fn confirm_apply(project_count: usize, reopen_count: usize) -> Result<Option<bool>> {
    let prompt = if reopen_count > 0 {
        format!("确认应用以上切换？（{project_count} 个项目，将重开 {reopen_count} 个活跃窗格）")
    } else {
        format!("确认应用以上切换？（{project_count} 个项目，仅更新默认配置）")
    };
    match Confirm::new(&prompt)
        .with_default(true)
        .with_help_message("回车确认执行，输入 n 或 Esc 取消")
        .prompt()
    {
        Ok(yes) => Ok(Some(yes)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Confirmation for `--release --retry <id>` (default No, since release ends retries).
pub(crate) fn confirm_release(job_id: &str) -> Result<Option<bool>> {
    let prompt = format!("确认释放切换任务 {job_id} 并解除项目冻结？（释放后不可再 --retry）");
    match Confirm::new(&prompt).with_default(false).prompt() {
        Ok(yes) => Ok(Some(yes)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn scope_label(scope: Scope) -> &'static str {
    match scope {
        Scope::Coordinator => "coordinator",
        Scope::Threads => "threads",
        Scope::Both => "both",
    }
}

fn role_label(key: &str) -> &str {
    match key {
        "coordinator_profile" => "coordinator",
        "thread_profile" => "thread",
        other => other,
    }
}

fn friendly_issue(issue: &str) -> &str {
    match issue {
        "role outside selected scope" => "不在当前范围",
        "adopted process is outside managed restart" => "外部接管进程·不重开",
        "thread startup or brief delivery is still pending" => "线程启动中·将跳过",
        "target profile is outside the role’s allow-list"
        | "target profile is outside the role's allow-list" => "不在该角色允许列表中",
        "pane has no verified running managed process" => "未检测到受管运行进程",
        "agent has no unique managed instance record" => "无唯一受管实例记录",
        "lane has multiple live instances or its recorded instance differs" => {
            "协调器实例记录不一致"
        }
        "pane has conflicting project records" => "窗格归属记录冲突",
        "source harness has no verified graceful exit command" => "原 harness 无优雅退出命令",
        "target harness has no supported input-box check" => "目标 harness 不支持输入框检测",
        "target launch arguments already select a session or a non-interactive mode" => {
            "启动参数包含会话或非交互标志"
        }
        other => other,
    }
}

fn friendly_exclusion(reason: &str) -> &str {
    match reason {
        "project was explicitly closed; skipped" => "项目已关闭，已跳过",
        other => other,
    }
}

/// Count immediately reopenable panes and skippable panes in non-excluded projects.
pub(crate) fn count_reopenable(
    job: &Job,
    exclusions: &BTreeMap<String, String>,
    is_retry: bool,
) -> (usize, usize) {
    let mut reopenable = 0;
    let mut skipped = 0;
    for plan in &job.projects {
        if exclusions.contains_key(&plan.slug) {
            continue;
        }
        for item in &plan.items {
            if !item.source_issue.is_empty() {
                if item.source_issue != "role outside selected scope" {
                    skipped += 1;
                }
                continue;
            }
            if matches!(item.phase, Phase::Complete | Phase::Missing | Phase::Released) {
                continue;
            }
            if is_retry {
                // On retry, a pane that was busy at original snapshot time may
                // now be idle, so any pending eligible pane is counted.
                reopenable += 1;
            } else if source_can_exit(&item.state) && item.draft == "Empty" {
                reopenable += 1;
            } else {
                skipped += 1;
            }
        }
    }
    (reopenable, skipped)
}

/// Render the single-pass switch plan preview to stdout.
pub(crate) fn render_plan(
    job: &Job,
    exclusions: &BTreeMap<String, String>,
    show_reopen_targets: bool,
    is_on_request: bool,
) {
    let style = Style::detect();
    print!(
        "{}",
        render_plan_to_string(job, exclusions, show_reopen_targets, is_on_request, style)
    );
}

pub(crate) fn render_plan_to_string(
    job: &Job,
    exclusions: &BTreeMap<String, String>,
    show_reopen_targets: bool,
    is_on_request: bool,
    style: Style,
) -> String {
    let mut out = String::new();
    out.push_str(&style.rule());
    out.push('\n');

    let mut header = format!(
        "切换计划  -> {} ({}) · scope: {}",
        job.profile,
        job.kind,
        scope_label(job.scope)
    );
    if !show_reopen_targets {
        header.push_str(" · 仅更新默认配置");
    }
    if job.non_interactive {
        header.push_str(" · 非交互");
    }
    out.push_str(&style.title(&header));
    out.push('\n');

    for message in &job.unavailable {
        out.push_str(&format!("  {} 排除：{message}\n", style.warn("⊘")));
    }
    for slug in &job.closed_projects {
        out.push_str(&format!(
            "  {} 排除：{slug}（项目已关闭，已跳过）\n",
            style.warn("⊘")
        ));
    }

    for plan in &job.projects {
        if let Some(reason) = exclusions.get(&plan.slug) {
            out.push_str(&format!(
                "  {} 排除：{}（{}）\n",
                style.warn("⊘"),
                plan.slug,
                friendly_exclusion(reason)
            ));
            continue;
        }
        out.push('\n');
        let status_tag = if plan.unopened {
            style.dim("(未打开 · 仅更新默认配置)")
        } else if plan.socket.is_empty() {
            style.dim("(已打开)")
        } else {
            style.dim(&format!("(已打开 · 会话 {})", plan.socket))
        };
        out.push_str(&format!("  {} {}\n", style.heading(&plan.slug), status_tag));

        for (idx, edit) in plan.defaults.iter().enumerate() {
            let prefix = if idx == 0 { "默认配置" } else { "        " };
            out.push_str(&format!(
                "    {}  {}\n",
                style.dim(prefix),
                format_default_edit(edit, &job.profile, style)
            ));
        }

        if !plan.items.is_empty() {
            let pane_width = plan
                .items
                .iter()
                .map(|i| i.owner.name().len() + i.pane.len() + 3)
                .max()
                .unwrap_or(0)
                .min(28);
            for (idx, item) in plan.items.iter().enumerate() {
                let prefix = if idx == 0 { "活跃窗格" } else { "        " };
                let pane_label = format!("{} ({})", item.owner.name(), item.pane);
                let detail =
                    format_plan_item(item, job, show_reopen_targets, style);
                out.push_str(&format!(
                    "    {}  {:<width$}  {}\n",
                    style.dim(prefix),
                    pane_label,
                    detail,
                    width = pane_width
                ));
            }
        }
    }

    out.push_str(&style.rule());
    out.push('\n');
    if is_on_request {
        out.push_str(&format!(
            "{}\n",
            style.dim(
                "提示：这是按需配置 (on-request)，将直接写入所选项目的默认配置，无需加入允许列表；其他项目不会自动选用。"
            )
        ));
    }
    out
}

fn format_default_edit(edit: &DefaultEdit, target: &str, style: Style) -> String {
    let role = role_label(&edit.key);
    let before = if edit.before.is_empty() {
        "未设置"
    } else {
        edit.before.as_str()
    };
    if !edit.allowed() {
        format!(
            "{role:<11}  {}  {}",
            style.dim(before),
            style.warn("[保持不变·不在允许列表]")
        )
    } else if edit.before == target {
        format!("{role:<11}  {}  {}", style.dim(before), style.dim("[无变更]"))
    } else {
        format!(
            "{role:<11}  {} -> {}",
            style.dim(before),
            style.accent(target)
        )
    }
}

fn format_plan_item(
    item: &Item,
    job: &Job,
    show_reopen_targets: bool,
    style: Style,
) -> String {
    let current = if item.origin.profile.is_empty() {
        item.origin.kind.as_str()
    } else {
        item.origin.profile.as_str()
    };
    if !show_reopen_targets {
        return format!("{}  {}", style.dim(current), style.dim("[仅更新默认配置]"));
    }
    if item.phase == Phase::Complete {
        return format!("{}  {}", style.accent(&job.profile), style.ok("[已完成]"));
    }
    if item.phase == Phase::Missing {
        return format!("{}  {}", style.dim(current), style.warn("[原窗格已关闭]"));
    }
    if item.phase == Phase::Released {
        return format!("{}  {}", style.dim(current), style.warn("[已释放]"));
    }
    if !item.source_issue.is_empty() {
        if item.source_issue == "role outside selected scope" {
            return format!("{}  {}", style.dim(current), style.dim("[不在当前范围]"));
        }
        return format!(
            "{}  {}",
            style.dim(current),
            style.warn(&format!("[{}·将跳过]", friendly_issue(&item.source_issue)))
        );
    }
    let same_running = item.origin.profile == job.profile
        && item.origin.kind == job.kind
        && item.origin.store.is_some()
        && item.origin.store == item.target_store;
    if same_running {
        return format!("{}  {}", style.dim(current), style.dim("[已是目标配置]"));
    }
    let domain_note = if item.origin.kind == job.kind
        && item.origin.store.is_some()
        && item.target_store.is_some()
        && item.origin.store != item.target_store
    {
        format!(" {}", style.dim("· 存储域变更"))
    } else {
        String::new()
    };
    let badge = if !source_can_exit(&item.state) {
        style.warn("[运行中·将跳过]")
    } else if item.draft == "Typed" {
        style.warn("[有草稿·将跳过]")
    } else if item.draft != "Empty" {
        style.warn("[无法读屏·将跳过]")
    } else {
        style.ok("[空闲·可重开]")
    };
    format!(
        "{} -> {}  {}{}",
        style.dim(current),
        style.accent(&job.profile),
        badge,
        domain_note
    )
}

/// Render compact execution results to stdout. Never reprints the plan.
/// Only prints `--retry <id>` when `partial` is true.
pub(crate) fn render_outcome(job: &Job, exclusions: &BTreeMap<String, String>, partial: bool) {
    let style = Style::detect();
    print!("{}", render_outcome_to_string(job, exclusions, partial, style));
}

pub(crate) fn render_outcome_to_string(
    job: &Job,
    exclusions: &BTreeMap<String, String>,
    partial: bool,
    style: Style,
) -> String {
    let mut out = String::new();

    for message in &job.unavailable {
        out.push_str(&format!("  {} 跳过：{message}\n", style.warn("⊘")));
    }
    for slug in &job.closed_projects {
        out.push_str(&format!(
            "  {} {slug}  跳过：项目已关闭\n",
            style.warn("⊘")
        ));
    }

    let mut total_projects = 0usize;
    let mut updated_projects = 0usize;
    let mut target_panes = 0usize;
    let mut reopened_panes = 0usize;
    let mut skipped_panes = 0usize;
    let mut failed_panes = 0usize;

    for plan in &job.projects {
        if let Some(reason) = exclusions.get(&plan.slug) {
            out.push_str(&format!(
                "  {} {}  跳过：{}\n",
                style.warn("⊘"),
                plan.slug,
                friendly_exclusion(reason)
            ));
            continue;
        }
        total_projects += 1;
        out.push_str(&format_project_outcome(
            plan,
            &mut updated_projects,
            style,
        ));

        if job.reopen {
            for item in &plan.items {
                if item.source_issue == "role outside selected scope" {
                    continue;
                }
                target_panes += 1;
                out.push_str(&format_item_outcome(
                    item,
                    &job.profile,
                    &mut reopened_panes,
                    &mut skipped_panes,
                    &mut failed_panes,
                    style,
                ));
            }
        }
    }

    out.push('\n');
    let mut summary = format!("完成：{updated_projects}/{total_projects} 个项目默认配置已更新");
    if job.reopen && target_panes > 0 {
        summary.push_str(&format!(
            "，{reopened_panes}/{target_panes} 个窗格已重开"
        ));
        if skipped_panes > 0 {
            summary.push_str(&format!("，{skipped_panes} 个跳过"));
        }
        if failed_panes > 0 {
            summary.push_str(&format!("，{failed_panes} 个失败"));
        }
    }
    summary.push('。');
    if partial {
        out.push_str(&format!("{}\n", style.warn(&summary)));
        out.push_str(&format!(
            "如需补切未完成项：{}\n",
            style.accent(&format!("hp profile switch --retry {}", job.id))
        ));
    } else {
        out.push_str(&format!("{}\n", style.ok(&summary)));
    }
    out
}

fn format_project_outcome(
    plan: &ProjectPlan,
    updated_projects: &mut usize,
    style: Style,
) -> String {
    match plan.result.as_str() {
        "authorised project defaults applied" => {
            *updated_projects += 1;
            format!("  {} {}  默认配置已更新\n", style.ok("✓"), plan.slug)
        }
        other if other.starts_with("project defaults skipped:") => {
            let detail = friendly_decision(other.trim_start_matches("project defaults skipped:"));
            format!(
                "  {} {}  默认配置未写入 PROJECT.md：{detail}\n",
                style.warn("⊘"),
                plan.slug
            )
        }
        other if other.starts_with("project defaults partly applied; skipped:") => {
            *updated_projects += 1;
            let detail = friendly_decision(
                other.trim_start_matches("project defaults partly applied; skipped:"),
            );
            format!(
                "  {} {}  默认配置部分更新，跳过：{detail}\n",
                style.warn("⊘"),
                plan.slug
            )
        }
        "plan released for manual recovery" => {
            format!(
                "  {} {}  已释放，请手动检查窗格状态\n",
                style.warn("⊘"),
                plan.slug
            )
        }
        "project was explicitly closed; skipped" => {
            format!("  {} {}  跳过：项目已关闭\n", style.warn("⊘"), plan.slug)
        }
        "project is no longer verified open; skipped" => {
            format!(
                "  {} {}  跳过：项目已不再处于打开状态\n",
                style.warn("⊘"),
                plan.slug
            )
        }
        "project closed, removed or moved; skipped" => {
            format!(
                "  {} {}  跳过：项目已关闭、移除或移动\n",
                style.warn("⊘"),
                plan.slug
            )
        }
        "another profile switch has an unfinished transition here" => {
            format!(
                "  {} {}  跳过：该项目存在未完成的切换任务\n",
                style.warn("⊘"),
                plan.slug
            )
        }
        other if other.starts_with("defaults pending:") => {
            let detail = other.trim_start_matches("defaults pending:").trim();
            format!(
                "  {} {}  默认配置更新失败：{detail}\n",
                style.err("✗"),
                plan.slug
            )
        }
        "" => String::new(),
        other => {
            format!("  {} {}  {other}\n", style.warn("⊘"), plan.slug)
        }
    }
}

fn friendly_decision(text: &str) -> String {
    text.trim()
        .replace("outside the role’s current allow-list", "不在角色允许列表中")
}

fn format_item_outcome(
    item: &Item,
    target_profile: &str,
    reopened: &mut usize,
    skipped: &mut usize,
    failed: &mut usize,
    style: Style,
) -> String {
    let pane_label = format!("{} ({})", item.owner.name(), item.pane);

    if !item.source_issue.is_empty() {
        *skipped += 1;
        return format!(
            "  {} {}  跳过：{}\n",
            style.warn("⊘"),
            pane_label,
            friendly_issue(&item.source_issue)
        );
    }

    if !item.error.is_empty() {
        if let Some(reason) = friendly_skip_error(&item.error, item) {
            *skipped += 1;
            return format!(
                "  {} {}  跳过：{reason}\n",
                style.warn("⊘"),
                pane_label
            );
        }
        *failed += 1;
        return format!(
            "  {} {}  失败：{}\n",
            style.err("✗"),
            pane_label,
            item.error
        );
    }

    match item.phase {
        Phase::Complete => {
            *reopened += 1;
            let note = friendly_item_result(&item.result);
            if incomplete(&item.result) {
                format!(
                    "  {} {}  已切换为 {target_profile}（{note}）\n",
                    style.warn("⊘"),
                    pane_label
                )
            } else if note.is_empty() {
                format!(
                    "  {} {}  已切换为 {target_profile}\n",
                    style.ok("✓"),
                    pane_label
                )
            } else {
                format!(
                    "  {} {}  已切换为 {target_profile}（{note}）\n",
                    style.ok("✓"),
                    pane_label
                )
            }
        }
        Phase::Missing => {
            *skipped += 1;
            format!(
                "  {} {}  跳过：原窗格已关闭\n",
                style.warn("⊘"),
                pane_label
            )
        }
        Phase::Released => {
            *skipped += 1;
            format!(
                "  {} {}  已释放（请手动恢复）\n",
                style.warn("⊘"),
                pane_label
            )
        }
        _ => {
            *skipped += 1;
            format!("  {} {}  未执行\n", style.warn("⊘"), pane_label)
        }
    }
}

/// Map expected pre-exit skip errors (from `matching_source`) to concise
/// Chinese reasons so they render as `⊘ 跳过` instead of `✗ 失败`.
fn friendly_skip_error(error: &str, item: &Item) -> Option<&'static str> {
    if error.starts_with("skipped: pane is busy") {
        Some("正在运行中")
    } else if error.starts_with("skipped: pane has unsent draft text") {
        Some("输入框有未发送草稿")
    } else if error.starts_with("skipped: input box could not be read") {
        Some("无法读取输入框状态")
    } else if error.starts_with("skipped: pane is showing a trust prompt") {
        Some("正在显示目录信任提示")
    } else if error == "waiting for a settled source pane with a readable empty input" {
        if !source_can_exit(&item.state) {
            Some("正在运行中")
        } else if item.draft == "Typed" {
            Some("输入框有未发送草稿")
        } else if item.draft != "Empty" {
            Some("无法读取输入框状态")
        } else {
            Some("正在运行中或输入框非空")
        }
    } else {
        None
    }
}

/// Convert internal `item.result` strings into clean, human-readable Chinese
/// notes without exposing error-like messages such as
/// `no compatible native session was saved` on normal cross-harness handoffs.
fn friendly_item_result(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if raw.contains("already runs the target profile and storage domain") {
        return "已是目标配置，无需重开".to_string();
    }
    let mut notes = Vec::new();
    if raw.contains("project closed during switch") {
        notes.push("切换期间项目已关闭".to_string());
    }
    if raw.contains("native session rejected or replaced") {
        notes.push("原会话不可复用，已开启新会话".to_string());
    } else if raw.contains("exact native session selected") || raw.contains("native reopen requested") {
        notes.push("已复用原会话".to_string());
    }
    if raw.contains("AGY excerpt prepared") || raw.contains("excerpt prepared") {
        notes.push("已附带对话摘录".to_string());
    } else if raw.contains("AGY excerpt unavailable") || raw.contains("excerpt unavailable") {
        notes.push("对话摘录不可用".to_string());
    }
    if raw.contains("handoff submission unconfirmed") {
        notes.push("交接发送未确认，请检查窗格".to_string());
    } else if raw.contains("handoff turn started") {
        if notes.is_empty() {
            notes.push("已开启新会话并发送交接".to_string());
        } else {
            notes.push("已发送交接".to_string());
        }
    }
    if notes.is_empty() {
        // Strip the noisy default reason when cross-harness handoff succeeded.
        let cleaned = raw
            .replace("no compatible native session was saved", "")
            .trim_matches(|c: char| c == ';' || c.is_whitespace())
            .to_string();
        if cleaned.is_empty() {
            "已开启新会话".to_string()
        } else {
            cleaned
        }
    } else {
        notes.join("，")
    }
}
