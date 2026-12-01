#!/bin/sh
# Minimal GUI askpass for `sudo -A` on KDE. falls back to zenity.
if command -v kdialog >/dev/null 2>&1; then
    exec kdialog --password "$1"
fi
if command -v zenity >/dev/null 2>&1; then
    exec zenity --password --title="Limina administrator access"
fi
exit 1
