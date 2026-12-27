#!/bin/bash
# Сборка prime-agent (fast-release) + установка в ~/bin/ для bb ACP bridge.
# Не трогает демон — безопасно запускать инлайн из bash() агента.
# Использует install-prime-agent.sh для атомарной установки (cat→tmp→codesign→mv + verify).
set -euo pipefail

# Очистка внутренних env vars (как в run-rust-daemon.sh)
while IFS='=' read -r name _; do
  case "$name" in
    PRIME_AGENT_INTERNAL_*) unset "$name" ;;
  esac
done < <(env)
unset PRIME_AGENT_KERNEL_OWNER_PID PRIME_AGENT_SESSION_DIR 2>/dev/null || true

WORKTREE="$HOME/Development/prime-agent-v0.10"
PROFILE="${PROFILE:-fast-release}"

case "$PROFILE" in
  release)
    BIN="$WORKTREE/target/release/prime-agent"
    BUILD=(cargo build --release -p pa-cli --bin prime-agent)
    ;;
  fast-release|*)
    BIN="$WORKTREE/target/fast-release/prime-agent"
    BUILD=(cargo build --profile fast-release -p pa-cli --bin prime-agent)
    ;;
esac

cd "$WORKTREE"
echo "=== Сборка ($PROFILE) ==="
if command -v sccache >/dev/null 2>&1; then
  RUSTC_WRAPPER=sccache "${BUILD[@]}"
else
  "${BUILD[@]}"
fi

# Атомарная установка через install-prime-agent.sh:
# cat→tmp→codesign tmp→mv tmp→dest + verify (codesign --verify + exec --version).
# Это надёжнее чем cp + codesign: cp перезаписывает in-place (тот же inode),
# и между cp и codesign есть окно с битой подписью — если в этот момент
# bb пытается спавнить тред, процесс получает SIGKILL.
SCRIPTS_DIR="$(cd "$(dirname "$0")" && pwd)"
"$SCRIPTS_DIR/install-prime-agent.sh" "$BIN" "$HOME/bin/prime-agent"
"$SCRIPTS_DIR/install-prime-agent.sh" "$BIN" "$HOME/bin/prime-agent-rust-bb"

echo "build+install OK ($PROFILE): $(date)"
