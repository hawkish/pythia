//! Time ranges as a model writes them: `since: "2h"`, or explicit RFC 3339 bounds.
//!
//! Loki is sent integer nanoseconds, never RFC 3339. Its parser accepts both,
//! but nanoseconds are what a log line's own timestamp is, so a paging cursor
//! built from one round-trips exactly instead of losing sub-second digits.

use jiff::{SignedDuration, Timestamp};

/// The window every tool falls back to: wide enough to catch a recent
/// incident, narrow enough that an unfiltered query stays cheap for Loki.
pub const DEFAULT_SINCE: &str = "1h";

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum TimeError {
    #[error("invalid duration {0:?}: use a number and a unit, like 30s, 15m, 2h, 1d or 1w")]
    Duration(String),
    #[error("invalid timestamp {0:?}: use RFC 3339 (2026-11-14T16:00:00Z) or Unix nanoseconds")]
    Timestamp(String),
    #[error("start {start} is not before end {end}")]
    Empty { start: Timestamp, end: Timestamp },
}

/// A relative duration in the subset both we and LogQL understand, so the
/// same text can go into a range vector selector like `[2h]` unchanged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Since {
    amount: i64,
    unit: char,
}

impl Since {
    pub fn parse(text: &str) -> Result<Self, TimeError> {
        let bad = || TimeError::Duration(text.to_string());
        let text = text.trim();
        let unit = text.chars().last().ok_or_else(bad)?;
        let amount: i64 = text[..text.len() - unit.len_utf8()]
            .parse()
            .map_err(|_| bad())?;
        if amount <= 0 || !matches!(unit, 's' | 'm' | 'h' | 'd' | 'w') {
            return Err(bad());
        }
        Ok(Since { amount, unit })
    }

    pub fn duration(self) -> SignedDuration {
        let seconds = match self.unit {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            _ => 604_800,
        };
        SignedDuration::from_secs(self.amount.saturating_mul(seconds))
    }

    /// The LogQL spelling, for `count_over_time(...[2h])`.
    pub fn logql(self) -> String {
        format!("{}{}", self.amount, self.unit)
    }
}

/// Accepts RFC 3339, or bare Unix nanoseconds: the latter is how pythia prints
/// a cursor, so the model can paste one straight back.
pub fn parse_timestamp(text: &str) -> Result<Timestamp, TimeError> {
    let text = text.trim();
    if let Ok(nanos) = text.parse::<i128>() {
        return Timestamp::from_nanosecond(nanos).map_err(|_| TimeError::Timestamp(text.into()));
    }
    text.parse()
        .map_err(|_| TimeError::Timestamp(text.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Range {
    pub start: Timestamp,
    pub end: Timestamp,
}

impl Range {
    /// `start`/`end` win over `since` when given; `since` only fills in a
    /// missing `start`, counting back from `end`.
    pub fn resolve(
        since: Option<&str>,
        start: Option<&str>,
        end: Option<&str>,
        now: Timestamp,
    ) -> Result<Self, TimeError> {
        let end = end.map(parse_timestamp).transpose()?.unwrap_or(now);
        let start = match start {
            Some(s) => parse_timestamp(s)?,
            None => {
                let since = Since::parse(since.unwrap_or(DEFAULT_SINCE))?;
                end.checked_sub(since.duration())
                    .map_err(|_| TimeError::Duration(since.logql()))?
            }
        };
        if start >= end {
            return Err(TimeError::Empty { start, end });
        }
        Ok(Range { start, end })
    }
}

pub fn nanos(ts: Timestamp) -> String {
    ts.as_nanosecond().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn since_counts_back_from_end() {
        let r = Range::resolve(
            Some("2h"),
            None,
            Some("2026-11-14T12:00:00Z"),
            ts("2030-01-01T00:00:00Z"),
        )
        .unwrap();
        assert_eq!(r.start, ts("2026-11-14T10:00:00Z"));
        assert_eq!(r.end, ts("2026-11-14T12:00:00Z"));
    }

    #[test]
    fn the_default_window_is_the_last_hour() {
        let now = ts("2026-11-14T12:00:00Z");
        let r = Range::resolve(None, None, None, now).unwrap();
        assert_eq!(r.start, ts("2026-11-14T11:00:00Z"));
        assert_eq!(r.end, now);
    }

    #[test]
    fn an_explicit_start_overrides_since() {
        let now = ts("2026-11-14T12:00:00Z");
        let r = Range::resolve(Some("1w"), Some("2026-11-14T11:30:00Z"), None, now).unwrap();
        assert_eq!(r.start, ts("2026-11-14T11:30:00Z"));
    }

    #[test]
    fn a_printed_nanosecond_cursor_parses_back_exactly() {
        let t = ts("2026-11-14T11:59:59.123456789Z");
        assert_eq!(parse_timestamp(&nanos(t)).unwrap(), t);
    }

    #[test]
    fn durations_loki_would_reject_are_refused_here_first() {
        for bad in ["", "h", "0h", "-1h", "1.5h", "1y", "2 hours"] {
            assert!(Since::parse(bad).is_err(), "{bad:?} parsed");
        }
        assert_eq!(Since::parse("1d").unwrap().logql(), "1d");
    }

    #[test]
    fn an_inverted_range_is_an_error_not_an_empty_result() {
        let now = ts("2026-11-14T12:00:00Z");
        assert!(matches!(
            Range::resolve(None, Some("2026-11-14T13:00:00Z"), None, now),
            Err(TimeError::Empty { .. })
        ));
    }
}
