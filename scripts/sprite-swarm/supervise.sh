#!/bin/sh
# Sprite worker supervisor: retry opencode sessions with a continuation
# preamble. Run on the sprite: `sh supervise.sh /home/sprite/work/task.txt`.
#
# Requires opencode on PATH (~/.opencode/bin) and an opencode.json in the
# work dir selecting the model. The task prompt must instruct the agent to
# `touch /home/sprite/work/DONE` when finished.
#
# Gotchas encoded here (see README.md):
# - `timeout 7200` bounds each attempt so wedged sessions fail loudly.
# - Retries resume from git state, never redo committed work.
export PATH="$HOME/.opencode/bin:$PATH"
cd /home/sprite/work
PROMPT_FILE="$1"
MAX=6
i=0
: > supervise.log
while [ $i -lt $MAX ]; do
  i=$((i+1))
  if [ -f DONE ]; then break; fi
  echo "=== attempt $i $(date -u +%FT%TZ) ===" >> supervise.log
  if [ $i -gt 1 ]; then
    printf '%s\n\nPREVIOUS RUN WAS INTERRUPTED. Inspect `git -C /home/sprite/work/squadron status`, `git diff`, `git log --oneline`, and /home/sprite/work/worklog.md to see what already landed. RESUME where you left off; do NOT redo completed/committed work. Original task follows.\n\n' "$(cat "$PROMPT_FILE")" > prompt-cont.txt
    timeout 7200 opencode run --variant low "$(cat prompt-cont.txt)" >> supervise.log 2>&1
  else
    timeout 7200 opencode run --variant low "$(cat "$PROMPT_FILE")" >> supervise.log 2>&1
  fi
  echo "=== attempt $i exited rc=$? $(date -u +%FT%TZ) ===" >> supervise.log
done
[ -f DONE ] || echo "SUPERVISOR: max attempts reached without DONE" >> supervise.log
