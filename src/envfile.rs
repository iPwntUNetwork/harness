//! `.env` loader with permission enforcement.
//!
//! Format: one `KEY=value` per line; `#` comments; optional `export ` prefix;
//! single/double quoted values; double-quoted values support `\n`, `\t`, `\"`,
//! `\\`.  Malformed lines are reported with line numbers.
//!
//! Security: `~/.harness/.env` must not be readable by group/others.  When
//! the file mode has any group/other bits set we refuse to load values and
//! return [`HarnessError::InsecurePermissions`] so the user can `chmod 600`.

use crate::error::{HarnessError, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Env permission policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermPolicy {
    /// Refuse to read if group/other permission bits are set (used for `~/.harness/.env`).
    Strict,
    /// Read regardless (used for a dev checkout's local `.env`).
    Lenient,
}

/// Parsed `.env` entries, in file order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvFile {
    pub entries: Vec<(String, String)>,
}

impl EnvFile {
    pub fn empty() -> Self {
        EnvFile::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    pub fn iter(&self) -> impl Iterator<Item = &(String, String)> {
        self.entries.iter()
    }
}

/// Parse `.env` text (no filesystem access).
pub fn parse_env(text: &str) -> Result<EnvFile> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let (key, value_part) = line.split_once('=').ok_or_else(|| {
            HarnessError::config(format!(".env line {line_no}: expected KEY=value"))
        })?;
        let key = key.trim();
        if key.is_empty() || !is_valid_key(key) {
            return Err(HarnessError::config(format!(
                ".env line {line_no}: invalid variable name '{key}'"
            )));
        }
        let value = parse_value(value_part.trim()).map_err(|m| {
            HarnessError::config(format!(".env line {line_no}: {m}"))
        })?;
        // Last assignment wins, keeping first position.
        if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| k == key) {
            *existing = value;
        } else {
            entries.push((key.to_string(), value));
        }
    }
    Ok(EnvFile { entries })
}

fn is_valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_value(v: &str) -> std::result::Result<String, String> {
    if v.is_empty() {
        return Ok(String::new());
    }
    if let Some(rest) = v.strip_prefix('"') {
        // Double-quoted: must end with unescaped quote, then optional comment.
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    let tail: String = chars.collect();
                    let tail_trim = tail.trim();
                    if !tail_trim.is_empty() && !tail_trim.starts_with('#') {
                        return Err(format!("unexpected text after closing quote: '{tail_trim}'"));
                    }
                    return Ok(out);
                }
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => return Err(format!("unsupported escape '\\{other}'")),
                    None => return Err("unterminated escape".into()),
                },
                other => out.push(other),
            }
        }
        Err("unterminated double-quoted value".into())
    } else if let Some(rest) = v.strip_prefix('\'') {
        match rest.find('\'') {
            Some(end) => {
                let tail = rest[end + 1..].trim();
                if !tail.is_empty() && !tail.starts_with('#') {
                    return Err(format!("unexpected text after closing quote: '{tail}'"));
                }
                Ok(rest[..end].to_string())
            }
            None => Err("unterminated single-quoted value".into()),
        }
    } else {
        // Unquoted: strip trailing comment introduced by whitespace + '#'.
        let value = match v.find(" #") {
            Some(i) => v[..i].trim_end(),
            None => v,
        };
        Ok(value.to_string())
    }
}

/// Load and parse a `.env` file. Missing files yield an empty set.
///
/// `PermPolicy::Strict` rejects files whose mode has any group/other bits.
pub fn load_env_file(path: &Path, policy: PermPolicy) -> Result<EnvFile> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(EnvFile::empty()),
        Err(e) => return Err(HarnessError::io(format!("stat {}", path.display()), e)),
    };
    let mode = meta.permissions().mode() & 0o777;
    if policy == PermPolicy::Strict && (mode & 0o077) != 0 {
        return Err(HarnessError::InsecurePermissions {
            path: path.display().to_string(),
            mode,
        });
    }
    let text = fs::read_to_string(path)
        .map_err(|e| HarnessError::io(format!("read {}", path.display()), e))?;
    parse_env(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_lines() {
        let f = parse_env(
            "# comment\n\
             HARNESS_API_KEY=abc123\n\
             export BASE_URL=https://x.ts.net\n\
             QUOTED=\"hello world\"\n\
             SINGLE='a b # not comment'\n\
             INLINE=value # trailing comment\n\
             EMPTY=\n",
        )
        .unwrap();
        assert_eq!(f.get("HARNESS_API_KEY"), Some("abc123"));
        assert_eq!(f.get("BASE_URL"), Some("https://x.ts.net"));
        assert_eq!(f.get("QUOTED"), Some("hello world"));
        assert_eq!(f.get("SINGLE"), Some("a b # not comment"));
        assert_eq!(f.get("INLINE"), Some("value"));
        assert_eq!(f.get("EMPTY"), Some(""));
        assert_eq!(f.len(), 6);
    }

    #[test]
    fn escapes_in_double_quotes() {
        let f = parse_env("K=\"line1\\nline2\\t\\\"q\\\"\"").unwrap();
        assert_eq!(f.get("K"), Some("line1\nline2\t\"q\""));
    }

    #[test]
    fn rejects_bad_lines_with_line_number() {
        let e = parse_env("A=1\nnot a pair\n").unwrap_err().to_string();
        assert!(e.contains("line 2"), "{e}");
        let e = parse_env("1BAD=x\n").unwrap_err().to_string();
        assert!(e.contains("line 1"), "{e}");
        let e = parse_env("A=\"unterminated\n").unwrap_err().to_string();
        assert!(e.contains("line 1"), "{e}");
    }

    #[test]
    fn last_assignment_wins() {
        let f = parse_env("A=1\nB=2\nA=3\n").unwrap();
        assert_eq!(f.get("A"), Some("3"));
        assert_eq!(f.len(), 2);
    }

    #[test]
    fn strict_policy_rejects_world_readable() {
        let dir = std::env::temp_dir().join(format!("harness-env-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".env");
        fs::write(&p, "HARNESS_API_KEY=secret-value-1\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_env_file(&p, PermPolicy::Strict).unwrap_err();
        assert!(matches!(err, HarnessError::InsecurePermissions { .. }));
        assert!(err.to_string().contains("chmod 600"));
        // lenient reads it fine
        let f = load_env_file(&p, PermPolicy::Lenient).unwrap();
        assert_eq!(f.get("HARNESS_API_KEY"), Some("secret-value-1"));
        // strict accepts 0600
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        let f = load_env_file(&p, PermPolicy::Strict).unwrap();
        assert_eq!(f.get("HARNESS_API_KEY"), Some("secret-value-1"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_file_is_empty() {
        let f =
            load_env_file(Path::new("/nonexistent/dir/.env"), PermPolicy::Strict).unwrap();
        assert!(f.is_empty());
    }
}
