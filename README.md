# pythia

<img src="assets/pythia-logo-greek.png" alt="Pythia: a Delphic tripod with an amber flame, framed by laurel branches" width="480">

**pythia** gives your AI agent read-only access to the logs in any cluster where Alloy ships logs into
Loki. It's an [MCP](https://modelcontextprotocol.io) server that puts Loki's query API behind nine
tools, so the agent can answer "why is rabbitmq-1 restarting?" without you pasting logs from
Grafana. It works with any MCP client and any model that can call tools: Claude Code, opencode,
Codex, VS Code, and others.

If the cluster also runs Prometheus, point **pythia** at it and you get three more tools. The agent
can then check whether rabbitmq-1 restarted and what its queues did at the time, in the same
conversation.

**pythia** doesn't need to know how your cluster labels its logs. It reads streams as they appear in
Loki and ranks them by errors. Each stream's own labels then tell the model which pod, container,
node, or systemd unit is in trouble. It's a single Rust binary built on the official
[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) SDK.

**pythia** needs Loki 3.0 or later, with service-name and log-level detection on. Both are on by
default. Loki adds a `service_name` label to every stream and a `detected_level` to every line, and
**pythia** relies on both to find errors without assuming any labels of its own. The metric tools
work with anything that serves the Prometheus HTTP API, such as Prometheus, Mimir, or Thanos, and
need no exporters beyond what your targets already expose.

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

With `PROMETHEUS_URL` set, **pythia** adds three metric tools. Without it, clients see only the nine
log tools, and the instructions don't mention metrics.

| Tool | Use it to |
| --- | --- |
| `metric_summary` | Start here for metrics. Lists firing alerts, targets Prometheus can't scrape with the scrape error, processes that started or restarted in the window, and targets that went down and came back. Narrow it with `selector` |
| `metrics_for` | Go from a log stream to its metrics. Pass the labels `error_summary` printed, and get the metrics Prometheus has for the same pod, with type, series count, and help text. Narrow a long list with `name`, like `"queue"` |
| `query_prometheus` | Run PromQL over a range, or at one instant with `instant: true` |

**pythia** compacts each result for a context window instead of passing Loki's JSON through. It prints
labels that every stream shares once, gives each stream a handle like `s1`, and sorts lines by
time. A result stops at 500 lines or 64 KiB and ends with a cursor to continue. It never cuts
silently, because a truncated result would read as "that's everything."

Metric results get the same treatment. `query_metric` and `query_prometheus` print each series as
one line instead of every point, sorted by peak:

```
{app="argocd-server", pod="argo-cd-argocd-server-7f5d8688ff-7v42k"} █▄▃▁ falling min 132739072 max 143360000 at 2026-11-17T17:40:00Z mean 137113600 last 132739072
```

The sparkline has up to eight cells on a time axis that every series in the result shares, and
`·` marks a cell with no data. The trend is one of `flat`, `rising`, `falling`, `swinging`,
`spiky`, or `steady`, and a range under 2% of the mean counts as `flat`. Pass `points: true` when
you need the raw values.

Loki's and Prometheus's errors come back as tool errors, not protocol errors. When a query is bad,
the model sees the LogQL or PromQL parse error and can fix the query itself.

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

`metric_summary` finds restarts through `process_start_time_seconds`, which the process collectors
in the Go, Java, Python, and Erlang client libraries export by default. It doesn't need
kube-state-metrics or cAdvisor, so it works on a Prometheus that scrapes only your apps. When
Prometheus has no alerting rules, `metric_summary` says so. An empty list of alerts would otherwise
read as "all healthy." Unlike `error_summary`, it takes no `exclude`: PromQL can't subtract one
selector from another cleanly, and metrics have far less noise than logs.

`metrics_for` drops the labels that only Loki has, like `container`, `service_name`, or `unit`, and
says which ones it dropped. That way a selector copied from `error_summary` works against
Prometheus as it is. It lists the app's own metrics before the runtime families every target
exports, like `erlang_vm_*` or `go_*`, which get one line each. For one RabbitMQ pod, that puts
`rabbitmq_queue_messages` around line 110 instead of 189. `name: "queue"` cuts the same
list to 39 metrics.

## Compare with mcp-grafana

[mcp-grafana](https://github.com/grafana/mcp-grafana) also reaches Loki and Prometheus, through
Grafana's data source proxy. This table compares the two, based on the same questions asked of both
servers on a small k3s cluster, against the same Loki and Prometheus. The metric rows come from a
Prometheus with about two hours of history, just after the whole cluster restarted.

| | **pythia** | mcp-grafana |
| --- | --- | --- |
| Scope | Loki in 9 tools, plus Prometheus in 3 more when configured | Loki, Prometheus, dashboards, alert rules, Tempo, OnCall, and incidents, in 63 tools |
| Find what's erroring | 1 call to `error_summary`: 6 error lines across 2 streams, with the lines | No tool for it. A count by `detected_level` found nothing, and a regex count found 74 lines, 68 of them logs of the search queries themselves |
| Logs of its own queries | Filtered out of `error_summary` | Counted as errors, unless the model writes the filter itself |
| Lines from several streams | Interleaved in time order, labels printed once per stream | Grouped by stream, so you sort by timestamp to see the order |
| Capped results | End with a cursor to continue | Flagged as truncated, with no cursor |
| Empty `detected_level` values | Explains that the field isn't indexed and gives the query to use instead | Returns `[]` |
| What restarted | 1 call to `metric_summary`: 9 processes that started in the window, with their start times | No tool for it. `changes(process_start_time_seconds[6h]) > 0` found nothing, because every series began at the restart |
| No alert rules loaded | Says so, so an empty list doesn't read as "all healthy" | `alerting_rules_read` returns `null` |
| A 6-hour range query over 6 series | 1.8 KB: one line per series, with a sparkline and trend | About 8 KB: all 240 raw points |
| Metrics for one pod | `metrics_for`: rabbitmq-1's 283 metrics, the app's own first, with type and help. `name: "queue"` cuts it to 39 | `list_prometheus_metric_names` can't filter by pod: all 775 names in Prometheus, without type or help |
| A log selector with `container`, which Prometheus lacks | `metrics_for` drops `container` and says so. A raw PromQL query that keeps it matches nothing in either server | Returns `[]`, with a generic hint to remove matchers |
| Write access | None | Read-only with `--disable-write` |

Use both: **pythia** to find what's broken and what the service did at the time, and mcp-grafana for
dashboards, managing alert rules, traces, and on-call.

## Run it

`pythia serve` is what you deploy in the cluster. It serves Streamable HTTP at `/mcp` on port 8080, behind
a bearer token, because logs often contain secrets and the port is usually reachable from a whole network. It
won't start without `PYTHIA_TOKEN`, so a missing Secret can't expose the logs. Expose port 8080
however suits your cluster. `/healthz` needs no token, so rotating the token can't send the
kubelet into a restart loop. To deploy it, see [Install with Argo CD](#install-with-argo-cd).

`pythia stdio` is for development. Your MCP client starts the binary, and the binary reaches Loki
through a port-forward, so you can try a change without deploying it:

```bash
kubectl -n monitoring port-forward svc/loki 3100
claude mcp add pythia-dev -e LOKI_URL=http://localhost:3100 -- ~/git/pythia/target/debug/pythia stdio
```

To try the metric tools too, port-forward Prometheus in a second terminal and add
`-e PROMETHEUS_URL=http://localhost:9090`:

```bash
kubectl -n monitoring port-forward svc/prometheus-server 9090:80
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
| `PROMETHEUS_URL` | Not set | Turns on the metric tools, like `http://prometheus-server.monitoring.svc`. Must be `http://`, for the same reason as `LOKI_URL`. Empty counts as not set |
| `PROMETHEUS_ORG_ID` | Not set | Sent as `X-Scope-OrgID`, for Mimir or Cortex |
| `PYTHIA_TOKEN` | None | Required by `serve` |
| `PYTHIA_MAX_LINES` | `500` | Lines or series per result |
| `PYTHIA_MAX_BYTES` | `65536` | About 16,000 tokens: enough to read an incident, with room left to reason |
| `RUST_LOG` | `pythia=info,rmcp=warn` | Logs go to stderr only, because stdout carries the protocol in stdio mode |

## Install with Argo CD

Argo CD runs **pythia** from three manifests in a Git repo that it watches: a Deployment, a
Service, and a Kustomization that pins the image tag. An Argo CD `Application` points at them.
This section walks you through writing all four.

The examples assume that Loki runs as the `loki` Service in the `monitoring` namespace, and that
clients reach **pythia** on NodePort 30310. Change those values to fit your cluster.

### Before you begin

You need:

- A cluster with Argo CD installed, and a Git repo that Argo CD can read.
- Loki 3.0 or later in the same cluster, as described at the start of this README.
- Optionally, Prometheus in the same cluster, for the metric tools.
- `kubectl` access to that cluster, to create Secrets.
- Read access to this repo. The `ghcr.io/hawkish/pythia` image is private and inherits the repo's
  access, so a GitHub token with `read:packages` from your account can pull it.

### Create the Secrets

Create the Secrets before Argo CD syncs the Deployment, so they never end up in Git.
`pythia-token` holds the bearer token that clients send. `ghcr-pull` lets the kubelet pull the
private image.

```bash
kubectl create namespace monitoring --dry-run=client -o yaml | kubectl apply -f -
kubectl -n monitoring create secret generic pythia-token \
  --from-literal=token="$(openssl rand -hex 32)"
kubectl -n monitoring create secret docker-registry ghcr-pull \
  --docker-server=ghcr.io --docker-username=<github-user> \
  --docker-password=<token-with-read:packages>
```

Keep a copy of the token for your MCP clients. To read it back, run
`kubectl -n monitoring get secret pythia-token -o jsonpath='{.data.token}' | base64 -d`.

### Add the manifests

In the repo that Argo CD watches, create a `pythia/` directory with three files.

`pythia/kustomization.yaml` pins the release that runs. Set `newTag` to a tag from this repo's
GitHub releases:

```yaml
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
resources:
  - deployment.yaml
  - service.yaml
images:
  - name: ghcr.io/hawkish/pythia
    newTag: v0.4.1
```

`pythia/deployment.yaml` runs one replica. The image's entrypoint is `pythia serve`, which listens
on `0.0.0.0:8080`, so it needs no arguments. **pythia** only calls Loki and Prometheus over HTTP, so
it runs as `nobody` with no Kubernetes API access and a read-only root filesystem. A Prometheus
without auth, as the community Helm chart installs it, takes one more `env` entry:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: pythia
  labels:
    app.kubernetes.io/name: pythia
spec:
  replicas: 1
  selector:
    matchLabels:
      app.kubernetes.io/name: pythia
  template:
    metadata:
      labels:
        app.kubernetes.io/name: pythia
    spec:
      imagePullSecrets:
        - name: ghcr-pull
      automountServiceAccountToken: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 65534
        runAsGroup: 65534
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: pythia
          image: ghcr.io/hawkish/pythia
          env:
            - name: LOKI_URL
              value: http://loki.monitoring.svc.cluster.local:3100
            # Uncomment to add the metric tools.
            # - name: PROMETHEUS_URL
            #   value: http://prometheus-server.monitoring.svc
            - name: PYTHIA_TOKEN
              valueFrom:
                secretKeyRef:
                  name: pythia-token
                  key: token
          ports:
            - name: http
              containerPort: 8080
          readinessProbe:
            httpGet:
              path: /healthz
              port: http
            periodSeconds: 10
          livenessProbe:
            httpGet:
              path: /healthz
              port: http
            periodSeconds: 30
          resources:
            requests:
              cpu: 10m
              memory: 32Mi
            limits:
              memory: 128Mi
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: ["ALL"]
```

For the other settings that `env` accepts, like `LOKI_ORG_ID` for a multi-tenant Loki, see the
table in [Run it](#run-it).

`pythia/service.yaml` exposes the server outside the cluster. A NodePort is open to the whole
network, so the bearer token is what keeps the logs private. If your cluster has an ingress
controller or a load balancer, use that instead:

```yaml
apiVersion: v1
kind: Service
metadata:
  name: pythia
  labels:
    app.kubernetes.io/name: pythia
spec:
  type: NodePort
  selector:
    app.kubernetes.io/name: pythia
  ports:
    - name: http
      port: 8080
      targetPort: http
      nodePort: 30310
```

### Add the Argo CD application

Create an `Application` that syncs `pythia/` into `monitoring`. Keep it outside `pythia/`, so
Argo CD doesn't sync the `Application` into the namespace along with the app. Set `repoURL` to
your repo:

```yaml
apiVersion: argoproj.io/v1alpha1
kind: Application
metadata:
  name: pythia
  namespace: argocd
spec:
  project: default
  source:
    repoURL: https://github.com/<you>/<your-repo>.git
    targetRevision: main
    path: pythia
  destination:
    server: https://kubernetes.default.svc
    namespace: monitoring
  syncPolicy:
    automated:
      prune: true
      selfHeal: true
    syncOptions:
      - CreateNamespace=true
```

Commit and push. If an app of apps manages your `Application` resources, put the file where it
looks, and Argo CD picks it up on its next poll, within three minutes by default. Otherwise, apply
it once yourself:

```bash
kubectl apply -f pythia-application.yaml
```

### Check the installation

Check that the pod is ready and that the endpoint answers:

```bash
kubectl -n monitoring get pods -l app.kubernetes.io/name=pythia
curl http://<node-ip>:30310/healthz
```

A pod stuck in `CreateContainerConfigError` is missing the `pythia-token` Secret. One stuck in
`ImagePullBackOff` is missing `ghcr-pull`, or its token can't read packages.

Then [connect a client](#connect-a-client) at `http://<node-ip>:30310/mcp`, with the token from
`pythia-token`.

### Upgrade

Set `newTag` in `pythia/kustomization.yaml` to a newer release, then commit and push. Argo CD rolls
out the new image, and nothing else changes in the cluster.

To rotate the token, delete and re-create the `pythia-token` Secret, then restart the Deployment
with `kubectl -n monitoring rollout restart deployment/pythia`. Update the token in each client.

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

## License

**pythia** is released under the [MIT License](LICENSE).
