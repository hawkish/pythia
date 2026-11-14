# pythia

A read-only [MCP](https://modelcontextprotocol.io) server that lets Claude troubleshoot the home
k3s cluster through Loki. Alloy already ships every pod log and each node's systemd journal into
Loki, but the only way to read them is Grafana Explore, which Claude can't use. pythia puts
Loki's query API behind MCP tools, so Claude Code can answer "why is rabbitmq-1 restarting"
itself.

It's a single Rust binary, built on the official [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk)
SDK. [plan.md](plan.md) has the full design.

> **Status:** scaffold only. The flake, CI and image pipeline work; the tools and transports
> don't exist yet, and both subcommands exit with "not implemented".

## Run it

Two transports, for two places:

- **`pythia stdio`** — for development. The client starts the binary, and Loki is reached through
  a port-forward, so nothing needs deploying to try a change.
- **`pythia serve`** — what the cluster runs. Streamable HTTP at `/mcp` on port 8080, behind a
  bearer token, because logs routinely contain secrets and the NodePort is reachable from the
  whole LAN.

## Develop

`direnv allow` (or `nix develop`) gives you cargo, clippy, rustfmt, rust-analyzer, kubectl and gh.

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
nix build             # the binary, as CI builds it
nix build .#image     # the OCI image, Linux only
```

CI runs all of these on every push and PR. Run `nix build` before pushing when you change
dependencies: the flake builds from `Cargo.lock` in a sandbox, so it catches what a warm local
`cargo build` doesn't.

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
