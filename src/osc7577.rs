//! Native `herdr-core` OSC 7577 resume reporting for `hp-agent`.
//!
//! Matches `herdr-core/crates/herdr-core/src/resume/protocol.rs` byte-for-byte:
//! - Frame: `ESC ] 7577 ; <body> :mac=<64-hex> ST` (total <= 8192 bytes)
//! - `Set`: `pid=<u32>:time=<u64>:argv=<b64>,...[:cwd=<b64>]`
//! - `Clear`: `pid=<u32>:time=<u64>:clear=1`
//! - `mac`: `SHA256(body || ":" || OSC7577_TOKEN)` as lowercase hex
//!
//! Why `hp-agent` reports even for harnesses that may emit their own OSC 7577
//! (such as `pi`): `herdr-core`'s `Resume::choice()` deterministically prefers
//! the outermost ancestor (`hp-agent`) over any descendant process. Reporting
//! `["<hp-agent>", "<harness>", ...]` ensures `herdr-core` relaunches the
//! wrapper on restart, preserving OSC 7501 status reporting and future OSC 7577
//! re-reporting while resuming the exact session.

use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const OPEN: &str = "\x1b]7577;";
const CLOSE: &str = "\x1b\\";
const LIMIT: usize = 8192;
const MAX_ARGV: usize = 64;
const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard RFC 4648 base64 encoding with `=` padding, matching
/// `herdr-core/crates/herdr-core/src/put.rs::encode`.
pub fn b64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { B64[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Computes `SHA256(body || ":" || token)` as 64 lowercase hex digits,
/// matching `herdr-core/crates/herdr-core/src/resume/protocol.rs::mac`.
pub fn mac(body: &[u8], token: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(body);
    hash.update(b":");
    hash.update(token.as_bytes());
    format!("{:x}", hash.finalize())
}

/// Matches `herdr-core/crates/herdr-core/src/resume/protocol.rs::command`:
/// `argv[0]` must be an absolute path or a bare command name (no leading `-`,
/// no path separators, normal component).
pub fn is_valid_command(text: &str) -> bool {
    let path = Path::new(text);
    path.is_absolute()
        || (!text.starts_with('-')
            && !text.chars().any(std::path::is_separator)
            && matches!(path.components().next(), Some(std::path::Component::Normal(_))))
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

fn finish_frame(body: &str, token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    let sig = mac(body.as_bytes(), token);
    let frame = format!("{OPEN}{body}:mac={sig}{CLOSE}");
    (frame.len() <= LIMIT).then_some(frame)
}

/// Formats one signed OSC 7577 `Set` frame, or returns `None` if any field
/// would be rejected by `herdr-core` (invalid pid/time/token/argv/cwd or
/// frame length > 8192 bytes).
pub fn format_set(pid: u32, time: u64, argv: &[String], cwd: Option<&str>, token: &str) -> Option<String> {
    if pid == 0 || time == 0 || argv.is_empty() || argv.len() > MAX_ARGV {
        return None;
    }
    if !is_valid_command(&argv[0]) || argv.iter().any(|arg| has_control(arg)) {
        return None;
    }
    if let Some(dir) = cwd
        && (!Path::new(dir).is_absolute() || has_control(dir))
    {
        return None;
    }

    let encoded_argv: Vec<String> = argv.iter().map(|arg| b64_encode(arg.as_bytes())).collect();
    let mut body = format!("pid={pid}:time={time}:argv={}", encoded_argv.join(","));
    if let Some(dir) = cwd {
        body.push_str(":cwd=");
        body.push_str(&b64_encode(dir.as_bytes()));
    }
    finish_frame(&body, token)
}

/// Formats one signed OSC 7577 `Clear` frame, or returns `None` if `pid`,
/// `time`, or `token` is invalid.
pub fn format_clear(pid: u32, time: u64, token: &str) -> Option<String> {
    if pid == 0 || time == 0 {
        return None;
    }
    let body = format!("pid={pid}:time={time}:clear=1");
    finish_frame(&body, token)
}

/// Best executable path for `hp-agent` itself to put in `argv[0]`.
pub fn hp_agent_exe() -> String {
    if let Ok(exe) = std::env::current_exe()
        && let Some(path) = exe.to_str()
        && is_valid_command(path)
        && !has_control(path)
    {
        return path.to_string();
    }
    if let Some(arg0) = std::env::args().next()
        && is_valid_command(&arg0)
        && !has_control(&arg0)
    {
        return arg0;
    }
    "hp-agent".to_string()
}

/// Builds the full resume `argv` (`[wrapper_exe, child_cmd, child_args...]`).
pub fn build_resume_argv(wrapper_exe: &str, child_args: &[String]) -> Vec<String> {
    let mut argv = Vec::with_capacity(child_args.len() + 1);
    argv.push(wrapper_exe.to_string());
    argv.extend(child_args.iter().cloned());
    argv
}

/// Whether `child_args` (`[cmd, flags...]`) already carries a conversation or
/// session selection flag for `agy` (before any `--` separator).
pub fn agy_has_session_flag(child_args: &[String]) -> bool {
    const FLAGS: [&str; 6] = ["--conversation", "--continue", "--resume", "--session", "-c", "-r"];
    for arg in child_args.iter().skip(1) {
        if arg == "--" {
            break;
        }
        if FLAGS.contains(&arg.as_str())
            || arg.starts_with("--conversation=")
            || arg.starts_with("--resume=")
            || arg.starts_with("--session=")
        {
            return true;
        }
    }
    false
}

/// Returns `resume_argv` (`[wrapper_exe, child_cmd, child_flags...]`) with
/// `--conversation <conversation_id>` injected for `agy` when:
/// - `conversation_id` is a valid `agy` UUIDv4, and
/// - `resume_argv` does not already carry a session/conversation flag.
///
/// Inserts before `--` if a `--` separator is present in the child flags;
/// otherwise appends to the end.
pub fn with_agy_conversation(resume_argv: &[String], conversation_id: &str) -> Vec<String> {
    if resume_argv.len() < 2
        || !crate::harness::is_agy_session_id(conversation_id)
        || agy_has_session_flag(&resume_argv[1..])
    {
        return resume_argv.to_vec();
    }
    let mut out = resume_argv.to_vec();
    let insert_at = out
        .iter()
        .enumerate()
        .skip(2)
        .find_map(|(i, arg)| (arg == "--").then_some(i))
        .unwrap_or(out.len());
    out.insert(insert_at, conversation_id.to_string());
    out.insert(insert_at, "--conversation".to_string());
    out
}

/// Stateful OSC 7577 emitter for a single `hp-agent` process.
pub struct Reporter {
    token: String,
    pid: u32,
    cwd: Option<String>,
    last_time: u64,
}

impl Reporter {
    /// Initializes a reporter when `OSC7577_TOKEN` is set and non-empty;
    /// returns `None` outside `herdr-core` (clean no-op).
    pub fn from_env() -> Option<Self> {
        let token = std::env::var("OSC7577_TOKEN").ok().filter(|t| !t.is_empty())?;
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(str::to_string))
            .filter(|dir| Path::new(dir).is_absolute() && !has_control(dir));
        Some(Self { token, pid: std::process::id(), cwd, last_time: 0 })
    }

    fn now_secs(&mut self) -> u64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let time = now.max(self.last_time);
        self.last_time = time;
        time
    }

    fn write_frame(frame: &str) -> bool {
        let mut out = std::io::stdout();
        out.write_all(frame.as_bytes()).is_ok() && out.flush().is_ok()
    }

    pub fn emit_set(&mut self, argv: &[String]) -> bool {
        let time = self.now_secs();
        let Some(frame) = format_set(self.pid, time, argv, self.cwd.as_deref(), &self.token) else {
            return false;
        };
        Self::write_frame(&frame)
    }

    pub fn emit_clear(&mut self) -> bool {
        let time = self.now_secs();
        let Some(frame) = format_clear(self.pid, time, &self.token) else {
            return false;
        };
        Self::write_frame(&frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";
    const TIME: u64 = 1795543200;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn matches_herdr_core_published_protocol_vectors() {
        // Exact test vectors from `herdr-core/crates/herdr-core/src/resume/protocol.rs`.
        let nvim = format_set(
            74877,
            TIME,
            &vec_s(&["nvim", "-S", "/home/user/.local/state/nvim/sessions/8f2c1d.vim"]),
            None,
            TOKEN,
        )
        .unwrap();
        assert_eq!(
            nvim,
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );

        let lazygit = format_set(
            74877,
            TIME,
            &vec_s(&["lazygit"]),
            Some("/home/user/src/project"),
            TOKEN,
        )
        .unwrap();
        assert_eq!(
            lazygit,
            "\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\"
        );

        let wrapper = format_set(90412, TIME, &vec_s(&["resume-wrap", "ssh", "devbox"]), None, TOKEN).unwrap();
        assert_eq!(
            wrapper,
            "\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\"
        );

        let clear = format_clear(74877, TIME, TOKEN).unwrap();
        assert_eq!(
            clear,
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn rejects_invalid_frames_before_emitting() {
        assert_eq!(format_set(0, TIME, &vec_s(&["hp-agent"]), None, TOKEN), None);
        assert_eq!(format_set(1, 0, &vec_s(&["hp-agent"]), None, TOKEN), None);
        assert_eq!(format_set(1, TIME, &vec_s(&["hp-agent"]), None, ""), None);
        assert_eq!(format_set(1, TIME, &[], None, TOKEN), None);
        // Relative path or leading dash in argv[0] is rejected by herdr-core.
        assert_eq!(format_set(1, TIME, &vec_s(&["./hp-agent"]), None, TOKEN), None);
        assert_eq!(format_set(1, TIME, &vec_s(&["-a"]), None, TOKEN), None);
        // Control characters in args or cwd are rejected.
        assert_eq!(format_set(1, TIME, &vec_s(&["hp-agent", "a\nb"]), None, TOKEN), None);
        assert_eq!(format_set(1, TIME, &vec_s(&["hp-agent"]), Some("/tmp/a\nb"), TOKEN), None);
        // Relative cwd is rejected.
        assert_eq!(format_set(1, TIME, &vec_s(&["hp-agent"]), Some("relative/dir"), TOKEN), None);
        // More than 64 argv entries is rejected.
        let too_many: Vec<String> = std::iter::once("hp-agent".to_string())
            .chain((0..64).map(|i| format!("arg{i}")))
            .collect();
        assert_eq!(format_set(1, TIME, &too_many, None, TOKEN), None);
        // Oversized frame (> 8192 bytes) is rejected.
        let huge = vec_s(&["hp-agent", &"x".repeat(7000)]);
        assert_eq!(format_set(1, TIME, &huge, None, TOKEN), None);
        // Clear validation.
        assert_eq!(format_clear(0, TIME, TOKEN), None);
        assert_eq!(format_clear(1, 0, TOKEN), None);
        assert_eq!(format_clear(1, TIME, ""), None);
    }

    #[test]
    fn resume_argv_preserves_existing_conversation_and_injects_newly_discovered_id() {
        let existing = "11111111-1111-4111-8111-111111111111";
        let discovered = "22222222-2222-4222-9222-222222222222";

        // Fresh launch without --conversation gets it appended.
        let fresh = build_resume_argv("/usr/local/bin/hp-agent", &vec_s(&["agy", "--model", "gemini"]));
        assert_eq!(
            with_agy_conversation(&fresh, discovered),
            vec_s(&["/usr/local/bin/hp-agent", "agy", "--model", "gemini", "--conversation", discovered])
        );

        // If `--` is present in child args, --conversation is inserted before `--`.
        let with_sep = build_resume_argv("/usr/local/bin/hp-agent", &vec_s(&["agy", "--model", "gemini", "--", "hi"]));
        assert_eq!(
            with_agy_conversation(&with_sep, discovered),
            vec_s(&["/usr/local/bin/hp-agent", "agy", "--model", "gemini", "--conversation", discovered, "--", "hi"])
        );

        // Existing `--conversation <id>` is preserved without duplication.
        let pinned = build_resume_argv(
            "/usr/local/bin/hp-agent",
            &vec_s(&["agy", "--conversation", existing, "--model", "gemini"]),
        );
        assert_eq!(with_agy_conversation(&pinned, discovered), pinned);

        // Existing `--conversation=<id>` is preserved without duplication.
        let pinned_eq = build_resume_argv(
            "/usr/local/bin/hp-agent",
            &vec_s(&["agy", &format!("--conversation={existing}")]),
        );
        assert_eq!(with_agy_conversation(&pinned_eq, discovered), pinned_eq);

        // Existing `--continue` / `--resume` / `-c` / `-r` are preserved.
        for flag in ["--continue", "--resume", "-c", "-r"] {
            let cont = build_resume_argv("/usr/local/bin/hp-agent", &vec_s(&["agy", flag]));
            assert_eq!(with_agy_conversation(&cont, discovered), cont, "flag {flag}");
        }

        // Non-UUIDv4 ids (e.g. pi UUIDv7 or hp-* minted) are ignored.
        assert_eq!(with_agy_conversation(&fresh, "019c5e0f-4f9e-7a10-8111-111111111111"), fresh);
        assert_eq!(with_agy_conversation(&fresh, "hp-abcdef123456"), fresh);
        assert_eq!(with_agy_conversation(&fresh, ""), fresh);
    }
}
