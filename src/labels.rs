//! How a project's threads read: the words of a group, a row's one-line
//! display, and the labels (`hc label`) that carry them. Herdr 1 drew these
//! into its sidebar and tab bar; herdr-core draws nothing, so the same strings
//! are what `overview`, `list` and the digest print, and the rest are pane
//! labels. This module was `sidebar.rs` until t-0039: nothing here draws a
//! sidebar any more, only labels.

use crate::core::Core;
use crate::project::Project;
use crate::thread::{Group, Live, Thread};

/// Minutes without a self-report after which a working row says "Nm quiet".
pub const QUIET_SECS: i64 = 300;
/// The token every report writes naming the project a pane belongs to. It is
/// what tells one project's lanes from another's (`lanes::resolve`).
pub const PROJECT_TOKEN: &str = "hp_project";
pub(crate) const DISPLAY_TOKEN: &str = "hp_display";

/// The `hp_role` value a coordinator's own pane carries (t-0225). A fresh tab
/// shows a clean title (an arbitrary word), which no pattern can tell from a
/// person's tab — so `open` marks the pane itself, the same way a `hp shell`
/// tab says `hp_role = shell`, and `spaces::coordinator_pane` reads it to keep
/// a Space from being judged empty in the seconds before the record lands.
/// The ticker rewrites it on every coordinator pane (`report_pane`), so panes
/// opened before t-0225 claim it too within one tick.
pub const COORDINATOR_ROLE: &str = "coordinator";

/// Identifies a thread's shell while it is waiting for the agent to start.
pub(crate) const THREAD_ROLE: &str = "thread";

/// Marks `pane` as a coordinator's (`hp_role = coordinator`). Called by `open`
/// inside the project lock, between the tab's creation and the record write —
/// the window [`crate::spaces::coordinator_pane`] covers. A failure is left to
/// the ticker's next report to heal; it is never worth failing `open` for.
pub fn claim_coordinator_role(herdr: &Core, pane: &str) {
    if pane.is_empty() {
        return;
    }
    let _ = herdr.set_labels(pane, &[(crate::core::L_ROLE.into(), COORDINATOR_ROLE.into())]);
}

/// The short word of a group, as the digest prints it.
pub fn word(group: Group) -> &'static str {
    match group {
        Group::WaitingOnYou => "needs you",
        Group::ReadyForReview => "review",
        Group::Working => "working",
        Group::Landing => "landing",
        Group::Queued => "queued",
        Group::Idle => "idle",
        Group::Resolved => "resolved",
    }
}

/// Groups that need the user.
pub fn needs_you(group: Group) -> bool {
    matches!(group, Group::WaitingOnYou | Group::ReadyForReview)
}

fn pr_number(url: &str) -> Option<&str> {
    url.rsplit('/').next().filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Line 3 of a thread row: the group word and one fact.
pub fn state_line(group: Group, thread: &Thread, live: &Live, now: jiff::Timestamp) -> String {
    let activity = live.self_report.as_ref().map(|r| r.activity.trim()).filter(|a| !a.is_empty());
    let pr = pr_number(&thread.pr).map(|n| format!("PR #{n}"));
    let fact = match group {
        Group::WaitingOnYou if live.queued_blocked.is_some() => live.queued_blocked.clone(),
        Group::WaitingOnYou if !live.pane_exists => Some("pane closed".to_string()),
        Group::WaitingOnYou if thread.status == crate::thread::Status::Failed => Some("failed".to_string()),
        Group::WaitingOnYou if let Some(reason) = &live.quota_block => Some(format!("blocked: {reason}")),
        Group::WaitingOnYou if live.agent_state.as_deref() == Some("blocked") => Some("blocked".to_string()),
        Group::WaitingOnYou if live.agent_state.as_deref() == Some("error") => {
            let msg = live.agent_status_msg.trim();
            if msg.is_empty() { Some("error".to_string()) } else { Some(format!("error: {msg}")) }
        }
        Group::WaitingOnYou => activity.map(str::to_string),
        Group::ReadyForReview | Group::Landing => pr.or_else(|| Some("report".into())),
        Group::Working => match (&live.self_report, activity) {
            (_, Some(activity)) if live.report_age_secs < QUIET_SECS => Some(activity.to_string()),
            _ => {
                let since = match &live.self_report {
                    Some(record) => live.report_age_secs.max(now.as_second() - record.reported_at),
                    None => crate::thread::seconds_since(&thread.last_state_change, now),
                };
                (since >= QUIET_SECS && !thread.prompt_pending).then(|| format!("{}m quiet", since / 60))
            }
        },
        Group::Queued => (!thread.after.is_empty()).then(|| format!("after {}", thread.after.join(", "))),
        Group::Idle | Group::Resolved => None,
    };
    match fact {
        Some(fact) => format!("{} · {fact}", word(group)),
        None => word(group).to_string(),
    }
}

/// A thread's tab name: the id alone. The app shows a row as `<tab> <Space>`,
/// so the title belongs to the record (and to `hp_display`), and the tab says
/// which thread it is, without repeating the title.
pub fn thread_tab_label(id: &str) -> String {
    id.to_string()
}

/// What every thread Space of a project is called after: ` Threads`.
pub const THREADS_SUFFIX: &str = " Threads";

/// A project's thread Space: `<display name> Threads`, the one Space every
/// thread of the project runs in (`docs/thread-space.md`). The display name is
/// the project's (`project::display_name`), the same string its home Space
/// carries, so the two Spaces of a project read as a pair.
///
/// Not tightened by [`tight_cjk`]: the suffix is a Latin word, and dropping the
/// space beside a Chinese name would glue them (`法律事务所Threads`). A thread's
/// **title** is still tightened, in `hp_display` and in the record.
pub fn threads_space_label(display_name: &str) -> String {
    format!("{}{THREADS_SUFFIX}", display_name.trim())
}

/// Whether `label` is a project's thread Space label, whatever display name it
/// was made with: a display name that changed (or has not reached the Space
/// yet) must not make `hp` open a second one.
pub fn is_threads_space_label(label: &str) -> bool {
    label.ends_with(THREADS_SUFFIX)
}

/// Whether `label` names a thread's own Space under the old rule — a Space per
/// thread, labelled with the thread's title. Only the migration reads this: such
/// a Space is left for `spaces::empty` to close, never reused for new placement.
pub fn thread_space_matches(label: &str, title: &str) -> bool {
    !title.is_empty() && (label == tight_cjk(title) || label == title)
}

/// The Han ideographs: what [`tight_cjk`] reads as Chinese. Kana, Hangul and CJK
/// punctuation are deliberately outside, so only an ideograph beside a space
/// makes that space wrong.
fn is_han(c: char) -> bool {
    matches!(c as u32, 0x3007 | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F | 0x30000..=0x323AF)
}

/// Drops a space that touches a Chinese character, so a title reads
/// `今天1月abc课程` instead of `今天 1 月 abc 课程`; a space between two Latin
/// words stays, and nothing else changes (no space is added, punctuation and
/// case are kept). Both sides are checked, so `tab 用 id` tightens to
/// `tab用id`, and a run of spaces is dropped as a whole.
pub fn tight_cjk(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != ' ' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
        let before = start.checked_sub(1).map(|j| chars[j]).filter(|c| is_han(*c));
        let after = chars.get(i).copied().filter(|c| is_han(*c));
        if before.is_none() && after.is_none() {
            out.extend(std::iter::repeat_n(' ', i - start));
        }
    }
    out
}

/// The N of an automatic lane handle (`coordinator<N>`), or `None` for a name
/// the user chose: digits only, so `coordinator`, `coordinator2x` and `fixbug`
/// never count as automatic.
pub fn auto_lane_number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("coordinator")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whether `name` is an automatic lane handle (`coordinator<N>`).
pub fn is_auto_lane_name(name: &str) -> bool {
    auto_lane_number(name).is_some()
}

/// A coordinator's tab name for one lane: the **lane handle alone** (t-0235,
/// t-0339) — the short word that names the line of work, never the project's
/// display name (the user's call: `c-1` is titled `c-1`, and two projects'
/// default tabs may read the same; the tab icon, drawn from the lead pane's
/// program, tells them apart):
/// - a lane whose label or name a person chose (`fixbug`): that word;
/// - the default lane, an automatic lane (`coordinator<N>`), or a pre-lane
///   project (`None`): the lane id (`c-1`, `c-2`, ...).
///
/// The default lane's label is the project's display name (seeded by
/// `Registry::from_coordinator`, follows every `hp rename`) — exactly what the
/// tab drops — so it is never read.
pub fn coordinator_tab_label_for_lane(lane: Option<&crate::lanes::Lane>) -> String {
    let Some(lane) = lane else {
        return crate::lanes::FALLBACK_ID.to_string();
    };
    let id = lane.id.trim();
    let id = if id.is_empty() { crate::lanes::FALLBACK_ID } else { id };
    let name = lane.name.trim();
    // The default lane reads as its id: its label is the project's display
    // name, and the project name is what the tab no longer carries.
    if name == crate::lanes::DEFAULT_NAME || id == crate::lanes::FALLBACK_ID {
        return id.to_string();
    }
    // A word a person chose: label first (`hp lane rename`), else the name.
    let human = |word: &str| {
        let word = word.trim();
        !word.is_empty() && word != crate::lanes::DEFAULT_NAME && word != id && !is_auto_lane_name(word)
    };
    if human(&lane.label) {
        return lane.label.trim().to_string();
    }
    if human(name) {
        return name.to_string();
    }
    // Automatic (`coordinator<N>`) and nameless lanes read as their lane id
    // (`c-2`, `c-3`, ...), matching the default lane (`c-1`).
    id.to_string()
}

/// A coordinator's tab name for `project` and an optional lane id:
/// - pre-lane project (no `lanes.json`): the default lane's id (`c-1`);
/// - `lane_id` present and found in `lanes.json`: [`coordinator_tab_label_for_lane`];
/// - `lane_id` present but not in `lanes.json`: `lane_id` itself (honest, and
///   the registry trouble it names is `doctor`'s to report);
/// - `lane_id` absent or empty: the project's default lane.
pub fn coordinator_tab_label(project: &Project, lane_id: Option<&str>) -> String {
    let Some(registry) = crate::lanes::Registry::load(project) else {
        return crate::lanes::FALLBACK_ID.to_string();
    };
    let lane_id = lane_id.map(str::trim).filter(|id| !id.is_empty());
    match lane_id {
        Some(id) => match registry.get(id) {
            Some(lane) => coordinator_tab_label_for_lane(Some(lane)),
            None => id.to_string(),
        },
        None => coordinator_tab_label_for_lane(registry.default_lane()),
    }
}

/// Whether `label` is a **legacy** coordinator tab name — the `coordinator` /
/// `coordinator<N>` names, or the retired t-0140 lane-id formats (`c-1`,
/// `c-2`, `c-3 · fixbug`). Panes created before t-0225 carry these until the
/// ticker renames them; the patterns keep the pre-record protection working
/// for them ([`spaces::empty`]). A tab opened after t-0225 shows a clean title
/// instead (an arbitrary word), so it claims its place through
/// `hp_role = coordinator` ([`COORDINATOR_ROLE`]), written at creation — the
/// same mechanism a `hp shell` tab uses (`hp_role = shell`).
pub fn is_coordinator_tab_label(label: &str) -> bool {
    let label = label.trim();
    if label == "coordinator" || is_auto_lane_name(label) {
        return true;
    }
    let is_lane_id = |s: &str| {
        s.strip_prefix("c-")
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    };
    if is_lane_id(label) {
        return true;
    }
    label.split_once(" · ").is_some_and(|(id, name)| is_lane_id(id) && !name.trim().is_empty())
}

/// Row 1 of a thread, as `hp_display` carries it: its id and its title, one
/// space between (no `·`: a person reads `t-0047 线程命名tab用id`). The title is
/// tightened like the Space (no space beside a Chinese character) so the two
/// names read as one.
pub fn thread_display(thread: &Thread) -> String {
    format!("{} {}", thread.id, tight_cjk(&thread.title))
}

/// A coordinator's row name: the project's name, plus ` · <lane label>` when
/// the project has a lane registry (`docs/lanes.md` §9). The gate is the
/// registry, not the lane count: a project that never wrote `lanes.json` reads
/// as before, and a project with lanes shows them even for one lane — including
/// the default — so two coordinators are never two identical rows.
pub fn coordinator_display(project: &Project, lane: Option<&str>) -> String {
    let name = project.display_name();
    match crate::lanes::display_label(project, lane) {
        Some(label) => format!("{name} · {label}"),
        None => name,
    }
}

/// Reports one pane: its project, its display name and — for a coordinator
/// whose lane the registry names — its lane claim (`docs/lanes.md` §5.1).
/// `lane` is the id to write as `hp_lane`, or `None` for no claim: a thread
/// pane never claims a lane, and a project with no lane registry reports none.
/// `role` is the coordinator's `hp_role` marker ([`COORDINATOR_ROLE`]), the
/// pre-record claim on a fresh tab (`spaces::coordinator_pane`); a thread pane
/// takes `None` and writes none.
pub fn report_pane(herdr: &Core, pane: &str, display: &str, slug: &str, lane: Option<&str>, role: Option<&str>) {
    if pane.is_empty() {
        return;
    }
    let mut pairs: Vec<(String, String)> = vec![
        (PROJECT_TOKEN.into(), slug.to_string()),
        (DISPLAY_TOKEN.into(), display.to_string()),
    ];
    if let Some(lane) = lane.filter(|lane| !lane.is_empty()) {
        pairs.push((crate::lanes::TOKEN.to_string(), lane.to_string()));
    }
    if let Some(role) = role.filter(|role| !role.is_empty()) {
        pairs.push((crate::core::L_ROLE.into(), role.to_string()));
    }
    let _ = herdr.set_labels(pane, &pairs);
}

/// [`report_pane`], skipped when the pane's own labels already say all of it.
///
/// The ticker reports every coordinator and every live thread pane on every
/// tick, and each report was a process even when the labels were already right.
/// `tokens` is what core lists for that pane (`Agent::tokens`, `Pane::tokens`);
/// a pane that is not in the list at all gets the write as before, since a
/// missing pane is not evidence that its labels are right.
pub fn report_pane_unless(herdr: &Core, pane: &str, display: &str, slug: &str, lane: Option<&str>, role: Option<&str>, tokens: Option<&std::collections::BTreeMap<String, String>>) {
    let Some(tokens) = tokens else {
        return report_pane(herdr, pane, display, slug, lane, role);
    };
    let says = |key: &str, value: &str| tokens.get(key).is_some_and(|current| current == value);
    let same = says(PROJECT_TOKEN, slug)
        && says(DISPLAY_TOKEN, display)
        // A lane only matters when it is claimed: `report_pane` never clears one.
        && lane.is_none_or(|lane| says(crate::lanes::TOKEN, lane))
        && role.is_none_or(|role| says(crate::core::L_ROLE, role));
    if same {
        return;
    }
    report_pane(herdr, pane, display, slug, lane, role);
}

/// Clears every label this binary set on a pane: its project, display name,
/// lane claim and coordinator role.
pub fn clear_pane(herdr: &Core, pane: &str) {
    if pane.is_empty() {
        return;
    }
    let _ = herdr.clear_labels(pane, &[PROJECT_TOKEN, DISPLAY_TOKEN, crate::lanes::TOKEN, crate::core::L_ROLE]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_threads_three_names_say_the_id_once_and_the_title_once() {
        let thread = Thread { id: "t-0047".into(), title: "线程命名 tab 用 id".into(), ..Thread::default() };
        assert_eq!(thread_tab_label(&thread.id), "t-0047", "the tab is the id alone");
        assert_eq!(threads_space_label("Herdr Projects"), "Herdr Projects Threads", "the Space is the project's, not the thread's");
        assert_eq!(thread_display(&thread), "t-0047 线程命名tab用id", "the display is id, one space, the tightened title");
        assert!(!thread_display(&thread).contains('·'), "the separator is a space, never `·`");
        assert_eq!(threads_space_label("法律事务所"), "法律事务所 Threads", "the Latin suffix keeps its space: it is not Chinese text");
        assert!(is_threads_space_label("Law Office Threads"), "a Space made under another display name is still one");
        assert!(is_threads_space_label("法律事务所 Threads"));
        assert!(!is_threads_space_label("线程命名tab用id"), "a thread's own Space under the old rule is not one");
        assert!(!is_threads_space_label("Herdr Projects"), "nor is the project's home Space");
    }

    #[test]
    fn a_space_beside_a_chinese_character_goes_and_other_spaces_stay() {
        assert_eq!(tight_cjk("今天 1 月 abc 课程"), "今天1月abc课程");
        let thread = Thread { id: "t-0052".into(), title: "今天 1 月 abc 课程".into(), ..Thread::default() };
        assert_eq!(thread_display(&thread), "t-0052 今天1月abc课程", "and so is hp_display");
        assert_eq!(tight_cjk("hello world"), "hello world", "two Latin words keep their space");
        assert_eq!(tight_cjk("tab 用 id"), "tab用id", "either side is enough to drop the space");
        assert_eq!(tight_cjk("修复：abc，def。"), "修复：abc，def。", "Chinese punctuation is kept as it is");
        assert_eq!(tight_cjk("a  中文"), "a中文", "a run of spaces is dropped as a whole");
        assert_eq!(tight_cjk(""), "", "an empty title is not an error");
        assert_eq!(tight_cjk("   "), "   ", "a title of spaces only is left alone and does not panic");
        assert_eq!(tight_cjk(" 中文 "), "中文", "every space beside Chinese goes, before or after");
        assert_eq!(tight_cjk("テスト サンプル"), "テスト サンプル", "kana is not Han, so its space stays");
        assert!(thread_space_matches("今天1月", "今天 1 月"), "a Space made before the rule still matches");
        assert!(thread_space_matches("今天 1 月", "今天 1 月"), "the title as written matches too");
        assert!(!thread_space_matches("别的标题", "今天 1 月"), "another title does not");
    }

    #[test]
    fn a_coordinators_row_still_reads_project_dot_lane() {
        // The thread rework left the coordinator's names alone: its row is the
        // project's display name, joined to a lane label with ` · `.
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(&root.path().join("root"), "demo", vec![]).unwrap();
        assert_eq!(coordinator_display(&project, None), "Demo", "a project with no lane registry reads as before");
    }

    #[test]
    fn coordinator_tab_labels_follow_lane_id_and_custom_name_rules() {
        let lane = |id: &str, name: &str| crate::lanes::Lane {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        };

        // The tab title is the lane handle alone (t-0235, t-0339): the default
        // and automatic lanes read as their id (`c-1`, `c-2`, ...), and a lane
        // a person named reads as that word — never the project's display name.
        assert_eq!(coordinator_tab_label_for_lane(None), "c-1");
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane("c-1", "default"))), "c-1", "the default lane reads as its id, not the project name");
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane("c-2", "coordinator2"))), "c-2", "an extra automatic lane reads as its id, matching c-1");
        assert_eq!(
            coordinator_tab_label_for_lane(Some(&crate::lanes::Lane { id: "c-2".into(), name: "coordinator2".into(), label: "coordinator2".into(), ..Default::default() })),
            "c-2",
            "an automatic lane whose label is also coordinator<N> reads as its id"
        );
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane("c-4", "coordinator12"))), "c-4");
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane("c-2", ""))), "c-2", "a nameless lane falls back to its id");
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane("c-2", "c-2"))), "c-2");
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane("c-3", "fixbug"))), "fixbug");
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane("c-5", "coordinator2x"))), "coordinator2x");
        let labeled = crate::lanes::Lane { id: "c-6".into(), name: "fix".into(), label: "Fix Line".into(), ..Default::default() };
        assert_eq!(coordinator_tab_label_for_lane(Some(&labeled)), "Fix Line", "the label wins over the name");
        let renamed_auto = crate::lanes::Lane { id: "c-2".into(), name: "coordinator2".into(), label: "Fix Line".into(), ..Default::default() };
        assert_eq!(coordinator_tab_label_for_lane(Some(&renamed_auto)), "Fix Line", "a renamed automatic lane keeps its custom label");

        // Pre-lane project (no lanes.json) reads as the default lane's id.
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(&root.path().join("root"), "demo", vec![]).unwrap();
        assert_eq!(coordinator_tab_label(&project, None), "c-1");
        assert_eq!(coordinator_tab_label(&project, Some("c-1")), "c-1");

        // Project with lanes.json resolves default, auto-numbered, and custom lanes.
        crate::lanes::Registry {
            lanes: vec![
                lane("c-1", "default"),
                lane("c-2", "coordinator2"),
                lane("c-3", "fixbug"),
            ],
            default: "c-1".into(),
            next: 4,
        }
        .save(&project)
        .unwrap();
        assert_eq!(coordinator_tab_label(&project, None), "c-1");
        assert_eq!(coordinator_tab_label(&project, Some("c-1")), "c-1");
        assert_eq!(coordinator_tab_label(&project, Some("c-2")), "c-2");
        assert_eq!(coordinator_tab_label(&project, Some("c-3")), "fixbug");
        assert_eq!(coordinator_tab_label(&project, Some("c-9")), "c-9", "an id no lane owns is shown as it is");

        // Legacy tab labels (pre-t-0225 formats) stay recognized; a clean
        // title claims its place through `hp_role` instead.
        for valid in ["c-1", "c-2", "c-3 · fixbug", "coordinator", "coordinator2"] {
            assert!(is_coordinator_tab_label(valid), "expected coordinator tab label: {valid}");
        }
        for invalid in ["", "t-0001", "bash", "1", "c-", "c-1 · ", "c-abc", "coordinator2x"] {
            assert!(!is_coordinator_tab_label(invalid), "expected non-coordinator tab label: {invalid}");
        }
    }

    #[test]
    fn a_coordinator_tab_title_is_the_lane_handle_never_the_project_name() {
        // t-0235: the default lane's tab says `c-1` even though its label (and
        // the project's display name) say `Demo`; the two projects that both
        // run a `c-1` read the same on purpose, and the icons tell them apart.
        let lane = crate::lanes::Lane { id: "c-1".into(), name: "default".into(), label: "Demo".into(), ..Default::default() };
        assert_eq!(coordinator_tab_label_for_lane(Some(&lane)), "c-1");
        let root = tempfile::tempdir().unwrap();
        let project = crate::project::create(&root.path().join("root"), "demo", vec![]).unwrap();
        assert_eq!(project.display_name(), "Demo");
        crate::lanes::Registry {
            lanes: vec![lane, crate::lanes::Lane { id: "c-2".into(), name: "coordinator2".into(), ..Default::default() }],
            default: "c-1".into(),
            next: 3,
        }
        .save(&project)
        .unwrap();
        for lane_id in [None, Some("c-1"), Some("c-2")] {
            let title = coordinator_tab_label(&project, lane_id);
            assert_ne!(title, "Demo", "the project name is never the tab title (lane {lane_id:?})");
            assert!(!title.contains("Demo"), "the project name leaks into `{title}`");
        }
    }

    #[test]
    fn state_line_shows_agent_error_and_status_msg() {
        let now: jiff::Timestamp = "2026-12-01T12:00:00Z".parse().unwrap();
        let thread = Thread { id: "t-0125".into(), ..Thread::default() };
        let with_msg = Live {
            pane_exists: true,
            agent_state: Some("error".into()),
            agent_status_msg: "FAILED_PRECONDITION (code 400)".into(),
            ..Live::default()
        };
        assert_eq!(state_line(Group::WaitingOnYou, &thread, &with_msg, now), "needs you · error: FAILED_PRECONDITION (code 400)");
        let bare = Live { pane_exists: true, agent_state: Some("error".into()), ..Live::default() };
        assert_eq!(state_line(Group::WaitingOnYou, &thread, &bare, now), "needs you · error");

        let blocked = Live {
            pane_exists: false,
            queued_blocked: Some("upstream t-0001 abandoned".into()),
            ..Live::default()
        };
        assert_eq!(state_line(Group::WaitingOnYou, &thread, &blocked, now), "needs you · upstream t-0001 abandoned");
    }
}
