//! Single static capability registry for every coding-agent harness `hp` and
//! `hp-agent` know about.
//!
//! Keeping aliases, OSC 7501 self-reporting, yolo flags, reasoning-effort
//! flags, resume/fresh-session policies, trust-screen phrases, and prompt-box
//! support in one table prevents drift when adding or updating a harness.
//!
//! This module depends only on `std` so both the `hp` and `hp-agent` binaries
//! compile it directly.

/// How a harness CLI accepts a reasoning-effort value on launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortFlag {
    /// Two arguments: `[flag, effort]` (for example `--effort high` or `--thinking high`).
    Option(&'static str),
    /// Codex's `-c model_reasoning_effort="<effort>"`.
    CodexConfig,
}

impl EffortFlag {
    pub fn format_args(self, effort: &str) -> Vec<String> {
        match self {
            EffortFlag::Option(flag) => vec![flag.to_string(), effort.to_string()],
            EffortFlag::CodexConfig => vec!["-c".to_string(), format!("model_reasoning_effort=\"{effort}\"")],
        }
    }
}

/// A harness's reasoning-effort flag and the values it accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffortSpec {
    pub flag: EffortFlag,
    pub values: &'static [&'static str],
}

/// How a harness CLI resumes a previously recorded native session id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumePolicy {
    /// No known resume flag; `open` starts a fresh conversation.
    None,
    /// Two separate arguments: `[flag, id]` (e.g. `["--resume", id]`, `["resume", id]`,
    /// `["--session", id]`, `["--conversation", id]`, `["--thread", id]`).
    Flag(&'static str),
    /// Single `flag=id` argument (e.g. `--resume=<id>`).
    Equals(&'static str),
    /// `pi`: `--session-id <id>` for `hp-*` minted ids (open or create),
    /// `--session <path>` for legacy `.jsonl` session paths.
    Pi,
    /// `agy`: `--conversation <id>` only when `id` is a canonical UUIDv4;
    /// rejects leftover `pi` UUIDv7 / `hp-*` / path records.
    AgyUuidV4,
}

/// Static capability descriptor for one agent harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessSpec {
    /// Canonical `hp` agent kind (e.g. `"agy"`, `"pi"`, `"claude"`).
    pub kind: &'static str,
    /// Alternate names (such as OSC 7501 `app` names) that map to `kind`
    /// (for example `"antigravity"` -> `"agy"`).
    pub aliases: &'static [&'static str],
    /// Executable name on `PATH` when it differs from `kind` (`cursor-agent`, `kiro-cli`).
    pub executable: Option<&'static str>,
    /// Whether the harness emits OSC 7501 status natively, so `hp-agent` must
    /// not poll its screen and emit competing status updates.
    pub self_reporting_7501: bool,
    /// Skip-permissions flag(s) for yolo mode, `Some(&[])` when the harness
    /// never prompts for permissions (`pi`), or `None` when unknown.
    pub yolo_flags: Option<&'static [&'static str]>,
    /// Reasoning-effort launch flag and allowed values, or `None` when the
    /// harness has no launch flag for effort.
    pub effort: Option<EffortSpec>,
    /// Optional short model flag in addition to `--model` (Codex accepts `-m`).
    pub short_model_flag: Option<&'static str>,
    /// How to resume an existing native session id.
    pub resume: ResumePolicy,
    /// Flag that opens a caller-chosen session id, creating it if missing
    /// (verified by hand against each harness's `--help`).
    pub fresh_session_flag: Option<&'static str>,
    /// Fixed phrases that identify this harness's trust / hooks-review screens.
    pub trust_screen_phrases: &'static [&'static str],
    /// Whether `prompt_box` can locate and inspect this harness's input box.
    pub prompt_box: bool,
    /// Fixed placeholder prefixes drawn in an empty input box.
    pub prompt_box_placeholders: &'static [&'static str],
}

impl HarnessSpec {
    const fn basic(kind: &'static str) -> Self {
        HarnessSpec {
            kind,
            aliases: &[],
            executable: None,
            self_reporting_7501: false,
            yolo_flags: None,
            effort: None,
            short_model_flag: None,
            resume: ResumePolicy::None,
            fresh_session_flag: None,
            trust_screen_phrases: &[],
            prompt_box: false,
            prompt_box_placeholders: &[],
        }
    }

    pub const fn executable_name(&self) -> &'static str {
        match self.executable {
            Some(exe) => exe,
            None => self.kind,
        }
    }
}

/// All 25 harnesses known to `hp`, in Herdr's canonical listing order.
pub const SPECS: [HarnessSpec; 25] = [
    HarnessSpec {
        self_reporting_7501: true,
        yolo_flags: Some(&[]),
        effort: Some(EffortSpec {
            flag: EffortFlag::Option("--thinking"),
            values: &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
        }),
        resume: ResumePolicy::Pi,
        fresh_session_flag: Some("--session-id"),
        prompt_box: true,
        ..HarnessSpec::basic("pi")
    },
    HarnessSpec {
        yolo_flags: Some(&["--dangerously-skip-permissions"]),
        effort: Some(EffortSpec {
            flag: EffortFlag::Option("--effort"),
            values: &["low", "medium", "high", "xhigh", "max"],
        }),
        resume: ResumePolicy::Flag("--resume"),
        trust_screen_phrases: &[
            "Quick safety check: Is this a project you created or one you trust",
            "Do you trust the files in this folder?",
            "Yes, I trust this folder",
            "Yes, I trust these settings",
        ],
        prompt_box: true,
        ..HarnessSpec::basic("claude")
    },
    HarnessSpec {
        yolo_flags: Some(&["--dangerously-bypass-approvals-and-sandbox"]),
        effort: Some(EffortSpec {
            flag: EffortFlag::CodexConfig,
            values: &["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
        }),
        short_model_flag: Some("-m"),
        resume: ResumePolicy::Flag("resume"),
        trust_screen_phrases: &[
            "Trust this folder?",
            "Do you trust the contents of this directory?",
            "Hooks need review",
            "Trust all and continue",
            "Your trust decision will be saved",
        ],
        prompt_box: true,
        prompt_box_placeholders: &["Ask Codex to do anything"],
        ..HarnessSpec::basic("codex")
    },
    HarnessSpec {
        yolo_flags: Some(&["--yolo"]),
        trust_screen_phrases: &["Do you trust this folder?"],
        prompt_box: true,
        prompt_box_placeholders: &["Type your message or @path/to/file"],
        ..HarnessSpec::basic("gemini")
    },
    HarnessSpec {
        executable: Some("cursor-agent"),
        yolo_flags: Some(&["--force"]),
        resume: ResumePolicy::Flag("--resume"),
        trust_screen_phrases: &["Workspace Trust Required"],
        prompt_box: true,
        prompt_box_placeholders: &["Plan, search, build anything"],
        ..HarnessSpec::basic("cursor")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--resume"),
        ..HarnessSpec::basic("devin")
    },
    HarnessSpec {
        aliases: &["antigravity"],
        self_reporting_7501: true,
        yolo_flags: Some(&["--dangerously-skip-permissions"]),
        effort: Some(EffortSpec {
            flag: EffortFlag::Option("--effort"),
            values: &["low", "medium", "high", "xhigh", "max"],
        }),
        resume: ResumePolicy::AgyUuidV4,
        trust_screen_phrases: &["Do you trust the contents of this project?"],
        prompt_box: true,
        ..HarnessSpec::basic("agy")
    },
    HarnessSpec::basic("cline"),
    HarnessSpec {
        effort: Some(EffortSpec {
            flag: EffortFlag::Option("--thinking"),
            values: &["off", "minimal", "low", "medium", "high", "xhigh", "max", "auto"],
        }),
        resume: ResumePolicy::Equals("--resume"),
        ..HarnessSpec::basic("omp")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--thread"),
        ..HarnessSpec::basic("mastracode")
    },
    HarnessSpec {
        yolo_flags: Some(&["--auto"]),
        resume: ResumePolicy::Flag("--session"),
        prompt_box: true,
        prompt_box_placeholders: &["Ask anything…"],
        ..HarnessSpec::basic("opencode")
    },
    HarnessSpec {
        yolo_flags: Some(&["--allow-all-tools"]),
        effort: Some(EffortSpec {
            flag: EffortFlag::Option("--effort"),
            values: &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
        }),
        resume: ResumePolicy::Equals("--resume"),
        trust_screen_phrases: &["Confirm folder trust"],
        ..HarnessSpec::basic("copilot")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--session"),
        ..HarnessSpec::basic("kimi")
    },
    HarnessSpec {
        executable: Some("kiro-cli"),
        ..HarnessSpec::basic("kiro")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--resume"),
        ..HarnessSpec::basic("droid")
    },
    HarnessSpec {
        yolo_flags: Some(&["--dangerously-allow-all"]),
        ..HarnessSpec::basic("amp")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--resume"),
        ..HarnessSpec::basic("grok")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--resume"),
        ..HarnessSpec::basic("hermes")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--session"),
        ..HarnessSpec::basic("kilo")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--resume"),
        ..HarnessSpec::basic("qodercli")
    },
    HarnessSpec {
        yolo_flags: Some(&["--yolo"]),
        resume: ResumePolicy::Flag("--resume"),
        trust_screen_phrases: &["Do you trust this folder?"],
        ..HarnessSpec::basic("qwen")
    },
    HarnessSpec {
        resume: ResumePolicy::Flag("--conversation"),
        ..HarnessSpec::basic("letta")
    },
    HarnessSpec::basic("maki"),
    HarnessSpec::basic("muse"),
    HarnessSpec {
        aliases: &["cbc", "codebuddy-code"],
        self_reporting_7501: true,
        yolo_flags: Some(&["--dangerously-skip-permissions"]),
        effort: Some(EffortSpec {
            flag: EffortFlag::Option("--effort"),
            values: &["minimal", "low", "medium", "high", "xhigh", "max"],
        }),
        resume: ResumePolicy::Flag("--session-id"),
        fresh_session_flag: Some("--session-id"),
        trust_screen_phrases: &[
            "Do you trust the files in this folder?",
            "CodeBuddy Code may read, write, or execute files",
            "Trust folder only",
        ],
        prompt_box: true,
        prompt_box_placeholders: &["Coordinate tasks"],
        ..HarnessSpec::basic("codebuddy")
    },
];

/// Looks up a harness by canonical `kind`, any registered alias
/// (e.g. `"antigravity"` -> `agy`'s spec), or its executable name
/// (e.g. `"cursor-agent"` -> `cursor`'s spec).
pub fn spec(name: &str) -> Option<&'static HarnessSpec> {
    SPECS
        .iter()
        .find(|s| s.kind == name || s.aliases.contains(&name) || s.executable == Some(name))
}

/// Normalizes a harness's self-reported OSC 7501 `app` name or alias to `hp`'s
/// canonical agent kind (for example, `"antigravity"` -> `"agy"`).
pub fn canonical_kind(raw: &str) -> &str {
    spec(raw).map(|s| s.kind).unwrap_or(raw)
}

/// Whether `kind` is one of the 25 canonical harness kinds.
pub fn is_kind(kind: &str) -> bool {
    SPECS.iter().any(|s| s.kind == kind)
}

/// Whether `name` (canonical kind or alias) natively emits OSC 7501 status.
#[allow(dead_code)]
pub fn is_self_reporting_7501(name: &str) -> bool {
    spec(name).is_some_and(|s| s.self_reporting_7501)
}

/// Whether `value` looks like a model name: `opus`, `gpt-5.5`,
/// `anthropic/claude-sonnet-5`, `claude-opus-5-5[1m]`. Never a flag.
pub fn is_model_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('-')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || "._-/:@+[]".contains(c))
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
