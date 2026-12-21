#!/bin/sh
# Uninstall a source/tarball installation made by packaging/install.sh.
#
# The default keeps /etc/limina, /var/lib/limina, and the desktop user's
# configuration so a reinstall can reuse the identity, TLS material, pairings,
# and settings. Pass --purge for an explicit data removal; it invokes the same
# helper used by Debian purge and by the RPM/Arch uninstall hook.
#
# Distributions should remove their package with the package manager instead.
# This script does not edit a package database.
set -u

usage() {
    cat <<'USAGE'
Usage: sudo packaging/uninstall.sh [--purge]

  --purge   also remove /etc/limina/limina.env, /var/lib/limina, and the
            configured desktop user's ~/.config/limina

Without --purge, local configuration and pairing state are preserved.
USAGE
}

PURGE=0
for arg in "$@"; do
    case "$arg" in
        --purge) PURGE=1 ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            echo "uninstall: unknown option: $arg" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ "$(id -u)" -ne 0 ]; then
    echo "uninstall: run as root (for example: sudo packaging/uninstall.sh)" >&2
    exit 1
fi

TARGET_UID=""
TARGET_USER=""
TARGET_HOME=""
if [ -f /etc/limina/limina.env ] && [ ! -L /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1 | tr -d '\r')"
    case "$TARGET_UID" in
        '' | 0 | *[!0-9]*) TARGET_UID="" ;;
    esac
    if [ -n "$TARGET_UID" ]; then
        TARGET_PASSWD="$(getent passwd "$TARGET_UID" 2>/dev/null || true)"
        TARGET_USER="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f1)"
        TARGET_HOME="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f6)"
        if [ -z "$TARGET_USER" ] || [ "$TARGET_USER" = root ] \
            || [ -z "$TARGET_HOME" ] || [ "$TARGET_HOME" = / ] \
            || [ "$TARGET_HOME" = /root ] || [ -L "$TARGET_HOME" ] \
            || [ "$(stat -c %u -- "$TARGET_HOME" 2>/dev/null || true)" != "$TARGET_UID" ]; then
            TARGET_UID=""
            TARGET_USER=""
            TARGET_HOME=""
        fi
    fi
fi

stop_services() {
    if command -v systemctl >/dev/null 2>&1; then
        systemctl stop limina-system.service limina-helper.service limina-helper.socket \
            >/dev/null 2>&1 || true
        systemctl disable limina-system.service limina-helper.service limina-helper.socket \
            >/dev/null 2>&1 || true
    fi
    if [ -n "$TARGET_USER" ] && [ -S "/run/user/$TARGET_UID/bus" ] \
        && command -v sudo >/dev/null 2>&1 \
        && command -v systemctl >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env \
            HOME="$TARGET_HOME" \
            XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
            systemctl --user disable --now limina-agent.service limina-bridge.service \
            >/dev/null 2>&1 || true
    fi
}

has_symlink_component() {
    path="$1"
    path="${path%/}"
    while [ -n "$path" ] && [ "$path" != / ]; do
        if [ -L "$path" ]; then
            return 0
        fi
        path="${path%/*}"
    done
    return 1
}

remove_tree() {
    tree="$1"
    if [ -L "$tree" ]; then
        echo "uninstall: refusing symlink $tree" >&2
        return 1
    fi
    if [ ! -e "$tree" ]; then
        return 0
    fi
    if [ ! -d "$tree" ]; then
        echo "uninstall: not a directory: $tree" >&2
        return 1
    fi
    if has_symlink_component "$tree"; then
        echo "uninstall: refusing path with a symlinked component: $tree" >&2
        return 1
    fi
    if ! find "$tree" -xdev -depth -mindepth 1 -delete; then
        echo "uninstall: could not remove all entries below $tree" >&2
        return 1
    fi
    rmdir "$tree" 2>/dev/null || true
}

remove_user_kwin() {
    if [ -z "$TARGET_USER" ] || [ -z "$TARGET_HOME" ]; then
        return 0
    fi
    if [ ! -d "$TARGET_HOME" ] || [ -L "$TARGET_HOME" ]; then
        return 0
    fi
    kwin_dir="$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
    if [ -e "$kwin_dir" ] || [ -L "$kwin_dir" ]; then
        if [ -L "$kwin_dir" ]; then
            rm -f -- "$kwin_dir"
        else
            remove_tree "$kwin_dir"
        fi
    fi
    if [ -L "$TARGET_HOME/.config" ]; then
        return 0
    fi
    if command -v kwriteconfig6 >/dev/null 2>&1 && [ ! -L "$TARGET_HOME/.config/kwinrc" ]; then
        sudo -u "$TARGET_USER" env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$TARGET_HOME/.config" \
            kwriteconfig6 --file kwinrc --group Plugins \
            --key limina-edgeEnabled --delete >/dev/null 2>&1 || true
    fi
}

stop_services

if [ "$PURGE" = 1 ]; then
    if [ ! -x /usr/lib/limina/limina-purge ]; then
        echo "uninstall: /usr/lib/limina/limina-purge is missing; nothing removed" >&2
        echo "uninstall: reinstall the current package/tree first, or remove data manually" >&2
        exit 1
    fi
    if ! /usr/lib/limina/limina-purge --purge; then
        echo "uninstall: data purge failed; system files were left in place" >&2
        exit 1
    fi
fi

remove_user_kwin

# Exact source-install paths only (current and pre-FHS locations). /etc/limina
# and /var/lib/limina are deliberately absent from this list so the default
# uninstall preserves them.
for file in \
    /usr/bin/liminad \
    /usr/bin/limina \
    /usr/bin/limina-bridge \
    /usr/bin/limina-agent \
    /usr/libexec/limina-helper \
    /usr/local/bin/liminad \
    /usr/local/bin/limina \
    /usr/local/bin/limina-bridge \
    /usr/local/bin/limina-agent \
    /usr/local/libexec/limina-helper \
    /usr/bin/limina-setup \
    /usr/local/bin/limina-setup \
    /usr/local/sbin/limina-setup \
    /usr/lib/limina/limina-askpass \
    /usr/lib/limina/limina-purge \
    /usr/lib/systemd/system/limina-helper.service \
    /usr/lib/systemd/system/limina-helper.socket \
    /usr/lib/systemd/system/limina-system.service \
    /etc/systemd/system/limina-helper.service \
    /etc/systemd/system/limina-helper.socket \
    /etc/systemd/system/limina-system.service \
    /usr/lib/systemd/user/limina-bridge.service \
    /usr/lib/systemd/user/limina-agent.service \
    /usr/lib/udev/rules.d/70-limina.rules \
    /etc/udev/rules.d/70-limina.rules \
    /usr/lib/modules-load.d/limina.conf \
    /etc/modules-load.d/limina.conf \
    /usr/share/polkit-1/rules.d/50-limina-helper.rules \
    /usr/lib/tmpfiles.d/limina.conf \
    /etc/tmpfiles.d/limina.conf \
    /usr/lib/sysusers.d/limina.conf \
    /usr/share/applications/limina-agent.desktop \
    /usr/share/icons/hicolor/scalable/apps/limina.svg; do
    rm -f -- "$file"
done
rmdir /usr/lib/limina 2>/dev/null || true

rm -f /run/limina/control.sock /run/limina-helper/helper.sock 2>/dev/null || true
rmdir /run/limina /run/limina-helper 2>/dev/null || true

if [ -d /usr/share/doc/limina ]; then
    remove_tree /usr/share/doc/limina
fi
if [ -d /usr/local/share/doc/limina ]; then
    remove_tree /usr/local/share/doc/limina
fi
if [ -d /usr/share/gnome-shell/extensions/limina@limina.dev ]; then
    remove_tree /usr/share/gnome-shell/extensions/limina@limina.dev
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    udevadm trigger --subsystem-match=input --subsystem-match=misc --action=change \
        >/dev/null 2>&1 || true
    udevadm trigger --name-match=/dev/uinput --action=change >/dev/null 2>&1 || true
fi

if [ "$PURGE" = 1 ]; then
    echo "Limina uninstalled; local configuration and pairing state were purged."
else
    echo "Limina uninstalled; /etc/limina and /var/lib/limina were preserved."
fi
