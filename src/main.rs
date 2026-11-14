use anyhow::bail;
use clap::{Parser, Subcommand};

/// A read-only MCP server that lets Claude troubleshoot a cluster through Loki.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve MCP over stdin/stdout, for a local client and a port-forwarded Loki.
    Stdio,
    /// Serve MCP over Streamable HTTP at /mcp, behind a bearer token.
    Serve {
        #[arg(long, default_value = "0.0.0.0:8080")]
        listen: String,
    },
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        // The transports arrive with the server code; until then the binary
        // only proves the flake, CI and image pipeline end to end.
        Command::Stdio => bail!("stdio transport is not implemented yet"),
        Command::Serve { listen } => bail!("serve on {listen} is not implemented yet"),
    }
}
