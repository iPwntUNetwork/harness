//! Secret redaction.
//!
//! Every string that leaves the harness (logs, UI, session metadata, error
//! messages) should pass through a [`Redactor`].  Secrets are registered
//! explicitly (values loaded from `.env`, `api_key` fields in `config.toml`)
//! and every occurrence of a registered value is replaced with `[REDACTED]`.
//!
//! Design notes:
//! - Values shorter than [`MIN_SECRET_LEN`] are not registered: scrubbing a
//!   3-character string would mangle unrelated text (e.g. model names).
//! - The redactor is immutable once built; callers share it by reference.
//! - No regex engine is needed: matching is plain substring search, longest
//!   value first so overlapping secrets are handled deterministically.

/// Minimum length for a value to be worth redacting.
pub const MIN_SECRET_LEN: usize = 5;

/// Replacement text for redacted values.
pub const PLACEHOLDER: &str = "[REDACTED]";

/// Environment variable / config key name patterns treated as secrets.
const SENSITIVE_NAME_PARTS: &[&str] = &[
    "KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PASS", "AUTH", "CREDENTIAL", "CREDS", "COOKIE",
];

/// Does a variable name look like it holds a secret?
pub fn is_sensitive_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SENSITIVE_NAME_PARTS.iter().any(|p| upper.contains(p))
}

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    /// Registered secret values, sorted by length descending (longest first).
    values: Vec<String>,
}

impl Redactor {
    pub fn new() -> Self {
        Redactor::default()
    }

    /// Register a literal secret value.  Ignored if empty or shorter than
    /// [`MIN_SECRET_LEN`].  Exact duplicates are collapsed.
    pub fn add(&mut self, secret: &str) {
        let s = secret.trim();
        if s.len() < MIN_SECRET_LEN {
            return;
        }
        if self.values.iter().any(|v| v == s) {
            return;
        }
        self.values.push(s.to_string());
        // Longest first so a secret that contains another is fully scrubbed.
        self.values.sort_by(|a, b| b.len().cmp(&a.len()));
    }

    /// Register every sensitive `KEY=value` pair from a `.env` map.
    pub fn add_from_env(&mut self, vars: &[(String, String)]) {
        for (k, v) in vars {
            if is_sensitive_name(k) {
                self.add(v);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Replace every registered secret in `text` with `[REDACTED]`.
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        for v in &self.values {
            if out.contains(v.as_str()) {
                out = out.replace(v.as_str(), PLACEHOLDER);
            }
        }
        out
    }

    /// Streaming-safe redaction: take the prefix of `pending` that cannot be
    /// part of a split secret, redact it, and keep the tail buffered.
    ///
    /// The held-back tail is the longest suffix of `pending` that is a proper
    /// prefix of a registered secret (so a secret split across chunks is never
    /// flushed half-raw). When `force` is true the whole buffer is flushed
    /// (end of stream). With no registered secrets everything is returned
    /// immediately.
    pub fn take_stream(&self, pending: &mut String, force: bool) -> String {
        if self.values.is_empty() {
            return std::mem::take(pending);
        }
        let hold = if force { 0 } else { self.partial_secret_suffix_len(pending) };
        let mut cut = pending.len().saturating_sub(hold);
        while cut > 0 && !pending.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut == 0 {
            return String::new();
        }
        let taken: String = pending.drain(..cut).collect();
        let redacted = self.redact(&taken);
        Self::redact_bearer(&redacted)
    }

    /// Length of the longest suffix of `text` that is a proper prefix of a
    /// registered secret (0 when the buffer cannot end mid-secret).
    fn partial_secret_suffix_len(&self, text: &str) -> usize {
        let mut hold = 0usize;
        let bytes = text.as_bytes();
        for v in &self.values {
            let vb = v.as_bytes();
            let max_k = vb.len().saturating_sub(1).min(bytes.len());
            for k in (1..=max_k).rev() {
                if bytes[bytes.len() - k..] == vb[..k] && text.is_char_boundary(bytes.len() - k) {
                    if k > hold {
                        hold = k;
                    }
                    break;
                }
            }
        }
        hold
    }

    /// Redact `Bearer <token>` sequences even when the token was never
    /// registered (e.g. echoed by a server error).
    pub fn redact_bearer(text: &str) -> String {
        const MARK: &str = "Bearer ";
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(i) = rest.find(MARK) {
            out.push_str(&rest[..i + MARK.len()]);
            let after = &rest[i + MARK.len()..];
            let end = after
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
                .unwrap_or(after.len());
            if end >= MIN_SECRET_LEN {
                out.push_str(PLACEHOLDER);
            } else {
                out.push_str(&after[..end]);
            }
            rest = &after[end..];
        }
        out.push_str(rest);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_sensitive_names() {
        assert!(is_sensitive_name("HARNESS_API_KEY"));
        assert!(is_sensitive_name("worker_token"));
        assert!(is_sensitive_name("DB_PASSWORD"));
        assert!(!is_sensitive_name("BASE_URL"));
        assert!(!is_sensitive_name("MODEL"));
    }

    #[test]
    fn redacts_registered_values() {
        let mut r = Redactor::new();
        r.add("sk-super-secret-12345");
        let s = r.redact("error: auth failed for sk-super-secret-12345 (host x)");
        assert!(!s.contains("sk-super-secret-12345"));
        assert!(s.contains("[REDACTED]"));
        assert!(s.contains("host x"));
    }

    #[test]
    fn ignores_short_values() {
        let mut r = Redactor::new();
        r.add("abc");
        assert!(r.is_empty());
        assert_eq!(r.redact("abc def"), "abc def");
    }

    #[test]
    fn longest_first_handles_overlap() {
        let mut r = Redactor::new();
        r.add("secret-token-1");
        r.add("secret-token-1-extended");
        let out = r.redact("value secret-token-1-extended and secret-token-1");
        assert_eq!(out, "value [REDACTED] and [REDACTED]");
    }

    #[test]
    fn add_from_env_only_sensitive() {
        let mut r = Redactor::new();
        r.add_from_env(&[
            ("BASE_URL".into(), "https://example.ts.net".into()),
            ("HARNESS_API_KEY".into(), "key-value-12345".into()),
        ]);
        assert_eq!(r.len(), 1);
        assert!(!r.redact("https://example.ts.net").contains("[REDACTED]"));
        assert_eq!(r.redact("key-value-12345"), "[REDACTED]");
    }

    #[test]
    fn bearer_scrubbed_without_registration() {
        let s = Redactor::redact_bearer("Authorization: Bearer abcdef123456");
        assert_eq!(s, "Authorization: Bearer [REDACTED]");
        // short tokens left alone
        assert_eq!(Redactor::redact_bearer("Bearer ab"), "Bearer ab");
    }

    #[test]
    fn multiple_bearers() {
        let s = Redactor::redact_bearer("Bearer aaaaaaa1 and Bearer bbbbbbb2");
        assert_eq!(s, "Bearer [REDACTED] and Bearer [REDACTED]");
    }

    #[test]
    fn take_stream_catches_secret_split_across_chunks() {
        let mut r = Redactor::new();
        r.add("sk-split-secret-98765");
        let mut pending = String::new();
        let mut printed = String::new();
        // Feed the secret three chars at a time through the streaming buffer.
        let message = "token is sk-split-secret-98765 ok\n";
        for chunk in message.as_bytes().chunks(3) {
            pending.push_str(std::str::from_utf8(chunk).unwrap());
            printed.push_str(&r.take_stream(&mut pending, false));
        }
        printed.push_str(&r.take_stream(&mut pending, true));
        assert!(
            !printed.contains("sk-split-secret-98765"),
            "secret leaked through streaming redaction: {printed}"
        );
        assert!(printed.contains("[REDACTED]"), "{printed}");
        assert!(printed.contains("token is "), "{printed}");
        assert!(printed.trim_end().ends_with("ok"), "{printed}");
        assert!(pending.is_empty(), "force flush must drain the buffer");
    }

    #[test]
    fn take_stream_without_secrets_passes_text_through() {
        let r = Redactor::new();
        let mut pending = "plain text ".to_string();
        assert_eq!(r.take_stream(&mut pending, false), "plain text ");
        assert!(pending.is_empty());
        let mut pending = "tail".to_string();
        assert_eq!(r.take_stream(&mut pending, true), "tail");
    }

    #[test]
    fn take_stream_scrubs_bearer_even_when_unregistered() {
        let mut r = Redactor::new();
        r.add("sk-some-secret-11111");
        let mut pending = "Authorization: Bearer abcdef123456\n".to_string();
        let out = r.take_stream(&mut pending, true);
        assert_eq!(out, "Authorization: Bearer [REDACTED]\n");
    }
}
