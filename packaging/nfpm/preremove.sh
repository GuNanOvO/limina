#!/bin/sh
# Stop and disable system units only on real removal. Upgrades keep running
# services alive; postinstall refreshes them after the new files land.
set -eu

case "${1:-remove}" in
    upgrade|1|2)
        exit 0
        ;;
esac

if command -v systemctl >/dev/null 2>&1; then
    systemctl disable limina-helper.socket >/dev/null 2>&1 || true
    systemctl disable limina-helper.service >/dev/null 2>&1 || true
    systemctl stop limina-system.service >/dev/null 2>&1 || true
    systemctl stop limina-helper.service >/dev/null 2>&1 || true
    systemctl stop limina-helper.socket >/dev/null 2>&1 || true
    systemctl disable limina-system.service >/dev/null 2>&1 || true
fi
