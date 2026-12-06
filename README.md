# Squadron

Squadron is a **local harness**, not a website: a multi-agent web-builder
that runs entirely on your machine. Point it at an OpenAI-compatible
inference endpoint and a web project folder, submit one goal prompt, and N
agent lanes each build their own copy of the project in parallel; validators
review every lane with real localhost screenshots, a judge crowns a winner
via mixed-model consensus, and follow-up runs **chain from a previous run's
lane** so a goal evolves across generations. Nothing leaves your machine.

<p align="center">
  <img src="docs/screenshots/squadron-1.png" width="49%" alt="Runs board with the command bar">
  <img src="docs/screenshots/squadron-2.png" width="49%" alt="Run detail with lanes and the judge verdict">
</p>

## Architecture

Five-crate Rust workspace, one local process: `squadron` (axum web server +
Askama/htmx dashboard), `orchestrator` (planning, lane state machine, folder
snapshots, screenshots, judge consensus), `agent_loop` (manual tool-calling
loop with bounded steps/tokens and gated tool results), `llm_gateway`
(OpenAI-compatible client: usage, cost, retries), `prompts` (role prompts,
JSON-schema output gate, injection scan), and `store` (SQLx/SQLite: runs,
lanes, lane events, config). Lanes build in isolated folder copies, bind
localhost inside them, and are screenshot with headless Chromium; lane dev
servers start lazily and are culled by a 60 s TTL.

![Workflow: prompt → planner → parallel implementer/validator lanes → judge → dashboard](docs/assets/workflow.png)

## Getting started

Requirements: Rust 1.75+ and a Chromium/Chrome binary (auto-detected for
lane screenshots; override with `CHROMIUM_BIN`).

```sh
git clone <this repo> && cd squadron
SQLX_OFFLINE=true cargo run -p squadron --release
```

Open `http://127.0.0.1:5555`. First start shows the settings panel
(endpoint URL, API key, implementer `model`, `validator_model`, optional
`judge_models` comma list) with a test-connection button; a gear button
reopens it later. Config lives in SQLite under `SQUADRON_DATA` (default
`~/.local/share/squadron-lab`); `PORT` overrides the listen port.

## How a run works

1. Prompt + target folder + optional lane count (auto or 1–8) → the planner
   splits the brief into per-case worker prompts (editable before launch).
2. Each lane gets its **own copy** of the target folder; the implementer
   agent builds in it through the tool loop (`read_file`, `write_file`,
   `edit_file`, `list_dir`, `run_cmd`, `finish` — 40 steps / 200k tokens,
   `run_cmd` 120 s / 256 KB).
3. The validator agent loads the lane's localhost site (Chromium), takes
   screenshots, writes gated findings; the revision loop iterates.
4. The judge ranks surviving lanes by **mixed-model consensus** (default
   `deepseek,glm,qwen`; unavailable models fall back) and crowns a winner.
5. **Human override:** "continue from this lane" on any lane card seeds the
   next run from that lane's copy with an editable prompt — chains flow
   left → right on the runs board.

## Safety note

**`run_cmd` executes arbitrary commands inside the lane's folder copy** (with
timeouts and output caps). There is **no sandbox** in this PoC — it is a
local experimental harness working on a copy, flagged here not hidden.

## Testing

Per commit: `cargo fmt`, `SQLX_OFFLINE=true cargo check`, strict
`cargo clippy`, `SQLX_OFFLINE=true cargo test`. `agent_loop` has golden
tests against a stub inference server; `scripts/domgate/domgate.sh` drives
the real UI with headless Chromium after htmx polls fire. Offline dev:
`SQUADRON_TEST_MODE=1 SQUADRON_FIXTURES=1 cargo run -p squadron`.

## History

The 0.1.x version deployed to Fly.io with per-lane cloud sandboxes; all of
that was removed for the local rewrite and is recoverable from tag `0.1.1`
(`git worktree add ../squadron-0.1.x 0.1.1`).
