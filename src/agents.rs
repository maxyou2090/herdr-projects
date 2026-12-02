//! What the binary knows about launching agents: the 24 harness CLIs it types
//! into a terminal, and the flag each of them needs to resume a native session.
//!
//! `KINDS` is this binary's own list. herdr-core has no notion of an agent
//! kind — it keeps a terminal and reads a program's own status (OSC 7501) — and
//! `hp-agent <kind>` is what turns a kind into a program, so this list is the
//! set `agent start` can write into a pane.
//!
//! The resume table in [`resume_args`] is **maintained by hand**. It came from
//! Herdr 1's session-state page (herdr.dev, "Native agent session restore",
//! 0.9.1) when this binary was a Herdr 1 plugin. In the herdr-core port the
//! core supplied the native session id (the `hp_session` label, read back as
//! `Agent::agent_session`) but it carries no resume table, so nothing upstream
//! keeps these flags current: when a harness renames its resume flag, edit the
//! table here and the test at the bottom of this file. A kind that is not in
//! the table resumes nothing — `open` starts that conversation anew instead of
//! guessing a flag.
//!
//! [`fresh_session_args`] is the other half and is why a coordinator survives a
//! closed Space. Core never writes `hp_session`, so after the herdr-core port no
//! record ever had a session id to resume (`docs/herdr-core-port.md`, t-0082).
//! The fix is to stop waiting for core to report one: `hp` names the session
//! itself, writes the id into the coordinator record **before** the agent starts,
//! and passes it on every launch. A harness that answers "open the session with
//! this id, create it when it does not exist" can then be resumed by id alone —
//! and that is one flag, not two: the `--session-id <id>` of [`fresh_session_args`]
//! opens an existing session or creates it, so the first `open` and every later
//! one use the same argument.
//!
//! Each entry of that table is a flag verified against the harness's own
//! `--help` on this machine, never from memory: pi's `--session-id <id>` does
//! exactly the "existing or new" thing. Harnesses verified to have no such flag
//! (codex, agy) and harnesses not checked at all stay out of it, which keeps
//! today's behaviour for them: no id recorded, a fresh conversation each time.
//!
//! pi needs one further distinction, in [`resume_args`]: **what the recorded
//! value is** picks the flag, because the two are not interchangeable. An id
//! `hp` minted is opened with `--session-id` (existing or new); a path a record
//! from before the port holds — pi's sessions are
//! `/Users/…/2026-11-06T03-59-43-694Z_01a1af03.jsonl` — is opened with
//! `--session`. `pi --session hp-<12 hex>` is not a resume at all: pi answers
//! "No session found matching" and exits when that session file does not exist
//! yet, which `hp-agent` had already reported as started (2026-11-21, my-net).

#[allow(unused_imports)]
pub use crate::harness::{
    EffortFlag, EffortSpec, HarnessSpec, ResumePolicy, SPECS, canonical_kind, is_kind, is_model_name, spec,
};

pub const KINDS: [&str; 24] = [
    "pi", "claude", "codex", "gemini", "cursor", "devin", "agy", "cline", "omp", "mastracode", "opencode", "copilot", "kimi", "kiro", "droid",
    "amp", "grok", "hermes", "kilo", "qodercli", "qwen", "letta", "maki", "muse",
];

/// The arguments that resume a native session `id` for `kind`, or `None` for
/// a kind whose resume flag this table does not name (see the module comment:
/// these are each harness CLI's own flag, kept by hand, not a core-provided
/// table).
///
/// pi is the one kind whose flag depends on the value: an id `hp` minted (see
/// [`is_minted_session`]) is opened with `--session-id`, existing or new, and a
/// path from a record made before the port with `--session`.
pub fn resume_args(kind: &str, id: &str) -> Option<Vec<String>> {
    if id.is_empty() || id.starts_with('-') {
        return None;
    }
    let policy = spec(kind)?.resume;
    let args: Vec<String> = match policy {
        ResumePolicy::None => return None,
        ResumePolicy::Flag(flag) => vec![flag.into(), id.into()],
        ResumePolicy::Equals(flag) => vec![format!("{flag}={id}")],
        // `pi --session hp-<12 hex>` says "No session found matching" while the
        // session file does not exist yet (pi writes it after the first turn),
        // exits, and leaves the pane at a shell — while `hp-agent` had already
        // reported a status, so `open` believed it started (2026-11-21).
        ResumePolicy::Pi => vec![if is_minted_session(id) { "--session-id".into() } else { "--session".into() }, id.into()],
        // `agy --conversation <id>` silently ignores unknown ids (printing a
        // warning and staying alive with a fresh UUIDv4 on the first message).
        // `agy` only generates UUIDv4 ids, while leftover `pi` records carry
        // `hp-*` minted ids, `.jsonl` paths, or UUIDv7 ids — reject all of them.
        ResumePolicy::AgyUuidV4 => {
            if !is_agy_session_id(id) {
                return None;
            }
            vec!["--conversation".into(), id.into()]
        }
    };
    Some(args)
}

/// Whether a recorded session value is an id `hp` named itself
/// ([`session_id`], `hp-<12 hex>`) rather than a path from a record made before
/// the port (pi's are `/Users/…/2026-11-06T03-59-43-694Z_01a1af03.jsonl`). Only
/// the shape answers: an id never holds a separator, a path always does.
pub fn is_minted_session(value: &str) -> bool {
    value.starts_with("hp-") && !value.contains('/') && !value.contains('\\')
}

/// Whether `value` is a canonical 36-character RFC 4122 / RFC 9562 UUID
/// (`8-4-4-4-12` ASCII hex digits separated by `-`).
pub fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        let dash = matches!(i, 8 | 13 | 18 | 23);
        if dash {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Whether `value` is a canonical UUIDv4 (version nibble `'4'`, RFC 4122
/// variant nibble `'8'|'9'|'a'|'b'`), which is the format `agy` generates for
/// conversations. Rejects `hp-*` minted ids, paths, non-UUID strings, and
/// `pi`'s UUIDv7 session ids (`xxxxxxxx-xxxx-7xxx-...`).
pub fn is_agy_session_id(value: &str) -> bool {
    if !is_uuid(value) {
        return false;
    }
    let bytes = value.as_bytes();
    bytes[14] == b'4' && matches!(bytes[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
}

/// The arguments that open the session `id` for `kind`, creating it when it does
/// not exist yet — the flag a harness uses to accept an id from its caller.
/// `None` for every kind whose CLI has no such flag (see the module comment:
/// each entry is verified by hand).
///
/// "Open, creating it when it is missing" is also what makes it the resume flag
/// for such an id ([`resume_args`]): one id, one argument, first launch or
/// hundredth.
pub fn fresh_session_args(kind: &str, id: &str) -> Option<Vec<String>> {
    if id.is_empty() || id.starts_with('-') {
        return None;
    }
    let flag = spec(kind)?.fresh_session_flag?;
    Some(vec![flag.into(), id.into()])
}

/// The session id `hp` hands a coordinator whose harness accepts one:
/// `hp-<12 hex>`. Made from the nanosecond clock, this process's pid and a
/// counter through a digest, so two coordinators started in the same second —
/// or in the same process — differ, and no crate is added for it.
pub fn session_id() -> String {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    let calls = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mixed = format!("{}:{nanos}:{calls}", std::process::id());
    format!("hp-{}", &crate::thread::sha256_hex(mixed.as_bytes())[..12])
}

/// Splits a thread's or coordinator's `--agent-arg` values into the model
/// flags they may carry and everything else, read as pairs: `--model NAME`
/// and `--model=NAME` for every kind, plus any harness-specific short model
/// flag (`-m NAME` for Codex). Any other launch flag belongs in the user's own
/// `*_agent_args` safety settings, so an agent can never widen another agent's
/// powers.
pub fn split_model_args(kind: &str, args: &[String]) -> (Vec<String>, Vec<String>) {
    let short_flag = spec(kind).and_then(|s| s.short_model_flag);
    let (mut allowed, mut refused) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let is_flag = arg == "--model" || short_flag.is_some_and(|flag| arg == flag);
        if is_flag && args.get(i + 1).is_some_and(|v| is_model_name(v)) {
            allowed.extend([arg.clone(), args[i + 1].clone()]);
            i += 2;
            continue;
        }
        if arg.strip_prefix("--model=").is_some_and(is_model_name) {
            allowed.push(arg.clone());
        } else {
            refused.push(arg.clone());
        }
        i += 1;
    }
    (allowed, refused)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn agent_args_carry_only_a_model_flag() {
        for kind in ["claude", "codex", "gemini", "opencode", "cursor", "copilot"] {
            for args in [&["--model", "opus"][..], &["--model=gpt-5.5"], &["--model", "anthropic/claude-sonnet-5"], &["--model", "claude-opus-5-5[1m]"], &[]] {
                assert_eq!(split_model_args(kind, &strings(args)), (strings(args), vec![]), "{kind} {args:?}");
            }
        }
        assert_eq!(split_model_args("codex", &strings(&["-m", "gpt-5.5"])), (strings(&["-m", "gpt-5.5"]), vec![]));
        assert_eq!(split_model_args("claude", &strings(&["-m", "opus"])), (vec![], strings(&["-m", "opus"])));

        let refused = |args: &[&str]| split_model_args("claude", &strings(args));
        assert_eq!(refused(&["--dangerously-skip-permissions"]), (vec![], strings(&["--dangerously-skip-permissions"])));
        assert_eq!(split_model_args("codex", &strings(&["--yolo"])), (vec![], strings(&["--yolo"])));
        assert_eq!(refused(&["--model"]), (vec![], strings(&["--model"])));
        assert_eq!(refused(&["--model", "--foo"]), (vec![], strings(&["--model", "--foo"])));
        assert_eq!(refused(&["--model", "x", "--extra"]), (strings(&["--model", "x"]), strings(&["--extra"])));
        assert_eq!(refused(&["--model="]), (vec![], strings(&["--model="])));
        assert_eq!(refused(&["--model=-x"]), (vec![], strings(&["--model=-x"])));
        assert_eq!(refused(&["--model", "a b"]), (vec![], strings(&["--model", "a b"])));
        assert_eq!(refused(&["--model", "$(id)"]), (vec![], strings(&["--model", "$(id)"])));
        assert_eq!(refused(&["opus"]), (vec![], strings(&["opus"])));
    }

    #[test]
    fn a_fresh_session_flag_is_only_the_kinds_this_table_holds() {
        assert_eq!(fresh_session_args("pi", "hp-0123456789ab").unwrap(), ["--session-id", "hp-0123456789ab"]);
        // Verified to have no caller-chosen id on start: they must stay out.
        for kind in ["codex", "agy", "claude", "gemini", "opencode"] {
            assert_eq!(fresh_session_args(kind, "hp-0123456789ab"), None, "{kind}");
        }
        assert_eq!(fresh_session_args("pi", ""), None);
        assert_eq!(fresh_session_args("pi", "--dangerous"), None);
    }

    /// pi accepts letters, digits, `.`, `_`, `-` and demands a letter or digit at
    /// both ends: an id outside that rule would make `open` fail to start at all.
    #[test]
    fn a_generated_session_id_is_one_pi_accepts_and_differs_each_time() {
        let first = session_id();
        let second = session_id();
        assert!(first.starts_with("hp-"), "{first}");
        assert_eq!(first.len(), "hp-".len() + 12, "{first}");
        assert!(first.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "{first}");
        assert!(first.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()), "{first}");
        assert!(first.chars().last().is_some_and(|c| c.is_ascii_alphanumeric()), "{first}");
        assert_ne!(first, second, "two coordinators in the same second must not share an id");
    }

    #[test]
    fn resume_arguments_are_the_harness_flags_this_table_holds() {
        assert_eq!(resume_args("claude", "abc").unwrap(), ["--resume", "abc"]);
        assert_eq!(resume_args("codex", "abc").unwrap(), ["resume", "abc"]);
        assert_eq!(resume_args("opencode", "abc").unwrap(), ["--session", "abc"]);
        assert_eq!(resume_args("copilot", "abc").unwrap(), ["--resume=abc"]);
        assert_eq!(resume_args("gemini", "abc"), None);
        assert_eq!(resume_args("claude", ""), None);
        assert_eq!(resume_args("claude", "--dangerous"), None);
        assert!(is_kind("claude") && !is_kind("chatgpt"));
        assert_eq!(KINDS.len(), 24);
    }

    /// pi's two shapes, and only pi's: an id `hp` minted is `--session-id` (open
    /// it, create it when missing), the path a record from before the port holds
    /// is `--session`. Getting this backwards is the 2026-11-21 my-net failure:
    /// `pi --session hp-<12 hex>` finds no session, exits, and the pane is back
    /// at a shell while `open` reports a coordinator that started.
    #[test]
    fn pi_resumes_a_minted_id_by_id_and_an_old_path_by_path() {
        assert_eq!(resume_args("pi", "hp-0123456789ab").unwrap(), ["--session-id", "hp-0123456789ab"]);
        let path = "/Users/maxyou/.pi/agent/sessions/--Users-maxyou-.herdr-projects-my-net--/2026-11-06T03-59-43-694Z_01a1af03.jsonl";
        assert_eq!(resume_args("pi", path).unwrap(), ["--session", path]);
        assert_eq!(resume_args("pi", "old.jsonl").unwrap(), ["--session", "old.jsonl"], "no separator, but a file name is a path");
        assert!(!is_minted_session(path) && !is_minted_session("old.jsonl"), "a path is never an id");
        assert!(is_minted_session("hp-0123456789ab") && is_minted_session(&session_id()), "and an id is what hp makes");
        // The kinds that share pi's flag stay on it: their ids are not hp's.
        for kind in ["opencode", "kimi", "kilo"] {
            assert_eq!(resume_args(kind, "hp-0123456789ab").unwrap(), ["--session", "hp-0123456789ab"], "{kind}");
        }
        assert_eq!(resume_args("pi", "hp-0123456789ab"), fresh_session_args("pi", "hp-0123456789ab"), "one flag, first launch or later one");
    }

    #[test]
    fn canonical_kind_normalizes_antigravity_to_agy() {
        assert_eq!(canonical_kind("antigravity"), "agy");
        assert_eq!(canonical_kind("agy"), "agy");
        assert_eq!(canonical_kind("claude"), "claude");
        assert_eq!(canonical_kind(""), "");
    }

    #[test]
    fn agy_resume_args_only_accepts_uuid_v4() {
        let valid_lower = "cdc0a506-f69e-4fa1-85e6-714da113562b";
        let valid_upper = "58210F08-DBE3-4016-AB49-8D8D93EC6F4E";
        assert_eq!(resume_args("agy", valid_lower).unwrap(), ["--conversation", valid_lower]);
        assert_eq!(resume_args("agy", valid_upper).unwrap(), ["--conversation", valid_upper]);
        assert!(is_agy_session_id(valid_lower) && is_agy_session_id(valid_upper));

        // Leftover pi UUIDv7, minted hp-* id, paths, flags, and malformed strings are rejected.
        for bad in [
            "01a1fc05-6265-740e-b957-dd416decd412",
            "01a1fc04-9f81-74e7-aad1-c38bab990b44",
            "hp-0123456789ab",
            "/Users/maxyou/.pi/agent/sessions/demo.jsonl",
            "C:\\sessions\\demo.jsonl",
            "abc",
            "--conversation",
            "",
            // Wrong variant nibble (not 8/9/a/b)
            "cdc0a506-f69e-4fa1-05e6-714da113562b",
            // Non-hex char
            "gdc0a506-f69e-4fa1-85e6-714da113562b",
        ] {
            assert_eq!(resume_args("agy", bad), None, "must reject `{bad}`");
            assert!(!is_agy_session_id(bad), "must not match agy UUIDv4: `{bad}`");
        }
        // `is_uuid` still recognizes UUIDv7 as a valid UUID even though `agy` rejects it.
        assert!(is_uuid("01a1fc05-6265-740e-b957-dd416decd412"));
    }

    #[test]
    fn harness_spec_registry_is_complete_and_consistent_across_subsystems() {
        use std::collections::HashSet;

        // 1. SPECS matches KINDS 1-to-1 in order, with unique kinds and non-colliding aliases.
        let spec_kinds: Vec<&str> = SPECS.iter().map(|s| s.kind).collect();
        assert_eq!(spec_kinds, KINDS.to_vec(), "SPECS and KINDS must stay in lockstep");
        let mut seen_kinds = HashSet::new();
        let mut seen_aliases = HashSet::new();
        for s in &SPECS {
            assert!(seen_kinds.insert(s.kind), "duplicate kind `{}` in SPECS", s.kind);
            assert_eq!(canonical_kind(s.kind), s.kind);
            assert!(is_kind(s.kind));
            for &alias in s.aliases {
                assert!(seen_aliases.insert(alias), "duplicate alias `{alias}` in SPECS");
                assert!(!is_kind(alias), "alias `{alias}` must not collide with a canonical kind");
                assert_eq!(canonical_kind(alias), s.kind, "alias `{alias}` must map to `{}`", s.kind);
                assert_eq!(spec(alias).map(|found| found.kind), Some(s.kind));
            }
        }

        // 2. Every adapted primary harness is registered with complete capabilities across
        //    profiles, safety, prompt_box, and OSC 7501 self-reporting metadata.
        for kind in ["agy", "pi", "codex", "claude", "gemini", "cursor", "opencode"] {
            let s = spec(kind).unwrap_or_else(|| panic!("adapted harness `{kind}` missing from SPECS"));
            assert!(s.prompt_box, "adapted harness `{kind}` must declare prompt_box support");
            assert!(crate::prompt_box::knows(kind), "prompt_box::knows must recognize `{kind}`");
            assert!(crate::safety::yolo_flags(kind).is_some(), "adapted harness `{kind}` must declare yolo_flags");
            for &alias in s.aliases {
                assert!(crate::prompt_box::knows(alias), "prompt_box::knows must recognize alias `{alias}` of `{kind}`");
            }
        }

        // 3. Every harness declaring prompt_box support actually has a working prompt_box parser,
        //    and every effort/yolo/executable entry round-trips through profiles & safety.
        for s in &SPECS {
            assert_eq!(crate::prompt_box::knows(s.kind), s.prompt_box, "prompt_box::knows mismatch for `{}`", s.kind);
            assert_eq!(crate::safety::yolo_flags(s.kind), s.yolo_flags, "safety::yolo_flags mismatch for `{}`", s.kind);
            assert_eq!(crate::profiles::executable(s.kind), s.executable_name(), "profiles::executable mismatch for `{}`", s.kind);
            assert_eq!(
                crate::profiles::effort_values(s.kind),
                s.effort.map(|e| e.values),
                "profiles::effort_values mismatch for `{}`",
                s.kind
            );
            if let Some(effort) = s.effort {
                assert!(!effort.values.is_empty(), "`{}` effort spec has no allowed values", s.kind);
                let first = effort.values[0];
                let formatted = crate::profiles::typed_args(s.kind, "", first)
                    .unwrap_or_else(|e| panic!("typed_args failed for `{}` effort `{first}`: {e}", s.kind));
                assert_eq!(formatted, effort.flag.format_args(first), "effort args mismatch for `{}`", s.kind);
            }
            if s.prompt_box {
                let sample = match s.kind {
                    "agy" => "─".repeat(40) + "\n> draft\n" + &"─".repeat(40) + "\n",
                    "claude" => "─".repeat(40) + "\n❯ draft\n" + &"─".repeat(40) + "\n",
                    "codex" => "  › draft\n".to_string(),
                    "cursor" => "  → draft\n".to_string(),
                    "gemini" => "│ > draft │\n╰──────────╯\n".to_string(),
                    "opencode" => "┃  draft\n┃\n╹▀▀▀▀▀▀▀▀▀▀\n".to_string(),
                    "pi" => "─".repeat(40) + "\ndraft\n" + &"─".repeat(40) + "\n",
                    other => panic!("prompt_box = true for `{other}` without a sample screen in completeness test"),
                };
                assert_eq!(
                    crate::prompt_box::check(s.kind, &sample),
                    crate::prompt_box::Draft::Typed,
                    "prompt_box parser missing or broken for `{}`",
                    s.kind
                );
            }
        }

        // 4. Known self-reporting OSC 7501 harnesses (and their aliases) are flagged consistently.
        assert!(crate::harness::is_self_reporting_7501("pi"));
        assert!(crate::harness::is_self_reporting_7501("agy"));
        assert!(crate::harness::is_self_reporting_7501("antigravity"));
        assert!(!crate::harness::is_self_reporting_7501("claude"));
        assert!(!crate::harness::is_self_reporting_7501("codex"));
    }
}
