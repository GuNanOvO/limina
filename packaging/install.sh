#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

TARGET_USER="${SUDO_USER:-$USER}"
if [ "$TARGET_USER" = "root" ]; then
    echo "Run this installer through sudo from the desktop user, not as root directly." >&2
    exit 1
fi
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"
TARGET_UID="$(id -u "$TARGET_USER")"
TARGET_GID="$(id -g "$TARGET_USER")"

if [ ! -x target/release/liminad ] || [ ! -x target/release/limina ] \
    || [ ! -x target/release/limina-bridge ] || [ ! -x target/release/limina-agent ] \
    || [ ! -x target/release/limina-helper ]; then
    CARGO="${CARGO:-$(command -v cargo 2>/dev/null || true)}"
    CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"
    "$CARGO" build --release -p liminad -p limina-cli -p limina-bridge -p limina-agent -p limina-helper
fi

sudo groupadd --system limina-helper 2>/dev/null || true
sudo groupadd --system limina 2>/dev/null || true
sudo usermod -aG limina "$TARGET_USER"

sudo install -Dm755 target/release/liminad /usr/local/bin/liminad
sudo install -Dm755 target/release/limina /usr/local/bin/limina
sudo install -Dm755 target/release/limina-bridge /usr/local/bin/limina-bridge
sudo install -Dm755 target/release/limina-agent /usr/local/bin/limina-agent
sudo install -Dm755 target/release/limina-helper /usr/local/libexec/limina-helper

sudo install -Dm644 packaging/udev/70-limina.rules /etc/udev/rules.d/70-limina.rules
sudo install -Dm644 packaging/systemd/limina-helper.service /etc/systemd/system/limina-helper.service
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=input --action=change

install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.config/systemd/user"
install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
install -Dm644 -o "$TARGET_USER" -g "$TARGET_GID" packaging/systemd/limina.service "$TARGET_HOME/.config/systemd/user/limina.service"
install -Dm644 -o "$TARGET_USER" -g "$TARGET_GID" packaging/systemd/limina-bridge.service "$TARGET_HOME/.config/systemd/user/limina-bridge.service"
install -Dm644 -o "$TARGET_USER" -g "$TARGET_GID" packaging/systemd/limina-agent.service "$TARGET_HOME/.config/systemd/user/limina-agent.service"
cp -r assets/kwin/limina/. "$TARGET_HOME/.local/share/kwin/scripts/limina-edge/"
chown -R "$TARGET_USER:$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"

if [ ! -f "$TARGET_HOME/.config/limina/daemon.env" ]; then
    install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.config/limina"
    install -Dm600 -o "$TARGET_USER" -g "$TARGET_GID" packaging/daemon.env.example "$TARGET_HOME/.config/limina/daemon.env"
    echo "Edit $TARGET_HOME/.config/limina/daemon.env before starting limina.service"
fi

sudo systemctl daemon-reload
sudo systemctl enable --now limina-helper

cat <<EOF

Limina system files installed for $TARGET_USER.

Now log out and back in (required for the new 'limina' group), then run:

  systemctl --user daemon-reload
  systemctl --user enable --now limina-bridge
  systemctl --user enable --now limina-agent
  systemctl --user enable --now limina
  kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true
  qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure

Check the helper:
  systemctl status limina-helper
  limina status
EOF
