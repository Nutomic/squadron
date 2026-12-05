# Sprite worker swarm

How this repo uses Fly.io Sprites (org `felix-382`, CLI `sprite`) as parallel
8-core build/agent boxes. All lessons below were paid for in real incidents.

## Flow

1. `sprite create <name> --skip-console` (~1s; all sprites 8-core/16GB).
2. Upload a repo bundle + scripts + task prompt via
   `sprite exec -s <name> --no-stdin --file local:remote ... -- true`.
   (Directory `file push` is unreliable; `--file` uploads always work.)
3. On the sprite: `setup.sh` unpacks the bundle, installs opencode
   (`curl -fsSL https://opencode.ai/install | bash` → `~/.opencode/bin`),
   writes `opencode.json` selecting the model via the swarm gateway.
4. Locally, in the background: `launch.sh <sprite>` (attached exec = session
   keepalive) and `watch.sh <sprite> ...` (30-min progress checks).
5. Incrementally bundle-merge finished workers' branches; final gate on a
   sprite before merging to main.

## Hard rules / gotchas

- **Check actual progress every 30 min** (`watch.sh`): git HEAD movement and
  dirty-file evolution, not process liveness. Two consecutive checks with no
  movement while opencode runs = stall → kill, read `supervise.log` tail,
  relaunch with a continuation prompt.
- **`nohup` does not keep a sprite awake.** Detached sessions die with the
  sprite's sleep. Keep the session attached to a local background shell.
- **`DONE` markers are consumed by `supervise.sh`** — delete stale markers
  (`rm DONE`) before any NEW task on the same sprite, or the supervisor
  exits instantly and burns nothing but your time.
- **opencode non-interactive auto-rejects paths outside its working dir**
  (`external_directory`) — `/tmp` scratch files fail with "user rejected
  permission". Keep ALL scratch (e.g. the sqlx gate DB) inside the repo
  (`target/gatedb.db`).
- **`pkill -f "opencode run"` inside an exec kills its own launcher** (the
  launching command line self-matches). pkill from a script file only.
- **A task running >30 min with ~0:00 CPU time is wedged** (D-state children,
  cold 502s). Recover: `sprite destroy --force` + recreate + re-upload; work
  lives in git, not on the sprite.
- **sqlx CLI lives at `/.sprite/languages/rust/cargo/bin/sqlx`** — call it by
  absolute path; prepending that dir to PATH breaks the rustup cargo shim.
- Small parallel tasks, tiny prompts, incremental merges. A mega-session
  stalls; a 5-finding session lands in ~15 min.
- Migrations added by parallel workers: assign disjoint timestamps up front
  (e.g. one worker owns 20261204*, another 20261205*).

## Files

- `supervise.sh` — retry loop with continuation preamble (runs ON the sprite).
- `launch.sh` — local attached-exec wrapper (session keepalive).
- `watch.sh` — 30-min evidence-based progress watcher (runs locally).
