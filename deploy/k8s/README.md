# Squadron on Kubernetes

Plain manifests for the same image fly.toml ships — no Helm. SQLite keeps this
a single-replica deployment backed by a ReadWriteOnce volume.

## Steps

1. **Build and push the image** (same Dockerfile as Fly):

   ```sh
   docker build -t ghcr.io/OWNER/squadron:v1 .
   docker push ghcr.io/OWNER/squadron:v1
   ```

   Pin an immutable tag (`:v1`, not `:latest`) so the deployment is
   reproducible from the manifest alone; bump the tag for each release.

   Then replace the `image:` placeholder in `deployment.yaml`.

2. **Create the secret** (shape only — substitute real values, never commit
   them; format is the sprite org token `org-slug/org-id/token-id/token-value`):

   ```sh
   kubectl create secret generic squadron-secrets \
     --from-literal=SPRITE_TOKEN='<your-sprite-org-token>'
   # add OPENCODE_KEY the same way if your runs need it
   ```

3. **Apply:**

   ```sh
   kubectl apply -f deploy/k8s/
   ```

## Caveats

- **Single replica is required** — the SQLite DB and artifacts live on the
  PVC-mounted `/data` volume. `strategy: Recreate` prevents two processes ever
  sharing the volume.
- The PVC is `ReadWriteOnce` (10Gi, matching fly.toml's 10GB volume), so the
  pod must stay on one node.
- The image's boot step runs `sprite auth setup --token "$SPRITE_TOKEN"` from
  the Secret and fails the pod fast if the token is missing or rejected — that
  is Fly-generic shell logic and works unchanged on k8s.
- Fly-specific: the app trusts only the `Fly-Client-IP` header (per-IP rate
  limit, `crates/squadron/src/web.rs`). On k8s there is no Fly proxy setting
  that header, so all clients fall into one shared "unknown" limit bucket
  unless your ingress injects the header yourself. Everything else works.
