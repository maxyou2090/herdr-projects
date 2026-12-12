# Operations and development

How hp works, what it writes where, and what its safety settings do and don't stop.

Read [`herdr-core-port.md`](herdr-core-port.md) for why the binary is shaped this way
and what is still open.

## How it works

- **It relies on herdr-core (`hc`) and nothing else.** No plugin is needed or called. Pull requests open in your browser, text files open in this terminal's `$EDITOR`.
- **A project is a folder.** `~/.herdr-projects/<slug>/` holds `AGENTS.md`, which tells any agent started in that folder that it is a coordinator and which commands to run. `CLAUDE.md` is a link to it. One project can run several independent lines of work — **lanes** — each with its own coordinator instance, its own `TASKS.md` sections (`## <lane>/<list>`) and its own inbox; the project's repositories, worktrees, branches, pull-request flow, safety settings, memory and instructions stay shared. A project with no `lanes.json` keeps the old single-coordinator behaviour. [`lanes.md`](lanes.md) describes the model; `open --lane` starts a lane.
- **The coordinator is an ordinary agent** following a skill (`hp skill` prints it). The binary does not route messages, plan work or decide anything.
- **The binary does mechanics.** Starting a thread, copying reports, cleaning up after a resolve: each is one deterministic subcommand. It talks to core through `hc`, and everything core does not have — a Space, a tab, an agent — it builds out of core terminals and labels (`hp_ws`, `hp_tab`, `hp_agent`).
- **Agents report their own progress.** `hp report --activity "..." [--done]`, run by the agent in its own terminal, writes one small JSON file per pane under `<root>/.progress/`; the ticker uses it for a thread's group and five minutes of activity. There is no percentage. Thread briefs and the coordinator skill carry the instructions, so any agent can report, and nothing has to be installed for it. herdr-core reads a program's own status from OSC 7501 as well: pi prints it itself, and for the harnesses that print none `hp-agent` reads the pane's screen every two seconds and reports `working`, `blocked` and back to `idle` from what it can prove (never guessing: an unreadable screen says nothing).
- **Files are the record, prompts are nudges.** Threads write a report file, the ticker writes events to an inbox folder, and the coordinator reads state with `context` at the start of every turn. A missed prompt loses nothing.
- **One ticker per projects root** checks every 5 seconds: coordinators (any agent in a project folder, also one started by hand in a project never opened), thread state and groups, the labels a pane carries, pending prompts, changed reports, pull requests (every five minutes), the registry audit (every 30 minutes), routines, auto-resolve (`auto_resolve_days`, and `auto_resolve_nopr` for a thread that produced nothing).
- **Tools are found even under a bare `PATH`.** The binary appends `/opt/homebrew/bin`, `/usr/local/bin`, `~/.local/bin` and `~/.cargo/bin` to its own `PATH`, so a ticker started by launchd finds `gh` and `rsync`.
- **Output that a pipe cuts short is quiet, not a panic.** `SIGPIPE` keeps its default disposition in both binaries, so `hp skill | head -1` and `hp context <project> | grep -m1` stop writing and leave quietly instead of failing to print.
- **Cleanup is part of the flow, never forced.** Resolving a thread removes its worktree (Herdr and git refuse a dirty one, and the plugin never forces) and, once its pull request is merged, its local branch. Reports and library files always stay. Text from reports, pull requests and command output is never placed in a prompt.

## How fast a tick is

A round over ten projects with a few thousand thread records takes about a
second. It used to take twenty-five, and up to a hundred (the 15-second `TICK`
could not keep up, so `thread start`, briefs and nudges all waited for the next
round instead of the next tick). Three things made the difference, and they are
worth knowing when touching the tick path:

- **The session view is held for one pass.** `hc ls` plus one `hc get` per
  terminal is how every listing is built, and a tick asked for the same listing
  again and again — twice per coordinator for the names, three times for the
  empty-Space sweep. `core::view::begin()`/`end()` around a pass makes one
  listing serve every reader in it. Writes patch or drop it: a `hc label` patches
  the pane's labels, anything that starts, ends or re-states a terminal drops the
  whole view, and the empty-Space sweep gets a listing no older than three
  seconds before it judges. It is off everywhere else — a one-shot command reads
  the session as it is.
- **The window is asked once per pass too** (`app::begin()`/`end()`):
  `herdr-app status` and `herdr-app ls`, not once or twice per coordinator. A
  rename or a close drops it, so the confirming read after a rename still goes to
  the window. A name that is already right therefore costs no app call at all
  beyond that one read.
- **Nothing writes what is already true.** A pane's `hp_project`/`hp_display`/
  `hp_lane` labels are written only when they differ from what the pane says, and
  a note that would repeat every tick ("the app does not show `sp…` yet") is
  printed once per change, while the retry behind it keeps running.
- **One `gh` call per project, not per thread.** The pull-request check (every
  five minutes) lists the repository's pull requests once and answers for every
  branch of the project's open threads; a `gh` call is a few seconds of network,
  and several of them in one round was the last thing that could still make one
  long.

`HP_TICK_TIMINGS=1` in the ticker's environment writes one line per project per
tick with the milliseconds of each stage, and one line for the round:

```
timings rexa: 206ms (load 0, state 0, lists 0, repair 0, discover 5, coordinator_pane 0,
  keep_names 0, turns 0, thread_list 20, threads 0, nudge 0, save_state 4, slow 0,
  slow_load 0, slow_thread_list 13, copy 0, launch 0, slow_state 0, items 25, audit 12,
  pr 0, resolve 14, routines 13, housekeeping 94)
timings round: 872ms
```

Unset — or `0`, `false`, `off`, empty — is the ticker exactly as it was: no line,
no extra call. To measure the real root without disturbing it, stop its ticker,
run `HP_TICK_TIMINGS=1 hp --root ~/.herdr-projects ticker run` in the foreground
for a few rounds, then `hp ticker start`.

The per-stage breakdown is the *second* question. The first — how long is a round
at all — is always recorded, with no environment variable: every round writes its
milliseconds to `<root>/.state/ticker.json` (`round_ms` and `round_ms_recent`, the
last ten, oldest dropped), and `hp doctor` and `hp ticker status` print the same
line from that file:

```
[ok  ] ticker round: last 93ms, median of 10 110ms (TICK 5000ms)
[warn] ticker round: last 21840ms, median of 10 19300ms (TICK 5000ms) — over the
       5000ms TICK; set HP_TICK_TIMINGS=1 for the per-stage breakdown
[ok  ] ticker round: no round recorded yet
```

A last round over `TICK`, or a median over it, is a `[warn]`: news about a loop
that cannot keep up (every start, brief and nudge then waits for the next round),
never a `FAIL`, and never a reason for `doctor` to exit unhealthy. With no file —
a fresh root, or a ticker that has not finished a round — the line says so rather
than print a zero. The file is per root, not per project, because a round is one
pass over every project under the root; each project's own `.state/ticker.json`
stays what it was.

## Where things live

```
~/.herdr-projects/<project>/
  PROJECT.md              settings (TOML between +++ lines) and your standing instructions
  AGENTS.md, CLAUDE.md    who is the coordinator, by working directory; written by the binary
  MEMORY.md, memory/      project memory; the coordinator's
  memory/decisions.md     why work was not started, or was handed to another lane;
                          append-only and shared by every lane's coordinator, and
                          never inlined into a brief (only MEMORY.md is)
  TASKS.md                the task list; shared `## <list>` and per-lane `## <lane>/<list>` sections, with optional indented notes
  routines/<name>.md      routines, including pr-followup.md and coordinator-sweep.md; the coordinator's
                          a scheduled prompt fires only while something needs a
                          person: a thread waiting on you or ready for review, or
                          an unhandled inbox item; `routine list` counts quiet
                          runs, and editing the prompt re-arms it
  uploads/                files you give the threads
  scratch/                the coordinator's temporary files
  threads/<id>.toml       thread record          threads/<id>.md       home copy of its report
  threads/<id>.task.md    the task and every forwarded prompt (## Follow-ups): an entry
                          marked `(the user's own words, forwarded unchanged)` is the
                          user's message as they wrote it, one without the mark is the
                          coordinator's own words
  threads/<id>.next.md    Next lines the coordinator added    threads/<id>/  a no-repo thread's folder
  inbox/, inbox/done/     events for the coordinator
  library/<id>/           home copy of files a thread produced
  .state/                 coordinator record, live coordinators, ticker state, lock
  .state/lanes.json       the lane registry (exists only once a project has lanes)
  .state/inbox-seen/<lane>.json  each lane's read state; a project without lanes keeps inbox-seen.json
  .state/ticker.json      ticker state; with lanes, `nudged`, `renudged_at`, `box_pane` and
                          `box_empty_since` are maps keyed by lane id instead of one value
~/.herdr-projects/.ticker.lock  .ticker.log  .progress/  .trash/
~/.herdr-projects/.state/ticker.json            how long the last rounds took (read by doctor and ticker status)

herdr:  <display name>            the project's own Space, with the `coordinator` tab
        <display name> Threads    one Space for every thread, a `t-00xx` tab each
~/.config/herdr-projects/config.toml             yours: root, profiles, safety tables
```

Every thread works from `<its working directory>/.herdr-project/<project>-<id>/`: `brief.md` (written by the binary), `report.md` and `library/` (written by the agent). In a git repository that folder is in `info/exclude`, so nothing in it is committed. Git therefore treats it as clean and removing a worktree deletes it, which is why a resolve keeps the worktree when the final copy home was partial.

A brief carries, in this order: the project header, the task, the thread skill, the project instructions, project memory, the progress note, the pull-request base and the paths. The task comes before memory on purpose — memory grows without bound, and a reader that stops at its limit (`read`: 51200 bytes or 2000 lines) must still have the job. Memory is inlined up to 30000 **bytes** of `MEMORY.md` plus `memory/*.md`; whatever does not fit is listed by name, and the append-only files (`memory/decisions.md`) are only ever listed. A worktree thread (one with a repository) gets a `# Pull request` section just before the paths: the base its pull request opens against, spelled out as `gh pr create --base <base> --head <branch>`, because without `--base` `gh pr create` lands on the repository's default branch, which is not where a thread cut from another ref belongs. A record with no base gets the plain warning instead, and a thread with no repository gets no section at all. The header's `> 本文件 N 字节` line states the brief's own size, so a short read is visible as such. The cap is on the `memory/*.md` files plus the index; `MEMORY.md` itself is inlined whole (it is the list), so an index alone past roughly 45 KB would still overflow one read — that is a memory to trim, not a brief to shrink.

**The task's steps belong to whoever it names.** A thread opens the pull request and writes it into its report; merging, deploying, rebuilding, restarting and pushing to the baseline branch stay with the coordinator and the user, after review. A task's acceptance or next-steps list that names one of those steps is therefore addressed to the coordinator: the thread skill (`THREAD.md`, in every brief) says so and tells the thread to write such a step into its report instead of running it, and the coordinator skill (`COORDINATOR.md`) makes the coordinator say which side owns each one when it writes the task. Left unsaid, a thread reads the step as its own authorization — t-0115 merged its own pull request #86 fourteen seconds after opening it, before review.

`PROJECT.md` settings, all changeable from chat or with `hp set <project> <key> <value>`: `name` (the workspace label), `repos` (`repos.add PATH`, `repos.remove PATH`), `coordinator_profile` and `thread_profile` (the default [profiles](#agent-profiles); the old names `coordinator_agent` and `thread_agent` still read), `auto_resolve_days` (7), `auto_resolve_nopr` (`off`: how long a thread that produced nothing must stand still before the ticker resolves it — `15m`, `30m`, or `off`; see [Cleanup](#cleanup)), `nudge` (`true`), `auto_resume_network` (`true`: automatically resume open threads and mid-turn coordinators interrupted by transient network errors once connectivity returns, using a cached per-tick TCP probe and `15s`/`60s`/`180s` backoff capped at 3 retries per turn; never triggers on quota/429/auth/billing errors or non-empty prompt boxes, and auto-dismisses `agy`'s CLI feedback survey banner with `"0"`), `coordinator_turn_limit` (`10m`: how far into one turn of the project's own coordinator the ticker starts judging it — a turn is stopped when it has stopped moving, never for its length; `5m` for any number of minutes, `off` to never stop anything), `base` (the ref a new thread's worktree starts from; unset means the remote's default branch — `origin/main` in most repositories — and `hp new` never writes it). Nothing here caps how many threads may be open at once; a `max_parallel_threads` line left by an older `hp` is ignored.

**A project names its baseline.** A thread's worktree starts from a ref of the repository: `--base` when it is given, else the repository's own `base` in its `[[repos]]` entry, else the project's `base`, else nothing named, and then git's own choice of the remote's default branch (`origin/HEAD`; `origin/main` in most repositories). A project whose live line is not that — `port/herdr-core` in this repository, while `origin/main` is the old Herdr 1 baseline — sets it once with `hp set <project> base port/herdr-core`, and every thread started without `--base` then begins on the right tree; a coordinator no longer has to remember the flag. It is one line per project, and removing it by hand means "the remote's default" again. A `[[repos]]` entry may carry its own `base = "…"` for the one repository that differs (`hp set` writes only the project's, so that field is a hand edit), and `--base` on `thread start` wins over both. A ref the repository does not have is refused before a worktree or a thread record is made — `` `port/herdr-core` is not a ref in /path/to/repo `` — rather than quietly falling back to another tree.

**A project shows two names.** The slug is its folder, its CLI argument and its `hp/<slug>/` branches; the name a person reads is `name` in `PROJECT.md`, else the slug humanized (`herdr-projects` reads `Herdr Projects`, `rexa` reads `Rexa`). The home Space label, the coordinator's row (`hp_display`), a lane's default label and each thread brief's `- Project:` line carry that name, and `hp context` repeats it on its `Name:` line. `hp set <project> name <name>` changes it; `rename <project> <new-slug> [--name NAME]` changes both. A Space or tab the Herdr app draws is renamed through `herdr-app` (`space.rename`/`tab.rename`) and any other through hp's `hp_ws_label`/`hp_tab_label`; `open` and the ticker run that naming, so a rename that failed repairs itself on the next tick.

**A project has two Spaces, and a thread's tab is its id.** The project's own Space (`<display name>`) holds the `coordinator` tab; one `<display name> Threads` Space holds a `t-00xx` tab per thread, whatever the thread works on. A thread's title lives in its record and in `hp_display` (`t-00xx <title>`), not in a Space name. [`thread-space.md`](thread-space.md) has the placement rules, the names, how the Space is found again, when it is closed, and the traps that make it wrong.

**Thread titles tighten Chinese.** A space that touches a Chinese character is dropped in `hp_display`, and in the record's display, so `今天 1 月 abc 课程` reads `今天1月abc课程` and `tab 用 id` reads `tab用id`. A space between two Latin words stays and Chinese punctuation is left as it is. The thread's tab is `t-00xx`, its Space is the project's (`<display name> Threads`, never the title), and a work tree or branch name keeps the title as written.

## Commands

| Command | What it does |
| --- | --- |
| `new <name> [--repo PATH]... [--thread-profile P] [--coordinator-profile P]` | Create a project folder. The profiles default to `[defaults]` in config.toml, else `claude`. |
| `list [--json]` | One line per project: its slug, then what its threads need (`Working: 2, Resolved: 359`). `--json` answers the same numbers as one object per project — `slug`, `name`, `folder`, `threads` and `groups` (`token`, `label`, `count`) — so a script keys on the stable `token` and never on the prose label. Read only: unlike `context` it marks nothing seen and writes no state. |
| `open <project> [--profile P] [--new] [--lane NAME] [--lane-name LABEL] [--session N] [--tab] [--rebind]` | A coordinator agent in a terminal of the project's own Space. A project belongs to the session it was opened in: a recorded socket that names another live session refuses, one whose session is gone needs `--rebind`, and an **empty** record (`lanes.json` written by `new`, no `open` yet) is not "the default session" but no record at all — the `open` that finds it binds the project to its own session. Run it from a shell in one of the session's core terminals and no agent occupies that terminal, the coordinator starts **in that terminal**; `--tab` forces a new tab instead. A running coordinator is focused instead, and that focus prints one line with the two ways to get another (`--lane <name>`, or `--new` on this line, plus `lane open <id>` for a closed line). `--lane <name>` opens or focuses that lane's coordinator and creates the lane when it does not exist; a closed lane is refused (`lane open` reopens it); `--lane-name` sets a new lane's label. `--lane` with no name scans existing lanes in strict numeric order (`c-1` -> `c-2` -> `c-3` -> ...) and picks the first slot with no live coordinator: an open slot resumes its saved session, a closed slot is automatically reopened with its old session/pane cleared for a fresh conversation, and a new sequential lane is created only when every existing slot is live. A coordinator that starts with no session to resume gets one `hp` names itself (`hp-<12 hex>`), written into the record before the agent starts, so closing the Space and running `open` again reopens that same conversation; a harness whose CLI has no flag for a session id its caller chooses (`codex`, `agy`, most kinds) records none and starts anew, as before. It makes the Space and its coordinator tab, names them, writes the record and the lane instance under the project lock, so the ticker cannot judge that Space empty in between; the pane's own `hp_role = coordinator` protects it if `open` dies before the record ([`thread-space.md`](thread-space.md) §5). The tab is titled with the lane handle alone — the default line's id `c-1`, a person-named lane's word, an automatic lane's `coordinator<N>` handle, never the project's display name (t-0235) — and the ticker renames older display-name tabs on its next tick. When a resume fails and a fresh session is tried, its id is written only after that start has come up: a launch that fails says nothing about the recorded conversation, and rewriting it lost one on 2026-11-21. An id `hp` named is reopened with `--session-id` (it opens that session or creates it, so the first launch and every later one use the same flag); a session path from before the port keeps `--session`. |
| `context <project> [--peek] [--full] [--section SECTIONS]` | The digest the coordinator reads every turn; with lanes, the shared part plus the reader's own lane. `--section` prints only the named comma-separated sections (`inbox,threads,tasks,memory,routines`). `--full` unfolds completed tasks, prints full handoff bodies and full `MEMORY.md` (without `--full`, `MEMORY.md` is trimmed to 8 KB / 200 B per line and collapses to `unchanged` on repeat turns when its SHA-256 hash matches, and long handoff bodies are capped with a pointer to `hp inbox show`). Its `Skill:` line carries the binary's version (`hp --version`) in a fixed place every turn, `--peek` included: a coordinator whose skill text starts with a different version line is reading an old copy and re-reads `hp skill`. |
| `inbox list <project> [--lane L \| --all-lanes] [--done] [--json]`, `inbox done <project> <id>... \| --seen [--lane L] \| --all [--lane L] \| --all-lanes [--force]`, `inbox show <project> <id> [--json]`, `inbox reply <project> <id> (--text-file F \| --text T) [--open]` | Manage inbox items. `inbox list` lists unhandled (or archived `--done`) items read-only without changing seen state. `inbox done --seen` archives items already shown in the last `hp context`; `--all` archives the caller's lane (or `--lane L`); `--all-lanes` archives across every lane (refused inside a coordinator pane without `--force`). `inbox show` prints full metadata and body (unhandled or archived, read-only). `inbox reply` sends a reply handoff back to `from_project`/`from_lane` with `in_reply_to`, archives the original item, and notes when the target lane has no running coordinator (pass `--open` to wake an offline target; no-op if live). `show`, `reply` and `done` accept exact ids or any unique suffix/substring match. |
| `task add <project> <list> "<title>" [--owner O] [--lane L] [--notes T]`, `task move <project> "<title>" <list> [--lane L]`, `task done <project> "<title>" [--lane L]`, `task delete <project> "<title>" [--lane L]`, `task thread <project> "<title>" <thread-id> [--owner O] [--lane L]` (or `--clear`), `task notes <project> "<title>" (--set T \| --append T \| --text-file F \| --clear) [--lane L]`, `task tidy <project> [--dry-run] [--prune-empty]` | Safe `TASKS.md` writers: one locked read-modify-write, every byte outside the changed task preserved. `--lane` writes `## <lane>/<list>` or operates as that lane; without it `add` writes a shared list and other subcommands use the caller's lane. `task notes` sets, appends to, replaces verbatim from `--text-file` (`-` for stdin), or clears a task's indented note block. `task delete` removes the line and its notes, keeping an empty heading; `task thread` records the owner and thread id on that one line (or `--clear` removes the thread id). `task tidy` cleans only what no task owns — the blank lines straight under a heading, a section's trailing blank lines, the extra blank lines after `# Tasks` and at the end of the file — and never a task line, a note (blank lines inside it included), a heading's text, an HTML comment or the LF/CRLF style; a `## ` heading is never removed unless `--prune-empty` is given, because `# Tasks` / `## Backlog` is the skeleton `hp new` writes and `hp task add` puts back; `--dry-run` prints every place with its line numbers and writes nothing, and a second run changes nothing. `doctor` has a read-only `tasks <project>` line that names it and reports blank lines only, never an empty heading. |
| `assignable <project> [--check OWNER]` | Who TASKS.md tasks may be assigned to (see [Task owners](#task-owners)); `--check` refuses an owner that is not valid. |
| `coordinator prompt <project> --text-file F [--lane L]` | A sentence to a coordinator: one line, no thread, no inbox item. **For people and scripts**, not for the daily loop — the coordinator hears about work through inbox items and `context`, and this is the one command that puts words into a coordinator's turn from a terminal or a script, across lanes and projects (`--lane` takes an id, name or label; without it the sentence goes to the caller's own lane). The lane must exist and be open, and a caller that resolves to no lane with several lanes to choose from is refused rather than guessed. A coordinator handing a sentence to another lane's or another project's coordinator is the same case: this command, never a hand-assembled `hc send`. |
| `thread start <project> --title T [--repo PATH] [--kind worktree\|checkout\|local] [--profile P] [--base REF] --task-file F [--from-task TITLE] [--after ID]... [--force]` | New thread; `-` reads the task from standard input. `--kind` is where it works, not where it appears: `worktree` (default with `--repo`) gets its own worktree and branch, `checkout` the repository's main checkout (`--force` overrides the active-checkout conflict guard), `local` (the default without a `--repo`) a folder of its own on `threads/<id>/`. Every kind puts the thread's tab in the project's thread Space ([`thread-space.md`](thread-space.md)). `tab` and `home` are the old names of `local`; they still work and say so on stderr. `--profile` is the agent, one the project allows. `--from-task` adds a TASKS.md task's notes and takes `--profile` from its owner. `--after` (repeatable) queues the thread until all named upstream threads resolve without error, then the ticker launches it and injects `# Upstream reports` into its brief. `--base` is the ref its worktree starts from: the default is the repository's own `base`, else the project's `base`, else the remote's default branch (`origin/main` in most repositories), and a ref the repository does not have is refused before anything is created. |
| `thread prompt [--verbatim]`, `thread next [--line N \| --add TEXT]`, `thread stop`, `thread restart [--profile P]`, `thread unqueue [--cancel]` | Steer a thread. Prompts are recorded in its task file; `--verbatim` marks one as the user's own words, forwarded unchanged, so a later reader can tell it from the coordinator's own text. `thread unqueue` drops `--after` dependencies on a queued thread to launch it immediately, or `--cancel` cancels it cleanly. |
| `thread read [--lines N]`, `thread keys [KEY]... [--text T]`, `thread brief` | Answer a thread's pane without going there: print what it shows (a trust dialog, a question menu, a permission prompt), then type text and press keys (`up`, `down`, `enter`, `esc`, `tab`, a digit). `thread keys` refuses a trust screen when `trust_screens` is `user`. `thread brief` sends a brief the ticker has not delivered yet (the ticker waits for a settled, empty input box, counts a brief sent only once the agent starts working, never types it twice, and after three unconfirmed tries leaves an inbox item). |
| `thread list [--lane L \| --all-lanes] [--open \| --needs-you \| --group GROUP] [--json]`, `thread show [--json]`, `thread ack`, `thread adopt` | Look at threads. `thread list` supports filtering by lane (`--lane`/`--all-lanes`) and status (`--open` excludes resolved, `--needs-you` keeps waiting-on-you and ready-for-review, `--group` matches a group token). |
| `thread audit [<project>] [--json]` | Cross-check the thread registry against the core's terminals, read only (see [Cleanup](#cleanup)): a record that says resolved while its agent or pane is still there, an open record whose pane is gone and which cannot restart itself, an agent that says `working` while neither its report nor its record has moved for 90 minutes, and the project's own coordinator when its recorded terminal is gone, has lost the `hp_agent`/`hp_kind` labels that make it an agent, or has been in one `working` turn for more than ten minutes (`coordinator-terminal-finished`, `coordinator-labels-missing`, `coordinator-long-turn`). Prints `nothing unusual` and exits 0 when there is nothing; findings also exit 0, so a sweep can call it for every project. The ticker runs the same check every 30 minutes by itself and writes one `thread-audit` item per finding, so a quiet project is audited too. The audit only warns; stopping the turn is the ticker's own step, on a measure of its own — a screen that has not changed for ten minutes, or the same command three times inside three minutes, from `coordinator_turn_limit` on (ten minutes by default) — see [Nudges](#nudges). |
| `thread resolve [--keep-worktree] [--discard-uncopied] [--skip-copy] [--reopen]` | Final copy home, then clean up. Archives the thread's pending inbox items, and refuses to call the close clean when its agent is still there (see [Cleanup](#cleanup)). |
| `sweep (<project> \| --all) [--dry-run] [--yes]` | Remove what nothing uses any more (`--all` sweeps every project under `--root`). |
| `set <project> <key> <value>`, `routine list/toggle`, `safety show/yolo/set` | Settings, routines and safety (see below). |
| `profile list [--project P \| --names]`, `profile resolve [NAME]`, `profile add/edit/remove`, `profile allow threads\|coordinator NAMES... [--project P] [--all]`, `profile default threads\|coordinator NAME` | [Agent profiles](#agent-profiles). `add --on-request` and `edit --on-request`/`--no-on-request` make a profile the user must name. Everything but `list` and `resolve` needs a person at a terminal. |
| `profile switch [PROFILE] [--project P] [--scope coordinator\|threads\|both] [--reopen] [--preview]` | Confirm project defaults and optionally replace the live panes shown in the preview. Use `--retry ID` for an interrupted switch. |
| `delete [--force]` | Move the project folder to `.trash/`. There is no other lifecycle state: a project is in use, or it is deleted. |
| `rename <project> <new-slug> [--name NAME] [--dry-run]` | A new slug (folder name), and with `--name` a new display name. Refused while a thread is not resolved. While agents run in the project folder (its coordinator, which may run it itself) the ticker takes over: once they are idle (at most 5 minutes) it closes their panes, renames, reopens the coordinator in the new folder resuming its conversation, and prompts it with a note; `thread start` is refused meanwhile. The folder moves in one step; the thread records, the coordinator record, `AGENTS.md`, the project's `[safety]` table (yolo, profile lists) and the home Space's label follow it. Branches and worktrees keep `hp/<old>/` and `sweep` still finds them; the coordinator's conversation follows (Claude Code's transcript is copied to the new folder; pi keeps its sessions under the folder they were made in, so its coordinator starts a new conversation there and `open` gives it a new id; a harness whose record holds no session of its own starts anew). It lists what it could not update (git refs), then runs `doctor`. Run it again to finish one that stopped halfway. |
| `overview [project] [--all] [--needs-you] [--json]` | Every thread grouped by what needs you, in this terminal. With no project named it prints only the projects **in use** — a live coordinator, or a thread that is open or starting; `--all` prints every project, including ones nobody is working in, whoever's terminal you run it from. `--needs-you` is the one-screen answer to "what is waiting on me": it reads every project and prints one line per thread in **Waiting on you** or **Ready for review** — its project, its id, how long it has waited and its title — followed by each project's unhandled inbox items. `--json` outputs a structured JSON summary of projects, lanes, threads, thread group counts, and unhandled inbox items. It only reads: no item is marked seen (that is `context`), no record is touched, no project is opened, and a quiet root prints `nothing needs you`. One session view serves every project of the same core session, so ten projects cost two `hc` calls. |
| `report --activity TEXT [--done]`, `progress [--pane ID]` | An agent's own word on what it is doing, and the record of it. The bundled `autoproject` skill is linked once by hand in `~/.agents/skills/`. |
| `open-file <path>`, `open-url <url>` | Open a text file in this terminal's `$EDITOR`, or a PR in the browser. |
| `ticker start \| run \| stop \| status`, `doctor [--fix]`, `skill [--check]` | Housekeeping. `ticker start` installs a LaunchAgent (`RunAtLoad` plus an unconditional `KeepAlive`, so a reboot and *any* exit — including the five-minute idle exit — start the loop again). Its label is derived from the root — `dev.hp.ticker.<8 hex of the canonical root>`, with the plist beside it in `~/Library/LaunchAgents/` — so two roots keep two jobs: a scratch root (`scripts/dev-hp`) can neither unload the real one's ticker nor rewrite its plist, which the single shared `dev.hp.ticker` label allowed (t-0083). A `dev.hp.ticker` job left over from before that is retired only when its plist names this root: it is unloaded and removed, or moved aside while a ticker still runs under it, and `ticker stop` ends it. `doctor` prints this root's label and plist. An outdated plist is rewritten, but a ticker that holds the lock is never unloaded to make it effective: `bootout` is SIGTERM, and on 2026-11-19 one unloaded a healthy job and nothing restarted it for seven hours. `bootstrap` failures are written to `.ticker.log`, the plist launchd refused is put back, and the unload-and-load pair is serialized so two `hp` commands cannot split it. `ticker status` also repairs the LaunchAgent — a missing or stale plist is written, a job launchd has not loaded is loaded — and never bounces a running ticker. Every exit writes its reason to `.ticker.log`, panics included. `doctor` has a `ticker agent` line for a plist that is missing, out of date or not loaded, and `doctor --fix` repairs it. `doctor --fix` also relinks `~/.local/bin/hp` and repairs priming files; a file or another link is left alone. `skill` prints the coordinator skill, and its first line is `Skill version <version>` — the same string `hp --version` and `context`'s `Skill:` line carry, so a coordinator that read the text in an earlier session can tell it is holding an old copy and re-read it. `skill --check` verifies that CLI subcommands and notable flags are documented in `skill/COORDINATOR.md` (exiting non-zero on drift), and `doctor` surfaces the same check as a warning. |
| `update [--check]` | Nothing to fetch: this binary is built from a checkout. Prints the build's version and checkout, then `git pull`, `cargo build --release --locked`, `ticker stop && ticker start`; `--check` prints the same and changes nothing. |

Each project in `hp overview --all --json` can include `model_profiles` with
`coordinator` and `thread` entries. Each entry has a `profile` name and may
include `harness`, `model`, and `effort` from its profile definition. These
fields describe the project's saved defaults. An unresolved profile keeps its
name, and an unreadable project settings file leaves out `model_profiles`.

## Lanes

A lane is one line of work inside a project: its own coordinator pane, its own `TASKS.md` sections and its own inbox, over the project's shared repositories, worktrees, branches, memory and safety settings. A project without `.state/lanes.json` behaves exactly as it did before lanes.

| Command | What it does |
| --- | --- |
| `open <project> --lane <name> [--lane-name <label>]` | Open or focus that lane's coordinator; a missing lane is created, a closed one is refused (`lane open <id>` reopens it). No `--lane`: the default lane, the old behaviour; when its coordinator already runs it is focused and one line says the two ways to get another (`--lane <name>`, or `--new` on this line), plus how to reopen a closed line. |
| `lane list <project> [--json]` | Every lane, its status and default, the rule each live pane matched, thread and inbox counts, and any open lane whose coordinator is missing. A registry that names one id twice is reported before the rows (`lane ids are not unique: …`) and `open` refuses on it. |
| `lane adopt <lane> [--project <slug>]` | Claim the current pane as that lane's coordinator (run it in the pane). For a tab you started by hand. |
| `lane assign <lane> <pane> [--project <slug>]` | The explicit handover: point the lane at another coordinator pane. The only command that moves ownership. |
| `lane rename <lane> <label> [--name <name>] [--project <slug>]` | Change the display label and optionally the CLI handle; the id never changes. |
| `lane close <lane> [--project <slug>]` / `lane open <lane> [--project <slug>]` | Retire a lane once its threads are resolved / reopen it. `close` never kills the coordinator and `open` never starts one. |
| `lane send <project> [--lane <L>] [--about-thread <id>] --subject <topic> (--text-file F \| --text T) [--open]` | Write an asynchronous `handoff` inbox item directly to a project lane (or its default lane). Offline-safe and never blocked by user drafts; prints a note if the target lane has no running coordinator, or wakes it when `--open` is passed (no-op if already live). The ticker nudges the target lane when idle, and the recipient replies via `hp inbox reply`. |

**The everyday entry points are `open <project> --lane <name>` and `lane adopt <lane>`.** `lane assign`, `lane close`, `lane open` and `lane rename` are the rarer maintenance actions, for handing a line to another pane or retiring one.

**Lane ids are unique inside one project, not across projects** — every project's first lane is `c-1`. So `lane adopt/assign/rename/close/open` take `--project <slug>`; without it the binary uses the project whose home the current pane works in, else the one project that has that lane, and refuses when several do. `lane list` and `task` take the project as their positional `<project>` argument.

`hp task` is the only safe writer for `TASKS.md`: a lane's coordinator writes its own `## <lane>/<list>` sections and the shared `## <list>` sections, never another lane's. The skill enforces the convention; the command enforces the lock.

## Groups

Every thread is in one group, shown by `hp overview` and in the digest, needs-you first:

1. **Waiting on you** (`needs you`): a failed start, a pane that is gone before a report, a launch stuck on a dialog, the agent blocked on a question or permission for 30 seconds, or the agent's own report `Waiting for you` while it is not working.
2. **Ready for review** (`review`): a report you haven't acknowledged, or a report with an open pull request, while the agent is not working.
3. **Landing**: an open pull request that is approved.
4. **Working**: the agent works, a launch is under way, or the agent reported progress under 100% in the last five minutes.
5. **Idle**, then **Resolved**.

Threads idle for `auto_resolve_days` are resolved (and cleaned) after a final copy home.

## No interface

herdr-core draws nothing and this binary adds no drawing: there is no sidebar, no
popup, no action menu and no key binding. `hp overview <project>` prints the same
grouping in a terminal, and `hc attach <terminal>` takes you to a pane.

## Safety settings

They live in `~/.config/herdr-projects/config.toml`, per project and as an all-projects default; a project's own value wins, then the default, then the built-in value. Change them in a terminal; `safety show <project>|--global` prints them and where each comes from.

```sh
hp safety yolo billing on                       # or off, or default (use the all-projects value)
hp safety yolo --global on                      # every project without its own value
hp safety set billing trust_screens coordinator
hp safety set billing start_threads default
```

`safety yolo` and `safety set` refuse unless standard input and output are a terminal, and ask `y/N` before writing. What they write:

```toml
[safety.default]                   # all projects
yolo = true

[safety."/Users/you/.herdr-projects/billing"]
yolo = false                       # on: threads start without asking, agents skip permission prompts
start_threads = "propose"          # or "auto": the coordinator starts threads without asking
trust_screens = "user"             # or "coordinator": who answers trust screens in thread panes (unset: follows yolo)
coordinator_agent_args = []        # extra arguments for every coordinator's agent CLI
thread_agent_args = []             # extra arguments for every thread's agent CLI
```

**Yolo mode** is the one switch for "never stop to ask": `start_threads` becomes `auto` whatever it says, and every coordinator and thread launches with its own harness's skip-permissions flag, added after the profile's own arguments: Claude Code `--dangerously-skip-permissions`, Codex `--dangerously-bypass-approvals-and-sandbox`, Gemini CLI and Qwen Code `--yolo`, Cursor Agent `--force`, OpenCode `--auto`, Copilot CLI `--allow-all-tools`, Amp `--dangerously-allow-all`, Pi nothing (it never asks). Other kinds have no known flag: their agents still ask (`safety show` says so for the project's kinds). Routines never run shell commands, in yolo mode or out of it.

**Trust screens** are an agent's "trust this folder?" dialog, its restricted-folder chooser, and its hooks or settings review (Codex's "Hooks need review"). The harness saves the answer for every later session in that folder, so `trust_screens` says who gives it: `coordinator` (it answers them with `thread keys` for the thread's own folder) or `user` (it tells you, and `thread keys` refuses while one shows). Unset, it follows yolo mode: on, the coordinator; off, you. Whatever the setting, nothing is typed into a trust screen: a thread's brief waits, and `thread prompt` refuses, while one shows, even when Herdr reads the pane as idle, and the thread shows `needs you`.

A change reaches agents launched after it. Running agents keep the flags they started with until restarted: `hp thread restart` a thread, or quit the coordinator and `open` it again (it resumes its session). A running coordinator sees a new `start_threads` at its next `context`.

`thread_agent_args` and `coordinator_agent_args` are from before profiles. They were written for the harness of the project's default profile, so they now reach only a built-in profile of that harness: Claude flags stay with Claude threads and no longer break a Codex thread. Move them into a profile of your own (below) and remove them.

**When the old arguments reach a launch, and when they are dropped.** One condition decides it (`profiles::launch_args`): the profile being launched has no `[profiles.NAME]` table of yours — it is a **built-in** — *and* its harness is the one the project's default profile names (`thread_profile` for threads, `coordinator_profile` for coordinators). With `thread_profile = "claude"` and `thread_agent_args = ["--dangerously-skip-permissions"]`, a thread launched as the built-in `claude` gets the flag; a coordinator launched as the built-in `claude` gets `coordinator_agent_args`. They are silently dropped for a thread on another harness (the built-in `codex`), for a thread on a profile of your own (`[profiles.deep]` with `agent = "claude"`: a profile carries its own `args`), and for a coordinator whose default profile names another harness — which is why adding a flag and seeing no effect usually means the launch went to a different harness or to a named profile. The old arguments come first on the command line, then the profile's own `args`; yolo mode's flag comes last. A running agent keeps the flags it started with, so a change shows up at the next `thread restart` or `open`. `hp context`'s `Safety:` line prints the values exactly as configured, `thread_agent_args=["--dangerously-skip-permissions"] coordinator_agent_args=[]`, and does not say whether any launch used them; `hp profile resolve NAME` prints a profile's own arguments only. The durable fix is the same for both cases: put the flags in a profile (`args = ["--dangerously-skip-permissions"]`) and start threads and coordinators with that profile.

## Agent profiles

A profile is a named launch setup: a harness (any Herdr agent kind), a model, a reasoning effort, extra arguments and a one-line description. The coordinator only ever chooses a profile by name (`thread start --profile deep`, `open --profile claude`), and `context` lists the ones it may use with their descriptions, so it can pick one per task. It can never pass a launch flag itself: `--agent-arg` is gone. Yolo mode still adds the harness's skip-permissions flag on top of a profile's arguments.

```toml
[profiles.luna]
agent = "omp"
args = ["--config", "~/.omp/agent/luna.yml"]   # `~/` is expanded for local agents
description = "Cheap tier for small, clear tasks"

[profiles.deep]
agent = "codex"
model = "gpt-5.5"
effort = "high"
description = "Hard debugging and design"

[profiles.sol]
agent = "codex"
model = "gpt-6.2-sol"
effort = "medium"
description = "Sol at medium effort"
on_request = true                  # only when you name it in a request

[profiles.claude]                  # replaces the built-in `claude`
agent = "claude"
args = ["--add-dir", "~/dev/shared"]

[defaults]                         # what `new` writes into a new PROJECT.md
thread_profile = "claude"
coordinator_profile = "claude"

[safety.default]                   # every project without its own list
thread_profiles = ["claude", "luna", "deep"]   # absent: every profile
coordinator_profiles = ["claude"]

[safety."/Users/you/.herdr-projects/billing"]
thread_profiles = ["luna"]         # this project's own list wins
```

- **Built-ins.** Every Herdr agent kind is a profile of the same name with no arguments, so `thread_profile = "codex"` works with no config at all. Lists show the built-ins whose CLI is on `PATH` and looks signed in. Herdr exposes neither (its `integration.list` sees only hook files and some binaries), so the binary checks itself, offline: credential files and variables such as `~/.codex/auth.json`, `~/.claude.json`'s account, `~/.gemini/oauth_creds.json`, `CURSOR_API_KEY`. A kind with no known check counts once installed.
- **Model and effort** become the harness's own flags: `--model NAME` for every harness; effort as `--effort` (Claude Code: low, medium, high, xhigh, max; Copilot CLI: none to max), `-c model_reasoning_effort="…"` (Codex: none to ultra), `--thinking` (pi, oh-my-pi: off to max). Cursor puts effort in the model id (`gpt-5.6-sol-xhigh`), and Gemini CLI and OpenCode have no launch flag for it: use the model id or `args`.
- **Allow-lists.** A project's own `thread_profiles` / `coordinator_profiles` wins, then `[safety.default]`'s, then every profile. A profile off the list is refused at `thread start`, `thread restart` and `open`, and the ticker checks again at every launch: a thread whose profile you removed or disallowed since fails with the reason and an inbox item. The project's defaults (`thread_profile`, `coordinator_profile` in PROJECT.md) must be allowed too; `doctor` says when one is not.
- **Allow-list and on request.** A list says what an agent may *choose*. An `on_request = true` profile works when explicitly named with `--profile` on a thread or coordinator. An existing project can use it as a default when the role already allows it. New projects and automatic task assignment exclude on-request profiles. `context` shows their harness, model and effort on the `On request only:` line.
- **Who changes what.** Profiles and lists live only in config.toml, which the coordinator never writes. `profile add/edit/remove/allow/default` refuse without a person at a terminal; `profile add/edit/remove` and `profile allow` write them. The default profiles in PROJECT.md are ordinary settings the coordinator may change when you ask, only to an allowed profile. This is a soft boundary: an agent that fakes a terminal or edits config.toml by hand is stopped only by its own permission prompts.

From a separate Shells terminal, run `hp profile switch --reopen` to select a profile and scope interactively across open projects. For one project use `hp profile switch PROFILE --project SLUG --scope both --reopen`. Omit `--reopen` to change authorised defaults for the selected roles. Add `--preview` to an explicit profile and scope for a read-only review. Project allow-lists and queued thread assignments keep their existing values.

Review the panes and type `switch` once to apply. Leave the listed panes alone until the command finishes. Working panes, unsent drafts, trust dialogs, ambiguous ownership, and panes with an unreadable input stay in place. A confirmed switch replaces supported agents in their original panes and working directories. Reopening requires a verified shell and input box.

The switch result includes a private journal ID. Use `hp profile switch --retry ID --preview` to review it and `hp profile switch --retry ID` to retry the same pane instances. A pending terminal transition temporarily holds the project's ticker work. After inspecting the affected panes, use `hp profile switch --retry ID --release` to release that hold for manual recovery. The same journal preserves source history references and the handoff if delivery is uncertain.

Pi, AGY and Codex can request native resume when the exact saved session is available in the verified local store. AGY additionally compares the observed login. AGY to Pi can include short, quoted excerpts from AGY's local CLI index when the conversation and workspace match. Where the index or session is unavailable, the handoff gives the source reference and current project files. Native restoration depends on the harness and the available account and storage.
- **Old threads and coordinators.** A thread started before profiles keeps its harness and its stored model flag. `open` resumes or reuses a coordinator only when it runs the same profile; one started before profiles counts as the built-in of its kind.

## Task owners

Each task in `TASKS.md` has at most one owner, in brackets after its title. The thread running it comes after, as status:

```
- [ ] Write the release notes (me)
- [ ] Rename the settings keys (codex-fast)          a profile, on this machine
- [ ] Look into Safari logouts                       unassigned
- [ ] Review the contract (Priya)                    a person, only when you name them
- [ ] Fix login (claude) · t-0007                    delegated: t-0007 runs it
```

- **Agent owners.** The coordinator assigns only the names on the `Assignable:` line of `hp context`: the thread profiles this project allows on this machine. `hp assignable <project>` prints them again, and `assignable --check "<owner>"` says whether one is valid.
- **Checked owners.** The coordinator checks a profile owner with `assignable --check` before writing it and refuses one that is not valid.
- **People.** `me`, or any name or text you give (`(Elias)`, `(Priya Rao)`), is written only when you name that owner. A bare name that is no profile here is a person: shown as written and never delegated.
- **Delegating.** `thread start --from-task "<title>"` starts the thread with the owner's profile (`--profile`); a flag that contradicts the owner is refused. An `@machine` owner from an older `TASKS.md` is refused by name: threads only start on this machine, so change the owner to a profile here (or `me`).
- **Old lines.** `(agent)` reads as unassigned and `(agent → t-0007)` as this machine's default profile with thread t-0007.

## The allow-list for your coordinator

The coordinator runs the binary every turn, so allow-list it in your agent by subcommand, never the bare binary. `context` prints the exact prefix (`Commands: <binary> --root <root>`); the patterns must start with it. For Claude Code, in the project folder's `.claude/settings.local.json`:

```json
{ "permissions": { "allow": [
  "Bash(<binary> --root <root> skill:*)",
  "Bash(<binary> --root <root> context:*)",
  "Bash(<binary> --root <root> assignable:*)",
  "Bash(<binary> --root <root> report:*)",
  "Bash(<binary> --root <root> inbox done:*)",
  "Bash(<binary> --root <root> list:*)",
  "Bash(<binary> --root <root> overview --needs-you:*)",
  "Bash(<binary> --root <root> lane list:*)",
  "Bash(<binary> --root <root> task add:*)",
  "Bash(<binary> --root <root> task move:*)",
  "Bash(<binary> --root <root> task done:*)",
  "Bash(<binary> --root <root> task delete:*)",
  "Bash(<binary> --root <root> task tidy:*)",
  "Bash(<binary> --root <root> task thread:*)",
  "Bash(<binary> --root <root> routine list:*)",
  "Bash(<binary> --root <root> thread list:*)",
  "Bash(<binary> --root <root> thread show:*)",
  "Bash(<binary> --root <root> thread audit:*)",
  "Bash(<binary> --root <root> thread prompt:*)",
  "Bash(<binary> --root <root> thread next:*)",
  "Bash(<binary> --root <root> thread read:*)",
  "Bash(<binary> --root <root> thread brief:*)",
  "Bash(<binary> --root <root> thread keys:*)",
  "Bash(<binary> --root <root> thread ack:*)",
  "Bash(<binary> --root <root> thread restart:*)"
] } }
```

- Allow `thread start` where you want the coordinator to start a thread without a prompt. `start_threads` decides only whether it also starts the threads it proposed itself (`auto`) or waits for a go-ahead on those (`propose`); a thread it can read out of your message or out of the work already running it starts in either mode, so left off this list every one of those meets your permission prompt instead.
- With `thread keys` on the list, the coordinator answers a thread's questions and permission prompts itself, by the skill's rules, and its trust screens when `trust_screens` is `coordinator`. Remove it to confirm each answer first.
- With lanes, the split is: **allow** `context`, `overview --needs-you`, `lane list`, `task add`, `task move`, `task done`, `task delete`, `task tidy`, `task thread` and the thread's read-only commands; **keep behind your agent's permission prompt** (or allow per project when you want routine housekeeping without prompts) `lane adopt`, `lane assign`, `lane close`, `lane open`, `lane rename`, `thread resolve` and `sweep`. The first group is read plus safe write; the second changes ownership or lifecycle. The thread steering commands in the list above (`thread prompt`, `thread next`, `thread keys`, `thread ack`, `thread restart`) stay allowed as before. The skill has the coordinator resolve a delivered thread and close a completely idle non-default lane with no coordinator itself, and run `lane close`/`lane open`/`lane assign`/`open --lane` directly once you ask or confirm in chat.
- Never allow `safety yolo`, `safety set`, `profile add/edit/remove/allow/default`, `sweep`, `delete`, `rename`.

## What the safety settings do and don't stop

- **They are soft.** Agents have a shell. The guards are the skill text, your agent's permission prompts, keeping `config.toml` outside every agent's working directory, and `safety yolo` and `safety set` refusing without a terminal and a typed confirmation. An agent's shell commands have no terminal, so it cannot flip them by running the CLI; one that fakes a terminal (`script`) or edits `config.toml` directly is stopped only by its own permission prompts, which yolo mode turns off.
- **The coordinator answers threads' prompts.** With `thread keys` it approves plainly in-task permission prompts once, accepts trust screens for the thread's own folder when `trust_screens` is `coordinator`, and asks you about the rest. That is the skill's judgement, not a hard rule (except that `thread keys` refuses trust screens when `trust_screens` is `user`); take `thread keys` off the allow-list to see each one first.
- **A thread can impersonate you.** Any thread agent can prompt the coordinator's pane through Herdr. The skill's rule that a go-ahead must name the threads lowers the risk; it does not remove it.
- **Prompt injection is reduced, not removed.** No GitHub text reaches a prompt from the plugin, but threads read pull request comments themselves with `gh`, and memory is inlined into every later brief.
- **Cost.** Every thread is a full agent session, and each nudge and each `context` spends coordinator tokens.

## Nudges

- **Nudges** (`nudge = true`, the default for new projects) prompt a coordinator with one line saying what happened (`[hp inbox] t-0040 PR merged; t-0043 blocked on a prompt`) once a set of new inbox items arrives. On Herdr 0.9.1 a prompt merges with text you have half-typed, so the ticker only prompts a coordinator whose state has not changed and been idle for 15 seconds and whose input box, read from its screen, has looked empty for 4 seconds, and picks the one that changed most recently when several qualify. The two waits are separate on purpose: the 4-second box wait is what protects a draft, and the 15-second idle one only decides how soon a coordinator between turns hears about an item — shortening it to a quarter minute means an item that lands just after a turn ends is announced on the next tick, at the cost of occasionally arriving while a turn that prints nothing is still running (the item is still in the inbox and in `context` then). A box it cannot read (a menu, a scrolled view, a harness other than Claude, Codex, Cursor, Gemini, OpenCode and Pi) counts as not empty, and the nudge waits. When the nudge is held (no idle coordinator, or a box that is not quiet), `context`'s Inbox heading says for how long and why, once 24 seconds — the two waits plus one tick — have passed since the hold started. `thread prompt` refuses to type into a thread's box that holds a draft. `nudge = false` turns this off; the items stay in the inbox, which is the record a coordinator reads with `context`.
- **What the nudge needs to see, and what happens when it cannot.** A coordinator is only reachable through a pane hp can name: core lists the terminal, and the terminal carries `hp_agent` (and `hp_kind`) so it counts as an agent. Two things can take that away while the agent itself keeps running — core can end a terminal (`hc get` then answers `state: finished`, and `hc ls` stops listing it, so `agent list` never shows it), and the two labels can go missing from a pane started by an older binary (the terminal is `live`, reports `done`, carries `hp_project`/`hp_lane`, and no `hp_agent`). Either way the ticker sees no coordinator, and before t-0053 it held every nudge with `no coordinator is idle long enough` forever, with nothing written anywhere: threads finished and nobody was told.
  Three answers, in this order, now decide it (`coordinator::fate`): the recorded pane (or an agent the lane rules resolve) is running; else the recorded **terminal** is alive and its program reports a status, in which case the ticker writes the missing `hp_agent`/`hp_kind` back onto it (`coordinator::repair`, every tick, idempotent); else exactly one live agent carries the coordinator's name (`hpc-<slug>[-N]`) and no lane claims it, in which case the record follows it. If none of those holds, the lane is reported instead of silently held: one `coordinator` inbox item, `context`'s Inbox heading says the terminal is gone rather than busy, `thread audit` prints `coordinator-terminal-finished` or `coordinator-labels-missing`, and `doctor` names the pane. Recovery is always `hp open <slug>` — nothing restarts, kills or adopts a coordinator on its own. Wait one tick (15 s) before running it if `doctor` says the labels are missing, or `open` may start a second coordinator beside the live one.
- **A coordinator's turn is stopped when it stops moving, never for its length** (`coordinator_turn_limit` in `PROJECT.md`, `10m` by default; `5m` for any minutes, `off` to never stop anything). Ten minutes in one turn is a warning — `thread audit` says `coordinator-long-turn` and the ticker writes one `thread-audit` item — and that warning cannot reach the coordinator it is about: the nudge only types into a pane whose input box has looked empty, and a pane in the middle of a turn never is. The 2026-11-21 case was a coordinator 41 minutes into one turn — `sleep 45; ssh …` retries against a host that kept closing the connection — with the ten-minute item written and never delivered. So the ticker presses Escape itself: `hc interrupt <pane>`, one log line, and the item stays where it was (the item and the stop are two steps: the warning still says what happened, the stop is what ends it). But a turn that was merely long, or long because the user was waiting on it, is not a fault (2026-11-25: two turns cut at 20m07s and 20m04s in the middle of work the user wanted), so **time alone stops nothing**. Past the limit, the ticker reads the pane's screen — once per tick — and stops the turn only when one of two judgements holds:
  - **Stuck**: the screen text has not changed for ten minutes. The fingerprint ignores styling, whitespace, spinner frames and box drawing, so a pane that is only redrawing itself counts as silent; a moving number is output, so a build's counter or a compile's `built in 43s` keeps the pane alive.
  - **Spinning**: the same command has run three times inside a three-minute window during this turn. "The same command" is **the whole line**, its arguments included, with only the clock it prints normalized away — `--stype aggregate` and `--stype find`, `--limit 20` and `--limit 50`, are different commands, and a coordinator asking six different questions of one tool is working, not polling (2026-11-26, law: eleven minutes of `eye-cli write mongo exec …` with different arguments was cut as "repeating"). A line that is itself a wait or a retry (`sleep`, `while`, `until`, `for`, `timeout`, `curl --retry`/`-m`) is matched by its family shape instead — `sleep …; ssh …`, `curl …` — because its parameters are the one thing a retry loop changes; nothing else is ever matched by shape. Three in three minutes is a loop; three spread over eleven minutes is a coordinator coming back to a command it already used, and is left alone. Only lines a harness marks as a command count (`$ …`, `Bash(…)`), not prose that happens to mention one. The sightings are dated once per new occurrence: the same screen read twice adds nothing, a line still drawn from ten minutes ago is one sighting, and what the turn inherited (the transcript drawn above it on its first screen) is the baseline and never counts against it.

  The log line says which judgement it was, and carries the command itself (cut at 80 characters):

  ```text
  rexa: interrupted the coordinator's turn after 23m00s (no new output for 11m00s): `coordinator_turn_limit`
  rexa: interrupted the coordinator's turn after 18m00s (the same wait command 3 times in 3m: `sleep 45; ssh build 'sudo docker ps'`): `coordinator_turn_limit`
  law: interrupted the coordinator's turn after 11m21s (the same command 3 times in 3m: `ls -la /tmp`): `coordinator_turn_limit`
  ```

  A turn that keeps producing new output is never stopped, however long it runs. Only the pane the resolver made this tick's coordinator is touched — a thread's pane is never in that list — only while its program reports `working` (`blocked` is a screen waiting for a person and `idle` is not a turn), and only once per turn: the ticker records core's own turn number (`.state/ticker.json`'s `interrupted_turns`) and does not stop the same turn twice, however many ticks it takes to go idle. A turn that advanced is a new turn, and its screen clock starts again. Nothing is stopped in the first minute of a pane's current `(status, turn)` pair, because `open` reuses the recorded pane id and the turn start left by the program that ran there before would otherwise read as hours old. `off` is the whole rule off, a frozen pane included, and it costs nothing: no screen is read at all. The default is ten minutes and used to be twenty; that change makes a stuck or spinning turn visible ten minutes sooner and cannot make a working turn be cut sooner, because nothing is cut for its age any more.

## Routines

A file `routines/<name>.md` with TOML front matter; the body is the prompt.

- `schedule = "every <N>m|h|d"` or `"daily HH:MM"` (local time), optionally `lane = "<id|name|label>"` (one open lane) or `lane = "all-open"` (every open lane; omitted delivers to the default lane), `always = true` (skips quiet suppression), `weekdays = [1..7]` (local ISO weekday filter), and `auto_open = true` (default `false`; wakes an offline open target lane in the background without stealing focus when due): the target lane's coordinator gets the body as an inbox item when it is due; while that item is unhandled, later runs add none. A due prompt with nothing that needs a person changed since the item it last fired on is a quiet run: it is counted by `routine list` and nothing is delivered, because a thread that is merely working and writing reports, a report already read, and an item that appeared and was handled again all leave it where it was. With no coordinator running (any agent in the project folder counts) and `auto_open = false`, a due run does nothing and is not made up later; `routine list` and `doctor` show it as `skipped: no coordinator`. `routine list` shows each routine's last and next run. A `command` line in a routine file is **never run**: command routines and the approval chain behind them were removed (they were never used on this machine), so the prompt alone runs and the ticker writes one `config-error` item per command text saying so. Delete the line to stop the item.
- `on = "pr"`, optionally `events = ["opened", "checks-failed", "review", "merged"]`: fired by the ticker's pull request poll. The body goes to the thread whose pull request changed, as a prompt, with facts the binary generates (how many checks fail, how many comments, the `gh` commands to read them). It needs no coordinator, only the open thread.
- Every project has `routines/pr-followup.md` (`checks-failed`, `review`): it tells the thread to fix failing checks and address review comments. Turn it off with `hp routine toggle <project> <name> --off`; `doctor --fix` puts it back if the file is missing.
- Every project has `routines/coordinator-sweep.md` (`every 20m`, no command): it prompts the coordinator to list the ready-for-review threads and check their reports were handled, close seen-but-not-done inbox items, read the last line of every idle thread's pane, and run `thread audit` as a by-hand cross-check. The ticker audits the registry itself every 30 minutes (see Cleanup), so this step is the manual look, not the safety net. Turn it off the same way; `doctor --fix` puts it back if the file is missing.

## Cleanup

- **Resolve on merge**: the ticker resolves a thread whose pull request merged only when its agent is neither working nor waiting on you, its own progress says `Done` (an agent that reports no progress: it has written a report since the merge or 10 minutes have passed), and no other pull request its report names is still open. A thread that merged its own pull request can still tag, deploy, land more pull requests and write its final report.
- **Resolve what produced nothing** (`auto_resolve_nopr`, off unless a project asks). A smoke test, a check, an investigation ends with a report and no work to land, and nothing else resolves it: the ticker leaves it in **Ready for review** for the coordinator to close by the skill's rules (asking the user only where the report needs a decision), or for `auto_resolve_days` (a week) to pass. With `hp set <project> auto_resolve_nopr 15m`, the ticker resolves such a thread itself once **all** of these hold: its status is open; it has a report, its group is ready for review and its agent's last state is not `working`; it has no pull request (`pr` empty, `pr_state` neither open nor merged); its branch carries no commit of its own (`git rev-list --count <base>..HEAD` is zero in its worktree — a `local` thread has no repository, an `adopted` pane is not ours, and a record with no recorded `base` cannot answer, so none of those is collected on this condition); its worktree is clean (`git status --porcelain` empty, because uncommitted work is still work); its report hash has not changed for the window; and this rule never resolved it before. The resolve is the ordinary one — final copy home, worktree, branch, tab, and one `thread-state` item that says what was checked, where the report is and that `thread resolve --reopen <project> <id>` undoes it — with `resolved_reason = auto-nopr` and one `.ticker.log` line. It also deletes the thread's empty branch: the ordinary resolve only deletes a branch its merged pull request vouched for, so a smoke thread would otherwise leave `hp/<project>/<id>` behind forever; a `worktree` thread's branch has no commit of its own by construction, so it goes after the resolve, local only (a remote branch is never touched), and a branch git refuses to delete (checked out in another worktree, say) is kept with one `warning:` log line instead of an error. The mark outlives a reopen: a thread a person reopened is theirs and is never collected by this rule again. Off is the default and costs nothing — no state, no git call. `hp set <project> auto_resolve_nopr off` turns it off again.
- **Resolve** (chat, or `thread resolve`) copies the report and library home, then removes the worktree with `git worktree remove` and `git worktree prune`, deletes the local branch if the pull request is merged (it asks GitHub once more first, and finds a pull request by the thread's branch when the report has no `PR:` line), and closes the thread's tab. The project's thread Space stays as long as another thread is in it, and is closed with its last tab ([`thread-space.md`](thread-space.md) §5); a Space that holds nothing but leftover idle shells is closed by the ticker with one inbox item. An adopted pane is left alone. The inbox item lists what was removed and what was kept, and why.
- **A resolve archives the thread's own inbox items.** `thread-state`, `pr` and `thread-error` items whose subject is the thread and that were written before the resolve started move to `inbox/done/`; its `resolved` event and anything an ongoing event writes are untouched. The output counts them (`archived 3 pending items about t-0139`). The ticker does the same once an item about a resolved thread is an hour old, so items left over from before this existed do not sit in the inbox forever being re-announced.
- **A resolve checks that the agent really went away.** Closing a tab hangs its program up, then waits up to two seconds for the terminal to report `finished` before removing its record — `hc rm` refuses a terminal whose program still runs, and a program takes tens of milliseconds to exit, so removing it in the same breath as the kill only ever left a `finished, rm=false` record behind (`hc ls --all`). A terminal that still will not go, or a `rm` core refuses, is said out loud in the resolve's notes instead of being swallowed. After closing the tab or removing the worktree the resolve lists agents again (twice, so a cached entry is not an alarm): an agent of the thread that is still listed with its pane still there means the close did not take effect. The thread is still resolved, but the record keeps what was seen (`stray_agent`, shown by `thread list` and `thread show`), an inbox item says so, and the command exits with an error naming the pane. Nothing is killed: whether a surviving process is worth stopping is your call.
- **`thread audit`** cross-checks the registry against the session: `resolved-but-running` is the shape of the thread that ran 22.5 hours after it was resolved (a program that *reports* a state — a terminal core kept as a shell after its program exited still carries `hp_agent` and is not one); `registered-pane-missing` is a record nothing can restart (an adopted pane above all); `working-but-stale` is an agent that has claimed to work for 90 minutes with nothing written (three aged-reminder windows — one long step easily passes one). `coordinator-terminal-finished`, `coordinator-labels-missing` and `coordinator-long-turn` are about the project's coordinator instead of a thread: the first means nothing can be typed into it (`open <slug>` is the fix, and the one a person has to make), the second that the pane is alive and only its two identity labels are missing, which the ticker writes back on its own next tick (see [Nudges](#nudges)), and the third that it has spent more than ten minutes in one turn — work the skill puts in a thread, timed from the turn start the ticker records and shown as `context`'s `This pane:` line. Ten minutes is the warning, and the same number is when the ticker starts judging the turn (`coordinator_turn_limit`, see [Nudges](#nudges)); the stop itself is a frozen screen or a repeated command, not the turn's age. The command changes nothing: no pane closed, no item written, findings and a clean project both exit 0.
- **The ticker runs the same audit by itself every 30 minutes** (`AUDIT_EVERY_SECS`, a third of the 90-minute staleness window, so a thread is reported within 30 minutes of crossing it). It used to happen only on the sweep routine's step 4, which meant it never happened in a quiet project: a prompt routine is suppressed when nothing needs a person, and a thread that already says `resolved` never needs one — exactly the thread the audit exists for. Each finding becomes one `thread-audit` inbox item, written in the thread's lane, with an aged reminder every 30 minutes while it sits unhandled; a finding that stands is not written twice (the coordinator archiving the item does not make it news again), and one that goes away is forgotten so its return is reported again. A clean project gets no item, no counter and no prompt. A thread whose session cannot be listed is not audited, and its finding is kept rather than forgotten. A project without a live coordinator still gets the item: it is the record you see in `list` and the next `context`. The first tick of a project only records the clock, like a routine's first run, so upgrading does not write a burst for ten projects at once.
- **`thread-audit` is its own item kind** and deliberately not one of `thread-state`, `pr`, `thread-error`: those are archived when their thread resolves, which would delete the finding about a thread that outlived its resolution. It does count as work for a person (`thread-state` does not), so a sweep routine sees a new one as news.
- **A long coordinator turn is warned about at ten minutes; it is stopped only when its screen stops moving.** The warning is the audit's (see above); the stop is [`coordinator_turn_limit`](#nudges), and the two are deliberately separate so a legal slow action is not interrupted while a runaway loop is: past the limit the ticker stops a turn whose screen has not changed for ten minutes or whose same command (whole line, or a wait's family) came back three times inside three minutes, and stops nothing else. `hp thread audit` never stops anything — it is read only — so a person who wants to know why a turn ended looks in `.ticker.log`, where the line names the judgement, or at the `This pane:` line, which once the turn is past its limit says that a turn is stopped for standing still, not for being long.
- **Merged pull requests and auto-resolve** clean up the same way.
- **Sweep** lists and removes worktrees on `hp/<project>/` branches with no open thread, branches of resolved threads whose pull request merged, tabs of resolved threads, working folders of tab threads resolved longer than `auto_resolve_days` ago, Spaces nothing is left in (see [`thread-space.md`](thread-space.md) §5), and handled inbox items older than 30 days. `doctor` shows the same list. Sweep covers local repositories.
- **A project has two states: in use, or deleted.** There is no paused or archived flag any more (`hp pause`, `hp resume`, `hp archive` and `hp unarchive` are gone, and so is the `status` key in `.state/project.json`). Not needing a project for a while is a closed Space and no coordinator: close the Space the app shows, and nothing runs there — the ticker ticks every project in the root, it simply finds no coordinator. `hp overview` with no project named lists only the projects in use (a live coordinator, or a thread that is open or starting) and `hp overview --all` lists them all. Working on it again is `hp open <slug>`, which builds the Space and starts the coordinator, exactly as it does for a project that was never opened — with the conversation it had, because the coordinator's session id is in its record (pi is the harness whose CLI takes an id from `hp`; see `open` above). A project that is really finished is `hp delete <slug>`: the folder moves to `.trash/`, worktrees, branches and pull requests are left alone and listed, and `--force` is needed only while panes of it are alive.
- **Delete** moves the folder to `.trash/`.

## Laptop-closed operation

Install herdr-core and hp on an always-on machine, keep the projects root there and open the project there: its ticker runs on that machine. From a laptop, `ssh` to it and attach with `hc attach`, or install the app there. Nothing is copied between the two; the project lives where the ticker runs.

## Development

```bash
cargo test                       # unit tests and scenarios against a scripted fake runner
scripts/dev-hp <subcommand>      # the binary against <repo>/.dev-root; pass --session hp-dev to open/doctor
HOME=<scratch> XDG_CONFIG_HOME=<scratch> ...  # a whole scratch config dir
```

Never develop against your default session, `~/.herdr-projects` or your real `config.toml`: `doctor --fix` writes the binary's own link, priming files and the skill link for the harnesses it finds, and it does so for the binary and root it runs as. [`history/herdr-notes-herdr1.md`](history/herdr-notes-herdr1.md) records what was verified about Herdr 1, and [`history/manual-test-herdr1.md`](history/manual-test-herdr1.md) lists its acceptance checks, including the visual ones only a person can confirm (both indexed in [`history/README.md`](history/README.md)).
