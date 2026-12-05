# Squadron Lab

Squadron Lab is a **local** multi-agent web-builder harness: point it at an
OpenAI-compatible inference endpoint and a web project folder on disk, submit
**one** goal prompt, and N AI agents each work on their own copy of the
project in parallel. Validator agents review every lane, a judge agent
compares the surviving candidates (screenshots included) and crowns a winner,
and a live dashboard — server-rendered Askama + htmx polling — tracks the
whole run from goal to verdict. The control plane is Rust: axum HTTP server,
SQLx/SQLite persistence, a lane state machine and slot-limited pipeline, and
a prompt schema gate.

Local-first execution: the server binds `127.0.0.1:5555` (`PORT` env
overrides) and nothing is ever served publicly. Lanes work on local folder
copies; screenshots are taken locally. Nobody but you can trigger inference —
you pay only for your own runs.

![Agent workflow](docs/assets/workflow.png)

## Architecture

Five-crate Cargo workspace plus the binary crate that ties it together:

| Crate | Role |
| --- | --- |
| `squadron` | axum app: dashboard (Askama templates, htmx, Svelte island), REST API, settings panel, fixtures, wiring, entrypoint |
| `orchestrator` | lane state machine, slot semaphore (max running lanes), pipeline (impl → validate → judge), per-lane folder copies, local agent invocation seam, screenshots, artifacts, judge |
| `prompts` | role prompts (implementer/validator/judge/variants), serde output types, JSON Schema documents, schema gate + injection scan |
| `llm-gateway` | machine LLM client built from the SQLite config (implementer/validator/judge calls) |
| `store` | SQLx/SQLite store: runs, lanes, lane events, costs, validator reports, config key-value table; offline prepared-query cache |

Data flow per run: `POST /runs` (cases + target folder) → each lane gets its
own copy of the target folder under
`$SQUADRON_DATA/runs/<run_id>/lanes/<n>/` (tracked files only when the target
is a git repo, else the `node_modules`/`.git`/`target` exclusion list), the
implementer and validator agents work inside the copy, then the judge (real
LLM, or the deterministic fallback without a configured endpoint) compares
the lanes and picks a winner. Every state change is persisted; the dashboard
polls every 5 s.

## Quickstart

Requirements: Rust 1.75+ (edition 2021). No sprite CLI, no opencode, no
Fly account — only an OpenAI-compatible inference endpoint.

```sh
SQLX_OFFLINE=true cargo build --release -p squadron
PORT=5555 ./target/release/squadron
```

First start (no config yet): the home page shows the settings panel —
endpoint URL, API key, implementer model, validator model, optional
comma-separated judge models — with a test-connection button. Saving writes
the config to SQLite (`config` key-value table under your data root);
afterwards the gear button on any page reopens the panel.

Then open `http://127.0.0.1:5555`, submit a goal and the absolute path of a
web project folder. Run status, lanes, validator reports, screenshots, and
the verdict all appear on the run page.

Environment variables:

| Variable | Meaning | Default |
| --- | --- | --- |
| `SQUADRON_DATA` | Data root: `squadron.db`, `runs/<run_id>/lanes/<n>/` folder copies, artifacts. | `~/.local/share/squadron-lab` |
| `PORT` | Listen port (always bound to `127.0.0.1`). | `5555` |
| `SQUADRON_DB_URL` | Override the SQLite URL (testing). | `<data root>/squadron.db` |
| `SQUADRON_STATIC_DIR` | Directory with compiled static assets (JS/CSS). | embedded `static/` |
| `SQUADRON_TEST_MODE` | `1` = skip real network checks/probes (offline smoke mode). | unset |
| `SQUADRON_FIXTURES` | `1` = serve canned fixture runs under `/__fixtures/*` for UI dev. | unset |
| `SQUADRON_MAX_CONCURRENT_LANES` | Global lane-slot cap (1..=10). | `8` |

`SQLX_OFFLINE=true` is required for every cargo command — queries are
compile-time checked against the checked-in offline cache.

## Dev/test without an endpoint

No inference endpoint configured (dev/test): the judge falls back to a
deterministic verdict, decomposition falls back to templated variants, and
`SQUADRON_TEST_MODE=1 SQUADRON_FIXTURES=1 cargo run -p squadron` runs the
full UI offline with canned fixture runs.

## Safety note

Lane agents will be able to run commands (`run_cmd`) inside their lane's
folder copy — arbitrary commands with timeouts and output caps. There is no
sandbox in this PoC: it is a local experimental harness, the agent works on a
copy, but it executes what the model tells it to. Acceptable for a local
tool; flagged here rather than hidden.

## Recovering the 0.1.x deployment

The 0.1.x product deployed to Fly.io (and k8s) with per-lane Sprites: the
`sprites-client` crate, `Dockerfile`, `fly.toml`, `deploy/k8s/` manifests and
the CI/README parts tied to them were removed for the local rewrite. All of
it is recoverable from tag `0.1.1`:

```sh
git worktree add ../squadron-0.1.x 0.1.1
```
