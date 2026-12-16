#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}"
ARCH="${ARCH:-amd64}"
CARGO="${CARGO:-cargo}"
OUT="$ROOT/dist/deb"
STAGE="$OUT/limina_${VERSION}_${ARCH}"

# Always rebuild. The previous script copied whatever happened to be in
# target/release, which shipped a package whose binaries still reported the
# old version and did not match the KWin script in the same package.
# Keep the bridge out of the agent's cargo invocation: eframe/winit enable
# wayland-sys' system client feature, which would make the bridge dlopen
# libwayland instead of using its pure Rust backend.
# Explicit -p selection: a bare --bin filter still resolves features for
# every workspace member, which would pull limina-agent's system Wayland
# features into the bridge build.
"$CARGO" build --release --locked -p limina-bridge

# The bridge must keep the pure-Rust Wayland backend. If feature unification
# ever pulls in wayland-sys' system client again, fail the package build
# instead of silently shipping a libwayland/dlopen dependency.
if "$CARGO" tree -p limina-bridge -e features -i wayland-sys 2>/dev/null \
    | grep -q 'wayland-sys feature "client"'; then
    echo "error: limina-bridge selected the system libwayland backend" >&2
    exit 1
fi
"$CARGO" build --release --locked -p limina-node -p limina-cli -p limina-helper
"$CARGO" build --release --locked -p limina-agent

check_version() {
    binary="$1"
    reported="$("$ROOT/target/release/$binary" --version | awk '{print $2}' | sed 's/^v//')"
    if [ "$reported" != "$VERSION" ]; then
        echo "error: $binary reports $reported, expected $VERSION" >&2
        exit 1
    fi
}
check_version limina-node
check_version limina
check_version limina-agent
check_version limina-bridge
check_version limina-helper

rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN" \
  "$STAGE/usr/local/bin" \
  "$STAGE/usr/bin" \
  "$STAGE/usr/local/libexec" \
  "$STAGE/usr/local/sbin" \
  "$STAGE/usr/share/applications" \
  "$STAGE/usr/share/icons/hicolor/scalable/apps" \
  "$STAGE/etc/systemd/system" \
  "$STAGE/usr/lib/systemd/user" \
  "$STAGE/etc/udev/rules.d" \
  "$STAGE/etc/tmpfiles.d" \
  "$STAGE/etc/modules-load.d" \
  "$STAGE/usr/share/doc/limina" \
  "$STAGE/usr/share/limina/kwin" \
  "$STAGE/usr/share/gnome-shell/extensions/limina@limina.dev" \
  "$STAGE/usr/lib/limina"

install -m755 target/release/limina-node "$STAGE/usr/local/bin/liminad"
install -m755 target/release/limina "$STAGE/usr/local/bin/limina"
install -m755 target/release/limina-agent "$STAGE/usr/local/bin/limina-agent"
install -m755 target/release/limina-bridge "$STAGE/usr/local/bin/limina-bridge"
install -m755 target/release/limina-helper "$STAGE/usr/local/libexec/limina-helper"
install -m755 packaging/limina-setup.sh "$STAGE/usr/bin/limina-setup"
ln -s ../../bin/limina-setup "$STAGE/usr/local/bin/limina-setup"
ln -s ../../bin/limina-setup "$STAGE/usr/local/sbin/limina-setup"
install -m644 packaging/systemd/limina-helper.service "$STAGE/etc/systemd/system/limina-helper.service"
install -m644 packaging/systemd/limina-helper.socket "$STAGE/etc/systemd/system/limina-helper.socket"
install -m644 packaging/systemd/limina-system.service "$STAGE/etc/systemd/system/limina-system.service"
install -m644 packaging/systemd/limina-agent.service "$STAGE/usr/lib/systemd/user/limina-agent.service"
install -m644 packaging/systemd/limina-bridge.service "$STAGE/usr/lib/systemd/user/limina-bridge.service"
install -m644 packaging/desktop/limina-agent.desktop "$STAGE/usr/share/applications/limina-agent.desktop"
install -m644 assets/branding/limina-logo.svg "$STAGE/usr/share/icons/hicolor/scalable/apps/limina.svg"
install -m755 packaging/limina-askpass.sh "$STAGE/usr/lib/limina/limina-askpass"
install -m644 packaging/udev/70-limina.rules "$STAGE/etc/udev/rules.d/70-limina.rules"
install -m644 packaging/modules-load/limina.conf "$STAGE/etc/modules-load.d/limina.conf"
install -m644 packaging/tmpfiles/limina.conf "$STAGE/etc/tmpfiles.d/limina.conf"
install -m644 README.md "$STAGE/usr/share/doc/limina/README.md"
printf '%s\n' "$VERSION" >"$STAGE/usr/share/doc/limina/VERSION"
cp -r assets/kwin/limina "$STAGE/usr/share/limina/kwin/limina-edge"
install -m644 assets/gnome-shell/limina@limina.dev/metadata.json \
  "$STAGE/usr/share/gnome-shell/extensions/limina@limina.dev/metadata.json"
install -m644 assets/gnome-shell/limina@limina.dev/extension.js \
  "$STAGE/usr/share/gnome-shell/extensions/limina@limina.dev/extension.js"
install -m644 assets/gnome-shell/limina@limina.dev/geometry.js \
  "$STAGE/usr/share/gnome-shell/extensions/limina@limina.dev/geometry.js"

cat >"$STAGE/DEBIAN/control" <<CONTROL
Package: limina
Version: $VERSION
Architecture: $ARCH
Maintainer: Limina <limina@localhost>
Section: net
Priority: optional
Depends: libc6 (>= 2.39), libgcc-s1, systemd, udev, sudo
Recommends: pkexec | policykit-1, kdialog | zenity, fonts-noto-cjk
Description: symmetric software KVM mesh for Linux desktops
 Limina forwards physical keyboard and pointer input between equal Linux
 nodes over mutual TLS. A node captures its input only after a target
 accepts a per-target lease; capture-off targets still accept input and
 return it through their entry edge. Focus is a display projection; pairing
 is explicit and roles were removed. The session bridge selects its KWin
 D-Bus, X11 pointer-polling, or wlroots layer-shell backend at runtime for
 the running desktop session.
CONTROL

cat >"$STAGE/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
EXPECTED_VERSION="$(cat /usr/share/doc/limina/VERSION 2>/dev/null || true)"
if [ -n "$EXPECTED_VERSION" ]; then
    for binary in /usr/local/bin/liminad /usr/local/bin/limina /usr/local/bin/limina-agent \
        /usr/local/bin/limina-bridge /usr/local/libexec/limina-helper; do
        reported="$("$binary" --version 2>/dev/null | awk '{print $2}' | sed 's/^v//')"
        if [ "$reported" != "$EXPECTED_VERSION" ]; then
            echo "limina: $binary reports ${reported:-nothing}, expected $EXPECTED_VERSION" >&2
            echo "limina: package contains stale binaries; refusing to configure." >&2
            exit 1
        fi
    done
fi
groupadd --system limina-helper 2>/dev/null || true
groupadd --system limina 2>/dev/null || true
if ! id limina >/dev/null 2>&1; then
    useradd --system --gid limina --home-dir /var/lib/limina \
        --no-create-home --shell /usr/sbin/nologin limina
fi
if ! id limina-helper >/dev/null 2>&1; then
    useradd --system --gid limina-helper --home-dir /var/lib/limina-helper \
        --no-create-home --shell /usr/sbin/nologin limina-helper
fi
install -d -m700 -o limina -g limina /var/lib/limina
install -d -m755 -o limina -g limina /run/limina
install -d -m755 -o limina-helper -g limina-helper /run/limina-helper
install -d -m755 /etc/limina
systemd-tmpfiles --create /etc/tmpfiles.d/limina.conf || true
/sbin/modprobe uinput >/dev/null 2>&1 || true
systemctl daemon-reload >/dev/null 2>&1 || true
udevadm control --reload-rules >/dev/null 2>&1 || true
udevadm trigger --subsystem-match=input --action=change >/dev/null 2>&1 || true
udevadm trigger --name-match=/dev/uinput --action=change >/dev/null 2>&1 || true

# Capture the "was running" state before stopping anything. An install when
# Limina is idle must remain idle; an install while it is running must replace
# every running companion with the new binary, including the GUI.
TARGET_UID=""
TARGET_USER=""
TARGET_HOME=""
TARGET_GROUP=""
USER_ENV=""
if [ -f /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1)"
    TARGET_USER="$(getent passwd "${TARGET_UID:-1000}" | cut -d: -f1)"
    TARGET_HOME="$(getent passwd "${TARGET_UID:-1000}" | cut -d: -f6)"
    TARGET_GROUP="$(id -gn "$TARGET_USER" 2>/dev/null || true)"
    if [ -n "$TARGET_UID" ] && [ -S "/run/user/$TARGET_UID/bus" ]; then
        USER_ENV="XDG_RUNTIME_DIR=/run/user/$TARGET_UID DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$TARGET_UID/bus"
    fi
fi
SYSTEM_WAS_ACTIVE=0
HELPER_WAS_ACTIVE=0
HELPER_SOCKET_WAS_ACTIVE=0
HELPER_WAS_ENABLED=0
AGENT_WAS_ACTIVE=0
BRIDGE_WAS_ACTIVE=0
if systemctl is-active --quiet limina-system.service 2>/dev/null; then
    SYSTEM_WAS_ACTIVE=1
fi
if systemctl is-active --quiet limina-helper.service 2>/dev/null; then
    HELPER_WAS_ACTIVE=1
fi
if systemctl is-active --quiet limina-helper.socket 2>/dev/null; then
    HELPER_SOCKET_WAS_ACTIVE=1
fi
# The new service unit is static. A wants symlink can only come from the
# old directly enabled helper service and must be migrated to the socket.
if [ -L /etc/systemd/system/multi-user.target.wants/limina-helper.service ]; then
    HELPER_WAS_ENABLED=1
fi
if [ -n "$TARGET_USER" ] && [ -n "$USER_ENV" ]; then
    user_systemctl() {
        sudo -u "$TARGET_USER" env $USER_ENV systemctl --user "$@"
    }
    if user_systemctl is-active --quiet limina-agent.service 2>/dev/null; then
        AGENT_WAS_ACTIVE=1
    fi
    if user_systemctl is-active --quiet limina-bridge.service 2>/dev/null; then
        BRIDGE_WAS_ACTIVE=1
    fi
fi
# A manually started GUI or bridge is still Limina running; include it.
if [ -n "$TARGET_UID" ]; then
    if pgrep -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1; then
        AGENT_WAS_ACTIVE=1
    fi
    if pgrep -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1; then
        BRIDGE_WAS_ACTIVE=1
    fi
fi

# A package upgrade must not leave the previous GUI process holding a stale
# control connection or a capture lease. Ask the old tray/bridge to exit
# before restarting the daemon and helper; the agent's SIGTERM path releases
# capture through the still-running daemon. Manual instances are covered too.
if [ -f /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1)"
    if [ -n "$TARGET_UID" ] && [ -S "/run/user/$TARGET_UID/bus" ]; then
        # Stop the units before pkill so Restart=on-failure cannot race the
        # upgrade by launching the old binary again.
        if [ "$AGENT_WAS_ACTIVE" = 1 ] || [ "$BRIDGE_WAS_ACTIVE" = 1 ]; then
            user_systemctl stop limina-agent.service limina-bridge.service >/dev/null 2>&1 || true
        fi
        pkill -TERM -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1 || true
        pkill -TERM -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1 || true
        i=0
        while pgrep -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1 ||               pgrep -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1; do
            i=$((i + 1))
            [ "$i" -ge 20 ] && break
            sleep 0.1
        done
        pkill -KILL -u "$TARGET_UID" -x limina-agent >/dev/null 2>&1 || true
        pkill -KILL -u "$TARGET_UID" -x limina-bridge >/dev/null 2>&1 || true
    fi
fi
# Migrate the old directly enabled helper to socket activation. The old
# process owns the listen path itself, so stop it before the socket unit
# binds that path. Units are started or enabled only when they were active
# or enabled before the upgrade; an idle install stays idle.
if [ "$SYSTEM_WAS_ACTIVE" = 1 ] || [ "$HELPER_WAS_ENABLED" = 1 ] \
    || [ "$HELPER_WAS_ACTIVE" = 1 ] || [ "$HELPER_SOCKET_WAS_ACTIVE" = 1 ]; then
    systemctl disable limina-helper.service >/dev/null 2>&1 || true
    systemctl enable limina-helper.socket >/dev/null 2>&1 || true
fi
if [ "$SYSTEM_WAS_ACTIVE" = 1 ] || [ "$HELPER_WAS_ACTIVE" = 1 ] \
    || [ "$HELPER_SOCKET_WAS_ACTIVE" = 1 ]; then
    systemctl stop limina-helper.service >/dev/null 2>&1 || true
    systemctl stop limina-helper.socket >/dev/null 2>&1 || true
    rm -f /run/limina-helper/helper.sock 2>/dev/null || true
    systemctl start limina-helper.socket >/dev/null 2>&1 || true
fi
# Bring back only units that were active before this install. Start rather
# than try-restart, so a unit that was stopped by the package upgrade is
# started again with the new binary. Inactive units stay inactive.
if [ "$SYSTEM_WAS_ACTIVE" = 1 ]; then
    systemctl restart limina-system.service >/dev/null 2>&1 || true
fi
if [ -f /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1)"
    TARGET_USER="$(getent passwd "${TARGET_UID:-1000}" | cut -d: -f1)"
    TARGET_HOME="$(getent passwd "${TARGET_UID:-1000}" | cut -d: -f6)"
    TARGET_GROUP="$(id -gn "$TARGET_USER" 2>/dev/null || true)"
    if [ -n "$TARGET_USER" ] && [ -n "$TARGET_HOME" ] && [ -d /usr/share/limina/kwin/limina-edge ]; then
        install -d -o "$TARGET_USER" -g "$TARGET_GROUP" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
        cp -r /usr/share/limina/kwin/limina-edge/. "$TARGET_HOME/.local/share/kwin/scripts/limina-edge/"
        chown -R "$TARGET_USER:$TARGET_GROUP" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
        if command -v kwriteconfig6 >/dev/null 2>&1; then
            KWIN_CONFIG="$TARGET_HOME/.config"
            install -d -m755 -o "$TARGET_USER" -g "$TARGET_GROUP" "$KWIN_CONFIG"
            # sudo -u alone can inherit HOME=/root, writing the wrong kwinrc.
            if ! sudo -u "$TARGET_USER" env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                    kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true; then
                env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
                    kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
            fi
            chown "$TARGET_USER:$TARGET_GROUP" "$KWIN_CONFIG/kwinrc" 2>/dev/null || true
        fi
        if [ -S "/run/user/$TARGET_UID/bus" ] && command -v qdbus6 >/dev/null 2>&1; then
            USER_ENV="XDG_RUNTIME_DIR=/run/user/$TARGET_UID DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$TARGET_UID/bus"
            # KWin caches loaded scripts. Unload/start so the newly copied
            # approach/pre-grab code is actually active after an upgrade.
            sudo -u "$TARGET_USER" env $USER_ENV qdbus6 org.kde.KWin /Scripting unloadScript limina-edge >/dev/null 2>&1 || true
            sudo -u "$TARGET_USER" env $USER_ENV qdbus6 org.kde.KWin /Scripting start >/dev/null 2>&1 || true
            sudo -u "$TARGET_USER" env $USER_ENV qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure >/dev/null 2>&1 || true
            # User units are restarted after the system daemon below so the
            # new bridge/agent connects to the new daemon.
            sudo -u "$TARGET_USER" env $USER_ENV systemctl --user daemon-reload >/dev/null 2>&1 || true
        fi
    fi
fi
# Start user companions only if they were running before the upgrade. The
# explicit starts also cover units that were killed rather than stopped by
# systemd; the binaries on disk are already the new package version.
if [ -n "$TARGET_USER" ] && [ -n "$USER_ENV" ]; then
    user_systemctl daemon-reload >/dev/null 2>&1 || true
    if [ "$BRIDGE_WAS_ACTIVE" = 1 ]; then
        user_systemctl start limina-bridge.service >/dev/null 2>&1 || true
    fi
    if [ "$AGENT_WAS_ACTIVE" = 1 ]; then
        user_systemctl start limina-agent.service >/dev/null 2>&1 || true
    fi
fi
if [ -f /etc/limina/limina.env ] && grep -q -- '--role' /etc/limina/limina.env; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1)"
    SEAT="$(sed -n 's/^LIMINA_SEAT=//p' /etc/limina/limina.env | head -1)"
    {
        echo "LIMINA_TARGET_UID=${TARGET_UID:-1000}"
        echo "LIMINA_SEAT=${SEAT:-seat0}"
        echo "LIMINAD_ARGS=--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery"
    } >/etc/limina/limina.env
    chmod 644 /etc/limina/limina.env
    rm -f /var/lib/limina/peers.toml /var/lib/limina/peers.lock /var/lib/limina/layout.json
        echo "Migrated the old controller/controlled configuration to a symmetric node."
    echo "The old peer pins were cleared; pair the nodes again in the Limina window."
fi
echo "Fresh install: sudo /usr/bin/limina-setup (or open limina-agent --show)."
echo "Upgrade: active services and the KWin edge script were refreshed."
POSTINST
chmod 755 "$STAGE/DEBIAN/postinst"

cat >"$STAGE/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
case "$1" in
    remove|purge)
        timeout 10 systemctl disable limina-helper.socket >/dev/null 2>&1 || true
        timeout 10 systemctl disable limina-helper.service >/dev/null 2>&1 || true
        timeout 10 systemctl stop --no-block limina-system.service >/dev/null 2>&1 || true
        timeout 10 systemctl stop --no-block limina-helper.service >/dev/null 2>&1 || true
        timeout 10 systemctl stop --no-block limina-helper.socket >/dev/null 2>&1 || true
        ;;
esac
PRERM
chmod 755 "$STAGE/DEBIAN/prerm"

dpkg-deb --build --root-owner-group "$STAGE" "$OUT/limina_${VERSION}_${ARCH}.deb"
echo "$OUT/limina_${VERSION}_${ARCH}.deb"
