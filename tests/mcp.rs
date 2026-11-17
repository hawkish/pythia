//! pythia end to end: a real Streamable HTTP server on a random port, an MCP
//! client speaking raw JSON-RPC, and a wiremock Loki behind it. This is the
//! path a remote MCP client takes, auth included.

use pythia::loki::Loki;
use pythia::prom::Prom;
use pythia::render::Budget;
use pythia::tools::Pythia;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "test-token";

async fn start(loki: &MockServer) -> String {
    start_with(loki, None).await
}

/// A pythia with the metric tools, when `prom` is given.
async fn start_with(loki: &MockServer, prom: Option<&MockServer>) -> String {
    let budget = Budget {
        max_lines: 500,
        max_bytes: 65_536,
    };
    let mut pythia = Pythia::new(Loki::new(&loki.uri(), None).unwrap(), budget);
    if let Some(prom) = prom {
        pythia = pythia.with_prometheus(Prom::new(&prom.uri(), None).unwrap());
    }
    let app = pythia::http::router(pythia, TOKEN.into(), CancellationToken::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The JSON-RPC message in a response, which rmcp sends as either plain JSON
/// or a one-event SSE stream depending on negotiation.
async fn message(resp: reqwest::Response) -> Value {
    let body = resp.text().await.unwrap();
    let json = body
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(&body);
    serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {body}"))
}

struct Client {
    http: reqwest::Client,
    url: String,
    session: Option<String>,
}

impl Client {
    async fn connect(base: &str) -> Client {
        let mut c = Client {
            http: reqwest::Client::new(),
            url: format!("{base}/mcp"),
            session: None,
        };
        let resp = c
            .post(json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}
                }
            }))
            .await;
        assert!(resp.status().is_success(), "initialize: {}", resp.status());
        c.session = resp
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_string());
        let init = message(resp).await;
        assert_eq!(init["result"]["serverInfo"]["name"], "pythia", "{init}");
        assert!(init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("service_name"));
        c.post(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        c
    }

    async fn post(&self, body: Value) -> reqwest::Response {
        let mut req = self
            .http
            .post(&self.url)
            .bearer_auth(TOKEN)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&body);
        if let Some(s) = &self.session {
            req = req.header("Mcp-Session-Id", s);
        }
        req.send().await.unwrap()
    }

    async fn call(&self, tool: &str, args: Value) -> Value {
        let resp = self
            .post(json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            }))
            .await;
        message(resp).await["result"].clone()
    }
}

#[tokio::test]
async fn requests_without_the_right_token_are_refused_but_the_probe_is_open() {
    let loki = MockServer::start().await;
    let base = start(&loki).await;
    let http = reqwest::Client::new();

    let none = http
        .post(format!("{base}/mcp"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(none.status(), 401);
    let wrong = http
        .post(format!("{base}/mcp"))
        .bearer_auth("nope")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    let health = http.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(health.status(), 200);
}

#[tokio::test]
async fn every_tool_is_listed_and_marked_read_only() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    let client = Client::connect(&start_with(&loki, Some(&prom)).await).await;
    let list = message(
        client
            .post(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}))
            .await,
    )
    .await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "context",
            "error_summary",
            "label_values",
            "labels",
            "metric_summary",
            "metrics_for",
            "patterns",
            "query_logs",
            "query_metric",
            "query_prometheus",
            "series",
            "volume"
        ]
    );
    for t in tools {
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{}", t["name"]);
    }
}

#[tokio::test]
async fn query_logs_renders_lines_and_a_bad_query_is_a_tool_error() {
    let loki = MockServer::start().await;
    Mock::given(path("/loki/api/v1/query_range"))
        .and(wiremock::matchers::query_param(
            "query",
            r#"{namespace="rabbitmq"}"#,
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {"resultType": "streams", "result": [{
                "stream": {"namespace": "rabbitmq", "pod": "rabbitmq-1"},
                "values": [["1794657599000000000", "connection closed: heartbeat timeout"]]
            }]}
        })))
        .mount(&loki)
        .await;
    Mock::given(path("/loki/api/v1/query_range"))
        .respond_with(
            ResponseTemplate::new(400).set_body_string("parse error: unexpected IDENTIFIER"),
        )
        .mount(&loki)
        .await;
    let client = Client::connect(&start(&loki).await).await;

    let ok = client
        .call("query_logs", json!({"query": r#"{namespace="rabbitmq"}"#}))
        .await;
    let text = ok["content"][0]["text"].as_str().unwrap();
    assert!(ok["isError"].is_null() || ok["isError"] == false, "{ok}");
    assert!(
        text.contains("heartbeat timeout") && text.contains("rabbitmq-1"),
        "{text}"
    );

    let bad = client
        .call("query_logs", json!({"query": "{namespace=rabbitmq}"}))
        .await;
    assert_eq!(bad["isError"], true, "{bad}");
    assert!(bad["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("unexpected IDENTIFIER"));
}

#[tokio::test]
async fn a_bad_duration_is_explained_before_loki_is_asked() {
    let loki = MockServer::start().await;
    let client = Client::connect(&start(&loki).await).await;
    let r = client.call("labels", json!({"since": "2 hours"})).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("30s, 15m, 2h"),
        "{r}"
    );
    assert!(loki.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn error_summary_refuses_the_removed_namespace_argument() {
    let loki = MockServer::start().await;
    let client = Client::connect(&start(&loki).await).await;
    let resp = client
        .post(json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "error_summary", "arguments": {"namespace": "monitoring"}}
        }))
        .await;
    let msg = message(resp).await;
    let text = msg.to_string();
    assert!(
        text.contains("unknown field `namespace`") && text.contains("selector"),
        "{msg}"
    );
    assert!(loki.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn every_tool_schema_is_in_the_subset_every_client_accepts() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    let client = Client::connect(&start_with(&loki, Some(&prom)).await).await;
    let list = message(
        client
            .post(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}))
            .await,
    )
    .await;
    for t in list["result"]["tools"].as_array().unwrap() {
        let found = pythia::schema::non_portable(&t["inputSchema"]);
        assert!(found.is_empty(), "{}: {found:?}", t["name"]);
    }
    let direction = &list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "query_logs")
        .unwrap()["inputSchema"]["properties"]["direction"];
    assert_eq!(direction["type"], "string", "{direction}");
    assert_eq!(
        direction["enum"],
        json!(["backward", "forward"]),
        "{direction}"
    );
}

#[tokio::test]
async fn arguments_the_way_weaker_models_send_them_still_work() {
    let loki = MockServer::start().await;
    Mock::given(path("/loki/api/v1/query_range"))
        .and(wiremock::matchers::query_param("limit", "5"))
        .and(wiremock::matchers::query_param("direction", "forward"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {"resultType": "streams", "result": []}
        })))
        .mount(&loki)
        .await;
    let client = Client::connect(&start(&loki).await).await;

    // A number as a string, and an enum value capitalised.
    let r = client
        .call(
            "query_logs",
            json!({"query": r#"{namespace="x"}"#, "limit": "5", "direction": "Forward"}),
        )
        .await;
    assert!(r["isError"].is_null() || r["isError"] == false, "{r}");

    // One selector where a list is expected: error_summary still runs it.
    let r = client
        .call(
            "error_summary",
            json!({"exclude": r#"{service_name="grafana"}"#}),
        )
        .await;
    assert!(r["isError"].is_null() || r["isError"] == false, "{r}");
    let asked = loki.received_requests().await.unwrap();
    assert!(
        asked
            .iter()
            .any(|q| q.url.query().unwrap_or_default().contains("grafana")),
        "exclude never reached Loki"
    );
}

#[tokio::test]
async fn the_instructions_are_also_a_prompt() {
    let loki = MockServer::start().await;
    let client = Client::connect(&start(&loki).await).await;
    let list = message(
        client
            .post(json!({"jsonrpc": "2.0", "id": 4, "method": "prompts/list"}))
            .await,
    )
    .await;
    assert_eq!(
        list["result"]["prompts"][0]["name"], "troubleshoot",
        "{list}"
    );
    let got = message(
        client
            .post(json!({
                "jsonrpc": "2.0", "id": 5, "method": "prompts/get",
                "params": {"name": "troubleshoot"}
            }))
            .await,
    )
    .await;
    let text = got["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("Start with error_summary"), "{got}");
}

// --- metric tools ------------------------------------------------------------

fn prom_ok(data: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"status": "success", "data": data}))
}

fn vector(result: Value) -> ResponseTemplate {
    prom_ok(json!({"resultType": "vector", "result": result}))
}

async fn tool_names(base: &str) -> Vec<String> {
    let client = Client::connect(base).await;
    let list = message(
        client
            .post(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}))
            .await,
    )
    .await;
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn the_metric_tools_exist_only_when_prometheus_is_configured() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    let without = tool_names(&start(&loki).await).await;
    let with = tool_names(&start_with(&loki, Some(&prom)).await).await;
    assert_eq!(without.len(), 9, "{without:?}");
    assert_eq!(with.len(), 12, "{with:?}");
    for name in ["metric_summary", "metrics_for", "query_prometheus"] {
        assert!(!without.contains(&name.to_string()), "{name}");
        assert!(with.contains(&name.to_string()), "{name}");
    }
}

#[tokio::test]
async fn the_instructions_mention_metrics_only_when_prometheus_is_configured() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    let instructions = |base: String| async move {
        let c = Client::connect(&base).await;
        let resp = c
            .post(json!({"jsonrpc": "2.0", "id": 4, "method": "prompts/get",
                         "params": {"name": "troubleshoot"}}))
            .await;
        message(resp).await.to_string()
    };
    assert!(!instructions(start(&loki).await)
        .await
        .contains("metrics_for"));
    assert!(instructions(start_with(&loki, Some(&prom)).await)
        .await
        .contains("metrics_for"));
}

#[tokio::test]
async fn metric_summary_reports_each_section_and_says_when_there_are_no_rules() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/alerts"))
        .respond_with(prom_ok(json!({"alerts": []})))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/rules"))
        .respond_with(prom_ok(json!({"groups": []})))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/targets"))
        .respond_with(prom_ok(json!({"activeTargets": [
            {"labels": {"job": "rabbitmq", "instance": "10.42.0.31:15692", "pod": "rabbitmq-1"},
             "scrapePool": "rabbitmq", "scrapeUrl": "http://10.42.0.31:15692/metrics",
             "health": "down", "lastError": "connection refused",
             "lastScrape": "2026-11-14T11:59:30Z"},
            {"labels": {"job": "argocd", "instance": "10.42.0.9:8082"},
             "scrapePool": "argocd", "scrapeUrl": "http://10.42.0.9:8082/metrics",
             "health": "up", "lastError": "", "lastScrape": "2026-11-14T11:59:40Z"}
        ]})))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/query"))
        .and(wiremock::matchers::query_param("query", "up"))
        .respond_with(vector(json!([])))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/query"))
        .and(wiremock::matchers::query_param(
            "query",
            "process_start_time_seconds > time() - 3600",
        ))
        .respond_with(vector(json!([{
            "metric": {"__name__": "process_start_time_seconds", "job": "rabbitmq", "pod": "rabbitmq-1"},
            "value": [1794657600, "1794657000"]
        }])))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/query"))
        .and(wiremock::matchers::query_param(
            "query",
            "changes(process_start_time_seconds[1h]) > 0",
        ))
        .respond_with(vector(json!([{
            "metric": {"job": "rabbitmq", "pod": "rabbitmq-1"},
            "value": [1794657600, "3"]
        }])))
        .mount(&prom)
        .await;
    // The "was down" query fails, and the other sections still render.
    Mock::given(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(503).set_body_string("overloaded"))
        .mount(&prom)
        .await;

    let base = start_with(&loki, Some(&prom)).await;
    let client = Client::connect(&base).await;
    let result = client.call("metric_summary", json!({})).await;
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("No alerting rules are loaded"), "{text}");
    assert!(
        text.contains(
            "pod=\"rabbitmq-1\"} down, last tried 2026-11-14T11:59:30Z: connection refused"
        ),
        "{text}"
    );
    assert!(!text.contains("argocd"), "{text}");
    assert!(
        text.contains("started 2026-11-14T11:50:00Z, 3 restarts in the window"),
        "{text}"
    );
    assert!(
        text.contains("unavailable: Prometheus returned 503"),
        "{text}"
    );
}

#[tokio::test]
async fn metric_summary_refuses_an_unknown_argument_and_a_bad_selector() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    let client = Client::connect(&start_with(&loki, Some(&prom)).await).await;
    let unknown = client
        .call("metric_summary", json!({"exclude": ["{job=\"x\"}"]}))
        .await;
    assert!(
        unknown.to_string().contains("unknown field `exclude`"),
        "{unknown}"
    );
    let bad = client
        .call("metric_summary", json!({"selector": "namespace=rabbitmq"}))
        .await;
    assert_eq!(bad["isError"], true, "{bad}");
    assert!(prom.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn metrics_for_drops_loki_only_labels_and_lists_metrics_health_first() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/labels"))
        .respond_with(prom_ok(json!([
            "__name__",
            "job",
            "namespace",
            "pod",
            "queue"
        ])))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/series"))
        .and(wiremock::matchers::query_param(
            "match[]",
            "{namespace=\"rabbitmq\", pod=\"rabbitmq-1\"}",
        ))
        .respond_with(prom_ok(json!([
            {"__name__": "rabbitmq_queue_messages", "namespace": "rabbitmq", "pod": "rabbitmq-1", "queue": "agenda"},
            {"__name__": "up", "namespace": "rabbitmq", "pod": "rabbitmq-1", "job": "rabbitmq"}
        ])))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/metadata"))
        .respond_with(prom_ok(json!({
            "rabbitmq_queue_messages": [{"type": "gauge", "help": "Sum of ready and unacknowledged messages", "unit": ""}]
        })))
        .mount(&prom)
        .await;

    let client = Client::connect(&start_with(&loki, Some(&prom)).await).await;
    let result = client
        .call(
            "metrics_for",
            json!({"selector": "{namespace=\"rabbitmq\", pod=\"rabbitmq-1\", container=\"rabbitmq\"}"}),
        )
        .await;
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Dropped labels Prometheus doesn't have: container."),
        "{text}"
    );
    assert!(
        text.find("up (untyped, 1 series)").unwrap()
            < text
                .find("rabbitmq_queue_messages (gauge, 1 series)")
                .unwrap(),
        "{text}"
    );
    assert!(text.contains("for sum by (...): job, queue."), "{text}");
}

#[tokio::test]
async fn metrics_for_with_only_loki_labels_says_which_labels_prometheus_has() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/labels"))
        .respond_with(prom_ok(json!(["__name__", "job", "namespace", "pod"])))
        .mount(&prom)
        .await;
    let client = Client::connect(&start_with(&loki, Some(&prom)).await).await;
    let result = client
        .call(
            "metrics_for",
            json!({"selector": "{service_name=\"grafana\"}"}),
        )
        .await;
    assert_eq!(result["isError"], true, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("none of the labels"), "{text}");
    assert!(text.contains("namespace, pod, job"), "{text}");
}

#[tokio::test]
async fn query_prometheus_passes_a_parse_error_back_and_summarises_a_matrix() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/query_range"))
        .and(wiremock::matchers::query_param("query", "rate(up[5m]"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "status": "error", "errorType": "bad_data",
            "error": "1:12: parse error: unclosed left parenthesis"
        })))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/query_range"))
        .and(wiremock::matchers::query_param("step", "30"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {"resultType": "matrix", "result": [{
                "metric": {"pod": "rabbitmq-1"},
                "values": (0..120).map(|i| json!([1794654000 + i * 30, (i as f64).to_string()])).collect::<Vec<_>>()
            }]},
            "infos": ["PromQL info: metric might not be a counter"]
        })))
        .mount(&prom)
        .await;

    let client = Client::connect(&start_with(&loki, Some(&prom)).await).await;
    let bad = client
        .call("query_prometheus", json!({"query": "rate(up[5m]"}))
        .await;
    assert_eq!(bad["isError"], true, "{bad}");
    assert!(
        bad.to_string().contains("unclosed left parenthesis"),
        "{bad}"
    );

    let ok = client
        .call(
            "query_prometheus",
            json!({"query": "rate(x[5m])", "since": "1h"}),
        )
        .await;
    let text = ok["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("Prometheus says: PromQL info"), "{text}");
    assert!(text.contains("rising min 0 max 119"), "{text}");
    assert!(text.len() < 600, "{} bytes: {text}", text.len());
}

#[tokio::test]
async fn metrics_for_sends_the_name_to_prometheus_as_a_case_insensitive_matcher() {
    let loki = MockServer::start().await;
    let prom = MockServer::start().await;
    Mock::given(path("/api/v1/labels"))
        .respond_with(prom_ok(json!(["__name__", "namespace", "pod"])))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/series"))
        .and(wiremock::matchers::query_param(
            "match[]",
            "{pod=\"rabbitmq-1\", __name__=~\"(?i).*Queue.*\"}",
        ))
        .respond_with(prom_ok(json!([
            {"__name__": "rabbitmq_queue_messages", "pod": "rabbitmq-1"}
        ])))
        .mount(&prom)
        .await;
    Mock::given(path("/api/v1/metadata"))
        .respond_with(prom_ok(json!({})))
        .mount(&prom)
        .await;

    let client = Client::connect(&start_with(&loki, Some(&prom)).await).await;
    let ok = client
        .call(
            "metrics_for",
            json!({"selector": "{pod=\"rabbitmq-1\"}", "name": "Queue"}),
        )
        .await;
    let text = ok["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("rabbitmq_queue_messages (untyped, 1 series)"),
        "{text}"
    );

    let bad = client
        .call(
            "metrics_for",
            json!({"selector": "{pod=\"rabbitmq-1\"}", "name": "queue.*"}),
        )
        .await;
    assert_eq!(bad["isError"], true, "{bad}");
}
