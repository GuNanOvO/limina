#!/bin/sh
# Stop and disable units only on real removal. Upgrades keep running services
# alive; postinstall refreshes them after the new files land.
set -eu

case "${1:-remove}" in
    upgrade|failed-upgrade|1|2)
        exit 0
        ;;
esac

if command -v systemctl >/dev/null 2>&1; then
    systemctl disable limina-helper.socket >/dev/null 2>&1 || true
    systemctl disable limina-helper.service >/dev/null 2>&1 || true
    systemctl stop limina-system.service >/dev/null 2>&1 || true
    systemctl stop limina-helper.service >/dev/null 2>&1 || true
    systemctl stop limina-helper.socket >/dev/null 2>&1 || true
    systemctl disable limina-system.service >/dev/null 2>&1 || true
fi

# Resolve the configured target desktop user; never touch an unrelated account
# or probe "/run/user//bus" when LIMINA_TARGET_UID is empty or invalid.
TARGET_UID=""
TARGET_USER=""
TARGET_HOME=""
if [ -f /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1 | tr -d '\r')"
    case "$TARGET_UID" in
        ''|0|*[!0-9]*) TARGET_UID="" ;;
    esac
    if [ -n "$TARGET_UID" ]; then
        TARGET_PASSWD="$(getent passwd "$TARGET_UID" 2>/dev/null || true)"
        TARGET_USER="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f1)"
        TARGET_HOME="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f6)"
        if [ -z "$TARGET_USER" ] || [ "$TARGET_USER" = root ] \
            || [ -z "$TARGET_HOME" ] || [ "$TARGET_HOME" = / ]; then
            TARGET_UID=""
            TARGET_USER=""
            TARGET_HOME=""
        fi
    fi
fi

if [ -n "$TARGET_USER" ]; then
    if [ -n "$TARGET_UID" ] && [ -S "/run/user/$TARGET_UID/bus" ] \
        && command -v sudo >/dev/null 2>&1 \
        && command -v systemctl >/dev/null 2>&1; then
        run_as_target() {
            sudo -u "$TARGET_USER" env \
                HOME="$TARGET_HOME" \
                XDG_CONFIG_HOME="$TARGET_HOME/.config" \
                XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
                DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
                "$@"
        }
        run_as_target systemctl --user disable --now limina-agent.service limina-bridge.service >/dev/null 2>&1 || true
        if command -v qdbus6 >/dev/null 2>&1; then
            run_as_target qdbus6 org.kde.KWin /Scripting unloadScript limina-edge >/dev/null 2>&1 || true
        fi
    fi

    KWIN_CONFIG="$TARGET_HOME/.config"
    if command -v kwriteconfig6 >/dev/null 2>&1; then
        if command -v sudo >/dev/null 2>&1; then
            sudo -u "$TARGET_USER" env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                kwriteconfig6 --file kwinrc --group Plugins \
                --key limina-edgeEnabled --delete >/dev/null 2>&1 || true
        else
            env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                kwriteconfig6 --file kwinrc --group Plugins \
                --key limina-edgeEnabled --delete >/dev/null 2>&1 || true
        fi
    fi
    rm -rf "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
fi
