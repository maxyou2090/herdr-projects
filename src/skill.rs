//! Coordinator skill text and CLI-vs-skill drift detection.

use anyhow::{Result, bail};
use clap::Command;

/// The coordinator skill embedded into the binary.
pub const COORDINATOR_SKILL: &str = include_str!("../skill/COORDINATOR.md");

/// Top-level commands that are internal plumbing, user-only, or appended
/// dynamically by `hp skill` (such as `report`), so `COORDINATOR.md` is not
/// expected to document them.
const IGNORED_TOP_LEVEL: &[&str] = &[
    "help",
    "new",
    "list",
    "open-file",
    "open-url",
    "report",
    "progress",
    "update",
    "ticker",
];

/// Leaf subcommand paths (`"<parent> <child>"`) that are user-only or
/// intentionally omitted from the coordinator skill.
const IGNORED_SUBCOMMANDS: &[&str] = &[
    "profile resolve",
    "profile add",
    "profile edit",
    "profile remove",
    "profile allow",
    "profile default",
    "safety yolo",
    "safety set",
    "session reload-self",
    "thread adopt",
    "thread stop",
];

/// Critical safety and workflow `(subcommand_path, long_flag)` pairs that must
/// stay documented in `COORDINATOR.md` alongside their subcommand. All other
/// flags are delegated to `hp <cmd> --help`.
const REQUIRED_COMMAND_FLAGS: &[(&str, &str)] = &[
    ("open", "--lane"),
    ("open", "--new"),
    ("thread start", "--after"),
    ("thread start", "--base"),
    ("thread start", "--from-task"),
    ("thread start", "--profile"),
    ("thread prompt", "--verbatim"),
    ("inbox done", "--all-lanes"),
    ("inbox done", "--force"),
    ("lane send", "--open"),
    ("shell", "--run"),
    ("shell", "--prefill"),
    ("shell close", "--all"),
];

/// Checks `cmd` (the `clap::Command` tree) against `skill_text` and returns
/// human-readable drift entries for any coordinator-facing leaf subcommand,
/// `--help` pointer, or critical safety/workflow flag missing from `skill_text`.
pub fn check_against(cmd: &Command, skill_text: &str) -> Vec<String> {
    let mut missing = Vec::new();
    if !contains_token(skill_text, "--help") {
        missing.push("pointer to `--help` (e.g. `hp <cmd> --help`)".to_string());
    }
    for sub in cmd.get_subcommands() {
        let name = sub.get_name();
        if IGNORED_TOP_LEVEL.contains(&name) {
            continue;
        }
        walk_command(sub, name, skill_text, &mut missing);
    }
    missing
}

fn walk_command(cmd: &Command, path: &str, skill_text: &str, missing: &mut Vec<String>) {
    if IGNORED_SUBCOMMANDS.contains(&path) {
        return;
    }
    let children: Vec<&Command> = cmd
        .get_subcommands()
        .filter(|c| c.get_name() != "help")
        .collect();
    if !children.is_empty() {
        for child in children {
            let child_path = format!("{path} {}", child.get_name());
            walk_command(child, &child_path, skill_text, missing);
        }
        if !cmd.is_args_conflicts_with_subcommands_set() {
            return;
        }
    }

    // Leaf command: collect the text windows in `skill_text` that mention this
    // command, then check only critical safety/workflow flags within those windows.
    let windows = command_windows(path, skill_text);
    if windows.is_empty() {
        missing.push(format!("subcommand `hp {path}`"));
    }

    for arg in cmd.get_arguments() {
        let Some(long) = arg.get_long() else {
            continue;
        };
        let flag = format!("--{long}");
        if !REQUIRED_COMMAND_FLAGS.contains(&(path, flag.as_str())) {
            continue;
        }
        if !windows.iter().any(|w| contains_token(w, &flag)) {
            missing.push(format!("flag `{flag}` on `hp {path}`"));
        }
    }
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Returns true if `needle` appears in `haystack` with non-identifier
/// boundaries on both sides (so `--all` does not match `--all-lanes`,
/// `--text` does not match `--text-file`, and `set` does not match `settings`).
fn contains_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let after_pos = abs + nlen;
        let after_ok = after_pos == bytes.len() || !is_ident_char(bytes[after_pos]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Returns true if a single line references command `path`.
/// - Single-word top-level commands require `hp <name>` (with word boundaries)
///   so ordinary English words like "set", "open", or "delete" do not match.
/// - Two-word subcommands (`<parent> <child>`) match `hp <parent> <child>`,
///   bare `<parent> <child>`, or `hp <parent>` paired with `` `<child>` `` on
///   the same line (e.g. `` `hp task` — `add`, `move`, ... ``).
fn line_mentions_command(path: &str, line: &str) -> bool {
    if contains_token(line, &format!("hp {path}")) {
        return true;
    }
    if let Some((parent, child)) = path.split_once(' ') {
        if contains_token(line, path) {
            return true;
        }
        if (contains_token(line, &format!("hp {parent}")) || contains_token(line, &format!("`{parent}")))
            && line.contains(&format!("`{child}`"))
        {
            return true;
        }
    }
    false
}

/// Collects the command-scoped text windows in `skill_text` that describe `path`.
/// Each matching line forms a window with any immediately following indented
/// continuation lines; when the match is inside a fenced code block, the window
/// also includes the rest of the code block and any bullet list immediately
/// following it.
fn command_windows(path: &str, skill_text: &str) -> Vec<String> {
    let lines: Vec<&str> = skill_text.lines().collect();
    let mut in_fence = vec![false; lines.len()];
    let mut fenced = false;
    for (i, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            in_fence[i] = true;
        } else {
            in_fence[i] = fenced;
        }
    }

    let mut windows = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !line_mentions_command(path, line) {
            continue;
        }
        let mut buf = String::from(*line);
        if in_fence[i] {
            let mut j = i + 1;
            while j < lines.len() && in_fence[j] {
                buf.push('\n');
                buf.push_str(lines[j]);
                j += 1;
            }
            if j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            while j < lines.len() && (lines[j].starts_with("- ") || lines[j].starts_with("  ")) {
                buf.push('\n');
                buf.push_str(lines[j]);
                j += 1;
            }
        } else {
            let mut j = i + 1;
            while j < lines.len() && lines[j].starts_with("  ") {
                buf.push('\n');
                buf.push_str(lines[j]);
                j += 1;
            }
        }
        windows.push(buf);
    }
    windows
}

/// Returns true if `path` (e.g. `"inbox show"` or `"context"`) is referenced in
/// `skill_text`.
#[cfg(test)]
fn command_mentioned(path: &str, skill_text: &str) -> bool {
    !command_windows(path, skill_text).is_empty()
}

/// Checks the live CLI definition against the embedded `skill/COORDINATOR.md`.
pub fn check_drift() -> Vec<String> {
    check_against(&crate::cli::command(), COORDINATOR_SKILL)
}

/// Runs `hp skill --check`: prints a summary and returns an error (non-zero
/// exit) if any drift is detected.
pub fn run_check() -> Result<()> {
    let missing = check_drift();
    if missing.is_empty() {
        println!("skill/COORDINATOR.md: ok (no CLI drift)");
        return Ok(());
    }
    println!("skill/COORDINATOR.md is missing {} CLI item(s):", missing.len());
    for item in &missing {
        println!("  - {item}");
    }
    bail!("skill/COORDINATOR.md has {} undocumented CLI item(s)", missing.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_against_detects_missing_subcommands_help_and_required_flags() {
        let cmd = crate::cli::command();
        let stripped = "Only `hp context` is mentioned here.";
        let missing = check_against(&cmd, stripped);
        assert!(missing.iter().any(|m| m.contains("--help")), "{missing:?}");
        assert!(missing.iter().any(|m| m.contains("hp lane send")), "{missing:?}");
        assert!(missing.iter().any(|m| m == "flag `--after` on `hp thread start`"), "{missing:?}");
        // Non-critical flags are delegated to `--help` and no longer flagged as drift.
        assert!(!missing.iter().any(|m| m.contains("--section")), "{missing:?}");
    }

    #[test]
    fn check_against_enforces_command_windows_and_word_boundaries() {
        let cmd = crate::cli::command();
        // `--force` appears only on `hp delete`, not `hp inbox done`.
        // `--lane` appears on `hp lane send`, not `--open` (and `--all-lanes` is distinct from `--all`).
        // Plain English "settings" must not satisfy `hp set`.
        let doc = "\
Run `hp <cmd> --help` for full flags.
Use `hp delete <slug> --force`.
Use `hp inbox done <slug> --all-lanes`.
Check your settings first.
";
        let missing = check_against(&cmd, doc);
        assert!(missing.iter().any(|m| m == "flag `--force` on `hp inbox done`"), "{missing:?}");
        assert!(!missing.iter().any(|m| m == "flag `--all-lanes` on `hp inbox done`"), "{missing:?}");
        assert!(missing.iter().any(|m| m == "subcommand `hp set`"), "{missing:?}");
        assert!(!command_mentioned("set", "Check your settings first."));
        assert!(command_mentioned("set", "Run `hp set demo base main`."));
    }

    #[test]
    fn embedded_coordinator_skill_has_no_cli_drift() {
        let missing = check_drift();
        assert!(
            missing.is_empty(),
            "skill/COORDINATOR.md is out of sync with CLI:\n  - {}",
            missing.join("\n  - ")
        );
    }
}
