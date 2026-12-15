//! A thread stuck on a failed retry: its agent gave up mid-turn, the pane
//! sits idle with the failure still on its screen, and no report is coming.
//! Nothing else would ever reach the coordinator about it, so the ticker
//! reads idle panes for these lines and reports what it sees.

/// Lowercase fragments of the lines harnesses print when they stop retrying.
/// Matched against plain screen text, so only harnesses' own final words fit;
/// extend the list as other harnesses are seen to give up.
const PHRASES: &[&str] = &[
    // pi
    "retry failed after",
];

/// The first screen line carrying a failed retry, with escape sequences
/// dropped, or `None`. The line itself is the report's signature: the same
/// failure reports once, a different one reports again.
pub fn retry_failure(screen: &str) -> Option<String> {
    crate::trust_screen::plain_text(screen)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| PHRASES.iter().any(|phrase| line.to_lowercase().contains(phrase)))
        .map(|line| line.chars().take(200).collect())
}

/// Lowercase substrings of unambiguous transient network errors.
const TRANSIENT_NETWORK_PHRASES: &[&str] = &[
    "there was a network issue connecting to the server",
    "eligibility check failed: get \"",
    "econnreset",
    "econnrefused",
    "econnaborted",
    "etimedout",
    "enotfound",
    "eai_again",
    "ehostunreach",
    "enetunreach",
    "enetdown",
    "eaddrnotavail",
    "epipe",
    "connection reset",
    "connection refused",
    "broken pipe",
    "network error",
    "network is unreachable",
    "no route to host",
    "fetch failed",
    "dial tcp",
    "dial udp",
    "tls handshake timeout",
    "unexpected eof",
    "context deadline exceeded",
    "socket hang up",
    "stream disconnected",
    "upstream_stream_read_error",
    "unable to forward upstream",
    "other side closed",
];

/// Lowercase substrings of unambiguous transient upstream 5xx / overload errors.
const TRANSIENT_UPSTREAM_PHRASES: &[&str] = &[
    "prefill_cap_refused",
    "overloaded_error",
    "500 internal server error",
    "502 bad gateway",
    "503 service unavailable",
    "504 gateway timeout",
    "529 overloaded",
    "bad gateway",
    "service unavailable",
    "gateway timeout",
    "internal server error",
    "server is overloaded",
    "api is overloaded",
    "temporarily overloaded",
];

/// HTTP / status-anchored transient 5xx & overload patterns, matched with
/// non-alphanumeric boundaries so e.g. `http 5000` never false-matches.
const TRANSIENT_UPSTREAM_HTTP_PATTERNS: &[&str] = &[
    "http 500",
    "http 502",
    "http 503",
    "http 504",
    "http 529",
    "http/1.1 500",
    "http/1.1 502",
    "http/1.1 503",
    "http/1.1 504",
    "http/1.1 529",
    "http/2 500",
    "http/2 502",
    "http/2 503",
    "http/2 504",
    "http/2 529",
    "status 500",
    "status 502",
    "status 503",
    "status 504",
    "status 529",
    "status code 500",
    "status code 502",
    "status code 503",
    "status code 504",
    "status code 529",
    "status: 500",
    "status: 502",
    "status: 503",
    "status: 504",
    "status: 529",
    "error 500",
    "error 502",
    "error 503",
    "error 504",
    "error 529",
    "error: 500",
    "error: 502",
    "error: 503",
    "error: 504",
    "error: 529",
];

/// Lowercase substrings that strictly exclude an error from transient network
/// recovery, even if a network phrase also appears in the text.
const EXCLUDED_ERROR_PHRASES: &[&str] = &[
    "quota",
    "rate limit",
    "rate_limit",
    "credit",
    "billing",
    "unauthorized",
    "forbidden",
    "invalid api key",
    "context length",
    "context_length_exceeded",
    "token limit",
    "operation aborted",
];

/// Numeric HTTP status codes that strictly exclude an error from transient
/// network recovery. Matched with non-alphanumeric boundaries so random hex
/// tokens (e.g. an Error ID UUID) never false-positive.
const EXCLUDED_ERROR_CODES: &[&str] = &["429", "401", "403"];

/// Whole-word exclusions matched with non-alphanumeric boundaries so e.g.
/// `aborted` never false-excludes `ECONNABORTED` and `balance` never matches
/// unrelated compounds.
const EXCLUDED_BOUNDED_WORDS: &[&str] = &["aborted", "balance"];

fn contains_bounded_token(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after = abs + nlen;
        let after_ok = after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// True when `lower` (already lowercased) contains any strictly excluded
/// non-network error indicator (quota, 429, auth, billing, context limit, etc.).
fn has_excluded_error(lower: &str) -> bool {
    EXCLUDED_ERROR_PHRASES.iter().any(|p| lower.contains(p))
        || EXCLUDED_ERROR_CODES.iter().any(|code| contains_bounded_token(lower, code))
        || EXCLUDED_BOUNDED_WORDS.iter().any(|word| contains_bounded_token(lower, word))
}

/// True when `text` contains any strictly excluded non-network error indicator.
pub fn is_excluded_network_error(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    has_excluded_error(&text.to_ascii_lowercase())
}

fn has_transient_network_phrase(lower: &str) -> bool {
    if TRANSIENT_NETWORK_PHRASES.iter().any(|p| {
        if *p == "epipe" {
            contains_bounded_token(lower, p)
        } else {
            lower.contains(p)
        }
    }) {
        return true;
    }
    // Go/HTTP bare EOF suffix (e.g. `Get "https://...": EOF`) or bare `EOF` message.
    lower.trim() == "eof" || contains_bounded_token(lower, ": eof")
}

fn has_transient_upstream_phrase(lower: &str) -> bool {
    TRANSIENT_UPSTREAM_PHRASES.iter().any(|p| lower.contains(p))
        || TRANSIENT_UPSTREAM_HTTP_PATTERNS
            .iter()
            .any(|p| contains_bounded_token(lower, p))
}

/// Kind of transient, automatically resumable agent interruption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientErrorKind {
    /// Unambiguous transient network/transport error.
    Network,
    /// Unambiguous transient upstream 5xx / overload error.
    Upstream,
    /// `agy` bare transient `Verification Required` + `Error ID:` API error
    /// (with no interactive browser/CAPTCHA prompt).
    AgyVerification,
}

/// Which detection path identified a transient error (logged as `via=...` in
/// `.ticker.log` so audits can measure which path actually rescues panes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientErrorSource {
    /// Matched directly from OSC 7501 `status.msg`.
    Status,
    /// Matched from the screen / screen-tail fallback.
    ScreenTail,
    /// Matched from `agy`'s standalone `Verification Required` + `Error ID:` banner.
    AgyBanner,
}

impl TransientErrorSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::ScreenTail => "screen-tail",
            Self::AgyBanner => "agy-banner",
        }
    }
}

/// Classified transient error together with the detection path that matched it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransientErrorMatch {
    pub kind: TransientErrorKind,
    pub source: TransientErrorSource,
}

/// Lowercase substrings indicating an interactive human verification flow
/// (browser URL, CAPTCHA, etc.) that must never be auto-resumed.
const INTERACTIVE_VERIFICATION_PHRASES: &[&str] = &[
    "https://",
    "http://",
    "captcha",
    "open your browser",
    "open a browser",
    "open the browser",
    "open in browser",
    "open browser",
    "in your browser",
    "visit the url",
    "complete verification",
];

fn has_interactive_verification(lower: &str) -> bool {
    INTERACTIVE_VERIFICATION_PHRASES.iter().any(|p| lower.contains(p))
}

fn transient_error_match(msg: &str, screen: &str) -> Option<TransientErrorMatch> {
    let msg_lower = msg.to_ascii_lowercase();
    if has_excluded_error(&msg_lower) {
        return None;
    }
    let screen_plain = if screen.is_empty() {
        String::new()
    } else {
        crate::trust_screen::plain_text(screen).to_ascii_lowercase()
    };
    if has_excluded_error(&screen_plain) {
        return None;
    }
    if has_transient_network_phrase(&msg_lower) {
        Some(TransientErrorMatch { kind: TransientErrorKind::Network, source: TransientErrorSource::Status })
    } else if has_transient_upstream_phrase(&msg_lower) {
        Some(TransientErrorMatch { kind: TransientErrorKind::Upstream, source: TransientErrorSource::Status })
    } else if has_transient_network_phrase(&screen_plain) {
        Some(TransientErrorMatch { kind: TransientErrorKind::Network, source: TransientErrorSource::ScreenTail })
    } else if has_standalone_transient_upstream_line(&screen_plain) {
        Some(TransientErrorMatch { kind: TransientErrorKind::Upstream, source: TransientErrorSource::ScreenTail })
    } else {
        None
    }
}

/// True when `msg` (e.g. OSC 7501 `status.msg`) or `screen` (plain or ANSI)
/// reports an unambiguous transient network error, and neither contains any
/// strictly excluded non-network error (429, quota, rate limit, auth, billing,
/// context/token limit).
#[cfg(test)]
pub fn is_transient_network_error(msg: &str, screen: &str) -> bool {
    transient_error_match(msg, screen)
        .is_some_and(|m| m.kind == TransientErrorKind::Network)
}

fn is_agy_verification_banner_line(line: &str) -> bool {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('⚠') {
        let rest = rest.trim_start_matches('\u{fe0f}').trim_start();
        let lower = rest.to_ascii_lowercase();
        lower == "verification required"
            || lower.starts_with("verification required:")
            || lower.starts_with("verification required ")
            || lower.starts_with("verification required.")
    } else {
        trimmed.eq_ignore_ascii_case("verification required")
    }
}

fn is_agy_error_id_line(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(prefix) = trimmed.get(.."error id:".len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("error id:") {
        return false;
    }
    let token = trimmed["error id:".len()..].trim();
    !token.is_empty() && !token.contains(char::is_whitespace)
}

/// A live quota error from Antigravity's own OSC 7501 status.
pub fn agy_quota_message<'msg>(state: &str, msg: &'msg str) -> Option<&'msg str> {
    if !matches!(state, "idle" | "done" | "blocked" | "error") {
        return None;
    }
    let line = msg.trim();
    let line = line.strip_prefix('⚠').unwrap_or(line).trim_start_matches('\u{fe0f}').trim_start();
    const PREFIX: &str = "Individual quota reached";
    line.get(..PREFIX.len()).filter(|prefix| prefix.eq_ignore_ascii_case(PREFIX))?;
    let suffix = &line[PREFIX.len()..];
    (suffix.is_empty() || suffix.starts_with(|c: char| !c.is_ascii_alphanumeric())).then_some(line)
}

/// True when the final non-empty lines directly above the input box end with a
/// standalone Antigravity CLI `Verification Required` banner followed within
/// 1–2 non-empty lines by `Error ID: <token>`, with no trailing prose after it.
fn has_agy_verification_banner(tail: &str) -> bool {
    let lines: Vec<&str> = tail.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let window = &lines[lines.len().saturating_sub(6)..];
    let Some(err_idx) = window.len().checked_sub(1) else {
        return false;
    };
    if !is_agy_error_id_line(window[err_idx]) {
        return false;
    }
    let start = err_idx.saturating_sub(2);
    window[start..err_idx].iter().any(|line| is_agy_verification_banner_line(line))
}

/// True when `agy` hit its bare transient `Verification Required` + `Error ID:`
/// API error (not an interactive browser/CAPTCHA verification flow, and not
/// paired with any strictly excluded error such as quota/429/401/403/billing).
///
/// When `screen` is non-empty, inspects the current-turn tail directly above
/// the input box (so an unrelated URL from an earlier turn never vetoes
/// recovery) and requires the standalone `Verification Required` banner
/// followed within 1–2 non-empty lines by `Error ID: <token>` at the very end
/// of the tail (no trailing prose). When `screen` is empty (pre-read cache
/// check), matches on `msg` alone.
pub fn is_transient_agy_verification_error(msg: &str, screen: &str) -> bool {
    let msg_lower = msg.to_ascii_lowercase();
    if has_excluded_error(&msg_lower) || has_interactive_verification(&msg_lower) {
        return false;
    }
    if screen.is_empty() {
        return msg_lower.contains("verification required");
    }
    let tail = crate::prompt_box::tail_above_input_box("agy", screen, 10);
    let tail_lower = tail.to_ascii_lowercase();
    if has_excluded_error(&tail_lower) || has_interactive_verification(&tail_lower) {
        return false;
    }
    has_agy_verification_banner(&tail)
}

/// Maximum non-empty lines above the prompt box inspected for a transient
/// error when a pane is `idle`/`done`.
pub const IDLE_SCREEN_TAIL_LINES: usize = 10;

/// Lowercase line prefixes indicating a standalone harness CLI error line
/// (as opposed to normal Markdown prose or bullet summaries).
const STANDALONE_ERROR_PREFIXES: &[&str] = &[
    "error:",
    "api error:",
    "network error",
    "stream error:",
    "server error:",
    "upstream error:",
    "overloaded:",
    "typeerror:",
    "fetch failed",
    "request failed",
    "retry failed after",
    "connection error",
    "reconnecting",
    "socket hang up",
    "unexpected eof",
    "eligibility check failed:",
    "there was a network issue connecting to the server",
    "[prefill_cap_refused]",
    "prefill_cap_refused",
    "http 500",
    "http 502",
    "http 503",
    "http 504",
    "http 529",
    "500 internal server error",
    "502 bad gateway",
    "503 service unavailable",
    "504 gateway timeout",
    "529 overloaded",
];

fn is_standalone_cli_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if matches!(trimmed.chars().next(), Some('⚠' | '✗' | '×' | '✕' | '✖')) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    STANDALONE_ERROR_PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

/// True when `plain_lower` (already stripped of ANSI and lowercased) contains
/// a standalone CLI error line carrying a transient upstream 5xx / overload
/// signature (never matching code/comments/prose lines).
fn has_standalone_transient_upstream_line(plain_lower: &str) -> bool {
    plain_lower
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .any(|line| is_standalone_cli_error_line(line) && has_transient_upstream_phrase(line))
}

/// Classifies the very end of `tail` (final 1–3 non-empty lines, with no normal
/// prose paragraph after it) when it contains a standalone CLI error line
/// carrying a transient network or upstream 5xx / overload signature.
fn standalone_transient_banner_kind(tail: &str) -> Option<TransientErrorKind> {
    let plain = crate::trust_screen::plain_text(tail);
    let lines: Vec<&str> = plain.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    for line in lines.iter().rev().take(3) {
        if is_agy_error_id_line(line) {
            continue;
        }
        if !is_standalone_cli_error_line(line) {
            return None;
        }
        let lower = line.to_ascii_lowercase();
        if has_transient_network_phrase(&lower) {
            return Some(TransientErrorKind::Network);
        }
        if has_transient_upstream_phrase(&lower) {
            return Some(TransientErrorKind::Upstream);
        }
    }
    None
}

/// Classification when an `idle`/`done` pane reports a transient network or
/// upstream 5xx / overload error either in `msg` itself or as a standalone CLI
/// error banner at the very end of the current turn's tail above the input box
/// (never matching bare error codes inside normal Markdown bullets or prose).
fn idle_transient_error_match(kind: &str, msg: &str, screen: &str) -> Option<TransientErrorMatch> {
    let msg_lower = msg.to_ascii_lowercase();
    if has_excluded_error(&msg_lower) {
        return None;
    }
    if screen.is_empty() {
        if has_transient_network_phrase(&msg_lower) {
            return Some(TransientErrorMatch { kind: TransientErrorKind::Network, source: TransientErrorSource::Status });
        }
        if has_transient_upstream_phrase(&msg_lower) {
            return Some(TransientErrorMatch { kind: TransientErrorKind::Upstream, source: TransientErrorSource::Status });
        }
        return None;
    }
    let tail = crate::prompt_box::tail_above_input_box(kind, screen, IDLE_SCREEN_TAIL_LINES);
    let tail_lower = tail.to_ascii_lowercase();
    if has_excluded_error(&tail_lower) {
        return None;
    }
    if has_transient_network_phrase(&msg_lower) {
        return Some(TransientErrorMatch { kind: TransientErrorKind::Network, source: TransientErrorSource::Status });
    }
    if has_transient_upstream_phrase(&msg_lower) {
        return Some(TransientErrorMatch { kind: TransientErrorKind::Upstream, source: TransientErrorSource::Status });
    }
    standalone_transient_banner_kind(&tail)
        .map(|kind| TransientErrorMatch { kind, source: TransientErrorSource::ScreenTail })
}

/// Classifies whether `(msg, screen)` for harness `kind` represents a transient
/// error that `steps::auto_resume_network` may automatically resume.
#[cfg(test)]
pub fn classify_transient_error(kind: &str, msg: &str, screen: &str) -> Option<TransientErrorKind> {
    if let Some(m) = transient_error_match(msg, screen) {
        return Some(m.kind);
    }
    if crate::harness::canonical_kind(kind) == "agy" && is_transient_agy_verification_error(msg, screen) {
        return Some(TransientErrorKind::AgyVerification);
    }
    None
}

/// Status-aware transient error classifier returning both kind and detection
/// source (`status`, `screen-tail`, or `agy-banner`).
pub fn classify_transient_error_match_for_status(
    kind: &str,
    status: &str,
    msg: &str,
    screen: &str,
) -> Option<TransientErrorMatch> {
    if status == "error" {
        if let Some(m) = transient_error_match(msg, screen) {
            return Some(m);
        }
        if crate::harness::canonical_kind(kind) == "agy" && is_transient_agy_verification_error(msg, screen) {
            return Some(TransientErrorMatch {
                kind: TransientErrorKind::AgyVerification,
                source: TransientErrorSource::AgyBanner,
            });
        }
        return None;
    }
    if let Some(m) = idle_transient_error_match(kind, msg, screen) {
        return Some(m);
    }
    if crate::harness::canonical_kind(kind) == "agy" && is_transient_agy_verification_error(msg, screen) {
        return Some(TransientErrorMatch {
            kind: TransientErrorKind::AgyVerification,
            source: TransientErrorSource::AgyBanner,
        });
    }
    None
}

/// Status-aware variant of [`classify_transient_error`]:
/// - When `status == "error"`, keeps full `(msg, screen)` transient matching.
/// - When `status` is `"idle"` or `"done"` (or any non-`"error"` state), keeps
///   matching when `msg` itself carries a transient network error, but when
///   falling back to the screen tail only matches a standalone CLI error banner
///   at the very end of `tail_above_input_box` (never bare error codes buried
///   in Markdown bullets or prose).
#[cfg(test)]
pub fn classify_transient_error_for_status(kind: &str, status: &str, msg: &str, screen: &str) -> Option<TransientErrorKind> {
    classify_transient_error_match_for_status(kind, status, msg, screen).map(|m| m.kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_a_failed_retry_through_styling() {
        let screen = "some output\n\u{1b}[1mError:\u{1b}[0m Retry failed after 3 attempts: terminated\n\n❯ prompt";
        assert_eq!(retry_failure(screen).as_deref(), Some("Error: Retry failed after 3 attempts: terminated"));
    }

    #[test]
    fn takes_the_first_failure_line_and_caps_its_length() {
        let long = "Error: Retry failed after 5 attempts: ".repeat(10);
        let screen = format!("noise\n{long}\nError: Retry failed after 7 attempts: later\n");
        let seen = retry_failure(&screen).unwrap();
        assert!(seen.len() <= 200, "{seen}");
        assert!(seen.starts_with("Error: Retry failed after 5 attempts:"), "{seen}");
    }

    #[test]
    fn ordinary_errors_and_clean_screens_are_not_failures() {
        assert_eq!(retry_failure("Error: file not found\n"), None);
        assert_eq!(retry_failure(""), None);
        assert_eq!(retry_failure("retried once, then it worked\n"), None);
    }

    #[test]
    fn transient_network_error_matches_t20c_fixture_and_known_phrases() {
        let t20c_screen = "\
⚠ There was a network issue connecting to the server, please try again.
Error ID: fda4d8bc-5638-4d31-8ab2-c9d8196b2598-96

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium
";
        let t20c_msg = "There was a network issue connecting to the server, please try again.";
        assert!(is_transient_network_error(t20c_msg, t20c_screen));
        assert!(is_transient_network_error(t20c_msg, ""));
        assert!(is_transient_network_error("", t20c_screen));
        // Random hex digits containing 429/401/403 in an Error ID do not false-exclude.
        let uuid_with_429 = t20c_screen.replace("fda4d8bc", "fda429bc").replace("8ab2", "401a");
        assert!(is_transient_network_error(t20c_msg, &uuid_with_429));

        for sample in [
            "There was a network issue connecting to the server, please try again.",
            "Eligibility check failed: Get \"https://example.com/v1\": EOF",
            "read tcp 10.0.0.2:54321->142.250.0.1:443: ECONNRESET",
            "connect ETIMEDOUT 1.2.3.4:443",
            "getaddrinfo ENOTFOUND api.example.com",
            "connect EHOSTUNREACH",
            "connect ENETUNREACH",
            "Connection reset by peer",
            "Connection refused",
            "write: broken pipe",
            "Network Error while streaming response",
            "TypeError: fetch failed",
            "dial tcp 142.250.1.1:443: i/o timeout",
            "net/http: TLS handshake timeout",
            "stream closed: unexpected EOF",
            "Post \"https://api.example.com\": context deadline exceeded",
            "Get \"https://api.example.com\": EOF",
        ] {
            assert!(is_transient_network_error(sample, ""), "msg should match: {sample}");
            assert!(is_transient_network_error("", sample), "screen should match: {sample}");
        }
    }

    #[test]
    fn transient_network_error_strictly_excludes_quota_auth_billing_and_limits() {
        for excluded in [
            "429 Too Many Requests: network error",
            "HTTP 429: There was a network issue connecting to the server",
            "insufficient_quota: fetch failed",
            "Quota exceeded (connection reset)",
            "Rate limit reached: network error",
            "rate_limit_exceeded: ETIMEDOUT",
            "Insufficient credit balance: fetch failed",
            "Billing account disabled: network error",
            "401 Unauthorized: fetch failed",
            "403 Forbidden: connection refused",
            "Invalid API key: network error",
            "maximum context length exceeded: broken pipe",
            "token limit reached: unexpected EOF",
        ] {
            assert!(!is_transient_network_error(excluded, ""), "msg must be excluded: {excluded}");
            assert!(!is_transient_network_error("", excluded), "screen must be excluded: {excluded}");
            // Even when msg looks like a network error, an excluded screen still vetoes.
            assert!(
                !is_transient_network_error("There was a network issue connecting to the server", excluded),
                "excluded screen must veto network msg: {excluded}"
            );
            // Even when screen looks like a network error, an excluded msg still vetoes.
            assert!(
                !is_transient_network_error(excluded, "There was a network issue connecting to the server"),
                "excluded msg must veto network screen: {excluded}"
            );
        }

        // Clean screens or unrelated errors do not match.
        assert!(!is_transient_network_error("", ""));
        assert!(!is_transient_network_error("Error: file not found", ""));
        assert!(!is_transient_network_error("", "All tests passed. Ready for review."));
    }

    #[test]
    fn transient_agy_verification_error_matches_bare_api_error_and_rejects_interactive_or_excluded() {
        let bare_screen = "\
⚠ Verification Required
Error ID: afcb2467-99b5-4c96-a3f0-88b61c5659ea-47

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium
";
        assert_eq!(
            classify_transient_error("agy", "Verification Required", bare_screen),
            Some(TransientErrorKind::AgyVerification)
        );
        assert_eq!(
            classify_transient_error("agy", "", bare_screen),
            Some(TransientErrorKind::AgyVerification)
        );
        assert_eq!(
            classify_transient_error("agy", "Verification Required", ""),
            Some(TransientErrorKind::AgyVerification)
        );
        // Earlier turn URL above a user prompt divider does not veto current turn's bare error.
        let earlier_turn_url = format!(
            "> create PR\nOpened https://github.com/org/repo/pull/1\n> continue\n{bare_screen}"
        );
        assert_eq!(
            classify_transient_error("agy", "Verification Required", &earlier_turn_url),
            Some(TransientErrorKind::AgyVerification)
        );

        // Non-agy harnesses do not match Verification Required.
        assert_eq!(classify_transient_error("claude", "Verification Required", bare_screen), None);
        assert_eq!(classify_transient_error("codex", "Verification Required", bare_screen), None);

        // Missing Error ID on screen does not match.
        let no_error_id = "\
⚠ Verification Required

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
";
        assert_eq!(classify_transient_error("agy", "Verification Required", no_error_id), None);

        // Interactive verification URLs, browser prompts, and CAPTCHAs are strictly rejected.
        for interactive in [
            "⚠ Verification Required\nPlease visit https://accounts.google.com/verify\nError ID: afcb2467-99b5-4c96-a3f0-88b61c5659ea-47",
            "⚠ Verification Required\nOpen your browser to continue.\nError ID: afcb2467-99b5-4c96-a3f0-88b61c5659ea-47",
            "⚠ Verification Required\nPlease solve the CAPTCHA challenge.\nError ID: afcb2467-99b5-4c96-a3f0-88b61c5659ea-47",
            "⚠ Verification Required\nhttp://localhost:8080/auth\nError ID: afcb2467-99b5-4c96-a3f0-88b61c5659ea-47",
        ] {
            assert_eq!(
                classify_transient_error("agy", "Verification Required", interactive),
                None,
                "interactive verification must be rejected: {interactive}"
            );
        }

        // Excluded errors still veto even with Verification Required + Error ID.
        for excluded_msg in [
            "429 Verification Required",
            "403 Forbidden: Verification Required",
            "401 Unauthorized: Verification Required",
            "Verification Required: insufficient_quota",
        ] {
            assert_eq!(
                classify_transient_error("agy", excluded_msg, bare_screen),
                None,
                "excluded msg must veto: {excluded_msg}"
            );
        }
    }

    #[test]
    fn transient_agy_verification_error_ignores_markdown_prose_and_trailing_text() {
        // Regression: coordinator wrote a normal Markdown summary mentioning both
        // "Verification Required" and "Error ID:" in bullets while status = "done",
        // status_msg = "" — must NOT match or trigger auto-resume.
        let markdown_summary = "\
TL;DR: PR #128 landed and ticker is live.

- Added `is_transient_agy_verification_error` for bare `Verification Required` + `Error ID:` banners.
- Rejected interactive flows when `Verification Required` includes a browser URL or CAPTCHA.
- Verified `Error ID:` UUID tokens are not confused with 429/401/403 codes.

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium
";
        assert!(!is_transient_agy_verification_error("", markdown_summary));
        assert_eq!(classify_transient_error("agy", "", markdown_summary), None);

        // Even if both phrases appear on separate lines as part of prose or with
        // trailing prose paragraphs after a quoted banner, do not match.
        let quoted_banner_then_prose = "\
⚠ Verification Required
Error ID: afcb2467-99b5-4c96-a3f0-88b61c5659ea-47
Above is the exact banner we observed on t235 before PR #128.

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
";
        assert!(!is_transient_agy_verification_error("", quoted_banner_then_prose));
        assert_eq!(classify_transient_error("agy", "", quoted_banner_then_prose), None);

        // Empty Error ID token (no ID after "Error ID:") must not match.
        let empty_error_id = "\
⚠ Verification Required
Error ID:

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
";
        assert!(!is_transient_agy_verification_error("", empty_error_id));
        assert_eq!(classify_transient_error("agy", "Verification Required", empty_error_id), None);

        // Standalone "Verification Required" without warning glyph still matches when
        // immediately followed by a valid Error ID at the tail.
        let standalone_no_glyph = "\
Verification Required
Error ID: afcb2467-99b5-4c96-a3f0-88b61c5659ea-47

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
";
        assert!(is_transient_agy_verification_error("", standalone_no_glyph));
        assert_eq!(
            classify_transient_error("agy", "", standalone_no_glyph),
            Some(TransientErrorKind::AgyVerification)
        );
    }

    #[test]
    fn idle_done_ignores_markdown_prose_with_network_codes_and_matches_standalone_cli_banners() {
        // Live false-positive regression (`law c-1` / `t23d`): `done`/`idle` coordinator
        // with empty status_msg finished a normal Markdown bullet summary mentioning
        // ECONNRESET/ETIMEDOUT/ENOTFOUND.
        let markdown_bullets = "\
TL;DR: 已完成 t-0715 改动审查，等待合并。

• 改动要点（threads/t-0715.md）：logSanitizer.ts 新增严格诊断码白名单，放行 ECONNRESET/ETIMEDOUT/ENOTFOUND/ERR_*/...
- Also verified fetch failed and connection reset handling in unit tests.
* No remaining timeout issues.

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · medium
";
        for status in ["idle", "done"] {
            assert_eq!(
                classify_transient_error_for_status("agy", status, "", markdown_bullets),
                None,
                "status={status} must ignore Markdown bullets mentioning network error codes"
            );
        }

        // Quoted CLI error line followed by normal prose paragraph must NOT match on idle/done.
        let quoted_error_then_prose = "\
⚠ API Error: fetch failed (ECONNRESET)
Above is the error line we reproduced before applying the patch.

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
";
        assert_eq!(classify_transient_error_for_status("agy", "done", "", quoted_error_then_prose), None);

        // Real standalone CLI error banners at the very bottom of the tail MUST match on idle/done.
        let standalone_banners = [
            "⚠ API Error: fetch failed (ECONNRESET)",
            "Error: stream disconnected: ETIMEDOUT",
            "✗ Network error: connection reset by peer",
            "× Request failed: ENOTFOUND api.example.com",
            "Reconnecting... (socket hang up)",
            "⚠ There was a network issue connecting to the server, please try again.\nError ID: fda4d8bc-5638-4d31-8ab2-c9d8196b2598-96",
        ];
        for banner in standalone_banners {
            let screen = format!(
                "Working on step 2...\n\n{banner}\n\n────────────────────────────────────────────────────────────\n>\n────────────────────────────────────────────────────────────\n"
            );
            for status in ["idle", "done"] {
                assert_eq!(
                    classify_transient_error_for_status("agy", status, "", &screen),
                    Some(TransientErrorKind::Network),
                    "status={status} should match standalone CLI banner: {banner}"
                );
            }
        }

        // Standalone CLI banner with an excluded error (429/quota/auth) is still rejected.
        let excluded_banner = "\
⚠ API Error: 429 Too Many Requests (fetch failed)

────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
";
        assert_eq!(classify_transient_error_for_status("agy", "idle", "", excluded_banner), None);

        // Real error state (`status == "error"`) with `status_msg = "ECONNRESET"` still matches.
        assert_eq!(
            classify_transient_error_for_status("agy", "error", "ECONNRESET", ""),
            Some(TransientErrorKind::Network)
        );
        assert_eq!(
            classify_transient_error_for_status("agy", "error", "ECONNRESET", markdown_bullets),
            Some(TransientErrorKind::Network)
        );
        // Non-empty `status_msg` matching transient network error also matches on idle/done.
        assert_eq!(
            classify_transient_error_for_status("agy", "idle", "ECONNRESET", ""),
            Some(TransientErrorKind::Network)
        );
    }
}
