#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [ ! -x target/release/liminad ] || [ ! -x target/release/limina ] \
    || [ ! -x target/release/limina-bridge ] || [ ! -x target/release/limina-helper ]; then
    CARGO="${CARGO:-$(command -v cargo 2>/dev/null || true)}"
    CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"
    "$CARGO" build --release -p liminad -p limina-cli -p limina-bridge -p limina-helper
fi

sudo groupadd --system limina-helper 2>/dev/null || true
sudo groupadd --system limina 2>/dev/null || true
sudo usermod -aG limina "$USER"

sudo install -Dm755 target/release/liminad /usr/local/bin/liminad
sudo install -Dm755 target/release/limina /usr/local/bin/limina
sudo install -Dm755 target/release/limina-bridge /usr/local/bin/limina-bridge
sudo install -Dm755 target/release/limina-helper /usr/local/libexec/limina-helper

sudo install -Dm644 packaging/udev/70-limina.rules /etc/udev/rules.d/70-limina.rules
sudo install -Dm644 packaging/systemd/limina-helper.service /etc/systemd/system/limina-helper.service
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=input --action=change

install -Dm644 packaging/systemd/limina.service "$HOME/.config/systemd/user/limina.service"
install -Dm644 packaging/systemd/limina-bridge.service "$HOME/.config/systemd/user/limina-bridge.service"
install -d "$HOME/.local/share/kwin/scripts/limina-edge"
cp -r assets/kwin/limina/. "$HOME/.local/share/kwin/scripts/limina-edge/"

if [ ! -f "$HOME/.config/limina/daemon.env" ]; then
    install -Dm600 packaging/daemon.env.example "$HOME/.config/limina/daemon.env"
    echo "Edit $HOME/.config/limina/daemon.env before starting limina.service"
fi

sudo systemctl daemon-reload
sudo systemctl enable --now limina-helper
systemctl --user daemon-reload
systemctl --user enable --now limina-bridge

kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true 2>/dev/null || true
qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure 2>/dev/null || true

echo "Limina installed. Re-login for the limina group, then start limina.service."
