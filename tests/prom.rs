//! The Prometheus client against a wiremock Prometheus: what goes over the
//! wire, and how each kind of failure comes back.

use std::time::Duration;

use jiff::Timestamp;
use pythia::prom::{Prom, PromError};
use pythia::time::Range;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn range() -> Range {
    Range {
        start: "2026-11-14T11:00:00Z".parse::<Timestamp>().unwrap(),
        end: "2026-11-14T12:00:00Z".parse::<Timestamp>().unwrap(),
    }
}

fn ok(data: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"status": "success", "data": data}))
}

#[tokio::test]
async fn ranges_are_sent_as_seconds_and_a_matrix_decodes_with_its_warnings() {
    let prom = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .and(query_param("start", "1794654000.000"))
        .and(query_param("end", "1794657600.000"))
        .and(query_param("step", "30"))
        .and(query_param("query", "rate(up[5m])"))
        .and(query_param("timeout", "25s"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {
                "resultType": "matrix",
                "result": [{
                    "metric": {"job": "rabbitmq", "pod": "rabbitmq-1"},
                    "values": [[1794654000, "1"], [1794654030, "NaN"]]
                }]
            },
            "warnings": ["PromQL warning: something odd"],
            "infos": ["PromQL info: metric might not be a counter"]
        })))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let answer = client
        .query_range("rate(up[5m])", range(), Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(answer.samples.len(), 1);
    assert_eq!(answer.samples[0].labels["pod"], "rabbitmq-1");
    assert_eq!(answer.samples[0].points[0], (1794654000.0, 1.0));
    assert!(answer.samples[0].points[1].1.is_nan());
    assert_eq!(
        answer.notes,
        [
            "PromQL warning: something odd",
            "PromQL info: metric might not be a counter"
        ]
    );
}

#[tokio::test]
async fn a_promql_parse_error_comes_back_verbatim_for_the_model_to_fix() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "status": "error",
            "errorType": "bad_data",
            "error": "invalid parameter \"query\": 1:6: parse error: unexpected identifier \"by\""
        })))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let err = client
        .query("sum(x) by by (job)", range().end)
        .await
        .unwrap_err();
    assert!(matches!(err, PromError::Rejected { .. }), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("bad_data"), "{text}");
    assert!(text.contains("unexpected identifier \"by\""), "{text}");
}

#[tokio::test]
async fn a_query_prometheus_cannot_execute_is_also_the_callers_to_fix() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "status": "error",
            "errorType": "execution",
            "error": "vector cannot contain metrics with the same labelset"
        })))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let err = client.query("rate({job=~\".+\"}[5m])", range().end).await;
    assert!(
        matches!(err, Err(PromError::Rejected { ref kind, .. }) if kind == "execution"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_proxy_error_page_is_reported_as_a_server_error_with_its_body() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>Bad Gateway</html>\n"))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let err = client.query("up", range().end).await.unwrap_err();
    assert!(matches!(err, PromError::Server { .. }), "{err:?}");
    assert!(err.to_string().contains("Bad Gateway"), "{err}");
}

#[tokio::test]
async fn a_vector_counts_native_histograms_instead_of_failing_on_them() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/query"))
        .respond_with(ok(json!({
            "resultType": "vector",
            "result": [
                {"metric": {"__name__": "up", "job": "argocd"}, "value": [1794657600, "1"]},
                {"metric": {"__name__": "rpc_duration"}, "histogram": [1794657600, {"count": "4"}]}
            ]
        })))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let answer = client.query("{job=~\".+\"}", range().end).await.unwrap();
    assert_eq!(answer.samples.len(), 1);
    assert_eq!(answer.samples[0].labels["job"], "argocd");
    assert_eq!(answer.histograms, 1);
}

#[tokio::test]
async fn a_scalar_becomes_one_unlabelled_point() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/query"))
        .respond_with(ok(
            json!({"resultType": "scalar", "result": [1794657600, "42"]}),
        ))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let answer = client
        .query("scalar(count(up))", range().end)
        .await
        .unwrap();
    assert_eq!(answer.samples.len(), 1);
    assert!(answer.samples[0].labels.is_empty());
    assert_eq!(answer.samples[0].points, [(1794657600.0, 42.0)]);
}

#[tokio::test]
async fn targets_keep_health_and_last_error_and_treat_year_one_as_never() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/targets"))
        .and(query_param("state", "active"))
        .respond_with(ok(json!({
            "activeTargets": [
                {
                    "labels": {"job": "rabbitmq", "pod": "rabbitmq-1"},
                    "scrapePool": "rabbitmq",
                    "scrapeUrl": "http://10.42.0.17:15692/metrics",
                    "health": "down",
                    "lastError": "Get \"http://10.42.0.17:15692/metrics\": connection refused",
                    "lastScrape": "2026-11-14T11:59:45.123Z",
                    "discoveredLabels": {"ignored": "yes"}
                },
                {
                    "labels": {"job": "argocd"},
                    "scrapePool": "argocd",
                    "scrapeUrl": "http://10.42.0.9:8082/metrics",
                    "health": "unknown",
                    "lastError": "",
                    "lastScrape": "0001-01-01T00:00:00Z"
                }
            ],
            "droppedTargets": []
        })))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let targets = client.targets().await.unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].health, "down");
    assert!(targets[0].last_error.contains("connection refused"));
    assert!(targets[0].last_scrape.is_some());
    assert_eq!(targets[1].last_scrape, None);
}

#[tokio::test]
async fn alerts_decode_and_rules_are_counted_across_groups() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/alerts"))
        .respond_with(ok(json!({
            "alerts": [{
                "labels": {"alertname": "RabbitDown", "severity": "page"},
                "annotations": {"summary": "rabbitmq-1 is down"},
                "state": "firing",
                "activeAt": "2026-11-14T11:30:00Z",
                "value": "0e+00"
            }]
        })))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/rules"))
        .and(query_param("type", "alert"))
        .respond_with(ok(json!({
            "groups": [
                {"name": "a", "rules": [{"name": "x"}, {"name": "y"}]},
                {"name": "b", "rules": [{"name": "z"}]}
            ]
        })))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let alerts = client.alerts().await.unwrap();
    assert_eq!(alerts[0].labels["alertname"], "RabbitDown");
    assert_eq!(alerts[0].state, "firing");
    assert!(alerts[0].active_at.is_some());
    assert_eq!(client.alert_rule_count().await.unwrap(), 3);
}

#[tokio::test]
async fn no_rule_groups_counts_as_zero_rules() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/rules"))
        .respond_with(ok(json!({"groups": []})))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    assert_eq!(client.alert_rule_count().await.unwrap(), 0);
}

#[tokio::test]
async fn an_endpoint_a_compatible_server_lacks_is_unavailable_not_rejected() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/targets"))
        .respond_with(ResponseTemplate::new(404).set_body_string("404 page not found"))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let err = client.targets().await.unwrap_err();
    assert!(
        matches!(
            err,
            PromError::Unavailable {
                endpoint: "targets"
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn metadata_keeps_the_first_entry_per_metric() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/metadata"))
        .and(query_param("limit_per_metric", "1"))
        .respond_with(ok(json!({
            "process_start_time_seconds": [
                {"type": "gauge", "help": "Start time of the process since unix epoch in seconds.", "unit": ""}
            ],
            "rabbitmq_queue_messages": [
                {"type": "gauge", "help": "Sum of ready and unacknowledged messages", "unit": ""},
                {"type": "unknown", "help": "a second, disagreeing target", "unit": ""}
            ],
            "empty": []
        })))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let meta = client.metadata(None).await.unwrap();
    assert_eq!(meta.len(), 2);
    assert_eq!(meta["rabbitmq_queue_messages"].kind, "gauge");
    assert_eq!(meta["process_start_time_seconds"].kind, "gauge");
}

#[tokio::test]
async fn series_sends_every_matcher_and_returns_label_sets_with_names() {
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/series"))
        .and(query_param("match[]", "{namespace=\"rabbitmq\",pod=\"rabbitmq-1\"}"))
        .and(query_param("limit", "1000"))
        .respond_with(ok(json!([
            {"__name__": "up", "namespace": "rabbitmq", "pod": "rabbitmq-1"},
            {"__name__": "rabbitmq_queue_messages", "namespace": "rabbitmq", "pod": "rabbitmq-1", "queue": "agenda"}
        ])))
        .mount(&prom)
        .await;

    let client = Prom::new(&prom.uri(), None).unwrap();
    let series = client
        .series(
            &["{namespace=\"rabbitmq\",pod=\"rabbitmq-1\"}".to_string()],
            range(),
            Some(1000),
        )
        .await
        .unwrap();
    assert_eq!(series.len(), 2);
    assert_eq!(series[1]["__name__"], "rabbitmq_queue_messages");
}

#[tokio::test]
async fn a_path_prefix_is_kept_and_the_org_id_is_sent() {
    let prom = MockServer::start().await;
    Mock::given(path("/prometheus/api/v1/labels"))
        .and(header("X-Scope-OrgID", "home"))
        .respond_with(ok(json!(["__name__", "job", "namespace"])))
        .mount(&prom)
        .await;

    let url = format!("{}/prometheus", prom.uri());
    let client = Prom::new(&url, Some("home".into())).unwrap();
    let labels = client.labels(&[], range()).await.unwrap();
    assert_eq!(labels, ["__name__", "job", "namespace"]);
}

#[test]
fn an_https_url_is_refused_at_startup() {
    let err = Prom::new("https://prometheus.example", None)
        .err()
        .expect("https must be refused");
    assert!(err.to_string().contains("PROMETHEUS_URL"), "{err}");
}
