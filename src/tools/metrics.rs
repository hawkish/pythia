//! The metric tools, registered only when `PROMETHEUS_URL` is set.
//!
//! They follow the log tools' rules: assume no labels, compact every result,
//! and never cut one without saying so. Three tools, not a passthrough of the
//! whole Prometheus API, because every extra tool makes a weaker model's
//! choice harder:
//! - `metric_summary`: what's unhealthy, as `error_summary` is for logs.
//! - `query_prometheus`: PromQL, with each series compacted to one line.
//! - `metrics_for`: from the labels a log stream printed to the metrics
//!   Prometheus has for the same pod.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::time::Duration;

use jiff::Timestamp;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{lenient, parse_selector, Pythia, TimeArgs};
use crate::loki::{Labels, Sample};
use crate::prom::{Answer, Prom};
use crate::render::{self, Budget};
use crate::time::{Range, Since};

/// Added to the server instructions when Prometheus is configured.
pub const METRIC_INSTRUCTIONS: &str = r#"

pythia also reads metrics from Prometheus:
- metric_summary is the counterpart to error_summary: firing alerts, targets Prometheus can't scrape (with the scrape error), processes that started or restarted in the window, and targets that dropped out. Narrow it with selector.
- metrics_for takes a log stream's labels, as error_summary printed them, and lists the metrics Prometheus has for the same thing. It drops labels Prometheus doesn't have, like container or service_name, and says which.
- query_prometheus runs PromQL. Each series comes back as one line with a sparkline, its trend, and min, max (with when), mean and last. Use rate() on counters: a raw counter only ever rises.

When a log stream is erroring, call metrics_for with its labels, then query_prometheus on the two or three metrics that matter, over the same time range."#;

/// Rows per metric_summary section: enough for an incident, few enough that
/// all four sections fit on a screen.
const SECTION_ROWS: usize = 25;

/// Prometheus refuses a range query of more than 11,000 points per series.
const MAX_POINTS: u64 = 11_000;

/// Roughly how many points an automatic step aims for: enough to show a
/// shape, few enough that `points: true` stays readable.
const TARGET_POINTS: u64 = 120;

/// The smallest automatic step. Finer than a typical scrape interval would
/// only repeat the same samples.
const MIN_STEP: u64 = 15;

/// Series `metrics_for` asks Prometheus for, at most. A pod rarely has more,
/// and a selector that matches more is too broad to be useful anyway.
const SERIES_LIMIT: usize = 10_000;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MetricSummaryArgs {
    /// How far back to look: a number and a unit, like "1h" or "1d". Default "1h".
    pub since: Option<String>,
    /// Only look at series matching this selector, like {namespace="rabbitmq"} or {job="argocd"}. Default: everything Prometheus scrapes.
    pub selector: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryPrometheusArgs {
    /// A PromQL query, like sum by (pod) (rate(rabbitmq_global_messages_received_total[5m])).
    pub query: String,
    /// Evaluate once at `end` instead of over the range, for "what is it now". Default false.
    #[serde(default, deserialize_with = "lenient::bool")]
    pub instant: Option<bool>,
    /// Resolution between points, like "1m" or "15m". Default: about 120 points over the range.
    pub step: Option<String>,
    /// Also print every point under each series' summary line. Default false.
    #[serde(default, deserialize_with = "lenient::bool")]
    pub points: Option<bool>,
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MetricsForArgs {
    /// A selector, typically a log stream's labels copied from error_summary, like {namespace="rabbitmq", pod="rabbitmq-1", container="rabbitmq"}. Labels Prometheus doesn't have are dropped.
    pub selector: String,
    /// Only list metrics whose name contains this, ignoring case, like "queue" or "memory". Letters, digits, _ and : only.
    pub name: Option<String>,
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[tool_router(router = metric_router, vis = "pub(super)")]
impl Pythia {
    #[tool(
        description = "Start here for metrics: firing alerts, targets Prometheus can't scrape (with the scrape error), processes that started or restarted in the window, and targets that dropped out. Call it with no arguments first, then narrow it with selector. Use the labels it prints with metrics_for and query_prometheus.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn metric_summary(
        &self,
        Parameters(args): Parameters<MetricSummaryArgs>,
    ) -> Result<String, String> {
        let prom = self.prom()?;
        let since =
            Since::parse(args.since.as_deref().unwrap_or("1h")).map_err(|e| e.to_string())?;
        let window = since.logql();
        let secs = since.duration().as_secs();
        let sel = match args.selector.as_deref().map(str::trim) {
            None | Some("") => String::new(),
            Some(s) => {
                parse_selector(s)?;
                s.to_string()
            }
        };
        let now = Timestamp::now();
        let q = |text: String| async move { prom.query(&text, now).await };

        let (alerts, rules, targets, up, started, restarts, dropped) = tokio::join!(
            prom.alerts(),
            prom.alert_rule_count(),
            prom.targets(),
            q(format!("up{sel}")),
            q(format!("process_start_time_seconds{sel} > time() - {secs}")),
            q(format!(
                "changes(process_start_time_seconds{sel}[{window}]) > 0"
            )),
            q(format!(
                "min_over_time(up{sel}[{window}]) == 0 and on (job, instance) up{sel} == 1"
            )),
        );

        let scope = if sel.is_empty() {
            "every target".to_string()
        } else {
            sel.clone()
        };
        let mut out = format!("Metrics over the last {window} for {scope}.\n");

        // Which (job, instance) pairs the selector covers, so the alerts and
        // targets APIs, which take no selector, can be narrowed to match.
        let selected: Option<BTreeSet<(String, String)>> = match (&sel.is_empty(), &up) {
            (true, _) => None,
            (false, Ok(a)) => Some(a.samples.iter().map(|s| job_instance(&s.labels)).collect()),
            (false, Err(_)) => None,
        };

        out.push_str("\n## Alerts\n");
        match (alerts, rules) {
            (_, Ok(0)) => out.push_str(
                "No alerting rules are loaded, so no alerts here says nothing about health.\n",
            ),
            (Ok(alerts), _) => {
                // An alert from an aggregated rule may carry no job or
                // instance, so the selector can't place it. It's kept and
                // marked rather than silently dropped.
                let unplaced = |a: &crate::prom::Alert| {
                    selected.is_some()
                        && !a.labels.contains_key("job")
                        && !a.labels.contains_key("instance")
                };
                let alerts: Vec<_> = alerts
                    .into_iter()
                    .filter(|a| {
                        unplaced(a)
                            || selected
                                .as_ref()
                                .is_none_or(|set| set.contains(&job_instance(&a.labels)))
                    })
                    .collect();
                if alerts.is_empty() {
                    out.push_str("None firing or pending.\n");
                }
                let rows = alerts.iter().map(|a| {
                    let mark = if unplaced(a) {
                        " (has no job or instance, so it may be outside the selector)"
                    } else {
                        ""
                    };
                    let since = a
                        .active_at
                        .map(|t| format!(" since {t}"))
                        .unwrap_or_default();
                    let summary = a
                        .annotations
                        .get("summary")
                        .or_else(|| a.annotations.get("description"))
                        .map(|s| format!(": {s}"))
                        .unwrap_or_default();
                    (
                        a.labels.clone(),
                        format!("{}{since}{summary}{mark}", a.state),
                    )
                });
                section(&mut out, rows.collect());
            }
            (Err(e), _) => {
                let _ = writeln!(out, "unavailable: {e}");
            }
        }

        out.push_str("\n## Targets Prometheus can't scrape\n");
        match targets {
            Ok(targets) => {
                let total = targets.len();
                let down: Vec<_> = targets
                    .into_iter()
                    .filter(|t| t.health != "up")
                    .filter(|t| {
                        selected
                            .as_ref()
                            .is_none_or(|set| set.contains(&job_instance(&t.labels)))
                    })
                    .collect();
                if down.is_empty() {
                    let _ = writeln!(
                        out,
                        "None: every selected target is up ({total} active in all)."
                    );
                }
                let rows = down.iter().map(|t| {
                    let when = t
                        .last_scrape
                        .map(|ts| format!(", last tried {ts}"))
                        .unwrap_or_else(|| ", never scraped".into());
                    let error = if t.last_error.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", t.last_error)
                    };
                    (t.labels.clone(), format!("{}{when}{error}", t.health))
                });
                section(&mut out, rows.collect());
            }
            Err(e) => {
                let _ = writeln!(out, "unavailable: {e}");
            }
        }

        out.push_str("\n## Processes that started or restarted\n");
        match (started, restarts) {
            (Ok(started), Ok(restarts)) => {
                let rows = process_rows(&started, &restarts);
                if rows.is_empty() {
                    let _ = writeln!(
                        out,
                        "None: no process_start_time_seconds in the last {window}."
                    );
                }
                section(&mut out, rows);
            }
            (Err(e), _) | (_, Err(e)) => {
                let _ = writeln!(out, "unavailable: {e}");
            }
        }

        out.push_str("\n## Targets that were down during the window, but are up now\n");
        match dropped {
            Ok(a) if a.samples.is_empty() => out.push_str("None.\n"),
            Ok(a) => section(
                &mut out,
                a.samples
                    .iter()
                    .map(|s| (s.labels.clone(), "was down".to_string()))
                    .collect(),
            ),
            Err(e) => {
                let _ = writeln!(out, "unavailable: {e}");
            }
        }
        Ok(out)
    }

    #[tool(
        description = "Run a PromQL query over the time range. Each series comes back as one line: a sparkline, its trend, and min, max (with when), mean and last, sorted by max. Pass instant: true for one value per series at the end of the range, or points: true for the raw values. Use rate() or increase() on counters.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn query_prometheus(
        &self,
        Parameters(args): Parameters<QueryPrometheusArgs>,
    ) -> Result<String, String> {
        let prom = self.prom()?;
        let range = args.time.range()?;
        let mut out = String::new();
        let answer = if args.instant.unwrap_or(false) {
            prom.query(&args.query, range.end).await
        } else {
            let (step, note) = step_for(range, args.step.as_deref())?;
            if let Some(note) = note {
                let _ = writeln!(out, "{note}\n");
            }
            prom.query_range(&args.query, range, step).await
        }
        .map_err(|e| e.to_string())?;

        notes(&mut out, &answer);
        out.push_str(&if args.points.unwrap_or(false) {
            render::series_summary(&answer.samples, self.budget, "", true)
        } else {
            render::samples(&answer.samples, self.budget, "")
        });
        Ok(out)
    }

    #[tool(
        description = "List the metrics Prometheus has for a selector, typically a log stream's labels copied from error_summary. Drops labels Prometheus doesn't have (like container or service_name) and says which, then lists each metric's type, series count and help text. Use it to pick metrics for query_prometheus instead of guessing names.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn metrics_for(
        &self,
        Parameters(args): Parameters<MetricsForArgs>,
    ) -> Result<String, String> {
        let prom = self.prom()?;
        let range = args.time.range()?;
        let matchers = parse_selector(&args.selector)?;
        let name = name_filter(args.name.as_deref())?;
        let known: BTreeSet<String> = prom
            .labels(&[], range)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        let (kept, dropped): (Vec<_>, Vec<_>) =
            matchers.iter().partition(|m| known.contains(m.name));
        let dropped: Vec<&str> = dropped.iter().map(|m| m.name).collect();
        if kept.is_empty() {
            return Err(format!(
                "Prometheus has none of the labels in {}: {}. Its labels include {}.",
                args.selector,
                dropped.join(", "),
                shared_hint(&known)
            ));
        }
        let mut parts: Vec<String> = kept
            .iter()
            .map(|m| format!("{}{}{}", m.name, m.op, m.value))
            .collect();
        // Filtered by Prometheus, not here, so a pod with a thousand series
        // sends back only the few that match.
        if let Some(name) = name {
            parts.push(format!(r#"__name__=~"(?i).*{name}.*""#));
        }
        let selector = format!("{{{}}}", parts.join(", "));

        let (series, meta) = tokio::join!(
            prom.series(std::slice::from_ref(&selector), range, Some(SERIES_LIMIT)),
            prom.metadata(None),
        );
        let series = series.map_err(|e| e.to_string())?;
        // Metadata only adds help text, so a server without the endpoint
        // still gets the list.
        let meta = meta.unwrap_or_default();

        let mut out = String::new();
        if !dropped.is_empty() {
            let _ = writeln!(
                out,
                "Dropped labels Prometheus doesn't have: {}.",
                dropped.join(", ")
            );
        }
        let _ = writeln!(out, "Selector: {selector}\n");
        out.push_str(&metric_list(
            &series,
            &meta,
            &kept_names(&kept),
            name.is_some(),
            self.budget,
        ));
        if series.len() >= SERIES_LIMIT {
            let _ = writeln!(
                out,
                "Stopped at {SERIES_LIMIT} series: narrow the selector to see every metric."
            );
        }
        Ok(out)
    }
}

impl Pythia {
    fn prom(&self) -> Result<&Prom, String> {
        self.prom
            .as_ref()
            .ok_or_else(|| "Prometheus isn't configured: set PROMETHEUS_URL.".to_string())
    }
}

fn job_instance(labels: &Labels) -> (String, String) {
    let get = |k: &str| labels.get(k).cloned().unwrap_or_default();
    (get("job"), get("instance"))
}

/// Prints `rows` with the labels they all share once, then one line each,
/// capped at [`SECTION_ROWS`].
fn section(out: &mut String, rows: Vec<(Labels, String)>) {
    if rows.is_empty() {
        return;
    }
    let common = render::common_labels(rows.iter().map(|r| &r.0));
    if !common.is_empty() && rows.len() > 1 {
        let _ = writeln!(out, "common labels: {}", render::labels(&common));
    }
    for (labels, text) in rows.iter().take(SECTION_ROWS) {
        let own: Labels = if rows.len() > 1 {
            labels
                .iter()
                .filter(|(k, _)| !common.contains_key(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        } else {
            labels.clone()
        };
        let _ = writeln!(out, "{} {text}", render::labels(&own));
    }
    if rows.len() > SECTION_ROWS {
        let _ = writeln!(
            out,
            "… and {} more: narrow it with selector.",
            rows.len() - SECTION_ROWS
        );
    }
}

/// Joins "started in the window" with "restarted N times", newest start
/// first. A process can appear in only the second, when it restarted and
/// then stopped reporting, as a pod that was replaced does.
fn process_rows(started: &Answer, restarts: &Answer) -> Vec<(Labels, String)> {
    let key = |s: &Sample| -> Labels {
        let mut l = s.labels.clone();
        l.remove("__name__");
        l
    };
    let value = |s: &Sample| s.points.first().map_or(f64::NAN, |p| p.1);
    let counts: BTreeMap<Labels, f64> = restarts
        .samples
        .iter()
        .map(|s| (key(s), value(s)))
        .collect();
    let mut rows: Vec<(f64, Labels, String)> = Vec::new();
    for s in &started.samples {
        let labels = key(s);
        let at = value(s);
        let times = counts.get(&labels).copied().unwrap_or(0.0);
        let restarted = if times > 0.0 {
            format!(
                ", {} restart{} in the window",
                render::number(times),
                plural(times)
            )
        } else {
            String::new()
        };
        rows.push((
            at,
            labels,
            format!("started {}{restarted}", render::instant(at)),
        ));
    }
    let seen: BTreeSet<Labels> = rows.iter().map(|r| r.1.clone()).collect();
    for (labels, times) in counts {
        if !seen.contains(&labels) {
            rows.push((
                f64::NEG_INFINITY,
                labels,
                format!(
                    "{} restart{} in the window, and no longer reporting",
                    render::number(times),
                    plural(times)
                ),
            ));
        }
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    rows.into_iter().map(|(_, l, t)| (l, t)).collect()
}

fn plural(n: f64) -> &'static str {
    if n == 1.0 {
        ""
    } else {
        "s"
    }
}

/// Picks the step for a range query, and says so when it had to change the
/// one the caller asked for.
fn step_for(range: Range, asked: Option<&str>) -> Result<(Duration, Option<String>), String> {
    let span = range
        .end
        .duration_since(range.start)
        .as_secs()
        .max(1)
        .unsigned_abs();
    let fewest = span.div_ceil(MAX_POINTS).max(1);
    match asked.map(str::trim).filter(|s| !s.is_empty()) {
        Some(text) => {
            let step = Since::parse(text)
                .map_err(|_| {
                    format!("invalid step {text:?}: use a number and a unit, like 30s, 1m or 15m")
                })?
                .duration()
                .as_secs()
                .unsigned_abs();
            if step < fewest {
                return Ok((
                    Duration::from_secs(fewest),
                    Some(format!(
                        "step {text} would be more than {MAX_POINTS} points per series, which Prometheus refuses; used {fewest}s instead."
                    )),
                ));
            }
            Ok((Duration::from_secs(step), None))
        }
        None => Ok((
            Duration::from_secs((span / TARGET_POINTS).max(MIN_STEP).max(fewest)),
            None,
        )),
    }
}

/// Prometheus's warnings and infos, and native histograms pythia doesn't
/// draw, go above the result: they change what it means.
fn notes(out: &mut String, answer: &Answer) {
    for note in &answer.notes {
        let _ = writeln!(out, "Prometheus says: {note}");
    }
    if answer.histograms > 0 {
        let _ = writeln!(
            out,
            "{} series hold native histograms, which aren't shown: use histogram_quantile() or histogram_count() on them.",
            answer.histograms
        );
    }
    if !answer.notes.is_empty() || answer.histograms > 0 {
        out.push('\n');
    }
}

/// Checks the `name` argument. Metric names only hold letters, digits, `_`
/// and `:`, so allowing nothing else means the text goes into a PromQL regex
/// with no escaping, and a typo like "queue*" gets a clear answer instead of
/// a regex error.
fn name_filter(name: Option<&str>) -> Result<Option<&str>, String> {
    match name.map(str::trim) {
        None | Some("") => Ok(None),
        Some(n) if n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':') => {
            Ok(Some(n))
        }
        Some(n) => Err(format!(
            "name {n:?} can only hold letters, digits, _ and :, the characters metric names use. It matches any part of a name, so \"queue\" finds rabbitmq_queue_messages."
        )),
    }
}

/// Above this many app metrics, an unfiltered list ends with a suggestion
/// to narrow it with `name`.
const LONG_LIST: usize = 40;

/// Words in metric names too generic to narrow anything: units, suffixes,
/// and the parts of a histogram or summary.
const GENERIC_WORDS: [&str; 12] = [
    "total", "seconds", "bytes", "count", "sum", "bucket", "info", "ratio", "created", "max",
    "min", "time",
];

/// The word that occurs in the most metric names, after each name's first
/// word (its namespace, like `rabbitmq`) and generic words, as an example
/// that's sure to match something.
fn common_word<'a>(names: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in names {
        let words: BTreeSet<&str> = name
            .split(['_', ':'])
            .skip(1)
            .filter(|w| w.len() > 2 && !GENERIC_WORDS.contains(w))
            .collect();
        for w in words {
            *counts.entry(w).or_default() += 1;
        }
    }
    let mut best: Vec<(&str, usize)> = counts.into_iter().collect();
    best.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    best.first().map(|(w, _)| w.to_string())
}

fn kept_names(kept: &[&super::Matcher]) -> BTreeSet<String> {
    kept.iter().map(|m| m.name.to_string()).collect()
}

/// A few of the label names Prometheus has, preferring the ones Loki streams
/// usually carry too, so the model can rebuild its selector.
fn shared_hint(known: &BTreeSet<String>) -> String {
    const LIKELY: [&str; 6] = ["namespace", "pod", "node", "app", "job", "instance"];
    let mut names: Vec<&str> = LIKELY
        .iter()
        .copied()
        .filter(|n| known.contains(*n))
        .collect();
    if names.is_empty() {
        names = known
            .iter()
            .map(String::as_str)
            .filter(|n| *n != "__name__")
            .take(6)
            .collect();
    }
    names.join(", ")
}

/// Metric families a language runtime or the scrape itself exports, the same
/// on every target. They're rarely what an incident is about, and they're
/// numerous: RabbitMQ's Erlang VM alone exports 79 metrics and 700 series
/// per pod. Ranked by series count with the rest, they buried the app's own
/// metrics past line 180. `process_*` isn't here: start time, memory and
/// file descriptors are health signals, and they go first.
const RUNTIME_FAMILIES: [&str; 10] = [
    "erlang_vm_",
    "erlang_mnesia_",
    "go_",
    "jvm_",
    "python_",
    "dotnet_",
    "nodejs_",
    "promhttp_",
    "telemetry_",
    "scrape_",
];

fn runtime_family(name: &str) -> Option<&'static str> {
    RUNTIME_FAMILIES.into_iter().find(|f| name.starts_with(f))
}

/// One line per metric name, with its type, series count and help text cut
/// to one line, in this order:
/// 1. `up`, then `process_*`: the health metrics nearly every target has.
/// 2. The app's own metrics, by series count.
/// 3. Each runtime family from [`RUNTIME_FAMILIES`] as a single line of
///    names, without help text, so they stay findable without costing a
///    line each.
fn metric_list(
    series: &[Labels],
    meta: &BTreeMap<String, crate::prom::Metadata>,
    selector_labels: &BTreeSet<String>,
    filtered: bool,
    budget: Budget,
) -> String {
    if series.is_empty() {
        let what = if filtered {
            "No metric with that name matches this selector in the time range: try a shorter part of the name."
        } else {
            "No series match this selector in the time range."
        };
        return format!("{what}\n");
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut other_labels: BTreeSet<&str> = BTreeSet::new();
    for s in series {
        let Some(name) = s.get("__name__") else {
            continue;
        };
        *counts.entry(name).or_default() += 1;
        // Runtime labels, like the Erlang VM's alloc and usage, would only
        // crowd out the ones worth grouping the app's metrics by.
        if runtime_family(name).is_none() {
            other_labels.extend(
                s.keys()
                    .map(String::as_str)
                    .filter(|k| *k != "__name__" && !selector_labels.contains(*k)),
            );
        }
    }

    let mut families: BTreeMap<&str, (Vec<&str>, usize)> = BTreeMap::new();
    let mut names: Vec<(&str, usize)> = Vec::new();
    for (name, n) in counts {
        match runtime_family(name) {
            Some(f) => {
                let entry = families.entry(f).or_default();
                entry.0.push(name);
                entry.1 += n;
            }
            None => names.push((name, n)),
        }
    }
    let rank = |name: &str| match name {
        "up" => 0,
        n if n.starts_with("process_") => 1,
        _ => 2,
    };
    names.sort_by(|a, b| {
        rank(a.0)
            .cmp(&rank(b.0))
            .then(b.1.cmp(&a.1))
            .then(a.0.cmp(b.0))
    });

    let mut out = String::new();
    let full =
        |out: &String, shown: usize| shown >= budget.max_lines || out.len() >= budget.max_bytes;
    let mut shown = 0;
    for (name, n) in &names {
        if full(&out, shown) {
            break;
        }
        let (kind, help) = meta.get(*name).map_or(("", ""), |m| {
            (m.kind.as_str(), m.help.lines().next().unwrap_or(""))
        });
        let kind = if kind.is_empty() { "untyped" } else { kind };
        let _ = writeln!(out, "{name} ({kind}, {n} series) {help}");
        shown += 1;
    }
    let mut families_shown = 0;
    if !families.is_empty() && !full(&out, shown) {
        out.push_str("\nRuntime and scrape metrics, the same on every target:\n");
        let mut by_size: Vec<_> = families.iter().collect();
        by_size.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(b.0)));
        for (family, (members, n)) in by_size {
            if full(&out, shown) {
                break;
            }
            let _ = writeln!(
                out,
                "{family}* ({} metric{}, {n} series): {}",
                members.len(),
                if members.len() == 1 { "" } else { "s" },
                members.join(", ")
            );
            shown += 1;
            families_shown += members.len();
        }
    }

    let total = names.len() + families.values().map(|f| f.0.len()).sum::<usize>();
    let listed = shown.min(names.len()) + families_shown;
    let _ = write!(
        out,
        "\n{listed} of {total} metrics: health first, then the app's own by series count, then runtime families"
    );
    if listed < total {
        out.push_str(" (output cap reached: narrow the selector)");
    }
    out.push_str(".\n");
    if !other_labels.is_empty() {
        let _ = writeln!(
            out,
            "Other labels on the app's series, for sum by (...): {}.",
            other_labels.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    let app = names.iter().filter(|(n, _)| rank(n) == 2);
    if !filtered && app.clone().count() > LONG_LIST {
        let example = common_word(app.map(|(n, _)| *n)).unwrap_or_else(|| "queue".into());
        let _ = writeln!(
            out,
            "That's a long list: pass name to keep only the metrics whose name contains a word, like name: \"{example}\"."
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(hours: i64) -> Range {
        let end: Timestamp = "2026-11-14T12:00:00Z".parse().unwrap();
        Range {
            start: end
                .checked_sub(jiff::SignedDuration::from_hours(hours))
                .unwrap(),
            end,
        }
    }

    fn sample(pairs: &[(&str, &str)], value: f64) -> Sample {
        Sample {
            labels: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            points: vec![(0.0, value)],
        }
    }

    fn answer(samples: Vec<Sample>) -> Answer {
        Answer {
            samples,
            ..Answer::default()
        }
    }

    #[test]
    fn the_automatic_step_aims_for_about_120_points_but_not_below_15s() {
        assert_eq!(step_for(range(1), None).unwrap().0, Duration::from_secs(30));
        assert_eq!(
            step_for(range(24), None).unwrap().0,
            Duration::from_secs(720)
        );
        let tiny = Range {
            start: range(1)
                .end
                .checked_sub(jiff::SignedDuration::from_mins(5))
                .unwrap(),
            end: range(1).end,
        };
        assert_eq!(step_for(tiny, None).unwrap().0, Duration::from_secs(15));
    }

    #[test]
    fn a_step_prometheus_would_refuse_is_raised_and_the_change_is_said() {
        // 15 days at 1 s is 1.3 million points.
        let (step, note) = step_for(range(15 * 24), Some("1s")).unwrap();
        assert_eq!(step, Duration::from_secs(118));
        assert!(note.unwrap().contains("Prometheus refuses"));
        let (step, note) = step_for(range(1), Some("1m")).unwrap();
        assert_eq!((step, note), (Duration::from_secs(60), None));
        assert!(step_for(range(1), Some("soon")).is_err());
    }

    #[test]
    fn restarts_join_start_times_newest_first_and_keep_vanished_processes() {
        let started = answer(vec![
            sample(
                &[("__name__", "process_start_time_seconds"), ("pod", "old")],
                1000.0,
            ),
            sample(
                &[("__name__", "process_start_time_seconds"), ("pod", "new")],
                2000.0,
            ),
        ]);
        let restarts = answer(vec![
            sample(&[("pod", "new")], 2.0),
            sample(&[("pod", "gone")], 1.0),
        ]);
        let rows = process_rows(&started, &restarts);
        let pods: Vec<&str> = rows.iter().map(|r| r.0["pod"].as_str()).collect();
        assert_eq!(pods, ["new", "old", "gone"]);
        assert_eq!(
            rows[0].1,
            "started 1970-01-01T00:33:20Z, 2 restarts in the window"
        );
        assert_eq!(rows[1].1, "started 1970-01-01T00:16:40Z");
        assert_eq!(
            rows[2].1,
            "1 restart in the window, and no longer reporting"
        );
        assert!(!rows[0].0.contains_key("__name__"));
    }

    #[test]
    fn a_section_prints_shared_labels_once_and_caps_its_rows() {
        let rows: Vec<(Labels, String)> = (0..30)
            .map(|i| {
                (
                    [
                        ("job".to_string(), "argocd".to_string()),
                        ("pod".to_string(), format!("p{i}")),
                    ]
                    .into(),
                    "down".to_string(),
                )
            })
            .collect();
        let mut out = String::new();
        section(&mut out, rows);
        assert_eq!(out.matches("argocd").count(), 1, "{out}");
        assert!(out.contains("… and 5 more"), "{out}");
    }

    #[test]
    fn metrics_put_health_first_then_by_series_count() {
        let s = |name: &str, queue: &str| -> Labels {
            [
                ("__name__".to_string(), name.to_string()),
                ("pod".to_string(), "rabbitmq-1".to_string()),
                ("queue".to_string(), queue.to_string()),
            ]
            .into()
        };
        let series = vec![
            s("rabbitmq_queue_messages", "a"),
            s("rabbitmq_queue_messages", "b"),
            s("rabbitmq_build_info", ""),
            s("process_start_time_seconds", ""),
            s("up", ""),
        ];
        let meta = [(
            "rabbitmq_queue_messages".to_string(),
            crate::prom::Metadata {
                kind: "gauge".into(),
                help: "Sum of ready and unacknowledged messages\nsecond line".into(),
                unit: String::new(),
            },
        )]
        .into();
        let budget = Budget {
            max_lines: 500,
            max_bytes: 65_536,
        };
        let out = metric_list(&series, &meta, &["pod".to_string()].into(), false, budget);
        let order: Vec<&str> = out
            .lines()
            .take(4)
            .map(|l| l.split(' ').next().unwrap())
            .collect();
        assert_eq!(
            order,
            [
                "up",
                "process_start_time_seconds",
                "rabbitmq_queue_messages",
                "rabbitmq_build_info"
            ]
        );
        assert!(out.contains("rabbitmq_queue_messages (gauge, 2 series) Sum of ready and unacknowledged messages\n"), "{out}");
        assert!(
            out.contains("Other labels on the app's series, for sum by (...): queue."),
            "{out}"
        );
    }

    #[test]
    fn runtime_families_go_last_as_one_line_each_and_their_labels_are_left_out() {
        // The shape of rabbitmq-1 on the home cluster: Erlang VM internals
        // with far more series than the app's own metrics.
        let s = |name: &str, extra: (&str, &str)| -> Labels {
            [
                ("__name__".to_string(), name.to_string()),
                ("pod".to_string(), "rabbitmq-1".to_string()),
                (extra.0.to_string(), extra.1.to_string()),
            ]
            .into()
        };
        let mut series: Vec<Labels> = (0..700)
            .map(|i| s("erlang_vm_allocators", ("alloc", &i.to_string())))
            .collect();
        series
            .extend((0..25).map(|i| s("erlang_vm_msacc_gc_seconds_total", ("id", &i.to_string()))));
        series.push(s("go_goroutines", ("usage", "x")));
        series.push(s("scrape_duration_seconds", ("job", "rabbitmq")));
        series.push(s("rabbitmq_queue_messages", ("queue", "agenda")));
        series.push(s("process_start_time_seconds", ("job", "rabbitmq")));
        let budget = Budget {
            max_lines: 500,
            max_bytes: 65_536,
        };
        let out = metric_list(
            &series,
            &BTreeMap::new(),
            &["pod".to_string()].into(),
            false,
            budget,
        );
        let first: Vec<&str> = out
            .lines()
            .take(2)
            .map(|l| l.split(' ').next().unwrap())
            .collect();
        assert_eq!(
            first,
            ["process_start_time_seconds", "rabbitmq_queue_messages"],
            "{out}"
        );
        assert!(
            out.contains("erlang_vm_* (2 metrics, 725 series): erlang_vm_allocators, erlang_vm_msacc_gc_seconds_total\n"),
            "{out}"
        );
        assert!(
            out.find("erlang_vm_*").unwrap() < out.find("go_*").unwrap(),
            "largest family first: {out}"
        );
        assert!(out.contains("scrape_* (1 metric, 1 series)"), "{out}");
        assert!(out.contains("6 of 6 metrics"), "{out}");
        // alloc, id and usage belong to runtime series only.
        assert!(out.contains("for sum by (...): job, queue."), "{out}");
        assert_eq!(out.lines().count(), 10, "{out}");
    }

    #[test]
    fn a_name_is_checked_before_it_reaches_a_promql_regex() {
        assert_eq!(name_filter(None), Ok(None));
        assert_eq!(name_filter(Some("  ")), Ok(None));
        assert_eq!(name_filter(Some("queue")), Ok(Some("queue")));
        assert_eq!(name_filter(Some("node:cpu_1m")), Ok(Some("node:cpu_1m")));
        for bad in ["queue*", "a\"b", "x.y", "queue|memory"] {
            let err = name_filter(Some(bad)).unwrap_err();
            assert!(err.contains("letters, digits, _ and :"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_long_unfiltered_list_suggests_a_name_from_its_own_metrics() {
        let series: Vec<Labels> = (0..45)
            .map(|i| {
                let name = if i % 3 == 0 {
                    format!("rabbitmq_queue_m{i}_total")
                } else {
                    format!("rabbitmq_conn{i}_bytes")
                };
                [("__name__".to_string(), name)].into()
            })
            .collect();
        let budget = Budget {
            max_lines: 500,
            max_bytes: 65_536,
        };
        let out = metric_list(&series, &BTreeMap::new(), &BTreeSet::new(), false, budget);
        assert!(out.contains("like name: \"queue\"."), "{out}");
        let filtered = metric_list(&series, &BTreeMap::new(), &BTreeSet::new(), true, budget);
        assert!(!filtered.contains("long list"), "{filtered}");
        let short = metric_list(
            &series[..10],
            &BTreeMap::new(),
            &BTreeSet::new(),
            false,
            budget,
        );
        assert!(!short.contains("long list"), "{short}");
    }

    #[test]
    fn the_common_word_skips_namespaces_and_units() {
        let names = [
            "rabbitmq_queue_messages",
            "rabbitmq_queue_consumers",
            "rabbitmq_connections_opened_total",
            "rabbitmq_process_resident_memory_bytes",
        ];
        assert_eq!(common_word(names.into_iter()).as_deref(), Some("queue"));
        assert_eq!(common_word(["up", "go_info"].into_iter()), None);
    }

    #[test]
    fn the_hint_prefers_labels_loki_streams_also_carry() {
        let known: BTreeSet<String> = ["__name__", "code", "job", "namespace", "zone"]
            .map(String::from)
            .into();
        assert_eq!(shared_hint(&known), "namespace, job");
    }
}
