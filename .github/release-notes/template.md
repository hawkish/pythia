## Deploy

CI has pushed `ghcr.io/hawkish/pythia:{{TAG}}`. Nothing in the cluster changes until you roll it
out: set `newTag: {{TAG}}` in `cluster-platform/pythia/kustomization.yaml`, then commit and push.
Argo CD syncs it within three minutes.

## Connect

```bash
claude mcp add --transport http pythia http://192.168.1.10:30310/mcp \
  --header "Authorization: Bearer ${PYTHIA_TOKEN}"
```
