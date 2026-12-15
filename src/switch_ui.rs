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
    DefaultEdit, Handoff, Item, Job, NativeResume, Phase, ProjectPlan, Scope, source_can_exit,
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
struct ProfileChoice {
    name: String,
    label: String,
}

impl fmt::Display for ProfileChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

fn format_profile_row(p: &Profile, is_current: bool) -> ProfileChoice {
    let label = if is_current {
        format!("{} [当前]", p.name)
    } else {
        p.name.clone()
    };
    ProfileChoice {
        name: p.name.clone(),
        label,
    }
}

/// Interactive step 2: select target model profile (common first, then on-request).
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

    let mut choices = Vec::with_capacity(common.len() + on_request.len());
    for p in &common {
        choices.push(format_profile_row(p, current.active_names.contains(&p.name)));
    }
    for p in &on_request {
        choices.push(format_profile_row(p, current.active_names.contains(&p.name)));
    }

    if choices.is_empty() {
        anyhow::bail!("当前配置中没有可用的模型配置");
    }

    let prompt_title = format!("选择目标模型配置 (当前: {})", current.header);
    let start = choices
        .iter()
        .position(|c| current.active_names.contains(&c.name))
        .unwrap_or(0);
    let answer = Select::new(&prompt_title, choices)
        .with_starting_cursor(start)
        .with_help_message("↑↓ 选择 · 输入关键字过滤 · Enter 确认")
        .with_page_size(14)
        .prompt();

    match answer {
        Ok(choice) => Ok(Some(choice.name)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(err) => Err(err.into()),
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
pub(crate) fn confirm_apply(
    project_count: usize,
    reopen_count: usize,
    closed_count: usize,
) -> Result<Option<bool>> {
    let prompt = if reopen_count > 0 {
        if closed_count > 0 {
            format!(
                "确认应用以上切换？（{project_count} 个项目，将重开 {reopen_count} 个活跃窗格；{closed_count} 个已关闭项目保持关闭并仅更新默认配置）"
            )
        } else {
            format!("确认应用以上切换？（{project_count} 个项目，将重开 {reopen_count} 个活跃窗格）")
        }
    } else if closed_count == project_count && closed_count > 0 {
        format!("确认应用以上切换？（{project_count} 个已关闭项目，保持关闭状态，仅更新默认配置）")
    } else if closed_count > 0 {
        format!(
            "确认应用以上切换？（{project_count} 个项目，仅更新默认配置；{closed_count} 个已关闭项目保持关闭状态）"
        )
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
        "target Codex launch has an option without its value" => "Codex 启动选项缺少值",
        "target Codex launch overrides the managed interactive startup" => "Codex 启动选项覆盖了受管交互启动",
        "target Codex launch has a subcommand or startup prompt" => "Codex 启动参数包含子命令或首条提示",
        "run the switch from a separate Shells pane" => "需从独立 Shells 窗格执行",
        "running storage domain could not be verified" => "无法核实运行中的存储域",
        "pane is showing a trust prompt" => "正在显示目录信任提示",
        other => other,
    }
}

fn friendly_exclusion(reason: &str) -> &str {
    match reason {
        "project was explicitly closed; skipped" => "项目已关闭，已跳过",
        "project is no longer closed; create a new preview" => "项目已不再处于关闭状态，请重新预览",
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
            if item.already_on_target(&job.profile, &job.kind) {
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
        let note = if job.reopen {
            "项目已关闭，已跳过，不会重开"
        } else {
            "项目已关闭，已跳过"
        };
        out.push_str(&format!(
            "  {} 排除：{slug}（{note}）\n",
            style.warn("⊘")
        ));
    }
    for slug in &job.already_on_target_projects {
        out.push_str(&format!(
            "  {} 跳过：{slug}（已是目标配置 {}，无需修改或重开）\n",
            style.dim("·"),
            job.profile
        ));
    }
    if job.projects.is_empty()
        && job.unavailable.is_empty()
        && job.closed_projects.is_empty()
        && job.already_on_target_projects.is_empty()
    {
        out.push_str(&format!("  {}\n", style.dim("当前没有可切换的项目。")));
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
        let status_tag = if plan.closed {
            if job.reopen {
                style.dim("(已关闭 · 保持关闭状态，仅更新默认配置，已跳过重开)")
            } else {
                style.dim("(已关闭 · 保持关闭状态，仅更新默认配置)")
            }
        } else if plan.unopened {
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

        if plan.closed {
            let note = if job.reopen {
                "保留显式关闭意图，已跳过重开，不打开或重开任何窗格"
            } else {
                "保留显式关闭意图，不打开或重开任何窗格"
            };
            out.push_str(&format!(
                "    {}  {}\n",
                style.dim("关闭状态"),
                style.dim(note)
            ));
        }

        if show_reopen_targets && !plan.items.is_empty() {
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
                    format_plan_item(item, job, style);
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
    if edit.before == target {
        format!("{role:<11}  {}  {}", style.dim(before), style.dim("[无变更]"))
    } else if !edit.allowed() {
        format!(
            "{role:<11}  {}  {}",
            style.dim(before),
            style.warn("[保持不变·不在允许列表]")
        )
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
    style: Style,
) -> String {
    let current = if item.origin.profile.is_empty() {
        item.origin.kind.as_str()
    } else {
        item.origin.profile.as_str()
    };
    if item.phase == Phase::Complete {
        let note = format!("[{}]", friendly_item_result(item));
        let status = if item.incomplete() || item.native_resume() == NativeResume::Pending {
            style.warn(&note)
        } else {
            style.ok(&note)
        };
        return format!("{}  {status}", style.accent(&job.profile));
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
            style.warn(&format!("[{}]", friendly_issue(&item.source_issue)))
        );
    }
    if item.already_on_target(&job.profile, &job.kind) {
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
/// Only offers retry while the journal contains a step retry can execute.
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
    for slug in &job.already_on_target_projects {
        out.push_str(&format!(
            "  {} {slug}  跳过：已是目标配置（未修改，未重开）\n",
            style.dim("·")
        ));
    }

    let mut total_projects = 0usize;
    let mut updated_projects = 0usize;
    let mut unchanged_defaults_projects = 0usize;
    let mut closed_kept = 0usize;
    let mut target_panes = 0usize;
    let mut reopened_panes = 0usize;
    let mut already_on_target = 0usize;
    let mut native_confirmed = 0usize;
    let mut native_pending = 0usize;
    let mut native_mismatch = 0usize;
    let mut handoff_delivered = 0usize;
    let mut handoff_pending = 0usize;
    let mut can_verify = false;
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
            job.reopen,
            &mut updated_projects,
            &mut unchanged_defaults_projects,
            &mut closed_kept,
            style,
        ));

        if job.reopen && !plan.closed {
            for item in &plan.items {
                if item.source_issue == "role outside selected scope" {
                    continue;
                }
                target_panes += 1;
                if item.phase == Phase::Complete {
                    if item.result == "already runs the target profile and storage domain" {
                        already_on_target += 1;
                    } else {
                        reopened_panes += 1;
                        match item.native_resume() {
                            NativeResume::Confirmed => native_confirmed += 1,
                            NativeResume::Pending => native_pending += 1,
                            NativeResume::Mismatch => native_mismatch += 1,
                            NativeResume::NotRequested => {}
                        }
                        match item.handoff_status() {
                            Handoff::Delivered => handoff_delivered += 1,
                            Handoff::Pending => handoff_pending += 1,
                            Handoff::NotNeeded => {}
                        }
                        can_verify |= item.can_verify_resume(&job.kind);
                    }
                }
                out.push_str(&format_item_outcome(
                    item,
                    &job.profile,
                    &mut skipped_panes,
                    &mut failed_panes,
                    style,
                ));
            }
        }
    }

    out.push('\n');
    let mut summary = if total_projects == 0 && !job.already_on_target_projects.is_empty() {
        format!(
            "结果：{} 个项目均已是目标配置，未修改配置或重开窗格",
            job.already_on_target_projects.len()
        )
    } else {
        let mut s = format!("结果：{updated_projects}/{total_projects} 个项目默认配置已更新");
        if unchanged_defaults_projects > 0 {
            s.push_str(&format!("（{unchanged_defaults_projects} 个默认配置已是目标配置）"));
        }
        if !job.already_on_target_projects.is_empty() {
            s.push_str(&format!(
                "，{} 个项目已是目标配置已跳过",
                job.already_on_target_projects.len()
            ));
        }
        s
    };
    if closed_kept > 0 {
        summary.push_str(&format!("（{closed_kept} 个已关闭项目保持关闭状态）"));
    }
    if job.reopen && target_panes > 0 {
        summary.push_str(&format!(
            "，{reopened_panes}/{target_panes} 个窗格已重开"
        ));
        if already_on_target > 0 {
            summary.push_str(&format!("，{already_on_target} 个已是目标配置"));
        }
        if skipped_panes > 0 {
            summary.push_str(&format!("，{skipped_panes} 个跳过"));
        }
        if failed_panes > 0 {
            summary.push_str(&format!("，{failed_panes} 个失败"));
        }
    }
    summary.push('。');
    if native_confirmed + native_pending + native_mismatch > 0 {
        let mut parts = Vec::new();
        if native_confirmed > 0 {
            parts.push(format!("{native_confirmed} 个已证实"));
        }
        if native_pending > 0 {
            parts.push(format!("{native_pending} 个待核实"));
        }
        if native_mismatch > 0 {
            parts.push(format!("{native_mismatch} 个不符"));
        }
        summary.push_str(&format!("\n原生续接 {}。", parts.join("，")));
    }
    if handoff_delivered + handoff_pending > 0 {
        let mut parts = Vec::new();
        if handoff_delivered > 0 {
            parts.push(format!("{handoff_delivered} 个已送达"));
        }
        if handoff_pending > 0 {
            parts.push(format!("{handoff_pending} 个未确认"));
        }
        summary.push_str(&format!("\n交接 {}。", parts.join("，")));
    }
    if partial || native_pending > 0 {
        out.push_str(&format!("{}\n", style.warn(&summary)));
        if partial && crate::profile_switch::retryable(job, exclusions) {
            out.push_str(&format!(
                "继续尚未执行的切换步骤：{}\n",
                style.accent(&format!("hp profile switch --retry {}", job.id))
            ));
        }
        if handoff_pending > 0 {
            out.push_str("交接未确认的窗格请检查当前记录。\n");
        }
    } else {
        out.push_str(&format!("{}\n", style.ok(&summary)));
    }
    if can_verify && !job.released {
        out.push_str(&format!(
            "复核原生续接证据（仅更新 journal）：{}\n",
            style.accent(&format!("hp profile switch --verify {}", job.id))
        ));
    }
    out
}

fn format_project_outcome(
    plan: &ProjectPlan,
    reopen: bool,
    updated_projects: &mut usize,
    unchanged_defaults_projects: &mut usize,
    closed_kept: &mut usize,
    style: Style,
) -> String {
    let closed_note = if !plan.closed {
        ""
    } else if reopen {
        "（保持关闭状态，已跳过重开，未打开窗格）"
    } else {
        "（保持关闭状态，未打开或重开窗格）"
    };
    match plan.result.as_str() {
        "authorised project defaults applied" => {
            *updated_projects += 1;
            if plan.closed {
                *closed_kept += 1;
            }
            format!(
                "  {} {}  默认配置已更新{closed_note}\n",
                style.ok("✓"),
                plan.slug
            )
        }
        "project defaults already match target profile" => {
            *unchanged_defaults_projects += 1;
            if plan.closed {
                *closed_kept += 1;
            }
            format!(
                "  {} {}  默认配置已是目标配置（未修改）{closed_note}\n",
                style.ok("✓"),
                plan.slug
            )
        }
        other if other.starts_with("project defaults skipped:") => {
            if plan.closed {
                *closed_kept += 1;
            }
            let detail = friendly_decision(other.trim_start_matches("project defaults skipped:"));
            format!(
                "  {} {}  默认配置未写入 PROJECT.md：{detail}{closed_note}\n",
                style.warn("⊘"),
                plan.slug
            )
        }
        other if other.starts_with("project defaults partly applied; skipped:") => {
            *updated_projects += 1;
            if plan.closed {
                *closed_kept += 1;
            }
            let detail = friendly_decision(
                other.trim_start_matches("project defaults partly applied; skipped:"),
            );
            format!(
                "  {} {}  默认配置部分更新，跳过：{detail}{closed_note}\n",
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
        "project is no longer closed; create a new preview" => {
            format!(
                "  {} {}  跳过：项目已不再处于关闭状态，请重新预览\n",
                style.warn("⊘"),
                plan.slug
            )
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
            let note = friendly_item_result(item);
            if item.result == "already runs the target profile and storage domain" {
                return format!("  {} {}  {note}\n", style.ok("✓"), pane_label);
            }
            let mark = if item.incomplete() || item.native_resume() == NativeResume::Pending {
                style.warn("⊘")
            } else {
                style.ok("✓")
            };
            format!("  {mark} {pane_label}  窗格已切换为 {target_profile}（{note}）\n")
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

fn friendly_item_result(item: &Item) -> String {
    let raw = &item.result;
    if raw == "already runs the target profile and storage domain" {
        return "已是目标配置，无需重开".into();
    }

    let native = match item.native_resume() {
        NativeResume::Confirmed => "原生续接已证实",
        NativeResume::Pending => "原生续接待核实",
        NativeResume::Mismatch => "原生续接与目标会话不符",
        NativeResume::NotRequested => "未请求原生续接",
    };

    let mut notes = vec![native];
    match item.handoff_status() {
        Handoff::Delivered => notes.push("交接已送达"),
        Handoff::Pending => notes.push("交接未确认"),
        Handoff::NotNeeded => {}
    }
    if raw.contains("excerpt prepared") {
        notes.push(if item.handoff_status() == Handoff::Delivered {
            "交接包含对话摘录"
        } else {
            "已准备对话摘录"
        });
    } else if raw.contains("excerpt unavailable") {
        notes.push("对话摘录不可用");
    } else if raw.contains("no eligible conversation excerpt") {
        notes.push("旧会话没有可交接的对话");
    }
    if item.auto_continued() {
        notes.push("错误后已自动续跑");
    } else if raw.contains("auto-continue skipped") {
        notes.push("未自动续跑（输入框未就绪）");
    } else if raw.contains("auto-continue not confirmed")
        || raw.contains("auto-continue submission unconfirmed")
    {
        notes.push("自动续跑未确认");
    }
    notes.join("，")
}
