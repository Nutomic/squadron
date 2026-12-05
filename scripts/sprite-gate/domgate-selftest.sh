#!/bin/sh
# domgate-selftest.sh — self-test for domgate.sh. Invoked via
# `domgate.sh --selftest` (or directly). Runs the gate against a tiny
# python3 http.server fixture using a FAKE chromium binary (a shell script
# that cats the requested path from a fixture root), so the gate logic is
# testable without a real chromium install. Exits 0 iff every case behaves
# as expected. See README.md.

set -u

progname=domgate-selftest
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
gate=$here/domgate.sh
[ -f "$gate" ] || { printf '%s: missing %s\n' "$progname" "$gate" >&2; exit 1; }

tmp=$(mktemp -d "${TMPDIR:-/tmp}/domgate-selftest.XXXXXX") || exit 1
server_pid=

cleanup() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null
        wait "$server_pid" 2>/dev/null
    fi
    rm -rf "$tmp"
}
trap cleanup EXIT INT TERM

# --- fixture pages -------------------------------------------------------------
root=$tmp/root
mkdir -p "$root"

cat >"$root/index.html" <<'EOF'
<html><head><title>ok</title><script src="app.js"></script></head>
<body><ul id="runs-list"><li>one</li></ul><span>Squadron Lab fixture</span></body></html>
EOF
printf 'export {};\n' >"$root/app.js"

cat >"$root/noid.html" <<'EOF'
<html><body><p>no runs-list id here</p></body></html>
EOF

cat >"$root/cdn.html" <<'EOF'
<html><head><script src="https://unpkg.com/htmx.org@2"></script>
<link rel="stylesheet" href="https://cdn.example/x.css"></head>
<body><ul id="runs-list"></ul></body></html>
EOF

# --- fake chromium: cats $DOMGATE_FAKE_ROOT<path-from-last-arg-url> -------------
fake=$tmp/fake-chromium.sh
cat >"$fake" <<'EOF'
#!/bin/sh
# Stands in for chromium: prints the DOM file for the requested URL.
url=""
for a in "$@"; do url=$a; done
rest=${url#*://}
path=${rest#*/}
[ -n "$path" ] || path=index.html
cat "$DOMGATE_FAKE_ROOT/$path"
EOF
chmod 755 "$fake"

# --- python http.server on a free-ish loopback port ------------------------------
base=
attempt=0
while [ -z "$base" ] && [ "$attempt" -lt 8 ]; do
    attempt=$((attempt + 1))
    port=$((32768 + ($$ % 16384) * 1 + attempt))
    python3 -m http.server "$port" --bind 127.0.0.1 --directory "$root" \
        >/dev/null 2>&1 &
    server_pid=$!
    i=0
    while [ "$i" -lt 25 ]; do
        code=$(curl -sS --max-time 2 -o /dev/null -w '%{http_code}' \
            "http://127.0.0.1:$port/index.html" 2>/dev/null || printf '000')
        [ "$code" = "200" ] && break
        i=$((i + 1))
        sleep 0.2
    done
    if [ "$i" -lt 25 ]; then
        base="http://127.0.0.1:$port"
    else
        kill "$server_pid" 2>/dev/null
        wait "$server_pid" 2>/dev/null
        server_pid=
    fi
done
[ -n "$base" ] || { printf '%s: FAIL: could not start fixture http.server\n' "$progname" >&2; exit 1; }

DOMGATE_CHROMIUM=$fake
DOMGATE_TIMEOUT=15
DOMGATE_FAKE_ROOT=$root
export DOMGATE_CHROMIUM DOMGATE_TIMEOUT DOMGATE_FAKE_ROOT

pass=0
fail_count=0

expect() {
    # $1 = want (ok|fail), $2 = description; rest = gate invocation args.
    want=$1
    desc=$2
    shift 2
    if "$@" >/dev/null 2>&1; then
        got=ok
    else
        got=fail
    fi
    if [ "$got" = "$want" ]; then
        pass=$((pass + 1))
        printf '%s: PASS: %s\n' "$progname" "$desc"
    else
        fail_count=$((fail_count + 1))
        printf '%s: FAIL: %s (want %s, got %s)\n' "$progname" "$desc" "$want" "$got"
    fi
}

expect ok "healthy page passes the gate" "$gate" "$base" /
expect ok "extra -p pattern present" "$gate" -p 'Squadron Lab fixture' "$base" /
expect fail "DOM missing expected pattern" "$gate" "$base" /noid.html
expect fail "extra -p pattern absent" "$gate" -p 'marker-not-present' "$base" /
expect fail "external CDN script/link rejected" "$gate" "$base" /cdn.html
expect fail "HTTP != 200 rejected" "$gate" "$base" /missing.html

printf '%s: %d passed, %d failed\n' "$progname" "$pass" "$fail_count"
[ "$fail_count" -eq 0 ] || exit 1
exit 0
