//! The MCP surface: one read-only tool per question worth asking Loki.
//!
//! Tools return `Result<String, String>`. rmcp turns the `Err` side into a
//! tool result with `isError: true` rather than a JSON-RPC error, which is
//! what lets Claude read Loki's parse error and fix its own query instead of
//! seeing the call as a transport failure.

use jiff::Timestamp;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::loki::{Direction, Loki, QueryResult};
use crate::render::{self, Budget};
use crate::time::{parse_timestamp, Range, Since};

/// What Claude reads before its first call. The label set is this cluster's
/// (Alloy's relabel rules), so the first LogQL it writes already matches
/// real streams instead of guessing at `job` or `container_name`.
pub const INSTRUCTIONS: &str = r#"pythia reads the home k3s cluster's logs from Loki. Every tool is read-only.

Streams and their labels:
- Pod logs: job="loki.source.kubernetes.pods", namespace, pod, container, node, app (app.kubernetes.io/name, can be missing), plus instance ("namespace/pod:container"), service_name and detected_level (Loki's guess at the line's level: info, warn, error, ...).
- Each node's systemd journal: job="systemd-journal", unit, level (emerg|alert|crit|err|warning|notice|info|debug), node.

Starter selectors:
  {namespace="rabbitmq"}
  {namespace="argocd", app="argocd-server"}
  {job="systemd-journal", unit="k3s.service"}
  {job="systemd-journal", unit=~"(argocd|rabbitmq|grafana)-admin-password.service"}

How to troubleshoot:
1. Start with error_summary to see where errors are concentrated.
2. Narrow with query_logs, using a specific selector and a line filter (|= "text", |~ "regex", | json).
3. Use context with a line's timestamp and its stream's labels to see what happened just before and after.
4. Use patterns or volume to find what's noisy, and query_metric for rates over time.

Time ranges default to the last hour. Pass since ("30m", "6h", "2d") or RFC 3339 start/end. Results are capped; when a result says "More may exist", repeat the call with the cursor it gives."#;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TimeArgs {
    /// How far back from `end` to look: a number and a unit (s, m, h, d, w), like "30m" or "6h". Default "1h". Ignored when `start` is given.
    pub since: Option<String>,
    /// Range start, RFC 3339 (2026-11-14T16:00:00Z) or Unix nanoseconds.
    pub start: Option<String>,
    /// Range end (exclusive), RFC 3339 or Unix nanoseconds. Default now. A cursor from a previous result goes here.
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

#[derive(Debug, Default, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    /// Newest lines first. Use this to find what happened most recently.
    #[default]
    Backward,
    /// Oldest lines first. Use this to read an incident from its start.
    Forward,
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
    #[serde(flatten)]
    pub time: TimeArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContextArgs {
    /// The exact stream to read, using every label printed for the line's stream, like {namespace="rabbitmq", pod="rabbitmq-1", container="rabbitmq"}.
    pub selector: String,
    /// The line's timestamp, exactly as a previous result printed it (RFC 3339 or Unix nanoseconds).
    pub timestamp: String,
    /// Lines to show before the timestamp, including the line itself. Default 20.
    pub before: Option<usize>,
    /// Lines to show after it. Default 20.
    pub after: Option<usize>,
    /// How far to look on each side for those lines. Default "1h".
    pub window: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VolumeArgs {
    /// A stream selector, like {namespace=~".+"} for every pod, or {job="systemd-journal"}.
    pub selector: String,
    /// Labels to aggregate by, like ["namespace"] or ["namespace", "app"]. Default: per stream.
    pub by: Option<Vec<String>>,
    /// Maximum rows. Default 20.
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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ErrorSummaryArgs {
    /// How far back to look: a number and a unit, like "1h" or "1d". Default "1h".
    pub since: Option<String>,
    /// Only look at this namespace. Default: every namespace, plus the nodes' systemd journals.
    pub namespace: Option<String>,
}

/// The alternation the error filter matches on. A macro, not a const, so
/// `concat!` can splice it into `ERROR_FILTER` at compile time.
macro_rules! error_words {
    () => {
        "(error|exception|panic|fatal|fail)"
    };
}

/// Matches a line where Loki logs a query it ran. It goes into LogQL as a raw
/// string in backticks, so the regex needs no escaping.
macro_rules! loki_query_log {
    () => {
        r"level=info .*caller=(metrics|engine|roundtrip)\.go:[0-9]+ .*query="
    };
}

/// Case-insensitive on purpose: Go services log "error", Java ones "ERROR",
/// Erlang ones "[error]", and missing one of them hides a whole namespace.
///
/// Loki logs every query it runs, filter text included, so its query logs
/// match the error words whenever someone searches for errors. Two
/// exclusions keep them out:
/// - The `!=` drops lines that quote this filter, wherever they come from.
/// - The `!~` drops Loki's query-log lines (`metrics.go`, `engine.go` and
///   `roundtrip.go` at info level, carrying `query=`), which catches other
///   queries that mention "error" or "fail". Loki's real problems log at
///   warn or error, so they still count.
const ERROR_FILTER: &str = concat!(
    r#"|~ "(?i)"#,
    error_words!(),
    r#"" != ""#,
    error_words!(),
    r#"" !~ `"#,
    loki_query_log!(),
    "`"
);
const JOURNAL_ERRORS: &str = r#"{job="systemd-journal", level=~"emerg|alert|crit|err"}"#;

#[derive(Clone)]
pub struct Pythia {
    loki: Loki,
    budget: Budget,
    tool_router: ToolRouter<Self>,
}

fn quote(s: &str) -> String {
    // A JSON string literal is a valid LogQL double-quoted string, escapes
    // included, so a namespace can't break out of its matcher.
    serde_json::to_string(s).expect("a str always serializes")
}

#[tool_router]
impl Pythia {
    pub fn new(loki: Loki, budget: Budget) -> Self {
        Pythia {
            loki,
            budget,
            tool_router: Self::tool_router(),
        }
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
        Ok(render::list(&values, &format!("values of {}", args.name)))
    }

    #[tool(
        description = "List the streams (unique label sets) that match a selector in the time range, like every pod and container in a namespace.",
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
        description = "Run a LogQL log query and return matching lines, newest first by default. Shared labels are printed once and each stream gets a handle (s1, s2, ...). When the result says \"More may exist\", repeat with the cursor it gives to page further.",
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
        description = "Run a LogQL metric query, like rate(), count_over_time() or sum by (...), over the time range and return the series.",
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
            QueryResult::Samples(s) => Ok(render::samples(&s, self.budget, "")),
            QueryResult::Streams(_) => Err(
                "That is a log query (it returns lines): use query_logs, or wrap it in count_over_time(...[5m]).".into(),
            ),
        }
    }

    #[tool(
        description = "Show the lines just before and after one log line in the same stream, to see what led up to an error. Pass the line's timestamp and its stream's full label set.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn context(&self, Parameters(args): Parameters<ContextArgs>) -> Result<String, String> {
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
                .query_range(&args.selector, lead, before, Direction::Backward, None),
            async {
                if after == 0 {
                    return Ok(QueryResult::Streams(vec![]));
                }
                self.loki
                    .query_range(&args.selector, tail, after, Direction::Forward, None)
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
        description = "The place to start troubleshooting: counts error-like lines per namespace and app, plus error-level systemd journal entries per node and unit, and shows the newest few error lines.",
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
        let pods = match &args.namespace {
            Some(ns) => format!("{{namespace={}}}", quote(ns)),
            None => r#"{namespace=~".+"}"#.to_string(),
        };
        let w = since.logql();
        let pod_counts =
            format!("sum by (namespace, app) (count_over_time({pods} {ERROR_FILTER} [{w}]))");
        let journal_counts =
            format!("sum by (node, unit, level) (count_over_time({JOURNAL_ERRORS} [{w}]))");
        let newest = format!("{pods} {ERROR_FILTER}");

        let (pod_counts, journal_counts, newest) = tokio::join!(
            self.loki.query(&pod_counts, now),
            async {
                match args.namespace {
                    Some(_) => Ok(QueryResult::Samples(vec![])),
                    None => self.loki.query(&journal_counts, now).await,
                }
            },
            self.loki
                .query_range(&newest, range, 10, Direction::Backward, None),
        );

        let budget = Budget {
            max_lines: 25,
            ..self.budget
        };
        let section = |title: &str, r: Result<QueryResult, crate::loki::LokiError>| match r {
            Ok(QueryResult::Samples(s)) => {
                format!("## {title}\n{}", render::samples(&s, budget, "lines"))
            }
            Ok(QueryResult::Streams(s)) => {
                format!(
                    "## {title}\n{}",
                    render::streams(&s, Direction::Backward, 10, self.budget)
                )
            }
            Err(e) => format!("## {title}\nunavailable: {e}\n"),
        };
        let mut out = format!("Error-like lines over the last {w} (filter {ERROR_FILTER}).\n\n");
        out.push_str(&section("Pods, by namespace and app", pod_counts));
        if args.namespace.is_none() {
            out.push('\n');
            out.push_str(&section(
                "Node journals at err or worse, by node and unit",
                journal_counts,
            ));
        }
        out.push('\n');
        out.push_str(&section("Newest error lines", newest));
        Ok(out)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Pythia {
    fn get_info(&self) -> ServerConfig {
        // rmcp's default identity is built from its own crate's env, so it
        // would announce itself as "rmcp" without this.
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("pythia", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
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
        let query_log = Regex::new(loki_query_log!()).unwrap();
        words.is_match(line) && !line.contains(error_words!()) && !query_log.is_match(line)
    }

    #[test]
    fn error_filter_is_the_logql_the_tests_model() {
        assert_eq!(
            ERROR_FILTER,
            r#"|~ "(?i)(error|exception|panic|fatal|fail)" != "(error|exception|panic|fatal|fail)" !~ `level=info .*caller=(metrics|engine|roundtrip)\.go:[0-9]+ .*query=`"#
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
    fn error_filter_keeps_real_errors() {
        for line in [
            "level=error msg=\"connection refused\"",
            "ERROR java.lang.NullPointerException",
            "panic: runtime error: index out of range",
            // Loki's own trouble logs at warn or error, so it still counts.
            r#"level=warn ts=2026-11-15T11:01:46.246736731Z caller=memberlist_client.go:700 phase=startup msg="joining memberlist cluster" err="Failed to resolve loki-memberlist.monitoring.svc.cluster.local""#,
            r#"level=error ts=2026-11-15T11:05:00Z caller=metrics.go:237 component=querier msg="query failed" query="{app=\"x\"}" status=500"#,
        ] {
            assert!(kept(line), "{line}");
        }
    }
}
