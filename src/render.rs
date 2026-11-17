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
pub fn common_labels<'a>(sets: impl Iterator<Item = &'a Labels> + Clone) -> Labels {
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

/// The labels each sample doesn't share with all the others.
pub fn own_labels(s: &Sample, common: &Labels) -> Labels {
    s.labels
        .iter()
        .filter(|(k, _)| !common.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

const CAP_HINT: &str =
    " (output cap reached: narrow the selector or aggregate with sum by (...) or topk)";

/// Renders metric results. A vector (one point per series) becomes a table
/// sorted by value, since "which is largest" is nearly always the question.
/// A matrix becomes one summary line per series, through [`series_summary`].
pub fn samples(samples: &[Sample], budget: Budget, unit: &str) -> String {
    if samples.is_empty() {
        return "No series matched in this time range.".to_string();
    }
    if samples.iter().any(|s| s.points.len() > 1) {
        return series_summary(samples, budget, unit, false);
    }
    let common = common_labels(samples.iter().map(|s| &s.labels));
    let mut out = String::new();
    if !common.is_empty() {
        let _ = writeln!(out, "common labels: {}", labels(&common));
    }

    let mut rows: Vec<(f64, Labels)> = samples
        .iter()
        .map(|s| {
            (
                s.points.first().map_or(0.0, |p| p.1),
                own_labels(s, &common),
            )
        })
        .collect();
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut shown = 0;
    for (value, set) in &rows {
        if shown >= budget.max_lines || out.len() >= budget.max_bytes {
            break;
        }
        let _ = writeln!(out, "{:>12} {unit} {}", number(*value), labels(set));
        shown += 1;
    }
    let _ = write!(out, "\n{shown} of {} series", samples.len());
    if shown < samples.len() {
        out.push_str(CAP_HINT);
    }
    out.push('\n');
    out
}

/// How many cells a sparkline has. Eight is enough to show a step, a spike
/// or a ramp, and short enough that a hundred series still fit on a page.
pub const SPARK_CELLS: usize = 8;

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The one-line shape of a series: what the model would otherwise have to
/// work out from a hundred or more raw points.
#[derive(Debug, PartialEq)]
struct Summary {
    min: f64,
    max: f64,
    mean: f64,
    last: f64,
    /// When `max` happened, in the Unix seconds the APIs return.
    peak_at: f64,
    trend: &'static str,
    /// Points that held no number (`NaN`), such as a rate across a restart.
    gaps: usize,
}

/// Summarises one series' points, which must be in time order. Returns `None`
/// when no point holds a number.
fn summarize(points: &[(f64, f64)]) -> Option<Summary> {
    let finite: Vec<(f64, f64)> = points.iter().copied().filter(|p| p.1.is_finite()).collect();
    let (&first, &last) = (finite.first()?, finite.last()?);
    let (mut min, mut max) = (first.1, first.1);
    let mut peak_at = first.0;
    for &(t, v) in &finite {
        min = min.min(v);
        if v > max {
            max = v;
            peak_at = t;
        }
    }
    let values: Vec<f64> = finite.iter().map(|p| p.1).collect();
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    Some(Summary {
        min,
        max,
        mean,
        last: last.1,
        peak_at,
        trend: trend(&values, min, max, mean),
        gaps: points.len() - finite.len(),
    })
}

/// Below this many points, a quarter is one or two values, so a trend has to
/// hold at most steps to count, rather than only between the ends.
const FEW_POINTS: usize = 8;

/// The range, as a share of the level, below which a series counts as flat:
/// memory moving between 123 MB and 125 MB is not a trend worth naming.
const FLAT_SHARE: f64 = 0.02;

/// Classifies a series by comparing its first and last quarters against its
/// whole range. Kept deliberately crude, so the label stays predictable:
/// - `flat`: the range is under 2% of the mean's size.
/// - `rising` or `falling`: the last quarter's mean moved by at least a
///   quarter of the range from the first quarter's.
/// - `swinging`: fewer than eight points whose direction changes at more
///   than half the steps. With so few points, the ends alone would call that
///   a trend.
/// - `spiky`: no trend, but at most one point in ten sits more than half the
///   range away from the median.
/// - `steady`: varies, with neither a trend nor outliers.
fn trend(values: &[f64], min: f64, max: f64, mean: f64) -> &'static str {
    let range = max - min;
    if values.len() < 2 {
        return "single point";
    }
    if range <= (FLAT_SHARE * mean.abs()).max(1e-9) {
        return "flat";
    }
    let quarter = (values.len() / 4).max(1);
    let avg = |s: &[f64]| s.iter().sum::<f64>() / s.len() as f64;
    let moved = (avg(&values[values.len() - quarter..]) - avg(&values[..quarter])) / range;
    if moved.abs() >= 0.25 {
        if values.len() < FEW_POINTS && reversals(values) * 2 > values.len() - 2 {
            return "swinging";
        }
        return if moved > 0.0 { "rising" } else { "falling" };
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[sorted.len() / 2];
    let outliers = values
        .iter()
        .filter(|v| (*v - median).abs() > range / 2.0)
        .count();
    if outliers > 0 && outliers * 10 <= values.len() {
        "spiky"
    } else {
        "steady"
    }
}

/// How often a series changes direction between consecutive points. A step
/// with no change doesn't count as a direction.
fn reversals(values: &[f64]) -> usize {
    let signs: Vec<f64> = values
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|d| *d != 0.0)
        .map(f64::signum)
        .collect();
    signs.windows(2).filter(|s| s[0] != s[1]).count()
}

/// Draws `points` in `cells` cells on a shared time axis from `t0` to `t1`,
/// so every series in one result lines up. Each cell shows the largest value
/// that falls in it, so a one-point spike can't fall between cells. A cell
/// with no data is `·`.
fn sparkline(
    points: &[(f64, f64)],
    cells: usize,
    (t0, t1): (f64, f64),
    (min, max): (f64, f64),
) -> String {
    let mut buckets: Vec<Option<f64>> = vec![None; cells.max(1)];
    let last = buckets.len() - 1;
    let span = t1 - t0;
    for &(t, v) in points.iter().filter(|p| p.1.is_finite()) {
        let i = if span > 0.0 {
            (((t - t0) / span) * buckets.len() as f64) as usize
        } else {
            0
        };
        let cell = &mut buckets[i.min(last)];
        *cell = Some(cell.map_or(v, |c: f64| c.max(v)));
    }
    let range = max - min;
    buckets
        .iter()
        .map(|c| match c {
            None => '·',
            Some(_) if range <= 0.0 => BLOCKS[0],
            Some(v) => BLOCKS[(((v - min) / range) * 7.0).round().clamp(0.0, 7.0) as usize],
        })
        .collect()
}

/// Renders a matrix as one line per series: its own labels, a sparkline,
/// the trend, and min, max (with when), mean and last. Series are sorted by
/// max, largest first, because "which one spiked" is nearly always the
/// question. With `points`, each series' raw points follow its line, for
/// when the exact shape matters.
pub fn series_summary(samples: &[Sample], budget: Budget, unit: &str, points: bool) -> String {
    if samples.is_empty() {
        return "No series matched in this time range.".to_string();
    }
    let common = common_labels(samples.iter().map(|s| &s.labels));
    let times = samples.iter().flat_map(|s| s.points.iter().map(|p| p.0));
    let t0 = times.clone().fold(f64::INFINITY, f64::min);
    let t1 = times.clone().fold(f64::NEG_INFINITY, f64::max);
    // No more cells than there are distinct timestamps: with four points
    // over eight cells, every other cell would be empty and read as a gap
    // that isn't there.
    let mut distinct: Vec<f64> = times.collect();
    distinct.sort_by(f64::total_cmp);
    distinct.dedup();
    let cells = distinct.len().clamp(1, SPARK_CELLS);

    let mut rows: Vec<(&Sample, Option<Summary>)> =
        samples.iter().map(|s| (s, summarize(&s.points))).collect();
    // Series with no numbers at all go last.
    rows.sort_by(|a, b| match (&a.1, &b.1) {
        (Some(x), Some(y)) => y.max.total_cmp(&x.max),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });

    let mut out = String::new();
    if !common.is_empty() {
        let _ = writeln!(out, "common labels: {}", labels(&common));
    }
    let unit = if unit.is_empty() {
        String::new()
    } else {
        format!(" {unit}")
    };
    let mut shown = 0;
    let mut points_cut = false;
    for (s, summary) in &rows {
        if shown >= budget.max_lines || out.len() >= budget.max_bytes {
            break;
        }
        // A lone series has only common labels, already printed once above.
        let own = own_labels(s, &common);
        let set = if own.is_empty() {
            String::new()
        } else {
            format!("{} ", labels(&own))
        };
        match summary {
            None => {
                let _ = writeln!(out, "{set}no numeric values ({} points)", s.points.len());
            }
            Some(m) => {
                // A flat series has no peak worth dating: its "max" is
                // the first point, which only adds a timestamp to read.
                let peak = if m.trend == "flat" {
                    String::new()
                } else {
                    format!(" at {}", instant(m.peak_at))
                };
                let _ = write!(
                    out,
                    "{set}{} {} min {} max {}{unit}{peak} mean {} last {}",
                    sparkline(&s.points, cells, (t0, t1), (m.min, m.max)),
                    m.trend,
                    number(m.min),
                    number(m.max),
                    number(m.mean),
                    number(m.last),
                );
                if m.gaps > 0 {
                    let _ = write!(out, " ({} of {} points NaN)", m.gaps, s.points.len());
                }
                out.push('\n');
            }
        }
        if points {
            for (i, (t, v)) in s.points.iter().enumerate() {
                if out.len() >= budget.max_bytes {
                    let _ = writeln!(out, "  … {} more points", s.points.len() - i);
                    points_cut = true;
                    break;
                }
                let _ = writeln!(out, "  {} {}", instant(*t), number(*v));
            }
        }
        shown += 1;
    }

    let _ = write!(
        out,
        "\n{shown} of {} series, largest max first",
        samples.len()
    );
    if shown < samples.len() || points_cut {
        out.push_str(CAP_HINT);
    }
    let _ = write!(
        out,
        ". Sparklines span {} to {} in {cells} cells, each scaled to its own series; · is a cell with no data.",
        instant(t0),
        instant(t1),
    );
    out.push('\n');
    out
}

/// A point's time, from the Unix seconds Loki and Prometheus both return.
pub fn instant(t: f64) -> String {
    Timestamp::from_millisecond((t * 1000.0).round() as i64)
        .map_or_else(|_| t.to_string(), |ts| ts.to_string())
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
/// Values too small for three decimals, like a latency in seconds or an error
/// ratio, switch to scientific notation instead of printing as 0.000.
pub fn number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.0}")
    } else if v.is_finite() && v.abs() < 0.001 {
        format!("{v:.3e}")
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

    /// Points one step (30 s) apart, starting at t=0.
    fn pts(values: &[f64]) -> Vec<(f64, f64)> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| (i as f64 * 30.0, *v))
            .collect()
    }

    fn series(pod: &str, values: &[f64]) -> Sample {
        Sample {
            labels: [
                ("job".to_string(), "rabbitmq".to_string()),
                ("pod".to_string(), pod.to_string()),
            ]
            .into(),
            points: pts(values),
        }
    }

    fn trend_of(values: &[f64]) -> &'static str {
        summarize(&pts(values)).unwrap().trend
    }

    #[test]
    fn a_ramp_is_rising_and_its_reverse_is_falling() {
        let ramp: Vec<f64> = (0..40).map(f64::from).collect();
        assert_eq!(trend_of(&ramp), "rising");
        let down: Vec<f64> = ramp.iter().rev().copied().collect();
        assert_eq!(trend_of(&down), "falling");
    }

    #[test]
    fn a_step_up_halfway_is_rising() {
        let step: Vec<f64> = (0..40).map(|i| if i < 20 { 1.0 } else { 9.0 }).collect();
        assert_eq!(trend_of(&step), "rising");
    }

    #[test]
    fn a_constant_is_flat_even_at_a_large_value() {
        assert_eq!(trend_of(&[1.7946e9; 20]), "flat");
        assert_eq!(trend_of(&[0.0; 20]), "flat");
    }

    #[test]
    fn one_spike_in_the_middle_is_spiky() {
        let mut v = vec![2.0; 40];
        v[17] = 50.0;
        assert_eq!(trend_of(&v), "spiky");
        let m = summarize(&pts(&v)).unwrap();
        assert_eq!((m.max, m.peak_at), (50.0, 17.0 * 30.0));
    }

    #[test]
    fn noise_around_a_level_is_steady() {
        let v: Vec<f64> = (0..40).map(|i| 10.0 + f64::from(i % 3)).collect();
        assert_eq!(trend_of(&v), "steady");
    }

    #[test]
    fn a_single_point_says_so_and_all_nan_has_no_summary() {
        assert_eq!(trend_of(&[4.0]), "single point");
        assert_eq!(summarize(&pts(&[f64::NAN, f64::NAN])), None);
    }

    #[test]
    fn nan_points_are_skipped_and_counted() {
        let m = summarize(&pts(&[1.0, f64::NAN, 3.0])).unwrap();
        assert_eq!(
            (m.min, m.max, m.mean, m.last, m.gaps),
            (1.0, 3.0, 2.0, 3.0, 1)
        );
    }

    #[test]
    fn sparklines_scale_per_series_and_mark_empty_cells() {
        let axis = (0.0, 210.0);
        let ramp = pts(&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        assert_eq!(sparkline(&ramp, 8, axis, (0.0, 7.0)), "▁▂▃▄▅▆▇█");
        let flat = pts(&[5.0; 8]);
        assert_eq!(sparkline(&flat, 8, axis, (5.0, 5.0)), "▁▁▁▁▁▁▁▁");
        // Data only in the first half of the shared axis.
        let early = pts(&[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(sparkline(&early, 8, axis, (1.0, 4.0)), "▁▃▆█····");
        let gap = pts(&[1.0, f64::NAN, f64::NAN, f64::NAN, 1.0, 1.0, 1.0, 1.0]);
        assert_eq!(sparkline(&gap, 8, axis, (1.0, 1.0)), "▁···▁▁▁▁");
    }

    #[test]
    fn a_one_point_spike_survives_being_bucketed() {
        let mut v = vec![0.0; 120];
        v[61] = 9.0;
        let line = sparkline(&pts(&v), 8, (0.0, 119.0 * 30.0), (0.0, 9.0));
        assert_eq!(line.chars().filter(|c| *c == '█').count(), 1, "{line}");
    }

    #[test]
    fn a_short_result_gets_one_cell_per_timestamp_not_false_gaps() {
        // The shape of a real 4-point range result from the home cluster.
        let s = [series(
            "a",
            &[289_206_272.0, 244_895_744.0, 292_990_976.0, 255_782_912.0],
        )];
        let out = series_summary(&s, ROOMY, "", false);
        assert!(out.contains("\n▇▁█▃ swinging"), "{out}");
        assert!(!out.contains('·'.to_string().repeat(2).as_str()), "{out}");
        assert!(out.contains("in 4 cells"), "{out}");
    }

    #[test]
    fn a_short_series_that_keeps_reversing_is_swinging_not_falling() {
        assert_eq!(trend_of(&[289.0, 244.0, 292.0, 255.0]), "swinging");
        // Monotonic over the same few points is still a trend.
        assert_eq!(trend_of(&[143.0, 136.0, 135.0, 132.0]), "falling");
        assert_eq!(trend_of(&[125.0, 130.0, 134.0, 132.0]), "rising");
    }

    #[test]
    fn a_change_under_two_percent_of_the_level_is_flat() {
        // 123.4 MB to 125.6 MB: 1.8% of the level, from the home cluster.
        assert_eq!(trend_of(&[123.4e6, 125.7e6, 125.4e6, 125.6e6]), "flat");
        // The same absolute change near zero is not.
        assert_eq!(trend_of(&[0.0, 1.0, 2.0, 2.3]), "rising");
    }

    #[test]
    fn a_long_noisy_ramp_is_still_rising() {
        let v: Vec<f64> = (0..60)
            .map(|i| f64::from(i) + if i % 2 == 0 { 3.0 } else { -3.0 })
            .collect();
        assert_eq!(trend_of(&v), "rising");
    }

    #[test]
    fn a_matrix_is_one_line_per_series_sorted_by_max() {
        let mut spike = vec![1.0; 40];
        spike[10] = 80.0;
        let s = [
            series("rabbitmq-0", &[3.0; 40]),
            series("rabbitmq-1", &spike),
        ];
        let out = series_summary(&s, ROOMY, "", false);
        assert!(out.contains("common labels: {job=\"rabbitmq\"}"), "{out}");
        let (one, zero) = (
            out.find("rabbitmq-1").unwrap(),
            out.find("rabbitmq-0").unwrap(),
        );
        assert!(one < zero, "{out}");
        assert!(
            out.contains("spiky min 1 max 80 at 1970-01-01T00:05:00Z"),
            "{out}"
        );
        assert!(out.contains("flat min 3 max 3 mean 3 last 3"), "{out}");
        assert!(out.contains("2 of 2 series, largest max first."), "{out}");
        assert_eq!(out.lines().count(), 5, "{out}");
    }

    #[test]
    fn samples_summarises_a_matrix_instead_of_printing_every_point() {
        let ramp: Vec<f64> = (0..120).map(f64::from).collect();
        let out = samples(&[series("rabbitmq-0", &ramp)], ROOMY, "");
        assert!(out.contains("rising"), "{out}");
        assert!(out.len() < 400, "{} bytes:\n{out}", out.len());
    }

    #[test]
    fn points_print_under_their_series_until_the_byte_cap() {
        let s = [series("rabbitmq-0", &[1.0, 2.0])];
        let out = series_summary(&s, ROOMY, "", true);
        assert!(out.contains("\n  1970-01-01T00:00:30Z 2\n"), "{out}");

        let many: Vec<f64> = (0..1000).map(f64::from).collect();
        let tight = Budget {
            max_lines: 500,
            max_bytes: 2_000,
        };
        let out = series_summary(&[series("rabbitmq-0", &many)], tight, "", true);
        assert!(out.contains("more points"), "{out}");
        assert!(out.contains("output cap reached"), "{out}");
    }

    #[test]
    fn the_series_cap_says_how_many_were_left_out() {
        let s: Vec<Sample> = (0..5)
            .map(|i| series(&format!("p{i}"), &[f64::from(i), 0.0]))
            .collect();
        let budget = Budget {
            max_lines: 2,
            max_bytes: 65_536,
        };
        let out = series_summary(&s, budget, "", false);
        assert!(out.contains("2 of 5 series"), "{out}");
        assert!(out.contains("output cap reached"), "{out}");
    }

    #[test]
    fn series_with_no_numbers_sort_last_and_say_so() {
        let s = [
            series("dead", &[f64::NAN, f64::NAN]),
            series("live", &[1.0, 2.0]),
        ];
        let out = series_summary(&s, ROOMY, "", false);
        assert!(
            out.find("live").unwrap() < out.find("dead").unwrap(),
            "{out}"
        );
        assert!(out.contains("no numeric values (2 points)"), "{out}");
    }

    #[test]
    fn tiny_values_keep_their_digits() {
        assert_eq!(number(0.000_42), "4.200e-4");
        assert_eq!(number(0.5), "0.500");
        assert_eq!(number(12.0), "12");
        assert_eq!(number(f64::NAN), "NaN");
    }
}
