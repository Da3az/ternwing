#!/usr/bin/env bash
# Builds a release binary and fails if it exceeds the plan's budgets.
# Usage: scripts/budget.sh [--no-build]
set -euo pipefail

cd "$(dirname "$0")/.."

MAX_BINARY_BYTES=$((10 * 1024 * 1024)) # 10 MB
MAX_STARTUP_MS=50
MAX_IDLE_RSS_KB=$((20 * 1024)) # 20 MB
STARTUP_RUNS=20
IDLE_SECONDS=2

BIN=target/release/ternwing

if [[ "${1:-}" != "--no-build" ]]; then
    cargo build --release --quiet
fi

fail=0
report() { # name value limit unit
    local status=ok
    if (($2 > $3)); then status=OVER; fail=1; fi
    printf '%-14s %10s %-3s (limit %s %s)  %s\n' "$1" "$2" "$4" "$3" "$4" "$status"
}

# Binary size
size=$(stat -c %s "$BIN")
report "binary" "$size" "$MAX_BINARY_BYTES" "B"

# Startup: average wall time of `ternwing --version`
start=$(date +%s%N)
for ((i = 0; i < STARTUP_RUNS; i++)); do "$BIN" --version >/dev/null; done
end=$(date +%s%N)
startup_ms=$(((end - start) / STARTUP_RUNS / 1000000))
report "startup" "$startup_ms" "$MAX_STARTUP_MS" "ms"

# Idle RSS: start the process, let it settle, read VmRSS from /proc
"$BIN" --idle-probe < <(sleep $((IDLE_SECONDS + 1))) &
pid=$!
sleep "$IDLE_SECONDS"
rss_kb=$(awk '/^VmRSS:/ {print $2}' "/proc/$pid/status")
wait "$pid" || true
report "idle-rss" "$rss_kb" "$MAX_IDLE_RSS_KB" "KB"

exit "$fail"
