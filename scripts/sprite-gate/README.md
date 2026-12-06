# sprite-gate — headless-chromium DOM gate

`domgate.sh` is the per-commit gate for the Squadron Lab web UI (test-plan
level 3): plain HTTP tests cannot catch dynamic-wiring bugs (the shipped
calibration-duplicate class), so every commit that touches the lab UI is
gated against the **rendered DOM after htmx polls have fired**, not the HTTP
body.

## What it asserts (per path, short reason + nonzero exit on any violation)

1. **HTTP 200** — a plain fetch (curl → wget → python3, first available)
   before any chromium work; chromium exits 0 even on 4xx/5xx bodies, so the
   status is asserted independently.
2. **Expected DOM patterns present** — substrings from
   `domgate.patterns` (one per line, `#` comments) plus any `-p` extras;
   default config pins the runs-list id (`id="runs-list"`). This is the
   "one #runs-table-style id, cards present" rule, parameterized.
3. **Self-hosted assets only** — no `<script src>`/`<link href>` pointing at
   an `http(s)://` URL (no `unpkg.com`, no `cdn.*`). Matches the repo CSP
   rule and the local-lab "no external CDNs" constraint.

## Usage

```sh
domgate.sh [-p PATTERN]... [--patterns FILE] <base-url> [path ...]
domgate.sh --selftest
```

- Paths default to `/`; typically gate `/` and the runs/lanes page once the
  lab has one.
- `DOMGATE_CHROMIUM` overrides the chromium binary. Discovery order without
  it: PATH (`chromium`, `chromium-browser`, `google-chrome`,
  `google-chrome-stable`), then the playwright user-space cache
  (`~/.cache/ms-playwright/chromium-*/chrome-linux*/chrome`).
- `DOMGATE_TIMEOUT` overrides the per-page chromium timeout (seconds,
  default 90 — the virtual-time budget can cost real wall-clock time on
  slow containers); the chromium invocation itself is
  `chromium --headless=new --no-sandbox --no-zygote --disable-gpu
  --disable-dev-shm-usage --dump-dom --virtual-time-budget=12000 <url>` —
  the virtual-time budget lets htmx polling settle before the DOM is
  dumped. `--no-sandbox` (and `--no-zygote`, which goes with it in
  containers where the zygote cannot spawn) is required on
  containers/sprites where the setuid sandbox helper is unavailable (the
  gate always runs headless against a local URL, never arbitrary web
  content).

Dependencies: POSIX sh, coreutils (incl. `timeout`), chromium, and one of
curl/wget/python3 for the status fetch. Nothing else.

## Wiring it around the lab server

The gate is per-commit CI glue, not a service. Pattern for a sprite worker
session (start → gate → kill; scratch stays under the repo `target/` dir):

```sh
PORT=5555 SQLX_OFFLINE=true cargo run -p squadron &          # lab server
SRV=$!
# wait for readiness: curl -fsS http://127.0.0.1:5555/ >/dev/null
./scripts/sprite-gate/domgate.sh http://127.0.0.1:5555 / /runs
kill $SRV
```

For the **fixture webapp** (no lab server needed) the same command works
against any static server on `$PORT`:

```sh
(cd fixtures/webapp && python3 -m http.server 8080) &
./scripts/sprite-gate/domgate.sh http://127.0.0.1:8080/
```

Targets: the lab server pages, and `fixtures/webapp/` (healthy) /
`fixtures/webapp-broken/` (deliberate bug for implementer/self-heal runs;
see fixtures/webapp/README.md).

## Self-test (no lab server, no real chromium needed)

`domgate.sh --selftest` (or `domgate-selftest.sh`) runs the gate's own logic
against a tiny built-in python3 `http.server` fixture using a **fake
chromium** binary (a shell script that cats the DOM file for the requested
URL — same approach the `capture` crate tests use). Cases:

| case | expectation |
|---|---|
| healthy page | gate passes |
| `-p` pattern present | gate passes |
| DOM missing expected pattern | nonzero + reason |
| `-p` pattern absent | nonzero + reason |
| external CDN `script`/`link` | nonzero + reason |
| HTTP 404 | nonzero + reason |

`6 passed, 0 failed` and exit 0 means the script itself is sound — run it
whenever the gate script or its patterns config changes.
