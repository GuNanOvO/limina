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

CARGO="${CARGO:-$(command -v cargo 2>/dev/null || true)}"
CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"

# Always relink the bridge alone. eframe/winit enable wayland-sys' system
# client feature, so building it in the same cargo invocation as limina-agent
# would make the bridge dlopen libwayland instead of using the pure Rust
# backend. Cargo caches this when nothing changed.
"$CARGO" build --release -p limina-bridge
if "$CARGO" tree -p limina-bridge -e features -i wayland-sys 2>/dev/null \
    | grep -q 'wayland-sys feature "client"'; then
    echo "error: limina-bridge selected the system libwayland backend" >&2
    exit 1
fi
if [ ! -x target/release/limina-node ] || [ ! -x target/release/limina ] \
    || [ ! -x target/release/limina-helper ]; then
    "$CARGO" build --release -p limina-node -p limina-cli -p limina-helper
fi
if [ ! -x target/release/limina-agent ]; then
    "$CARGO" build --release -p limina-agent
fi

sudo groupadd --system limina-helper 2>/dev/null || true
sudo groupadd --system limina 2>/dev/null || true
if ! id limina >/dev/null 2>&1; then
    sudo useradd --system --gid limina --home-dir /var/lib/limina \
        --no-create-home --shell /usr/sbin/nologin limina
fi
if ! id limina-helper >/dev/null 2>&1; then
    sudo useradd --system --gid limina-helper --home-dir /var/lib/limina-helper \
        --no-create-home --shell /usr/sbin/nologin limina-helper
fi

sudo install -Dm755 target/release/limina-node /usr/local/bin/liminad
sudo install -Dm755 target/release/limina /usr/local/bin/limina
sudo install -Dm755 target/release/limina-bridge /usr/local/bin/limina-bridge
sudo install -Dm755 target/release/limina-agent /usr/local/bin/limina-agent
sudo install -Dm755 target/release/limina-helper /usr/local/libexec/limina-helper
sudo install -Dm755 packaging/limina-setup.sh /usr/bin/limina-setup
sudo ln -sf ../../bin/limina-setup /usr/local/bin/limina-setup
sudo ln -sf ../../bin/limina-setup /usr/local/sbin/limina-setup

sudo install -Dm644 packaging/udev/70-limina.rules /etc/udev/rules.d/70-limina.rules
sudo install -Dm644 packaging/modules-load/limina.conf /etc/modules-load.d/limina.conf
sudo install -Dm644 packaging/systemd/limina-helper.service /etc/systemd/system/limina-helper.service
sudo install -Dm644 packaging/systemd/limina-helper.socket /etc/systemd/system/limina-helper.socket
sudo install -Dm644 packaging/systemd/limina-system.service /etc/systemd/system/limina-system.service
sudo install -Dm644 packaging/tmpfiles/limina.conf /etc/tmpfiles.d/limina.conf
sudo install -Dm644 packaging/desktop/limina-agent.desktop /usr/share/applications/limina-agent.desktop
sudo install -Dm644 assets/branding/limina-logo.svg /usr/share/icons/hicolor/scalable/apps/limina.svg
sudo install -Dm755 packaging/limina-askpass.sh /usr/lib/limina/limina-askpass
sudo install -d -m755 /usr/share/gnome-shell/extensions/limina@limina.dev
sudo install -m644 assets/gnome-shell/limina@limina.dev/metadata.json \
    assets/gnome-shell/limina@limina.dev/extension.js \
    assets/gnome-shell/limina@limina.dev/geometry.js \
    /usr/share/gnome-shell/extensions/limina@limina.dev/
sudo systemd-tmpfiles --create /etc/tmpfiles.d/limina.conf || true
sudo /sbin/modprobe uinput || true
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=input --action=change
sudo udevadm trigger --name-match=/dev/uinput --action=change || true

sudo install -d -m700 -o limina -g limina /var/lib/limina
sudo install -d -m755 -o limina -g limina /run/limina
sudo install -d -m755 -o limina-helper -g limina-helper /run/limina-helper

sudo install -d -m755 /etc/limina
if [ ! -f /etc/limina/limina.env ]; then
    SEAT="${LIMINA_SEAT:-seat0}"
    if [ -t 0 ] && [ -z "${LIMINA_NONINTERACTIVE:-}" ]; then
        read -r -p "logind seat [$SEAT]: " SEAT_INPUT
        SEAT="${SEAT_INPUT:-$SEAT}"
    fi
    {
        echo "LIMINA_TARGET_UID=$TARGET_UID"
        echo "LIMINA_SEAT=$SEAT"
        echo "LIMINAD_ARGS=--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery"
    } | sudo tee /etc/limina/limina.env >/dev/null
    echo "Wrote /etc/limina/limina.env for symmetric node $TARGET_USER."
fi
if grep -q -- '--role' /etc/limina/limina.env; then
    SEAT="$(sed -n 's/^LIMINA_SEAT=//p' /etc/limina/limina.env | head -1)"
    {
        echo "LIMINA_TARGET_UID=$TARGET_UID"
        echo "LIMINA_SEAT=${SEAT:-seat0}"
        echo "LIMINAD_ARGS=--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery"
    } | sudo tee /etc/limina/limina.env >/dev/null
    sudo rm -f /var/lib/limina/peers.toml /var/lib/limina/peers.lock /var/lib/limina/layout.json
    echo "Migrated the old role configuration; pair the nodes again."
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

if command -v kwriteconfig6 >/dev/null 2>&1; then
    KWIN_CONFIG="$TARGET_HOME/.config"
    install -d -m755 -o "$TARGET_USER" -g "$TARGET_GID" "$KWIN_CONFIG"
    if ! sudo -u "$TARGET_USER" env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
            kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true; then
        env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
            kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
    fi
    chown "$TARGET_USER:$TARGET_GID" "$KWIN_CONFIG/kwinrc" 2>/dev/null || true
fi
if [ -S "/run/user/$TARGET_UID/bus" ]; then
    USER_ENV=(XDG_RUNTIME_DIR="/run/user/$TARGET_UID" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus")
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user daemon-reload || true
    if command -v qdbus6 >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting unloadScript limina-edge || true
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting start || true
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure || true
    fi
    # System extensions are rescanned by GNOME Shell at login. Enabling is
    # still attempted for a running GNOME session; a shell that has not seen
    # the new directory yet rejects it, and the setting is picked up after
    # the next login.
    if [ -d /usr/share/gnome-shell/extensions/limina@limina.dev ] \
        && command -v gnome-extensions >/dev/null 2>&1 \
        && pgrep -u "$TARGET_UID" -x gnome-shell >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" \
            gnome-extensions enable limina@limina.dev >/dev/null 2>&1 || true
    fi
fi

sudo systemctl daemon-reload

cat <<EOF

Limina system files installed for $TARGET_USER.

The control socket is owned by $TARGET_USER, so no group re-login is needed.
Review /etc/limina/limina.env and pair:

  journalctl -u limina-system -f
  limina status

The daemon runs as the dedicated 'limina' system user. Its TLS key and peer
pins live in /var/lib/limina (0700, limina:limina), not in the desktop home.

Services installed but not enabled or started. Start them explicitly:

  systemctl --user daemon-reload
  systemctl --user start limina-bridge limina-agent

The helper is socket-activated:
  systemctl status limina-helper.socket
  systemctl status limina-helper
  systemctl status limina-system
