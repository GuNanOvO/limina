#!/usr/bin/env bash
# First-run configuration for an installed .deb package.
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this through sudo from the desktop user." >&2
    exit 1
fi
TARGET_USER="${SUDO_USER:-${LIMINA_TARGET_USER:-}}"
if [ -z "$TARGET_USER" ] || [ "$TARGET_USER" = root ]; then
    echo "Set LIMINA_TARGET_USER or run via sudo from the desktop user." >&2
    exit 1
fi
TARGET_UID="$(id -u "$TARGET_USER")"
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"
TARGET_GROUP="$(id -gn "$TARGET_USER")"

# The control socket is chowned to the desktop UID by the unit's
# ExecStartPost, so no group re-login is required.

ROLE="${LIMINA_ROLE:-}"
PEER="${LIMINA_PEER:-}"
SEAT="${LIMINA_SEAT:-}"
REMOTE_UNLOCK="${LIMINA_REMOTE_UNLOCK:-}"
REQUIRE_ARM="${LIMINA_REQUIRE_ARM:-}"
AUTO_ENABLE="${LIMINA_AUTO_ENABLE:-}"
if [ -t 0 ] && [ -z "${LIMINA_NONINTERACTIVE:-}" ]; then
    [ -n "$ROLE" ] || read -r -p "Role [controlling/controlled]: " ROLE
    case "$ROLE" in
        controlling|controller) ROLE=controlling ;;
        controlled) ;;
        *) echo "unknown role" >&2; exit 1 ;;
    esac
    if [ "$ROLE" = controlling ]; then
        [ -n "$PEER" ] || read -r -p "Controlled address (host:7381): " PEER
        [ -n "$PEER" ] || { echo "peer address required" >&2; exit 1; }
    fi
    [ -n "$SEAT" ] || SEAT=seat0
    read -r -p "logind seat [$SEAT]: " SEAT_INPUT
    SEAT="${SEAT_INPUT:-$SEAT}"
    read -r -p "Allow remote unlock? [y/N]: " REMOTE_UNLOCK
    read -r -p "Enable input automatically at boot (less safe)? [y/N]: " AUTO_ENABLE
    if [ "$ROLE" = controlled ]; then
        read -r -p "Require local arm before remote focus? [y/N]: " REQUIRE_ARM
    fi
fi

ARGS="--role $ROLE"
if [ "$ROLE" = controlling ]; then
    ARGS="$ARGS --connect $PEER"
else
    ARGS="$ARGS --listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382"
fi
case "$REMOTE_UNLOCK" in y|Y|yes|YES|1|true) ARGS="$ARGS --allow-remote-unlock" ;; esac
case "$AUTO_ENABLE" in y|Y|yes|YES|1|true) ARGS="$ARGS --allow-unenabled" ;; esac
if [ "$ROLE" = controlled ]; then
    case "$REQUIRE_ARM" in y|Y|yes|YES|1|true) ARGS="$ARGS --require-arm" ;; esac
fi

install -d -m755 /etc/limina
{
    echo "LIMINA_TARGET_UID=$TARGET_UID"
    echo "LIMINA_SEAT=${SEAT:-seat0}"
    echo "LIMINAD_ARGS=$ARGS"
} >/etc/limina/limina.env
chmod 644 /etc/limina/limina.env

systemctl daemon-reload
systemctl enable limina-helper.service
systemctl restart limina-helper.service
systemctl enable limina-system.service
systemctl restart limina-system.service

if [ -d /usr/share/limina/kwin/limina-edge ]; then
    KWIN_DIR="$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
    install -d -o "$TARGET_USER" -g "$TARGET_GROUP" "$KWIN_DIR"
    cp -r /usr/share/limina/kwin/limina-edge/. "$KWIN_DIR/"
    chown -R "$TARGET_USER:$TARGET_GROUP" "$KWIN_DIR"
    if command -v kwriteconfig6 >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
    fi
fi

if [ -S "/run/user/$TARGET_UID/bus" ]; then
    USER_ENV=(XDG_RUNTIME_DIR="/run/user/$TARGET_UID" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus")
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user daemon-reload || true
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user enable --now limina-agent limina-bridge || true
    if command -v qdbus6 >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure || true
    fi
fi

cat <<MSG

Limina configured for $TARGET_USER ($ROLE).
The tray and edge bridge were started if a graphical session bus was present.
Verify with:
  systemctl --user status limina-agent limina-bridge
  limina status

On a controlled machine open the tray and press "Enable input" once per boot;
pairing alone does not forward input. On the controller, pair through the tray
and cross a screen edge (the KWin edge plugin is installed for $TARGET_USER).
MSG
