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

ensure_group limina-helper
ensure_group limina
ensure_user limina limina /var/lib/limina
ensure_user limina-helper limina-helper /var/lib/limina-helper

install -d -m 0700 -o limina -g limina /var/lib/limina
install -d -m 0755 -o limina -g limina /run/limina
install -d -m 0755 -o limina-helper -g limina-helper /run/limina-helper
install -d -m 0755 /etc/limina
chown limina:limina /var/lib/limina
chmod 0700 /var/lib/limina
chown limina:limina /run/limina
chmod 0755 /run/limina
chown limina-helper:limina-helper /run/limina-helper
chmod 0755 /run/limina-helper

if command -v systemd-tmpfiles >/dev/null 2>&1; then
    systemd-tmpfiles --create /etc/tmpfiles.d/limina.conf >/dev/null 2>&1 || true
fi

/sbin/modprobe uinput >/dev/null 2>&1 || true

if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    udevadm trigger --subsystem-match=input --action=change >/dev/null 2>&1 || true
    udevadm trigger --name-match=/dev/uinput --action=change >/dev/null 2>&1 || true
fi

# Old packages supported controller/controlled roles; current liminad does
# not accept --role. Migrate the env file before restarting the daemon, and
# clear peer/layout state that belonged to the old role model.
if [ -f /etc/limina/limina.env ] && grep -q -- '--role' /etc/limina/limina.env; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1)"
    SEAT="$(sed -n 's/^LIMINA_SEAT=//p' /etc/limina/limina.env | head -1)"
    {
        echo "LIMINA_TARGET_UID=${TARGET_UID:-1000}"
        echo "LIMINA_SEAT=${SEAT:-seat0}"
        echo "LIMINAD_ARGS=--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery"
    } > /etc/limina/limina.env
    chmod 0644 /etc/limina/limina.env
    rm -f /var/lib/limina/peers.toml /var/lib/limina/peers.lock /var/lib/limina/layout.json
    echo "Migrated the old role configuration; pair the nodes again."
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true

    # Migrate an old directly enabled helper service to socket activation.
    # limina-helper.service is static, so is-enabled reports "static" with
    # exit 0 even on a fresh install. Use the old wants symlink (or an active
    # legacy process) as the actual migration signal.
    if [ -L /etc/systemd/system/multi-user.target.wants/limina-helper.service ] \
        || systemctl is-active --quiet limina-helper.service 2>/dev/null; then
        systemctl disable limina-helper.service >/dev/null 2>&1 || true
        systemctl stop limina-helper.service >/dev/null 2>&1 || true
        systemctl enable limina-helper.socket >/dev/null 2>&1 || true
        systemctl restart limina-helper.socket >/dev/null 2>&1 || true
    fi

    # Preserve the pre-upgrade state. A fresh package install must not enable
    # or start anything; limina-setup performs the explicit first-run step.
    if systemctl is-enabled --quiet limina-helper.socket 2>/dev/null; then
        systemctl enable limina-helper.socket >/dev/null 2>&1 || true
        systemctl try-restart limina-helper.socket >/dev/null 2>&1 || true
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

# Refresh the user-facing pieces only when an explicit target desktop UID has
# been configured. The package manager runs as root; never start a user unit
# for an unrelated account.
if [ -f /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1)"
    TARGET_USER="$(getent passwd "${TARGET_UID:-1000}" | cut -d: -f1)"
    TARGET_HOME="$(getent passwd "${TARGET_UID:-1000}" | cut -d: -f6)"
    TARGET_GROUP="$(id -gn "$TARGET_USER" 2>/dev/null || true)"
    if [ -n "$TARGET_USER" ] && [ -n "$TARGET_HOME" ]; then
        KWIN_SRC=/usr/share/limina/kwin/limina-edge
        if [ -d "$KWIN_SRC" ]; then
            KWIN_DIR="$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
            install -d -m 0755 -o "$TARGET_USER" -g "$TARGET_GROUP" "$TARGET_HOME/.local/share/kwin/scripts"
            install -d -m 0755 -o "$TARGET_USER" -g "$TARGET_GROUP" "$KWIN_DIR"
            cp -r "$KWIN_SRC/." "$KWIN_DIR/"
            chown -R "$TARGET_USER:$TARGET_GROUP" "$KWIN_DIR"
        fi

        if [ -S "/run/user/$TARGET_UID/bus" ] && command -v sudo >/dev/null 2>&1; then
            user_systemctl() {
                sudo -u "$TARGET_USER" env \
                    XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
                    DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
                    systemctl --user "$@"
            }
            user_systemctl daemon-reload >/dev/null 2>&1 || true
            user_systemctl try-restart limina-agent.service limina-bridge.service >/dev/null 2>&1 || true
            if command -v qdbus6 >/dev/null 2>&1; then
                sudo -u "$TARGET_USER" env \
                    XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
                    DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
                    qdbus6 org.kde.KWin /Scripting unloadScript limina-edge >/dev/null 2>&1 || true
                sudo -u "$TARGET_USER" env \
                    XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
                    DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
                    qdbus6 org.kde.KWin /Scripting start >/dev/null 2>&1 || true
            fi
        fi
    fi
fi

echo "Limina installed. Run 'sudo limina-setup' from the desktop user to configure and start the first node."
