#!/bin/sh
# HARD RULE (learned 2026-11-25): while any sprite task runs, check for
# ACTUAL progress every 30 minutes — sprites sleep-kill agent sessions
# silently. Evidence, never liveness: DONE/GATE markers, git HEAD movement,
# dirty-file count, opencode CPU time.
#
# Usage: watch.sh <sprite-name> [more names...]   (as a local background shell)
# Logs to /tmp/opencode/watch.log. Stop with pkill -f watch.sh.
LOG=${WATCH_LOG:-/tmp/opencode/watch.log}
[ $# -ge 1 ] || { echo "usage: $0 <sprite> [sprites...]"; exit 2; }
while :; do
  echo "=== watch $(date -u +%FT%TZ)" >> "$LOG"
  for n in "$@"; do
    echo "-- $n" >> "$LOG"
    sprite exec -s "$n" --no-stdin -- sh -c '
      ls /home/sprite/work/DONE /home/sprite/work/GATE_DONE 2>/dev/null
      cd /home/sprite/work/squadron 2>/dev/null && git log --oneline -1 && git status -s | wc -l
      ps -o pid,stat,time -C opencode 2>/dev/null | tail -1
      tail -2 /home/sprite/work/supervise.log 2>/dev/null' >> "$LOG" 2>&1
  done
  sleep 1800
done
