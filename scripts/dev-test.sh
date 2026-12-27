#!/bin/bash
# Запуск scripts/check_bb_prime_integration.py.
# Tier daemon-only — на изолированных демонах (рестарт продакшна не нужен).
# Tier bb-only   — против продакшн-демона через bb CLI.
set -euo pipefail

REPO="$HOME/Development/prime-agent-v0.10"
BIN="$HOME/bin/prime-agent"
TIER="${1:-daemon-only}"
TIMEOUT="${2:-180}"
RESULTS="/tmp/dev-test-results.log"
BB_PROJECT_ID="${BB_PROJECT_ID:-proj_3bdk2qxeyy}"

FLAG=""
case "$TIER" in
  bb-only)     FLAG="--bb-only" ;;
  daemon-only) FLAG="--daemon-only" ;;
  all)         FLAG="" ;;
  *) echo "Usage: $0 {daemon-only|bb-only|all} [timeout]" >&2; exit 1 ;;
esac

cd "$REPO"
export BB_PROJECT_ID
python3 scripts/check_bb_prime_integration.py \
  --binary "$BIN" \
  $FLAG \
  --timeout "$TIMEOUT" \
  --log-file "$RESULTS"
echo "Results in $RESULTS"
cat "$RESULTS"
