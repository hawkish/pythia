//! pythia end to end: a real Streamable HTTP server on a random port, an MCP
//! client speaking raw JSON-RPC, and a wiremock Loki behind it. This is the
//! path a remote MCP client takes, auth included.

use pythia::loki::Loki;
use pythia::render::Budget;
use pythia::tools::Pythia;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "test-token";

async fn start(loki: &MockServer) -> String {
    let budget = Budget {
        max_lines: 500,
        max_bytes: 65_536,
    };
    let pythia = Pythia::new(Loki::new(&loki.uri(), None).unwrap(), budget);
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
    let client = Client::connect(&start(&loki).await).await;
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
            "patterns",
            "query_logs",
            "query_metric",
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
    let client = Client::connect(&start(&loki).await).await;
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
