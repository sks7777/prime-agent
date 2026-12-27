#!/bin/bash
# Полный цикл: сборка (→ dev-build.sh) → рестарт продакшн-демона → интеграционный тест (→ dev-test.sh).
# Запускать через nohup/bash detached — скрипт переживает убийство демона,
# текущий bash-вызов агента прервётся. TUI переподключится.
# Результаты — в /tmp/dev-cycle.log и /tmp/dev-test-results.log.
set -euo pipefail

# Очистка внутренних env vars
while IFS='=' read -r name _; do
  case "$name" in
    PRIME_AGENT_INTERNAL_*) unset "$name" ;;
  esac
done < <(env)
unset PRIME_AGENT_KERNEL_OWNER_PID PRIME_AGENT_SESSION_DIR 2>/dev/null || true

WORKTREE="$HOME/Development/prime-agent-v0.10"
CONFIG_DIR="$HOME/.prime/agent"
SOCKET_DIR="/tmp/prime-agent-$(id -u)"
SOCKET="$SOCKET_DIR/daemon.sock"
BB_PROJECT_ID="${BB_PROJECT_ID:-proj_3bdk2qxeyy}"
TIER="${TIER:-all}"
TIMEOUT="${TIMEOUT:-180}"
LOG="/tmp/dev-cycle.log"
RESULTS="/tmp/dev-test-results.log"
BIN="$HOME/bin/prime-agent"

cd "$WORKTREE"
export PRIME_AGENT_CODING_AGENT_DIR="$CONFIG_DIR"
export BB_PROJECT_ID

{
  echo "=== dev-cycle: $(date) ==="

  # 1. Build + install (delegates to dev-build.sh → install-prime-agent.sh)
  echo "--- build ---"
  bash "$WORKTREE/scripts/dev-build.sh"
  echo "build: OK"

  # 2. Restart daemon
  echo "--- restart daemon ---"
  pkill -f "prime-agent --mode daemon --daemon-socket $SOCKET_DIR" 2>/dev/null || true
  sleep 1
  rm -f "$SOCKET"
  mkdir -p "$SOCKET_DIR"
  nohup "$BIN" --mode daemon --daemon-socket "$SOCKET" \
    >"$SOCKET_DIR/daemon.stdout.log" 2>&1 &

  # Readiness: клиентский list подключается к демону
  READY=0
  for i in $(seq 1 60); do
    if "$BIN" --daemon-socket "$SOCKET" list --json >/dev/null 2>&1; then
      READY=1; break
    fi
    sleep 0.5
  done
  [ "$READY" = 1 ] || { echo "ERROR: daemon failed"; cat "$SOCKET_DIR/daemon.stdout.log"; exit 1; }
  echo "daemon: OK on $SOCKET"

  # 3. Integration test (delegates to dev-test.sh)
  echo "--- test ($TIER) ---"
  bash "$WORKTREE/scripts/dev-test.sh" "$TIER" "$TIMEOUT"
  echo "test: done"

  echo "=== complete: $(date) ==="
  echo "Results:"
  cat "$RESULTS"
} > "$LOG" 2>&1

echo "Done. Log: $LOG  Results: $RESULTS"
