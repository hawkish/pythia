//! The Loki client against a wiremock Loki: what goes over the wire, and how
//! each kind of failure comes back.

use jiff::Timestamp;
use pythia::loki::{Direction, Loki, LokiError, QueryResult};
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

#[tokio::test]
async fn ranges_are_sent_as_nanoseconds_and_streams_decode() {
    let loki = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/loki/api/v1/query_range"))
        .and(query_param("start", "1794654000000000000"))
        .and(query_param("end", "1794657600000000000"))
        .and(query_param("direction", "backward"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {
                "resultType": "streams",
                "result": [{
                    "stream": {"namespace": "argocd", "pod": "argocd-server-0"},
                    "values": [["1794657599000000001", "level=error msg=\"sync failed\""]]
                }],
                "stats": {"ignored": true}
            }
        })))
        .mount(&loki)
        .await;

    let client = Loki::new(&loki.uri(), None).unwrap();
    let result = client
        .query_range(
            r#"{namespace="argocd"}"#,
            range(),
            5,
            Direction::Backward,
            None,
        )
        .await
        .unwrap();
    let QueryResult::Streams(streams) = result else {
        panic!("expected streams");
    };
    assert_eq!(streams[0].labels["pod"], "argocd-server-0");
    assert_eq!(
        streams[0].entries[0].ts.as_nanosecond(),
        1_794_657_599_000_000_001
    );
}

#[tokio::test]
async fn a_logql_parse_error_comes_back_verbatim_for_the_model_to_fix() {
    let loki = MockServer::start().await;
    Mock::given(path("/loki/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(400).set_body_string(
            "parse error at line 1, col 13: syntax error: unexpected IDENTIFIER\n",
        ))
        .mount(&loki)
        .await;

    let client = Loki::new(&loki.uri(), None).unwrap();
    let err = client
        .query_range("{namespace=argocd}", range(), 5, Direction::Backward, None)
        .await
        .unwrap_err();
    assert!(matches!(err, LokiError::Rejected { .. }), "{err:?}");
    assert!(err.to_string().contains("unexpected IDENTIFIER"), "{err}");
}

#[tokio::test]
async fn a_disabled_optional_endpoint_says_which_setting_turns_it_on() {
    let loki = MockServer::start().await;
    Mock::given(path("/loki/api/v1/index/volume"))
        .respond_with(ResponseTemplate::new(404).set_body_string("404 page not found"))
        .mount(&loki)
        .await;

    let client = Loki::new(&loki.uri(), None).unwrap();
    let err = client
        .volume(r#"{namespace=~".+"}"#, range(), &[], 10)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("volume_enabled"), "{err}");
}

#[tokio::test]
async fn the_tenant_header_is_sent_only_when_configured() {
    let loki = MockServer::start().await;
    Mock::given(path("/loki/api/v1/labels"))
        .and(header("X-Scope-OrgID", "home"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status": "success", "data": ["app"]})),
        )
        .mount(&loki)
        .await;

    let with = Loki::new(&loki.uri(), Some("home".into())).unwrap();
    assert_eq!(with.labels(range()).await.unwrap(), vec!["app"]);
    // No matching mock without the header, so wiremock answers 404.
    let without = Loki::new(&loki.uri(), None).unwrap();
    assert!(without.labels(range()).await.is_err());
}

#[tokio::test]
async fn an_empty_list_without_data_decodes_as_empty() {
    // What Loki sends for a label no stream carries, like detected_level,
    // which lives in structured metadata rather than the index.
    let loki = MockServer::start().await;
    for p in [
        "/loki/api/v1/labels",
        "/loki/api/v1/label/detected_level/values",
        "/loki/api/v1/series",
    ] {
        Mock::given(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "success"})))
            .mount(&loki)
            .await;
    }
    let client = Loki::new(&loki.uri(), None).unwrap();
    assert!(client.labels(range()).await.unwrap().is_empty());
    assert!(client
        .label_values("detected_level", None, range())
        .await
        .unwrap()
        .is_empty());
    assert!(client
        .series("{app=\"x\"}", range())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_base_path_is_kept_when_joining_endpoints() {
    let loki = MockServer::start().await;
    Mock::given(path("/loki/loki/api/v1/labels"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status": "success", "data": []})),
        )
        .mount(&loki)
        .await;
    let client = Loki::new(&format!("{}/loki", loki.uri()), None).unwrap();
    assert!(client.labels(range()).await.is_ok());
}

#[test]
fn https_is_refused_up_front_since_the_binary_has_no_tls() {
    assert!(Loki::new("https://loki.example", None).is_err());
    assert!(Loki::new("not a url", None).is_err());
}

#[tokio::test]
async fn volume_groups_by_label_values_not_label_names() {
    let loki = MockServer::start().await;
    Mock::given(path("/loki/api/v1/index/volume"))
        .and(query_param("aggregateBy", "series"))
        .and(query_param("targetLabels", "namespace"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {"resultType": "vector", "result": [
                {"metric": {"namespace": "argocd"}, "value": [1794657600, "842618"]}
            ]}
        })))
        .mount(&loki)
        .await;
    let client = Loki::new(&loki.uri(), None).unwrap();
    let rows = client
        .volume(r#"{namespace=~".+"}"#, range(), &["namespace".into()], 10)
        .await
        .unwrap();
    assert_eq!(rows[0].labels["namespace"], "argocd");
    assert_eq!(rows[0].points[0].1, 842_618.0);
}
