#!/usr/bin/env bash
# Memory regression check: index a pinned corpus, then assert the peak heap (anonymous RSS) of the
# commands that load the index. Opt-in (needs network for the first clone): not part of `npm test`.
#
#   scripts/bench/memory.sh [okcode binary]
#
# Budgets are for django at the pinned tag; raise them only with a reason in the commit message.
set -euo pipefail
BIN="${1:-$(dirname "$0")/../../native/linux-x64-gnu/okcode}"
WORK="${OKCODE_BENCH_DIR:-${TMPDIR:-/tmp}/okcode-bench}"
TAG="${OKCODE_BENCH_TAG:-5.1}"
mkdir -p "$WORK"
[ -d "$WORK/django" ] || git clone -q --depth 1 --branch "$TAG" https://github.com/django/django.git "$WORK/django"
R=(--root "$WORK/django" --store "$WORK/django-store" --id django)
"$BIN" sync "${R[@]}" --no-wait > /dev/null

peak_anon_kb() { # the max RssAnon of one run of the command
  "$@" > /dev/null 2>&1 & local pid=$! max=0 a
  while kill -0 "$pid" 2>/dev/null; do
    a=$(awk '/RssAnon/{print $2}' "/proc/$pid/status" 2>/dev/null || echo 0)
    [ "${a:-0}" -gt "$max" ] && max=$a
    sleep 0.005
  done
  wait "$pid"
  echo "$max"
}

fail=0
check() { # name budget_mb command...
  local name=$1 budget=$2; shift 2
  local kb; kb=$(peak_anon_kb "$@")
  local mb=$((kb / 1024))
  if [ "$mb" -gt "$budget" ]; then echo "FAIL $name: ${mb} MB > ${budget} MB"; fail=1; else echo "ok   $name: ${mb} MB (budget ${budget} MB)"; fi
}
check status     48  "$BIN" status "${R[@]}"
check grep       80  "$BIN" grep -e get_queryset "${R[@]}"
check stats     100  "$BIN" stats "${R[@]}"
check find      100  "$BIN" find get_queryset "${R[@]}"
check refs      160  "$BIN" refs models "${R[@]}"
exit $fail
