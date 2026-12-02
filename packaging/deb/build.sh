#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
VERSION="${VERSION:-0.3.36}"
ARCH="${ARCH:-amd64}"
OUT="$ROOT/dist/deb"
STAGE="$OUT/limina_${VERSION}_${ARCH}"

rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN" \
  "$STAGE/usr/local/bin" \
  "$STAGE/usr/bin" \
  "$STAGE/usr/local/libexec" \
  "$STAGE/usr/local/sbin" \
  "$STAGE/usr/share/applications" \
  "$STAGE/etc/systemd/system" \
  "$STAGE/usr/lib/systemd/user" \
  "$STAGE/etc/udev/rules.d" \
  "$STAGE/etc/tmpfiles.d" \
  "$STAGE/usr/share/doc/limina" \
  "$STAGE/usr/share/limina/kwin" \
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
install -m644 packaging/systemd/limina-system.service "$STAGE/etc/systemd/system/limina-system.service"
install -m644 packaging/systemd/limina-agent.service "$STAGE/usr/lib/systemd/user/limina-agent.service"
install -m644 packaging/systemd/limina-bridge.service "$STAGE/usr/lib/systemd/user/limina-bridge.service"
install -m644 packaging/desktop/limina-agent.desktop "$STAGE/usr/share/applications/limina-agent.desktop"
install -m755 packaging/limina-askpass.sh "$STAGE/usr/lib/limina/limina-askpass"
install -m644 packaging/udev/70-limina.rules "$STAGE/etc/udev/rules.d/70-limina.rules"
install -m644 packaging/tmpfiles/limina.conf "$STAGE/etc/tmpfiles.d/limina.conf"
install -m644 README.md "$STAGE/usr/share/doc/limina/README.md"
cp -r assets/kwin/limina "$STAGE/usr/share/limina/kwin/limina-edge"

cat >"$STAGE/DEBIAN/control" <<CONTROL
Package: limina
Version: $VERSION
Architecture: $ARCH
Maintainer: Limina <limina@localhost>
Section: net
Priority: optional
Depends: libc6 (>= 2.39), libgcc-s1, systemd, udev, sudo
Recommends: pkexec | policykit-1, kdialog | zenity, fonts-noto-cjk
Description: symmetric software KVM mesh for KDE
 Limina forwards physical keyboard and pointer input between equal Linux/KDE
 nodes over mutual TLS. Every node captures local input; one logical focus
 determines which node injects. Pairing is explicit; roles were removed.
CONTROL

cat >"$STAGE/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
groupadd --system limina-helper 2>/dev/null || true
groupadd --system limina 2>/dev/null || true
if ! id limina >/dev/null 2>&1; then
    useradd --system --gid limina --home-dir /var/lib/limina \
        --no-create-home --shell /usr/sbin/nologin limina
fi
install -d -m700 -o limina -g limina /var/lib/limina
install -d -m755 -o limina -g limina /run/limina
install -d -m755 /run/limina-helper /etc/limina
systemd-tmpfiles --create /etc/tmpfiles.d/limina.conf || true
systemctl daemon-reload >/dev/null 2>&1 || true
udevadm control --reload-rules >/dev/null 2>&1 || true
udevadm trigger --subsystem-match=input --action=change >/dev/null 2>&1 || true
# A package upgrade must not leave the previous GUI process holding a stale
# control connection or a capture lease. Ask the old tray/bridge to exit
# before restarting the daemon and helper; the agent's SIGTERM path releases
# capture through the still-running daemon. Manual instances are covered too.
if [ -f /etc/limina/limina.env ]; then
    TARGET_UID="$(sed -n 's/^LIMINA_TARGET_UID=//p' /etc/limina/limina.env | head -1)"
    if [ -n "$TARGET_UID" ] && [ -S "/run/user/$TARGET_UID/bus" ]; then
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
# Upgrade semantics: restart services that were already running, but never
# enable/start a service that the user deliberately stopped.
systemctl try-restart limina-helper.service >/dev/null 2>&1 || true
systemctl try-restart limina-system.service >/dev/null 2>&1 || true
# The 0.3.27 prerm stopped services during upgrades. Restart only units the
# administrator had enabled; never enable or start a fresh/disabled install.
if systemctl is-enabled --quiet limina-helper.service 2>/dev/null; then
    systemctl start limina-helper.service >/dev/null 2>&1 || true
fi
if systemctl is-enabled --quiet limina-system.service 2>/dev/null; then
    systemctl start limina-system.service >/dev/null 2>&1 || true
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
            # Restart already-running user services; inactive ones stay off.
            sudo -u "$TARGET_USER" env $USER_ENV systemctl --user try-restart limina-bridge.service limina-agent.service >/dev/null 2>&1 || true
            if sudo -u "$TARGET_USER" env $USER_ENV systemctl --user is-enabled --quiet limina-bridge.service 2>/dev/null; then
                sudo -u "$TARGET_USER" env $USER_ENV systemctl --user start limina-bridge.service >/dev/null 2>&1 || true
            fi
            if sudo -u "$TARGET_USER" env $USER_ENV systemctl --user is-enabled --quiet limina-agent.service 2>/dev/null; then
                sudo -u "$TARGET_USER" env $USER_ENV systemctl --user start limina-agent.service >/dev/null 2>&1 || true
            fi
        fi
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
        timeout 10 systemctl stop --no-block limina-system.service >/dev/null 2>&1 || true
        timeout 10 systemctl stop --no-block limina-helper.service >/dev/null 2>&1 || true
        ;;
esac
PRERM
chmod 755 "$STAGE/DEBIAN/prerm"

dpkg-deb --build --root-owner-group "$STAGE" "$OUT/limina_${VERSION}_${ARCH}.deb"
echo "$OUT/limina_${VERSION}_${ARCH}.deb"
