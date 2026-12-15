//! Is an agent's input box empty? Read from the pane's screen (`hc read`), so
//! it works for every harness without hooks: each supported kind has its own
//! anchor for the box, and a known placeholder or a blank row does not count as
//! typed. `Empty` is only claimed when the box is on the screen and provably
//! blank; a box this binary cannot place is `Unknown`, and the ticker's own
//! sends (`steps`, `brief`, `hp-agent`) treat both `Typed` and `Unknown` as
//! "not empty", so a draft is never typed over. `hp thread prompt` is the
//! exception: it is a person's explicit instruction and still types into a
//! screen it cannot read, as before.
//!
//! The screen arrives as **plain text**. `hc --json read <pane>` answers
//! `{"complete":true,"how":"screen","text":"…"}` and that `text` carries no
//! escape sequence at all, so nothing here may depend on how a cell is drawn:
//! dim, reverse video and background colour are decided by the harness and are
//! not in the read. herdr-core's own screen model does keep the attributes
//! (its formatter can print VT, which is how `tests/fixtures/prompt_box/*.ansi`
//! were captured), but `terminal.read` prints the text only; a styled read
//! would be a new core API and a new core release, not something this binary
//! can ask for.
//!
//! So the box is found by glyphs and judged by text: `placeholders` covers the
//! fixed phrase a harness draws in an empty box, [`dashes`] the border that says
//! how wide an opencode box is, and the prompt glyph (`❯`, `›`, `→`, `│ >`) the
//! row that holds the typed text. The one thing styling would have settled is
//! Claude Code's rotating `Try "…"` suggestion, which is read by shape instead.

/// What the input box holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Draft {
    Empty,
    /// Someone typed text that was not submitted.
    Typed,
    /// No input box was found on the screen (a menu or dialog, a scrolled
    /// view, a layout this binary does not know, an unsupported kind), or one
    /// whose contents it cannot read. No caller treats this as empty.
    Unknown,
}

/// Placeholders a harness draws in an empty box, by kind. A prefix: opencode
/// rotates a suggestion in after its fixed phrase.
fn placeholders(kind: &str) -> &'static [&'static str] {
    crate::harness::spec(kind).map(|s| s.prompt_box_placeholders).unwrap_or(&[])
}

/// Claude Code rotates a suggestion into its empty box: `Try "fix lint"`,
/// `Try "write a test for <filepath>"`. Shape only — a draft that is exactly one
/// quoted `Try "…"` and nothing else reads as the suggestion. Styling would have
/// told them apart (the suggestion is drawn dim); the text cannot.
fn is_claude_suggestion(text: &str) -> bool {
    text.starts_with("Try \"") && text.ends_with('"') && text.chars().count() > "Try \"\"".len()
}

/// Whether a box holding exactly this one line is empty: a placeholder, or one
/// of their families.
fn is_placeholder(kind: &str, text: &str) -> bool {
    let kind = crate::harness::canonical_kind(kind);
    (matches!(kind, "claude" | "codebuddy") && is_claude_suggestion(text))
        || placeholders(kind).iter().any(|p| text.starts_with(p))
}

/// agy shows the shortcuts hint below the box only when the editor is empty.
/// Require that hint even for a verbatim match: the same text can be a draft.
fn is_agy_placeholder(row: &[char], border: &[char], footer: Option<&Line>) -> bool {
    const MODES: &[&str] = &[
        "Accept-edits mode: file edits auto-approved (shift+tab to cycle)",
        "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
        "Plan mode: research & plan only (shift+tab to cycle)",
        "Best-of-N mode: parallel arms, /model to pick models (shift+tab to cycle)",
    ];
    if !footer.is_some_and(|line| trimmed_starts(line, "? for shortcuts")) {
        return false;
    }

    let row = text(row);
    let row = row.trim();
    // agy leaves two columns for the prompt and one at the right edge.
    // On a narrow screen it replaces the end of the placeholder with `...`.
    let width = border.iter().filter(|&&ch| ch == '─').count().saturating_sub(3);
    MODES.iter().any(|mode| {
        row == *mode
            || (row.len() == width && mode.len() > width && row.strip_suffix("...").is_some_and(|prefix| mode.starts_with(prefix)))
    })
}

type Line = Vec<char>;

fn text(line: &[char]) -> String {
    line.iter().collect()
}

/// The screen as lines of characters, escape sequences dropped. `hc read`
/// prints none today; this keeps the captured fixtures readable.
fn strip(screen: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut line = Line::new();
    let mut chars = screen.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' => lines.push(std::mem::take(&mut line)),
            '\r' => {}
            c if c.is_control() => {}
            c => line.push(c),
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The characters after the first `glyph` on the line (the anchor itself
/// dropped).
fn after(line: &[char], glyph: char) -> Option<Line> {
    let at = line.iter().position(|c| *c == glyph)?;
    Some(line[at + 1..].to_vec())
}

fn trimmed_starts(line: &[char], prefix: &str) -> bool {
    text(line).trim_start().starts_with(prefix)
}

/// Returns `(leading_indent, dash_count)` when `line` is a horizontal rule
/// consisting solely of `─` (at least 10 dashes, ignoring outer whitespace).
fn rule_geometry(line: &[char]) -> Option<(usize, usize)> {
    let indent = line.iter().take_while(|c| c.is_whitespace()).count();
    let end = line.iter().rposition(|c| !c.is_whitespace()).map_or(indent, |i| i + 1);
    let body = &line[indent..end];
    (body.len() >= 10 && body.iter().all(|&c| c == '─')).then_some((indent, body.len()))
}

/// A horizontal rule: a line of box-drawing `─` only.
fn is_rule(line: &[char]) -> bool {
    rule_geometry(line).is_some()
}

/// The top border of Claude Code's input box: a rule that may carry one label.
///
///   - The session name, an agent name or a tmux hint: `──── label ─`.
///   - Effort and fast-mode tags, right-aligned: `──── ultracode  fast mode ─`.
///   - The history position, left-aligned: `─── History 3/12 ────`.
///   - The bottom border never carries a label, so only the top is read this way.
fn is_labelled_rule(line: &[char]) -> bool {
    let t = text(line);
    let t = t.trim();
    let dashes = t.chars().filter(|c| *c == '─').count();
    dashes >= 10 && t.starts_with("──") && t.split('─').filter(|s| !s.trim().is_empty()).count() <= 1
}

/// Returns `(at, end)` for an `agy` input box: `lines[at - 1]` is the top
/// horizontal rule, `lines[at]` starts with `>`, and `lines[end]` is the
/// first closing horizontal rule matching the top border's exact column indent
/// and width. Matching exact border geometry prevents an indented or shorter
/// `─` line inside a multi-line draft from impersonating the box's bottom
/// border while still stopping before any secondary banner rule below the box
/// (such as `agy`'s background timer banner).
fn agy_box_bounds(lines: &[Line]) -> Option<(usize, usize)> {
    let at = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(i, l)| trimmed_starts(l, ">") && *i > 0 && rule_geometry(&lines[*i - 1]).is_some())
        .map(|(i, _)| i)?;
    let top_geom = rule_geometry(&lines[at - 1])?;
    let end = (at + 1..lines.len()).find(|&i| rule_geometry(&lines[i]) == Some(top_geom))?;
    Some((at, end))
}

/// The input box's lines, or `None` when it is not on the screen.
fn input_box(kind: &str, lines: &[Line]) -> Option<Vec<Line>> {
    let last = |pred: &dyn Fn(usize, &[char]) -> bool| lines.iter().enumerate().rev().find(|(i, l)| pred(*i, l)).map(|(i, _)| i);
    match crate::harness::canonical_kind(kind) {
        // `>` right under a horizontal rule, continued until the closing rule.
        "agy" => {
            let (at, end) = agy_box_bounds(lines)?;
            let first = after(&lines[at], '>')?;
            if end == at + 1 && is_agy_placeholder(&first, &lines[at - 1], lines.get(end + 1)) {
                return Some(Vec::new());
            }
            let mut rows = vec![first];
            rows.extend(lines[at + 1..end].iter().cloned());
            Some(rows)
        }
        // `>` right under a horizontal rule, continued until the closing rule.
        "codebuddy" => {
            let (at, end) = agy_box_bounds(lines)?;
            let mut rows = vec![after(&lines[at], '>')?];
            rows.extend(lines[at + 1..end].iter().cloned());
            Some(rows)
        }
        // `❯` right under the top border, continued until the next rule.
        "claude" => {
            let at = last(&|i, l| trimmed_starts(l, "❯") && i > 0 && is_labelled_rule(&lines[i - 1]))?;
            let end = (at + 1..lines.len()).find(|&i| is_rule(&lines[i]))?;
            let mut rows = vec![after(&lines[at], '❯')?];
            rows.extend(lines[at + 1..end].iter().cloned());
            Some(rows)
        }
        "codex" => {
            if is_codex_update_prompt_lines(lines) {
                return None;
            }
            last(&|_, l| trimmed_starts(l, "›")).and_then(|at| after(&lines[at], '›')).map(|row| vec![row])
        }
        "cursor" => last(&|_, l| trimmed_starts(l, "→")).and_then(|at| after(&lines[at], '→')).map(|row| vec![row]),
        // `│ > ` (or `!` shell mode, `*` yolo mode) in a bordered box.
        "gemini" => {
            let at = last(&|_, l| {
                let t = text(l);
                let t = t.trim_start();
                t.starts_with('│') && matches!(t['│'.len_utf8()..].trim_start().chars().next(), Some('>' | '!' | '*'))
            })?;
            let end = (at + 1..lines.len()).find(|&i| trimmed_starts(&lines[i], "╰"))?;
            let mut rows = Vec::new();
            for (n, line) in lines[at..end].iter().enumerate() {
                let mut row = after(line, '│')?;
                if let Some(close) = row.iter().rposition(|c| *c == '│') {
                    row.truncate(close);
                }
                if n == 0 {
                    let prompt = row.iter().position(|c| matches!(c, '>' | '!' | '*'))?;
                    row.drain(..=prompt);
                }
                rows.push(row);
            }
            Some(rows)
        }
        // The `┃` lines above the box's `╹▀▀▀` bottom, less the last one (the
        // mode and model line). The bottom border is as wide as the box, so it
        // also says where the box ends: a sidebar drawn beside it stays out.
        "opencode" => {
            let bottom = last(&|_, l| trimmed_starts(l, "╹"))?;
            let top = (0..bottom).rev().take_while(|&i| trimmed_starts(&lines[i], "┃")).last()?;
            if bottom - top < 2 {
                return None;
            }
            let width = box_width(&lines[bottom])?;
            let rows = lines[top..bottom - 1]
                .iter()
                .map(|line| {
                    let row = after(line, '┃').unwrap_or_default();
                    row.into_iter().take(width).collect()
                })
                .collect();
            Some(rows)
        }
        // The editor between the last two rules.
        "pi" => {
            let bottom = last(&|_, l| is_rule(l))?;
            let top = (0..bottom).rev().find(|&i| is_rule(&lines[i]))?;
            Some(lines[top + 1..bottom].to_vec())
        }
        _ => None,
    }
}

/// How many characters of an opencode box a row holds after its `┃`: the `▀`
/// run under the bottom border is as wide as the box. `None` when the bottom
/// border is not `╹` followed by a run worth measuring.
fn box_width(border: &[char]) -> Option<usize> {
    let at = border.iter().position(|c| *c == '╹')?;
    let run = border[at + 1..].iter().take_while(|c| **c == '▀').count();
    (run >= 10).then_some(run)
}

/// Reads the input box of an agent of `kind` from its screen, as `hc read`
/// prints it.
pub fn check(kind: &str, screen: &str) -> Draft {
    match box_text(kind, screen) {
        None => Draft::Unknown,
        Some(text) if text.is_empty() => Draft::Empty,
        Some(_) => Draft::Typed,
    }
}

/// The text typed in the input box, its lines joined by spaces (empty for an
/// empty box), or `None` when the box is not on the screen.
pub fn box_text(kind: &str, screen: &str) -> Option<String> {
    let lines = strip(screen);
    let rows = input_box(kind, &lines)?;
    let typed: Vec<String> = rows.iter().map(|row| text(row).trim().to_string()).filter(|t| !t.is_empty()).collect();
    match typed.as_slice() {
        [only] if is_placeholder(kind, only) => Some(String::new()),
        _ => Some(typed.join(" ")),
    }
}

/// True for the kinds whose input box this module can find.
pub fn knows(kind: &str) -> bool {
    crate::harness::spec(kind).is_some_and(|s| s.prompt_box)
}

/// The screen's plain text, styling dropped.
pub fn plain(screen: &str) -> String {
    strip(screen).iter().map(|line| text(line)).collect::<Vec<_>>().join("\n")
}

/// True when `screen` shows an `agy` pane that has finished its turn and is
/// sitting idle at its bordered `>` prompt box while a built-in background
/// timer (`schedule` tool) is still running.
///
/// `agy` keeps emitting OSC 7501 `state=working` for the lifetime of a
/// background timer even after the turn ends. This conservative check lets `hp`
/// distinguish that idle-with-timer state from a real active turn:
///
/// 1. The bordered `agy` input box (`─` / `>` / `─`) is present on screen
///    (`Empty` or `Typed`, never `Unknown`), AND
/// 2. The bottom region below the box shows both the idle `? for shortcuts`
///    footer and an unambiguous background timer line (e.g. `timer running`),
///    AND
/// 3. No active turn, streaming, or tool-execution indicator (`Esc to cancel`,
///    braille spinner, or `Thinking` / `Working...` status line) is visible in
///    the bottom region or immediately above the input box.
pub fn is_agy_idle_with_background_timer(screen: &str) -> bool {
    let lines = strip(screen);
    let Some((at, end)) = agy_box_bounds(&lines) else {
        return false;
    };
    let bottom = &lines[end + 1..];
    if !bottom.iter().any(|l| trimmed_starts(l, "? for shortcuts")) {
        return false;
    }
    if !bottom.iter().any(|l| is_agy_background_timer_line(l)) {
        return false;
    }
    if bottom.iter().any(|l| is_agy_active_turn_line(l)) {
        return false;
    }
    let top = at - 1;
    let above_active = lines[..top]
        .iter()
        .rev()
        .filter(|l| !text(l).trim().is_empty())
        .take(6)
        .any(|l| is_agy_active_turn_line(l));
    !above_active
}

fn is_agy_background_timer_line(line: &[char]) -> bool {
    let raw = text(line);
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("? for shortcuts") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("timer running") || (trimmed.starts_with('●') && (lower.contains("cron") || lower.contains("running")))
}

fn is_agy_active_turn_line(line: &[char]) -> bool {
    const BRAILLE_SPINNERS: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    if line.iter().any(|c| BRAILLE_SPINNERS.contains(c)) {
        return true;
    }
    let raw = text(line);
    let lower = raw.to_ascii_lowercase();
    if lower.contains("esc to cancel") {
        return true;
    }
    let status = raw.trim_start_matches(|c: char| c.is_whitespace() || (!c.is_alphanumeric() && c != '/'));
    let status_lower = status.to_ascii_lowercase();
    status_lower == "thinking"
        || status_lower.starts_with("thinking...")
        || status_lower.starts_with("thinking…")
        || status_lower.starts_with("thinking (")
        || status_lower.starts_with("working...")
        || status_lower.starts_with("working…")
}

/// True when `screen` shows `agy`'s bottom CLI feedback survey banner blocking
/// the normal bordered `>` input box:
///
/// ```text
///  How's the CLI experience so far? Help us improve:
///  [1] Good  [2] Fine  [3] Bad  [0] Skip
///
/// ? for shortcuts    auto · Gemini 4 Neon · medium
/// ```
///
/// When this banner is visible, [`check`] returns [`Draft::Unknown`] and holds
/// nudges/auto-resume indefinitely; sending key `"0"` skips it and restores the
/// `>` input box. Requires that the normal bordered `agy` input box is NOT
/// already visible, so `"0"` is never sent into a restored prompt box.
pub fn is_agy_feedback_survey(screen: &str) -> bool {
    let lines = strip(screen);
    is_agy_feedback_survey_lines(&lines)
}

fn is_agy_feedback_survey_lines(lines: &[Line]) -> bool {
    if agy_box_bounds(lines).is_some() {
        return false;
    }
    let bottom: Vec<String> = lines
        .iter()
        .rev()
        .map(|l| text(l))
        .filter(|t| !t.trim().is_empty())
        .take(8)
        .collect();
    let has_question = bottom.iter().any(|l| l.contains("How's the CLI experience so far?"));
    let has_skip = bottom.iter().any(|l| l.contains("[0] Skip"));
    has_question && has_skip
}

/// True when `screen` shows `codex`'s blocking startup update prompt before the
/// normal `›` input box appears:
///
/// ```text
///   Update available · 0.171.0 → 0.172.0
///   Release notes: https://github.com/openai/codex/releases/latest
///
/// › 1. Update now (runs `npm install -g @openai/codex`)
///   2. Skip
///   3. Skip until next version
///
///   enter continue · esc skip
/// ```
///
/// Sending key `"2"` immediately selects `2. Skip` and enters Codex's
/// `› Ask Codex to do anything` prompt box. Returns `false` whenever a real
/// `›` prompt box (empty or typed) is already present on screen, so transcript
/// text discussing updates never false-triggers.
pub fn is_codex_update_prompt(screen: &str) -> bool {
    let lines = strip(screen);
    is_codex_update_prompt_lines(&lines)
}

fn is_codex_update_prompt_lines(lines: &[Line]) -> bool {
    let bottom: Vec<String> = lines
        .iter()
        .rev()
        .map(|l| text(l))
        .filter(|t| !t.trim().is_empty())
        .take(12)
        .collect();
    let has_header = bottom.iter().any(|l| l.contains("Update available"));
    let has_skip = bottom.iter().any(|l| l.contains("2. Skip"));
    let has_option_or_footer = bottom
        .iter()
        .any(|l| l.contains("1. Update now") || l.contains("enter continue · esc skip"));
    if !(has_header && has_skip && has_option_or_footer) {
        return false;
    }
    if let Some((prompt_idx, prompt_line)) = lines.iter().enumerate().rev().find(|(_, l)| trimmed_starts(l, "›")) {
        let selected = after(prompt_line, '›').map(|row| text(&row)).unwrap_or_default();
        let selected = selected.trim();
        let is_menu_selection = selected.starts_with("1. Update now")
            || selected.starts_with("2. Skip")
            || selected.starts_with("3. Skip");
        if !is_menu_selection {
            return false;
        }
        if let Some(footer_idx) = lines.iter().rposition(|l| text(l).contains("enter continue · esc skip"))
            && prompt_idx > footer_idx
        {
            return false;
        }
    }
    true
}

/// Top line index of the agent's input box (or `None` when not visible).
fn box_top_line(kind: &str, lines: &[Line]) -> Option<usize> {
    let last = |pred: &dyn Fn(usize, &[char]) -> bool| lines.iter().enumerate().rev().find(|(i, l)| pred(*i, l)).map(|(i, _)| i);
    match crate::harness::canonical_kind(kind) {
        "agy" | "codebuddy" => agy_box_bounds(lines).map(|(at, _)| at - 1),
        "claude" => {
            let at = last(&|i, l| trimmed_starts(l, "❯") && i > 0 && is_labelled_rule(&lines[i - 1]))?;
            (at + 1..lines.len()).find(|&i| is_rule(&lines[i]))?;
            Some(at - 1)
        }
        "codex" => (!is_codex_update_prompt_lines(lines)).then(|| last(&|_, l| trimmed_starts(l, "›"))).flatten(),
        "cursor" => last(&|_, l| trimmed_starts(l, "→")),
        "gemini" => {
            let at = last(&|_, l| {
                let t = text(l);
                let t = t.trim_start();
                t.starts_with('│') && matches!(t['│'.len_utf8()..].trim_start().chars().next(), Some('>' | '!' | '*'))
            })?;
            (at + 1..lines.len()).find(|&i| trimmed_starts(&lines[i], "╰"))?;
            if at > 0 && trimmed_starts(&lines[at - 1], "╭") {
                Some(at - 1)
            } else {
                Some(at)
            }
        }
        "opencode" => {
            let bottom = last(&|_, l| trimmed_starts(l, "╹"))?;
            let top = (0..bottom).rev().take_while(|&i| trimmed_starts(&lines[i], "┃")).last()?;
            (bottom - top >= 2 && box_width(&lines[bottom]).is_some()).then_some(top)
        }
        "pi" => {
            let bottom = last(&|_, l| is_rule(l))?;
            (0..bottom).rev().find(|&i| is_rule(&lines[i]))
        }
        _ => None,
    }
}

/// True when `line` looks like a user-prompt turn divider (`> ...`, `❯ ...`, etc.)
/// in scrollback history above the input box.
fn is_user_prompt_divider(kind: &str, line: &[char]) -> bool {
    let raw = text(line);
    let trimmed = raw.trim_start();
    let glyph = match crate::harness::canonical_kind(kind) {
        "claude" => '❯',
        "codex" => '›',
        "cursor" => '→',
        _ => '>',
    };
    trimmed
        .strip_prefix(glyph)
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// Returns up to `max_lines` non-empty plain-text lines from the tail of the
/// latest turn right above the agent's input box (or `agy` feedback survey
/// banner). If a user-prompt turn divider (`> ...`, `❯ ...`, etc.) appears
/// above the box, only lines strictly after the last divider are considered so
/// errors from earlier turns never leak into the current turn's tail.
pub fn tail_above_input_box(kind: &str, screen: &str, max_lines: usize) -> String {
    let lines = strip(screen);
    let cutoff = if let Some(top) = box_top_line(kind, &lines) {
        top
    } else if crate::harness::canonical_kind(kind) == "agy" && is_agy_feedback_survey_lines(&lines) {
        lines
            .iter()
            .rposition(|l| text(l).contains("How's the CLI experience so far?"))
            .unwrap_or(lines.len())
    } else {
        lines.len()
    };
    let above = &lines[..cutoff];
    let turn_start = above
        .iter()
        .rposition(|l| is_user_prompt_divider(kind, l))
        .map_or(0, |idx| idx + 1);
    let mut tail: Vec<String> = above[turn_start..]
        .iter()
        .rev()
        .filter(|l| !is_rule(l))
        .map(|l| text(l))
        .filter(|t| !t.trim().is_empty())
        .take(max_lines)
        .collect();
    tail.reverse();
    tail.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/prompt_box/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// Every captured screen, with the answer it must give.
    fn captured() -> Vec<(&'static str, &'static str, Draft)> {
        vec![
            ("claude", "claude-empty.ansi", Draft::Empty),
            ("claude", "claude-empty-after-turn.ansi", Draft::Empty),
            ("claude", "claude-draft.ansi", Draft::Typed),
            ("claude", "claude-named-session-empty.ansi", Draft::Empty),
            ("claude", "claude-named-session-draft.ansi", Draft::Typed),
            ("codex", "codex-empty.ansi", Draft::Empty),
            ("codex", "codex-draft.ansi", Draft::Typed),
            ("cursor", "cursor-empty.ansi", Draft::Empty),
            ("cursor", "cursor-draft.ansi", Draft::Typed),
            ("gemini", "gemini-empty.ansi", Draft::Empty),
            ("gemini", "gemini-draft.ansi", Draft::Typed),
            ("opencode", "opencode-empty.ansi", Draft::Empty),
            ("opencode", "opencode-empty-session.ansi", Draft::Empty),
            ("opencode", "opencode-draft.ansi", Draft::Typed),
            ("pi", "pi-empty.ansi", Draft::Empty),
            ("pi", "pi-draft.ansi", Draft::Typed),
        ]
    }

    #[test]
    fn every_supported_kind_tells_an_empty_box_from_a_draft() {
        for (kind, name, want) in captured() {
            assert_eq!(check(kind, &fixture(name)), want, "{kind} {name}");
        }
    }

    #[test]
    fn a_screen_read_as_plain_text_is_judged_like_the_captured_one() {
        // `hc read` hands out the screen with its styling dropped: no SGR, no
        // dim, no reverse, no background. The judgement must not change when the
        // styling is gone, or it only ever worked on the capture.
        for (kind, name, _) in captured() {
            let styled = fixture(name);
            assert_eq!(check(kind, &styled), check(kind, &plain(&styled)), "{kind} {name}");
        }
    }

    #[test]
    fn an_empty_box_in_plain_text_is_empty() {
        // The same question the ticker asks of a real pane.
        for (kind, name, want) in captured() {
            assert_eq!(check(kind, &plain(&fixture(name))), want, "{kind} {name}");
        }
    }

    #[test]
    fn the_real_pi_screen_reads_as_the_ticker_sees_it() {
        // `hc read` of a live pi pane (t8d), last lines only: an idle
        // coordinator's empty editor between the two rules. The cwd line under
        // the box is not part of the judgement and is rewritten here.
        let idle = fixture("real-pi-idle.txt");
        assert_eq!(check("pi", &idle), Draft::Empty);
        assert_eq!(box_text("pi", &idle).as_deref(), Some(""));
        // The same editor with a draft in it.
        assert_eq!(check("pi", &fixture("real-pi-draft.txt")), Draft::Typed);
        // Mid-turn (t109): the top rule carries its spinner label, so the editor
        // is not on the screen this reads — unknown, never empty.
        let working = fixture("real-pi-working.txt");
        assert_eq!(check("pi", &working), Draft::Unknown);
    }

    #[test]
    fn a_plain_row_of_text_is_a_draft() {
        // What a plain screen leaves of a real box: the row's characters, with
        // the harness's dim placeholder and reverse-video cursor gone.
        let rule = "─".repeat(40);
        assert_eq!(check("pi", &format!("{rule}\nyes, and check the tests\n{rule}\n")), Draft::Typed);
        assert_eq!(check("pi", &format!("{rule}\n   \n{rule}\n")), Draft::Empty);
        // A typed line and a second one: text either way.
        assert_eq!(check("pi", &format!("{rule}\nfirst line\nsecond line\n{rule}\n")), Draft::Typed);
    }

    #[test]
    fn the_real_agy_screen_reads_as_the_ticker_sees_it() {
        assert!(knows("agy"));
        assert!(knows("antigravity"));
        for kind in ["agy", "antigravity"] {
            let idle = fixture("real-agy-idle.txt");
            assert_eq!(check(kind, &idle), Draft::Empty, "{kind} idle");
            assert_eq!(box_text(kind, &idle).as_deref(), Some(""), "{kind} idle");

            let zero_turn = fixture("real-agy-zero-turn.txt");
            assert_eq!(check(kind, &zero_turn), Draft::Empty, "{kind} zero-turn");
            assert_eq!(box_text(kind, &zero_turn).as_deref(), Some(""), "{kind} zero-turn");

            for mode in ["accept-edits", "auto", "auto-narrow", "plan"] {
                let screen = fixture(&format!("real-agy-zero-turn-{mode}.txt"));
                assert_eq!(check(kind, &screen), Draft::Empty, "{kind} {mode} placeholder");
                assert_eq!(box_text(kind, &screen).as_deref(), Some(""), "{kind} {mode} placeholder");
            }
            let placeholder_draft = fixture("real-agy-zero-turn-placeholder-draft.txt");
            assert_eq!(check(kind, &placeholder_draft), Draft::Typed, "{kind} verbatim draft");
            assert_eq!(
                box_text(kind, &placeholder_draft).as_deref(),
                Some("Auto mode: edits & safe commands auto-approved (shift+tab to cycle)"),
                "{kind} verbatim draft"
            );

            let draft = fixture("real-agy-draft.txt");
            assert_eq!(check(kind, &draft), Draft::Typed, "{kind} draft");
            assert_eq!(box_text(kind, &draft).as_deref(), Some("yes, and check the tests too"), "{kind} draft");

            let multi = fixture("real-agy-multiline-draft.txt");
            assert_eq!(check(kind, &multi), Draft::Typed, "{kind} multiline");
            assert_eq!(box_text(kind, &multi).as_deref(), Some("first line of draft second line of draft"), "{kind} multiline");

            // Scrolled into history: the historical `─` + `> <msg>` has no closing rule below it.
            let scrolled = fixture("real-agy-scrolled-history.txt");
            assert_eq!(check(kind, &scrolled), Draft::Unknown, "{kind} scrolled");
            assert_eq!(box_text(kind, &scrolled), None, "{kind} scrolled");

            // Even if a later turn's top rule sits at the bottom of the viewport,
            // the lines between include history text, so it never reads as empty.
            let rule = "─".repeat(40);
            let between_turns = format!("{rule}\n> earlier prompt\n\nreply text\n{rule}\n");
            assert_eq!(check(kind, &between_turns), Draft::Typed, "{kind} between turns");

            // Trust prompt uses `>` without a top rule: never mistaken for the input box.
            let trust = "Do you trust the contents of this project?\n\n> Yes, I trust this folder\n  No, exit\n";
            assert_eq!(check(kind, trust), Draft::Unknown, "{kind} trust");

            // Empty first row with text on the second row still counts as typed.
            let blank_first = format!("{rule}\n> \n  second line typed\n{rule}\n");
            assert_eq!(check(kind, &blank_first), Draft::Typed, "{kind} blank first");
        }
    }

    #[test]
    fn agy_mode_placeholders_require_the_full_rendered_text() {
        let rule = "─".repeat(100);
        let best_of_n = "Best-of-N mode: parallel arms, /model to pick models (shift+tab to cycle)";
        let boxed = |row: &str| format!("{rule}\n> {row}\n{rule}\n? for shortcuts\n");
        for kind in ["agy", "antigravity"] {
            assert_eq!(check(kind, &boxed(best_of_n)), Draft::Empty);
            assert_eq!(check(kind, &boxed(&format!("{best_of_n} please"))), Draft::Typed);
            assert_eq!(check(kind, &boxed("Discuss these modes (shift+tab to cycle)")), Draft::Typed);
            assert_eq!(check(kind, &boxed("Auto mode: edits...")), Draft::Typed);
            assert_eq!(check(kind, &boxed(&format!("{best_of_n}\n  second line typed"))), Draft::Typed);
        }
    }

    #[test]
    fn every_box_reports_a_draft_when_a_typed_row_is_not_a_placeholder() {
        // The conservative side: text that is not a known placeholder is text,
        // never an empty box.
        for kind in ["agy", "antigravity", "claude", "codex", "cursor", "gemini", "opencode", "pi"] {
            let screen = match kind {
                "agy" | "antigravity" => "─".repeat(40) + "\n> ship it\n" + &"─".repeat(40) + "\n",
                "claude" => "─".repeat(40) + "\n❯\u{a0}ship it\n" + &"─".repeat(40) + "\n",
                "codex" => "  › ship it\n".to_string(),
                "cursor" => "  → ship it\n".to_string(),
                "gemini" => "│ > ship it │\n╰──────────╯\n".to_string(),
                "opencode" => "┃  ship it\n┃\n╹▀▀▀▀▀▀▀▀▀▀\n".to_string(),
                _ => "─".repeat(40) + "\nship it\n" + &"─".repeat(40) + "\n",
            };
            assert_eq!(check(kind, &screen), Draft::Typed, "{kind}");
        }
    }

    #[test]
    fn a_claude_suggestion_is_a_placeholder_and_its_lookalikes_are_not() {
        let rule = "─".repeat(40);
        let boxed = |row: &str| format!("{rule}\n❯\u{a0}{row}\n{rule}\n");
        // The suggestion claude rotates into its empty box, in every shape seen.
        assert_eq!(check("claude", &boxed("Try \"fix typecheck errors\"")), Draft::Empty);
        assert_eq!(check("claude", &boxed("Try \"write a test for <filepath>\"")), Draft::Empty);
        // Shapes that are not one quoted suggestion are text someone typed.
        assert_eq!(check("claude", &boxed("Try fix the test")), Draft::Typed);
        assert_eq!(check("claude", &boxed("Try \"fix the test")), Draft::Typed);
        assert_eq!(check("claude", &boxed("try \"fix the test\"")), Draft::Typed);
        assert_eq!(check("claude", &boxed("Try \"\"")), Draft::Typed);
        // Another kind's box never reads that shape as its placeholder.
        assert_eq!(check("pi", &format!("{rule}\nTry \"fix the test\"\n{rule}\n")), Draft::Typed);
    }

    #[test]
    fn the_topic_bar_beside_an_opencode_box_is_not_read_as_a_draft() {
        // The session layout draws a sidebar to the right of the box; the box's
        // bottom border is as wide as the box and says where the box ends.
        let session = fixture("opencode-empty-session.ansi");
        assert_eq!(box_text("opencode", &session).as_deref(), Some(""));
        assert_eq!(box_text("opencode", &plain(&session)).as_deref(), Some(""));
        // A placeholder in a narrow box, a session id beside it, out of reach.
        let bottom = format!("╹{}\n", "▀".repeat(25));
        let placeholder = "┃  Ask anything… \"Fix a TODO\"      t-0001\n┃  Build auto\n";
        assert_eq!(box_text("opencode", &format!("{placeholder}{bottom}")).as_deref(), Some(""));
        // Text inside the box is read, and the sidebar beside it is not.
        let typed = "┃  fix the tests                     t-0001\n┃  Build auto\n";
        assert_eq!(box_text("opencode", &format!("{typed}{bottom}")).as_deref(), Some("fix the tests"));
    }

    #[test]
    fn a_box_with_no_border_to_measure_is_unknown() {
        // Without its `╹▀▀▀` bottom the opencode box has no edge in plain text,
        // so what sits beside it cannot be told from what is in it.
        assert_eq!(check("opencode", "┃  something\n┃\n"), Draft::Unknown);
        assert_eq!(check("opencode", "┃  something\n╹\n"), Draft::Unknown);
        // A box beside a sidebar that cannot be measured is unknown too.
        assert_eq!(check("opencode", "┃  something                       t-0001\n╹▀▀▀\n"), Draft::Unknown);
    }

    #[test]
    fn the_top_border_may_carry_one_label() {
        // Captured from Claude Code 2.1.300 started with `--name hp-demo-t-0001`.
        assert_eq!(check("claude", &fixture("claude-named-session-draft.ansi")), Draft::Typed);
        assert_eq!(check("claude", &fixture("claude-named-session-empty.ansi")), Draft::Empty);
        let d = |n: usize| "─".repeat(n);
        let cases = [
            // Shapes Claude Code draws.
            ("no label", d(70), true),
            ("session name", format!("{} hp-demo-t-0001 ─", d(52)), true),
            ("session name reaching the pane's edge", format!("{} polish-release-notes", d(54)), true),
            ("agent name", format!("{} @reviewer ─", d(58)), true),
            ("label with spaces", format!("{} View teammates: `tmux -L claude-swarm a` ─", d(27)), true),
            ("fast-mode tag and session name", format!("{} fast mode  hp-demo-t-0001 ─", d(41)), true),
            ("effort and fast-mode tags", format!("{} ultracode  fast mode /fast ─", d(42)), true),
            ("history position, left-aligned", format!("─── History 3/12 {}", d(53)), true),
            ("coloured border", format!("\u{1b}[38;5;135m{} hp-demo-t-0001 ─\u{1b}[39m", d(52)), true),
            ("indented", format!("  {} hp-demo-t-0001 ─", d(50)), true),
            ("non-Latin label", format!("{} Архитектура трёхслойной системы ──", d(40)), true),
            // Lines that only resemble a border.
            ("two labels", format!("{} a {} b {}", d(10), d(10), d(10)), false),
            ("text before the dashes", format!("note {}", d(60)), false),
            ("prose between two dashes", "─ a note about the box ─".to_string(), false),
            ("fewer than ten dashes", "───── short ─".to_string(), false),
            ("other box-drawing characters", format!("╭{}╮", d(60)), false),
            // Claude Code truncates a label to the pane's width less three, which can leave no dashes before it.
            ("label filling a narrow pane", format!(" {} ─", "a-very-long-session-name-that-fills-it"), false),
        ];
        for (name, top, want) in cases {
            assert_eq!(is_labelled_rule(&strip(&top).remove(0)), want, "{name}: {top}");
            let (empty, typed) = if want { (Draft::Empty, Draft::Typed) } else { (Draft::Unknown, Draft::Unknown) };
            assert_eq!(check("claude", &format!("{top}\n❯ \n{}\n", d(70))), empty, "{name}, empty box");
            assert_eq!(check("claude", &format!("{top}\n❯ hello\n{}\n", d(70))), typed, "{name}, typed box");
        }
    }

    #[test]
    fn a_labelled_box_is_read_like_a_plain_one() {
        let plain = "─".repeat(40);
        for top in [format!("{} Архитектура трёхслойной системы ──", "─".repeat(60)), format!("── Session name {}", "─".repeat(30))] {
            // Claude Code draws a no-break space after `❯`.
            assert_eq!(check("claude", &format!("{top}\n❯\u{a0}\n{plain}\n")), Draft::Empty, "{top}");
            assert_eq!(check("claude", &format!("{top}\n❯\u{a0}\u{1b}[7m \u{1b}[0m\n{plain}\n")), Draft::Empty, "{top}");
            assert_eq!(check("claude", &format!("{top}\n❯ \u{1b}[2mTry \"fix lint\"\u{1b}[0m\n{plain}\n")), Draft::Empty, "{top}");
            assert_eq!(check("claude", &format!("{top}\n❯\u{a0}привет, проверь тесты\n{plain}\n")), Draft::Typed, "{top}");
            assert_eq!(check("claude", &format!("{top}\n❯\u{a0}\n  вторая строка\n{plain}\n")), Draft::Typed, "{top}");
            // A transcript `❯` above the box is still not the box.
            assert_eq!(check("claude", &format!("❯ an earlier prompt\n\n{top}\n❯\u{a0}\n{plain}\n")), Draft::Empty, "{top}");
            assert_eq!(check("claude", &format!("❯ an earlier prompt\n{top}\n")), Draft::Unknown, "{top}");
        }
    }

    #[test]
    fn only_the_top_border_may_carry_a_label() {
        let d = |n: usize| "─".repeat(n);
        let labelled = format!("{} hp-demo-t-0001 ─", d(52));
        // A labelled line does not close the box: it runs on to the plain rule.
        let open = format!("{labelled}\n❯ \n{labelled}\n");
        assert_eq!(check("claude", &open), Draft::Unknown);
        let runs_on = format!("{labelled}\n❯ \n{labelled}\n{}\n", d(70));
        assert_eq!(check("claude", &runs_on), Draft::Typed);
        // Pi's editor sits between two plain rules; a labelled line is not one of them.
        let pi = format!("{}\n{labelled}\n{}\n", d(70), d(70));
        assert_eq!(check("pi", &pi), Draft::Typed);
    }

    #[test]
    fn a_screen_without_the_box_or_an_unknown_kind_is_unknown() {
        assert_eq!(check("copilot", &fixture("claude-empty.ansi")), Draft::Unknown);
        assert_eq!(check("claude", "some output\nno box here\n"), Draft::Unknown);
        assert_eq!(check("codex", &fixture("claude-empty.ansi")), Draft::Unknown);
    }

    #[test]
    fn menus_and_multi_line_drafts_count_as_typed() {
        // Codex's trust menu uses the same `›` for its selection.
        let menu = "  Do you trust the contents of this directory?\n\u{1b}[1m›\u{1b}[0m 1. Yes, continue\n  2. No, quit\n";
        assert_eq!(check("codex", menu), Draft::Typed);
        let rule = "─".repeat(40);
        let multi = format!("{rule}\n❯ \n  second line typed\n{rule}\n");
        assert_eq!(check("claude", &multi), Draft::Typed);
        let placeholder = format!("{rule}\n❯ \u{1b}[2mTry \"fix lint\"\u{1b}[0m\n{rule}\n");
        assert_eq!(check("claude", &placeholder), Draft::Empty);
        // A transcript line with `❯` that is not under a rule is not the box.
        let transcript = format!("❯ an earlier prompt\n\n{rule}\n❯ \n{rule}\n");
        assert_eq!(check("claude", &transcript), Draft::Empty);
    }

    #[test]
    fn a_cursor_over_a_placeholder_is_still_a_placeholder() {
        // Cursor draws its cursor as a reverse-video cell over the placeholder's
        // first letter, which plain text leaves as the letter itself.
        assert_eq!(check("cursor", &fixture("cursor-empty.ansi")), Draft::Empty);
        assert_eq!(
            check("cursor", "\u{1b}[2m→ \u{1b}[0m\u{1b}[7mP\u{1b}[0m\u{1b}[2mlan, search, build anything\u{1b}[0m\n"),
            Draft::Empty
        );
        // One typed character is text.
        let rule = "─".repeat(40);
        assert_eq!(check("pi", &format!("{rule}\n\u{1b}[7mx\u{1b}[0m   \n{rule}\n")), Draft::Typed);
    }

    #[test]
    fn agy_background_timer_detector_matches_idle_t1r1_capture_and_rejects_active_turns() {
        // Exact captured bottom of `hc read t1r1` while `agy` reported `working`
        // due to a built-in `schedule` background timer.
        let t1r1_idle_timer = "\
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
  ● [10:37:37] 1h 30m timer running
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium · 1 task(s) · /tasks
";
        assert_eq!(check("agy", t1r1_idle_timer), Draft::Empty);
        assert!(is_agy_idle_with_background_timer(t1r1_idle_timer));

        // Async background command (`● [HH:MM:SS] ... running` without `Esc to cancel`) also matches.
        let bg_cmd_running = "\
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
  ● [10:37:37] Long running task running
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium · 1 task(s) · /tasks
";
        assert!(is_agy_idle_with_background_timer(bg_cmd_running));

        // Idle with a timer and a draft in the prompt box is still idle (not on a long turn);
        // nudge's `box_quiet` separately guards against typing over the draft.
        let t1r1_draft_timer = "\
────────────────────────────────────────────────────────────
> half typed message
────────────────────────────────────────────────────────────
  ● [10:37:37] 1h 30m timer running
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium · 1 task(s) · /tasks
";
        assert_eq!(check("agy", t1r1_draft_timer), Draft::Typed);
        assert!(is_agy_idle_with_background_timer(t1r1_draft_timer));

        // Normal completed transcript above the box (even mentioning "thinking") stays true.
        let t1r1_with_transcript = format!("Done. I finished thinking about the timer.\n\n{t1r1_idle_timer}");
        assert!(is_agy_idle_with_background_timer(&t1r1_with_transcript));

        // Actively working with a timer (`Esc to cancel` in footer or above box) => false.
        let working_esc_footer = "\
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
  ● [10:37:37] 1h 30m timer running
────────────────────────────────────────────────────────────
? for shortcuts · Esc to cancel    auto · Gemini 4 Neon · medium · 1 task(s) · /tasks
";
        assert!(!is_agy_idle_with_background_timer(working_esc_footer));

        let working_esc_above = format!("Running tool (Esc to cancel)\n{t1r1_idle_timer}");
        assert!(!is_agy_idle_with_background_timer(&working_esc_above));

        // Active Thinking / spinner above the input box => false.
        let working_thinking = format!("Thinking...\n{t1r1_idle_timer}");
        assert!(!is_agy_idle_with_background_timer(&working_thinking));

        let working_spinner = format!("⠋ Reading src/steps.rs\n{t1r1_idle_timer}");
        assert!(!is_agy_idle_with_background_timer(&working_spinner));

        // Normal idle screen with no background timer => false.
        assert!(!is_agy_idle_with_background_timer(&fixture("real-agy-idle.txt")));

        // Normal working screen with no timer and no prompt box => false.
        assert!(!is_agy_idle_with_background_timer("⠋ Running cargo test\nEsc to cancel\n"));

        // Transcript text mentioning "timer running" above a normal idle box => false.
        let transcript_only = format!(
            "The user saw `1h 30m timer running` earlier.\n{}",
            fixture("real-agy-idle.txt")
        );
        assert!(!is_agy_idle_with_background_timer(&transcript_only));

        // Missing `? for shortcuts` footer => false.
        let no_shortcuts = "\
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
  ● [10:37:37] 1h 30m timer running
────────────────────────────────────────────────────────────
auto · Gemini 4 Neon · medium · 1 task(s) · /tasks
";
        assert!(!is_agy_idle_with_background_timer(no_shortcuts));
    }

    #[test]
    fn agy_feedback_survey_detector_matches_t1p0_and_rejects_t20c_and_normal_boxes() {
        // Exact captured `t1p0` feedback survey banner blocking the prompt box.
        let t1p0_survey = "\
 How's the CLI experience so far? Help us improve:
 [1] Good  [2] Fine  [3] Bad  [0] Skip

? for shortcuts    auto · Gemini 4 Neon · medium
";
        assert_eq!(check("agy", t1p0_survey), Draft::Unknown);
        assert!(is_agy_feedback_survey(t1p0_survey));

        // Survey banner with preceding transcript lines still matches.
        let t1p0_with_output = format!("Done with the previous turn.\n\n{t1p0_survey}");
        assert!(is_agy_feedback_survey(&t1p0_with_output));

        // Exact captured `t20c` network error screen has the normal `>` box => Empty, NOT survey.
        let t20c_network_err = "\
⚠ There was a network issue connecting to the server, please try again.
Error ID: fda4d8bc-5638-4d31-8ab2-c9d8196b2598-96

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium
";
        assert_eq!(check("agy", t20c_network_err), Draft::Empty);
        assert!(!is_agy_feedback_survey(t20c_network_err));

        // Normal idle screen => false.
        assert!(!is_agy_feedback_survey(&fixture("real-agy-idle.txt")));

        // Transcript quoting the survey text above an already-restored `>` box => false
        // (must never send "0" into an open input box).
        let restored_box = format!(
            " How's the CLI experience so far? Help us improve:\n [1] Good  [2] Fine  [3] Bad  [0] Skip\n\n{}",
            fixture("real-agy-idle.txt")
        );
        assert_eq!(check("agy", &restored_box), Draft::Empty);
        assert!(!is_agy_feedback_survey(&restored_box));

        // Missing `[0] Skip` => false.
        assert!(!is_agy_feedback_survey(" How's the CLI experience so far? Help us improve:\n"));
        // Missing question => false.
        assert!(!is_agy_feedback_survey(" [1] Good  [2] Fine  [3] Bad  [0] Skip\n"));
    }

    #[test]
    fn agy_multiline_draft_with_indented_horizontal_rule_is_typed_not_empty() {
        let border = "─".repeat(60);
        // Exact counterexample from t-0135 P2-4: blank first line, indented 12-dash
        // rule on line 2, actual draft text on line 3, then real 60-dash bottom border.
        let screen = format!("{border}\n> \n  {}\n  actual draft text\n{border}\n? for shortcuts\n", "─".repeat(12));
        assert_eq!(check("agy", &screen), Draft::Typed, "indented rule inside draft must not fake bottom border");
        assert!(
            box_text("agy", &screen).as_deref().unwrap_or("").contains("actual draft text"),
            "draft text below inner rule must be captured"
        );

        // Even if the indented rule is the only content on line 2, it is still typed text.
        let only_inner_rule = format!("{border}\n> \n  {}\n{border}\n", "─".repeat(12));
        assert_eq!(check("agy", &only_inner_rule), Draft::Typed);

        // A frame truncated before the real closing border (only an indented shorter rule
        // appears below `>`) must return Unknown, never Empty.
        let truncated = format!("{border}\n> \n  {}\n", "─".repeat(12));
        assert_eq!(check("agy", &truncated), Draft::Unknown);
    }

    #[test]
    fn codex_update_prompt_detector_matches_t262_and_rejects_prompt_box_screens() {
        // Exact captured `t262` blocking startup update prompt.
        let t262_update = "\
  Update available · 0.171.0 → 0.172.0
  Release notes: https://github.com/openai/codex/releases/latest

› 1. Update now (runs `npm install -g @openai/codex`)
  2. Skip
  3. Skip until next version

  enter continue · esc skip
";
        assert_eq!(check("codex", t262_update), Draft::Unknown);
        assert!(is_codex_update_prompt(t262_update));

        // Styled ANSI version of the same prompt also matches.
        let styled_update = t262_update.replace("› ", "\u{1b}[1m›\u{1b}[0m ");
        assert_eq!(check("codex", &styled_update), Draft::Unknown);
        assert!(is_codex_update_prompt(&styled_update));

        // Transcript quoting the update prompt above an active empty Codex prompt box
        // must never false-trigger.
        let transcript_with_empty_box = format!("{t262_update}\n› Ask Codex to do anything\n  gpt-5.4 · /Users/maxyou/repos/rexa\n");
        assert_eq!(check("codex", &transcript_with_empty_box), Draft::Empty);
        assert!(!is_codex_update_prompt(&transcript_with_empty_box));

        // Transcript quoting the update prompt above a user draft must never false-trigger.
        let transcript_with_draft = format!("{t262_update}\n› check the release notes\n");
        assert_eq!(check("codex", &transcript_with_draft), Draft::Typed);
        assert!(!is_codex_update_prompt(&transcript_with_draft));

        // Normal Codex empty and draft screens => false.
        assert!(!is_codex_update_prompt(&fixture("codex-empty.ansi")));
        assert!(!is_codex_update_prompt(&fixture("codex-draft.ansi")));

        // Partial text missing required markers => false.
        assert!(!is_codex_update_prompt("  Update available · 0.171.0 → 0.172.0\n  1. Update now\n"));
        assert!(!is_codex_update_prompt("  Update available · 0.171.0 → 0.172.0\n  2. Skip\n"));
        assert!(!is_codex_update_prompt("  1. Update now\n  2. Skip\n  enter continue · esc skip\n"));
    }
}
