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
    "thread adopt",
    "thread stop",
];

/// Global or standard flags never required to appear in `COORDINATOR.md`.
const IGNORED_GLOBAL_FLAGS: &[&str] = &["--help", "--version", "--root", "--session"];

/// Specific `(subcommand_path, long_flag)` pairs that are rare, user-only, or
/// terminal-interactive and intentionally omitted from `COORDINATOR.md`.
const IGNORED_COMMAND_FLAGS: &[(&str, &str)] = &[
    ("open", "--tab"),
    ("open", "--rebind"),
    ("open", "--lane-name"),
    ("overview", "--wait"),
    ("profile list", "--project"),
    ("profile list", "--names"),
    ("lane list", "--json"),
    ("thread audit", "--json"),
    ("thread resolve", "--keep-worktree"),
    ("thread resolve", "--skip-copy"),
    ("thread resolve", "--discard-uncopied"),
    ("sweep", "--yes"),
    ("routine toggle", "--on"),
];

/// Checks `cmd` (the `clap::Command` tree) against `skill_text` and returns
/// human-readable drift entries for any coordinator-facing subcommand or
/// notable `--flag` missing from `skill_text`.
pub fn check_against(cmd: &Command, skill_text: &str) -> Vec<String> {
    let mut missing = Vec::new();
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
        return;
    }

    // Leaf command: check that its command path appears in the skill text.
    if !command_mentioned(path, skill_text) {
        missing.push(format!("subcommand `hp {path}`"));
    }

    // Check notable long flags on this leaf command.
    for arg in cmd.get_arguments() {
        let Some(long) = arg.get_long() else {
            continue;
        };
        let flag = format!("--{long}");
        if IGNORED_GLOBAL_FLAGS.contains(&flag.as_str()) {
            continue;
        }
        if IGNORED_COMMAND_FLAGS.contains(&(path, flag.as_str())) {
            continue;
        }
        if !skill_text.contains(&flag) {
            missing.push(format!("flag `{flag}` on `hp {path}`"));
        }
    }
}

/// Returns true if `path` (e.g. `"inbox show"` or `"context"`) is referenced in
/// `skill_text`, accepting either the exact path or `hp <path>`.
fn command_mentioned(path: &str, skill_text: &str) -> bool {
    if skill_text.contains(path) {
        return true;
    }
    // Also allow forms like `hp task` followed by the subcommand name in a list,
    // e.g. `hp task` — `add`, `move`, ..., `notes`, or `lane close`/`open`.
    if let Some((parent, child)) = path.split_once(' ') {
        let slash = format!("lane {child}");
        if parent == "lane" && skill_text.contains(&slash) {
            return true;
        }
        let backtick_child = format!("`{child}`");
        if skill_text.contains(&format!("hp {parent}")) && skill_text.contains(&backtick_child) {
            return true;
        }
    }
    false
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
    fn check_against_detects_missing_subcommands_and_flags() {
        let cmd = crate::cli::command();
        let stripped = "Only `hp context` is mentioned here.";
        let missing = check_against(&cmd, stripped);
        assert!(missing.iter().any(|m| m.contains("hp lane send")), "{missing:?}");
        assert!(missing.iter().any(|m| m.contains("--after")), "{missing:?}");
        assert!(missing.iter().any(|m| m.contains("--section")), "{missing:?}");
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
