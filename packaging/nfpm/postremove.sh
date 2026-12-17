#!/bin/sh
# Refresh systemd and udev after unit/rule files are gone; user data stays
# untouched so a reinstall can reuse /var/lib/limina and /etc/limina.
set -eu

if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi

# The package's udev rules are removed with it. Reload and retrigger input and
# uinput devices so the default uaccess ACLs come back immediately, without a
# reboot, restoring normal local keyboard/mouse access.
if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    udevadm trigger --subsystem-match=input --subsystem-match=misc --action=change >/dev/null 2>&1 || true
    udevadm trigger --name-match=/dev/uinput --action=change >/dev/null 2>&1 || true
fi
