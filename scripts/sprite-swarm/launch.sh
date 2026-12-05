#!/bin/sh
# Launch a supervised opencode session on a sprite, attached to the LOCAL
# shell so the exec counts as an active session (prevents sprite auto-sleep
# killing the in-flight gateway connection). Run from the workstation:
#
#   sprite exec -s <name> --no-stdin -- sh /home/sprite/work/supervise.sh \
#     /home/sprite/work/task.txt
#
# as a LOCAL background shell. The keepalive only works while the local
# process lives; pair with watch.sh.
set -e
[ $# -ge 1 ] || { echo "usage: $0 <sprite-name>"; exit 2; }
exec sprite exec -s "$1" --no-stdin -- sh /home/sprite/work/supervise.sh /home/sprite/work/task.txt
