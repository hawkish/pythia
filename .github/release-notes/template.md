## Deploy

CI has pushed `ghcr.io/hawkish/pythia:{{TAG}}`. Nothing in the cluster changes until you roll it
out: set `newTag: {{TAG}}` in `cluster-platform/pythia/kustomization.yaml`, then commit and push.
Argo CD syncs it within three minutes.

## Connect

Point any MCP client at `http://192.168.1.10:30310/mcp` with an `Authorization: Bearer ${PYTHIA_TOKEN}` header. For Claude Code:

```bash
claude mcp add --transport http --scope user pythia http://192.168.1.10:30310/mcp \
  --header 'Authorization: Bearer ${PYTHIA_TOKEN}'
```

Single quotes keep `${PYTHIA_TOKEN}` literal in `~/.claude.json`. Claude Code expands it from the environment at startup, so a rotated token only needs a new shell. For opencode, Codex, VS Code, and clients that can't send a header, see [Connect a client](https://github.com/hawkish/pythia#connect-a-client) in the README.
