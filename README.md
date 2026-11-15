# pythia

<img src="assets/pythia-logo-greek.png" alt="Pythia: a Delphic tripod with an amber flame, framed by laurel branches" width="480">

pythia gives Claude Code read-only access to the logs in any cluster where Alloy ships logs into
Loki. It's an [MCP](https://modelcontextprotocol.io) server that puts Loki's query API behind nine
tools, so Claude can answer "why is rabbitmq-1 restarting?" without you pasting logs from Grafana.

pythia doesn't need to know how your cluster labels its logs. It reads streams as they appear in
Loki and ranks them by errors. Each stream's own labels then tell Claude which pod, container,
node, or systemd unit is in trouble. It's a single Rust binary built on the official
[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) SDK. For the original design, see
[plan.md](plan.md).

pythia needs Loki 3.0 or later, with service-name and log-level detection on. Both are on by
default. Loki adds a `service_name` label to every stream and a `detected_level` to every line, and
pythia relies on both to find errors without assuming any labels of its own.

## Connect Claude Code

Deploy pythia in your cluster with `pythia serve` (see [Run it](#run-it)), expose its port, and
add it once for your user. Replace the address with your own:

```bash
claude mcp add --transport http --scope user pythia http://192.168.1.10:30310/mcp \
  --header 'Authorization: Bearer ${PYTHIA_TOKEN}'
```

The single quotes keep `${PYTHIA_TOKEN}` literal in `~/.claude.json`. Claude Code expands it from
the environment at startup, so after you rotate the token, you only need a new shell.

Then ask Claude about the cluster. It starts with `error_summary` and narrows from there.

## Tools

Every tool is read-only. Time ranges default to the last hour. To change one, pass `since`
(`30m`, `6h`, `2d`) or RFC 3339 `start` and `end`.

| Tool | Use it to |
| --- | --- |
| `error_summary` | Start here. Ranks every stream by error lines, with each stream's full labels, and shows the newest error lines. Narrow it with `selector`, and drop known noise with `exclude` |
| `query_logs` | Run a LogQL log query, with a cursor to page through capped results |
| `context` | See the lines just before and after one line in its stream, such as what led up to an error |
| `query_metric` | Run `rate()`, `count_over_time()`, or `sum by (...)` over time |
| `patterns` | Group a stream's lines into recurring templates, with counts |
| `volume` | Find the noisiest streams or label values |
| `labels`, `label_values`, `series` | Find what exists to filter on |

pythia compacts each result for a context window instead of passing Loki's JSON through. It prints
labels that every stream shares once, gives each stream a handle like `s1`, and sorts lines by
time. A result stops at 500 lines or 64 KiB and ends with a cursor to continue. It never cuts
silently, because a truncated result would read as "that's everything."

Loki's errors come back as tool errors, not protocol errors. When a query is bad, Claude sees
Loki's LogQL parse error and can fix the query itself.

`error_summary` counts a line as an error when it contains a word like "error", "panic", or "fail",
or when Loki's `detected_level` rates it error or worse. The second test catches lines like a
journal entry at priority `err` that never use the word. By default, it covers every stream,
through `{service_name=~".+"}`. Pass `selector`, like `{namespace="rabbitmq"}`, to look at fewer
streams. Pass `exclude`, a list of selectors like `["{service_name=\"grafana\"}"]`, to leave out
streams you know are noise. `error_summary` also ignores Loki's logs of the queries it runs. Loki
logs every query, filter text included, so without this, any search for errors would find itself.

The server's MCP instructions name no cluster's labels. Claude takes its selectors from the labels
`error_summary` prints, or asks `labels` and `label_values`. That way, it doesn't guess at names
like `job` or `container_name` that might not exist.

`volume` and `patterns` need Loki features that are off by default: `limits_config.volume_enabled`
and `pattern_ingester.enabled`. Until they're on, those two tools say which setting to turn on.
The other tools work either way.

## Run it

`pythia serve` is what you deploy in the cluster. It serves Streamable HTTP at `/mcp` on port 8080, behind
a bearer token, because logs often contain secrets and the port is usually reachable from a whole network. It
won't start without `PYTHIA_TOKEN`, so a missing Secret can't expose the logs. Expose port 8080
however suits your cluster. The home cluster uses NodePort 30310. `/healthz` needs no
token, so rotating the token can't send the kubelet into a restart loop.

`pythia stdio` is for development. Claude Code starts the binary, and the binary reaches Loki
through a port-forward, so you can try a change without deploying it:

```bash
kubectl -n monitoring port-forward svc/loki 3100
claude mcp add pythia-dev -e LOKI_URL=http://localhost:3100 -- ~/git/pythia/target/debug/pythia stdio
```

Configure either mode with these environment variables:

| Variable | Default | Notes |
| --- | --- | --- |
| `LOKI_URL` | `http://loki.monitoring.svc.cluster.local:3100` | Must be `http://`. The binary has no TLS: reqwest's rustls backends need aws-lc-sys, which needs cmake and clang in the Nix sandbox, and Loki is plain HTTP inside the cluster anyway |
| `LOKI_ORG_ID` | Not set | Sent as `X-Scope-OrgID`, for a multi-tenant Loki |
| `PYTHIA_TOKEN` | None | Required by `serve` |
| `PYTHIA_MAX_LINES` | `500` | Lines or series per result |
| `PYTHIA_MAX_BYTES` | `65536` | About 16,000 tokens: enough to read an incident, with room left to reason |
| `RUST_LOG` | `pythia=info,rmcp=warn` | Logs go to stderr only, because stdout carries the protocol in stdio mode |

## Develop

Run `direnv allow` (or `nix develop`) to get cargo, clippy, rustfmt, rust-analyzer, kubectl, and
gh.

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
nix flake check       # the binary, tests, clippy and rustfmt, as CI runs them
nix build .#image     # the OCI image, Linux only
```

CI runs `nix flake check` and builds the image on every push and pull request. When you change
dependencies, run `nix flake check` before you push. The flake builds from `Cargo.lock` in a
sandbox, so it catches problems a warm local `cargo build` misses.

## Release

CI publishes releases. Don't tag by hand. Instead:

1. Bump the version in `Cargo.toml`, and refresh `Cargo.lock`.
2. Run `make notes`, and rewrite the scaffolded notes into prose.
3. Commit everything as `📦 release: vX.Y.Z`, and push.

Once the build is green, the release job pushes `ghcr.io/hawkish/pythia:vX.Y.Z`, then tags and
publishes the GitHub release. The image goes first, because a tag without an image is a release
nobody can deploy.

A release doesn't roll out by itself. The home cluster runs the image that `newTag` pins in
`cluster-platform/pythia/kustomization.yaml`, so you deploy with a one-line commit there. That
keeps what's running answerable from git, which a moving `latest` tag would hide.

The GHCR package is private, like the repo. The cluster pulls it with a `read:packages` token in
the `ghcr-pull` Secret, which the `nix` repo reconciles from sops.
