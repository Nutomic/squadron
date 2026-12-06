# Squadron Lab

Squadron Lab is a **local** multi-agent web-builder harness: point it at an
OpenAI-compatible inference endpoint (configured once in the settings panel,
stored in SQLite) and a web project folder on disk, submit one goal prompt,
and N agent lanes each work on their own copy of the project in parallel.
Validator agents review every lane (loading the lane's localhost site and
taking real screenshots), a judge compares the surviving candidates via
**mixed-model consensus** and crowns a winner — and the flagship feature:
follow-up runs **chain from a previous run's lane**, so a goal evolves over
generations instead of restarting from scratch every time. A server-rendered
Askama + htmx dashboard tracks the whole thing.

Local-first execution: the server binds `127.0.0.1:5555` (`PORT` env
overrides) and nothing is ever served publicly. Lanes work on local folder
copies and bind localhost inside them; screenshots are taken locally with
headless Chromium. Nobody but you can trigger inference — you pay only for
your own runs.

## Getting started

Requirements: Rust 1.75+ (edition 2021) and a system `chromium` (for lane
screenshots). No sprite CLI, no opencode, no Fly account — only an
OpenAI-compatible inference endpoint.

```sh
SQLX_OFFLINE=true cargo build --release -p squadron
PORT=5555 ./target/release/squadron
```

Then open `http://127.0.0.1:5555` in a browser tab (the program is the local
axum server — there is no desktop wrapper).

**First start** (no config in SQLite yet): the home page shows the settings
panel instead of the launch form — `base_url`, `api_key`, implementer
`model`, `validator_model`, and an optional comma-separated `judge_models`
list — with a **test-connection** button. Saving writes the config to the
SQLite `config` key-value table under your data root; afterwards a gear
button on the main screen reopens the panel.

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

## Run lifecycle

1. Submit a goal prompt and the **absolute path of a web project folder**
   on the home page, with an optional explicit lane count (auto, or 1–8).
2. Each lane gets its **own copy** of the target folder under
   `$SQUADRON_DATA/runs/<run_id>/lanes/<n>/` (tracked files only when the
   target is a git repo, else the `node_modules`/`.git`/`target` exclusion
   list). Agents never touch the original folder.
3. Each lane runs an implementer agent, then a validator agent loads the
   lane's **localhost** site (system Chromium), takes screenshots, and writes
   structured findings; the revision loop iterates until the report passes
   or the retry budget is spent.
4. The **judge** compares surviving lanes with a mixed-model consensus
   (default `deepseek,glm,qwen` flash variants; a rep whose model is
   unavailable at the endpoint falls back to the configured implementer
   model) — diff, evidence, and screenshots — and crowns a winner.
5. **Human override:** the judge proposes a winner, but you can tick the
   **keep-checkboxes** on lane cards to manually pick the seed for the next
   run. Follow-up runs go to the **right** of their parent on the runs
   board — chains read as generations flowing left → right.

## Lane live view

Lane dev servers are viewable assets, not part of the run. They start
**lazily** (opening the lanes view, clicking a live link, or when the
validator needs screenshots) and are stopped by a **60 s TTL** refreshed by
any lanes-view poll or proxy hit — no refcounting; "viewer left" is just TTL
expiry. UI links route through a proxy path (`/lane/<n>/…`) so they survive
restarts, and the listening port is discovered by scanning `/proc/net/tcp`
for sockets owned by the lane's process tree (works with any dev server).
Server restarts surface as UI events, never silently.

## Agent loop and tool set

Each lane agent runs our own manual tool-calling loop (chat completions with
tool schemas, dispatch, bounded steps — no opencode dependency). The
PoC tool set: `read_file`, `write_file`, `edit_file` (exact-match replace),
`list_dir`, `run_cmd`, `finish(summary)`. Bounds per lane: **40 steps /
200k tokens**; `run_cmd` has a **120 s timeout** and a **256 KB output cap**
(truncation labeled). All tool outputs are treated as untrusted DATA — they
pass the prompt schema gate + injection scan, and transcripts are rendered
escaped.

## Safety note

**`run_cmd` executes arbitrary commands inside the lane's folder copy** (with
timeouts and output caps). There is **no sandbox** in this PoC: it is a local
experimental harness, and the agent does what the model tells it to. That is
acceptable for a local tool working on a copy — but it is flagged here, not
hidden. Point the harness at project folders you can afford to have an LLM
iterate on.

## Screenshots

Captured by the final acceptance run; the gallery below references the
committed files.

![Settings panel](docs/screenshots/settings.png)

![Home page with run cards](docs/screenshots/home-cards.png)

![Run in progress](docs/screenshots/run-in-progress.png)

![Winner card](docs/screenshots/winner-card.png)

![Lanes view](docs/screenshots/lanes-view.png)

![Follow-up chain](docs/screenshots/follow-up-chain.png)

## Testing story

- **Cargo gates per commit:** `cargo fmt --all`, `SQLX_OFFLINE=true cargo
  check --workspace --all-targets`, `cargo clippy --workspace
  --all-targets`, `SQLX_OFFLINE=true cargo test --workspace`. `agent_loop`
  is covered by golden tests against a stub inference server; the store,
  gate, and lane lifecycle have their own tests.
- **Headless-chromium DOM gate (per commit, in sprite):** the server is run
  against the preinstalled chromium and the DOM is asserted **after htmx
  polls have fired** — the layer that catches dynamic-wiring bugs plain
  HTTP tests cannot:
  `scripts/sprite-gate/domgate.sh`.
- **One-time Playwright acceptance:** when all features are complete, a
  browser-driving subagent walks the real UI end to end (settings → run →
  winner → lanes → TTL cull → follow-up chain) and captures the screenshots
  above.

## Dev/test without an endpoint

No inference endpoint configured (dev/test): the judge falls back to a
deterministic verdict, and `SQUADRON_TEST_MODE=1 SQUADRON_FIXTURES=1 cargo
run -p squadron` runs the full UI offline with canned fixture runs.

## Recovering the 0.1.x deployment

The 0.1.x product deployed to Fly.io (and k8s) with per-lane Sprites: the
`sprites-client` crate, `Dockerfile`, `fly.toml`, `deploy/k8s/` manifests and
the CI/README parts tied to them were removed for the local rewrite. All of
it is recoverable from tag `0.1.1`:

```sh
git worktree add ../squadron-0.1.x 0.1.1
```
