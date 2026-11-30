#!/bin/sh
# Build and install parsnip for the current user.
# KWin only grants ScreenShot2 / zkde_screencast to binaries named by an installed
# .desktop file, so the Exec path must be the absolute path of the installed binary.
set -eu
cd "$(dirname "$0")"
cargo build --release
BIN="$HOME/.local/bin/parsnip"
APPS="$HOME/.local/share/applications"
mkdir -p "$HOME/.local/bin" "$APPS"
install -m755 target/release/parsnip "$BIN.new" && mv -f "$BIN.new" "$BIN"
sed "s|@BIN@|$BIN|g" data/parsnip.desktop > "$APPS/parsnip.desktop"
kbuildsycoca6 >/dev/null 2>&1 || true
echo "installed $BIN"
