# Squadron Lab

Squadron Lab is a **local** multi-agent web-builder harness. Point it at an
OpenAI-compatible inference endpoint (configured once in the settings panel,
stored in SQLite) and a web project folder on disk, submit **one** goal
prompt, and N agent lanes each work on their own copy of the project in
parallel: an implementer writes, a validator reviews with real localhost
screenshots, and a judge compares the surviving candidates and crowns a
winner. Follow-up runs can chain from a previous run's lane — iterate on the
lane that came closest instead of starting over. That chaining is the
flagship feature chat-first harnesses can't do.

Swarm, not chat: there is deliberately no chat window. The UI is a
server-rendered dashboard (Askama + htmx polling) of run cards and lane
views. Everything runs on your machine: the server binds `127.0.0.1:5555`
and nothing is ever served publicly — lanes work on local folder copies,
screenshots are taken locally, nobody but you can trigger inference, and you
pay only for your own runs.

## Getting started

Requirements: Rust 1.75+ (edition 2021) and a system chromium (for
validation screenshots). No sprite CLI, no opencode, no Fly account — only
an OpenAI-compatible inference endpoint.

```sh
cargo build -p squadron
cargo run -p squadron
```

The server binds `127.0.0.1:5555` (`PORT` env overrides; always localhost).

**First start** (no config in SQLite yet): the home page shows the settings
panel — endpoint base URL, API key, implementer model, validator model, and
optional comma-separated judge models — with a test-connection button.
Saving writes the config to the `config` key-value table under your data
root; afterwards the gear button on any page reopens the panel.

Then open `http://127.0.0.1:5555`, type a goal into the prompt bar, and give
the absolute path of a web project folder.

Environment variables:

| Variable | Meaning | Default |
| --- | --- | --- |
| `SQUADRON_DATA` | Data root: `squadron.db`, `runs/<run_id>/lanes/<n>/` folder copies, artifacts. | `~/.local/share/squadron-lab` |
| `PORT` | Listen port (always bound to `127.0.0.1`). | `5555` |
| `SQUADRON_DB_URL` | Override the SQLite URL (testing). | `<data root>/squadron.db` |
| `SQUADRON_MAX_CONCURRENT_LANES` | Global lane-slot cap. | `8` |

## The run lifecycle

1. **Submit**: a goal prompt plus the target folder; optionally an explicit
   lane count (`auto` picks for you, or 1–8). Each lane gets its own copy of
   the folder under `$SQUADRON_DATA/runs/<run_id>/lanes/<n>/` — tracked
   files only when the target is a git repo, else the
   `node_modules`/`.git`/`target` exclusion list. Agents never touch the
   target folder, only their copy.
2. **Lanes run**: implementer/validator agent pairs work inside their
   copies — the implementer edits files and runs commands, the validator
   loads the lane's site on localhost, takes screenshots with the system
   chromium (headless), and writes structured findings through a JSON-schema
   gate; the revision loop repeats until the validator passes or revisions
   run out.
3. **Judge consensus**: a panel of judge reps with **mixed models**
   (default `deepseek,glm,qwen` flash variants, configurable; a rep whose
   model is unavailable falls back to the configured implementer model)
   reviews the surviving lanes — diffs, validator evidence, screenshots —
   and agrees on a winner.
4. **Winner**: the winning lane's screenshot and the judge verdict appear on
   the run card. Copy-back to the target folder happens only after an
   explicit UI confirm.
5. **Human override**: keep-checkboxes on the lane cards let you manually
   pick a different lane (independent of the judge's ★ marker) to seed the
   next run — submit a follow-up prompt and it chains from that lane as the
   new starting point. Runs chained from a parent appear to the right of
   their parent in the runs grid, so a chain reads as generations flowing
   left→right.

## Lane live view

Every lane's dev server is a viewable asset, not part of the run: lane
servers start lazily (opening the lanes view, clicking a live link, or when
the validator needs screenshots) and are culled after a 60 s TTL with no
viewers — the lanes-page poll and proxy hits double as the TTL heartbeat.
Links route through the `/lane/<n>/…` proxy so they survive restarts; a
restart surfaces as a UI event, never silence.

## The agent loop

Lanes are driven by an in-house tool-calling loop (chat completions with
tool schemas, dispatch, bounded steps — no opencode, no external agent
framework). Bounds per lane: **40 steps / 200k tokens**; empty model output
is retried, never proceeded on. The full per-step transcript is persisted
for the UI and debugging.

Tool set:

| Tool | Notes |
| --- | --- |
| `read_file` | Path-resolved strictly inside the lane copy. |
| `write_file` | Writes inside the lane copy. |
| `edit_file` | Exact-match replace. |
| `list_dir` | Directory listing inside the lane copy. |
| `run_cmd` | Shell command in the lane copy; **120 s timeout** (killed), output capped at **256 KB** with labeled truncation. |
| `finish(summary)` | Ends the lane with a summary. |

Every tool output is treated as untrusted DATA: it passes the JSON-schema
gate and injection scan before re-entering the conversation, and rendered
evidence is always escaped.

## Safety note

**`run_cmd` executes arbitrary commands in the lane's folder copy** — with
timeouts and output caps, but no sandbox. The model decides what runs; the
lane copy bounds the blast radius (the target folder is never touched), but
this is a local experimental harness, not a hardened product. Flagged here
rather than hidden.

## Testing story

- **Per commit**: `cargo fmt/check/clippy/test` (strict clippy lints; the
  SQLx offline cache keeps queries compile-time checked).
- **Per commit, headless-chromium DOM gate**:
  `scripts/sprite-gate/domgate.sh` renders `/` and `/runs` with the
  preinstalled chromium (`--headless=new --dump-dom
  --virtual-time-budget=12000`) and asserts on the DOM **after** the htmx
  polls have fired — the layer that catches dynamic-wiring bugs plain HTTP
  tests cannot.
- **One-time acceptance**: a Playwright-driven E2E pass over the real UI
  (settings → prompt → statuses → winner → lanes view → follow-up chain)
  once all features are complete.

Dev/test without an endpoint: the judge falls back to a deterministic
verdict, and `SQUADRON_TEST_MODE=1 SQUADRON_FIXTURES=1 cargo run -p
squadron` serves canned fixture runs under `/__fixtures/*` for UI work.

## Screenshots

Captured during the final acceptance run; the gallery is populated as they
land.

### Settings panel (first start)

![Settings panel: endpoint URL, API key, model, validator model, judge models, test connection](docs/screenshots/settings.png)

### Home with run cards

![Home page with run cards, newest first](docs/screenshots/home-cards.png)

### Run in progress

![Run in progress: lanes queued to validated](docs/screenshots/run-progress.png)

### Winner card

![Winner card with judge verdict and consensus line](docs/screenshots/winner-card.png)

### Lanes live view

![Lanes live view with proxied live links](docs/screenshots/lanes-view.png)

### Follow-up chain

![Follow-up run chained from a kept lane, to the right of its parent](docs/screenshots/follow-up-chain.png)

## Recovering the 0.1.x deployment

The 0.1.x product deployed to Fly.io (and k8s) with per-lane Sprites: the
`sprites-client` crate, `Dockerfile`, `fly.toml`, `deploy/k8s/` manifests and
the CI/README parts tied to them were removed for the local rewrite. All of
it is recoverable from tag `0.1.1`:

```sh
git worktree add ../squadron-0.1.x 0.1.1
```
