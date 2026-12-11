#!/usr/bin/env bash
# First-run configuration for an installed .deb package.
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this through sudo or pkexec from the desktop user." >&2
    exit 1
fi

TARGET_USER="${LIMINA_TARGET_USER:-${SUDO_USER:-}}"
if [ -z "$TARGET_USER" ] && [ -n "${PKEXEC_UID:-}" ]; then
    TARGET_USER="$(getent passwd "$PKEXEC_UID" | cut -d: -f1)"
fi
if [ -z "$TARGET_USER" ] || [ "$TARGET_USER" = root ]; then
    echo "Run via sudo or pkexec from the desktop user, or set LIMINA_TARGET_USER." >&2
    exit 1
fi
TARGET_UID="$(id -u "$TARGET_USER")"
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"
TARGET_GROUP="$(id -gn "$TARGET_USER")"

SEAT="${LIMINA_SEAT:-seat0}"

# This build has no controller/controlled role. Every node uses the same
# symmetric mesh configuration; peers are added later through pairing.
ARGS="--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery"

install -d -m755 /etc/limina
{
    echo "LIMINA_TARGET_UID=$TARGET_UID"
    echo "LIMINA_SEAT=${SEAT:-seat0}"
    echo "LIMINAD_ARGS=$ARGS"
} >/etc/limina/limina.env
chmod 644 /etc/limina/limina.env

systemctl daemon-reload
# Migrate away from the old directly started helper. Its process owns the
# listen path until it stops, so clear the stale socket before the socket
# unit takes over. The socket unit is the only long-lived listener now.
systemctl disable limina-helper.service >/dev/null 2>&1 || true
systemctl stop limina-helper.service >/dev/null 2>&1 || true
systemctl stop limina-helper.socket >/dev/null 2>&1 || true
install -d -m755 /run/limina-helper
rm -f /run/limina-helper/helper.sock 2>/dev/null || true
systemctl enable limina-helper.socket
systemctl start limina-helper.socket
# Do not start limina-helper.service here: the socket unit starts it when
# liminad connects, and it should not stay running without a client.
systemctl enable limina-system.service
systemctl reset-failed limina-system.service 2>/dev/null || true
if ! systemctl restart limina-system.service; then
    echo "limina-setup: limina-system.service failed to start" >&2
    systemctl status --no-pager limina-system.service 2>&1 | tail -20 >&2 || true
    exit 1
fi
if ! systemctl is-active --quiet limina-system.service; then
    echo "limina-setup: limina-system.service is not active" >&2
    systemctl status --no-pager limina-system.service 2>&1 | tail -20 >&2 || true
    exit 1
fi
# The unit's ExecStartPost chowns this socket, but it can race the daemon's
# bind. Wait for it and enforce ownership here before the GUI connects.
i=0
while [ ! -S /run/limina/control.sock ] && [ "$i" -lt 100 ]; do
    i=$((i + 1))
    sleep 0.05
done
if [ ! -S /run/limina/control.sock ]; then
    echo "limina-setup: limina-system.service did not create /run/limina/control.sock" >&2
    systemctl status --no-pager limina-system.service 2>&1 | tail -20 >&2 || true
    exit 1
fi
chown "$TARGET_UID" /run/limina/control.sock

if [ -d /usr/share/limina/kwin/limina-edge ]; then
    KWIN_DIR="$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
    install -d -o "$TARGET_USER" -g "$TARGET_GROUP" "$KWIN_DIR"
    cp -r /usr/share/limina/kwin/limina-edge/. "$KWIN_DIR/"
    chown -R "$TARGET_USER:$TARGET_GROUP" "$KWIN_DIR"
    if command -v kwriteconfig6 >/dev/null 2>&1; then
        KWIN_CONFIG="$TARGET_HOME/.config"
        install -d -m755 -o "$TARGET_USER" -g "$TARGET_GROUP" "$KWIN_CONFIG"
        if ! sudo -u "$TARGET_USER" env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true; then
            env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
        fi
        chown "$TARGET_USER:$TARGET_GROUP" "$KWIN_CONFIG/kwinrc" 2>/dev/null || true
    fi
fi

if [ -S "/run/user/$TARGET_UID/bus" ]; then
    USER_ENV=(XDG_RUNTIME_DIR="/run/user/$TARGET_UID" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus")
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user daemon-reload || true
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user enable --now limina-agent limina-bridge || true
    # GNOME Shell only rescans the system extension directory at login, so a
    # running shell may reject this on a fresh install. The setting persists
    # once the extension is visible; other desktops and headless installs
    # never take this path because they have no gnome-shell process.
    if [ -d /usr/share/gnome-shell/extensions/limina@limina.dev ] \
        && command -v gnome-extensions >/dev/null 2>&1 \
        && pgrep -u "$TARGET_UID" -x gnome-shell >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" \
            gnome-extensions enable limina@limina.dev >/dev/null 2>&1 || true
    fi
    if command -v qdbus6 >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting unloadScript limina-edge || true
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting start || true
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure || true
    fi
fi

cat <<MSG

Limina node configured for $TARGET_USER.
The tray and edge bridge were started if a graphical session bus was present.
Verify with:
  systemctl --user status limina-agent limina-bridge
  limina status

Open Pair device in any node's tray to show a code, then enter it on another
node. Every node captures its local keyboard and pointer; the logical focus
moves when the pointer crosses a configured screen edge.
MSG
