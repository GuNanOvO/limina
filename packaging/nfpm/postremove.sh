#!/bin/sh
# Package post-remove hook and the installed `limina-purge` helper.
#
# Removal and every upgrade preserve /etc/limina and /var/lib/limina so a
# reinstall keeps the node identity, TLS material, peers, and networks.
# Debian `apt purge` and the explicit `LIMINA_PURGE=1` / `--purge` paths erase
# the root-owned configuration and pairing state, plus the configured desktop
# user's Limina configuration when that home directory is safe to touch.
set -u

usage() {
    cat <<'USAGE'
Usage: limina-purge [--purge] [--help]

  --purge   remove /etc/limina/limina.env, /var/lib/limina, and the configured
            desktop user's ~/.config/limina

The package post-remove hook calls this automatically for a Debian purge, for
an RPM/Arch uninstall when LIMINA_PURGE=1 is exported, or when the hook is
invoked with "purge". A normal remove and every upgrade never purge.
USAGE
}

# The installed helper is not a package-manager hook; require an explicit
# mode so a bare `limina-purge` cannot look like a successful no-op.
if [ "$#" -eq 0 ] && [ "${0##*/}" = limina-purge ]; then
    usage >&2
    exit 2
fi

MODE="${1:-remove}"
for arg in "$@"; do
    case "$arg" in
        -h | --help)
            usage
            exit 0
            ;;
    esac
done
if [ "${0##*/}" = limina-purge ]; then
    case "$MODE" in
        remove | purge | --purge | upgrade | failed-upgrade | abort-upgrade | abort-remove | abort-install) ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
fi
PURGE=0
case "$MODE" in
    purge | --purge)
        PURGE=1
        ;;
esac
case "${LIMINA_PURGE:-}" in
    1 | true | yes)
        case "$MODE" in
            upgrade | failed-upgrade | 1 | 2 | abort-upgrade | abort-remove | abort-install)
                ;;
            *)
                PURGE=1
                ;;
        esac
        ;;
esac

# Never refresh units or run host-side operations while exercising the hook in
# a temporary tree. Production always leaves these empty.
PURGE_TEST="${LIMINA_PURGE_TEST:-0}"
PREFIX=""
if [ "$PURGE_TEST" = 1 ]; then
    PREFIX="${LIMINA_PURGE_TEST_ROOT:-}"
    case "$PREFIX" in
        /*) ;;
        *)
            echo "limina purge: LIMINA_PURGE_TEST_ROOT must be an absolute path" >&2
            exit 1
            ;;
    esac
    case "$PREFIX" in
        */../* | */.. | ..)
            echo "limina purge: LIMINA_PURGE_TEST_ROOT must not contain .." >&2
            exit 1
            ;;
    esac
    while [ "$PREFIX" != / ] && [ "${PREFIX%/}" != "$PREFIX" ]; do
        PREFIX="${PREFIX%/}"
    done
    if [ "$PREFIX" = / ] || [ -z "$PREFIX" ]; then
        echo "limina purge: refusing to use / as a test root" >&2
        exit 1
    fi
fi

ETC_DIR="$PREFIX/etc/limina"
STATE_DIR="$PREFIX/var/lib/limina"

refresh_units() {
    if [ "$PURGE_TEST" = 1 ]; then
        return 0
    fi
    if command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload >/dev/null 2>&1 || true
    fi

    # The package's udev rules are removed with it. Reload and retrigger input
    # and uinput devices so the default uaccess ACLs come back immediately,
    # without a reboot, restoring normal local keyboard/mouse access.
    if command -v udevadm >/dev/null 2>&1; then
        udevadm control --reload-rules >/dev/null 2>&1 || true
        udevadm trigger --subsystem-match=input --subsystem-match=misc --action=change >/dev/null 2>&1 || true
        udevadm trigger --name-match=/dev/uinput --action=change >/dev/null 2>&1 || true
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

purge_failed() {
    PURGE_STATUS=1
    echo "limina purge: $*" >&2
}

# Remove one dedicated directory without following a symlink or crossing a
# mount point. The caller has already rejected a symlinked top path.
remove_tree() {
    tree="$1"
    if [ -L "$tree" ]; then
        purge_failed "refusing symlink $tree"
        return 1
    fi
    if [ ! -e "$tree" ]; then
        return 0
    fi
    if [ ! -d "$tree" ]; then
        purge_failed "not a directory: $tree"
        return 1
    fi
    if has_symlink_component "$tree"; then
        purge_failed "refusing path with a symlinked component: $tree"
        return 1
    fi
    if command -v findmnt >/dev/null 2>&1; then
        mount_target="$(findmnt -n -o TARGET --target "$tree" 2>/dev/null | head -1)"
        canonical="$(readlink -f -- "$tree" 2>/dev/null || true)"
        if [ -n "$mount_target" ] && [ "$mount_target" = "$canonical" ]; then
            purge_failed "refusing mount point: $tree"
            return 1
        fi
    else
        parent_device="$(stat -c %d -- "${tree%/*}" 2>/dev/null || true)"
        tree_device="$(stat -c %d -- "$tree" 2>/dev/null || true)"
        if [ -n "$parent_device" ] && [ -n "$tree_device" ] && [ "$parent_device" != "$tree_device" ]; then
            purge_failed "refusing separate filesystem at: $tree"
            return 1
        fi
    fi
    if ! find "$tree" -xdev -depth -mindepth 1 -delete; then
        purge_failed "could not remove all entries below $tree"
        return 1
    fi
    if ! rmdir "$tree" 2>/dev/null; then
        purge_failed "could not remove $tree (a mount or concurrent writer may remain)"
        return 1
    fi
    echo "limina purge: removed $tree"
    return 0
}

TARGET_UID=""
TARGET_USER=""
TARGET_HOME=""
TARGET_HOME_PATH=""
TARGET_USER_CONFIG=""
TARGET_STATUS=0

resolve_target() {
    ENV_FILE="$ETC_DIR/limina.env"
    TARGET_UID=""
    TARGET_USER=""
    TARGET_HOME=""
    TARGET_HOME_PATH=""
    TARGET_USER_CONFIG=""
    TARGET_STATUS=0

    if [ -L "$ENV_FILE" ]; then
        # A symlinked env file is unlinked later; never read through it.
        TARGET_STATUS=1
        return 0
    fi
    if [ ! -f "$ENV_FILE" ]; then
        TARGET_STATUS=2
        return 0
    fi

    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' "$ENV_FILE" | head -1 | tr -d '\r')"
    case "$TARGET_UID" in
        '' | 0 | *[!0-9]*)
            TARGET_UID=""
            TARGET_STATUS=1
            return 0
            ;;
    esac

    if [ "$PURGE_TEST" = 1 ] && [ -n "${LIMINA_PURGE_TEST_HOME:-}" ]; then
        TARGET_USER="test"
        TARGET_HOME="$LIMINA_PURGE_TEST_HOME"
    else
        TARGET_PASSWD="$(getent passwd "$TARGET_UID" 2>/dev/null || true)"
        TARGET_USER="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f1)"
        TARGET_HOME="$(printf '%s\n' "$TARGET_PASSWD" | cut -d: -f6)"
        if [ -z "$TARGET_USER" ] || [ "$TARGET_USER" = root ]; then
            TARGET_UID=""
            TARGET_STATUS=1
            return 0
        fi
    fi

    case "$TARGET_HOME" in
        /*) ;;
        *)
            TARGET_STATUS=1
            return 0
            ;;
    esac
    case "$TARGET_HOME" in
        / | /root | /home | /usr | /var | /etc | /tmp | /opt | /srv | /run | /proc | /sys | /dev | /boot)
            TARGET_STATUS=1
            return 0
            ;;
    esac
    trimmed="${TARGET_HOME#/}"
    case "$trimmed" in
        */*) ;;
        *)
            TARGET_STATUS=1
            return 0
            ;;
    esac

    TARGET_HOME_PATH="$PREFIX$TARGET_HOME"
    if [ ! -d "$TARGET_HOME_PATH" ] || [ -L "$TARGET_HOME_PATH" ] \
        || has_symlink_component "$TARGET_HOME_PATH"; then
        TARGET_STATUS=1
        return 0
    fi

    # An installed home is a dedicated user directory, not a shared system
    # directory borrowed by an unrelated account.
    if [ "$PURGE_TEST" != 1 ]; then
        home_owner="$(stat -c %u -- "$TARGET_HOME_PATH" 2>/dev/null || true)"
        if [ "$home_owner" != "$TARGET_UID" ]; then
            TARGET_STATUS=1
            return 0
        fi
    fi

    TARGET_USER_CONFIG="$TARGET_HOME_PATH/.config/limina"
    return 0
}

stop_system_units() {
    if [ "$PURGE_TEST" = 1 ]; then
        return 0
    fi
    if ! command -v systemctl >/dev/null 2>&1; then
        return 0
    fi
    systemctl stop limina-system.service limina-helper.service limina-helper.socket \
        >/dev/null 2>&1 || true
    systemctl disable limina-system.service limina-helper.service limina-helper.socket \
        >/dev/null 2>&1 || true
}

stop_user_units() {
    if [ "$PURGE_TEST" = 1 ] || [ -z "$TARGET_UID" ] || [ "$TARGET_STATUS" != 0 ]; then
        return 0
    fi
    if [ -S "/run/user/$TARGET_UID/bus" ] \
        && command -v sudo >/dev/null 2>&1 \
        && command -v systemctl >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env \
            HOME="$TARGET_HOME" \
            XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus" \
            systemctl --user stop limina-agent.service limina-bridge.service \
            >/dev/null 2>&1 || true
    fi
    # A tray or bridge started manually outside systemd could recreate
    # agent.json while the purge is running.
    if command -v pkill >/dev/null 2>&1; then
        pkill -TERM -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1 || true
        pkill -TERM -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1 || true
    fi
}

remove_env_file() {
    ENV_FILE="$ETC_DIR/limina.env"
    if [ -L "$ENV_FILE" ]; then
        if rm -f -- "$ENV_FILE"; then
            echo "limina purge: removed symlink $ENV_FILE (target left intact)"
        else
            purge_failed "could not remove $ENV_FILE"
            return 1
        fi
    elif [ -e "$ENV_FILE" ]; then
        if rm -f -- "$ENV_FILE"; then
            echo "limina purge: removed $ENV_FILE"
        else
            purge_failed "could not remove $ENV_FILE"
            return 1
        fi
    fi

    # Only remove the directory itself when it is empty. Unrelated files in
    # /etc/limina are never matched by a glob or deleted recursively.
    if [ -d "$ETC_DIR" ] && [ ! -L "$ETC_DIR" ]; then
        if rmdir "$ETC_DIR" 2>/dev/null; then
            echo "limina purge: removed $ETC_DIR"
        else
            echo "limina purge: kept $ETC_DIR (contains files not installed by Limina)"
        fi
    fi
    return 0
}

remove_state() {
    if [ ! -e "$STATE_DIR" ] && [ ! -L "$STATE_DIR" ]; then
        echo "limina purge: no state directory at $STATE_DIR"
        return 0
    fi
    if [ -L "$STATE_DIR" ]; then
        purge_failed "refusing symlink $STATE_DIR; its target was not touched"
        return 1
    fi
    remove_tree "$STATE_DIR" || return 1
    return 0
}

remove_user_file() {
    file="$1"
    parent="${file%/*}"
    if has_symlink_component "$parent"; then
        echo "limina purge: refusing symlinked parent of $file; file left intact" >&2
        return 0
    fi
    if [ -L "$file" ]; then
        if rm -f -- "$file"; then
            echo "limina purge: removed symlink $file (target left intact)"
        else
            purge_failed "could not remove $file"
        fi
    elif [ -e "$file" ]; then
        if rm -f -- "$file"; then
            echo "limina purge: removed $file"
        else
            purge_failed "could not remove $file"
        fi
    fi
    return 0
}

remove_user_config() {
    if [ "$TARGET_STATUS" = 2 ]; then
        echo "limina purge: no $ETC_DIR/limina.env; desktop user configuration not touched"
        return 0
    fi
    if [ "$TARGET_STATUS" != 0 ]; then
        echo "limina purge: refusing to remove desktop user configuration (root, empty, or unrelated home)" >&2
        return 0
    fi
    if [ -z "$TARGET_USER_CONFIG" ]; then
        return 0
    fi
    if [ -L "$TARGET_HOME_PATH/.config" ]; then
        echo "limina purge: refusing symlinked $TARGET_HOME_PATH/.config; user configuration not touched" >&2
        return 0
    fi
    if [ -L "$TARGET_USER_CONFIG" ]; then
        if rm -f -- "$TARGET_USER_CONFIG"; then
            echo "limina purge: removed symlink $TARGET_USER_CONFIG (target left intact)"
        else
            purge_failed "could not remove $TARGET_USER_CONFIG"
        fi
    elif [ ! -e "$TARGET_USER_CONFIG" ]; then
        echo "limina purge: no desktop user configuration at $TARGET_USER_CONFIG"
    elif [ -d "$TARGET_USER_CONFIG" ]; then
        remove_tree "$TARGET_USER_CONFIG" || return 1
    elif rm -f -- "$TARGET_USER_CONFIG"; then
        echo "limina purge: removed $TARGET_USER_CONFIG"
    else
        purge_failed "could not remove $TARGET_USER_CONFIG"
        return 1
    fi

    # User-level integration files created by the tray. Exact names only, and
    # never through a symlinked parent directory.
    remove_user_file "$TARGET_HOME_PATH/.config/autostart/limina.desktop"
    remove_user_file "$TARGET_HOME_PATH/.config/systemd/user/limina-agent.service"
    remove_user_file "$TARGET_HOME_PATH/.config/systemd/user/limina-bridge.service"
    remove_user_file "$TARGET_HOME_PATH/.config/systemd/user/limina.service"
    for unit in limina-agent.service limina-bridge.service limina.service; do
        remove_user_file "$TARGET_HOME_PATH/.config/systemd/user/graphical-session.target.wants/$unit"
    done
    return 0
}

purge_limina() {
    PURGE_STATUS=0

    if [ "$PURGE_TEST" != 1 ] && [ "$(id -u)" -ne 0 ]; then
        echo "limina purge: run as root (or use the packaging test harness)" >&2
        return 1
    fi

    case "$ETC_DIR" in
        */etc/limina) ;;
        *)
            purge_failed "internal error: unexpected config path $ETC_DIR"
            return 1
            ;;
    esac
    case "$STATE_DIR" in
        */var/lib/limina) ;;
        *)
            purge_failed "internal error: unexpected state path $STATE_DIR"
            return 1
            ;;
    esac

    # Preflight all root-owned paths before deleting anything. A symlinked or
    # otherwise unexpected system path aborts the purge with no partial state.
    for check_path in "$ETC_DIR" "$STATE_DIR"; do
        if has_symlink_component "$check_path"; then
            purge_failed "refusing path with a symlinked component: $check_path; nothing removed"
            return 1
        fi
        if [ -L "$check_path" ]; then
            purge_failed "refusing symlink $check_path; nothing removed"
            return 1
        fi
        if [ -e "$check_path" ] && [ ! -d "$check_path" ]; then
            purge_failed "refusing non-directory $check_path; nothing removed"
            return 1
        fi
    done

    resolve_target
    stop_system_units
    stop_user_units

    remove_env_file
    remove_state
    remove_user_config

    if [ -e "$STATE_DIR" ] || [ -L "$STATE_DIR" ]; then
        purge_failed "state remains at $STATE_DIR"
    fi
    if [ "$PURGE_STATUS" = 0 ]; then
        echo "limina purge: local configuration and pairing data removed"
    else
        echo "limina purge: incomplete; see messages above" >&2
    fi
    return "$PURGE_STATUS"
}

if [ "$MODE" = --help ] || [ "$MODE" = -h ]; then
    usage
    exit 0
fi

case "$MODE" in
    upgrade | failed-upgrade | 1 | 2)
        exit 0
        ;;
esac

if [ "$PURGE" = 1 ]; then
    purge_limina
    PURGE_RESULT=$?
    if [ "$PURGE_RESULT" = 0 ]; then
        refresh_units
    fi
    exit "$PURGE_RESULT"
fi

refresh_units
exit 0
