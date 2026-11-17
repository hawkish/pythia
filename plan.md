# pythia: an MCP server that lets Claude troubleshoot the home cluster through Loki

## Context

Every log from the home k3s cluster already reaches Loki: Alloy ships pod logs and each node's
systemd journal. The only way to read them today is Grafana Explore, which Claude can't use.
pythia is a read-only MCP server over Loki's HTTP API. Claude Code can then answer questions
like "why is rabbitmq-1 restarting" or "what failed in argocd in the last hour" itself.

Decisions already made:
- **Name:** `pythia`. The repo is private (`hawkish/pythia`) and the image is
  `ghcr.io/hawkish/pythia`.
- **Language and SDK:** Rust, using the official `rmcp` SDK.
- **Scope:** Loki only. Kubernetes tools can come in a later release.
- **Exposure:** NodePort `30310` with a bearer token, served at `http://192.168.1.10:30310/mcp`.
- **Rollout:** CI publishes the image. You bump the tag in cluster-platform by hand, and Argo CD
  syncs it.
- **Build and release:** copied from `~/git/tmux-legion`: a Nix flake, a `.envrc` with
  `use flake`, a Makefile that only has `build` and `notes`, and a CI workflow that releases when
  a `📦 release: vX.Y.Z` commit lands.

What exists today:
- **Loki:** single binary at `http://loki.monitoring.svc.cluster.local:3100`, with
  `auth_enabled: false`, so no `X-Scope-OrgID` header is needed (`cluster-platform/values/loki.yaml`).
- **Labels** (`cluster-platform/values/alloy.yaml`):
  - Pod logs: `namespace`, `pod`, `container`, `node` and `app`.
  - Journal: `job="systemd-journal"`, `unit`, `level` and `node`.
- **Argo CD:** an app-of-apps over the public `hawkish/cluster-platform` repo, in `apps/`.
  Secrets come from sops through oneshot services in `~/git/nix/modules/nixos/opt/k3s.nix`.
- **Nodes:** `nixos` (server) and `nixos2` (agent), both `x86_64-linux`, so the image is built
  for x86_64 only.
- **NodePorts in use:** 30080/30443 (Argo CD), 30300 (Grafana), and 30082/30672/30692
  (RabbitMQ). 30310 is free.

On approval, the first step is to create `~/git/pythia`, run
`gh repo create hawkish/pythia --private --source .`, and commit this plan as `plan.md`.

## 1. Repo scaffold (copied from tmux-legion)

| File | Source | Changes |
| --- | --- | --- |
| `flake.nix` | `tmux-legion/flake.nix` | Drop the tmux plugin, overlay and `outputHashes`. Use a fileset filter (`Cargo.toml`, `Cargo.lock`, `src`, `tests`). Add `packages.image`, but only on `x86_64-linux` and `aarch64-linux`. The dev shell gets `cargo rustc rust-analyzer clippy rustfmt gnumake gh kubectl`. |
| `.envrc`, `.gitignore` | verbatim | |
| `Makefile` | `tmux-legion/Makefile` | Same `build` and `notes` targets, plus `image` (`nix build .#image`). The release procedure comment stays the same. |
| `.github/workflows/ci.yml` | `tmux-legion/.github/workflows/ci.yml` | Same branch (`main`), `paths-ignore`, gate, notes check, tag and publish steps. Additions are in §4. |
| `.github/release-notes/template.md` | new | "Deploy" section: bump `newTag` in cluster-platform. "Connect" section: the `claude mcp add` line from §5. |
| `Cargo.toml` | new | Version `0.1.0`, edition 2021, `[profile.release] strip = true, lto = true`. No license file while the repo is private. |
| `README.md` | new | Rationale-first: what each tool is for, the configuration, and how to run it locally and in the cluster. |

**Why the image is built with Nix, not a Dockerfile:**
- `pkgs.dockerTools.buildLayeredImage` reuses the flake's `default` package. The image then
  contains exactly the binary that CI tested.
- A Dockerfile would compile a second time with a different toolchain.
- Contents: the binary only (no `cacert`, since there's no TLS). `User = "65534"`, `Entrypoint = [ "pythia" "serve" ]`, and
  it exposes port 8080.

## 2. Server code

**Dependencies:**

| Crate | Notes |
| --- | --- |
| `rmcp` | Pinned to exactly `=3.9.0` (it ships a minor release about weekly). Features: `server`, `macros`, `transport-io`, `transport-streamable-http-server`. |
| `tokio` | |
| `axum` | |
| `reqwest` | `default-features = false`, with `json` and `query`, and **no TLS**: every rustls backend in 0.13 pulls in aws-lc-sys (cmake and clang in the sandbox), and Loki is plain HTTP in-cluster. An `https://` `LOKI_URL` is rejected at startup. |
| `serde`, `serde_json`, `schemars` | `schemars` generates the tool input schemas. |
| `clap` (derive) | |
| `jiff` | Parses `since: "2h"` and RFC 3339 timestamps. |
| `tracing`, `tracing-subscriber` | Writes to stderr only. stdout carries the protocol in stdio mode, and a stray print breaks it. |
| `anyhow`, `thiserror` | |
| `wiremock` | Dev dependency only. |

**Layout:**
- `src/main.rs`: clap subcommands `stdio` and `serve`.
- `src/config.rs`: the environment variables below.
- `src/loki.rs`: a thin typed client around Loki's HTTP API.
- `src/tools.rs`: the `#[tool_router]` implementation.
- `src/render.rs`: output compaction and size caps.
- `src/http.rs`: the axum router and bearer auth.

**Configuration** (environment variables):

| Variable | Default | Notes |
| --- | --- | --- |
| `LOKI_URL` | `http://loki.monitoring.svc.cluster.local:3100` | |
| `LOKI_ORG_ID` | unset | Optional. Sent as `X-Scope-OrgID` when set. |
| `PYTHIA_TOKEN` | none | Required by `serve`. The server refuses to start without it, so a missing secret can't silently expose logs. |
| `PYTHIA_MAX_LINES` | 500 | Hard cap on lines per response. |
| `PYTHIA_MAX_BYTES` | 64 KiB | Hard cap on bytes per response. |

**Tools.** All of them are read-only, and each time range defaults to the last hour:

| Tool | Loki endpoint | Purpose |
| --- | --- | --- |
| `labels` | `/loki/api/v1/labels` | Discover what can be filtered on |
| `label_values` | `/loki/api/v1/label/{name}/values` | E.g. every `namespace`, or every `unit` |
| `series` | `/loki/api/v1/series` | Which streams match a selector |
| `query_logs` | `/loki/api/v1/query_range` | LogQL log query. Default limit 100. Returns a `next_end` cursor for paging back in time. |
| `query_metric` | `/loki/api/v1/query_range` (matrix) | `rate()`, `count_over_time()` and similar, with a `step` |
| `context` | 2× `query_range` | N lines before and after a timestamp in one stream: "what happened right before this error" |
| `volume` | `/loki/api/v1/index/volume` | Which namespaces or apps are noisiest |
| `patterns` | `/loki/api/v1/patterns` | Groups lines into patterns, e.g. "this error template, 4k times" |
| `error_summary` | `query_range` (metric) | Troubleshooting entry point: error counts per `namespace` and `app`, plus journal entries with `level=~"err|crit|alert|emerg"`, over `since` |

**Output (`render.rs`):**
- Labels are printed once per stream, not on every line.
- Each line is cut to 2,000 characters. Responses stop at the line and byte caps and say so,
  with the cursor to continue from.
- Without this, one `{namespace="argocd"}` query can fill Claude's context.

**Server instructions** (the MCP `instructions` field):
- They describe this cluster's label set and give four starter selectors, the ones from the
  cluster-platform README.
- Claude then writes valid LogQL on its first try instead of guessing at labels.

**Errors:** Loki's 400 response body, which carries the LogQL parse error, is passed back as the
tool error text, so Claude can fix its query.

**Transports:**
- `pythia stdio`: for local development. Point it at a port-forward with
  `kubectl -n monitoring port-forward svc/loki 3100`.
- `pythia serve --listen 0.0.0.0:8080`:
  - Streamable HTTP via `StreamableHttpService`, mounted at `/mcp`.
  - A middleware layer checks the bearer token using a constant-time compare.
  - `/healthz` is unauthenticated, for the kubelet probes.
  - Legacy session mode is enabled so Claude Code clients on the older protocol also work. Check
    the `with_legacy_session_mode` semantics in the rmcp source, since the docs look inverted.

## 3. Tests

- **Loki client and tools:** `tests/` runs against a `wiremock` Loki with recorded `query_range`,
  `labels` and `volume` responses. Cases:
  - Caps and truncation, including the cursor.
  - Label de-duplication.
  - Relative time parsing.
  - Passing a 400 parse error through.
- **HTTP:** `401` without a token, `401` with a wrong token, and `200` for `/healthz` with no
  token.
- **Lint:** `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`, as in
  tmux-legion's CI.

## 4. CI additions to the copied workflow

- **`build` job:** also runs `nix build .#image`, so a broken image fails the PR rather than the
  release.
- **`release` job:**
  - Adds `permissions: packages: write`, and installs Nix the same way as `build`.
  - **Push image** runs before **Tag**:
    1. `nix build .#image`.
    2. Skip if `skopeo inspect docker://ghcr.io/hawkish/pythia:$TAG` already succeeds. That keeps
       the `workflow_dispatch` re-run idempotent, like the existing steps.
    3. Otherwise run
       `skopeo copy docker-archive:result docker://ghcr.io/hawkish/pythia:$TAG --dest-creds "$GITHUB_ACTOR:$GH_TOKEN"`.
  - No `latest` tag. Rollout is an explicit tag bump, so a moving tag would only hide which
    version is running.
- **Package visibility:** the GHCR package inherits the repo's private visibility. The cluster
  therefore needs pull credentials (§5).

## 5. Cluster wiring

**`~/git/nix`, in `modules/nixos/opt/k3s.nix` (server host only):**
- New sops secrets in `secrets/nixos/secrets.json`:
  - `pythia_token`: generate it with `openssl rand -hex 32`.
  - `ghcr_pull_token`: a classic PAT with `read:packages` only. You create it by hand on GitHub.
- A new oneshot, `pythia-secrets.service`, with `restartUnits` on both secrets. It follows the
  `grafana-admin-password` pattern:
  1. Create the `monitoring` namespace up front.
  2. `kubectl create secret generic pythia-token` and
     `kubectl create secret docker-registry ghcr-pull --docker-server=ghcr.io`, each through
     `--dry-run=client -o yaml | kubectl apply -f -`.
- **zsh:** export `PYTHIA_TOKEN` from sops, the same way as `RABBITMQ_AGENDA_PASSWORD`. Also
  check how to get the token onto the Mac where Claude Code runs.

**`~/git/cluster-platform`:**
- `apps/pythia.yaml`: a single-source `Application`.
  - Source: this repo, `path: pythia`.
  - Namespace `monitoring`, next to Loki.
  - Automated sync with prune and self-heal.
- `pythia/kustomization.yaml`:
  - `images: [{name: ghcr.io/hawkish/pythia, newTag: v0.1.0}]`. A release rollout is a one-line
    edit here.
- `pythia/deployment.yaml`:
  - One replica, with `imagePullSecrets: ghcr-pull`.
  - `LOKI_URL` set, and `PYTHIA_TOKEN` taken from `secretKeyRef: pythia-token`.
  - `/healthz` for both probes.
  - `runAsNonRoot` and `readOnlyRootFilesystem`.
  - Small requests and limits (e.g. 32Mi/64Mi, 50m).
- `pythia/service.yaml`: NodePort `30310` → 8080.
- `values/loki.yaml`:
  - `limits_config.volume_enabled: true`, for the `volume` tool.
  - `pattern_ingester.enabled: true`, for the `patterns` tool.
  - If either stays off, pythia reports that endpoint as unavailable instead of failing.
- `README.md`: a table row and a short "pythia" section.
- The `nix` repo's CLAUDE.md and README NodePort lists get 30310.

**Connect Claude Code:**

```
claude mcp add --transport http pythia http://192.168.1.10:30310/mcp --header "Authorization: Bearer ${PYTHIA_TOKEN}"
```

## 6. First release

1. Run `make notes`, write the notes, and commit `📦 release: v0.1.0`. CI pushes
   `ghcr.io/hawkish/pythia:v0.1.0`, then tags and publishes the release.
2. Rebuild `nixos` so the secrets exist.
3. Push cluster-platform with `newTag: v0.1.0`. Argo CD syncs within about 3 minutes.

Commits use gitmoji and conventional commits, with rationale bodies.

## Verification

1. **Local:** `nix build`, `nix build .#image` and `cargo test` all pass inside `nix develop`.
2. **Against real Loki, in stdio mode:**
   1. Start a port-forward: `kubectl -n monitoring port-forward svc/loki 3100`.
   2. Register the server:
      `claude mcp add pythia-dev -e LOKI_URL=http://localhost:3100 -- ./target/debug/pythia stdio`.
   3. Ask Claude to list the namespaces.
   4. Run `{namespace="rabbitmq"}` through `query_logs` and confirm the caps and the cursor.
   5. Run `error_summary` for `since: "24h"`.
3. **CI:** a PR runs the build and image jobs. The release commit produces the tag, the GitHub
   release and the GHCR image. `skopeo inspect` confirms the image exists.
4. **Cluster:**
   1. Argo CD shows `pythia` as Synced and Healthy.
   2. `curl http://192.168.1.10:30310/healthz` returns 200.
   3. `curl -X POST http://192.168.1.10:30310/mcp` without a token returns 401.
5. **End to end:**
   1. `claude mcp list` shows `pythia` connected.
   2. Ask "what errored in the argocd namespace in the last hour, and what happened just before
      it?". This should use `error_summary`, then `query_logs`, then `context`.

---

# Part 2: Prometheus metrics

## Context

pythia finds what's broken in the logs. Its next question is usually "and what did the service
do at the same time?". Today the model has to switch to mcp-grafana, which passes Prometheus
through with no compaction and no link to the streams pythia just flagged. This part adds a
small, optional Prometheus backend. It follows the same rules as the Loki side: assume no
labels, compact everything for a context window, and never cut a result without saying so.

Decisions already made:
- **Optional.** Prometheus is used only when `PROMETHEUS_URL` is set. Without it, pythia
  registers no metric tools and works exactly as it does in v0.4.x.
- **Not a passthrough.** pythia doesn't copy mcp-grafana's Prometheus tools one for one. Each
  new tool has to do something that a raw API call doesn't.
- **At most three new tools,** for 12 in total. Weaker models choose tools worse as the list
  grows.
- **Read-only,** like everything else. Only `GET` and `POST` calls to the query APIs.

What exists today, checked against the home cluster on 2026-11-17:
- **Prometheus:** the community `prometheus` chart, as one server at
  `http://prometheus-server.monitoring.svc` (port 80), with a 30 s scrape interval and 15 days
  of retention (`cluster-platform/values/prometheus.yaml`).
- **Targets:** `prometheus` (1), `rabbitmq` (3) and `argocd` (5). That's all of them.
- **Not installed:** Alertmanager, kube-state-metrics, node-exporter and cAdvisor. There are no
  rule groups (`/api/v1/rules` returns 0), so `ALERTS` and `/api/v1/alerts` are always empty.
  Pod restarts, memory and CPU aren't available as Kubernetes metrics.
- **Present on every target:** `up` and `process_start_time_seconds`. The second gives restart
  detection with no kube-state-metrics, through `changes(process_start_time_seconds[w])`.
- **Shared labels:** Loki has `app`, `container`, `instance`, `job`, `level`, `namespace`,
  `node`, `pod`, `service_name` and `unit`. Prometheus has `namespace`, `pod`, `node` and
  `app` from the relabel rules, plus `job` and `instance`. So a Loki stream's
  `{namespace, pod}` is a valid Prometheus selector, but `container`, `service_name` and
  `unit` aren't.

The design must not depend on what this cluster happens to lack or have. Alerts are used when
rules exist, and kube-state-metrics names are an extra when those series exist. Neither one is
required.

## 1. Configuration

| Variable | Default | Notes |
| --- | --- | --- |
| `PROMETHEUS_URL` | Not set | For example `http://prometheus-server.monitoring.svc`. Must be `http://`, for the same no-TLS reason as `LOKI_URL`. When it isn't set, the metric tools aren't registered |
| `PROMETHEUS_ORG_ID` | Not set | Sent as `X-Scope-OrgID`, for Mimir or Cortex |

`PYTHIA_MAX_LINES` and `PYTHIA_MAX_BYTES` apply to metric output too, with "lines" counted as
series.

Startup checks `/-/ready` the same way it checks Loki, and logs a warning instead of failing.
That way, a Prometheus that's down doesn't take the log tools down with it.

## 2. Code

- `src/prom.rs`: a typed client for `/api/v1/query`, `/api/v1/query_range`, `/api/v1/series`,
  `/api/v1/labels`, `/api/v1/label/{name}/values`, `/api/v1/metadata`, `/api/v1/targets` and
  `/api/v1/alerts`. It reuses `Sample` from `loki.rs`, since both APIs return the same vector
  and matrix shapes. If sharing it makes `loki.rs` awkward, move the shared types into
  `src/series.rs`.
- `src/tools.rs`: `Pythia` gets `prom: Option<Prom>`. rmcp's `#[tool_router]` builds the router
  at compile time, so the metric tools go in a second `#[tool_router(router = metric_router)]`
  impl block. `new()` merges that router in only when `prom` is `Some`. Check that rmcp 3.9's
  `ToolRouter` supports `+` or `merge`. If it doesn't, register the tools anyway and have them
  return "Prometheus isn't configured: set PROMETHEUS_URL" as a tool error.
- `src/render.rs`: a new `series_summary()` (§3.2). `render::samples` keeps its instant-vector
  table.
- `INSTRUCTIONS` and the `troubleshoot` prompt each get one paragraph for when metrics are
  configured, and say nothing about metrics when they aren't.

## 3. Tools

### 3.1 `metric_summary`: the counterpart to `error_summary`

Start here for metrics. With no arguments, it covers every target. `selector` (for example
`{namespace="rabbitmq"}`) narrows it. It answers "is anything unhealthy right now, or was it
over `since`?" and reports, in this order:

1. **Firing and pending alerts,** from `/api/v1/alerts`, with labels and `activeAt`. If there
   are no rule groups, it says so in one line instead of printing an empty section, so the
   model doesn't read "no alerts" as "all healthy".
2. **Targets that are down,** from `/api/v1/targets?state=active`, filtered to
   `health != "up"`, with `lastError` and `lastScrape`. This is the one place Prometheus says
   *why* it can't see a service.
3. **Restarts:** `changes(process_start_time_seconds{selector}[w]) > 0`, ranked, with each
   series' labels. It needs no kube-state-metrics. When
   `kube_pod_container_status_restarts_total` exists, which pythia learns from one
   `/api/v1/series` call, it adds `increase(...[w]) > 0` from that metric too.
4. **Flapping targets:** `changes(up{selector}[w]) > 0`, so a target that's up now but dropped
   out during the window still shows.

Each section is capped at 25 rows and prints shared labels once, as `error_summary` does. A
section whose query fails reports `unavailable: <error>` and the others still render.

Arguments: `since`, `selector` and `exclude`, with the same meaning and coercions as in
`error_summary`.

### 3.2 `query_prometheus`: PromQL with compacted output

A PromQL query, run as a range query by default or as an instant query with `instant: true`.
What it adds over a passthrough is how it renders a matrix:

- **Per series,** one line: its own labels, then `min`, `max`, `mean`, `last`, the time of the
  max, and a trend (`rising`, `falling`, `flat` or `spiky`, from comparing the first and last
  quarters and the stddev).
- **An 8-cell sparkline** of Unicode block characters (`▁▂▃▄▅▆▇█`) scaled per series, so the
  model can see a step or a spike without reading 120 points.
- **`points: true`** prints the raw points under each series, for when the shape matters.
  The byte cap still applies.
- **Series are sorted by `max`,** largest first, because "which one spiked" is nearly always the
  question. Output stops at `PYTHIA_MAX_LINES` series and says how many it left out, with a
  hint to aggregate with `sum by (...)` or `topk`.
- **Step:** if `step` isn't given, it's chosen so the window has about 120 points, but never less
  than 30 s, which is the scrape interval. Prometheus refuses more than 11,000 points per series,
  so pythia picks a step before Prometheus can return an error for that.
- **Errors:** Prometheus's `error` and `errorType` come back as the tool error, as Loki's do,
  so the model can fix its PromQL.

`series_summary()` replaces how `render::samples` renders a matrix, so Loki's `query_metric` gets
the same compaction for free. That's a behaviour change in an existing tool, so it goes in the
release notes.

### 3.3 `metrics_for`: from a log stream to its metrics

Takes a selector, typically labels that `error_summary` printed, and lists what Prometheus has
about it:

1. pythia drops the matchers whose label names Prometheus doesn't have (`/api/v1/labels`), such
   as `container`, `service_name` or `unit`, and says which ones it dropped. If none are left,
   it says so rather than matching everything.
2. `/api/v1/series?match[]=<selector>` over the window, grouped by `__name__`, with the series
   count per metric.
3. `/api/v1/metadata` for the type and help text of each metric name, cut to one line.
4. Sorted with `up`, `process_*` and the metrics with the most series first, and capped like
   `labels`.

The model then picks two or three metrics for `query_prometheus` instead of guessing names.
This keeps pythia label-agnostic: it never assumes `container_memory_working_set_bytes`
exists.

`label_values` for Prometheus isn't a separate tool. `metrics_for` with a broad selector covers
discovery, and `query_prometheus` with `count by (label) (...)` covers the rest.

### 3.4 Later: correlation inside `error_summary`

When Prometheus is configured, each stream in `error_summary` could get one extra line with
restarts and `up` changes for the same `{namespace, pod}` over the same window. This is
deliberately not in the first release:
- It turns one Loki call into one Loki call plus N Prometheus calls, or one batched `or` query.
- Whether it helps or just adds noise should be decided after using §3.1 to §3.3 on real
  incidents.

## 4. Tests

- **`tests/prom.rs`** runs against a wiremock Prometheus with recorded responses, for:
  - `metric_summary`: no rule groups, one target down, a restart through
    `process_start_time_seconds`, and one section failing while the others render.
  - `query_prometheus`: a 400 parse error passed through, the series cap and its hint, and the
    auto-step for 1 h, 24 h and 15 d windows.
  - `metrics_for`: dropping a Loki-only label, and every matcher dropped.
- **Unit tests** for `series_summary()`: the trend for a rising, a flat and a single-spike series,
  the sparkline on constant and `NaN` input, and a series with one point.
- **`tests/mcp.rs`:** with `PROMETHEUS_URL` unset, `tools/list` returns exactly the nine current
  tools. With it set, it returns twelve.

## 5. README and positioning

- The description and opening line become "logs from Loki, and metrics from Prometheus if you
  have it". The Loki-first framing stays, since that's where pythia does most of its work.
- The tools table gets the three tools under a "With Prometheus" subheading.
- The Run it table gets `PROMETHEUS_URL` and `PROMETHEUS_ORG_ID`. The Argo CD Deployment example
  gets one commented-out `env` entry.
- The comparison table: rerun the same questions against both servers on the home cluster, and
  add rows from the results instead of from expectations. Candidates:
  - "What restarted in the last 24 h?" `metric_summary` against mcp-grafana's
    `query_prometheus`.
  - The size of a 24 h range query over `rabbitmq_queue_messages`, compacted against raw.
  - "Which metrics exist for `rabbitmq-1`?" `metrics_for` against `list_prometheus_metric_names`
    and `list_prometheus_label_values`.
  - The Scope row changes to "Loki, and optionally Prometheus, in 12 tools".
- The "Use both" closing changes: mcp-grafana is still the tool for dashboards, alert rule
  management, Tempo, OnCall and incidents.

## 6. Release

- **v0.5.0:** §1 to §3.3. A minor bump, because tools are added and `query_metric`'s matrix
  output changes.
- **Cluster:** add `PROMETHEUS_URL=http://prometheus-server.monitoring.svc` to
  `cluster-platform/pythia/deployment.yaml` in the same commit as the `newTag` bump. Nothing else
  changes: Prometheus has no auth inside the cluster, and pythia needs no new RBAC.
- **v0.6.0, maybe:** §3.4, if real incidents show it's worth it.

## Verification

1. **Local:** `make test`, `cargo clippy --all-targets -- -D warnings` and `nix flake check`
   all pass.
2. **stdio against the real cluster:**
   1. Port-forward both backends: `kubectl -n monitoring port-forward svc/loki 3100` and
      `kubectl -n monitoring port-forward svc/prometheus-server 9090:80`.
   2. Register the server with both `LOKI_URL` and `PROMETHEUS_URL`.
   3. `metric_summary` with `since: "24h"` reports "no alert rules configured", no targets down,
      and any restarts of `rabbitmq` and `argocd`.
   4. `metrics_for {namespace="rabbitmq", pod="rabbitmq-1", container="rabbitmq"}` drops
      `container` and lists the `rabbitmq_*` metrics.
   5. `query_prometheus` over 24 h of `rabbitmq_queue_messages` stays well under 64 KiB, with
      one line per queue.
3. **Without Prometheus:** with `PROMETHEUS_URL` unset, the client lists nine tools, and
   `INSTRUCTIONS` doesn't mention metrics.
4. **End to end:** ask "rabbitmq-1 is logging errors: did it restart, and what did its queues do
   at the time?". This should use `error_summary`, then `metrics_for`, then `query_prometheus`,
   possibly with `context` in between.
