//! A thin typed client for the Prometheus HTTP API endpoints pythia exposes.
//!
//! It works against anything that speaks that API (Prometheus, Mimir, Thanos,
//! VictoriaMetrics) and, like the Loki client, decodes only what the tools
//! render, so new fields in a Prometheus release don't break anything.
//!
//! Prometheus differs from Loki in three ways that shape this module:
//! - Errors come in a JSON envelope (`errorType`, `error`) rather than as a
//!   plain-text body, and a bad query is a 400 or a 422.
//! - A successful answer can carry `warnings` and `infos`, such as a
//!   histogram_quantile over a non-histogram. They change what a result
//!   means, so they're returned alongside it instead of being dropped.
//! - Times are Unix seconds with a fraction, not nanoseconds.

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::Timestamp;
use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::loki::{Labels, Sample};
use crate::time::Range;

/// How long Prometheus may spend on a query. It's shorter than the client
/// timeout so that Prometheus gives up first and says so, rather than the
/// connection being cut with no explanation.
const QUERY_TIMEOUT: &str = "25s";

#[derive(Debug, thiserror::Error)]
pub enum PromError {
    /// A 400 or 422: the query was wrong, and `error` says how, in words the
    /// model can act on (`parse error: unexpected identifier "by"`).
    #[error("Prometheus rejected the query ({kind}): {message}")]
    Rejected { kind: String, message: String },
    /// A 404 for an endpoint some Prometheus-compatible servers leave out.
    #[error("{endpoint} is not available from this server")]
    Unavailable { endpoint: &'static str },
    #[error("Prometheus returned {status}: {message}")]
    Server { status: StatusCode, message: String },
    #[error("could not reach Prometheus at {url}: {source}")]
    Transport { url: String, source: reqwest::Error },
    #[error("unexpected response from Prometheus: {0}")]
    Decode(String),
}

#[derive(Debug, thiserror::Error)]
pub enum PromConfigError {
    #[error("PROMETHEUS_URL {0:?} is not a valid URL")]
    Url(String),
    #[error("PROMETHEUS_URL {0:?} must be http://: pythia is built without TLS, since Prometheus is reached in-cluster")]
    Scheme(String),
}

/// A query's series, plus whatever Prometheus said about them.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub samples: Vec<Sample>,
    /// Warnings and infos, in that order. Empty for most queries.
    pub notes: Vec<String>,
    /// Series that held native histograms, which pythia doesn't render.
    /// Counted so the tool can say they exist instead of hiding them.
    pub histograms: usize,
}

#[derive(Debug, Clone)]
pub struct Target {
    pub labels: Labels,
    pub scrape_pool: String,
    pub scrape_url: String,
    /// `up`, `down` or `unknown`.
    pub health: String,
    pub last_error: String,
    pub last_scrape: Option<Timestamp>,
}

#[derive(Debug, Clone)]
pub struct Alert {
    pub labels: Labels,
    pub annotations: Labels,
    /// `firing` or `pending`.
    pub state: String,
    pub active_at: Option<Timestamp>,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Metadata {
    /// `counter`, `gauge`, `histogram`, `summary`, `info`, `stateset` or
    /// `unknown`.
    pub kind: String,
    pub help: String,
    pub unit: String,
}

#[derive(Clone)]
pub struct Prom {
    http: reqwest::Client,
    base: Url,
    org_id: Option<String>,
}

impl Prom {
    pub fn new(url: &str, org_id: Option<String>) -> Result<Self, PromConfigError> {
        let mut base = Url::parse(url).map_err(|_| PromConfigError::Url(url.into()))?;
        if base.scheme() != "http" {
            return Err(PromConfigError::Scheme(url.into()));
        }
        // As in the Loki client: without a trailing slash, Url::join would
        // replace a path prefix like /prometheus instead of extending it.
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("a client without TLS always builds");
        Ok(Prom { http, base, org_id })
    }

    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// Sends the request, then maps the envelope. Prometheus puts the reason
    /// for a failure in the JSON body, even on a 4xx or 5xx, so the body is
    /// decoded whatever the status.
    async fn call<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
        optional: Option<&'static str>,
    ) -> Result<(T, Vec<String>), PromError> {
        let url = self
            .base
            .join(path)
            .map_err(|e| PromError::Decode(format!("bad path {path}: {e}")))?;
        let mut req = self.http.get(url.clone()).query(params);
        if let Some(org) = &self.org_id {
            req = req.header("X-Scope-OrgID", org);
        }
        let transport = |source| PromError::Transport {
            url: url.to_string(),
            source,
        };
        let resp = req.send().await.map_err(transport)?;
        let status = resp.status();
        let body = resp.text().await.map_err(transport)?;

        if status == StatusCode::NOT_FOUND {
            if let Some(endpoint) = optional {
                return Err(PromError::Unavailable { endpoint });
            }
        }
        match serde_json::from_str::<Envelope<T>>(&body) {
            Ok(e) if e.status == "success" && status.is_success() => match e.data {
                Some(data) => Ok((data, e.warnings.into_iter().chain(e.infos).collect())),
                None => Err(PromError::Decode("a success response with no data".into())),
            },
            Ok(e) if e.error.is_some() || e.error_type.is_some() => {
                let kind = e.error_type.unwrap_or_else(|| "error".into());
                let message = e.error.unwrap_or_default();
                // Prometheus answers a bad query with 400 (bad_data) and a
                // query it can't run, such as one whose series clash after
                // dropping __name__, with 422 (execution). Both are the
                // caller's to fix.
                if status.is_client_error() {
                    Err(PromError::Rejected { kind, message })
                } else {
                    Err(PromError::Server { status, message })
                }
            }
            // Not Prometheus's JSON at all, like a proxy's HTML error page.
            _ if !status.is_success() => Err(PromError::Server {
                status,
                message: body.trim().to_string(),
            }),
            Ok(e) => Err(PromError::Decode(format!("status {:?}", e.status))),
            Err(e) => Err(PromError::Decode(e.to_string())),
        }
    }

    pub async fn labels(&self, matches: &[String], range: Range) -> Result<Vec<String>, PromError> {
        let mut params = range_params(range);
        params.extend(matches.iter().map(|m| ("match[]", m.clone())));
        Ok(self.call("api/v1/labels", &params, None).await?.0)
    }

    pub async fn label_values(
        &self,
        name: &str,
        matches: &[String],
        range: Range,
    ) -> Result<Vec<String>, PromError> {
        let mut params = range_params(range);
        params.extend(matches.iter().map(|m| ("match[]", m.clone())));
        let path = format!("api/v1/label/{name}/values");
        Ok(self.call(&path, &params, None).await?.0)
    }

    /// The label sets of every series that matches any of `matches`. Each
    /// set includes `__name__`, which is what `metrics_for` groups on.
    pub async fn series(
        &self,
        matches: &[String],
        range: Range,
        limit: Option<usize>,
    ) -> Result<Vec<Labels>, PromError> {
        let mut params = range_params(range);
        params.extend(matches.iter().map(|m| ("match[]", m.clone())));
        // Older servers ignore `limit` and return everything, so callers
        // still cap what they render.
        if let Some(limit) = limit {
            params.push(("limit", limit.to_string()));
        }
        Ok(self.call("api/v1/series", &params, None).await?.0)
    }

    pub async fn query(&self, query: &str, time: Timestamp) -> Result<Answer, PromError> {
        let params = vec![
            ("query", query.to_string()),
            ("time", seconds(time)),
            ("timeout", QUERY_TIMEOUT.to_string()),
        ];
        let (data, notes) = self.call::<RawQuery>("api/v1/query", &params, None).await?;
        data.decode(notes)
    }

    pub async fn query_range(
        &self,
        query: &str,
        range: Range,
        step: Duration,
    ) -> Result<Answer, PromError> {
        let mut params = range_params(range);
        params.push(("query", query.to_string()));
        params.push(("step", format!("{}", step.as_secs_f64())));
        params.push(("timeout", QUERY_TIMEOUT.to_string()));
        let (data, notes) = self
            .call::<RawQuery>("api/v1/query_range", &params, None)
            .await?;
        data.decode(notes)
    }

    /// Every active target. Dropped targets, the ones relabelling discards,
    /// are left out: they're configuration, not health.
    pub async fn targets(&self) -> Result<Vec<Target>, PromError> {
        let params = vec![("state", "active".to_string())];
        let (data, _) = self
            .call::<RawTargets>("api/v1/targets", &params, Some("targets"))
            .await?;
        Ok(data
            .active_targets
            .into_iter()
            .map(|t| Target {
                labels: t.labels,
                scrape_pool: t.scrape_pool,
                scrape_url: t.scrape_url,
                health: t.health,
                last_error: t.last_error,
                last_scrape: t.last_scrape.as_deref().and_then(parse_time),
            })
            .collect())
    }

    pub async fn alerts(&self) -> Result<Vec<Alert>, PromError> {
        let (data, _) = self
            .call::<RawAlerts>("api/v1/alerts", &[], Some("alerts"))
            .await?;
        Ok(data
            .alerts
            .into_iter()
            .map(|a| Alert {
                labels: a.labels,
                annotations: a.annotations,
                state: a.state,
                active_at: a.active_at.as_deref().and_then(parse_time),
                value: a.value,
            })
            .collect())
    }

    /// How many alerting rules are loaded. Zero means "no alerts" says
    /// nothing about health, which `metric_summary` has to point out.
    pub async fn alert_rule_count(&self) -> Result<usize, PromError> {
        let params = vec![("type", "alert".to_string())];
        let (data, _) = self
            .call::<RawRules>("api/v1/rules", &params, Some("rules"))
            .await?;
        Ok(data.groups.iter().map(|g| g.rules.len()).sum())
    }

    /// Type, help and unit per metric name. A name can have several entries
    /// when targets disagree, and the first one is kept. `metric` limits the
    /// answer to one name.
    pub async fn metadata(
        &self,
        metric: Option<&str>,
    ) -> Result<BTreeMap<String, Metadata>, PromError> {
        let mut params = vec![("limit_per_metric", "1".to_string())];
        if let Some(m) = metric {
            params.push(("metric", m.to_string()));
        }
        let (data, _) = self
            .call::<BTreeMap<String, Vec<RawMetadata>>>(
                "api/v1/metadata",
                &params,
                Some("metadata"),
            )
            .await?;
        Ok(data
            .into_iter()
            .filter_map(|(name, mut entries)| {
                (!entries.is_empty()).then(|| {
                    let m = entries.swap_remove(0);
                    (
                        name,
                        Metadata {
                            kind: m.kind,
                            help: m.help,
                            unit: m.unit,
                        },
                    )
                })
            })
            .collect())
    }

    /// `/-/ready` is plain text, and 503 while the TSDB is still loading.
    /// Used at startup, not by any tool.
    pub async fn ready(&self) -> bool {
        let Ok(url) = self.base.join("-/ready") else {
            return false;
        };
        matches!(self.http.get(url).send().await, Ok(r) if r.status().is_success())
    }
}

/// Unix seconds to the millisecond, which Prometheus accepts for any time
/// parameter. Nothing it stores is finer than that.
fn seconds(ts: Timestamp) -> String {
    let ms = ts.as_millisecond();
    format!("{}.{:03}", ms.div_euclid(1000), ms.rem_euclid(1000))
}

fn range_params(range: Range) -> Vec<(&'static str, String)> {
    vec![("start", seconds(range.start)), ("end", seconds(range.end))]
}

fn parse_time(text: &str) -> Option<Timestamp> {
    // Prometheus reports "0001-01-01T00:00:00Z" for a target that has never
    // been scraped, which is "never", not a date.
    text.parse::<Timestamp>()
        .ok()
        .filter(|ts| ts.as_second() > 0)
}

/// Prometheus spells values as strings, including `NaN`, `+Inf` and `-Inf`,
/// which Rust's float parser accepts as they are.
fn number(text: &str) -> f64 {
    text.parse().unwrap_or(f64::NAN)
}

// --- wire format -----------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<T> {
    status: String,
    data: Option<T>,
    error_type: Option<String>,
    error: Option<String>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    infos: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawQuery {
    result_type: String,
    result: serde_json::Value,
}

/// One series of a matrix. A series holds `values`, `histograms` or, from
/// Prometheus 3 on, both, when a metric switched to native histograms
/// partway through the range.
#[derive(Deserialize)]
struct RawMatrix {
    metric: Labels,
    #[serde(default)]
    values: Vec<(f64, String)>,
    #[serde(default)]
    histograms: Vec<serde_json::Value>,
}

/// One series of a vector: a `value`, or a `histogram` for a native one.
#[derive(Deserialize)]
struct RawVector {
    metric: Labels,
    value: Option<(f64, String)>,
    histogram: Option<serde_json::Value>,
}

impl RawQuery {
    fn decode(self, notes: Vec<String>) -> Result<Answer, PromError> {
        let de = |e: serde_json::Error| PromError::Decode(e.to_string());
        let mut answer = Answer {
            notes,
            ..Answer::default()
        };
        match self.result_type.as_str() {
            "matrix" => {
                let raw: Vec<RawMatrix> = serde_json::from_value(self.result).map_err(de)?;
                for m in raw {
                    if !m.histograms.is_empty() {
                        answer.histograms += 1;
                    }
                    if m.values.is_empty() {
                        continue;
                    }
                    answer.samples.push(Sample {
                        labels: m.metric,
                        points: m.values.iter().map(|(t, v)| (*t, number(v))).collect(),
                    });
                }
            }
            "vector" => {
                let raw: Vec<RawVector> = serde_json::from_value(self.result).map_err(de)?;
                for v in raw {
                    if v.histogram.is_some() {
                        answer.histograms += 1;
                    }
                    if let Some((t, value)) = v.value {
                        answer.samples.push(Sample {
                            labels: v.metric,
                            points: vec![(t, number(&value))],
                        });
                    }
                }
            }
            // `scalar(...)` or a bare number: one unlabelled point.
            "scalar" => {
                let (t, value): (f64, String) = serde_json::from_value(self.result).map_err(de)?;
                answer.samples.push(Sample {
                    labels: Labels::new(),
                    points: vec![(t, number(&value))],
                });
            }
            other => {
                return Err(PromError::Decode(format!(
                    "unsupported result type {other}"
                )))
            }
        }
        Ok(answer)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTargets {
    #[serde(default)]
    active_targets: Vec<RawTarget>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTarget {
    #[serde(default)]
    labels: Labels,
    #[serde(default)]
    scrape_pool: String,
    #[serde(default)]
    scrape_url: String,
    #[serde(default)]
    health: String,
    #[serde(default)]
    last_error: String,
    last_scrape: Option<String>,
}

#[derive(Deserialize)]
struct RawAlerts {
    #[serde(default)]
    alerts: Vec<RawAlert>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAlert {
    #[serde(default)]
    labels: Labels,
    #[serde(default)]
    annotations: Labels,
    #[serde(default)]
    state: String,
    active_at: Option<String>,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct RawRules {
    #[serde(default)]
    groups: Vec<RawGroup>,
}

#[derive(Deserialize)]
struct RawGroup {
    #[serde(default)]
    rules: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawMetadata {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    help: String,
    #[serde(default)]
    unit: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_keep_milliseconds_and_handle_whole_seconds() {
        let ts = |s: &str| s.parse::<Timestamp>().unwrap();
        assert_eq!(seconds(ts("2026-11-14T12:00:00Z")), "1794657600.000");
        assert_eq!(seconds(ts("2026-11-14T12:00:00.25Z")), "1794657600.250");
    }

    #[test]
    fn prometheus_spellings_of_special_values_parse() {
        assert!(number("NaN").is_nan());
        assert_eq!(number("+Inf"), f64::INFINITY);
        assert_eq!(number("-Inf"), f64::NEG_INFINITY);
        assert_eq!(number("1e3"), 1000.0);
        assert!(number("garbage").is_nan());
    }

    #[test]
    fn a_target_never_scraped_has_no_last_scrape() {
        assert_eq!(parse_time("0001-01-01T00:00:00Z"), None);
        assert!(parse_time("2026-11-14T12:00:00.123456789Z").is_some());
    }
}
