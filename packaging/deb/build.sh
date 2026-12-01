#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
VERSION="${VERSION:-0.2.5}"
ARCH="${ARCH:-amd64}"
OUT="$ROOT/dist/deb"
STAGE="$OUT/limina_${VERSION}_${ARCH}"

rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN" \
  "$STAGE/usr/local/bin" \
  "$STAGE/usr/local/libexec" \
  "$STAGE/usr/local/sbin" \
  "$STAGE/usr/share/applications" \
  "$STAGE/etc/systemd/system" \
  "$STAGE/usr/lib/systemd/user" \
  "$STAGE/etc/xdg/autostart" \
  "$STAGE/etc/udev/rules.d" \
  "$STAGE/etc/tmpfiles.d" \
  "$STAGE/usr/share/doc/limina" \
  "$STAGE/usr/share/limina/kwin"

install -m755 target/release/limina-node "$STAGE/usr/local/bin/liminad"
install -m755 target/release/limina "$STAGE/usr/local/bin/limina"
install -m755 target/release/limina-agent "$STAGE/usr/local/bin/limina-agent"
install -m755 target/release/limina-bridge "$STAGE/usr/local/bin/limina-bridge"
install -m755 target/release/limina-helper "$STAGE/usr/local/libexec/limina-helper"
install -m755 packaging/limina-setup.sh "$STAGE/usr/local/bin/limina-setup"
ln -s ../bin/limina-setup "$STAGE/usr/local/sbin/limina-setup"
install -m644 packaging/systemd/limina-helper.service "$STAGE/etc/systemd/system/limina-helper.service"
install -m644 packaging/systemd/limina-system.service "$STAGE/etc/systemd/system/limina-system.service"
install -m644 packaging/systemd/limina-agent.service "$STAGE/usr/lib/systemd/user/limina-agent.service"
install -m644 packaging/systemd/limina-bridge.service "$STAGE/usr/lib/systemd/user/limina-bridge.service"
install -m644 packaging/autostart/limina.desktop "$STAGE/etc/xdg/autostart/limina.desktop"
install -m644 packaging/desktop/limina-agent.desktop "$STAGE/usr/share/applications/limina-agent.desktop"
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
Depends: libc6 (>= 2.39), libgcc-s1, systemd, udev
Description: software KVM with explicit pairing and focus handoff
 Limina forwards keyboard and pointer input between Linux/KDE hosts over
 mutual TLS, with a privileged evdev/uinput helper, per-boot enable, and
 opt-in post-login remote unlock.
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
systemctl enable limina-system.service >/dev/null 2>&1 || true
udevadm control --reload-rules >/dev/null 2>&1 || true
udevadm trigger --subsystem-match=input --action=change >/dev/null 2>&1 || true
echo "Run: sudo /usr/local/bin/limina-setup"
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
