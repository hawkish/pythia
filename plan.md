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
