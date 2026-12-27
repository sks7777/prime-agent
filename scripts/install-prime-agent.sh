#!/bin/bash
# Signature-safe install of a locally built prime-agent binary on macOS.
#
# Usage:
#   scripts/install-prime-agent.sh <source> <destination>
#   scripts/install-prime-agent.sh target/fast-release/prime-agent ~/bin/prime-agent
#   scripts/install-prime-agent.sh target/fast-release/prime-agent ~/bin/prime-agent-rust-bb
#
# WHY NOT `cp <source> <destination>` when the destination already exists:
#   cp overwrites the destination's bytes in place (same inode). A Mach-O
#   whose bytes changed under its ad-hoc signature has an INVALID signature,
#   and macOS taskgated then SIGKILLs every new exec of it with
#   "Code Signature Invalid" — while processes already running from the old
#   image keep working. The breakage is invisible until the next client or
#   bb launch and looks like "prime-agent won't start" or
#   "ACP agent exited (code null, signal SIGKILL)".
#
# THE FIX: write a NEW file, re-sign it ad-hoc, then `mv` over the
# destination (inode replacement), and verify by actually executing it.
#
# Completion criteria (both must pass before you call this step done):
#   1. `codesign --verify <destination>` succeeds.
#   2. `<destination> --version` prints a version and exits 0.
set -euo pipefail

usage() { echo "usage: $0 <source> <destination>" >&2; exit 2; }
[ $# -eq 2 ] || usage

SRC="$1"
DEST="$2"
[ -f "$SRC" ] || { echo "$0: source not found: $SRC" >&2; exit 1; }

# Copy by inode replacement: never in place, so a half-written or
# signature-broken file can never appear at the destination path.
TMP="$DEST.new.$$"
mkdir -p "$(dirname "$DEST")"
cat "$SRC" > "$TMP"
chmod +x "$TMP"
# macOS kills unsigned/invalidly-signed executables with SIGKILL; after any
# byte movement the ad-hoc signature must be recreated.
codesign --force --sign - "$TMP"
mv "$TMP" "$DEST"

# Verify: signature AND exec. A replaced file that codesign accepts but
# taskgated still kills is exactly the failure this script exists to prevent.
if ! codesign --verify "$DEST"; then
  echo "$0: FAIL: signature invalid after install: $DEST" >&2
  exit 1
fi
if ! "$DEST" --version >/dev/null 2>&1; then
  echo "$0: FAIL: $DEST --version did not run (killed? run: codesign --verify -vv \"$DEST\" and check ~/Library/Logs/DiagnosticReports)" >&2
  exit 1
fi
echo "installed $SRC -> $DEST (signature verified, exec verified)"
