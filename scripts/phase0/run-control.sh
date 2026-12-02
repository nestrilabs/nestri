#!/usr/bin/env bash
# umu-run must start in the game's own directory: the title resolves its data
# folder relative to the working directory.
set -euo pipefail
: "${GAME:?GAME must be set}"
cd "$(dirname "$GAME")"
exec /usr/bin/umu-run "$(basename "$GAME")"
