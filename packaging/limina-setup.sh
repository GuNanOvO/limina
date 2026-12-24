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

# The desktop toggle changes boot-time startup, not the current session.
# Running service processes are left alone until the user fully quits Limina.
if [ "${1:-}" = "--autostart" ]; then
    mode="${2:-}"
    case "$mode" in
        on|off) ;;
        *)
            echo "usage: limina-setup --autostart on|off" >&2
            exit 2
            ;;
    esac
    if ! command -v systemctl >/dev/null 2>&1; then
        echo "limina-setup: systemctl is unavailable" >&2
        exit 1
    fi
    if [ "$mode" = on ]; then
        systemctl enable limina-helper.socket limina-system.service
    else
        systemctl disable limina-system.service limina-helper.socket
    fi
    [ -S "/run/user/$TARGET_UID/bus" ] || {
        echo "limina-setup: user systemd bus is unavailable for $TARGET_USER" >&2
        exit 1
    }
    if [ "$mode" = on ]; then
        sudo -u "$TARGET_USER" env \
            XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
            systemctl --user enable limina-agent.service limina-bridge.service
    else
        sudo -u "$TARGET_USER" env \
            XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
            systemctl --user disable limina-agent.service limina-bridge.service
    fi
    exit 0
fi

SEAT="${LIMINA_SEAT:-seat0}"

# This build has no controller/controlled role. Every node uses the same
# symmetric mesh configuration; peers are added later through pairing.
ARGS="--listen [::]:29381 --pair-listen 0.0.0.0:29382 --discovery"
ENV_FILE=/etc/limina/limina.env

install -d -m755 /etc/limina
# Preserve an existing configuration so user-selected options such as
# --no-clipboard in LIMINAD_ARGS survive re-running setup. Only create missing
# mandatory fields or replace empty/invalid ones.
if [ ! -f "$ENV_FILE" ]; then
    {
        echo "LIMINA_TARGET_UID=$TARGET_UID"
        echo "LIMINA_SEAT=${SEAT:-seat0}"
        echo "LIMINAD_ARGS=$ARGS"
    } >"$ENV_FILE"
    chmod 644 "$ENV_FILE"
else
    env_value() {
        sed -n "s/^$1=//p" "$ENV_FILE" | head -n 1 | tr -d '\r'
    }
    UID_VALUE="$(env_value LIMINA_TARGET_UID)"
    SEAT_VALUE="$(env_value LIMINA_SEAT)"
    ARGS_VALUE="$(env_value LIMINAD_ARGS)"

    UID_VALID=0
    case "$UID_VALUE" in
        ''|0|*[!0-9]*) ;;
        *)
            if getent passwd "$UID_VALUE" >/dev/null 2>&1; then
                UID_VALID=1
            fi
            ;;
    esac
    SEAT_VALID=0
    case "$SEAT_VALUE" in
        ''|*[!A-Za-z0-9._-]*) ;;
        *) SEAT_VALID=1 ;;
    esac
    ARGS_VALID=0
    case "$ARGS_VALUE" in
        *[![:space:]]*) ARGS_VALID=1 ;;
    esac

    if [ "$UID_VALID" = 0 ] || [ "$SEAT_VALID" = 0 ] || [ "$ARGS_VALID" = 0 ]; then
        TMP_ENV="$(mktemp "${ENV_FILE}.XXXXXX")"
        trap 'rm -f "$TMP_ENV"' EXIT
        while IFS= read -r line || [ -n "$line" ]; do
            case "$line" in
                LIMINA_TARGET_UID=*)
                    if [ "${UID_SEEN:-0}" = 0 ]; then
                        if [ "$UID_VALID" = 1 ]; then
                            printf '%s\n' "$line"
                        else
                            printf 'LIMINA_TARGET_UID=%s\n' "$TARGET_UID"
                        fi
                        UID_SEEN=1
                    fi
                    ;;
                LIMINA_SEAT=*)
                    if [ "${SEAT_SEEN:-0}" = 0 ]; then
                        if [ "$SEAT_VALID" = 1 ]; then
                            printf '%s\n' "$line"
                        else
                            printf 'LIMINA_SEAT=%s\n' "${SEAT:-seat0}"
                        fi
                        SEAT_SEEN=1
                    fi
                    ;;
                LIMINAD_ARGS=*)
                    if [ "${ARGS_SEEN:-0}" = 0 ]; then
                        if [ "$ARGS_VALID" = 1 ]; then
                            printf '%s\n' "$line"
                        else
                            printf 'LIMINAD_ARGS=%s\n' "$ARGS"
                        fi
                        ARGS_SEEN=1
                    fi
                    ;;
                *) printf '%s\n' "$line" ;;
            esac
        done <"$ENV_FILE" >"$TMP_ENV"
        [ "${UID_SEEN:-0}" = 1 ] || printf 'LIMINA_TARGET_UID=%s\n' "$TARGET_UID" >>"$TMP_ENV"
        [ "${SEAT_SEEN:-0}" = 1 ] || printf 'LIMINA_SEAT=%s\n' "${SEAT:-seat0}" >>"$TMP_ENV"
        [ "${ARGS_SEEN:-0}" = 1 ] || printf 'LIMINAD_ARGS=%s\n' "$ARGS" >>"$TMP_ENV"
        chmod 644 "$TMP_ENV"
        mv "$TMP_ENV" "$ENV_FILE"
        trap - EXIT
    fi
    chmod 644 "$ENV_FILE"
fi

# If an existing env file named a different valid desktop user, preserve that
# account for every later ownership, KWin and user-unit operation.
ENV_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' "$ENV_FILE" | head -n 1 | tr -d '\r')"
case "$ENV_UID" in
    ''|0|*[!0-9]*)
        echo "limina-setup: invalid LIMINA_TARGET_UID in $ENV_FILE" >&2
        exit 1
        ;;
esac
ENV_PASSWD="$(getent passwd "$ENV_UID" 2>/dev/null || true)"
ENV_USER="$(printf '%s\n' "$ENV_PASSWD" | cut -d: -f1)"
ENV_HOME="$(printf '%s\n' "$ENV_PASSWD" | cut -d: -f6)"
if [ -z "$ENV_USER" ] || [ "$ENV_USER" = root ] || [ -z "$ENV_HOME" ] || [ "$ENV_HOME" = / ]; then
    echo "limina-setup: LIMINA_TARGET_UID=$ENV_UID does not identify a usable desktop user" >&2
    exit 1
fi
TARGET_UID="$ENV_UID"
TARGET_USER="$ENV_USER"
TARGET_HOME="$ENV_HOME"
TARGET_GROUP="$(id -gn "$TARGET_USER")"

ensure_user_dir() {
    path="$1"
    case "$path" in
        "$TARGET_HOME"|"$TARGET_HOME"/*) ;;
        *) return 1 ;;
    esac
    [ -d "$TARGET_HOME" ] && [ ! -L "$TARGET_HOME" ] || return 1
    probe="$path"
    while [ "$probe" != "$TARGET_HOME" ] && [ "$probe" != "/" ]; do
        if [ -L "$probe" ]; then return 1; fi
        if [ -e "$probe" ] && [ ! -d "$probe" ]; then return 1; fi
        probe="${probe%/*}"
    done
    if [ ! -d "$path" ]; then
        install -d -m 0755 -o "$TARGET_USER" -g "$TARGET_GROUP" "$path"
    fi
}

systemctl daemon-reload
# Restart the socket-activated helper listener cleanly and clear any stale
# socket path. The socket unit is the only long-lived listener now; it starts
# the helper service on demand.
systemctl stop limina-helper.socket >/dev/null 2>&1 || true
# The helper socket itself is created by systemd with SocketUser=limina-helper
# and SocketGroup=limina so the limina daemon can connect; its runtime
# directory belongs to limina-helper:limina-helper.
install -d -m 0755 /run/limina-helper
chown limina-helper:limina-helper /run/limina-helper
chmod 0755 /run/limina-helper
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
    KWIN_CONFIG="$TARGET_HOME/.config"
    if ensure_user_dir "$KWIN_DIR" && ensure_user_dir "$KWIN_CONFIG"; then
        if command -v sudo >/dev/null 2>&1; then
            sudo -u "$TARGET_USER" cp -R /usr/share/limina/kwin/limina-edge/. "$KWIN_DIR/" || true
        else
            cp -R /usr/share/limina/kwin/limina-edge/. "$KWIN_DIR/" || true
        fi
        chown -R "$TARGET_USER:$TARGET_GROUP" "$KWIN_DIR"
        if command -v kwriteconfig6 >/dev/null 2>&1 && [ ! -L "$KWIN_CONFIG/kwinrc" ]; then
            if ! sudo -u "$TARGET_USER" env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                    kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true; then
                if [ ! -L "$KWIN_CONFIG/kwinrc" ]; then
                    env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                        kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
                fi
            fi
            chown "$TARGET_USER:$TARGET_GROUP" "$KWIN_CONFIG/kwinrc" 2>/dev/null || true
        fi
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
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting loadScript \
            "$TARGET_HOME/.local/share/kwin/scripts/limina-edge/contents/code/main.js" limina-edge || true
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
