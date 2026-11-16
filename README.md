# pythia

<img src="assets/pythia-logo-greek.png" alt="Pythia: a Delphic tripod with an amber flame, framed by laurel branches" width="480">

**pythia** gives your AI agent read-only access to the logs in any cluster where Alloy ships logs into
Loki. It's an [MCP](https://modelcontextprotocol.io) server that puts Loki's query API behind nine
tools, so the agent can answer "why is rabbitmq-1 restarting?" without you pasting logs from
Grafana. It works with any MCP client and any model that can call tools: Claude Code, opencode,
Codex, VS Code, and others.

**pythia** doesn't need to know how your cluster labels its logs. It reads streams as they appear in
Loki and ranks them by errors. Each stream's own labels then tell the model which pod, container,
node, or systemd unit is in trouble. It's a single Rust binary built on the official
[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) SDK. For the original design, see
[plan.md](plan.md).

**pythia** needs Loki 3.0 or later, with service-name and log-level detection on. Both are on by
default. Loki adds a `service_name` label to every stream and a `detected_level` to every line, and
**pythia** relies on both to find errors without assuming any labels of its own.

## Connect a client

Deploy **pythia** in your cluster (see [Install with Argo CD](#install-with-argo-cd)), and expose its port.
Every client then needs the same two things: the URL of the Streamable HTTP endpoint, like
`http://192.168.1.10:30310/mcp`, and an `Authorization: Bearer <token>` header. Replace the address
with your own in the examples that follow, and keep the token in the `PYTHIA_TOKEN` environment
variable rather than in a config file.

**Claude Code.** Add **pythia** once for your user:

```bash
claude mcp add --transport http --scope user pythia http://192.168.1.10:30310/mcp \
  --header 'Authorization: Bearer ${PYTHIA_TOKEN}'
```

The single quotes keep `${PYTHIA_TOKEN}` literal in `~/.claude.json`. Claude Code expands it from
the environment at startup, so after you rotate the token, you only need a new shell.

**opencode.** In `~/.config/opencode/opencode.json`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "pythia": {
      "type": "remote",
      "url": "http://192.168.1.10:30310/mcp",
      "headers": { "Authorization": "Bearer {env:PYTHIA_TOKEN}" }
    }
  }
}
```

**Codex CLI.** In `~/.codex/config.toml`:

```toml
[mcp_servers.pythia]
url = "http://192.168.1.10:30310/mcp"
bearer_token_env_var = "PYTHIA_TOKEN"
```

**VS Code and GitHub Copilot.** In `.vscode/mcp.json`, which prompts for the token once and stores
it encrypted:

```json
{
  "inputs": [
    { "type": "promptString", "id": "pythia-token", "description": "pythia token", "password": true }
  ],
  "servers": {
    "pythia": {
      "type": "http",
      "url": "http://192.168.1.10:30310/mcp",
      "headers": { "Authorization": "Bearer ${input:pythia-token}" }
    }
  }
}
```

**Clients that can't send a header.** Bridge to stdio with
[`mcp-remote`](https://www.npmjs.com/package/mcp-remote), which adds the header for them:

```bash
npx -y mcp-remote http://192.168.1.10:30310/mcp --allow-http \
  --header "Authorization: Bearer ${PYTHIA_TOKEN}"
```

Or run `pythia stdio` on your machine against a port-forwarded Loki (see [Run it](#run-it)).

Then ask about the cluster. The model starts with `error_summary` and narrows from there. Not
every client shows the model the same things, so **pythia** gives that advice three ways: in its MCP
instructions, in the tool descriptions, and as a `troubleshoot` prompt.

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

**pythia** compacts each result for a context window instead of passing Loki's JSON through. It prints
labels that every stream shares once, gives each stream a handle like `s1`, and sorts lines by
time. A result stops at 500 lines or 64 KiB and ends with a cursor to continue. It never cuts
silently, because a truncated result would read as "that's everything."

Loki's errors come back as tool errors, not protocol errors. When a query is bad, the model sees
Loki's LogQL parse error and can fix the query itself.

Tool schemas use only the JSON Schema that every model API accepts: plain `type`, `properties`,
`items`, `enum`, and `required`, with no `$ref`, `oneOf`, nullable type lists, or custom formats.
**pythia** also forgives the mistakes weaker models make most: a number sent as a string (`"50"`), one
selector where a list is expected, or `"Forward"` for `forward`.

`error_summary` counts a line as an error when it contains a word like "error", "panic", or "fail",
or when Loki's `detected_level` rates it error or worse. The second test catches lines like a
journal entry at priority `err` that never use the word. By default, it covers every stream,
through `{service_name=~".+"}`. Pass `selector`, like `{namespace="rabbitmq"}`, to look at fewer
streams. Pass `exclude`, a list of selectors like `["{service_name=\"grafana\"}"]`, to leave out
streams you know are noise. `error_summary` also ignores Loki's logs of the queries it runs. Loki
logs every query, filter text included, so without this, any search for errors would find itself.

The server's MCP instructions name no cluster's labels. The model takes its selectors from the labels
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
token, so rotating the token can't send the kubelet into a restart loop. To deploy it, see
[Install with Argo CD](#install-with-argo-cd).

`pythia stdio` is for development. Your MCP client starts the binary, and the binary reaches Loki
through a port-forward, so you can try a change without deploying it:

```bash
kubectl -n monitoring port-forward svc/loki 3100
claude mcp add pythia-dev -e LOKI_URL=http://localhost:3100 -- ~/git/pythia/target/debug/pythia stdio
```

In opencode, the same server is a `local` entry:

```json
"pythia-dev": {
  "type": "local",
  "command": ["/path/to/pythia/target/debug/pythia", "stdio"],
  "environment": { "LOKI_URL": "http://localhost:3100" }
}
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

## Install with Argo CD

The manifests that install **pythia** live in the
[cluster-platform](https://github.com/hawkish/cluster-platform) repo, the Argo CD app of apps for
the home cluster. That repo decides what runs in the cluster, and this one only produces images.

| File in cluster-platform | What it does |
| --- | --- |
| `apps/pythia.yaml` | Defines the Argo CD `Application`, which syncs `pythia/` from `main` into `monitoring` with automated sync, prune, and self-heal |
| `pythia/deployment.yaml` | Runs `pythia serve --listen 0.0.0.0:8080` as a non-root user with a read-only root filesystem, sets `LOKI_URL`, and reads `PYTHIA_TOKEN` from the `pythia-token` Secret |
| `pythia/service.yaml` | Exposes port 8080 on NodePort 30310, so clients on the LAN connect to `http://192.168.1.10:30310/mcp` |
| `pythia/kustomization.yaml` | Pins the image tag in `newTag`, which you change to roll out a release |

The root `Application` that points Argo CD at cluster-platform's `apps/` directory lives in the
`nix` repo (`modules/nixos/opt/k3s.nix`), along with Argo CD itself.

### Install in a new cluster

In the home cluster, skip step 1. The `nix` repo's `pythia-secrets.service` creates both Secrets
from sops, and overwrites any you create.

1. Create the two Secrets the Deployment needs, in the `monitoring` namespace, next to Loki. Argo CD
   doesn't manage them, so no token ends up in git:

   ```bash
   kubectl -n monitoring create secret generic pythia-token \
     --from-literal=token="$(openssl rand -hex 32)"
   kubectl -n monitoring create secret docker-registry ghcr-pull \
     --docker-server=ghcr.io --docker-username=<github-user> \
     --docker-password=<token-with-read:packages>
   ```

2. Copy `apps/pythia.yaml` and the `pythia/` directory into your own app-of-apps repo. In
   `apps/pythia.yaml`, set `repoURL` to that repo. In `pythia/deployment.yaml`, set `LOKI_URL` to
   your Loki's address. In `pythia/service.yaml`, change the NodePort, or replace the Service with
   whatever exposes ports in your cluster.

3. Commit and push. Argo CD picks up the new `Application` on its next poll, within three minutes,
   and syncs it.

4. Check that the pod is ready and that the endpoint answers:

   ```bash
   kubectl -n monitoring get pods -l app.kubernetes.io/name=pythia
   curl http://<node-ip>:<node-port>/healthz
   ```

   A pod stuck in `CreateContainerConfigError` is missing the `pythia-token` Secret. One stuck in
   `ImagePullBackOff` is missing `ghcr-pull`, or its token can't read packages.

Then [connect a client](#connect-a-client).

### Upgrade

Set `newTag` in `pythia/kustomization.yaml` to a released tag, like `v0.4.1`. Then commit and
push. Argo CD rolls out the new image, and nothing else changes in the cluster.
[Release](#release) describes how CI publishes a tag.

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
`cluster-platform/pythia/kustomization.yaml`, so you deploy with a one-line commit there (see
[Upgrade](#upgrade)). That
keeps what's running answerable from git, which a moving `latest` tag would hide.

The GHCR package is private, like the repo. The cluster pulls it with a `read:packages` token in
the `ghcr-pull` Secret, which the `nix` repo reconciles from sops.
