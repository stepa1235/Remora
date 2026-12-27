#!/bin/sh
set -eu
cd "$(dirname "$0")"
if [ -f Cargo.toml ]; then
    cargo build --release --locked
    client="${CARGO_TARGET_DIR:-target}/release/remora"
else
    client=./remora
    test -x "$client"
fi
bin="$HOME/.local/bin/remora"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
install -Dm755 "$client" "$bin.new"
mv "$bin.new" "$bin"
install -Dm644 assets/remora.svg "$data/icons/hicolor/scalable/apps/remora.svg"
mkdir -p "$data/applications"
cat > "$data/applications/remora.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Remora
Comment=Share and control desktops with permission
Comment[ru]=Просмотр экрана и управление с разрешения владельца
Exec="$bin"
Icon=remora
Terminal=false
Categories=Network;RemoteAccess;
DESKTOP
if command -v update-desktop-database >/dev/null; then
    update-desktop-database "$data/applications"
fi
