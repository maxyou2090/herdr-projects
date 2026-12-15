use std::io::IsTerminal as _;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};

pub fn command() -> clap::Command {
    Cli::command()
}

use crate::coordinator::{self, OpenOptions};
use crate::paths::{self, Ctx, Env, SessionFlags};
use crate::project::{self, Project};
use crate::runner::RealRunner;
use crate::threads::{self, ResolveArgs, StartArgs};
use crate::{adopt, doctor, inbox, lanes, lifecycle, overview, routine, ticker};

#[derive(Parser)]
#[command(name = "hp", version = crate::VERSION, about = "Projects for herdr-core")]
struct Cli {
    /// Projects root (default: $HERDR_PROJECTS_ROOT, then config.toml, then ~/.herdr-projects)
    #[arg(long, global = true, value_name = "DIR")]
    root: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone, Default)]
pub struct SessionArgs {
    /// herdr session name (default: `HC_SESSION`, else the default core)
    #[arg(long, value_name = "NAME")]
    session: Option<String>,
}

impl From<SessionArgs> for SessionFlags {
    fn from(args: SessionArgs) -> Self {
        SessionFlags { session: args.session }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Create a project folder with its skeleton files
    New {
        /// The project's name: it makes the slug (its folder) and, humanized
        /// when it is slug-like, the name every Space, row and brief shows
        name: String,
        /// A repository path; repeatable
        #[arg(long = "repo", value_name = "PATH")]
        repos: Vec<String>,
        /// The project's default thread profile (default: thread_profile in [defaults] of config.toml, else claude)
        #[arg(long, value_name = "NAME")]
        thread_profile: Option<String>,
        /// The project's default coordinator profile (default: coordinator_profile in [defaults], else claude)
        #[arg(long, value_name = "NAME")]
        coordinator_profile: Option<String>,
    },
    /// List projects with what their threads need
    List {
        /// Machine-readable: one object per project, with each group's stable
        /// `token` beside its label, so a script never parses prose
        #[arg(long)]
        json: bool,
    },
    /// Focus the project's coordinator or start it in the project's home Space
    ///
    /// The current terminal can be reused when it is idle and belongs to the
    /// project's home Space. Otherwise, open uses a tab in that Space.
    Open {
        slug: String,
        /// The coordinator's profile, one the project allows or an on-request profile (default: coordinator_profile in PROJECT.md); `profile list` shows them
        #[arg(long, alias = "agent", value_name = "NAME")]
        profile: Option<String>,
        /// Start another coordinator even though one is running
        #[arg(long)]
        new: bool,
        /// Skip launching in the current terminal. An existing coordinator is
        /// still focused, and an eligible previously recorded tab can be reused.
        #[arg(long)]
        tab: bool,
        /// Move the project to this session when the session it was opened in no longer runs
        #[arg(long)]
        rebind: bool,
        /// Open or focus this lane's coordinator. `--lane <name>` names the
        /// line: created when it does not exist, focused when its coordinator
        /// runs, refused when it is closed (`lane open <id>` reopens it).
        /// Without a name (`--lane`) it picks the first slot in numeric order
        /// (`c-1`, `c-2`, `c-3`, ...) with no live coordinator — resuming an
        /// open slot's saved session, or reopening a closed slot with a fresh
        /// conversation — and creates the next sequential lane only when every
        /// existing slot is live. Plain `open` (no `--lane`) focuses the
        /// default lane's coordinator
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        lane: Option<String>,
        /// The display label when --lane creates a new lane (default: the name)
        #[arg(long, value_name = "LABEL", requires = "lane")]
        lane_name: Option<String>,
        #[command(flatten)]
        session: SessionArgs,
    },
    /// Close the project's terminals and pause automatic launches until Open
    Close {
        slug: String,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        session: SessionArgs,
    },
    /// The coordinator: send it a sentence
    Coordinator {
        #[command(subcommand)]
        command: CoordinatorCommand,
    },
    /// Print the digest the coordinator reads at the start of every turn
    Context {
        slug: String,
        /// Print without recording the inbox items as seen or updating memory hash state
        #[arg(long)]
        peek: bool,
        /// Print full unfolded Tasks (including done items) and full Memory index
        #[arg(long)]
        full: bool,
        /// Print only the named section(s): comma-separated list of inbox, threads, tasks, memory, routines
        #[arg(long, value_name = "SECTIONS", value_delimiter = ',')]
        section: Vec<String>,
    },
    /// Who TASKS.md tasks may be assigned to: this project's thread profiles here, and `me`
    Assignable {
        slug: String,
        /// Exit with an error unless OWNER (me or PROFILE) is valid
        #[arg(long, value_name = "OWNER")]
        check: Option<String>,
    },
    /// Print threads grouped by what needs you
    Overview {
        slug: Option<String>,
        /// List every project, not only the ones in use (a live coordinator, or a thread that is open or starting)
        #[arg(long)]
        all: bool,
        /// Print only what waits on a person, across every project: the `Waiting on you` and `Ready for review` threads with how long they have waited, and each project's unhandled inbox items. Read only: nothing is marked seen
        #[arg(long)]
        needs_you: bool,
        /// Machine-readable JSON summary of projects, lanes, threads, and unhandled inbox items (read only)
        #[arg(long, conflicts_with = "wait")]
        json: bool,
        /// Include a short preview of the latest completed reply from each project's live Codex or Pi coordinators
        #[arg(long, requires = "json")]
        reply_previews: bool,
        /// Wait for Enter before exiting (only when on a terminal; for a person running it by hand)
        #[arg(long, conflicts_with = "json")]
        wait: bool,
    },
    /// Inbox items
    Inbox {
        #[command(subcommand)]
        command: InboxCommand,
    },
    /// TASKS.md: add, move, tick, delete, tidy or thread a task without touching any other byte
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Lanes: the project's lines of work and who coordinates each
    Lane {
        #[command(subcommand)]
        command: LaneCommand,
    },
    /// Threads: the project's worker agents
    Thread {
        #[command(subcommand)]
        command: ThreadCommand,
    },
    /// Routines: scheduled prompts
    Routine {
        #[command(subcommand)]
        command: RoutineCommand,
    },
    /// Move a project folder to the trash (no worktree, branch or PR is touched)
    Delete {
        slug: String,
        /// Delete even though coordinator or thread panes are alive
        #[arg(long)]
        force: bool,
    },
    /// Give a project a new slug (its folder name), and with --name a new display name.
    /// Refused while a thread is not resolved. While agents run in the project folder
    /// (its coordinator too) the ticker does it once they are idle: it closes their
    /// panes, renames, and reopens the coordinator in the new folder
    Rename {
        slug: String,
        new_slug: String,
        /// The new display name (default: keep it)
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Print the plan and change nothing
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        session: SessionArgs,
    },
    /// Agent profiles: named launch setups (harness, model, effort, flags) and which ones threads and coordinators may use
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Manage live agent sessions (for example reloading idle sessions after an account switch)
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Safety settings
    Safety {
        #[command(subcommand)]
        command: SafetyCommand,
    },
    /// Print the coordinator skill, or check it against the CLI with --check
    Skill {
        /// Check that CLI subcommands and notable flags are documented in skill/COORDINATOR.md
        #[arg(long)]
        check: bool,
    },
    /// Check the setup: versions, tools, root, ticker and each project's files and session
    Doctor {
        /// Repair what can be repaired: priming files, uploads/, stale binary paths
        #[arg(long)]
        fix: bool,
        #[command(flatten)]
        session: SessionArgs,
    },
    /// List what a project left behind (orphan worktrees, merged branches, tabs, old folders) and remove it
    Sweep {
        /// The project to sweep (omit with --all)
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        slug: Option<String>,
        /// Sweep every project under --root
        #[arg(long, conflicts_with = "slug")]
        all: bool,
        /// Only list
        #[arg(long)]
        dry_run: bool,
        /// Remove without asking
        #[arg(long)]
        yes: bool,
    },
    /// Change one setting in PROJECT.md (name, coordinator_profile, thread_profile, auto_resolve_days, auto_resolve_nopr, nudge, coordinator_turn_limit, base, repos.add, repos.remove)
    Set { slug: String, key: String, value: String },
    /// Open a file: a text file in an editor in this terminal ($VISUAL, else $EDITOR), anything else with the system opener
    OpenFile { path: PathBuf },
    /// Open a URL (a pull request) in the browser
    OpenUrl { url: String },
    /// Report what the agent is doing (run by an agent in its own terminal)
    Report {
        /// The whole requested outcome and its checks are finished
        #[arg(long)]
        done: bool,
        /// Two to four words. Use `Waiting for you` only for a pending user decision, permission, or manual action.
        #[arg(long, default_value = "")]
        activity: String,
    },
    /// Print the progress record of this pane, or of --pane
    Progress {
        #[arg(long, value_name = "ID")]
        pane: Option<String>,
    },
    /// Say what this build is and how to move it (it comes from a checkout; there is no release feed)
    Update {
        /// Print this build's version and how to rebuild it; change nothing
        #[arg(long)]
        check: bool,
    },
    /// Open or close a project-tagged shell tab in the shared "Shells" Space
    #[command(subcommand_negates_reqs = true, args_conflicts_with_subcommands = true)]
    Shell {
        #[command(subcommand)]
        command: Option<ShellCommand>,
        /// Registered project slug
        #[arg(required = true)]
        slug: Option<String>,
        /// Short tab name (displayed as `<slug>:<name>`)
        #[arg(long, value_name = "TAB_NAME", required = true)]
        name: Option<String>,
        /// Working directory (default: project's canonical folder)
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Command to run immediately (pastes command and presses Enter)
        #[arg(long, value_name = "CMD", conflicts_with = "prefill")]
        run: Option<String>,
        /// Command to pre-fill in the shell input without pressing Enter
        #[arg(long, value_name = "CMD", conflicts_with = "run")]
        prefill: Option<String>,
        /// Focus the opened tab/Space in the Herdr desktop app
        #[arg(long)]
        focus: bool,
        /// Emit machine-readable JSON metadata
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        session: SessionArgs,
    },
    /// The background ticker
    Ticker {
        #[command(subcommand)]
        command: TickerCommand,
    },
}

#[derive(Subcommand)]
enum ShellCommand {
    /// Close live project shell tab(s) in the shared "Shells" Space
    Close {
        /// Registered project slug
        slug: String,
        /// Close only the named shell tab (`<slug>:<name>`)
        #[arg(long, value_name = "TAB_NAME", conflicts_with = "all", required_unless_present = "all")]
        name: Option<String>,
        /// Close all live shell tabs belonging to this project
        #[arg(long, conflicts_with = "name", required_unless_present = "name")]
        all: bool,
        /// Emit machine-readable JSON metadata
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        session: SessionArgs,
    },
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Append a task to a list (creates the list and, when needed, the file skeleton)
    Add {
        slug: String,
        /// The list: a shared `## <list>` heading, or with --lane the part after `<lane>/`
        list: String,
        title: String,
        /// The owner, in TASKS.md's existing syntax: me or PROFILE
        #[arg(long, value_name = "OWNER")]
        owner: Option<String>,
        /// Write into this lane's list (`## <label>/<list>`) instead of the shared one
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
        /// Indented notes under the task line (a literal \n starts another line)
        #[arg(long, value_name = "TEXT")]
        notes: Option<String>,
    },
    /// Move a uniquely titled task line and its notes to another list
    Move {
        slug: String,
        title: String,
        /// The target list: a shared `## <list>` heading or `<lane>/<list>` for your own lane
        list: String,
        /// Operate as this lane (by id, name or label) instead of the caller's own
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
    },
    /// Tick a task's checkbox (`- [ ]` -> `- [x]`); the line stays
    Done {
        slug: String,
        title: String,
        /// Operate as this lane (by id, name or label) instead of the caller's own
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
    },
    /// Delete a task and its indented notes; an empty list heading stays
    Delete {
        slug: String,
        title: String,
        /// Operate as this lane (by id, name or label) instead of the caller's own
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
    },
    /// Clear stale blank lines; no task line, note or heading text changes, and no heading goes without --prune-empty
    Tidy {
        slug: String,
        /// Print every place it would change, with line numbers, and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Also remove a `## ` heading whose whole body is blank lines (never on by default: `## Backlog` is the skeleton `hp task add` writes)
        #[arg(long)]
        prune_empty: bool,
    },
    /// Record the thread that runs a task, optionally setting its owner in the same write
    Thread {
        slug: String,
        title: String,
        /// The thread id, for example t-0012 (omit with --clear)
        thread: Option<String>,
        /// Remove the thread id instead of setting one
        #[arg(long, conflicts_with = "thread")]
        clear: bool,
        /// Set or replace the task's owner in the same write
        #[arg(long, value_name = "OWNER")]
        owner: Option<String>,
        /// Operate as this lane (by id, name or label) instead of the caller's own
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
    },
    /// Set, append to, or clear the indented notes under a task
    Notes {
        slug: String,
        title: String,
        /// Replace the task's notes with TEXT (a literal \n starts another line)
        #[arg(long, value_name = "TEXT", conflicts_with_all = ["append", "clear", "text_file"], required_unless_present_any = ["append", "clear", "text_file"])]
        set: Option<String>,
        /// Append TEXT as new indented note line(s) under the task (a literal \n starts another line)
        #[arg(long, value_name = "TEXT", conflicts_with_all = ["set", "clear", "text_file"], required_unless_present_any = ["set", "clear", "text_file"])]
        append: Option<String>,
        /// Replace the task's notes verbatim from FILE (`-` reads standard input)
        #[arg(long, value_name = "FILE", conflicts_with_all = ["set", "append", "clear"], required_unless_present_any = ["set", "append", "clear"])]
        text_file: Option<String>,
        /// Remove all indented notes under the task
        #[arg(long, conflicts_with_all = ["set", "append", "text_file"], required_unless_present_any = ["set", "append", "text_file"])]
        clear: bool,
        /// Operate as this lane (by id, name or label) instead of the caller's own
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
    },
}

#[derive(Subcommand)]
enum InboxCommand {
    /// List unhandled (or archived `--done`) inbox items (read only)
    List {
        slug: String,
        /// Show only items belonging to this lane (by id, name or label)
        #[arg(long, value_name = "LANE", conflicts_with = "all_lanes")]
        lane: Option<String>,
        /// Show items across all lanes (default)
        #[arg(long, conflicts_with = "lane")]
        all_lanes: bool,
        /// List archived items in inbox/done/ instead of unhandled items
        #[arg(long)]
        done: bool,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Move handled items to inbox/done/
    Done {
        slug: String,
        #[arg(value_name = "ITEM_ID", required_unless_present_any = ["all", "all_lanes", "seen"])]
        ids: Vec<String>,
        /// Archive unhandled items in the caller's lane (or `--lane`)
        #[arg(long, conflicts_with_all = ["ids", "seen"])]
        all: bool,
        /// Archive unhandled items already rendered in the last `hp context` for this lane (or `--lane`)
        #[arg(long, conflicts_with_all = ["ids", "all", "all_lanes"])]
        seen: bool,
        /// Archive unhandled items of this lane (by id, name or label) instead of the caller's own
        #[arg(long, value_name = "LANE", conflicts_with_all = ["ids", "all_lanes"])]
        lane: Option<String>,
        /// Archive unhandled items across every lane
        #[arg(long, conflicts_with_all = ["ids", "seen"])]
        all_lanes: bool,
        /// Allow `--all-lanes` even when invoked from inside a lane coordinator pane
        #[arg(long, requires = "all_lanes")]
        force: bool,
    },
    /// Show the full metadata and body of one inbox item (unhandled or done; read only)
    Show {
        slug: String,
        /// The inbox item id
        id: String,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Reply to a handoff inbox item (writes a reply handoff with `in_reply_to` and archives the original)
    Reply {
        slug: String,
        /// The inbox item id to reply to
        id: String,
        /// The reply body; `-` reads standard input
        #[arg(long, value_name = "FILE", conflicts_with = "text", required_unless_present = "text")]
        text_file: Option<String>,
        /// Inline reply body text
        #[arg(long, value_name = "TEXT", conflicts_with = "text_file", required_unless_present = "text_file")]
        text: Option<String>,
        /// Wake the target lane's coordinator if none is currently running (no-op when already live)
        #[arg(long)]
        open: bool,
    },
}

#[derive(Subcommand)]
enum LaneCommand {
    /// Every lane with its status, default, last activity and the rule each
    /// live pane matched (the same fact `context` prints on its
    /// `Coordinators:` line)
    List {
        slug: String,
        #[arg(long)]
        json: bool,
    },
    /// Claim the current pane as LANE's coordinator (run it in that pane)
    Adopt {
        /// The lane name (or id)
        lane: String,
        /// The project; default: the project whose home this pane works in
        #[arg(long, value_name = "SLUG")]
        project: Option<String>,
    },
    /// Point a lane (and its threads) at another coordinator pane: the explicit handover
    Assign {
        /// The lane name (or id)
        lane: String,
        /// The pane that becomes its coordinator
        pane: String,
        #[arg(long, value_name = "SLUG")]
        project: Option<String>,
    },
    /// Change a lane's display label, and optionally its CLI name
    Rename {
        /// The lane name (or id)
        lane: String,
        /// The new display label
        label: String,
        /// The new CLI handle
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        #[arg(long, value_name = "SLUG")]
        project: Option<String>,
    },
    /// Retire a lane once none of its threads is open
    Close {
        /// The lane name (or id)
        lane: String,
        #[arg(long, value_name = "SLUG")]
        project: Option<String>,
    },
    /// Reopen a closed lane (starts no agent)
    Open {
        /// The lane name (or id)
        lane: String,
        #[arg(long, value_name = "SLUG")]
        project: Option<String>,
    },
    /// Send an asynchronous handoff item to a project lane's inbox (offline-safe, nudged when idle)
    Send {
        /// Target project slug
        project: String,
        /// Target lane (by id, name or label); default: the target project's default lane
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
        /// Short topic for the handoff item
        #[arg(long, value_name = "TOPIC")]
        subject: String,
        /// The message body; `-` reads standard input
        #[arg(long, value_name = "FILE", conflicts_with = "text", required_unless_present = "text")]
        text_file: Option<String>,
        /// Inline message body text
        #[arg(long, value_name = "TEXT", conflicts_with = "text_file", required_unless_present = "text_file")]
        text: Option<String>,
        /// Thread id this handoff concerns (attached as `thread` metadata on the inbox item)
        #[arg(long, value_name = "THREAD_ID")]
        about_thread: Option<String>,
        /// Wake the target lane's coordinator if none is currently running (no-op when already live)
        #[arg(long)]
        open: bool,
    },
}

#[derive(Subcommand)]
enum CoordinatorCommand {
    /// Send a sentence to the project's coordinator (a person or a script; `--lane` names the lane)
    Prompt {
        slug: String,
        /// The lane to send to (by id, name or label); default: the caller's own
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
        /// The text; `-` reads standard input
        #[arg(long, value_name = "FILE")]
        text_file: String,
    },
}

#[derive(Subcommand)]
enum ThreadCommand {
    /// Start a thread: its own worktree and branch for --repo, else a folder of its own on threads/<id>/
    Start {
        slug: String,
        #[arg(long)]
        title: String,
        #[arg(long, value_name = "PATH")]
        repo: Option<String>,
        /// The agent's profile (harness, model, effort, flags), one the project allows (default: thread_profile in PROJECT.md); `context` lists them
        #[arg(long, alias = "agent", value_name = "NAME")]
        profile: Option<String>,
        /// Where the thread works, not which agent runs in it: `worktree` (its own worktree and branch under ~/.herdr/worktrees/…; the default with --repo), `checkout` (the repository's main checkout, no branch of its own), `local` (a folder of its own under the project's threads/<id>/, no repository; the default without a repo). Every kind puts the thread's tab in the project's thread Space, `<display name> Threads`; `tab` and `home` are the old names of `local` and still work (docs/thread-space.md)
        #[arg(long, value_name = "worktree|checkout|local")]
        kind: Option<String>,
        /// The ref its worktree starts from (default: the repository's own `base` in PROJECT.md, else the project's, else the remote's default branch such as origin/main)
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// The task; `-` reads standard input
        #[arg(long, value_name = "FILE")]
        task_file: String,
        /// Delegating this TASKS.md task (its title as written there): its notes are added to the task, and its owner gives --profile
        #[arg(long, value_name = "TITLE")]
        from_task: Option<String>,
        /// Wait until this upstream thread resolves without error before launching; repeatable
        #[arg(long = "after", value_name = "THREAD_ID")]
        after: Vec<String>,
        /// Inline this project memory file (e.g. `decisions.md` or `memory/decisions.md`) into the thread's brief; repeatable
        #[arg(long = "memory", value_name = "FILE")]
        memory: Vec<String>,
        /// Override lightweight conflict guards (such as a second active `--kind checkout` thread on the same repository)
        #[arg(long)]
        force: bool,
    },
    /// Bring back a thread whose pane is gone or whose start failed
    Restart {
        slug: String,
        id: String,
        /// Restart with another profile the project allows (default: the thread's own)
        #[arg(long, alias = "agent", value_name = "NAME")]
        profile: Option<String>,
    },
    /// Drop `--after` dependencies on a queued thread to launch it now, or `--cancel` it cleanly
    Unqueue {
        slug: String,
        id: String,
        /// Cancel the queued thread cleanly instead of launching it
        #[arg(long)]
        cancel: bool,
    },
    /// Send a follow-up to a thread's agent (recorded in its task file)
    Prompt {
        slug: String,
        id: String,
        /// The text; `-` reads standard input
        #[arg(long, value_name = "FILE")]
        text_file: String,
        /// The text is the user's own words, forwarded unchanged: its entry in the task file says so, instead of standing as the coordinator's own summary
        #[arg(long)]
        verbatim: bool,
    },
    /// A thread's Next list: print it, forward line N as a prompt, or add a line
    Next {
        slug: String,
        id: String,
        /// Forward this line (1-based) to the thread as a prompt
        #[arg(long, value_name = "N", conflicts_with = "add")]
        line: Option<usize>,
        /// Add a line to the list
        #[arg(long, value_name = "TEXT")]
        add: Option<String>,
    },
    /// Send Escape to a thread's pane (the harness's own interrupt)
    Stop { slug: String, id: String },
    /// Deliver a thread's brief now, when its agent is ready but the ticker has not sent it yet
    Brief { slug: String, id: String },
    /// Print what a thread's pane shows now (a trust dialog, a question menu, a permission prompt)
    Read {
        slug: String,
        id: String,
        /// Read the last N lines of scrollback instead of the visible screen
        #[arg(long, value_name = "N")]
        lines: Option<usize>,
    },
    /// Answer what a thread's pane shows: type --text (no Enter), then press the keys (enter, esc, up, down, tab, 1, y, ctrl+c)
    Keys {
        slug: String,
        id: String,
        #[arg(value_name = "KEY")]
        keys: Vec<String>,
        /// Literal text typed before the keys
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        text: Option<String>,
    },
    /// List threads with live state and group
    List {
        slug: String,
        #[arg(long)]
        json: bool,
        /// Show only threads belonging to this lane (by id, name or label)
        #[arg(long, value_name = "LANE", conflicts_with = "all_lanes")]
        lane: Option<String>,
        /// Show threads across all lanes (default)
        #[arg(long, conflicts_with = "lane")]
        all_lanes: bool,
        /// Exclude resolved threads
        #[arg(long, conflicts_with_all = ["needs_you", "group"])]
        open: bool,
        /// Show only threads needing attention (waiting-on-you or ready-for-review)
        #[arg(long, conflicts_with_all = ["open", "group"])]
        needs_you: bool,
        /// Show only threads in this group (ready-for-review, waiting-on-you, working, landing, queued, idle, resolved)
        #[arg(long, value_name = "GROUP", conflicts_with_all = ["open", "needs_you"])]
        group: Option<String>,
    },
    /// Show one thread's record, group, note and Next list
    Show {
        slug: String,
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Cross-check thread records against herdr's agents and panes (read only)
    Audit {
        /// The project; default: the project of the terminal this runs in
        slug: Option<String>,
        /// Machine-readable findings
        #[arg(long)]
        json: bool,
    },
    /// Record an existing local agent pane as a thread of this project
    Adopt {
        slug: String,
        #[arg(long, value_name = "ID")]
        pane: String,
        #[arg(long)]
        title: String,
        /// Optional task; `-` reads standard input
        #[arg(long, value_name = "FILE")]
        task_file: Option<String>,
    },
    /// Record that the user has seen the current report
    Ack { slug: String, id: String },
    /// Resolve a thread: final copy home, then its worktree, merged branch and tab are cleaned up (reports and library are kept)
    Resolve {
        slug: String,
        id: String,
        #[arg(long, conflicts_with_all = ["keep_worktree", "skip_copy", "discard_uncopied", "abandon", "done"])]
        reopen: bool,
        /// Keep the worktree and branch
        #[arg(long)]
        keep_worktree: bool,
        /// Resolve even though the final copy cannot be made (the worktree is then kept)
        #[arg(long)]
        skip_copy: bool,
        /// Remove the worktree even though not everything in it was copied home
        #[arg(long)]
        discard_uncopied: bool,
        /// Mark the thread as abandoned (blocks downstream `--after` threads and never auto-ticks TASKS.md)
        #[arg(long, conflicts_with_all = ["reopen", "done"])]
        abandon: bool,
        /// Mark the thread's work as delivered and auto-tick any linked unchecked TASKS.md item
        #[arg(long, conflicts_with_all = ["reopen", "abandon"])]
        done: bool,
    },
}

/// One project's line in `list`, collected once so the text and the JSON answer
/// the same numbers from the same reads.
struct Listed {
    slug: String,
    name: String,
    folder: String,
    threads: usize,
    /// `(token, label, count)`, in `Group::rank` order (needs-you first).
    groups: Vec<(&'static str, &'static str, usize)>,
}

/// `list`: one line per project with what its threads need, or the same facts as
/// JSON. Read only — it never marks items seen and writes no state.
fn list(ctx: &Ctx, json: bool) -> Result<()> {
    let mut listed: Vec<Listed> = Vec::new();
    let mut sessions = threads::SessionCache::new();
    for slug in project::list_slugs(&ctx.root) {
        let project = Project::load(&ctx.root, &slug)?;
        let mut counts: std::collections::BTreeMap<u8, (&'static str, &'static str, usize)> = std::collections::BTreeMap::new();
        let mut threads = 0;
        let view = sessions.for_project(ctx, &project);
        for row in threads::rows_with_view(&project, view) {
            let entry = counts.entry(row.group.rank()).or_insert((row.group.token(), row.group.label(), 0));
            entry.2 += 1;
            threads += 1;
        }
        listed.push(Listed {
            slug: slug.clone(),
            name: project.display_name(),
            folder: project.dir().to_string_lossy().into_owned(),
            threads,
            groups: counts.into_values().collect(),
        });
    }
    if json {
        let values: Vec<serde_json::Value> = listed
            .iter()
            .map(|p| {
                serde_json::json!({
                    "slug": p.slug,
                    "name": p.name,
                    "folder": p.folder,
                    "threads": p.threads,
                    "groups": p
                        .groups
                        .iter()
                        .map(|(token, label, count)| serde_json::json!({ "token": token, "label": label, "count": count }))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&values)?);
        return Ok(());
    }
    for p in &listed {
        let summary: Vec<String> = p.groups.iter().map(|(_, label, n)| format!("{label}: {n}")).collect();
        println!("{}\t{}", p.slug, if summary.is_empty() { "no threads".to_string() } else { summary.join(", ") });
    }
    Ok(())
}

/// `-` is standard input; a relative path is relative to the caller's directory.
fn read_text(file: &str) -> Result<String> {
    use std::io::Read;
    if file == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        Ok(text)
    } else {
        std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("could not read {file}: {e}"))
    }
}

#[derive(Subcommand)]
enum RoutineCommand {
    /// Enable or disable a routine
    Toggle {
        slug: String,
        name: String,
        #[arg(long, conflicts_with = "off")]
        on: bool,
        #[arg(long)]
        off: bool,
    },
    /// List routines with their schedules and last/next run
    List { slug: String },
}

/// The typed fields of a profile, for `add` and `edit`.
#[derive(Args)]
struct ProfileFields {
    /// Model name, passed as --model (empty: the harness's default)
    #[arg(long, value_name = "NAME")]
    model: Option<String>,
    /// Reasoning effort: claude low..max, codex none..ultra, copilot none..max, pi/omp off..max (others: put it in --arg or the model id)
    #[arg(long, value_name = "LEVEL")]
    effort: Option<String>,
    /// One line on when to use it; the coordinator reads it when choosing
    #[arg(long, value_name = "TEXT")]
    description: Option<String>,
    /// An extra argument for the agent CLI, repeatable (--arg --config --arg ~/.omp/agent/luna.yml)
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    args: Vec<String>,
}

#[derive(Subcommand)]
enum SessionCommand {
    /// Gracefully restart idle open panes for a harness and resume their existing conversations
    Reload(crate::session_reload::Options),
    /// Internal detached worker for safely reloading the caller's own pane last
    #[command(hide = true)]
    ReloadSelf(crate::session_reload::ReloadSelfOptions),
}

#[derive(Subcommand)]
enum ProfileCommand {
    /// Preview and confirm a profile change in currently open projects
    Switch(crate::profile_switch::Options),
    /// List the profiles (yours and the installed, signed-in harnesses), and with --project what it allows
    List {
        #[arg(long, value_name = "SLUG")]
        project: Option<String>,
        /// Only configured profile names (excluding built-in bare harnesses), one per line
        #[arg(long, conflicts_with = "project")]
        names: bool,
    },
    /// Print a profile's launch setup here as JSON (default: [defaults] thread_profile)
    Resolve {
        name: Option<String>,
    },
    /// Add a profile (coordinator may run when explicitly asked by the user in chat; never on its own or from inbox/reports/routines)
    Add {
        name: String,
        /// The harness: an agent kind (claude, codex, cursor, gemini, opencode, copilot, omp, pi, ...)
        #[arg(long, value_name = "KIND")]
        agent: String,
        #[command(flatten)]
        fields: ProfileFields,
        /// Use it only when the user names it in a request: never a default, never a task owner, and this project's allow-list need not name it
        #[arg(long)]
        on_request: bool,
    },
    /// Change a profile's fields; --arg replaces its arguments, empty --description clears it (coordinator may run when explicitly asked by the user in chat; never on its own or from inbox/reports/routines)
    Edit {
        name: String,
        #[arg(long, value_name = "KIND")]
        agent: Option<String>,
        #[command(flatten)]
        fields: ProfileFields,
        /// Remove all its extra arguments
        #[arg(long, conflicts_with = "args")]
        clear_args: bool,
        /// Make it on request only
        #[arg(long, conflicts_with = "no_on_request")]
        on_request: bool,
        /// Make it an ordinary profile again (one the allow-lists govern)
        #[arg(long = "no-on-request", conflicts_with = "on_request")]
        no_on_request: bool,
    },
    /// Remove a profile (coordinator may run when explicitly asked by the user in chat; never on its own or from inbox/reports/routines)
    Remove { name: String },
    /// Set which profiles threads or coordinators may use, for one project or as the default for all (a person at a terminal only)
    Allow {
        #[arg(value_parser = ["threads", "coordinator"])]
        role: String,
        #[arg(required_unless_present = "all")]
        names: Vec<String>,
        /// Only this project (default: every project without its own list)
        #[arg(long, value_name = "SLUG")]
        project: Option<String>,
        /// Allow every profile (removes the list)
        #[arg(long, conflicts_with = "names")]
        all: bool,
    },
    /// The profile new projects start with for threads or coordinators; one project's own is `set <slug> thread_profile NAME` (coordinator may run when explicitly asked by the user in chat; never on its own or from inbox/reports/routines)
    Default {
        #[arg(value_parser = ["threads", "coordinator"])]
        role: String,
        name: String,
    },
}

#[derive(Subcommand)]
enum SafetyCommand {
    /// Print the effective safety settings, where each comes from, and how to change them
    Show {
        /// A project, or --global for the all-projects defaults
        #[arg(allow_hyphen_values = true)]
        target: String,
    },
    /// Turn yolo mode on or off for a project or, with --global, for all projects (a person at a terminal only)
    Yolo {
        /// A project, or --global for the all-projects default
        #[arg(allow_hyphen_values = true)]
        target: String,
        /// on, off, or default (use the all-projects value)
        #[arg(value_parser = ["on", "off", "default"])]
        state: String,
    },
    /// Change one safety setting for a project or, with --global, for all projects (a person at a terminal only)
    Set {
        /// A project, or --global for the all-projects defaults
        #[arg(allow_hyphen_values = true)]
        target: String,
        /// yolo, start_threads, trust_screens, coordinator_agent_args or thread_agent_args
        key: String,
        /// The value (arguments for *_agent_args, none for an empty list), or `default`
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        value: Vec<String>,
    },
}

#[derive(Subcommand)]
enum TickerCommand {
    /// Start the ticker if it is not running (does nothing when there are no projects)
    Start,
    /// Run the ticker loop in the foreground
    Run,
    /// Ask the running ticker to exit and wait for it
    Stop,
    /// Show the running ticker's version, root and tool resolution
    Status,
}

fn profile_change(ctx: &Ctx, command: ProfileCommand) -> Result<crate::profiles::Change> {
    use crate::profiles::{Change, Entry, Role};
    Ok(match command {
        ProfileCommand::List { .. } | ProfileCommand::Resolve { .. } | ProfileCommand::Switch(_) => bail!("this profile command has its own handler"),
        ProfileCommand::Add { name, agent, fields, on_request } => Change::Add {
            name,
            entry: Entry {
                agent,
                model: fields.model.unwrap_or_default(),
                effort: fields.effort.unwrap_or_default(),
                args: fields.args,
                description: fields.description.unwrap_or_default(),
                on_request,
            },
        },
        ProfileCommand::Edit { name, agent, fields, clear_args, on_request, no_on_request } => Change::Edit {
            name,
            agent,
            model: fields.model,
            effort: fields.effort,
            description: fields.description,
            args: if clear_args { Some(Vec::new()) } else { (!fields.args.is_empty()).then_some(fields.args) },
            on_request: on_request.then_some(true).or(no_on_request.then_some(false)),
        },
        ProfileCommand::Remove { name } => Change::Remove { name },
        ProfileCommand::Allow { role, names, project, all } => Change::Allow {
            role: Role::parse(&role)?,
            project: project.map(|slug| Project::load(&ctx.root, &slug).map(|p| p.canonical_dir())).transpose()?,
            names: (!all).then_some(names),
        },
        ProfileCommand::Default { role, name } => Change::Default { role: Role::parse(&role)?, name },
    })
}

/// Resolves which lane `hp inbox done --all` archives:
/// - `--all-lanes` returns `None` (archive across every lane).
/// - `--lane <handle>` resolves by id, name, or label in `lanes.json`.
/// - Otherwise, when `lanes.json` is in use, resolves the caller's lane
///   (falling back to the default lane); pre-lane projects return `None`.
fn resolve_inbox_done_lane(ctx: &Ctx, project: &Project, lane: Option<&str>, all_lanes: bool, force: bool) -> Result<Option<String>> {
    if all_lanes {
        if !force && lanes::split_in_use(project) {
            match lanes::caller_lane_resolution(ctx, project) {
                lanes::LaneResolution::Known { lane, .. } => {
                    bail!(
                        "refusing `--all-lanes` from inside lane `{lane}`'s coordinator pane (it would archive other lanes' unhandled items); run from a plain shell, use `--all` for your own lane, or pass `--force`"
                    );
                }
                lanes::LaneResolution::Ambiguous { reason } => {
                    bail!(
                        "refusing `--all-lanes` from an ambiguous coordinator pane ({reason}); adopt a lane first, run from a plain shell, or pass `--force`"
                    );
                }
                lanes::LaneResolution::None => {}
            }
        }
        return Ok(None);
    }
    if let Some(handle) = lane {
        if let Some(registry) = lanes::Registry::load(project) {
            let found = registry
                .find(handle)
                .ok_or_else(|| anyhow::anyhow!("no lane `{handle}` in `{}`", project.slug))?;
            return Ok(Some(found.id.clone()));
        }
        if handle == lanes::FALLBACK_ID {
            return Ok(Some(lanes::FALLBACK_ID.to_string()));
        }
        bail!("no lane `{handle}` in `{}`", project.slug);
    }
    if !lanes::split_in_use(project) {
        return Ok(None);
    }
    match lanes::caller_lane_resolution(ctx, project) {
        lanes::LaneResolution::Known { lane, .. } => Ok(Some(lane)),
        lanes::LaneResolution::Ambiguous { reason } => {
            bail!("cannot determine which lane's inbox to archive from an ambiguous coordinator pane ({reason}); pass `--lane <lane>` or run `hp lane adopt <lane>`")
        }
        lanes::LaneResolution::None => Ok(Some(lanes::default_lane_id(project))),
    }
}

/// Resolves the lane `hp task move/done/delete/thread` operate as:
/// explicit `--lane <id|name|label>` when given, else the caller's own lane.
fn resolve_task_lane(ctx: &Ctx, project: &Project, lane: Option<&str>) -> Result<Option<String>> {
    if let Some(handle) = lane {
        if let Some(registry) = lanes::Registry::load(project) {
            let found = registry
                .find(handle)
                .ok_or_else(|| anyhow::anyhow!("no lane `{handle}` in `{}`", project.slug))?;
            return Ok(Some(found.id.clone()));
        }
        if handle == lanes::FALLBACK_ID || handle == lanes::DEFAULT_NAME {
            return Ok(Some(lanes::FALLBACK_ID.to_string()));
        }
        bail!("no lane `{handle}` in `{}`", project.slug);
    }
    task_caller_lane(ctx, project)
}

/// The lane `hp task move` / `hp task done` run as, for the cross-lane guard.
/// A project without a registry has no lanes, so there is nothing to guard; an
/// external shell reads as the default lane (§10), while an ambiguous
/// coordinator pane refuses rather than silently falling back to `c-1`.
fn task_caller_lane(ctx: &Ctx, project: &Project) -> Result<Option<String>> {
    if !lanes::split_in_use(project) {
        return Ok(None);
    }
    match lanes::caller_lane_resolution(ctx, project) {
        lanes::LaneResolution::Known { lane, .. } => Ok(Some(lane)),
        lanes::LaneResolution::Ambiguous { reason } => {
            bail!("cannot determine caller lane from an ambiguous coordinator pane ({reason}); pass `--lane <lane>` or run `hp lane adopt <lane>`")
        }
        lanes::LaneResolution::None => Ok(Some(lanes::default_lane_id(project))),
    }
}

/// Commands that never need opportunistic `hp_session` syncing (for example
/// high-frequency thread `hp report` calls or background ticker commands).
fn should_sync_agy_session(command: &Command) -> bool {
    !matches!(
        command,
        Command::Report { .. }
            | Command::Close { .. }
            | Command::Progress { .. }
            | Command::Ticker { .. }
            | Command::Update { .. }
            | Command::OpenFile { .. }
            | Command::OpenUrl { .. }
            | Command::Profile { command: ProfileCommand::Switch(_) }
            | Command::Session { .. }
    )
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let env = Env::from_process()?;
    let config_dir = env.config_dir();
    let root = paths::resolve_root(cli.root.as_deref(), &env, &config_dir)?;
    let runner = RealRunner;
    let ctx = Ctx {
        env: &env,
        root,
        config_dir,
        runner: &runner,
        detached_ticker: true,
    };
    if should_sync_agy_session(&cli.command) || matches!(cli.command, Command::Report { .. }) {
        crate::core::sync_native_session(&ctx);
    }

    match cli.command {
        Command::New { name, repos, thread_profile, coordinator_profile } => {
            let repos = repos.into_iter().map(|path| project::Repo { path, ..Default::default() }).collect();
            let config = crate::profiles::load(&ctx.config_dir)?;
            let thread = thread_profile.unwrap_or_else(|| config.new_project_default(crate::profiles::Role::Thread));
            let coordinator = coordinator_profile.unwrap_or_else(|| config.new_project_default(crate::profiles::Role::Coordinator));
            for (key, name) in [("thread_profile", &thread), ("coordinator_profile", &coordinator)] {
                if config.profiles.get(name.as_str()).is_some_and(|entry| entry.on_request) {
                    // A project default is picked silently on every launch, and
                    // `set <slug> {key}` refuses an on-request profile, so such a
                    // project could not be fixed with a command afterwards.
                    bail!(
                        "`{name}` is on request only: pass it explicitly with `--profile` (threads or `hp open`), it cannot be a project default. Use `hp profile edit {name} --no-on-request`, or pick another profile for {key}"
                    );
                }
                if config.get(name).is_none() {
                    bail!("there is no profile `{name}`; `profile list` shows them");
                }
            }
            let project = project::create(&ctx.root, &name, repos)?;
            crate::profiles::write_project_defaults(&project, &thread, &coordinator)?;
            let prefix = coordinator::current_prefix(&ctx.root)?;
            project::write_priming(&project, &prefix, "new")?;
            println!("created `{}` at {}", project.slug, project.dir().display());
            Ok(())
        }
        Command::List { json } => list(&ctx, json),
        Command::Open { slug, profile, new, tab, rebind, lane, lane_name, session } => {
            let person = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            coordinator::open_explicit(
                &ctx,
                &slug,
                &OpenOptions {
                    session: session.into(),
                    rebind,
                    profile,
                    new,
                    // Only a person at a terminal gets the agent in place; an
                    // agent's shell tool or a script runs `open` without one.
                    here: !tab && person,
                    lane,
                    lane_name,
                    background: false,
                    fresh_on_reuse: false,
                },
            )
        }
        Command::Close { slug, json, session } => {
            let result = lifecycle::close(&ctx, &slug, &session.into());
            if json {
                println!("{}", serde_json::to_string(&result)?);
            } else {
                if result.ok {
                    println!("closed `{slug}` ({} terminals); `hp open {slug}` resumes launches", result.closed.len());
                }
                for failure in &result.failures {
                    eprintln!("{}{}", failure.address.as_ref().map(|address| format!("{address}: ")).unwrap_or_default(), failure.message);
                }
                if !result.remaining.is_empty() {
                    eprintln!("still live: {}", result.remaining.join(", "));
                }
                if !result.session_warnings.is_empty() {
                    eprintln!("native session not recorded for: {}", result.session_warnings.join(", "));
                }
            }
            if !result.ok {
                bail!("could not verify a complete close for `{slug}`; retry `hp close {slug}`");
            }
            Ok(())
        }
        Command::Coordinator { command } => match command {
            CoordinatorCommand::Prompt { slug, lane, text_file } => {
                let text = read_text(&text_file)?;
                match lane.as_deref() {
                    Some(lane) => coordinator::prompt_to(&ctx, &slug, &text, Some(lane)),
                    None => coordinator::prompt(&ctx, &slug, &text),
                }
            }
        },
        Command::Context { slug, peek, full, section } => {
            let sections = coordinator::ContextSection::parse_list(&section)?;
            coordinator::context(&ctx, &slug, &coordinator::ContextOptions { peek, full, sections })
        }
        Command::Assignable { slug, check } => crate::assign::run(&ctx, &slug, check.as_deref()),
        Command::Overview { slug, all, needs_you, json, wait, reply_previews } => overview::run(&ctx, slug.as_deref(), all, wait, needs_you, json, reply_previews),
        Command::Inbox { command } => match command {
            InboxCommand::List { slug, lane, all_lanes, done, json } => {
                let project = Project::load(&ctx.root, &slug)?;
                inbox::print_list(&project, lane.as_deref(), all_lanes, done, json)
            }
            InboxCommand::Done { slug, ids, all, seen, lane, all_lanes, force } => {
                if !all && !seen && lane.is_some() {
                    bail!("--lane requires --all or --seen");
                }
                let project = Project::load(&ctx.root, &slug)?;
                let (moved, target_lane) = if seen {
                    let target_lane = resolve_inbox_done_lane(&ctx, &project, lane.as_deref(), false, false)?;
                    let caller_session = coordinator::current_session_id(&ctx, &project);
                    (inbox::done_seen_for_session(&project, target_lane.as_deref(), caller_session.as_deref())?, target_lane)
                } else {
                    let archive_all = all || all_lanes;
                    let target_lane = if archive_all {
                        resolve_inbox_done_lane(&ctx, &project, lane.as_deref(), all_lanes, force)?
                    } else {
                        None
                    };
                    (inbox::done_in(&project, &ids, archive_all, target_lane.as_deref())?, target_lane)
                };
                if all_lanes {
                    println!("{moved} item(s) moved to inbox/done (all lanes)");
                } else if let Some(lane) = &target_lane {
                    println!("{moved} item(s) moved to inbox/done (lane {lane}; --all-lanes archives every lane)");
                } else {
                    println!("{moved} item(s) moved to inbox/done");
                }
                Ok(())
            }
            InboxCommand::Show { slug, id, json } => {
                let project = Project::load(&ctx.root, &slug)?;
                let (item, status) = inbox::load_item(&project, &id)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&inbox::show_json(&item, status))?);
                } else {
                    print!("{}", inbox::show_text(&item, status));
                }
                Ok(())
            }
            InboxCommand::Reply { slug, id, text_file, text, open } => {
                let body = match (text_file.as_deref(), text) {
                    (Some(file), _) => read_text(file)?,
                    (None, Some(inline)) => inline,
                    (None, None) => bail!("pass --text-file <file> or --text <text>"),
                };
                let project = Project::load(&ctx.root, &slug)?;
                let (resolved_id, _) = inbox::resolve_id(&project, &id, true)?;
                let reply = coordinator::reply_handoff(&ctx, &slug, &resolved_id, &body)?;
                println!("replied with handoff {} in `{}` (archived {resolved_id})", reply.id, reply.target_slug);
                handle_handoff_target(&ctx, &reply.target_slug, &reply.lane, reply.is_default_lane, reply.target_status, open, &reply.id)?;
                Ok(())
            }
        },
        Command::Task { command } => match command {
            TaskCommand::Add { slug, list, title, owner, lane, notes } => {
                let project = Project::load(&ctx.root, &slug)?;
                if let Some(owner) = owner.as_deref() {
                    crate::assign::check_owner(&ctx, &project, owner)?;
                }
                let options = crate::tasks::AddOptions { owner: owner.as_deref(), lane: lane.as_deref(), notes: notes.as_deref() };
                println!("{}", crate::tasks::add(&project, &list, &title, &options)?);
                Ok(())
            }
            TaskCommand::Move { slug, title, list, lane } => {
                let project = Project::load(&ctx.root, &slug)?;
                let lane = resolve_task_lane(&ctx, &project, lane.as_deref())?;
                println!("{}", crate::tasks::move_task(&project, &title, &list, lane.as_deref())?);
                Ok(())
            }
            TaskCommand::Done { slug, title, lane } => {
                let project = Project::load(&ctx.root, &slug)?;
                let lane = resolve_task_lane(&ctx, &project, lane.as_deref())?;
                println!("{}", crate::tasks::done(&project, &title, lane.as_deref())?);
                Ok(())
            }
            TaskCommand::Delete { slug, title, lane } => {
                let project = Project::load(&ctx.root, &slug)?;
                let lane = resolve_task_lane(&ctx, &project, lane.as_deref())?;
                println!("{}", crate::tasks::delete(&project, &title, lane.as_deref())?);
                Ok(())
            }
            TaskCommand::Tidy { slug, dry_run, prune_empty } => {
                let project = Project::load(&ctx.root, &slug)?;
                println!("{}", crate::tasks::tidy(&project, dry_run, prune_empty)?);
                Ok(())
            }
            TaskCommand::Thread { slug, title, thread, clear, owner, lane } => {
                let project = Project::load(&ctx.root, &slug)?;
                if let Some(owner) = owner.as_deref() {
                    crate::assign::check_owner(&ctx, &project, owner)?;
                }
                let lane = resolve_task_lane(&ctx, &project, lane.as_deref())?;
                let options = crate::tasks::ThreadOptions { thread: thread.as_deref(), owner: owner.as_deref(), clear };
                println!("{}", crate::tasks::record_thread(&project, &title, &options, lane.as_deref())?);
                Ok(())
            }
            TaskCommand::Notes { slug, title, set, append, text_file, clear, lane } => {
                let project = Project::load(&ctx.root, &slug)?;
                let lane = resolve_task_lane(&ctx, &project, lane.as_deref())?;
                let file_text = text_file.as_deref().map(read_text).transpose()?;
                let change = if clear {
                    crate::tasks::NotesChange::Clear
                } else if let Some(text) = file_text.as_deref() {
                    crate::tasks::NotesChange::SetVerbatim(text)
                } else if let Some(text) = set.as_deref() {
                    crate::tasks::NotesChange::Set(text)
                } else if let Some(text) = append.as_deref() {
                    crate::tasks::NotesChange::Append(text)
                } else {
                    bail!("pass --set <text>, --append <text>, --text-file <file>, or --clear");
                };
                println!("{}", crate::tasks::notes(&project, &title, change, lane.as_deref())?);
                Ok(())
            }
        },
        Command::Lane { command } => match command {
            LaneCommand::List { slug, json } => lanes::lane_list(&ctx, &slug, json),
            LaneCommand::Adopt { lane, project } => lanes::lane_adopt(&ctx, project.as_deref(), &lane),
            LaneCommand::Assign { lane, pane, project } => {
                let project = lanes::project_for_command(&ctx, &lane, project.as_deref())?;
                lanes::lane_assign(&ctx, &project, &lane, &pane)
            }
            LaneCommand::Rename { lane, label, name, project } => {
                let project = lanes::project_for_command(&ctx, &lane, project.as_deref())?;
                lanes::lane_rename(&ctx, &project, &lane, &label, name.as_deref())
            }
            LaneCommand::Close { lane, project } => {
                let project = lanes::project_for_command(&ctx, &lane, project.as_deref())?;
                lanes::lane_close(&ctx, &project, &lane)
            }
            LaneCommand::Open { lane, project } => {
                let project = lanes::project_for_command(&ctx, &lane, project.as_deref())?;
                lanes::lane_open(&ctx, &project, &lane)
            }
            LaneCommand::Send { project, lane, subject, text_file, text, about_thread, open } => {
                let body = match (text_file.as_deref(), text) {
                    (Some(file), _) => read_text(file)?,
                    (None, Some(inline)) => inline,
                    (None, None) => bail!("pass --text-file <file> or --text <text>"),
                };
                let sent = coordinator::send_handoff(&ctx, &project, lane.as_deref(), &subject, &body, about_thread.as_deref())?;
                if sent.lane.is_empty() {
                    println!("queued handoff {} in `{project}` (default lane)", sent.id);
                } else {
                    println!("queued handoff {} in `{project}` (lane {})", sent.id, sent.lane);
                }
                handle_handoff_target(&ctx, &project, &sent.lane, sent.is_default_lane, sent.target_status, open, &sent.id)?;
                Ok(())
            }
        },
        Command::Thread { command } => match command {
            ThreadCommand::Start { slug, title, repo, mut profile, kind, base, task_file, from_task, after, memory, force } => {
                let mut task = read_text(&task_file)?;
                if let Some(from) = from_task {
                    // The task's owner picks the profile.
                    let project = Project::load(&ctx.root, &slug)?;
                    let tasks_md = crate::tasks::read(&project.dir());
                    let registry = lanes::Registry::load(&project);
                    let lane = task_caller_lane(&ctx, &project)?;
                    let found = crate::tasks::find_in(&tasks_md, &from, registry.as_ref(), lane.as_deref())?;
                    let config = crate::profiles::load(&ctx.config_dir)?;
                    if found.owner.is_person(|p| config.get(p).is_some()) {
                        bail!("\"{}\" belongs to {}, a person; people's tasks are never delegated. Change its owner in TASKS.md first if the user asks", found.title, found.owner);
                    }
                    profile = crate::tasks::launch_for(&found, profile)?;
                    task = if registry.is_some() {
                        crate::tasks::delegated_from(&found, &task)
                    } else {
                        // The pre-lane path, byte for byte: `find` is exactly
                        // what this command used before lanes existed.
                        crate::tasks::delegated(&tasks_md, &from, &task)?
                    };
                }
                let kind = kind.as_deref().map(crate::thread::Kind::parse).transpose()?;
                let thread = threads::start(&ctx, &slug, StartArgs { title, repo, profile, kind, base, task, after, memory, force })?;
                println!("{}", serde_json::json!({ "id": thread.id, "kind": thread.kind, "profile": thread.profile, "agent": thread.agent, "branch": thread.branch, "pane_id": thread.pane_id, "after": thread.after, "queued": thread.is_queued() }));
                Ok(())
            }
            ThreadCommand::Restart { slug, id, profile } => {
                let thread = threads::restart(&ctx, &slug, &id, profile.as_deref())?;
                println!("{} is back in pane {}; the ticker launches its {} agent", thread.id, thread.pane_id, if thread.profile.is_empty() { &thread.agent } else { &thread.profile });
                Ok(())
            }
            ThreadCommand::Unqueue { slug, id, cancel } => {
                let result = threads::unqueue(&ctx, &slug, &id, cancel)?;
                let thread = result.thread;
                if cancel {
                    println!("{} cancelled while queued", thread.id);
                } else if let Some(conflict_id) = result.conflict_id {
                    let title = result.conflict_title.as_deref().unwrap_or("");
                    if title.is_empty() {
                        println!(
                            "{} unqueued; waiting on checkout {conflict_id} (ticker will place it once {conflict_id} resolves)",
                            thread.id
                        );
                    } else {
                        println!(
                            "{} unqueued; waiting on checkout {conflict_id} (\"{title}\") (ticker will place it once {conflict_id} resolves)",
                            thread.id
                        );
                    }
                } else if thread.pane_id.is_empty() {
                    println!("{} unqueued; the ticker will place and launch it on the next tick", thread.id);
                } else {
                    println!("{} unqueued and placed in pane {}; the ticker will launch its agent", thread.id, thread.pane_id);
                }
                Ok(())
            }
            ThreadCommand::Next { slug, id, line, add } => threads::next(&ctx, &slug, &id, line, add.as_deref()),
            ThreadCommand::Stop { slug, id } => threads::stop(&ctx, &slug, &id),
            ThreadCommand::Brief { slug, id } => threads::brief(&ctx, &slug, &id),
            ThreadCommand::Read { slug, id, lines } => threads::read(&ctx, &slug, &id, lines),
            ThreadCommand::Keys { slug, id, keys, text } => threads::keys(&ctx, &slug, &id, &keys, text.as_deref()),
            ThreadCommand::Prompt { slug, id, text_file, verbatim } => {
                let text = read_text(&text_file)?;
                let recorded = if verbatim { crate::thread::Recorded::User } else { crate::thread::Recorded::Coordinator };
                let state = threads::prompt(&ctx, &slug, &id, &text, recorded)?;
                let mark = if verbatim { format!("; recorded as {}", crate::thread::VERBATIM_MARK) } else { String::new() };
                println!("sent to {id} (agent was {state}){mark}");
                Ok(())
            }
            ThreadCommand::Adopt { slug, pane, title, task_file } => {
                let task = task_file.map(|file| read_text(&file)).transpose()?;
                let thread = adopt::adopt(&ctx, &slug, &pane, &title, task)?;
                println!("{}", serde_json::json!({ "id": thread.id, "kind": thread.kind, "pane_id": thread.pane_id, "prompt_pending": thread.prompt_pending }));
                Ok(())
            }
            ThreadCommand::List { slug, json, lane, all_lanes, open, needs_you, group } => {
                let filter = if open {
                    threads::ListFilter::Open
                } else if needs_you {
                    threads::ListFilter::NeedsYou
                } else if let Some(token) = group.as_deref() {
                    threads::ListFilter::Group(threads::parse_group_token(token)?)
                } else {
                    threads::ListFilter::All
                };
                threads::print_list(&ctx, &slug, json, lane.as_deref(), all_lanes, filter)
            }
            ThreadCommand::Show { slug, id, json } => threads::print_show(&ctx, &slug, &id, json),
            ThreadCommand::Audit { slug, json } => crate::audit::run(&ctx, slug.as_deref(), json),
            ThreadCommand::Ack { slug, id } => threads::ack(&ctx, &slug, &id),
            ThreadCommand::Resolve { slug, id, reopen, keep_worktree, skip_copy, discard_uncopied, abandon, done } => {
                threads::resolve(&ctx, &slug, &id, &ResolveArgs { reopen, keep_worktree, skip_copy, discard_uncopied, abandon, done })
            }
        },
        Command::Sweep { slug, all, dry_run, yes } => {
            if all {
                crate::sweep::run_all(&ctx, dry_run, yes)
            } else {
                crate::sweep::run(&ctx, slug.as_deref().unwrap_or(""), dry_run, yes)
            }
        }
        Command::Set { slug, key, value } => crate::settings::set(&ctx, &slug, &key, &value),
        Command::Shell { command, slug, name, cwd, run, prefill, focus, json, session } => match command {
            Some(ShellCommand::Close { slug, name, all, json, session }) => crate::shell::close(
                &ctx,
                &slug,
                &crate::shell::ShellCloseOptions {
                    name,
                    all,
                    json,
                    session: session.into(),
                },
            ),
            None => crate::shell::run(
                &ctx,
                slug.as_deref().unwrap_or_default(),
                &crate::shell::ShellOptions {
                    name: name.unwrap_or_default(),
                    cwd,
                    run,
                    prefill,
                    focus,
                    json,
                    session: session.into(),
                },
            ),
        },
        Command::OpenFile { path } => crate::settings::open_file(&ctx, &path),
        Command::OpenUrl { url } => {
            if !url.starts_with("https://") {
                bail!("only https URLs are opened");
            }
            crate::settings::system_open(&ctx, &url)
        }
        Command::Routine { command } => match command {
            RoutineCommand::Toggle { slug, name, on, off } => crate::settings::routine_toggle(&ctx, &slug, &name, if on { Some(true) } else if off { Some(false) } else { None }),
            RoutineCommand::List { slug } => {
                let project = Project::load(&ctx.root, &slug)?;
                routine::print_list(&project);
                Ok(())
            }
        },
        Command::Delete { slug, force } => lifecycle::delete(&ctx, &slug, force),
        Command::Rename { slug, new_slug, name, dry_run, session } => {
            crate::rename::cli(&ctx, &crate::rename::Args { from: &slug, to: &new_slug, name: name.as_deref(), dry_run, by_ticker: false }, &session.into())
        }
        Command::Session { command } => match command {
            SessionCommand::Reload(options) => crate::session_reload::run(&ctx, options),
            SessionCommand::ReloadSelf(options) => crate::session_reload::run_self(&ctx, options),
        },
        Command::Profile { command } => {
            if let ProfileCommand::Switch(options) = command {
                return crate::profile_switch::run(&ctx, options);
            }
            if let ProfileCommand::Resolve { name } = &command {
                println!("{}", crate::profiles::resolve_json(&ctx, name.as_deref())?);
                return Ok(());
            }
            if let ProfileCommand::List { project, names } = command {
                if names {
                    let config = crate::profiles::load(&ctx.config_dir)?;
                    for name in config.configured_names() {
                        println!("{name}");
                    }
                    return Ok(());
                }
                let project = project.map(|slug| Project::load(&ctx.root, &slug)).transpose()?;
                print!("{}", crate::profiles::list_text(&ctx, project.as_ref())?);
                return Ok(());
            }
            let change = profile_change(&ctx, command)?;
            if !matches!(
                change,
                crate::profiles::Change::Add { .. }
                    | crate::profiles::Change::Edit { .. }
                    | crate::profiles::Change::Remove { .. }
                    | crate::profiles::Change::Default { .. }
            ) {
                crate::profiles::require_person()?;
            }
            println!("{}", crate::profiles::apply(&ctx.config_dir, &change)?);
            Ok(())
        }
        Command::Safety { command } => match command {
            SafetyCommand::Show { target } => {
                print!("{}", crate::safety::show_text(&ctx, &crate::safety::Target::parse(&ctx, &target)?)?);
                Ok(())
            }
            SafetyCommand::Yolo { target, state } => crate::safety::set_cli(&ctx, &target, "yolo", &[state]),
            SafetyCommand::Set { target, key, value } => crate::safety::set_cli(&ctx, &target, &key, &value),
        },
        Command::Skill { check } => {
            if check {
                return crate::skill::run_check();
            }
            // The version is the first line so a coordinator that read this text
            // in an earlier turn can tell it holds an old copy: `context` prints
            // the same string on its `Skill:` line every turn.
            println!("Skill version {}", crate::VERSION);
            print!("{}", crate::skill::COORDINATOR_SKILL);
            // Every harness learns to report from this text; nothing is installed.
            let pane = crate::progress::current(ctx.env, ctx.runner).map(|p| p.pane_id);
            println!("\n## Progress\n\n{}", crate::progress::guidance(&crate::coordinator::current_prefix(&ctx.root)?, pane.as_deref()));
            Ok(())
        }
        Command::Doctor { fix, session } => {
            if !doctor::run(&ctx, &session.into(), fix)? {
                bail!("some checks failed");
            }
            Ok(())
        }
        Command::Report { done, activity } => crate::progress::report(&ctx, done, &activity),
        Command::Progress { pane } => crate::progress::print(&ctx, pane.as_deref()),
        Command::Update { check } => crate::update::run(check),
        Command::Ticker { command } => match command {
            TickerCommand::Start => ticker::start(&ctx),
            TickerCommand::Run => ticker::run(&ctx),
            TickerCommand::Stop => ticker::stop(&ctx),
            TickerCommand::Status => ticker::status(&ctx),
        },
    }
}

fn handle_handoff_target(
    ctx: &Ctx,
    target_slug: &str,
    target_lane: &str,
    is_default_lane: bool,
    status: coordinator::TargetCoordinatorStatus,
    open_target: bool,
    handoff_id: &str,
) -> Result<()> {
    let lane_display = if target_lane.is_empty() { lanes::FALLBACK_ID } else { target_lane };
    if open_target {
        match coordinator::open_offline_target(ctx, target_slug, target_lane, is_default_lane, status) {
            Ok(true) => println!("opened coordinator for {target_slug} (lane {lane_display})"),
            Ok(false) => {}
            Err(err) => {
                bail!("handoff {handoff_id} was queued in `{target_slug}` (lane {lane_display}), but opening its coordinator failed: {err:#}");
            }
        }
    } else if status == coordinator::TargetCoordinatorStatus::Offline {
        println!("{}", coordinator::offline_coordinator_note(target_slug, target_lane, is_default_lane));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_takes_no_goal_option() {
        let Err(err) = Cli::try_parse_from(["hp", "new", "Demo", "--goal", "x"]) else {
            panic!("`new --goal` must be refused");
        };
        assert!(err.to_string().contains("--goal"), "{err}");
    }

    #[test]
    fn should_sync_agy_session_skips_non_coordinator_commands() {
        for skipped in [
            vec!["hp", "report", "--activity", "Reading code"],
            vec!["hp", "progress"],
            vec!["hp", "ticker", "status"],
            vec!["hp", "update", "--check"],
            vec!["hp", "open-file", "/tmp/a.txt"],
            vec!["hp", "open-url", "https://example.com"],
        ] {
            let cli = Cli::try_parse_from(skipped.clone()).unwrap();
            assert!(!should_sync_agy_session(&cli.command), "must skip {skipped:?}");
        }
        for synced in [
            vec!["hp", "context", "demo"],
            vec!["hp", "thread", "list", "demo"],
            vec!["hp", "inbox", "done", "demo", "--all"],
            vec!["hp", "skill"],
        ] {
            let cli = Cli::try_parse_from(synced.clone()).unwrap();
            assert!(should_sync_agy_session(&cli.command), "must allow {synced:?}");
        }
    }

    #[test]
    fn context_cli_parses_full_and_section_flags() {
        let cli = Cli::try_parse_from(["hp", "context", "demo", "--peek", "--full", "--section", "inbox,tasks"]).unwrap();
        match cli.command {
            Command::Context { slug, peek, full, section } => {
                assert_eq!(slug, "demo");
                assert!(peek);
                assert!(full);
                let parsed = coordinator::ContextSection::parse_list(&section).unwrap();
                assert_eq!(parsed, vec![coordinator::ContextSection::Inbox, coordinator::ContextSection::Tasks]);
            }
            _ => panic!("expected Context"),
        }
        assert!(coordinator::ContextSection::parse_list(&["bogus".to_string()]).is_err());
    }

    #[test]
    fn inbox_done_cli_flags_and_lane_resolution() {
        // Supported combinations parse cleanly.
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--all", "--lane", "c-2"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--all", "--all-lanes"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--all-lanes"]).is_ok());

        // Invalid combinations are refused.
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--lane", "c-2"]).is_err());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--all", "--lane", "c-2", "--all-lanes"]).is_err());

        // Lane resolution against a two-lane project.
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let project = project::create(&root, "demo", vec![]).unwrap();
        lanes::Registry::ensure_written(&project).unwrap();
        let mut reg = lanes::Registry::load(&project).unwrap();
        reg.create("books", "收藏");
        reg.save(&project).unwrap();

        let env = Env::for_test(home.path(), &[]);
        let runner = crate::runner::fake::FakeRunner::new();
        let ctx = Ctx {
            env: &env,
            root,
            config_dir: home.path().join("cfg"),
            runner: &runner,
            detached_ticker: false,
        };
        assert_eq!(resolve_inbox_done_lane(&ctx, &project, None, true, false).unwrap(), None);
        assert_eq!(resolve_inbox_done_lane(&ctx, &project, Some("books"), false, false).unwrap().as_deref(), Some("c-2"));
        assert_eq!(resolve_inbox_done_lane(&ctx, &project, None, false, false).unwrap().as_deref(), Some("c-1"));
        assert!(resolve_inbox_done_lane(&ctx, &project, Some("no-such-lane"), false, false).is_err());
    }

    #[test]
    fn task_lane_send_and_thread_after_force_cli_flags_parse() {
        // `hp task move/done/delete/thread --lane`
        assert!(Cli::try_parse_from(["hp", "task", "move", "demo", "T", "Doing", "--lane", "books"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "task", "done", "demo", "T", "--lane", "c-2"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "task", "delete", "demo", "T", "--lane", "收藏"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "task", "thread", "demo", "T", "t-0001", "--lane", "books"]).is_ok());

        // `hp lane send`
        let send = Cli::try_parse_from([
            "hp", "lane", "send", "demo", "--lane", "books", "--subject", "api", "--text-file", "-",
        ])
        .unwrap();
        assert!(matches!(
            send.command,
            Command::Lane {
                command: LaneCommand::Send { ref project, ref lane, ref subject, ref text_file, ref text, ref about_thread, open }
            } if project == "demo" && lane.as_deref() == Some("books") && subject == "api" && text_file.as_deref() == Some("-") && text.is_none() && about_thread.is_none() && !open
        ));
        assert!(Cli::try_parse_from([
            "hp", "lane", "send", "demo", "--subject", "api", "--text", "hello", "--about-thread", "t-0012", "--open",
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "list", "demo", "--lane", "c-2"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "list", "demo", "--all-lanes"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "list", "demo", "--lane", "c-2", "--all-lanes"]).is_err());
        assert!(Cli::try_parse_from(["hp", "sweep", "--all", "--dry-run"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "sweep", "demo", "--all"]).is_err());
        assert!(Cli::try_parse_from(["hp", "sweep"]).is_err());
        assert!(Cli::try_parse_from([
            "hp", "lane", "send", "demo", "--subject", "api", "--text", "hello", "--text-file", "-",
        ])
        .is_err());

        // `hp skill --check`, `hp overview --json`, `hp inbox show/reply/done --seen`, `hp task notes`
        assert!(Cli::try_parse_from(["hp", "skill", "--check"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "overview", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "overview", "demo", "--json", "--needs-you"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "show", "demo", "20261203T000000Z-handoff-x-1", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "reply", "demo", "20261203T000000Z-handoff-x-1", "--text-file", "-"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "reply", "demo", "20261203T000000Z-handoff-x-1", "--text", "ack"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "reply", "demo", "20261203T000000Z-handoff-x-1", "--text", "ack", "--open"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--seen"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--seen", "--lane", "c-2"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--seen", "--all"]).is_err());
        assert!(Cli::try_parse_from(["hp", "task", "notes", "demo", "T", "--set", "line1"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "task", "notes", "demo", "T", "--append", "line2", "--lane", "c-2"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "task", "notes", "demo", "T", "--clear"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "task", "notes", "demo", "T"]).is_err());
        assert!(Cli::try_parse_from(["hp", "task", "notes", "demo", "T", "--set", "a", "--clear"]).is_err());

        // `hp thread start --after ... --memory ... --force`
        let start = Cli::try_parse_from([
            "hp", "thread", "start", "demo", "--title", "Step 2", "--task-file", "-",
            "--after", "t-0001", "--after", "t-0002",
            "--memory", "decisions.md", "--memory", "memory/fact.md", "--force",
        ])
        .unwrap();
        assert!(matches!(
            start.command,
            Command::Thread {
                command: ThreadCommand::Start { ref after, ref memory, force: true, .. }
            } if after == &vec!["t-0001".to_string(), "t-0002".to_string()]
                && memory == &vec!["decisions.md".to_string(), "memory/fact.md".to_string()]
        ));

        // `resolve_task_lane` resolves by id, name, and label.
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let project = project::create(&root, "demo", vec![]).unwrap();
        lanes::Registry::ensure_written(&project).unwrap();
        let mut reg = lanes::Registry::load(&project).unwrap();
        reg.create("books", "收藏");
        reg.save(&project).unwrap();
        let env = Env::for_test(home.path(), &[]);
        let runner = crate::runner::fake::FakeRunner::new();
        let ctx = Ctx { env: &env, root, config_dir: home.path().join("cfg"), runner: &runner, detached_ticker: false };
        assert_eq!(resolve_task_lane(&ctx, &project, Some("c-2")).unwrap().as_deref(), Some("c-2"));
        assert_eq!(resolve_task_lane(&ctx, &project, Some("books")).unwrap().as_deref(), Some("c-2"));
        assert_eq!(resolve_task_lane(&ctx, &project, Some("收藏")).unwrap().as_deref(), Some("c-2"));
        assert!(resolve_task_lane(&ctx, &project, Some("missing")).is_err());
    }

    #[test]
    fn caller_lane_default_session_and_inbox_done_all_lanes_guard() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let project = project::create(&root, "demo", vec![]).unwrap();
        let dir = project.canonical_dir().to_string_lossy().into_owned();
        lanes::Registry::ensure_written(&project).unwrap();
        let mut reg = lanes::Registry::load(&project).unwrap();
        let c2 = reg.create("books", "收藏").id.clone();
        reg.save(&project).unwrap();

        // Default herdr-core session: HC_TERMINAL_ID is set, HC_SESSION is empty.
        let core = crate::fake_hc::FakeCore::new();
        let term = core.terminal("coord-c2", &dir, &[("hp_agent", "hpc-demo-2"), ("hp_kind", "pi"), ("hp_project", "demo"), ("hp_lane", &c2)]);
        let env = Env::for_test(home.path(), &[("HC_TERMINAL_ID", term.address.as_str())]);
        let ctx = Ctx { env: &env, root: root.clone(), config_dir: home.path().join("cfg"), runner: &core, detached_ticker: false };

        // Unified caller_lane resolves c-2 in default session for task_caller_lane and inbox done.
        assert_eq!(lanes::caller_lane(&ctx, &project), "c-2");
        assert_eq!(task_caller_lane(&ctx, &project).unwrap().as_deref(), Some("c-2"));
        assert_eq!(resolve_inbox_done_lane(&ctx, &project, None, false, false).unwrap().as_deref(), Some("c-2"));

        // `--all-lanes` inside a lane coordinator pane is refused without `--force`, allowed with `--force`.
        let err = resolve_inbox_done_lane(&ctx, &project, None, true, false).unwrap_err();
        assert!(err.to_string().contains("--all-lanes"), "{err}");
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(resolve_inbox_done_lane(&ctx, &project, None, true, true).unwrap(), None);

        // CLI parses `thread unqueue`, `thread resolve --abandon/--done`, and `inbox done --all-lanes --force`.
        assert!(Cli::try_parse_from(["hp", "thread", "unqueue", "demo", "t-0001"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "unqueue", "demo", "t-0001", "--cancel"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "resolve", "demo", "t-0001", "--abandon"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "resolve", "demo", "t-0001", "--done"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "resolve", "demo", "t-0001", "--abandon", "--done"]).is_err());
        assert!(Cli::try_parse_from(["hp", "inbox", "done", "demo", "--all-lanes", "--force"]).is_ok());

        // Single `hc get` check: caller_lane_resolution never calls `hc ls`.
        core.calls.borrow_mut().clear();
        assert_eq!(lanes::caller_lane(&ctx, &project), "c-2");
        let calls = core.calls.borrow();
        assert!(!calls.iter().any(|c| c.contains(" ls")), "caller_lane must not call hc ls: {calls:?}");
        assert_eq!(calls.iter().filter(|c| c.contains(" get ")).count(), 1, "caller_lane must use a single hc get: {calls:?}");
        drop(calls);

        // Ambiguous coordinator pane (in project home with 2 open lanes and no hp_lane token)
        // must NOT bypass `--all-lanes` or silently fall back to `c-1`.
        let ambig = core.terminal("coord-ambig", &dir, &[("hp_agent", "hpc-demo-ambig"), ("hp_kind", "pi"), ("hp_project", "demo")]);
        let ambig_env = Env::for_test(home.path(), &[("HC_TERMINAL_ID", ambig.address.as_str())]);
        let ambig_ctx = Ctx { env: &ambig_env, root, config_dir: home.path().join("cfg"), runner: &core, detached_ticker: false };
        assert!(matches!(lanes::caller_lane_resolution(&ambig_ctx, &project), lanes::LaneResolution::Ambiguous { .. }));
        assert!(resolve_inbox_done_lane(&ambig_ctx, &project, None, true, false).is_err());
        assert!(resolve_inbox_done_lane(&ambig_ctx, &project, None, false, false).is_err());
        assert!(task_caller_lane(&ambig_ctx, &project).is_err());
    }

    #[test]
    fn wave4_cli_flags_parse_and_validate_conflicts() {
        assert!(Cli::try_parse_from(["hp", "thread", "list", "demo", "--open"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "list", "demo", "--needs-you", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "list", "demo", "--group", "ready-for-review"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "thread", "list", "demo", "--open", "--needs-you"]).is_err());

        assert!(Cli::try_parse_from(["hp", "inbox", "list", "demo"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "list", "demo", "--lane", "books", "--done", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "inbox", "list", "demo", "--lane", "books", "--all-lanes"]).is_err());

        assert!(Cli::try_parse_from(["hp", "overview", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "overview", "--json", "--wait"]).is_err());

        assert!(Cli::try_parse_from(["hp", "task", "notes", "demo", "Title", "--text-file", "-"]).is_ok());
        assert!(Cli::try_parse_from(["hp", "task", "notes", "demo", "Title", "--text-file", "-", "--set", "x"]).is_err());
    }
}
