#!/usr/bin/env bash
# All installs/config writes happen under a disposable HOME with stub binaries.
set -euo pipefail
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
FIXTURE=$(mktemp -d)
trap 'rm -rf "$FIXTURE"' EXIT
export HOME="$FIXTURE/home" XDG_RUNTIME_DIR="$FIXTURE/runtime" LOG="$FIXTURE/events"
mkdir -p "$HOME/.local/bin" "$HOME/.config/cosmic" "$XDG_RUNTIME_DIR" "$FIXTURE/bin"
export PATH="$FIXTURE/bin:$PATH"
cat > "$HOME/.local/bin/cosmic-ext-app-switcher" <<'STUB'
#!/usr/bin/env bash
if [ "${1:-}" = --help ]; then echo 'usage: switcher --stop'; exit 0; fi
if [ "${1:-}" = --stop ]; then echo STOP >> "$LOG"; exit "${FAIL_STOP:-0}"; fi
exit 99
STUB
chmod +x "$HOME/.local/bin/cosmic-ext-app-switcher"

# No shortcut config and already-disabled shortcuts both still stop the resident.
bash "$REPO/scripts/disable.sh" > "$FIXTURE/disable.log" 2>&1
test "$(cat "$LOG")" = STOP
: > "$LOG"
mkdir -p "$HOME/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1"
printf '{\n}\n' > "$HOME/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/system_actions"
bash "$REPO/scripts/disable.sh" >> "$FIXTURE/disable.log" 2>&1
test "$(cat "$LOG")" = STOP

# A failed stop must preserve the binary and shortcut config during removal.
export FAIL_STOP=1
if bash "$REPO/uninstall.sh" > "$FIXTURE/uninstall.log" 2>&1; then
    echo 'uninstall incorrectly succeeded after failed stop' >&2; exit 1
fi
test -x "$HOME/.local/bin/cosmic-ext-app-switcher"
unset FAIL_STOP
bash "$REPO/uninstall.sh" >> "$FIXTURE/uninstall.log" 2>&1
test ! -e "$HOME/.local/bin/cosmic-ext-app-switcher"

# Execute make install in a tiny fixture checkout with a new control binary and
# an old installed binary that cannot understand --stop. No cargo/network runs.
PROJECT="$FIXTURE/project"
mkdir -p "$PROJECT/target/release" "$PROJECT/applet/data" "$PROJECT/scripts"
cp "$REPO/Makefile" "$PROJECT/Makefile"
cp "$REPO/scripts/"*.sh "$PROJECT/scripts/"
cp "$REPO/applet/data/io.github.cosmic-ext-applet-app-switcher.desktop" "$PROJECT/applet/data/"
cp "$REPO/applet/data/io.github.cosmic-ext-applet-app-switcher-symbolic.svg" "$PROJECT/applet/data/"
cat > "$PROJECT/target/release/cosmic-ext-app-switcher" <<'STUB'
#!/usr/bin/env bash
if [ "${1:-}" = --help ]; then echo --stop; exit 0; fi
test "${1:-}" = --stop
echo NEW_STOP >> "$LOG"
exit "${FAIL_STOP:-0}"
STUB
printf '#!/bin/sh\nexit 0\n' > "$PROJECT/target/release/cosmic-ext-applet-app-switcher"
printf '#!/bin/sh\nexit 0\n' > "$FIXTURE/bin/cargo"
printf '#!/bin/sh\nexit 0\n' > "$FIXTURE/bin/gtk-update-icon-cache"
cat > "$FIXTURE/bin/install" <<'STUB'
#!/usr/bin/env bash
echo INSTALL >> "$LOG"
exec /usr/bin/install "$@"
STUB
chmod +x "$PROJECT/target/release/"* "$FIXTURE/bin/"*
DEST="$FIXTURE/custom-install"
mkdir -p "$DEST"
printf '#!/bin/sh\nexit 77\n' > "$DEST/cosmic-ext-app-switcher"
chmod +x "$DEST/cosmic-ext-app-switcher"
: > "$LOG"
make -s -C "$PROJECT" install INSTALL_DIR="$DEST" > "$FIXTURE/make.log" 2>&1
test "$(head -n1 "$LOG")" = NEW_STOP
test -x "$DEST/cosmic-ext-app-switcher"
export FAIL_STOP=1
BEFORE=$(sha256sum "$DEST/cosmic-ext-app-switcher")
: > "$LOG"
if make -s -C "$PROJECT" install INSTALL_DIR="$DEST" >> "$FIXTURE/make.log" 2>&1; then
    echo 'make install incorrectly succeeded after failed stop' >&2; exit 1
fi
test "$(sha256sum "$DEST/cosmic-ext-app-switcher")" = "$BEFORE"
test "$(cat "$LOG")" = NEW_STOP
unset FAIL_STOP

# The standalone installer uses a downloaded controller before touching the old
# executable. Stub curl so this test cannot make any network requests.
export DOWNLOAD_BINARY="$PROJECT/target/release/cosmic-ext-app-switcher"
cat > "$FIXTURE/bin/curl" <<'STUB'
#!/usr/bin/env bash
if [[ "$2" == https://api.github.com/* ]]; then
    printf '{"browser_download_url":"https://fixture/cosmic-ext-app-switcher-x86_64-unknown-linux-gnu"}\n'
else
    cp "$DOWNLOAD_BINARY" "$4"
fi
STUB
printf '#!/bin/sh\necho x86_64\n' > "$FIXTURE/bin/uname"
chmod +x "$FIXTURE/bin/curl" "$FIXTURE/bin/uname"
: > "$LOG"
bash "$REPO/install.sh" > "$FIXTURE/standalone.log" 2>&1
test "$(head -n1 "$LOG")" = NEW_STOP
export FAIL_STOP=1
printf '#!/bin/sh\nexit 0\n' > "$HOME/.local/bin/cosmic-app-switcher"
CONFIG="$HOME/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/system_actions"
printf '{\n WindowSwitcher: "%s/.local/bin/cosmic-app-switcher",\n Terminal: "terminal",\n}\n' "$HOME" > "$CONFIG"
OLD_BEFORE=$(sha256sum "$HOME/.local/bin/cosmic-app-switcher")
CONFIG_BEFORE=$(sha256sum "$CONFIG")
BEFORE=$(sha256sum "$HOME/.local/bin/cosmic-ext-app-switcher")
if bash "$REPO/install.sh" >> "$FIXTURE/standalone.log" 2>&1; then
    echo 'standalone installer incorrectly replaced an unresponsive resident' >&2; exit 1
fi
test "$(sha256sum "$HOME/.local/bin/cosmic-ext-app-switcher")" = "$BEFORE"
test "$(sha256sum "$HOME/.local/bin/cosmic-app-switcher")" = "$OLD_BEFORE"
test "$(sha256sum "$CONFIG")" = "$CONFIG_BEFORE"
echo 'resident lifecycle shell checks passed'
