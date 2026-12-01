#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
VERSION="${VERSION:-0.3.18}"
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
  "$STAGE/etc/xdg/autostart" \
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
install -m644 packaging/autostart/limina.desktop "$STAGE/etc/xdg/autostart/limina.desktop"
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
Recommends: pkexec | policykit-1, kdialog | zenity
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
systemctl enable limina-helper.service >/dev/null 2>&1 || true
timeout 15 systemctl restart limina-helper.service >/dev/null 2>&1 || true
systemctl reset-failed limina-helper.service >/dev/null 2>&1 || true
if ! systemctl is-active --quiet limina-helper.service; then
    timeout 15 systemctl start limina-helper.service >/dev/null 2>&1 || true
fi
systemctl enable limina-system.service >/dev/null 2>&1 || true
timeout 15 systemctl restart limina-system.service >/dev/null 2>&1 || true
systemctl reset-failed limina-system.service >/dev/null 2>&1 || true
if ! systemctl is-active --quiet limina-system.service; then
    timeout 15 systemctl start limina-system.service >/dev/null 2>&1 || true
fi
udevadm control --reload-rules >/dev/null 2>&1 || true
udevadm trigger --subsystem-match=input --action=change >/dev/null 2>&1 || true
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
            sudo -u "$TARGET_USER" kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
        fi
        if [ -S "/run/user/$TARGET_UID/bus" ] && command -v qdbus6 >/dev/null 2>&1; then
            sudo -u "$TARGET_USER" env XDG_RUNTIME_DIR="/run/user/$TARGET_UID"                 DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus"                 qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure >/dev/null 2>&1 || true
        fi
        if [ -S "/run/user/$TARGET_UID/bus" ]; then
            sudo -u "$TARGET_USER" env XDG_RUNTIME_DIR="/run/user/$TARGET_UID"                 DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus"                 systemctl --user restart limina-bridge.service limina-agent.service >/dev/null 2>&1 || true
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
    timeout 15 systemctl restart limina-system.service >/dev/null 2>&1 || true
    echo "Migrated the old controller/controlled configuration to a symmetric node."
    echo "The old peer pins were cleared; pair the nodes again in the Limina window."
fi
echo "Run: sudo /usr/bin/limina-setup"
echo "Or open the tray/app menu: limina-agent --show"
POSTINST
chmod 755 "$STAGE/DEBIAN/postinst"

cat >"$STAGE/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
timeout 10 systemctl stop --no-block limina-system.service >/dev/null 2>&1 || true
timeout 10 systemctl stop --no-block limina-helper.service >/dev/null 2>&1 || true
PRERM
chmod 755 "$STAGE/DEBIAN/prerm"

dpkg-deb --build --root-owner-group "$STAGE" "$OUT/limina_${VERSION}_${ARCH}.deb"
echo "$OUT/limina_${VERSION}_${ARCH}.deb"
