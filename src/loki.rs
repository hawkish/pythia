//! A thin typed client for the handful of Loki HTTP endpoints pythia exposes.
//!
//! It decodes only what the tools render. Loki adds fields between releases
//! (stats, encoding flags, structured metadata), and ignoring unknown fields is
//! what keeps a Loki upgrade from breaking every tool at once.

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::Timestamp;
use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::time::{nanos, Range};

pub type Labels = BTreeMap<String, String>;

#[derive(Debug, thiserror::Error)]
pub enum LokiError {
    /// Loki's 4xx body is the useful part: for a bad query it's the LogQL
    /// parse error, which tells the model exactly what to fix.
    #[error("Loki rejected the request ({status}): {body}")]
    Rejected { status: StatusCode, body: String },
    /// A 404 on an optional endpoint means the feature is off in this Loki,
    /// not that the query was wrong.
    #[error("{endpoint} is not available in this Loki ({hint})")]
    Unavailable {
        endpoint: &'static str,
        hint: &'static str,
    },
    #[error("Loki returned {status}: {body}")]
    Server { status: StatusCode, body: String },
    #[error("could not reach Loki at {url}: {source}")]
    Transport { url: String, source: reqwest::Error },
    #[error("unexpected response from Loki: {0}")]
    Decode(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("LOKI_URL {0:?} is not a valid URL")]
    Url(String),
    #[error("LOKI_URL {0:?} must be http://: pythia is built without TLS, since Loki is reached in-cluster")]
    Scheme(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Direction {
    Backward,
    Forward,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Direction::Backward => "backward",
            Direction::Forward => "forward",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub ts: Timestamp,
    pub line: String,
}

#[derive(Debug, Clone)]
pub struct Stream {
    pub labels: Labels,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub labels: Labels,
    /// Seconds since the epoch and the value, as Loki returns them.
    pub points: Vec<(f64, f64)>,
}

#[derive(Debug, Clone)]
pub enum QueryResult {
    Streams(Vec<Stream>),
    /// Matrix and vector results alike: a vector is a matrix of one point.
    Samples(Vec<Sample>),
}

#[derive(Debug, Clone)]
pub struct Pattern {
    pub pattern: String,
    pub total: u64,
}

#[derive(Clone)]
pub struct Loki {
    http: reqwest::Client,
    base: Url,
    org_id: Option<String>,
}

impl Loki {
    pub fn new(url: &str, org_id: Option<String>) -> Result<Self, ConfigError> {
        let mut base = Url::parse(url).map_err(|_| ConfigError::Url(url.into()))?;
        if base.scheme() != "http" {
            return Err(ConfigError::Scheme(url.into()));
        }
        // Url::join replaces the last path segment unless the base ends in a
        // slash, which would turn http://host/loki into http://host/api/...
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let http = reqwest::Client::builder()
            // A query Loki can't answer in this long is one the model should
            // narrow, not one worth holding a tool call open for.
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("a client without TLS always builds");
        Ok(Loki { http, base, org_id })
    }

    pub fn base_url(&self) -> &Url {
        &self.base
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<(StatusCode, Result<T, String>), LokiError> {
        let url = self
            .base
            .join(path)
            .map_err(|e| LokiError::Decode(format!("bad path {path}: {e}")))?;
        let mut req = self.http.get(url.clone()).query(params);
        if let Some(org) = &self.org_id {
            req = req.header("X-Scope-OrgID", org);
        }
        let resp = req.send().await.map_err(|source| LokiError::Transport {
            url: url.to_string(),
            source,
        })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|source| LokiError::Transport {
            url: url.to_string(),
            source,
        })?;
        if status.is_success() {
            let decoded = serde_json::from_str::<T>(&body).map_err(|e| e.to_string());
            Ok((status, decoded))
        } else {
            Ok((status, Err(body.trim().to_string())))
        }
    }

    /// The shared error mapping: 4xx is the caller's to fix, 5xx is Loki's.
    async fn call<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
        optional: Option<(&'static str, &'static str)>,
    ) -> Result<T, LokiError> {
        let (status, result) = self.get::<Envelope<T>>(path, params).await?;
        match result {
            Ok(envelope) => Ok(envelope.data),
            Err(body) if status.is_success() => Err(LokiError::Decode(body)),
            Err(_) if status == StatusCode::NOT_FOUND && optional.is_some() => {
                let (endpoint, hint) = optional.unwrap();
                Err(LokiError::Unavailable { endpoint, hint })
            }
            Err(body) if status.is_client_error() => Err(LokiError::Rejected { status, body }),
            Err(body) => Err(LokiError::Server { status, body }),
        }
    }

    pub async fn labels(&self, range: Range) -> Result<Vec<String>, LokiError> {
        let params = range_params(range);
        self.call_list("loki/api/v1/labels", &params).await
    }

    pub async fn label_values(
        &self,
        name: &str,
        selector: Option<&str>,
        range: Range,
    ) -> Result<Vec<String>, LokiError> {
        let mut params = range_params(range);
        if let Some(q) = selector {
            params.push(("query", q.to_string()));
        }
        // Label names are [a-zA-Z_][a-zA-Z0-9_]*, so no escaping is needed;
        // anything else is the caller's mistake and Loki says so.
        let path = format!("loki/api/v1/label/{name}/values");
        self.call_list(&path, &params).await
    }

    pub async fn series(&self, selector: &str, range: Range) -> Result<Vec<Labels>, LokiError> {
        let mut params = range_params(range);
        params.push(("match[]", selector.to_string()));
        self.call_list("loki/api/v1/series", &params).await
    }

    /// Loki leaves `data` out of a list endpoint's answer when the list is
    /// empty (`{"status":"success"}`), as it does for a label no stream
    /// carries. That's an empty list, not a malformed response.
    async fn call_list<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<T>, LokiError> {
        let data: Option<Vec<T>> = self.call(path, params, None).await?;
        Ok(data.unwrap_or_default())
    }

    pub async fn query_range(
        &self,
        query: &str,
        range: Range,
        limit: usize,
        direction: Direction,
        step: Option<&str>,
    ) -> Result<QueryResult, LokiError> {
        let mut params = range_params(range);
        params.push(("query", query.to_string()));
        params.push(("limit", limit.to_string()));
        params.push(("direction", direction.as_str().to_string()));
        if let Some(step) = step {
            params.push(("step", step.to_string()));
        }
        let data: RawQuery = self.call("loki/api/v1/query_range", &params, None).await?;
        data.decode()
    }

    /// An instant query: one point per series, evaluated at `time`.
    pub async fn query(&self, query: &str, time: Timestamp) -> Result<QueryResult, LokiError> {
        let params = vec![("query", query.to_string()), ("time", nanos(time))];
        let data: RawQuery = self.call("loki/api/v1/query", &params, None).await?;
        data.decode()
    }

    pub async fn volume(
        &self,
        selector: &str,
        range: Range,
        by: &[String],
        limit: usize,
    ) -> Result<Vec<Sample>, LokiError> {
        let mut params = range_params(range);
        params.push(("query", selector.to_string()));
        params.push(("limit", limit.to_string()));
        // aggregateBy=series with targetLabels groups by those labels'
        // *values* (bytes per namespace). aggregateBy=labels would group by
        // label *name* instead, returning one useless {namespace=""} row.
        params.push(("aggregateBy", "series".to_string()));
        if !by.is_empty() {
            params.push(("targetLabels", by.join(",")));
        }
        let data: RawQuery = self
            .call(
                "loki/api/v1/index/volume",
                &params,
                Some(("volume", "set limits_config.volume_enabled: true")),
            )
            .await?;
        match data.decode()? {
            QueryResult::Samples(s) => Ok(s),
            QueryResult::Streams(_) => Err(LokiError::Decode("volume returned streams".into())),
        }
    }

    pub async fn patterns(&self, selector: &str, range: Range) -> Result<Vec<Pattern>, LokiError> {
        let params = {
            let mut p = range_params(range);
            p.push(("query", selector.to_string()));
            p
        };
        let raw: Vec<RawPattern> = self
            .call(
                "loki/api/v1/patterns",
                &params,
                Some(("patterns", "set pattern_ingester.enabled: true")),
            )
            .await?;
        Ok(raw
            .into_iter()
            .map(|p| Pattern {
                total: p.samples.iter().map(|(_, n)| *n).sum(),
                pattern: p.pattern,
            })
            .collect())
    }

    /// `/ready` sits outside the JSON API: plain text, and 503 while Loki's
    /// ring is still joining. Used by the health check, not by any tool.
    pub async fn ready(&self) -> bool {
        let Ok(url) = self.base.join("ready") else {
            return false;
        };
        matches!(self.http.get(url).send().await, Ok(r) if r.status().is_success())
    }
}

fn range_params(range: Range) -> Vec<(&'static str, String)> {
    vec![("start", nanos(range.start)), ("end", nanos(range.end))]
}

// --- wire format -----------------------------------------------------------

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawQuery {
    result_type: String,
    result: serde_json::Value,
}

#[derive(Deserialize)]
struct RawStream {
    stream: Labels,
    values: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct RawMatrix {
    metric: Labels,
    values: Vec<(f64, String)>,
}

#[derive(Deserialize)]
struct RawVector {
    metric: Labels,
    value: (f64, String),
}

#[derive(Deserialize)]
struct RawPattern {
    pattern: String,
    #[serde(default)]
    samples: Vec<(f64, u64)>,
}

impl RawQuery {
    fn decode(self) -> Result<QueryResult, LokiError> {
        let de = |e: serde_json::Error| LokiError::Decode(e.to_string());
        let num = |v: &str| v.parse::<f64>().unwrap_or(f64::NAN);
        match self.result_type.as_str() {
            "streams" => {
                let raw: Vec<RawStream> = serde_json::from_value(self.result).map_err(de)?;
                let streams = raw
                    .into_iter()
                    .map(|s| {
                        let entries = s
                            .values
                            .into_iter()
                            .map(|(ns, line)| {
                                let ts = ns
                                    .parse::<i128>()
                                    .ok()
                                    .and_then(|n| Timestamp::from_nanosecond(n).ok())
                                    .ok_or_else(|| {
                                        LokiError::Decode(format!("bad timestamp {ns}"))
                                    })?;
                                Ok(Entry { ts, line })
                            })
                            .collect::<Result<_, LokiError>>()?;
                        Ok(Stream {
                            labels: s.stream,
                            entries,
                        })
                    })
                    .collect::<Result<_, LokiError>>()?;
                Ok(QueryResult::Streams(streams))
            }
            "matrix" => {
                let raw: Vec<RawMatrix> = serde_json::from_value(self.result).map_err(de)?;
                Ok(QueryResult::Samples(
                    raw.into_iter()
                        .map(|m| Sample {
                            labels: m.metric,
                            points: m.values.iter().map(|(t, v)| (*t, num(v))).collect(),
                        })
                        .collect(),
                ))
            }
            "vector" => {
                let raw: Vec<RawVector> = serde_json::from_value(self.result).map_err(de)?;
                Ok(QueryResult::Samples(
                    raw.into_iter()
                        .map(|v| Sample {
                            labels: v.metric,
                            points: vec![(v.value.0, num(&v.value.1))],
                        })
                        .collect(),
                ))
            }
            other => Err(LokiError::Decode(format!(
                "unsupported result type {other}"
            ))),
        }
    }
}
