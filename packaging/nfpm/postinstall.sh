#!/bin/sh
# Idempotent post-install/upgrade hook shared by .deb, .rpm, and Arch.
set -eu

NOLOGIN="$(command -v nologin || true)"
[ -n "$NOLOGIN" ] || NOLOGIN=/usr/sbin/nologin

ensure_group() {
    name="$1"
    if command -v getent >/dev/null 2>&1; then
        if getent group "$name" >/dev/null 2>&1; then return 0; fi
    else
        if id -g "$name" >/dev/null 2>&1; then return 0; fi
    fi
    groupadd --system "$name"
}

ensure_user() {
    name="$1"
    group="$2"
    home="$3"
    if command -v getent >/dev/null 2>&1; then
        if getent passwd "$name" >/dev/null 2>&1; then return 0; fi
    else
        if id -u "$name" >/dev/null 2>&1; then return 0; fi
    fi
    useradd --system --gid "$group" --home-dir "$home" \
        --no-create-home --shell "$NOLOGIN" "$name"
}

if command -v systemd-sysusers >/dev/null 2>&1; then
    systemd-sysusers /usr/lib/sysusers.d/limina.conf >/dev/null 2>&1 || true
fi

ensure_group limina-helper
ensure_group limina
ensure_user limina limina /var/lib/limina
ensure_user limina-helper limina-helper /var/lib/limina-helper

install -d -m 0700 /var/lib/limina
install -d -m 0755 /run/limina
install -d -m 0755 /run/limina-helper
install -d -m 0755 /etc/limina
# rpm-ostree defers intercepted useradd/groupadd calls to the next boot. Make
# the scriptlet idempotent when the accounts are not materialized yet; the
# installed tmpfiles rule repairs ownership on first boot.
if id -u limina >/dev/null 2>&1; then
    chown -R limina:limina /var/lib/limina
    chown limina:limina /run/limina
fi
if id -u limina-helper >/dev/null 2>&1; then
    chown limina-helper:limina-helper /run/limina-helper
fi
chmod 0700 /var/lib/limina
chmod 0755 /run/limina /run/limina-helper

if command -v systemd-tmpfiles >/dev/null 2>&1; then
    systemd-tmpfiles --create /usr/lib/tmpfiles.d/limina.conf >/dev/null 2>&1 || true
fi

/sbin/modprobe uinput >/dev/null 2>&1 || true

if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    udevadm trigger --subsystem-match=input --action=change >/dev/null 2>&1 || true
    udevadm trigger --name-match=/dev/uinput --action=change >/dev/null 2>&1 || true
fi

# Resolve the configured desktop user once. An empty/invalid LIMINA_TARGET_UID
# must never fall back to UID 1000 and touch an unrelated account or probe
# "/run/user//bus".
TARGET_UID=""
TARGET_USER=""
TARGET_HOME=""
TARGET_GROUP=""
if [ -f /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1 | tr -d '\r')"
    case "$TARGET_UID" in
        ''|0|*[!0-9]*) TARGET_UID="" ;;
    esac
    if [ -n "$TARGET_UID" ]; then
        TARGET_PASSWD="$(getent passwd "$TARGET_UID" 2>/dev/null || true)"
        TARGET_USER="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f1)"
        TARGET_HOME="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f6)"
        if [ -n "$TARGET_USER" ] && [ "$TARGET_USER" != root ] \
            && [ -n "$TARGET_HOME" ] && [ "$TARGET_HOME" != / ]; then
            TARGET_GROUP="$(id -gn "$TARGET_USER" 2>/dev/null || true)"
        else
            TARGET_UID=""
            TARGET_USER=""
            TARGET_HOME=""
            TARGET_GROUP=""
        fi
    fi
fi

run_as_target() {
    sudo -u "$TARGET_USER" env \
        HOME="$TARGET_HOME" \
        XDG_CONFIG_HOME="$TARGET_HOME/.config" \
        XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
        "$@"
}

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

USER_BUS=0
if [ -n "$TARGET_UID" ] && [ -S "/run/user/$TARGET_UID/bus" ] \
    && command -v sudo >/dev/null 2>&1 \
    && command -v systemctl >/dev/null 2>&1; then
    USER_BUS=1
fi

user_systemctl() {
    run_as_target systemctl --user "$@"
}

AGENT_WAS_RUNNING=0
BRIDGE_WAS_RUNNING=0
if [ -n "$TARGET_USER" ]; then
    # Early source installs copied unit files into ~/.config/systemd/user,
    # which shadow the packaged /usr/lib/systemd/user units forever. Remove
    # those copies for the configured target desktop user only.
    USER_UNIT_DIR="$TARGET_HOME/.config/systemd/user"
    rm -f "$USER_UNIT_DIR/limina-agent.service" \
        "$USER_UNIT_DIR/limina-bridge.service" \
        "$USER_UNIT_DIR/limina.service"

    if [ "$USER_BUS" = 1 ]; then
        if user_systemctl is-active --quiet limina-agent.service 2>/dev/null; then
            AGENT_WAS_RUNNING=1
        fi
        if user_systemctl is-active --quiet limina-bridge.service 2>/dev/null; then
            BRIDGE_WAS_RUNNING=1
        fi
    fi
    if [ -n "$TARGET_UID" ] && command -v pgrep >/dev/null 2>&1; then
        if pgrep -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1; then
            AGENT_WAS_RUNNING=1
        fi
        if pgrep -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1; then
            BRIDGE_WAS_RUNNING=1
        fi
    fi
fi

# A package upgrade must not leave the previous tray or bridge holding a stale
# control connection or capture lease. Stop user units first, then ask any
# manually started instances to exit before the new units are started.
if [ "$USER_BUS" = 1 ] && { [ "$AGENT_WAS_RUNNING" = 1 ] || [ "$BRIDGE_WAS_RUNNING" = 1 ]; }; then
    user_systemctl stop limina-agent.service limina-bridge.service >/dev/null 2>&1 || true
fi
if [ "$USER_BUS" = 1 ] && [ -n "$TARGET_UID" ] && command -v pkill >/dev/null 2>&1; then
    pkill -TERM -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1 || true
    pkill -TERM -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1 || true
    if command -v pgrep >/dev/null 2>&1; then
        i=0
        while pgrep -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1 \
            || pgrep -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1; do
            i=$((i + 1))
            [ "$i" -ge 20 ] && break
            sleep 0.1
        done
    fi
    pkill -KILL -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1 || true
    pkill -KILL -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1 || true
fi

# Older packages installed the system units under /etc, where they shadow the
# vendor units and still point at the removed /usr/local binaries. Drop those
# exact package files; a unit with any other ExecStart is left alone.
for unit in limina-system.service limina-helper.service; do
    legacy=/etc/systemd/system/$unit
    if [ -f "$legacy" ] && [ ! -L "$legacy" ] && grep -q '^ExecStart=/usr/local/' "$legacy"; then
        rm -f "$legacy"
    fi
done

if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
    # Rules are read at polkitd startup or on reload; package scripts cannot
    # rely on the daemon watching the vendor rules directory.
    systemctl reload polkit >/dev/null 2>&1 || true

    # Preserve the pre-upgrade state. A fresh package install must not enable
    # or start anything; limina-setup performs the explicit first-run step.
    # The helper is socket-activated; restart an active helper service so the
    # new daemon accepts its protocol and maps the new binary, but never the
    # socket (Requires= would stop the helper and disturb socket activation).
    if systemctl is-enabled --quiet limina-helper.socket 2>/dev/null; then
        systemctl enable limina-helper.socket >/dev/null 2>&1 || true
    fi
    if systemctl is-active --quiet limina-helper.service 2>/dev/null; then
        systemctl try-restart limina-helper.service >/dev/null 2>&1 || true
    fi
    if systemctl is-enabled --quiet limina-system.service 2>/dev/null \
        || systemctl is-active --quiet limina-system.service 2>/dev/null; then
        systemctl reset-failed limina-system.service >/dev/null 2>&1 || true
        systemctl try-restart limina-system.service >/dev/null 2>&1 || true
    fi
fi

if [ -n "$TARGET_USER" ]; then
    KWIN_SRC=/usr/share/limina/kwin/limina-edge
    KWIN_DIR="$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
    KWIN_CONFIG="$TARGET_HOME/.config"
    KWIN_SAFE=0
    if [ -d "$KWIN_SRC" ] && ensure_user_dir "$KWIN_DIR" && ensure_user_dir "$KWIN_CONFIG"; then
        KWIN_SAFE=1
        if command -v sudo >/dev/null 2>&1; then
            run_as_target cp -R "$KWIN_SRC/." "$KWIN_DIR/" || true
        else
            cp -R "$KWIN_SRC/." "$KWIN_DIR/" || true
        fi
        chown -R "$TARGET_USER:$TARGET_GROUP" "$KWIN_DIR"
    fi

    if [ "$KWIN_SAFE" = 1 ] && [ ! -L "$KWIN_CONFIG/kwinrc" ] \
        && command -v kwriteconfig6 >/dev/null 2>&1; then
        if command -v sudo >/dev/null 2>&1; then
            if ! run_as_target kwriteconfig6 --file kwinrc --group Plugins \
                --key limina-edgeEnabled true >/dev/null 2>&1; then
                if [ ! -L "$KWIN_CONFIG/kwinrc" ]; then
                    env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                        kwriteconfig6 --file kwinrc --group Plugins \
                        --key limina-edgeEnabled true >/dev/null 2>&1 || true
                fi
            fi
        else
            env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                kwriteconfig6 --file kwinrc --group Plugins \
                --key limina-edgeEnabled true >/dev/null 2>&1 || true
        fi
        chown "$TARGET_USER:$TARGET_GROUP" "$KWIN_CONFIG/kwinrc" 2>/dev/null || true
    fi

    if [ "$USER_BUS" = 1 ]; then
        user_systemctl daemon-reload >/dev/null 2>&1 || true
        if [ "$BRIDGE_WAS_RUNNING" = 1 ]; then
            user_systemctl start limina-bridge.service >/dev/null 2>&1 || true
        fi
        if [ "$AGENT_WAS_RUNNING" = 1 ]; then
            user_systemctl start limina-agent.service >/dev/null 2>&1 || true
        fi
        if command -v qdbus6 >/dev/null 2>&1; then
            run_as_target qdbus6 org.kde.KWin /Scripting unloadScript limina-edge >/dev/null 2>&1 || true
            run_as_target qdbus6 org.kde.KWin /Scripting loadScript \
                "$KWIN_DIR/contents/code/main.js" limina-edge >/dev/null 2>&1 || true
            run_as_target qdbus6 org.kde.KWin /Scripting start >/dev/null 2>&1 || true
            run_as_target qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure >/dev/null 2>&1 || true
        fi
    fi
fi

echo "Limina installed. Run 'sudo limina-setup' from the desktop user to configure and start the first node."
