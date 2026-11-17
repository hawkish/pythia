use anyhow::{bail, Context};
use clap::{Args, Parser, Subcommand};
use rmcp::ServiceExt;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use pythia::loki::Loki;
use pythia::prom::Prom;
use pythia::render::Budget;
use pythia::tools::Pythia;

/// A read-only MCP server that lets any MCP client troubleshoot a cluster through Loki.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(flatten)]
    loki: LokiArgs,
    #[command(flatten)]
    prom: PromArgs,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct LokiArgs {
    /// Loki's base URL. The default is the in-cluster service, which is what
    /// the Deployment runs; for stdio, point it at a port-forward.
    #[arg(
        long,
        env = "LOKI_URL",
        default_value = "http://loki.monitoring.svc.cluster.local:3100"
    )]
    loki_url: String,
    /// Tenant for a multi-tenant Loki, sent as X-Scope-OrgID.
    #[arg(long, env = "LOKI_ORG_ID")]
    org_id: Option<String>,
    /// Hard cap on log lines (or series) in one tool result.
    #[arg(long, env = "PYTHIA_MAX_LINES", default_value_t = 500)]
    max_lines: usize,
    /// Hard cap on bytes in one tool result. 64 KiB is about 16k tokens:
    /// enough to read an incident, small enough to leave room to reason.
    #[arg(long, env = "PYTHIA_MAX_BYTES", default_value_t = 65_536)]
    max_bytes: usize,
}

#[derive(Args)]
struct PromArgs {
    /// Prometheus's base URL, like http://prometheus-server.monitoring.svc.
    /// Optional: without it, pythia has no metric tools and reads logs only.
    #[arg(long, env = "PROMETHEUS_URL")]
    prometheus_url: Option<String>,
    /// Tenant for a multi-tenant Mimir or Cortex, sent as X-Scope-OrgID.
    #[arg(long, env = "PROMETHEUS_ORG_ID")]
    prometheus_org_id: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve MCP over stdin/stdout, for a local client and a port-forwarded Loki.
    Stdio,
    /// Serve MCP over Streamable HTTP at /mcp, behind a bearer token.
    Serve {
        #[arg(long, default_value = "0.0.0.0:8080")]
        listen: String,
        /// The bearer token clients must send. Required: without it the logs
        /// would be open to anything that can reach the port.
        #[arg(long, env = "PYTHIA_TOKEN", hide_env_values = true)]
        token: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // stderr only: in stdio mode stdout *is* the protocol, and one stray
    // log line there corrupts the stream.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "pythia=info,rmcp=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    let loki = Loki::new(&cli.loki.loki_url, cli.loki.org_id)?;
    let budget = Budget {
        max_lines: cli.loki.max_lines,
        max_bytes: cli.loki.max_bytes,
    };
    // An empty PROMETHEUS_URL, as a Deployment's blank env value gives,
    // means "not configured", not "invalid URL".
    let prom = match cli.prom.prometheus_url.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(url) => Some(Prom::new(url, cli.prom.prometheus_org_id)?),
    };
    let mut pythia = Pythia::new(loki.clone(), budget);
    if let Some(prom) = &prom {
        pythia = pythia.with_prometheus(prom.clone());
    }
    let prom_url = prom.as_ref().map(|p| p.base_url().to_string());

    match cli.command {
        Command::Stdio => {
            tracing::info!(loki = %loki.base_url(), prometheus = ?prom_url, "serving MCP on stdio");
            pythia
                .serve(rmcp::transport::stdio())
                .await?
                .waiting()
                .await?;
        }
        Command::Serve { listen, token } => {
            let token = match token {
                Some(t) if !t.trim().is_empty() => t.trim().to_string(),
                _ => bail!("PYTHIA_TOKEN is not set: refusing to serve logs without a token"),
            };
            if !loki.ready().await {
                // Not fatal: Loki restarting shouldn't crash-loop pythia too.
                tracing::warn!(loki = %loki.base_url(), "Loki is not ready yet; tools will fail until it is");
            }
            if let Some(prom) = &prom {
                if !prom.ready().await {
                    // Not fatal either: the log tools don't need Prometheus.
                    tracing::warn!(prometheus = %prom.base_url(), "Prometheus is not ready yet; metric tools will fail until it is");
                }
            }
            let shutdown = CancellationToken::new();
            let app = pythia::http::router(pythia, token, shutdown.clone());
            let listener = tokio::net::TcpListener::bind(&listen)
                .await
                .with_context(|| format!("binding {listen}"))?;
            tracing::info!(%listen, loki = %loki.base_url(), prometheus = ?prom_url, "serving MCP at /mcp");
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    terminate().await;
                    shutdown.cancel();
                })
                .await?;
        }
    }
    Ok(())
}

/// The kubelet stops a pod with SIGTERM, not Ctrl-C; waiting on both lets
/// open SSE streams close cleanly instead of being killed mid-response.
async fn terminate() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("installing a SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}
