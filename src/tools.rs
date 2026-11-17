//! The MCP surface: one read-only tool per question worth asking Loki.
//!
//! Tools return `Result<String, String>`. rmcp turns the `Err` side into a
//! tool result with `isError: true` rather than a JSON-RPC error, which is
//! what lets the model read Loki's parse error and fix its own query instead of
//! seeing the call as a transport failure.

use jiff::Timestamp;
use rmcp::handler::server::router::prompt::PromptRouter;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, PromptMessage, Role, ServerCapabilities, ServerConfig};
use rmcp::{prompt, prompt_handler, prompt_router, tool, tool_handler, tool_router, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::BTreeMap;

use crate::loki::{Direction, Entry, Labels, Loki, QueryResult, Sample, Stream};
use crate::prom::Prom;
use crate::render::{self, Budget};
use crate::time::{parse_timestamp, Range, Since};

mod metrics;

/// What the model reads before its first call, in clients that pass the
/// instructions on; the `troubleshoot` prompt and the tool descriptions carry
/// the same guidance for clients that don't. It names no cluster's labels:
/// Alloy configs differ, so the model learns the real ones from error_summary's
/// output and the label tools instead of guessing at them.
pub const INSTRUCTIONS: &str = r#"pythia reads a cluster's logs from Loki. Every tool is read-only.

pythia assumes nothing about how the cluster labels its logs. Every stream has service_name, and Loki rates each line's level in detected_level (info, warn, error, ...). The rest, like namespace, pod, container, node, job or unit, depends on how Alloy ships the logs. Use the labels error_summary prints, or ask labels and label_values, rather than guessing.

How to troubleshoot:
1. Start with error_summary. It ranks every stream by error lines and prints each stream's labels, which tell you which pod, container, node or unit is in trouble.
2. Narrow error_summary with selector (a stream selector like {namespace="rabbitmq"}), or drop known noise with exclude (a list of stream selectors).
3. Read a stream with query_logs, copying its labels from error_summary into the selector, plus a line filter (|= "text", |~ "regex", | json).
4. Use context with a line's timestamp and its stream's labels to see what happened just before and after.
5. Use patterns or volume to find what's noisy, and query_metric for rates over time.

Time ranges default to the last hour. Pass since ("30m", "6h", "2d") or RFC 3339 start/end. Results are capped; when a result says "More may exist", repeat the call with the cursor it gives."#;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TimeArgs {
    /// How far back from `end` to look: a number and a unit (s, m, h, d, w), like "30m" or "6h". Default "1h". Ignored when `start` is given.
    pub since: Option<String>,
    /// Range start, RFC 3339 (2026-11-14T16:00:00Z) or Unix nanoseconds. A cursor from a forward result goes here.
    pub start: Option<String>,
    /// Range end (exclusive), RFC 3339 or Unix nanoseconds. Default now. A cursor from a backward result goes here.
    pub end: Option<String>,
}

impl TimeArgs {
    fn range(&self) -> Result<Range, String> {
        Range::resolve(
            self.since.as_deref(),
            self.start.as_deref(),
            self.end.as_deref(),
            Timestamp::now(),
        )
        .map_err(|e| e.to_string())
    }
}

/// Argument parsers that forgive what weaker models send: a number as a
/// string (`"50"`), or one string where a list is expected. The schemas stay
/// strict, so a model that follows them never needs this.
mod lenient {
    use serde::{Deserialize, Deserializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberOrString {
        Number(usize),
        String(String),
    }

    pub fn usize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
        match Option::<NumberOrString>::deserialize(d)? {
            None => Ok(None),
            Some(NumberOrString::Number(n)) => Ok(Some(n)),
            Some(NumberOrString::String(s)) if s.trim().is_empty() => Ok(None),
            Some(NumberOrString::String(s)) => s.trim().parse().map(Some).map_err(|_| {
                serde::de::Error::custom(format!("expected a whole number, got {s:?}"))
            }),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrString {
        Bool(bool),
        String(String),
    }

    pub fn bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
        match Option::<BoolOrString>::deserialize(d)? {
            None => Ok(None),
            Some(BoolOrString::Bool(b)) => Ok(Some(b)),
            Some(BoolOrString::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "" => Ok(None),
                "true" | "yes" | "1" => Ok(Some(true)),
                "false" | "no" | "0" => Ok(Some(false)),
                _ => Err(serde::de::Error::custom(format!(
                    "expected true or false, got {s:?}"
                ))),
            },
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }

    pub fn strings<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
        Ok(match Option::<OneOrMany>::deserialize(d)? {
            None => None,
            Some(OneOrMany::One(s)) => Some(vec![s]),
            Some(OneOrMany::Many(v)) => Some(v),
        })
    }
}

#[derive(Debug, Default, Clone, Copy, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    /// Newest lines first. Use this to find what happened most recently.
    #[default]
    Backward,
    /// Oldest lines first. Use this to read an incident from its start.
    Forward,
}

/// By hand rather than derived, so "Forward" or "FORWARD" from a model that
/// capitalises enum values works too.
impl<'de> Deserialize<'de> for Order {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        match s.to_ascii_lowercase().as_str() {
            "backward" => Ok(Order::Backward),
            "forward" => Ok(Order::Forward),
            _ => Err(serde::de::Error::invalid_value(
                serde::de::Unexpected::Str(&s),
                &"\"backward\" or \"forward\"",
            )),
        }
    }
}

impl From<Order> for Direction {
    fn from(o: Order) -> Self {
        match o {
            Order::Backward => Direction::Backward,
            Order::Forward => Direction::Forward,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LabelsArgs {
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LabelValuesArgs {
    /// The label name, like "namespace", "app" or "unit".
    pub name: String,
    /// Only count streams matching this selector, like {namespace="argocd"}.
    pub selector: Option<String>,
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SeriesArgs {
    /// A stream selector, like {namespace="rabbitmq"}. Line filters aren't allowed here.
    pub selector: String,
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryLogsArgs {
    /// A LogQL log query: a stream selector plus optional filters and parsers, like {namespace="argocd"} |= "error" or {app="grafana"} | json | level="error".
    pub query: String,
    /// Maximum lines to return. Default 100; values above the server's cap are lowered to it.
    #[serde(default, deserialize_with = "lenient::usize")]
    pub limit: Option<usize>,
    /// backward (newest first, default) or forward (oldest first).
    #[serde(default)]
    pub direction: Order,
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryMetricArgs {
    /// A LogQL metric query, like sum by (namespace) (rate({namespace=~".+"} |= "error" [5m])).
    pub query: String,
    /// Resolution between points, like "1m" or "15m". Default: Loki picks one for the range.
    pub step: Option<String>,
    /// Also print every point under each series' summary line. Default false: the summary (sparkline, trend, min, max, mean, last) is usually enough.
    #[serde(default, deserialize_with = "lenient::bool")]
    pub points: Option<bool>,
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContextArgs {
    /// The exact stream to read, using every label printed for the line's stream, like {namespace="rabbitmq", pod="rabbitmq-1", container="rabbitmq"}.
    pub selector: String,
    /// The line's timestamp, exactly as a previous result printed it (RFC 3339 or Unix nanoseconds).
    pub timestamp: String,
    /// Lines to show up to the timestamp, counting the line itself and any other line logged at the same instant. Default 20.
    #[serde(default, deserialize_with = "lenient::usize")]
    pub before: Option<usize>,
    /// Lines to show after it. Default 20.
    #[serde(default, deserialize_with = "lenient::usize")]
    pub after: Option<usize>,
    /// How far to look on each side for those lines. Default "1h".
    pub window: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VolumeArgs {
    /// A stream selector, like {namespace=~".+"} for every pod, or {job="systemd-journal"}.
    pub selector: String,
    /// Labels to aggregate by, like ["namespace"] or ["namespace", "app"]. Default: per stream.
    #[serde(default, deserialize_with = "lenient::strings")]
    pub by: Option<Vec<String>>,
    /// Maximum rows. Default 20.
    #[serde(default, deserialize_with = "lenient::usize")]
    pub limit: Option<usize>,
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PatternsArgs {
    /// A stream selector, like {namespace="argocd", app="argocd-repo-server"}.
    pub selector: String,
    #[serde(flatten)]
    pub time: TimeArgs,
}

/// Unknown fields are refused so that a caller still sending the removed
/// `namespace` argument gets an error instead of a silently unfiltered result.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorSummaryArgs {
    /// How far back to look: a number and a unit, like "1h" or "1d". Default "1h".
    pub since: Option<String>,
    /// Only count streams matching this stream selector, like {namespace="rabbitmq"} or {service_name="systemd-journal"}. Default: every stream.
    pub selector: Option<String>,
    /// Leave out streams matching any of these stream selectors, like ["{service_name=\"grafana\"}"]. A stream is left out only when it matches every matcher of one selector.
    #[serde(default, deserialize_with = "lenient::strings")]
    pub exclude: Option<Vec<String>>,
}

/// The alternation the error filter matches on. A macro, not a const, so
/// `concat!` can splice it into `ERROR_FILTER` at compile time.
macro_rules! error_words {
    () => {
        "(error|exception|panic|fatal|fail)"
    };
}

/// Matches lines that contain an error word but report no error. It goes into
/// LogQL as a raw string in backticks, so the regex needs no escaping. Each
/// alternative is pinned to the caller or message that logs it, so the same
/// component's real errors still count:
/// - Loki logging a query it ran (`metrics.go`, `engine.go`, `roundtrip.go`
///   at info, carrying `query=`), when the query mentions "error" or "fail".
/// - Loki's ingester logging a stream it flushed, quoting labels such as
///   `level="error"`.
/// - Loki's querier when a query ends, which every error_summary call
///   causes: the scheduler connection closes with `err=EOF` or
///   `context canceled`. Without this, each call adds to the next one's count.
/// - Loki closing a cancelled query's iterators (`errors.go`,
///   `message="closing iterator"` with `context canceled`).
/// - Grafana's plugin update checker, whose info lines carry the empty field
///   names `ErrorCode:` and `ErrorMessage:`.
macro_rules! known_noise {
    () => {
        concat!(
            r"level=info .*caller=(metrics|engine|roundtrip)\.go:[0-9]+ .*query=",
            r#"|level=info .*caller=flush\.go:[0-9]+ .*msg="flushing stream""#,
            r#"|level=error .*caller=scheduler_processor\.go:[0-9]+ component=querier .*(err=EOF|desc = context canceled)"#,
            r#"|level=error .*caller=errors\.go:[0-9]+ .*message="closing iterator" error="context canceled""#,
            r#"|level=info msg="flag evaluation succeeded""#,
        )
    };
}

/// Case-insensitive on purpose: Go services log "error", Java ones "ERROR",
/// Erlang ones "[error]", and missing one of them hides a whole namespace.
///
/// Two exclusions keep out lines that only look like errors:
/// - The `!=` drops lines that quote this filter, wherever they come from,
///   since Loki logs every query it runs, filter text included.
/// - The `!~` drops `known_noise!`.
///
/// The level filter needs neither: a line it could count has no error word,
/// and every noise line has one.
const ERROR_FILTER: &str = concat!(
    r#"|~ "(?i)"#,
    error_words!(),
    r#"" != ""#,
    error_words!(),
    r#"" !~ `"#,
    known_noise!(),
    "`"
);

/// Lines Loki itself rated error or worse, that the error words missed. Loki
/// 3 gives every line a `detected_level`, from a level label (a journal's
/// priority, say) or the line's own text, whatever ships the logs. The `!~`
/// keeps the two filters disjoint, so their counts add up without counting a
/// line twice.
const LEVEL_FILTER: &str = concat!(
    r#"| detected_level=~"(?i)(error|err|critical|crit|fatal|alert|emerg|emergency)" !~ "(?i)"#,
    error_words!(),
    r#"""#
);

/// Every stream in Loki 3 has a `service_name`, derived from whatever labels
/// it arrived with, so this is the one selector that matches them all
/// without knowing how a cluster labels its logs.
const EVERY_STREAM: &str = r#"{service_name=~".+"}"#;

/// Loki 3's per-line level. It's structured metadata, so a stream selector
/// can't match it, though every log result prints it beside the stream labels.
const DETECTED_LEVEL: &str = "detected_level";

/// A selector copied from printed labels, made into a query Loki can run:
/// `detected_level` matchers move out of the braces into a label filter.
/// Without this, copying "every label printed", as `context` asks, matches
/// nothing.
fn stream_query(sel: &str) -> Result<String, String> {
    // Anything that isn't a plain selector goes to Loki as written, so Loki
    // explains what's wrong with it.
    let Ok(matchers) = parse_selector(sel) else {
        return Ok(sel.to_string());
    };
    let (level, stream): (Vec<_>, Vec<_>) = matchers.iter().partition(|m| m.name == DETECTED_LEVEL);
    if level.is_empty() {
        return Ok(sel.to_string());
    }
    if stream.is_empty() {
        return Err(format!(
            "{sel:?} needs at least one stream label besides detected_level, like service_name"
        ));
    }
    let join = |ms: &[&Matcher]| -> Vec<String> {
        ms.iter()
            .map(|m| format!("{}{}{}", m.name, m.op, m.value))
            .collect()
    };
    let filters: String = join(&level).iter().map(|f| format!(" | {f}")).collect();
    Ok(format!("{{{}}}{filters}", join(&stream).join(", ")))
}

/// One `label op "value"` matcher of a stream selector.
#[derive(Debug, PartialEq)]
struct Matcher<'a> {
    name: &'a str,
    op: &'a str,
    /// The value as written, quotes included, so it goes back into LogQL
    /// unchanged.
    value: &'a str,
}

/// Splits a stream selector like `{a="x", b=~"y.*"}` into its matchers.
fn parse_selector(sel: &str) -> Result<Vec<Matcher<'_>>, String> {
    let bad = |why: &str| format!("{sel:?} isn't a stream selector: {why}");
    let inner = sel
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| bad("it must be wrapped in { }"))?;
    let mut rest = inner.trim_start();
    let mut out = Vec::new();
    while !rest.is_empty() {
        let name_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        if name_len == 0 || rest.starts_with(|c: char| c.is_ascii_digit()) {
            return Err(bad("expected a label name"));
        }
        let (name, after) = rest.split_at(name_len);
        let after = after.trim_start();
        let op = ["=~", "!~", "!=", "="]
            .into_iter()
            .find(|op| after.starts_with(op))
            .ok_or_else(|| bad("expected =, !=, =~ or !~ after a label name"))?;
        let after = after[op.len()..].trim_start();
        let value_len = quoted_len(after).ok_or_else(|| bad("expected a quoted value"))?;
        let (value, after) = after.split_at(value_len);
        out.push(Matcher { name, op, value });
        rest = after.trim_start();
        if let Some(next) = rest.strip_prefix(',') {
            rest = next.trim_start();
        } else if !rest.is_empty() {
            return Err(bad("expected a comma between matchers"));
        }
    }
    if out.is_empty() {
        return Err(bad("it has no matchers"));
    }
    Ok(out)
}

/// The length of the "double-quoted" or `backticked` string `s` starts with.
fn quoted_len(s: &str) -> Option<usize> {
    let mut chars = s.char_indices();
    let (_, quote) = chars.next()?;
    if quote == '`' {
        return s[1..].find('`').map(|i| i + 2);
    }
    if quote != '"' {
        return None;
    }
    let mut escaped = false;
    for (i, c) in chars {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// Turns exclude selectors into label filters that drop their streams.
///
/// A stream matches a selector when it matches every matcher, so it's kept
/// when it fails any of them: each matcher's opposite, joined with `or`.
/// LogQL treats a missing label as "", the same as a selector does, so a
/// stream without the label is never dropped for an `=` it can't match.
fn exclude_filters(excludes: &[String]) -> Result<String, String> {
    let mut out = String::new();
    for sel in excludes {
        let kept: Vec<String> = parse_selector(sel)?
            .iter()
            .map(|m| {
                let opposite = match m.op {
                    "=" => "!=",
                    "!=" => "=",
                    "=~" => "!~",
                    _ => "=~",
                };
                format!("{}{opposite}{}", m.name, m.value)
            })
            .collect();
        out.push_str(&format!(" | ({})", kept.join(" or ")));
    }
    Ok(out)
}

/// Adds per-stream counts from the two disjoint filters into one ranking.
/// `detected_level` is dropped by the queries, so a stream's two counts
/// share a label set.
fn merge_counts(parts: Vec<Vec<Sample>>) -> Vec<Sample> {
    let mut total: BTreeMap<Labels, f64> = BTreeMap::new();
    for s in parts.into_iter().flatten() {
        *total.entry(s.labels).or_default() += s.points.first().map_or(0.0, |p| p.1);
    }
    total
        .into_iter()
        .filter(|(_, n)| *n > 0.0)
        .map(|(labels, n)| Sample {
            labels,
            points: vec![(0.0, n)],
        })
        .collect()
}

/// What an empty `label_values` result means. detected_level is the field the
/// server instructions name, so it's the one a model asks for. Loki keeps it,
/// and the fields that parsers extract, on each line rather than in the index,
/// so the label values endpoint never lists them.
fn empty_values_hint(name: &str) -> String {
    if name == DETECTED_LEVEL {
        format!(
            "{DETECTED_LEVEL} is a per-line field that Loki doesn't index, so this tool can't \
             list its values. Filter on it in query_logs instead, like \
             {{service_name=\"grafana\"}} | {DETECTED_LEVEL}=\"error\"."
        )
    } else {
        format!(
            "If the labels tool doesn't list {name}, it may be a per-line field that Loki \
             doesn't index, like {DETECTED_LEVEL}. Filter on it in query_logs instead, like \
             {{service_name=\"grafana\"}} | {name}=\"value\"."
        )
    }
}

/// The newest `n` lines across both filters' results, under the same labels
/// the ranking prints. Loki adds `detected_level` to every line it returns,
/// but it's structured metadata, not a stream label: a model that copies it
/// into a selector finds nothing.
fn newest_lines(parts: Vec<Vec<Stream>>, n: usize) -> Vec<Stream> {
    let mut streams: BTreeMap<Labels, Vec<Entry>> = BTreeMap::new();
    for mut s in parts.into_iter().flatten() {
        s.labels.remove(DETECTED_LEVEL);
        streams.entry(s.labels).or_default().extend(s.entries);
    }
    let mut all: Vec<_> = streams
        .iter()
        .flat_map(|(labels, es)| es.iter().map(move |e| (e.ts, labels)))
        .collect();
    all.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
    let Some(&(cutoff, _)) = all.get(n.saturating_sub(1)).or(all.last()) else {
        return vec![];
    };
    streams
        .into_iter()
        .map(|(labels, mut entries)| {
            entries.retain(|e| e.ts >= cutoff);
            Stream { labels, entries }
        })
        .filter(|s| !s.entries.is_empty())
        .collect()
}

/// Rewrites each tool's input schema into the subset every model API accepts.
fn portable(mut router: ToolRouter<Pythia>) -> ToolRouter<Pythia> {
    for route in router.map.values_mut() {
        let mut schema = (*route.attr.input_schema).clone();
        crate::schema::portable(&mut schema);
        route.attr.input_schema = schema.into();
    }
    router
}

#[derive(Clone)]
pub struct Pythia {
    loki: Loki,
    prom: Option<Prom>,
    budget: Budget,
    /// The server instructions, with the metric paragraph when Prometheus
    /// is configured.
    instructions: String,
    tool_router: ToolRouter<Self>,
    prompt_router: PromptRouter<Self>,
}

#[tool_router]
impl Pythia {
    pub fn new(loki: Loki, budget: Budget) -> Self {
        Pythia {
            loki,
            prom: None,
            budget,
            instructions: INSTRUCTIONS.to_string(),
            tool_router: portable(Self::tool_router()),
            prompt_router: Self::prompt_router(),
        }
    }

    /// Adds the metric tools and their instructions. Without this call they
    /// don't exist, so a client of a Loki-only pythia never sees a tool it
    /// can't use.
    pub fn with_prometheus(mut self, prom: Prom) -> Self {
        self.prom = Some(prom);
        self.tool_router.merge(portable(Self::metric_router()));
        self.instructions.push_str(metrics::METRIC_INSTRUCTIONS);
        self
    }

    #[tool(
        description = "List the label names that streams carry in the time range. Use it to see what you can filter on.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn labels(&self, Parameters(args): Parameters<LabelsArgs>) -> Result<String, String> {
        let names = self
            .loki
            .labels(args.time.range()?)
            .await
            .map_err(|e| e.to_string())?;
        Ok(render::list(&names, "label names"))
    }

    #[tool(
        description = "List the values of one label in the time range, like every namespace, app or systemd unit, optionally only for streams matching a selector.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn label_values(
        &self,
        Parameters(args): Parameters<LabelValuesArgs>,
    ) -> Result<String, String> {
        let values = self
            .loki
            .label_values(&args.name, args.selector.as_deref(), args.time.range()?)
            .await
            .map_err(|e| e.to_string())?;
        let mut out = render::list(&values, &format!("values of {}", args.name));
        if values.is_empty() {
            out.push(' ');
            out.push_str(&empty_values_hint(&args.name));
        }
        Ok(out)
    }

    #[tool(
        description = "List the streams (unique label sets) that match a selector in the time range, like every pod and container in a namespace. Copy a stream's labels from here into other tools' selectors.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn series(&self, Parameters(args): Parameters<SeriesArgs>) -> Result<String, String> {
        let sets = self
            .loki
            .series(&args.selector, args.time.range()?)
            .await
            .map_err(|e| e.to_string())?;
        if sets.is_empty() {
            return Ok("No streams matched in this time range.".to_string());
        }
        let shown = sets.len().min(self.budget.max_lines);
        let mut out: Vec<String> = sets[..shown].iter().map(render::labels).collect();
        out.push(format!("\n{shown} of {} streams", sets.len()));
        Ok(out.join("\n"))
    }

    #[tool(
        description = "Run a LogQL log query and return matching lines, newest first by default. Build the selector from labels that error_summary, series or labels printed; don't guess label names. Shared labels are printed once and each stream gets a handle (s1, s2, ...). When the result says \"More may exist\", repeat the call with the start or end value it gives (start when reading forward, end when reading backward).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn query_logs(
        &self,
        Parameters(args): Parameters<QueryLogsArgs>,
    ) -> Result<String, String> {
        let limit = args.limit.unwrap_or(100).clamp(1, self.budget.max_lines);
        let direction = args.direction.into();
        let result = self
            .loki
            .query_range(&args.query, args.time.range()?, limit, direction, None)
            .await
            .map_err(|e| e.to_string())?;
        match result {
            QueryResult::Streams(s) => Ok(render::streams(&s, direction, limit, self.budget)),
            QueryResult::Samples(_) => Err(
                "That is a metric query (it returns numbers, not lines): use query_metric.".into(),
            ),
        }
    }

    #[tool(
        description = "Run a LogQL metric query, like rate(), count_over_time() or sum by (...), over the time range. Each series comes back as one line: a sparkline, its trend, and min, max (with when), mean and last. Pass points: true for the raw values too.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn query_metric(
        &self,
        Parameters(args): Parameters<QueryMetricArgs>,
    ) -> Result<String, String> {
        let result = self
            .loki
            .query_range(
                &args.query,
                args.time.range()?,
                self.budget.max_lines,
                Direction::Backward,
                args.step.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?;
        match result {
            QueryResult::Samples(s) if args.points.unwrap_or(false) => {
                Ok(render::series_summary(&s, self.budget, "", true))
            }
            QueryResult::Samples(s) => Ok(render::samples(&s, self.budget, "")),
            QueryResult::Streams(_) => Err(
                "That is a log query (it returns lines): use query_logs, or wrap it in count_over_time(...[5m]).".into(),
            ),
        }
    }

    #[tool(
        description = "Show the lines just before and after one log line in the same stream, to see what led up to an error. Pass the line's timestamp exactly as a result printed it, and every label printed for its stream as the selector.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn context(&self, Parameters(args): Parameters<ContextArgs>) -> Result<String, String> {
        let selector = stream_query(&args.selector)?;
        let at = parse_timestamp(&args.timestamp).map_err(|e| e.to_string())?;
        let window = Since::parse(args.window.as_deref().unwrap_or("1h"))
            .map_err(|e| e.to_string())?
            .duration();
        let cap = self.budget.max_lines;
        let before = args.before.unwrap_or(20).clamp(1, cap);
        let after = args.after.unwrap_or(20).min(cap);
        let edge = |r: Result<Timestamp, jiff::Error>| r.map_err(|e| e.to_string());
        // `end` is exclusive, so the backward half ends 1 ns past the line to
        // include it; the forward half starts there, so nothing repeats.
        let just_after = edge(at.checked_add(jiff::SignedDuration::from_nanos(1)))?;
        let lead = Range {
            start: edge(at.checked_sub(window))?,
            end: just_after,
        };
        let tail = Range {
            start: just_after,
            end: edge(at.checked_add(window))?,
        };

        let (lead, tail) = tokio::join!(
            self.loki
                .query_range(&selector, lead, before, Direction::Backward, None),
            async {
                if after == 0 {
                    return Ok(QueryResult::Streams(vec![]));
                }
                self.loki
                    .query_range(&selector, tail, after, Direction::Forward, None)
                    .await
            },
        );
        let mut streams = match lead.map_err(|e| e.to_string())? {
            QueryResult::Streams(s) => s,
            QueryResult::Samples(_) => {
                return Err("selector must be a stream selector, not a metric query".into())
            }
        };
        if let QueryResult::Streams(more) = tail.map_err(|e| e.to_string())? {
            streams.extend(more);
        }
        // Both halves come back as separate streams with the same labels;
        // merge them so they share one handle.
        let mut merged: Vec<crate::loki::Stream> = Vec::new();
        for s in streams {
            match merged.iter_mut().find(|m| m.labels == s.labels) {
                Some(m) => m.entries.extend(s.entries),
                None => merged.push(s),
            }
        }
        let budget = Budget {
            max_lines: before + after,
            ..self.budget
        };
        let mut out = render::streams(&merged, Direction::Forward, usize::MAX, budget);
        let marker = at.to_string();
        out = out.replacen(&format!("{marker} "), &format!("{marker} ▶ "), 1);
        Ok(out)
    }

    #[tool(
        description = "Show which streams or label values ingest the most log bytes in the time range, to find what's noisy. Needs volume_enabled in Loki.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn volume(&self, Parameters(args): Parameters<VolumeArgs>) -> Result<String, String> {
        let by = args.by.unwrap_or_default();
        let limit = args.limit.unwrap_or(20).clamp(1, self.budget.max_lines);
        let rows = self
            .loki
            .volume(&args.selector, args.time.range()?, &by, limit)
            .await
            .map_err(|e| e.to_string())?;
        Ok(render::samples(&rows, self.budget, "bytes"))
    }

    #[tool(
        description = "Group a selector's log lines into recurring patterns with counts, like \"this error template appeared 4000 times\". Needs the pattern ingester enabled in Loki.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn patterns(&self, Parameters(args): Parameters<PatternsArgs>) -> Result<String, String> {
        let mut found = self
            .loki
            .patterns(&args.selector, args.time.range()?)
            .await
            .map_err(|e| e.to_string())?;
        Ok(render::patterns(&mut found, self.budget))
    }

    #[tool(
        description = "Start here when troubleshooting: ranks every stream by its error lines, with each stream's full labels, and shows the newest few error lines. Call it with no arguments first. Narrow it with selector, and drop known noise with exclude. Use the labels it prints as selectors for the other tools.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn error_summary(
        &self,
        Parameters(args): Parameters<ErrorSummaryArgs>,
    ) -> Result<String, String> {
        let since =
            Since::parse(args.since.as_deref().unwrap_or("1h")).map_err(|e| e.to_string())?;
        let now = Timestamp::now();
        let range = Range {
            start: now
                .checked_sub(since.duration())
                .map_err(|e| e.to_string())?,
            end: now,
        };
        let selector = args.selector.as_deref().unwrap_or(EVERY_STREAM);
        let streams = format!(
            "{selector}{}",
            exclude_filters(args.exclude.as_deref().unwrap_or_default())?
        );
        let w = since.logql();
        let count = |filter: &str| {
            format!("sum without (detected_level) (count_over_time({streams} {filter} [{w}]))")
        };
        let (count_words, count_level) = (count(ERROR_FILTER), count(LEVEL_FILTER));
        let (lines_words, lines_level) = (
            format!("{streams} {ERROR_FILTER}"),
            format!("{streams} {LEVEL_FILTER}"),
        );
        let newest = |q| {
            self.loki
                .query_range(q, range, NEWEST, Direction::Backward, None)
        };
        let (by_words, by_level, newest_words, newest_level) = tokio::join!(
            self.loki.query(&count_words, now),
            self.loki.query(&count_level, now),
            newest(&lines_words),
            newest(&lines_level),
        );
        let samples = |r: Result<QueryResult, crate::loki::LokiError>| match r {
            Ok(QueryResult::Samples(s)) => Ok(s),
            Ok(QueryResult::Streams(_)) => Err("Loki returned log lines for a metric query".into()),
            Err(e) => Err(e.to_string()),
        };
        let lines = |r: Result<QueryResult, crate::loki::LokiError>| match r {
            Ok(QueryResult::Streams(s)) => Ok(s),
            Ok(QueryResult::Samples(_)) => Err("Loki returned samples for a log query".into()),
            Err(e) => Err(e.to_string()),
        };

        let mut out = format!(
            "Error lines over the last {w} in {streams}: lines matching {ERROR_FILTER}, plus lines Loki's detected_level rates error or worse.\n\n## Streams, by error lines\n"
        );
        match (samples(by_words), samples(by_level)) {
            (Ok(a), Ok(b)) => {
                let budget = Budget {
                    max_lines: 25,
                    ..self.budget
                };
                out.push_str(&render::samples(&merge_counts(vec![a, b]), budget, "lines"));
            }
            (Err(e), _) | (_, Err(e)) => out.push_str(&format!("unavailable: {e}\n")),
        }
        out.push_str("\n## Newest error lines\n");
        match (lines(newest_words), lines(newest_level)) {
            (Ok(a), Ok(b)) => out.push_str(&render::streams(
                &newest_lines(vec![a, b], NEWEST),
                Direction::Backward,
                usize::MAX,
                self.budget,
            )),
            (Err(e), _) | (_, Err(e)) => out.push_str(&format!("unavailable: {e}\n")),
        }
        Ok(out)
    }
}

/// The server instructions again, as a prompt: some clients show the model
/// prompts but never the instructions.
#[prompt_router]
impl Pythia {
    #[prompt(
        description = "How to troubleshoot a cluster with pythia's tools: where to start and how to narrow down."
    )]
    async fn troubleshoot(&self) -> Vec<PromptMessage> {
        vec![PromptMessage::new_text(
            Role::User,
            self.instructions.clone(),
        )]
    }
}

/// How many of the newest error lines error_summary shows.
const NEWEST: usize = 10;

#[tool_handler(router = self.tool_router)]
#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for Pythia {
    fn get_info(&self) -> ServerConfig {
        // rmcp's default identity is built from its own crate's env, so it
        // would announce itself as "rmcp" without this.
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        )
        .with_server_info(Implementation::new("pythia", env!("CARGO_PKG_VERSION")))
        .with_instructions(self.instructions.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    /// Whether ERROR_FILTER keeps `line`, applying its three stages the way
    /// Loki does. The test is built from the same macros as the filter.
    fn kept(line: &str) -> bool {
        let words = Regex::new(concat!("(?i)", error_words!())).unwrap();
        let noise = Regex::new(known_noise!()).unwrap();
        words.is_match(line) && !line.contains(error_words!()) && !noise.is_match(line)
    }

    #[test]
    fn the_empty_values_hint_names_detected_level_only_once() {
        let hint = empty_values_hint("detected_level");
        assert!(hint.starts_with("detected_level is a per-line field"));
        assert!(!hint.contains("like detected_level"));
        assert!(hint.contains(r#"| detected_level="error""#));
    }

    #[test]
    fn the_empty_values_hint_uses_detected_level_as_the_example_for_other_names() {
        let hint = empty_values_hint("trace_id");
        assert!(hint.contains("doesn't list trace_id"));
        assert!(hint.contains("like detected_level"));
        assert!(hint.contains(r#"| trace_id="value""#));
    }

    #[test]
    fn error_filter_is_the_logql_the_tests_model() {
        assert_eq!(
            ERROR_FILTER,
            concat!(
                r#"|~ "(?i)(error|exception|panic|fatal|fail)" != "(error|exception|panic|fatal|fail)" !~ `"#,
                r"level=info .*caller=(metrics|engine|roundtrip)\.go:[0-9]+ .*query=",
                r#"|level=info .*caller=flush\.go:[0-9]+ .*msg="flushing stream""#,
                r#"|level=error .*caller=scheduler_processor\.go:[0-9]+ component=querier .*(err=EOF|desc = context canceled)"#,
                r#"|level=error .*caller=errors\.go:[0-9]+ .*message="closing iterator" error="context canceled""#,
                r#"|level=info msg="flag evaluation succeeded"`"#,
            )
        );
    }

    #[test]
    fn error_filter_excludes_loki_logging_its_own_query() {
        // Captured from Loki on 2026-11-14: logfmt escapes the quotes, so the
        // exclusion must not depend on them.
        let logged = r#"level=info caller=metrics.go:237 component=frontend query="sum by (namespace, app) (count_over_time({namespace=~\".+\"} |~ \"(?i)(error|exception|panic|fatal|fail)\" [24h]))" status=200"#;
        assert!(!kept(logged));
    }

    #[test]
    fn error_filter_excludes_loki_logging_other_error_queries() {
        // Captured from Loki on 2026-11-15: ad-hoc queries that mention the
        // error words but not the filter's exact alternation.
        for logged in [
            r#"level=info ts=2026-11-15T11:02:46.197545763Z caller=metrics.go:237 component=frontend org_id=fake latency=fast query="{app=\"pythia\"} |~ \"(?i)(error|fail|panic)\"" query_hash=3248050525 query_type=filter status=200 limit=3 returned_lines=0"#,
            r#"level=info ts=2026-11-15T11:02:46.196490480Z caller=engine.go:274 component=querier org_id=fake msg="executing query" query="{app=\"pythia\"} |~ \"(?i)(error|fail|panic)\"" query_hash=3248050525 type=range length=12m13.815848985s step=14s"#,
            r#"level=info ts=2026-11-15T11:06:37.518314687Z caller=roundtrip.go:415 org_id=fake msg="executing query" type=range query="{app=\"loki\"} |~ \"(?i)(error|fail)\"" start=2026-11-15T10:36:37.5098153Z end=2026-11-15T11:06:37.5098153Z"#,
        ] {
            assert!(!kept(logged), "{logged}");
        }
    }

    #[test]
    fn error_filter_excludes_noise_from_loki_and_grafana() {
        // Captured on 2026-11-15. The scheduler lines are what Loki's querier
        // logs each time one of error_summary's own queries finishes.
        for logged in [
            r#"level=info ts=2026-11-15T11:33:07.399532267Z caller=flush.go:305 component=ingester msg="flushing stream" user=fake fp=8b9dbb42ddf74dd6 immediate=false num_chunks=1 total_comp="69 B" avg_comp="69 B" total_uncomp="10 kB" avg_uncomp="10 kB" idle=1 labels="{job=\"systemd-journal\", level=\"error\", node=\"nixos\", service_name=\"systemd-journal\", unit=\"user@1000.service\"}""#,
            r#"level=error ts=2026-11-15T12:29:26.593387491Z caller=scheduler_processor.go:172 component=querier org_id=fake msg="error notifying scheduler about finished query" err=EOF addr=10.42.1.136:9095"#,
            r#"level=error ts=2026-11-15T12:29:26.593243627Z caller=scheduler_processor.go:110 component=querier msg="error processing requests from scheduler" err="rpc error: code = Canceled desc = context canceled" addr=10.42.1.136:9095"#,
            r#"level=error ts=2026-11-15T12:37:26.49052586Z caller=errors.go:26 org_id=fake message="closing iterator" error="context canceled""#,
            r#"logger=plugins.update.checker t=2026-11-15T12:20:56.857555573Z level=info msg="flag evaluation succeeded" flag="{Value:false EvaluationDetails:{FlagKey:pluginsAutoUpdate FlagType:bool ResolutionDetail:{Variant:default Reason:STATIC ErrorCode: ErrorMessage: FlagMetadata:map[]}}}""#,
        ] {
            assert!(!kept(logged), "{logged}");
        }
    }

    fn ts(n: i64) -> Timestamp {
        Timestamp::from_second(n).unwrap()
    }

    fn set(pairs: &[(&str, &str)]) -> Labels {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_selector_splits_into_matchers_with_values_kept_verbatim() {
        let got =
            parse_selector(r#"{ service_name="grafana", pod =~ `loki-.*`,msg!="a \"b\", c" }"#)
                .unwrap();
        assert_eq!(
            got,
            [
                Matcher {
                    name: "service_name",
                    op: "=",
                    value: r#""grafana""#
                },
                Matcher {
                    name: "pod",
                    op: "=~",
                    value: "`loki-.*`"
                },
                Matcher {
                    name: "msg",
                    op: "!=",
                    value: r#""a \"b\", c""#
                },
            ]
        );
    }

    #[test]
    fn a_malformed_exclude_says_what_is_wrong() {
        for (sel, why) in [
            (r#"service_name="grafana""#, "wrapped in { }"),
            ("{}", "no matchers"),
            (r#"{service_name}"#, "expected =, !=, =~ or !~"),
            (r#"{service_name=grafana}"#, "quoted value"),
            (r#"{a="x" b="y"}"#, "comma"),
            (r#"{a="x}"#, "quoted value"),
        ] {
            let err = parse_selector(sel).unwrap_err();
            assert!(err.contains(why), "{sel}: {err}");
        }
    }

    #[test]
    fn an_exclude_keeps_streams_that_fail_any_of_its_matchers() {
        let got = exclude_filters(&[
            r#"{service_name="systemd-journal", node=~"nixos2"}"#.to_string(),
            r#"{namespace!="monitoring"}"#.to_string(),
            r#"{pod!~`x.*`}"#.to_string(),
        ])
        .unwrap();
        assert_eq!(
            got,
            r#" | (service_name!="systemd-journal" or node!~"nixos2") | (namespace="monitoring") | (pod=~`x.*`)"#
        );
        assert_eq!(exclude_filters(&[]).unwrap(), "");
    }

    #[test]
    fn counts_from_both_filters_add_up_per_stream() {
        let sample = |labels: &[(&str, &str)], n: f64| Sample {
            labels: set(labels),
            points: vec![(1.0, n)],
        };
        let merged = merge_counts(vec![
            vec![sample(&[("pod", "a")], 3.0), sample(&[("pod", "b")], 1.0)],
            vec![sample(&[("pod", "a")], 2.0), sample(&[("pod", "c")], 0.0)],
        ]);
        let got: Vec<(String, f64)> = merged
            .iter()
            .map(|s| (s.labels["pod"].clone(), s.points[0].1))
            .collect();
        assert_eq!(got, [("a".to_string(), 5.0), ("b".to_string(), 1.0)]);
    }

    #[test]
    fn newest_lines_keeps_the_newest_across_both_filters() {
        let stream = |pod: &str, secs: &[i64]| Stream {
            labels: set(&[("pod", pod)]),
            entries: secs
                .iter()
                .map(|&n| Entry {
                    ts: ts(n),
                    line: format!("{pod}@{n}"),
                })
                .collect(),
        };
        let got = newest_lines(
            vec![
                vec![stream("a", &[9, 5]), stream("b", &[1])],
                vec![stream("a", &[7]), stream("c", &[8])],
            ],
            3,
        );
        let lines: Vec<String> = got
            .iter()
            .flat_map(|s| s.entries.iter().map(|e| e.line.clone()))
            .collect();
        assert_eq!(lines, ["a@9", "a@7", "c@8"]);
        assert!(newest_lines(vec![vec![], vec![]], 3).is_empty());
    }

    #[test]
    fn detected_level_moves_out_of_a_copied_selector() {
        assert_eq!(
            stream_query(r#"{detected_level="info", job="systemd-journal", unit="k3s.service"}"#)
                .unwrap(),
            r#"{job="systemd-journal", unit="k3s.service"} | detected_level="info""#
        );
        for as_is in [
            r#"{namespace="rabbitmq", pod="rabbitmq-1"}"#,
            r#"{app="x"} |= "y""#,
        ] {
            assert_eq!(stream_query(as_is).unwrap(), as_is);
        }
        assert!(stream_query(r#"{detected_level="info"}"#)
            .unwrap_err()
            .contains("besides detected_level"));
    }

    #[test]
    fn newest_lines_prints_the_labels_the_ranking_prints() {
        let got = newest_lines(
            vec![vec![Stream {
                labels: set(&[("detected_level", "info"), ("unit", "k3s.service")]),
                entries: vec![Entry {
                    ts: ts(1),
                    line: "x".into(),
                }],
            }]],
            3,
        );
        assert_eq!(got[0].labels, set(&[("unit", "k3s.service")]));
    }

    #[test]
    fn the_level_filter_never_counts_a_line_the_word_filter_already_did() {
        assert!(LEVEL_FILTER.ends_with(concat!(r#"!~ "(?i)"#, error_words!(), r#"""#)));
    }

    #[test]
    fn error_filter_keeps_real_errors() {
        for line in [
            "level=error msg=\"connection refused\"",
            "ERROR java.lang.NullPointerException",
            "panic: runtime error: index out of range",
            // Loki's own trouble logs at warn or error, so it still counts.
            r#"level=warn ts=2026-11-15T11:01:46.246736731Z caller=memberlist_client.go:700 phase=startup msg="joining memberlist cluster" err="Failed to resolve loki-memberlist.monitoring.svc.cluster.local""#,
            r#"level=error ts=2026-11-15T11:05:00Z caller=metrics.go:237 component=querier msg="query failed" query="{app=\"x\"}" status=500"#,
            // The querier's scheduler errors count unless the query merely ended.
            r#"level=error ts=2026-11-15T12:00:00Z caller=scheduler_processor.go:110 component=querier msg="error processing requests from scheduler" err="rpc error: code = Unavailable desc = connection refused" addr=10.42.1.136:9095"#,
            // Closing an iterator still counts when it fails for another reason.
            r#"level=error ts=2026-11-15T12:00:00Z caller=errors.go:26 org_id=fake message="closing iterator" error="unexpected EOF""#,
            // Other flushes and flag evaluations still count when they fail.
            r#"level=error ts=2026-11-15T12:00:00Z caller=flush.go:180 component=ingester msg="failed to flush" err="context deadline exceeded""#,
            r#"logger=plugins.update.checker t=2026-11-15T12:00:00Z level=error msg="flag evaluation failed" error="timeout""#,
        ] {
            assert!(kept(line), "{line}");
        }
    }
}
