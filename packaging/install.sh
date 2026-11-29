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
if ! id limina >/dev/null 2>&1; then
    sudo useradd --system --gid limina --home-dir /var/lib/limina \
        --no-create-home --shell /usr/sbin/nologin limina
fi
sudo usermod -aG limina "$TARGET_USER"

sudo install -Dm755 target/release/liminad /usr/local/bin/liminad
sudo install -Dm755 target/release/limina /usr/local/bin/limina
sudo install -Dm755 target/release/limina-bridge /usr/local/bin/limina-bridge
sudo install -Dm755 target/release/limina-agent /usr/local/bin/limina-agent
sudo install -Dm755 target/release/limina-helper /usr/local/libexec/limina-helper

sudo install -Dm644 packaging/udev/70-limina.rules /etc/udev/rules.d/70-limina.rules
sudo install -Dm644 packaging/systemd/limina-helper.service /etc/systemd/system/limina-helper.service
sudo install -Dm644 packaging/systemd/limina-system.service /etc/systemd/system/limina-system.service
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=input --action=change

sudo install -d -m700 -o limina -g limina /var/lib/limina
sudo install -d -m755 -o limina -g limina /run/limina
sudo install -d -m755 /run/limina-helper
sudo rm -f /run/limina/helper.sock

sudo install -d -m755 /etc/limina
if [ ! -f /etc/limina/limina.env ]; then
    sudo install -m644 packaging/systemd/limina.env.example /etc/limina/limina.env
    sudo sed -i "s/^LIMINA_TARGET_UID=.*/LIMINA_TARGET_UID=$TARGET_UID/" /etc/limina/limina.env
    echo "Edit /etc/limina/limina.env (role, peer address, remote unlock) before pairing."
fi
if ! grep -q '^LIMINA_TARGET_UID=' /etc/limina/limina.env; then
    echo "LIMINA_TARGET_UID=$TARGET_UID" | sudo tee -a /etc/limina/limina.env >/dev/null
fi
if ! grep -q '^LIMINA_SEAT=' /etc/limina/limina.env; then
    echo "LIMINA_SEAT=seat0" | sudo tee -a /etc/limina/limina.env >/dev/null
fi

# Remove the old per-user daemon unit: the daemon now owns the TLS key and
# peer pins in /var/lib/limina, outside the desktop user's reach.
if [ -f "$TARGET_HOME/.config/systemd/user/limina.service" ]; then
    sudo -u "$TARGET_USER" XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
        systemctl --user disable --now limina 2>/dev/null || true
    rm -f "$TARGET_HOME/.config/systemd/user/limina.service"
fi

install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.config/systemd/user"
install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
install -Dm644 -o "$TARGET_USER" -g "$TARGET_GID" packaging/systemd/limina-bridge.service "$TARGET_HOME/.config/systemd/user/limina-bridge.service"
install -Dm644 -o "$TARGET_USER" -g "$TARGET_GID" packaging/systemd/limina-agent.service "$TARGET_HOME/.config/systemd/user/limina-agent.service"
cp -r assets/kwin/limina/. "$TARGET_HOME/.local/share/kwin/scripts/limina-edge/"
chown -R "$TARGET_USER:$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"

sudo systemctl daemon-reload
sudo systemctl enable --now limina-helper
sudo systemctl enable limina-system
sudo systemctl restart limina-system

cat <<EOF

Limina system files installed for $TARGET_USER.

Log out and back in so the new 'limina' group membership applies. Then
review /etc/limina/limina.env and pair:

  journalctl -u limina-system -f
  limina status

The daemon runs as the dedicated 'limina' system user. Its TLS key and peer
pins live in /var/lib/limina (0700, limina:limina), not in the desktop home.

Agent and edge bridge:
  systemctl --user daemon-reload
  systemctl --user enable --now limina-bridge
  systemctl --user enable --now limina-agent
  kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true
  qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure

Check the helper:
  systemctl status limina-helper
  systemctl status limina-system
