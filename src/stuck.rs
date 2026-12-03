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
    "etimedout",
    "enotfound",
    "ehostunreach",
    "enetunreach",
    "connection reset",
    "connection refused",
    "broken pipe",
    "network error",
    "fetch failed",
    "dial tcp",
    "tls handshake timeout",
    "unexpected eof",
    "context deadline exceeded",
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
    "token limit",
];

/// Numeric HTTP status codes that strictly exclude an error from transient
/// network recovery. Matched with non-alphanumeric boundaries so random hex
/// tokens (e.g. an Error ID UUID) never false-positive.
const EXCLUDED_ERROR_CODES: &[&str] = &["429", "401", "403"];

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
}

/// True when `text` contains any strictly excluded non-network error indicator.
pub fn is_excluded_network_error(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    has_excluded_error(&text.to_ascii_lowercase())
}

fn has_transient_network_phrase(lower: &str) -> bool {
    if TRANSIENT_NETWORK_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // Go/HTTP bare EOF suffix (e.g. `Get "https://...": EOF`) or bare `EOF` message.
    lower.trim() == "eof" || contains_bounded_token(lower, ": eof")
}

/// True when `msg` (e.g. OSC 7501 `status.msg`) or `screen` (plain or ANSI)
/// reports an unambiguous transient network error, and neither contains any
/// strictly excluded non-network error (429, quota, rate limit, auth, billing,
/// context/token limit).
pub fn is_transient_network_error(msg: &str, screen: &str) -> bool {
    let msg_lower = msg.to_ascii_lowercase();
    if has_excluded_error(&msg_lower) {
        return false;
    }
    let screen_plain = if screen.is_empty() {
        String::new()
    } else {
        crate::trust_screen::plain_text(screen).to_ascii_lowercase()
    };
    if has_excluded_error(&screen_plain) {
        return false;
    }
    has_transient_network_phrase(&msg_lower) || has_transient_network_phrase(&screen_plain)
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
}
