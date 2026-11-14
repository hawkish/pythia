# pythia

A read-only [MCP](https://modelcontextprotocol.io) server that lets Claude troubleshoot the home
k3s cluster through Loki. Alloy already ships every pod log and each node's systemd journal into
Loki, but the only way to read them is Grafana Explore, which Claude can't use. pythia puts
Loki's query API behind MCP tools, so Claude Code can answer "why is rabbitmq-1 restarting"
itself.

It's a single Rust binary, built on the official [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk)
SDK. [plan.md](plan.md) has the full design.

> **Status:** the server is complete and tested against a mock Loki. It isn't deployed yet;
> the cluster wiring is §5 of the plan.

## Tools

Every tool is read-only. Time ranges default to the last hour and take either `since` (`30m`,
`6h`, `2d`) or RFC 3339 `start`/`end`.

| Tool | Use it to |
| --- | --- |
| `error_summary` | Start here: error-like lines per namespace and app, journal entries at `err` or worse per node and unit, and the newest error lines |
| `query_logs` | Run a LogQL log query. Pages with a cursor when the result is capped |
| `context` | See the lines just before and after one line in its stream: what led up to an error |
| `query_metric` | Run `rate()`, `count_over_time()` or `sum by (...)` over time |
| `patterns` | Group a stream's lines into recurring templates with counts |
| `volume` | Find which streams or label values are noisiest |
| `labels`, `label_values`, `series` | Discover what exists to filter on |

Results are compacted for a context window rather than passed through as Loki's JSON. Labels
shared by every stream are printed once, each stream gets a handle like `s1`, and lines come out
in time order. A result stops at 500 lines or 64 KiB and says so, with the cursor to continue.
A silently cut result would read as "that's everything".

Errors from Loki come back as tool errors, not protocol errors. For a bad query, that means
Claude sees Loki's LogQL parse error and can fix the query itself.

The server's MCP instructions describe this cluster's label set, the one Alloy's relabel rules
produce. Without them, Claude's first queries would guess at labels like `job` or
`container_name` and come back empty.

## Run it

Two transports, for two places:

- **`pythia stdio`** — for development. The client starts the binary, and Loki is reached through
  a port-forward, so nothing needs deploying to try a change:

  ```bash
  kubectl -n monitoring port-forward svc/loki 3100
  claude mcp add pythia-dev -e LOKI_URL=http://localhost:3100 -- ~/git/pythia/target/debug/pythia stdio
  ```

- **`pythia serve`** — what the cluster runs. Streamable HTTP at `/mcp` on port 8080, behind a
  bearer token, because logs routinely contain secrets and the NodePort is reachable from the
  whole LAN. It refuses to start without `PYTHIA_TOKEN`, so a missing Secret can't open the
  logs up silently. `/healthz` needs no token, so a rotated token can't put the kubelet into a
  restart loop.

### Configuration

| Variable | Default | Notes |
| --- | --- | --- |
| `LOKI_URL` | `http://loki.monitoring.svc.cluster.local:3100` | Must be `http://`. The binary has no TLS, because reqwest's rustls backends need aws-lc-sys, which needs cmake and clang in the Nix sandbox, and Loki is plain HTTP inside the cluster anyway |
| `LOKI_ORG_ID` | unset | Sent as `X-Scope-OrgID`, for a multi-tenant Loki |
| `PYTHIA_TOKEN` | none | Required by `serve` |
| `PYTHIA_MAX_LINES` | `500` | Lines or series per result |
| `PYTHIA_MAX_BYTES` | `65536` | About 16k tokens: enough to read an incident, with room left to reason |
| `RUST_LOG` | `pythia=info,rmcp=warn` | Logs go to stderr only, since stdout carries the protocol in stdio mode |

`volume` and `patterns` need features that are off by default in Loki: `limits_config.volume_enabled`
and `pattern_ingester.enabled`. Without them, those two tools report which setting to turn on,
and the other tools are unaffected.

## Develop

`direnv allow` (or `nix develop`) gives you cargo, clippy, rustfmt, rust-analyzer, kubectl and gh.

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
nix flake check       # the binary, tests, clippy and rustfmt, as CI runs them
nix build .#image     # the OCI image, Linux only
```

CI runs `nix flake check` and builds the image on every push and PR. Run `nix flake check`
before pushing when you change dependencies: the flake builds from `Cargo.lock` in a sandbox, so
it catches what a warm local `cargo build` doesn't.

## Release

CI publishes; nothing is tagged by hand. Bump the version in `Cargo.toml`, refresh `Cargo.lock`,
run `make notes` and rewrite them into prose, then commit the lot as `📦 release: vX.Y.Z` and push.
Once the build is green, the release job pushes `ghcr.io/hawkish/pythia:vX.Y.Z`, then tags and
publishes the GitHub release. The image goes first: a tag without an image would be a release
nobody can deploy.

A release doesn't roll out by itself. The cluster runs whatever `newTag` pins in
`cluster-platform/pythia/kustomization.yaml`, so deploying is a one-line commit there — which
keeps "what's running" answerable from git, where a moving `latest` tag would hide it.

The GHCR package is private, like the repo, so the cluster pulls with a `read:packages` token
(`ghcr-pull` Secret, reconciled from sops by the `nix` repo).
