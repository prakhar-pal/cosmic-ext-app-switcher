#!/usr/bin/env bash
# Stop via the protocol and wait for ownership release; never match process names.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
for controller in "${SWITCHER_CONTROL:-}" "$INSTALL_DIR/cosmic-ext-app-switcher" "$SCRIPT_DIR/../target/release/cosmic-ext-app-switcher"; do
    [ -n "$controller" ] && [ -x "$controller" ] || continue
    if "$controller" --help 2>/dev/null | grep -q -- '--stop'; then
        "$controller" --stop
        exit $?
    fi
done
# Pre-resident versions have no --stop. They need no shutdown when idle. A live
# legacy overlay must close before replacing/removing its executable.
if [ -S "${XDG_RUNTIME_DIR:-/tmp}/cosmic-ext-app-switcher.sock" ]; then
    echo 'Cannot stop this older switcher: close its overlay and retry, or rebuild the control binary.' >&2
    exit 1
fi
