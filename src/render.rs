//! Turns Loki results into compact text for a model's context window.
//!
//! Loki's JSON repeats every label on every stream and nests lines two levels
//! deep. For a model that's mostly noise: the labels shared by every stream
//! are printed once, each stream gets a short handle, and lines come out in
//! time order with their handle, so a page of logs costs roughly what the
//! lines themselves do. Every renderer stops at the caps in [`Budget`] and
//! says so, because a silently cut result reads as "that's all there is".

use std::collections::BTreeMap;
use std::fmt::Write;

use jiff::Timestamp;

use crate::loki::{Direction, Labels, Pattern, Sample, Stream};

/// One log line can be a 40 KB JSON blob or a stack trace; past this it's
/// cheaper for the model to narrow the query than to read the rest.
pub const MAX_LINE_CHARS: usize = 2_000;

#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub max_lines: usize,
    pub max_bytes: usize,
}

pub fn labels(set: &Labels) -> String {
    let inner: Vec<String> = set.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
    format!("{{{}}}", inner.join(", "))
}

fn truncate(line: &str) -> (&str, bool) {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((at, _)) => (&line[..at], true),
        None => (line, false),
    }
}

/// Labels whose value is identical in every stream, so they can be printed
/// once instead of once per stream.
fn common_labels<'a>(sets: impl Iterator<Item = &'a Labels> + Clone) -> Labels {
    let mut iter = sets.clone();
    let Some(first) = iter.next() else {
        return Labels::new();
    };
    first
        .iter()
        .filter(|(k, v)| sets.clone().all(|s| s.get(*k) == Some(*v)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Renders log streams, newest first for [`Direction::Backward`].
///
/// `requested` is the limit sent to Loki: getting that many back means Loki
/// stopped early, so there may be more, and the output ends with the cursor
/// to fetch the next page.
pub fn streams(
    streams: &[Stream],
    direction: Direction,
    requested: usize,
    budget: Budget,
) -> String {
    let mut lines: Vec<(Timestamp, usize, &str)> = streams
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.entries.iter().map(move |e| (e.ts, i, e.line.as_str())))
        .collect();
    let returned = lines.len();
    match direction {
        Direction::Backward => lines.sort_by_key(|l| std::cmp::Reverse(l.0)),
        Direction::Forward => lines.sort_by_key(|l| l.0),
    }
    if lines.is_empty() {
        return "No log lines matched in this time range.".to_string();
    }

    // Fill the budget first, then print the header for only the streams that
    // made it in: a stream whose lines were all cut would be a dangling ref.
    let mut body = String::new();
    let mut kept = 0;
    let mut cut_lines = 0;
    let mut handles: BTreeMap<usize, usize> = BTreeMap::new();
    for (ts, stream, line) in &lines {
        if kept >= budget.max_lines || body.len() >= budget.max_bytes {
            break;
        }
        let next = handles.len() + 1;
        let handle = *handles.entry(*stream).or_insert(next);
        let (text, cut) = truncate(line);
        cut_lines += usize::from(cut);
        let _ = writeln!(
            body,
            "{ts} s{handle} {}{}",
            text.trim_end(),
            if cut { " …[cut]" } else { "" }
        );
        kept += 1;
    }

    let shown = || handles.keys().map(|i| &streams[*i].labels);
    let common = common_labels(shown());
    let mut out = String::new();
    if !common.is_empty() {
        let _ = writeln!(out, "common labels: {}", labels(&common));
    }
    let mut by_handle: Vec<(usize, usize)> = handles.iter().map(|(s, h)| (*h, *s)).collect();
    by_handle.sort();
    for (handle, stream) in by_handle {
        let own: Labels = streams[stream]
            .labels
            .iter()
            .filter(|(k, _)| !common.contains_key(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let _ = writeln!(out, "s{handle} {}", labels(&own));
    }
    out.push('\n');
    out.push_str(&body);
    out.push('\n');

    let order = match direction {
        Direction::Backward => "newest first",
        Direction::Forward => "oldest first",
    };
    let _ = write!(out, "{kept} lines, {order}");
    if cut_lines > 0 {
        let _ = write!(out, "; {cut_lines} cut at {MAX_LINE_CHARS} characters");
    }
    let budget_hit = kept < returned;
    if budget_hit || returned >= requested {
        // The last line printed is the edge of what the model has seen. `end` is
        // exclusive in Loki, so the next page starts right past it.
        let edge = lines[kept - 1].0;
        let why = if budget_hit {
            "output cap reached"
        } else {
            "limit reached"
        };
        let cursor = match direction {
            Direction::Backward => format!("end={}", edge.as_nanosecond()),
            Direction::Forward => format!("start={}", edge.as_nanosecond() + 1),
        };
        let _ = write!(out, ". More may exist ({why}): query again with {cursor}");
    }
    out.push('\n');
    out
}

/// Renders metric results. A vector (one point per series) becomes a table
/// sorted by value, since "which is largest" is nearly always the question;
/// a matrix lists each series' points.
pub fn samples(samples: &[Sample], budget: Budget, unit: &str) -> String {
    if samples.is_empty() {
        return "No series matched in this time range.".to_string();
    }
    let common = common_labels(samples.iter().map(|s| &s.labels));
    let own = |s: &Sample| -> Labels {
        s.labels
            .iter()
            .filter(|(k, _)| !common.contains_key(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let mut out = String::new();
    if !common.is_empty() {
        let _ = writeln!(out, "common labels: {}", labels(&common));
    }

    let instant = samples.iter().all(|s| s.points.len() <= 1);
    let mut shown = 0;
    if instant {
        let mut rows: Vec<(f64, Labels)> = samples
            .iter()
            .map(|s| (s.points.first().map_or(0.0, |p| p.1), own(s)))
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (value, set) in &rows {
            if shown >= budget.max_lines || out.len() >= budget.max_bytes {
                break;
            }
            let _ = writeln!(out, "{:>12} {unit} {}", number(*value), labels(set));
            shown += 1;
        }
    } else {
        for s in samples {
            if shown >= budget.max_lines || out.len() >= budget.max_bytes {
                break;
            }
            let _ = writeln!(out, "{}", labels(&own(s)));
            for (t, v) in &s.points {
                let ts = Timestamp::from_millisecond((t * 1000.0) as i64)
                    .map_or_else(|_| t.to_string(), |ts| ts.to_string());
                let _ = writeln!(out, "  {ts} {}", number(*v));
            }
            shown += 1;
        }
    }
    let _ = write!(out, "\n{shown} of {} series", samples.len());
    if shown < samples.len() {
        out.push_str(" (output cap reached: narrow the selector or aggregate with sum by (...))");
    }
    out.push('\n');
    out
}

pub fn patterns(patterns: &mut [Pattern], budget: Budget) -> String {
    if patterns.is_empty() {
        return "No patterns detected for this selector and range.".to_string();
    }
    patterns.sort_by_key(|p| std::cmp::Reverse(p.total));
    let mut out = String::new();
    let mut shown = 0;
    for p in patterns.iter() {
        if shown >= budget.max_lines || out.len() >= budget.max_bytes {
            break;
        }
        let (text, cut) = truncate(&p.pattern);
        let _ = writeln!(
            out,
            "{:>8}× {}{}",
            p.total,
            text,
            if cut { " …[cut]" } else { "" }
        );
        shown += 1;
    }
    let _ = writeln!(
        out,
        "\n{shown} of {} patterns, most frequent first. <_> marks a variable part.",
        patterns.len()
    );
    out
}

pub fn list(items: &[String], what: &str) -> String {
    if items.is_empty() {
        return format!("No {what} in this time range.");
    }
    format!("{} {what}: {}", items.len(), items.join(", "))
}

/// Counts read better without a trailing `.0`; rates keep a few decimals.
fn number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.0}")
    } else {
        format!("{v:.3}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loki::Entry;

    fn stream(labels: &[(&str, &str)], lines: &[(i128, &str)]) -> Stream {
        Stream {
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            entries: lines
                .iter()
                .map(|(ns, l)| Entry {
                    ts: Timestamp::from_nanosecond(*ns).unwrap(),
                    line: l.to_string(),
                })
                .collect(),
        }
    }

    const ROOMY: Budget = Budget {
        max_lines: 500,
        max_bytes: 65_536,
    };

    #[test]
    fn shared_labels_are_printed_once_and_streams_get_handles() {
        let s = [
            stream(&[("namespace", "argocd"), ("pod", "a")], &[(2, "two")]),
            stream(&[("namespace", "argocd"), ("pod", "b")], &[(1, "one")]),
        ];
        let out = streams(&s, Direction::Backward, 100, ROOMY);
        assert!(
            out.contains("common labels: {namespace=\"argocd\"}"),
            "{out}"
        );
        assert!(
            out.contains("s1 {pod=\"a\"}") && out.contains("s2 {pod=\"b\"}"),
            "{out}"
        );
        assert_eq!(out.matches("argocd").count(), 1, "{out}");
    }

    #[test]
    fn lines_from_different_streams_interleave_newest_first() {
        let s = [
            stream(&[("pod", "a")], &[(3, "a3"), (1, "a1")]),
            stream(&[("pod", "b")], &[(2, "b2")]),
        ];
        let out = streams(&s, Direction::Backward, 100, ROOMY);
        let a3 = out.find("a3").unwrap();
        let b2 = out.find("b2").unwrap();
        let a1 = out.find("a1").unwrap();
        assert!(a3 < b2 && b2 < a1, "{out}");
        assert!(!out.contains("More may exist"), "{out}");
    }

    #[test]
    fn hitting_the_loki_limit_offers_a_cursor_at_the_oldest_line_shown() {
        let s = [stream(&[("pod", "a")], &[(30, "c"), (20, "b"), (10, "a")])];
        let out = streams(&s, Direction::Backward, 3, ROOMY);
        assert!(
            out.contains("limit reached): query again with end=10"),
            "{out}"
        );
    }

    #[test]
    fn the_line_cap_cuts_the_oldest_and_moves_the_cursor_with_it() {
        let s = [stream(&[("pod", "a")], &[(30, "c"), (20, "b"), (10, "a")])];
        let budget = Budget {
            max_lines: 2,
            max_bytes: 65_536,
        };
        let out = streams(&s, Direction::Backward, 100, budget);
        assert!(!out.contains(" a\n"), "{out}");
        assert!(
            out.contains("output cap reached): query again with end=20"),
            "{out}"
        );
    }

    #[test]
    fn forward_paging_resumes_one_nanosecond_past_the_newest_line() {
        let s = [stream(&[("pod", "a")], &[(10, "a"), (20, "b")])];
        let out = streams(&s, Direction::Forward, 2, ROOMY);
        assert!(out.contains("query again with start=21"), "{out}");
    }

    #[test]
    fn overlong_lines_are_cut_on_a_char_boundary_and_flagged() {
        let long = "ø".repeat(MAX_LINE_CHARS + 10);
        let s = [stream(&[("pod", "a")], &[(1, &long)])];
        let out = streams(&s, Direction::Backward, 100, ROOMY);
        assert!(out.contains("…[cut]") && out.contains("1 cut at"), "{out}");
    }

    #[test]
    fn an_instant_vector_is_a_table_sorted_by_value() {
        let mk = |app: &str, v: f64| Sample {
            labels: [("app".to_string(), app.to_string())].into(),
            points: vec![(0.0, v)],
        };
        let out = samples(&[mk("small", 2.0), mk("big", 40.0)], ROOMY, "lines");
        assert!(
            out.find("big").unwrap() < out.find("small").unwrap(),
            "{out}"
        );
        assert!(out.contains("40 lines"), "{out}");
    }
}
