#!/bin/bash
# Rust-демон prime-agent v0.10 для bb (провайдер acp-prime-agent-rust).
#
# Что делает:
#   1. собирает и устанавливает бинарник (→ dev-build.sh → install-prime-agent.sh);
#   2. останавливает старый демон на изолированном сокете;
#   3. по умолчанию открывает интерактивный TUI на дефолтном сокете
#      /tmp/prime-agent-<uid>/daemon.sock с конфиг-диром ~/.prime/agent
#      (те же пути, что у bb-клиентов); TUI сам поднимает демон, и демон
#      остаётся жить после выхода из TUI — bb-клиенты подключаются к нему же.
#
# bb ничего дополнительно не требует: клиент ~/bin/prime-agent-rust-bb
# подключается к этому же сокету.
#
# Режимы:
#   ./scripts/run-rust-daemon.sh [аргументы TUI]       # TUI поверх демона (по умолчанию)
#   TUI=0 ./scripts/run-rust-daemon.sh                 # только демон в фоне + проверка готовности
#   FOREGROUND=1 TUI=0 ./scripts/run-rust-daemon.sh    # демон в этом терминале (логи видны)
#   PROFILE=release ./scripts/run-rust-daemon.sh       # release-профиль (медленнее сборка, стабильнее)
#
# TMPDIR сознательно не переопределяется: дефолтный сокет-дир /tmp/prime-agent-<uid>
# совпадает с тем, что bb-клиенты используют через resolve_daemon_socket_path.

set -euo pipefail

# Очистка внутренних env vars хост-агента: без этого процесс, запущенный из
# шелла работающего prime-agent, считает себя воркером чужого демона и падает
# с "Daemon socket already in use" на чужом worker-сокете.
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
FOREGROUND="${FOREGROUND:-0}"
TUI="${TUI:-1}"
BIN="$HOME/bin/prime-agent"

# 1. Сборка + установка (→ dev-build.sh → install-prime-agent.sh)
#    dev-build.sh собирает с sccache, устанавливает в ~/bin/ через atomic replace.
export PROFILE="${PROFILE:-fast-release}"
bash "$WORKTREE/scripts/dev-build.sh"

# 2. Остановить старый демон
if pkill -f "prime-agent --mode daemon --daemon-socket $SOCKET_DIR"; then
  echo "Остановлен старый демон на $SOCKET"
  sleep 1
fi

export PRIME_AGENT_CODING_AGENT_DIR="$CONFIG_DIR"
mkdir -p "$SOCKET_DIR"

# 3. Запуск
if [ "$TUI" = "1" ]; then
  echo "=== TUI поверх демона на $SOCKET (демон поднимется сам и переживёт выход) ==="
  exec "$BIN" --daemon-socket "$SOCKET" "$@"
fi

echo "=== Запуск демона на $SOCKET ==="
if [ "$FOREGROUND" = "1" ]; then
  exec "$BIN" --mode daemon --daemon-socket "$SOCKET"
fi

nohup "$BIN" --mode daemon --daemon-socket "$SOCKET" \
  >"$SOCKET_DIR/daemon.stdout.log" 2>&1 &

# Готовность = клиентское подключение проходит: list сам подключается к
# демону и возвращает JSON. Сокета недостаточно: ядро создаёт файл до
# инициализации supervisor, и кастомный --daemon-socket не видит.
READY=0
for i in $(seq 1 60); do
  if "$BIN" --daemon-socket "$SOCKET" list --json >/dev/null 2>&1; then
    READY=1; break
  fi
  sleep 0.5
done
[ "$READY" = 1 ] || { echo "ERROR: демон не запустился"; cat "$SOCKET_DIR/daemon.stdout.log"; exit 1; }

echo "Демон запущен: $SOCKET"
echo "Лог stdout:    $SOCKET_DIR/daemon.stdout.log"
