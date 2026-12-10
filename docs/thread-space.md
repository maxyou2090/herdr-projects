# The project's thread Space

A project keeps **two** Spaces in herdr: its own (`<display name>`, holding the
`coordinator` tab) and one for all of its threads (`<display name> Threads`,
holding one `t-00xx` tab per thread). No thread has a Space of its own.

This page is the reference for that rule: where a thread's tab goes, what the
Space is called, how it is found again, when it is closed, and what would break
if any one of those were done the obvious way. It was implemented in t-0062
(`src/threads.rs`, `src/core.rs`, `src/spaces.rs`, `src/labels.rs`); the second
step — dissolving the `tab`/`home` kinds into one `local` — is in §9.

## 1. Why

Before this, each thread opened a Space of its own and that Space was named after
the thread — a long Chinese sentence for most of this project's threads. The
sidebar was therefore a flat list of unrelated long titles, one per thread, and
the project's own Space was one line among them.

herdr is two levels deep on purpose: a Space holds tabs. The coordinator already
uses that shape (one project Space, a `coordinator` tab). Threads use it the same
way now:

```
Spaces                                  tabs
├─ Herdr Projects                        coordinator
├─ Herdr Projects Threads                t-0058
│                                        t-0059
│                                        t-0060  …
├─ Law Office                            coordinator
└─ Law Office Threads                    t-0304
                                         t-0305
```

The thread's title still exists — in the record, in `hp_display` (the pane label
and every row `hp list`, `hp overview` and `hp context` print), in the brief, in
the branch name — but no longer in a Space name. A thread's tab is its id
(`labels::thread_tab_label`).

**This supersedes the 2026-11-17 decision** that a thread's Space is its title
(`memory/preferences.md`). The user changed it on 2026-11-19: the sidebar was
drowned in parallel long titles, and "project Space → thread Space → thread tab"
is what herdr's two levels are for. `tight_cjk` stays for display strings, not for
Space names (§4).

## 2. Where a thread's tab goes

Every kind lands in the same Space; only the folder and what is cleaned up
afterwards differ.

`--kind` answers one question — **where does the thread work** — and the Space
is the same for all of them. `tab` and `home` used to be two more names for
what `local` is (one with a Space of its own, one a tab of the project's); they
are gone, and both still parse from an old record and from the command line.

| `--kind` | folder (the tab's `cwd`) | Space | tab | `hp_worktree` label |
| --- | --- | --- | --- | --- |
| `worktree` (default with `--repo`) | `~/.herdr/worktrees/<repo>/<branch>`, from `git worktree add` (`core::worktree_add`) | `<display name> Threads` | `t-00xx` | the worktree path |
| `checkout` | the repository's main checkout (`record.repo`) | same | `t-00xx` | none |
| `local` (default without a repo; `tab`/`home` are its old names) | `<root>/<slug>/threads/<id>/` | same | `t-00xx` | none |
| `adopted` | whatever the pane already runs in | unchanged | unchanged | unchanged |

Two things follow:

- **A thread no longer needs the project open.** The old `tab`/`home` placement
  refused with "the project's workspace is not open; run `open <slug>` first".
  That guard is gone: a thread needs a reachable session, not the project's own
  Space (a Space of its own cannot be a twin of anything now). `thread start`
  still refuses when the session cannot be reached at all
  (`threads::require_session`).
- **The project's own Space holds exactly one pane**, the coordinator's. That is
  what `docs/lanes.md` assumes when it treats a lane's home Space as the
  coordinator's, and it is what makes `coordinator::project_workspace` reliable.

## 3. The names

| thing | name | where |
| --- | --- | --- |
| project Space | `<display name>` (`project::home_label`) | `hp_ws_label` on its terminals, the app's `space.rename` |
| thread Space | `<display name> Threads` (`labels::threads_space_label`) | same |
| thread tab | `t-00xx` (`labels::thread_tab_label`) | `hp_tab_label`, the app's `tab.rename` |
| pane (one tab) | `hp-<slug of the tab label>-<6 hex>` | core's terminal name |
| thread row | `t-00xx <tightened title>` (`labels::thread_display`) | `hp_display` |

- **`tight_cjk` is not used for the Space name.** It drops a space that touches a
  Han character, which is right for a title (`今天 1 月 abc 课程` →
  `今天1月abc课程`) and wrong for `法律事务所 Threads` → `法律事务所Threads`. The
  Space name is Latin-suffixed on purpose, so it keeps its space and the display
  names inside it are untouched.
- **Uniqueness.** A project's two Spaces differ by the suffix, so a project
  literally named `X Threads` gives `X Threads` and `X Threads Threads` — no
  collision inside one project. Across projects the labels repeat (`Law Office
  Threads` twice), exactly as they already do for project Spaces: a Space is
  identified by its panes and its id, never by its label alone (§5).
- **A display name that changes** (`hp set <project> name …`, or `rename …
  --name`) is repaired by the ticker: `spaces::sync_threads_label` runs next to
  `sync_home_label` on every slow tick, and `rename` calls it once itself. It
  renames the Space it finds — it never makes a new one — so a rename cannot
  leave a `Demo Threads` behind beside a `Law Office Threads`.
- **`is_threads_space_label`** is `label.ends_with(" Threads")`. That is how the
  Space is recognised while its label is out of date, and it is why the suffix
  is a constant (`labels::THREADS_SUFFIX`) rather than a format string spread
  over three modules.

## 4. How the Space is found, and what must not be mistaken for it

`threads::threads_space(project, workspaces, panes, agents, record)` answers "is
there a thread Space, and which". The question it really answers is **whose** a
Space is: every project has one, all of them are named `<something> Threads`, and
every project's tick asks (`spaces::sync_threads_label`). A Space says it is
this project's in three ways. In this order, first match wins:

1. **a thread record of this project names it** (its `workspace_id`). This is
   what makes a restart land where the thread was, even after the display name
   changed and the label has not caught up yet, and it is what recognises a
   Space the app made before any hp label landed on a terminal of it (§6.5):
   nothing is written on such a Space, so the record is all there is.
2. **the Space carrying today's label, exactly** (`<display name> Threads`) — a
   thread Space nothing records yet (its threads are all resolved and forgotten).
3. **a Space this project's thread panes are in** — a pane carries
   `hp_project=<slug>` (`labels::report_pane`). This is the fallback for a Space
   the app made whose `hp_ws_label` is empty or stale: the panes are what say
   whose it is, and a label change cannot touch them.

`None` means there is none, and the caller creates the first one.

A Space is usable (all of the above require it) only when it is

- **not one of the project's coordinator Spaces** — the recorded
  `workspace_id`, the Space the recorded coordinator pane is in
  (`coordinator::project_workspace`), and every open lane's Space
  (`lanes::open_spaces`). A coordinator pane also carries `hp_project`, so the
  pane rule in 3 would otherwise happily hand the project's own Space to a
  thread;
- **not a Space another project's panes are in** (`hp_project` naming another
  slug). That Space is that project's, whatever a drifted record or a coincident
  name says, and joining it would put this project's tabs in somebody else's
  Space. Panes that carry no `hp_project` — a bare shell somebody opened — say
  nothing either way;
- **not a thread's own Space from before this change** — an old `tab`/`home`/
  `checkout` thread's Space is labelled with the thread's title, an old `worktree`
  thread's with `<title> Threads`, and both are recognised by those labels
  (`labels::thread_space_matches`, `labels::threads_space_label`).

**Never a thread's own Space from before.** Such a Space is labelled with the
thread's title, and a restart must abandon it, not join it: its tab is closed at
resolve, and `spaces::empty` recycles the Space once its panes are gone (§6.4).
The one residue: a thread whose *title* ends in ` Threads` is indistinguishable by
label from a thread Space, so its old Space may be joined once. That is cheap,
one-off, and does not move any work.

**`panes` empty means none were read.** `spaces::sync_threads_label` runs on
every ticker tick and cannot afford a pane listing; it passes `&[]`, and then
only rules 1 and 2 can answer. That is the same judgement, not a second one (§4.2).

#### 4.1 Why "a Space that is one worktree" is not one of the criteria

It was, and that was the bug of 2026-11-19 (t-0072): three worktree threads of
one project started within seconds, and each opened a Space of its own, all three
named `Project Threads`. `Workspace::worktree` means "every pane in this Space
names the same worktree" (§6.4), so a thread Space holding **exactly one**
worktree thread — the state of every project until a second thread joins — reads
as a worktree Space and was refused by every source at once:
`w.worktree.is_none()` sat in the `usable` test. So the first worktree thread's
Space could never be joined, and each thread after it opened its own,
sequentially as well as at once — the lock's second look found nothing either,
because what it re-read was refused for the same reason.

The clause was written when a worktree Space *was* a thread's Space of its own
(herdr 1's `worktree_create`: one Space per worktree thread, labelled
`<title> Threads`). That shape is what the `own_old` label test above recognises
now, and it is the only thing the worktree classification ever distinguished. A
thread Space says whose it is by its record, its name and the panes in it, never
by how many worktrees it happens to hold. `Workspace::worktree` keeps one reader:
`spaces::empty`'s rule that a home Space is never a worktree Space.

**Why the label looked like the suspect and is not.** `core::workspace_create`
and `core::tab_create` start the terminal with `hp_ws_label` in the same
`hc run --label` that makes it, so a Space `hp` made is listed under its name from
the first listing: `workspace_list` adds a Space as it meets its first terminal,
and that terminal already carries the label. Measured on the incident: t-0071 and
t-0072 were started one second apart, **both** Spaces read `Project Threads`, and
t-0071's record already carried its `workspace_id` before t-0072 started. So
neither the label nor the record was late, and no amount of re-checking or
serialising would have joined them. The Space that *can* be listed before any hp
label lands on it is the one the **app** makes (§8, the window makes the Space
and a placeholder tab); that is the case rule 3 is for.

#### 4.2 Why any `… Threads` name is not this project's, and what that costs

`labels::is_threads_space_label` accepts **any** label ending in ` Threads`, and
it has to: a display name that changed leaves the old name on the Space until
`sync_threads_label` renames it, and the Space must still be recognised in
between. But `sync_threads_label` runs for **every** project on **every** tick,
and it reads no panes. A finder whose last source was "a Space whose name ends in
` Threads`" therefore answered, for each project, with whichever of the ten
projects' thread Spaces it met first, and each project renamed that one Space to
its own name. Measured on 2026-11-20, one Space taking turns (`hc get` on a pane
in it, tick after tick):

```
Project Threads → Web Tpl Threads → My Net Threads → Little World Threads
```

That is the cross-project bug of #57 (reverted), and it is worse than the Spaces
it was meant to save. So a **name** binds a Space to a project only when it is
that project's name exactly (rule 2); a name ending in ` Threads` is enough only
together with a record of this project naming that Space (rule 1), which is the
one statement that cannot be made about somebody else's Space by accident.

What `sync_threads_label` can therefore do without panes:

- rename the Space a record of this project names, whatever it is called
  (`… Threads`, or nothing) — this is how a display-name change reaches the
  Space, and how an app-made Space gets a name;
- rename a Space already wearing today's exact name — nothing to do, then;
- **not** recognise a Space that only the panes prove (rule 3), because it does
  not read them. A project whose thread Space wears a name that is neither
  today's nor a name a record points at keeps the name it has until a thread is
  placed there again; `place` does read panes, and renames nothing, so this is a
  cosmetic gap of one Space, never a second Space.

There is deliberately **no second, laxer look** after `threads_space` in
`sync_threads_label`: a fallback that accepted "any `… Threads`" is exactly the
code that renamed other projects' Spaces
(`threads::tests::a_projects_label_sync_never_renames_another_projects_thread_space`),
and the two would drift apart again.

The same shape is prevented on the placement side by rule "not a Space another
project's panes are in": a thread of project A never gets a tab in project B's
Space, even when B's Space carries a name that looks like a thread Space.

**The one residue, and how it ends.** A record that already names *another*
project's thread Space — only a build of #57 could have written one, by placing a
thread there — is still trusted by rule 1, because a record is the statement a
display-name change is read from. Two such projects would then rename that one
Space to each other's name, tick after tick, until the drifted thread is placed
again: `place` does read panes, `foreign` refuses that Space, and the new
placement writes the record onto a Space of its own, after which neither project
claims the other's. So the residue is one pair of names flapping until that
thread's next `thread restart` (or `resolve`), never a new one — no placement can
write a record into another project's Space any more.

**Why not "just create it when it is missing".** Because the failure is silent
and compounding: every judgement call that misses opens one more Space per
thread, which is the situation this change exists to end, with the added
confusion that the Spaces now share one name. So the order above prefers
*anything* recorded over the label, and the label over creation. There is
deliberately no "renamed project → new Space" path.

## 5. Lifecycle

**Create.** `threads::place_thread` takes the project lock, and under it looks
for the Space (`threads::place`) and only then calls `core::workspace_create`
with the thread's own folder and its `t-00xx` tab — or `core::tab_create` into
the Space it found — and writes the record that names the pane. The lock covers
all three, and it is the same one `spaces::close_empty` takes, which is what
makes a placement and a recycle mutually exclusive (§6.2). It is also what stops
two threads started at the same moment from opening two Spaces: the first one's
record is written before the second looks. The Space's own folder is the first
thread's folder; every later tab carries its own `cwd`, so the Space's folder
means nothing after the first thread (it is not used by any code).

**Reuse (restart).** `thread restart` with a dead pane goes through
`place_tab`/`place` again, which finds the Space by rule 1 above — the record's
own id — so a restart never opens a second Space. A *worktree* restart places
the tab only (`core::worktree_add` is not called; the folder is already there)
and re-marks `hp_worktree` on the new pane.

**Close (one thread).** `threads::clean` closes the thread's tab
(`threads::close_place`) under the project lock, and the Space only when that
tab was **its last pane**: `others == 0` is counted over the pane list taken
before the close. Resolving one of three threads in a Space therefore closes one
tab and nothing else.

**Recycle (backstop).** `spaces::empty` reports the thread Space only when

- it still has at least one pane, every one of them is in it (`own_panes.len() ==
  space.pane_count`, so a hidden pane is never missed),
- no pane of a **live** thread of any project is in it — and a pane is a live
  thread's when a record names it (`pane_id`, `tab_id`) **or** the pane says so
  itself (`hp_tab_label` is that thread's tab, `labels::thread_tab_label`),
- no agent is in it, it is not focused (unless `include_focused`, which only
  `sweep` passes), and every pane is an idle shell.

That covers what the close path cannot: an app placeholder shell, or a shell a
person opened there. It never looks at the label — a Space whose label stopped
matching something is still somebody's.

**What it can and cannot promise.** "It never closes a Space with a live thread
in it" is a claim about two things working together, and it is worth stating as
the two it is:

- **the lock** — `spaces::close_empty` holds `project.lock()` from the first
  listing to the last close, and every placement holds it from its Space lookup
  to its record (`threads::place_thread`, `threads::close_place` for the resolve
  side). A tick therefore never acts on a snapshot that a placement has since
  invalidated, and a placement never lands in a Space a tick is about to close.
- **the pane's own claim** — with the lock, the remaining window is a placement
  that dies between `tab_create` and the record write, or a placement from
  another machine sharing one core session. Such a pane carries
  `hp_tab_label = t-00xx`, which is what makes its Space in use; before
  2026-11-20 it was indistinguishable from a leftover shell and was collected.

A record is one of the three pieces of evidence then, not the condition: the
listing order in `spaces::empty` (records **after** the three core lists) comes
from the same rule.

**The coordinator's Space is the same Space.** `open` makes the project's home
Space and its `coordinator` tab, names them, and writes `coordinator.json` and
the lane instance only after — so for a moment that Space is a plain home Space
with one `coordinator` tab and no record, exactly the shape the orphan-home rule
closes. Two things say it is somebody's, and both are needed:

- **the lock** — `open` holds `project.lock()` from that Space being made and
  named to the record and the lane instance that name it, the lock
  `spaces::close_empty` holds from its listings to its closes (2026-11-21;
  writes inside that section go through the `*_locked` forms of
  `project::update_coordinator` and `lanes::sync_instance`);
- **the pane's own claim** — a pane marked `hp_role = coordinator` (written by
  `open` at tab creation, t-0225), or — for panes opened before that role
  existed — one whose `hp_tab_label` is a legacy coordinator tab name
  (`coordinator`, `c-1`, `c-3 · fixbug`), and whose project and lane
  (`hp_project`, `hp_lane`) are still open makes its Space in use, which is
  what covers an `open` that dies between `tab_create` and its record. The
  role carries the claim now because a tab title is a lane handle word the
  project chose (`c-1`, `fixbug`) — no pattern could tell it from a person's
  tab (a default lane's `c-1` does match the legacy `c-N` shape, and that
  overlap only strengthens the claim, never weakens it). A
  lane that has been closed protects nothing, and neither does a `coordinator`
  tab of another project.

Without the first, a tick read the listings while the new Space was 2.8 seconds
old and closed it under the coordinator being started (my-net, 2026-11-21).

**Forget.** `spaces::forget` clears the `workspace_id` of every unresolved
thread naming the closed Space, so the next placement creates a new one instead
of writing into an id nothing lists.

**A Space with no panes is invisible.** `Core::workspace_list` derives Spaces
from terminals, so a Space whose last pane is gone is not listed at all: the
recycle sweep cannot see it, and `Core::workspace_close` on it is a no-op.
Closing it therefore happens where the last pane is closed
(`threads::close_place`), not in a sweep. In practice a headless Space vanishes
on its own; one the app draws is closed by the app when its last tab goes, and
the `workspace_close` we attempt is harmless.

## 6. The parts that would break if done the obvious way

### 6.1 `Core::worktree_remove` is keyed on a pane, never on a Space

`core::worktree_remove(pane)` reads the worktree path off **that pane's**
`hp_worktree` label and runs `git worktree remove` on it. It used to take a Space
and use "the first terminal in it", which is exactly right while a Space holds
one worktree and a data-loss bug the moment two do: resolving thread B would
remove thread A's folder. This is the one change here that can destroy work, so
it is tested on its own, with real git (`threads::tests::
a_worktree_removal_in_a_shared_space_takes_that_worktree_and_no_other`: two
worktrees of one repo, two panes in one Space, the **second** one resolved).

Same reasoning in two other places:

- `threads::worktree_pane(record, panes)` finds the pane by its `hp_worktree`
  label first, and only then by the recorded pane id + folder. A pane that
  happens to `cd` into the worktree does not count, and neither does another
  thread's pane in the same Space.
- `sweep` finds an orphan worktree's pane by the label as well, and its
  `Orphan::Workspace` (which used to *close a Space* for a resolved thread) is
  now `Orphan::Pane`, which closes that one pane. Closing a Space there would
  have taken every other thread down with it.

### 6.2 `spaces::empty` judges the shared Space by panes, not by its label

See §5. The old rule was "a plain Space labelled with a thread's title, with no
agent and only idle shells" — the thread-Space rule above never consults a
title, and the "in use" test had to change with it: a shared Space is named by
*every* open thread's `workspace_id`, so "is a record naming it" is always true
and must not be the test. It is the **panes** that decide.

**The 2026-11-20 incident is why the panes have to answer twice.** In law,
`thread start` created the thread Space and its tab at 23:31:42.8 and, 1.3
seconds later, a tick's `spaces::empty` closed that Space and killed the pane:
the tick had read the thread records at ~41s, before the placement, judged the
Space on that listing, and closed it after the placement had filled it. Two
things were wrong, and both are fixed:

- the listing and the close were not one step (no lock), so a placement could
  land in between — now `spaces::close_empty` holds `project.lock()`, and the
  placement that fills the Space holds it too;
- the judgement only knew about panes a **record** named, so a pane placed a
  moment ago and not yet recorded looked exactly like a leftover idle shell —
  now the pane's own `hp_role = coordinator` (or, for panes opened before
  t-0225, its legacy `hp_tab_label`) is evidence as well, which is the only
  evidence left when `hp` dies mid-placement.

The cost is held time: three core listings (`workspace_list`, `pane_list`,
`agent_list`, ~0.2s each on this machine) plus any close, all under the lock, so
a `thread start` in the same project can wait that long for its turn, and the
sweep waits for places that are running. No timeout was added: a shorter lock is
only possible by reading less, not by giving up the mutual exclusion.

`hp sweep` is the third caller. It lists its orphans once and removes them after
a person confirms, which can be minutes later, so its Space removal goes through
`spaces::close_one` — the same judgement again, under the same lock — rather
than closing the id it listed.

### 6.3 Reuse cannot be "the Space's label is the thread's title"

That check is gone from the placement (`thread::recorded_own_space` was deleted).
Reuse now asks three questions instead — is the recorded id still listed, is it
not the project's Space, does it hold another project's panes — plus "is it a
thread Space", answered by the record, the exact name and the panes. A restart
after a display name change therefore still reuses (rule 1 of §4), and a restart
in a project whose label is `Demo Threads`, `hpc`'s earlier name, still reuses.

### 6.4 A Space is a worktree Space only when all of its panes agree

`Core::workspace_list` used to mark a Space as a worktree Space when **any**
terminal in it carried `hp_worktree`. With threads sharing one Space, that made
the thread Space a worktree Space — with the path picked from whichever pane was
listed first — and the orphan-home rule and the thread-Space rule each draw a
different wrong conclusion from that. It now marks a Space only when **every**
terminal names the same worktree, and `Workspace::worktree` is simply that path
(`Option<String>`). A Space of one worktree (the old shape) is unchanged.

(Related, and gone with step 2: `spaces::primary` looked for herdr 1's
"repository Space" grouping — a Space with `worktree.is_linked_worktree` false.
Nothing in the herdr-core port ever set that flag, so the repository-Space rule
never fired; it and `Thread::repo_workspace` are deleted, not ported. §9.)

### 6.5 `tab_create` on an app Space must write the Space's name too

The app branch of `Core::tab_create` used to write `hp_ws`, `hp_tab`,
`hp_tab_label` and `herdr.space`, but not `hp_ws_label`. Since `workspace_list`
takes a Space's label from its terminals, a Space whose first-listed terminal was
made that way read as `""`, the label lookup missed it, and the next thread
opened a second Space. `tab_create` now looks the label up from any terminal of
the Space (and `workspace_list` takes the first *non-empty* label it sees) and
writes it in both branches.

## 7. Red tests

Every rule above has a test that fails if the rule is undone. The list follows
the order of this page:

| what | test |
| --- | --- |
| a new thread lands in the thread Space, its tab is `t-00xx`, never the project's Space (`local`, `checkout`) | `threads::tests::a_new_thread_lands_in_the_project_s_thread_space` |
| a second thread joins it; two Spaces exist in total | `threads::tests::a_second_thread_joins_the_same_space_instead_of_opening_another` |
| a restart reuses it (no Space per restart) | `threads::tests::a_restart_reuses_the_thread_space_rather_than_opening_a_new_one` |
| a resolve closes one tab and leaves the Space, and `spaces::empty` agrees | `threads::tests::a_resolve_closes_the_tab_and_keeps_the_space_the_other_threads_are_in` |
| the Space is closed with its last thread | `threads::tests::the_thread_space_is_closed_only_when_its_last_thread_leaves` |
| a Space holding a tab no record names yet (the 2026-11-20 incident) is not empty, and is once the pane's own `hp_tab_label` is gone | `threads::tests::a_space_holding_a_tab_no_record_names_yet_is_not_empty` |
| the recycle waits for the project lock a placement holds | `threads::tests::closing_empty_spaces_waits_for_a_placement_that_holds_the_lock` |
| `worktree_remove` takes the target worktree only (real git, two panes in one Space) | `threads::tests::a_worktree_removal_in_a_shared_space_takes_that_worktree_and_no_other` |
| a `kind = "tab"` / `"home"` record still parses, starts, and lands in the thread Space | `threads::tests::a_record_from_before_the_change_still_starts_in_the_thread_space` |
| `kind = "tab"` / `"home"` read as `local`, are written as `local`, and `--kind` still takes them | `threads::tests::the_old_kind_names_are_local`, `tests::the_old_kind_names_still_work_and_say_so` |
| `thread show` on a `kind = "home"` / `"tab"` record says `local`, and `context` still sees the thread | `tests::a_record_from_before_the_merge_still_reads_and_says_local` |
| `thread start --help` promises no Space of its own and names the three placements | `tests::thread_start_help_describes_where_a_thread_works_not_a_space_of_its_own` |
| no repo means `local`, and `--repo` alone means `worktree` | `threads::tests::placement_follows_the_request_then_the_repo` |
| a display-name change renames the Space instead of opening a second one | `threads::tests::the_thread_space_follows_the_display_name_instead_of_being_left_behind` |
| the finder's order: record → today's name → panes, and never a home Space, another project's Space or an old own Space | `threads::tests::the_thread_space_is_named_by_the_record_the_label_or_the_panes` |
| a thread Space holding **one** worktree thread is the thread Space (the 2026-11-19 incident: three worktree threads started seconds apart) | `threads::tests::worktree_threads_started_one_after_another_share_one_space` |
| two placements that took their snapshot before either Space existed still end in one Space (the lock's second look) | `threads::tests::two_threads_placed_from_one_snapshot_share_one_space` |
| a thread Space with no name on it is found by its record, joined, and named on the next tick | `threads::tests::a_thread_space_with_no_name_yet_is_found_by_its_record_and_named` |
| one project's `sync_threads_label` never renames another project's thread Space (both a plain one and one that reads as a worktree Space), and its thread is not placed there | `threads::tests::a_projects_label_sync_never_renames_another_projects_thread_space` |
| the finder does not answer with another project's thread Space, with or without panes | `threads::tests::the_finder_does_not_answer_with_another_projects_thread_space` |
| a Space holding two worktrees is not a worktree Space; one alone still is | `fake_hc::tests::a_space_holding_two_worktrees_is_not_a_worktree_space` |
| a tab created in an app Space carries the Space's name | `fake_hc::tests::a_tab_created_in_an_app_space_carries_the_space_s_name` |
| a record naming another project's Space is not trusted; a thread Space is made | `threads::tests::a_thread_record_naming_another_projects_space_is_not_trusted` |
| a legacy `tab` thread's own Space is abandoned, not joined | `threads::tests::a_legacy_tab_thread_s_space_is_left_behind_and_its_tab_joins_the_thread_space` |
| a checkout thread restarts into the thread Space, still on the main checkout | `threads::tests::a_restarted_checkout_thread_joins_the_thread_space_on_the_repository` |

## 8. The app side

- **Many tabs in one Space is the intended shape**, but it is new for the app:
  a Space with ten `t-00xx` tabs has a tab bar the window has to scroll, and the
  sidebar now shows one line per project instead of one per thread. Nothing in
  `hp` can fix a rendering problem there; the rollback is one commit (this one)
  and one `cargo build`, which is why the change is confined to
  `threads_space`/`place`/`close_place`/`worktree_remove`/`workspace_list`/`empty`
  plus one label function.
- **Naming goes through the host that draws it.** A Space the app made (`sp…`)
  is renamed with `terminal space.rename` (`core::name_space`) and its tab with
  `tab.rename`; hp's own labels are written either way, and they are the record.
  A headless Space (`hpw…`) has no app name at all: it appears when the window is
  next opened with that Space in the session.
- **`hp_display`** is unchanged: a thread's pane still says `t-00xx <tightened
  title>`, so `hp list`, `hp overview`, `hp context` and a terminal's own label
  still name the thread. The tab alone says `t-00xx`.
- **The project's Space is not touched** by any of this: `open`, `lane open` and
  `sync_home_label` behave as before.

## 9. What is left

**Step 2 landed with this change: `tab` and `home` are one `local`.** They had
described a difference that no longer existed ("a Space of its own" vs "a tab of
the project's Space"), and `--kind` had stopped deciding anything about the
sidebar at all. Now:

- `Kind` is `Worktree`, `Local`, `Checkout`, `Adopted`. Records serialise the
  kind as `local`.
- `#[serde(alias = "home", alias = "tab")]` on `Local` keeps every record
  written under an old name readable — the record is read on every tick, and a
  value that failed to parse would make the thread unreadable: `thread list`,
  the brief, the ticker and its own restart would all stop seeing it.
- `Kind::parse` still takes `tab` and `home`, maps them to `Local` and says so
  on stderr. Deprecating rather than rejecting is deliberate: a person's habit
  is not worth a refusal, and nothing about the placement differs.
- Every match that said `Kind::Tab | Kind::Home` says `Kind::Local`
  (`place_and_brief`, `place_tab`, `restart_plan`, `threads::clean`, `sweep`,
  `overview`'s place column). `spaces::empty`'s legacy own-Space rule and
  `thread::own_space_id` are gone with the fields that fed them (below).
- `hp thread start --help` says where each kind works and names no Space:
  `worktree` is its own worktree and branch, `checkout` the repository's main
  checkout, `local` a folder of its own under the project's `threads/<id>/`.

Deprecation, not removal, is what the two aliases and the two `parse` arms are
for. They can go in a later release, when no record in any project says `tab` or
`home`; nothing else depends on them.

**Deleted as inert (not ported, not replaced):**

- `spaces::primary` — herdr 1's "repository Space", the Space herdr grouped a
  repository's worktree Spaces under. It looked for a Space whose
  `worktree.is_linked_worktree` was false, and nothing in the herdr-core port
  ever sets it (herdr-core has no worktree grouping), so it never found one.
- `spaces::record`, `Thread::repo_workspace` and the repository-Space rule in
  `spaces::empty` — they existed only to remember and later close that Space.
- `thread::own_space_id`, `Thread::own_workspace` and the legacy own-Space rule
  in `spaces::empty` — they closed a thread's *own* pre-t-0062 Space once its
  panes were gone. Nothing has written `own_workspace` since t-0062, and a Space
  that still holds a thread's panes is closed with its last tab at resolve
  (`close_place`); the rule had nothing left to find.
- `WorkspaceWorktree` — its only readers were the three above; what is left of
  it is `Workspace::worktree: Option<String>`, "this Space *is* this worktree".

**Still true, and not a loose end:** `threads::clean` closes the Space when the
resolved tab was the last pane. If an app refuses that close (`space.close`), the
note says so and the next `spaces::empty` pass (idle shells only) retries it. Not
observed; worth a look on the first real resolve.

## 10. Migration

Nothing is migrated, and nothing needs to be:

- **restart** places the tab in the thread Space (the old Space is not joined:
  §4);
- **resolve** closes the tab, and `close_place` closes the Space when that tab
  was its last pane;
- **nothing** reopens a `threads/*.toml`: a record's `kind` is read, never
  rewritten, so a `.toml` saying `kind = "tab"` or `"home"` keeps saying it and
  keeps working (it reads as `local`; the record is written back as `local` the
  next time anything updates it).

Leaving them alone is cheaper and safer than moving tabs under a person: a
restart is a thing the user asks for, a rewrite of every record in ten projects
is not. A legacy Space — one Space per thread, named after its title — stays
until that thread is resolved: its tab is not joined again (§4), and it goes with
its last pane.

## 11. Where this differs from the first draft of the change

The first draft of this work (t-0062, 2026-11-19) listed five places to touch and
three traps. Five of those six are right in substance and wrong in detail; the
corrections are what §6 is built on.

1. **The worktree path had two entry points, not one.** The draft pointed at
   `worktree_open` for restarts, but creation went through `worktree_create`,
   which also made the Space (`workspace_create` + `hp_worktree`). Both were
   replaced by `worktree_add` (git only) and `worktree_mark` (the label), and the
   tab is placed by the ordinary `place`.
2. **"Recycle the shared Space when no pane is left in it" cannot be a sweep.**
   `Core::workspace_list` derives Spaces from terminals, so a Space with no panes
   is not listed: the sweep cannot see it and `workspace_close` on it is a no-op.
   The close therefore happens in `close_place`, where the last pane is still
   known, and `spaces::empty` is the backstop for leftover shells (§5).
3. **A third trap: the Space's own classification.** `workspace_list` called a
   Space a worktree Space when *any* pane said so, which the shared Space
   inevitably does (§6.4).
4. **A fourth trap: `tab_create` on an app Space dropped the Space's name**
   (§6.5). Without it, the label lookup misses and every thread opens a Space.
5. **Two more places keyed on "the thread's Space":** `sweep`'s worktree pane
   lookup and its `Orphan::Workspace` (§6.1), and the "in use" set inside
   `spaces::empty`, which must count panes rather than records (§6.2).
6. **"When it cannot be found, refuse and tell the user to `open`" is wrong for
   the first thread.** A project with no thread Space has nothing to find, so
   refusing would block every project's first thread. The rule kept from that
   advice is the part that matters: find **before** creating, through the three
   sources (§4), and never create because a label merely looked odd.
7. **A fifth trap, and the worst one (t-0072, 2026-11-19): "not a one-worktree
   Space" as a usability test.** §6.4 made the classification honest, but the
   finder still refused a Space that *is* one worktree — which is what a thread
   Space is whenever it holds a single worktree thread, that is, every project
   until a second thread joins. So no thread after the first could join, and
   each opened a Space of its own, all named `<display name> Threads`. It was
   sequential as well as concurrent, so neither re-checking nor serialising
   `thread start` would have helped: the finder's *criteria* were wrong, not its
   timing (§4.1). The worktree classification now has one reader left,
   `spaces::empty`'s home rule.
8. **A sixth trap, the one that got t-0072 reverted (2026-11-20): "any name
   ending in ` Threads`" as the last source.** Dropping the worktree clause fixed
   §4.1 and made the finder answer with *any* thread Space in the session, which
   for a project with no thread Space of its own is another project's. Every
   project's tick runs `sync_threads_label`, so ten projects took turns renaming
   one Space (§4.2). A Space is bound to a project by a **record of that project**,
   by that project's **exact** name, or by **that project's panes** — never by the
   suffix alone. `sync_threads_label` uses the same judgement and has no laxer
   second look of its own.
