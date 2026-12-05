#!/bin/sh
# domgate.sh — Squadron Lab per-commit headless-chromium DOM gate (sprite).
#
# Usage:
#   domgate.sh [-p PATTERN]... [--patterns FILE] <base-url> [path ...]
#   domgate.sh --selftest
#
# For each path: assert HTTP 200 with a plain fetch first, then dump the DOM
# with headless chromium (--virtual-time-budget=12000 so htmx polls have
# fired) and assert (a) every expected substring pattern is present in the
# DOM, (b) no external http(s):// script/link resource — assets must be
# self-hosted; any unpkg.com/cdn.* reference is a fail. Any violation exits
# nonzero with a short reason.
#
# Expected patterns default to the config file next to this script
# (domgate.patterns: one substring per line, `#` comments); each `-p` adds
# another. Paths default to `/` when none are given.
#
# Dependencies: POSIX sh, coreutils (incl. timeout), chromium, and one plain
# HTTP fetcher (curl, wget, or python3 — tried in that order).
# DOMGATE_CHROMIUM overrides the chromium binary; DOMGATE_TIMEOUT overrides
# the per-page chromium timeout in seconds (default 30). See README.md for
# wiring around the lab server and the self-test mode.
#
# Binary discovery: PATH first (chromium, chromium-browser, google-chrome,
# google-chrome-stable), then the playwright user-space cache
# (~/.cache/ms-playwright/chromium-*/chrome-linux*/chrome). The headless run
# passes --no-sandbox: the gate runs as a non-root user in containers/sprites
# where the setuid sandbox helper is unavailable.

set -u

progname=domgate
fail() {
    printf '%s: FAIL: %s\n' "$progname" "$1" >&2
    exit 1
}

usage() {
    printf 'usage: %s [-p PATTERN]... [--patterns FILE] <base-url> [path ...]\n' "$progname"
    printf '       %s --selftest\n' "$progname"
}

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
patterns_file=$here/domgate.patterns
base_url=
have_base=0
paths=""
extra_patterns=""

# --- argument parsing (one pass; options may appear anywhere) ----------------
while [ $# -gt 0 ]; do
    case $1 in
        --selftest)
            exec "$here/domgate-selftest.sh"
            ;;
        --patterns)
            [ $# -ge 2 ] || fail "--patterns needs an argument"
            patterns_file=$2
            shift 2
            ;;
        -p)
            [ $# -ge 2 ] || fail "-p needs an argument"
            extra_patterns="$extra_patterns
$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            usage >&2
            fail "unknown option: $1"
            ;;
        *)
            if [ "$have_base" -eq 0 ]; then
                base_url=$1
                have_base=1
            else
                paths="$paths
$1"
            fi
            shift
            ;;
    esac
done

[ "$have_base" -eq 1 ] || { usage >&2; fail "missing <base-url>"; }
[ -n "$paths" ] || paths="
/"
[ -f "$patterns_file" ] || fail "patterns file not found: $patterns_file"

# --- chromium -----------------------------------------------------------------
chromium_bin=${DOMGATE_CHROMIUM:-}
if [ -n "$chromium_bin" ]; then
    [ -x "$chromium_bin" ] || fail "DOMGATE_CHROMIUM is not executable: $chromium_bin"
else
    chromium_bin=
    for candidate in chromium chromium-browser google-chrome google-chrome-stable; do
        if command -v -- "$candidate" >/dev/null 2>&1; then
            chromium_bin=$candidate
            break
        fi
    done
    if [ -z "$chromium_bin" ] && [ -n "${HOME:-}" ]; then
        # Playwright user-space cache: ~/.cache/ms-playwright/chromium-*/chrome-linux*/chrome
        for candidate in "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux*/chrome; do
            if [ -x "$candidate" ]; then
                chromium_bin=$candidate
                break
            fi
        done
    fi
    [ -n "$chromium_bin" ] || fail "chromium not found (set DOMGATE_CHROMIUM)"
fi
# The virtual-time budget can cost real wall-clock time on slow containers
# (measured ~40s for budget=12000 here), so the default per-page timeout is
# generous; DOMGATE_TIMEOUT overrides it.
chromium_timeout=${DOMGATE_TIMEOUT:-90}
command -v timeout >/dev/null 2>&1 || fail "coreutils timeout not found"

# Strip one trailing slash so "<base><path>" never doubles up.
case $base_url in
    */) base_url=${base_url%/} ;;
esac

# --- fetcher --------------------------------------------------------------------
# fetch_status URL -> prints the HTTP status code (or 000 on transport error).
fetch_status() {
    if command -v curl >/dev/null 2>&1; then
        curl -sS --max-time 15 -o /dev/null -w '%{http_code}' -- "$1" 2>/dev/null
    elif command -v wget >/dev/null 2>&1; then
        wget -q -S -O /dev/null -T 15 -- "$1" 2>&1 |
            awk '/HTTP\//{code=$2} END{if (code == "") code = "000"; print code}'
    elif command -v python3 >/dev/null 2>&1; then
        python3 - "$1" <<'PY'
import sys, urllib.request
try:
    with urllib.request.urlopen(sys.argv[1], timeout=15) as r:
        print(r.status)
except Exception:
    print("000")
PY
    else
        printf '000'
    fi
}

# --- one path ---------------------------------------------------------------------
# gate_path PATH — prints OK on success; on violation prints a short reason to
# stderr and exits 1.
gate_path() {
    url=$base_url$1
    dom=$(mktemp "${TMPDIR:-/tmp}/domgate.XXXXXX") || fail "mktemp failed"

    status=$(fetch_status "$url")
    [ "$status" = "200" ] || {
        rm -f "$dom"
        fail "HTTP status for $url is '$status' (expected 200)"
    }

    # The plain fetch above carries the status assertion; --dump-dom only
    # shows whether the page rendered (chromium exits 0 even on 4xx bodies).
    if ! timeout "$chromium_timeout" "$chromium_bin" \
            --headless=new --no-sandbox --no-zygote --disable-gpu --disable-dev-shm-usage \
            --dump-dom --virtual-time-budget=12000 \
            "$url" >"$dom" 2>/dev/null || [ ! -s "$dom" ]; then
        rm -f "$dom"
        fail "chromium produced no DOM for $url (timeout or crash)"
    fi

    # (a) every expected pattern must appear in the DOM.
    {
        grep -Ev '^[[:space:]]*(#|$)' -- "$patterns_file" || true
        [ -n "$extra_patterns" ] && printf '%s\n' "$extra_patterns"
        :
    } | while IFS= read -r pattern; do
        [ -n "$pattern" ] || continue
        if ! grep -F -q -- "$pattern" "$dom"; then
            printf '%s: %s: DOM missing expected pattern: %s\n' \
                "$progname" "$url" "$pattern" >&2
            exit 1
        fi
    done || {
        rm -f "$dom"
        fail "pattern assertion failed for $url (see reason above)"
    }

    # (b) no external http(s):// script/link resource (self-hosted only).
    external=$(grep -Eo '<(script|link)[^>]*(src|href)="https?://[^"]*"' -- "$dom" || true)
    if [ -n "$external" ]; then
        printf '%s: %s: external script/link resource (CDN — must be self-hosted):\n%s\n' \
            "$progname" "$url" "$external" >&2
        rm -f "$dom"
        exit 1
    fi

    rm -f "$dom"
    printf '%s: OK: %s\n' "$progname" "$url"
}

printf '%s\n' "$paths" | while IFS= read -r path; do
    [ -n "$path" ] || continue
    gate_path "$path" || exit 1
done || fail "gate failed (see reason above)"

exit 0
