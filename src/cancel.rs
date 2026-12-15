//! Cooperative cancellation flag and monotonic deadline shared between the
//! orchestrator (which sets them on `/cancel`, `/grind` expiry, or
//! interruption) and long-running operations (model waits, checks, bash, MCP).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Shared cancellation state.
///
/// Holds an explicit cancellation flag and an optional **monotonic deadline**
/// (`Instant`) covering the whole `/grind` budget: once the deadline passes,
/// [`CancelFlag::expired`] turns true and every `is_cancelled()` check returns
/// true. There is exactly one deadline per `/grind` acceptance; it is
/// computed once with `Instant::now() + duration` and never reset, so model
/// calls, tool execution and retries all draw from the same budget.
#[derive(Debug, Clone)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
    /// Monotonic deadline (shared, set once when `/grind` starts).
    deadline: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Which budget produced the deadline (`"/grind"` or `"/goal"`), for
    /// messages.
    kind: Arc<std::sync::Mutex<Option<&'static str>>>,
}

impl Default for CancelFlag {
    fn default() -> Self {
        CancelFlag::new()
    }
}

impl CancelFlag {
    pub fn new() -> CancelFlag {
        CancelFlag {
            flag: Arc::new(AtomicBool::new(false)),
            deadline: Arc::new(std::sync::Mutex::new(None)),
            kind: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Request cancellation.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// True when explicitly cancelled **or** the deadline has passed.
    pub fn is_cancelled(&self) -> bool {
        if self.flag.load(Ordering::SeqCst) {
            return true;
        }
        self.expired()
    }

    /// True when only the deadline has passed.
    pub fn expired(&self) -> bool {
        match self.deadline.lock() {
            Ok(g) => g.map(|d| Instant::now() >= d).unwrap_or(false),
            Err(_) => false,
        }
    }

    /// Set a monotonic deadline `duration` from now. Calling it again replaces
    /// the previous deadline (used only when a new `/grind` is accepted).
    ///
    /// Saturates instead of panicking when `duration` overflows `Instant`
    /// (e.g. an absurd `/grind` value near the ceiling).
    pub fn set_deadline(&self, duration: Duration, kind: &'static str) {
        let now = Instant::now();
        let deadline = now.checked_add(duration).unwrap_or_else(|| {
            let mut d = duration;
            loop {
                let half = d / 2;
                if let Some(t) = now.checked_add(half) {
                    break t;
                }
                if half.is_zero() {
                    break now;
                }
                d = half;
            }
        });
        if let Ok(mut g) = self.deadline.lock() {
            *g = Some(deadline);
        }
        if let Ok(mut k) = self.kind.lock() {
            *k = Some(kind);
        }
    }

    /// The active deadline, if any.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline.lock().ok().and_then(|g| *g)
    }

    /// The budget kind that set the deadline (`"/grind"`, `"/goal"`).
    pub fn deadline_kind(&self) -> Option<&'static str> {
        self.kind.lock().ok().and_then(|g| *g)
    }

    /// Remaining time until the deadline (None = no deadline).
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline()
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// Clear the deadline (and the explicit flag stays as-is).
    pub fn clear_deadline(&self) {
        if let Ok(mut g) = self.deadline.lock() {
            *g = None;
        }
        if let Ok(mut k) = self.kind.lock() {
            *k = None;
        }
    }

    /// Reset both the explicit flag and the deadline (new work after a stop).
    pub fn reset(&self) {
        self.flag.store(false, Ordering::SeqCst);
        self.clear_deadline();
    }
}

/// Parse a `/grind` duration such as `300s`, `5m`, `1h`, `1h30m`, `90m`.
///
/// - Units: `s` (seconds), `m` (minutes), `h` (hours). Multiple components may
///   be combined (`1h30m`); a bare number is rejected unless `allow_bare` is
///   set (then it means seconds).
/// - Rejects: empty input, negative numbers, non-numeric suffixes, zero
///   duration, unknown units, and durations above `max_seconds` (the `/grind`
///   hard ceiling, default 24 h).
pub fn parse_duration(input: &str, max_seconds: u64, allow_bare: bool) -> Result<Duration, String> {
    let s = input.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("duration is empty (use e.g. 300s, 5m, 1h, 1h30m)".into());
    }
    if s.starts_with('-') || s.starts_with('+') {
        return Err(format!("duration must be positive (got '{input}')"));
    }
    if allow_bare && s.chars().all(|c| c.is_ascii_digit()) {
        let n: u64 = s.parse().map_err(|_| format!("invalid duration '{input}'"))?;
        return finish_duration(n, max_seconds);
    }
    let mut total: u64 = 0;
    let mut rest = s.as_str();
    let mut any = false;
    while !rest.is_empty() {
        let mut num = String::new();
        while let Some(c) = rest.chars().next() {
            if c.is_ascii_digit() {
                num.push(c);
                rest = &rest[c.len_utf8()..];
            } else {
                break;
            }
        }
        if num.is_empty() {
            return Err(format!(
                "invalid duration '{input}': expected a number followed by s, m or h"
            ));
        }
        let Some(unit) = rest.chars().next() else {
            return Err(format!(
                "invalid duration '{input}': missing unit after '{num}' (use s, m or h)"
            ));
        };
        rest = &rest[unit.len_utf8()..];
        let n: u64 = num.parse().map_err(|_| format!("invalid duration '{input}'"))?;
        let mult: u64 = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => {
                return Err(format!(
                    "invalid duration '{input}': unknown unit '{unit}' (use s, m or h)"
                ))
            }
        };
        let part = n
            .checked_mul(mult)
            .ok_or_else(|| format!("duration '{input}' is too large"))?;
        total = total
            .checked_add(part)
            .ok_or_else(|| format!("duration '{input}' is too large"))?;
        any = true;
    }
    if !any {
        return Err(format!("invalid duration '{input}'"));
    }
    finish_duration(total, max_seconds)
}

fn finish_duration(total: u64, max_seconds: u64) -> Result<Duration, String> {
    if total == 0 {
        return Err("duration must be greater than zero".into());
    }
    if total > max_seconds {
        return Err(format!(
            "duration {total}s exceeds the maximum of {max_seconds}s ({}h)",
            max_seconds / 3600
        ));
    }
    Ok(Duration::from_secs(total))
}

/// Human-readable duration (`1h30m`, `5m`, `45s`).
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 || out.is_empty() {
        out.push_str(&format!("{s}s"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_is_shared_between_clones() {
        let a = CancelFlag::new();
        let b = a.clone();
        assert!(!a.is_cancelled() && !b.is_cancelled());
        a.cancel();
        assert!(b.is_cancelled());
        // A fresh flag is independent.
        let c = CancelFlag::new();
        assert!(!c.is_cancelled());
    }

    #[test]
    fn monotonic_deadline_expires_and_affects_clones() {
        let f = CancelFlag::new();
        assert!(f.remaining().is_none());
        f.set_deadline(Duration::from_millis(120), "/grind");
        assert_eq!(f.deadline_kind(), Some("/grind"));
        let clone = f.clone();
        assert!(!clone.expired());
        assert!(!clone.is_cancelled());
        assert!(clone.remaining().unwrap() <= Duration::from_millis(120));
        // Poll until expiry (bounded).
        let t0 = Instant::now();
        while !clone.expired() {
            std::thread::sleep(Duration::from_millis(10));
            assert!(t0.elapsed() < Duration::from_secs(3), "deadline never expired");
        }
        // Expiry counts as cancellation for every clone and every check path.
        assert!(clone.is_cancelled());
        assert!(f.is_cancelled());
        assert!(f.expired());
        // Explicit cancel before deadline behaves the same.
        let g = CancelFlag::new();
        g.set_deadline(Duration::from_secs(60), "/grind");
        g.cancel();
        assert!(g.is_cancelled());
        assert!(!g.expired());
        // Reset clears both.
        g.reset();
        assert!(!g.is_cancelled());
        assert!(g.deadline().is_none());
    }

    #[test]
    fn parse_duration_forms_and_errors() {
        let max = 86_400;
        assert_eq!(parse_duration("300s", max, false).unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("5m", max, false).unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h", max, false).unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration("1h30m", max, false).unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("90m", max, false).unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("2m30s", max, false).unwrap(), Duration::from_secs(150));
        assert_eq!(parse_duration("24h", max, false).unwrap(), Duration::from_secs(86_400));
        assert_eq!(parse_duration("90", max, true).unwrap(), Duration::from_secs(90));
        // Rejections.
        for bad in ["", "   ", "0s", "0", "-5m", "+5m", "5", "5x", "m", "1h5", "abc", "1.5h", "24h1s", "25h", "90", "1h 30m"] {
            let r = parse_duration(bad, max, false);
            assert!(r.is_err(), "'{bad}' should be rejected, got {r:?}");
        }
        assert!(parse_duration("0", max, true).is_err());
        assert!(parse_duration("86401", max, true).is_err());
        assert_eq!(format_duration(Duration::from_secs(5400)), "1h30m");
        assert_eq!(format_duration(Duration::from_secs(300)), "5m");
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
        assert_eq!(format_duration(Duration::from_secs(3600)), "1h");
    }

    #[test]
    fn huge_deadline_saturates_instead_of_panicking() {
        // `Instant::now() + Duration::MAX` overflows and would panic; the
        // deadline should still be set (far in the future) without panicking.
        let f = CancelFlag::new();
        f.set_deadline(Duration::MAX, "/grind");
        assert!(f.deadline().is_some());
        assert!(!f.expired());
        assert_eq!(f.deadline_kind(), Some("/grind"));
    }
}
