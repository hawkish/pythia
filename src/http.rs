//! `pythia serve`: Streamable HTTP at /mcp behind a bearer token, plus an
//! unauthenticated /healthz for the kubelet.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio_util::sync::CancellationToken;

use crate::tools::Pythia;

pub fn router(pythia: Pythia, token: String, shutdown: CancellationToken) -> Router {
    let config = StreamableHttpServerConfig::default()
        // rmcp only accepts loopback Host headers by default, a DNS-rebinding
        // guard for servers on a laptop. Here every request arrives as
        // 192.168.1.10:30310 or a pod IP, and the bearer token is what keeps
        // a rebinding page out: a browser can't attach it.
        .disable_allowed_hosts()
        // Still on for the legacy protocol, so an MCP client that hasn't
        // moved to 2026-07-28 gets its Mcp-Session-Id; newer clients are
        // served statelessly whatever this says.
        .with_legacy_session_mode(true)
        .with_cancellation_token(shutdown);
    let mcp = StreamableHttpService::new(
        move || Ok(pythia.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let token: Arc<[u8]> = token.into_bytes().into();
    Router::new()
        .nest_service("/mcp", mcp)
        .route_layer(middleware::from_fn_with_state(token, require_token))
        // After route_layer, so the probe never needs the token: a kubelet
        // restarting pythia over a rotated secret would be a loop.
        .route("/healthz", get(|| async { "ok" }))
}

async fn require_token(State(token): State<Arc<[u8]>>, req: Request, next: Next) -> Response {
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match presented {
        Some(p) if constant_time_eq(p.as_bytes(), &token) => next.run(req).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "missing or wrong bearer token\n",
        )
            .into_response(),
    }
}

/// Compares in time independent of where the first difference is, so the
/// token can't be recovered byte by byte from response timings. The length
/// still leaks, which says nothing about a random 64-hex-digit token.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    #[test]
    fn token_comparison_needs_every_byte_and_the_length() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"", b"x"));
    }
}
