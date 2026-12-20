#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Cargo must run as the desktop user that owns this checkout. Running the
# build as root would leave root-owned target/ files and may use a different
# toolchain than the user's; installation is the only privileged step.
if [ "$(id -u)" -eq 0 ]; then
    echo "Run this installer as the desktop user, without sudo: ./packaging/install.sh" >&2
    echo "The cargo build runs as you; the script uses sudo only to install system files." >&2
    exit 1
fi

if [ -e /run/ostree-booted ] || grep -qE '^ID=(steamos|nixos|silverblue|kinoite|bazzite)$' /etc/os-release 2>/dev/null; then
    echo "This is an immutable/read-only Linux layout; the source installer is not supported." >&2
    echo "For ostree use the packaged RPM through the one-line installer; for NixOS/SteamOS use a mutable host." >&2
    echo "See packaging/README.md (Immutable distributions)." >&2
    exit 1
fi

# The root check above means this is the unprivileged invoking user, which is
# also the account the built binaries and user units belong to.
TARGET_USER="$(id -un)"
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6 || true)"
if [ -z "$TARGET_HOME" ] || [ "$TARGET_HOME" = / ]; then
    echo "error: cannot resolve a home directory for $TARGET_USER" >&2
    exit 1
fi
TARGET_UID="$(id -u "$TARGET_USER")"
TARGET_GID="$(id -g "$TARGET_USER")"

CARGO="${CARGO:-$(command -v cargo 2>/dev/null || true)}"
CARGO="${CARGO:-${HOME:-/nonexistent}/.cargo/bin/cargo}"
if ! command -v "$CARGO" >/dev/null 2>&1; then
    echo "error: cargo not found; install Rust (https://rustup.rs) or set CARGO=/path/to/cargo" >&2
    exit 1
fi

# Always relink the bridge alone. eframe/winit enable wayland-sys' system
# client feature, so building it in the same cargo invocation as limina-agent
# would make the bridge dlopen libwayland instead of using the pure Rust
# backend. Cargo caches this when nothing changed.
"$CARGO" build --release -p limina-bridge
if grep -q 'wayland-sys feature "client"' \
    < <("$CARGO" tree -p limina-bridge -e features -i wayland-sys 2>/dev/null); then
    echo "error: limina-bridge selected the system libwayland backend" >&2
    exit 1
fi
# Always rebuild the remaining binaries. Skipping on an existing target file
# can install a stale or partially built tree after a source change.
"$CARGO" build --release -p limina-node -p limina-cli -p limina-helper
"$CARGO" build --release -p limina-agent

for binary in limina-node limina limina-helper limina-agent limina-bridge; do
    if [ ! -x "target/release/$binary" ]; then
        echo "error: cargo build did not produce target/release/$binary" >&2
        exit 1
    fi
done

# Install the sysusers fragment before invoking systemd-sysusers; keep the
# explicit fallback below for hosts where systemd-sysusers is unavailable.
sudo install -Dm644 packaging/sysusers/limina.conf /usr/lib/sysusers.d/limina.conf
sudo systemd-sysusers /usr/lib/sysusers.d/limina.conf >/dev/null 2>&1 || true
sudo groupadd --system limina-helper 2>/dev/null || true
sudo groupadd --system limina 2>/dev/null || true
if ! id limina >/dev/null 2>&1; then
    sudo useradd --system --gid limina --home-dir /var/lib/limina \
        --no-create-home --shell /usr/sbin/nologin limina
fi
if ! id limina-helper >/dev/null 2>&1; then
    sudo useradd --system --gid limina-helper --home-dir /var/lib/limina-helper \
        --no-create-home --shell /usr/sbin/nologin limina-helper
fi

sudo install -Dm755 target/release/limina-node /usr/bin/liminad
sudo install -Dm755 target/release/limina /usr/bin/limina
sudo install -Dm755 target/release/limina-bridge /usr/bin/limina-bridge
sudo install -Dm755 target/release/limina-agent /usr/bin/limina-agent
sudo install -Dm755 target/release/limina-helper /usr/libexec/limina-helper
sudo install -Dm755 packaging/limina-setup.sh /usr/bin/limina-setup
# Only remove the legacy locations after the new binaries are in place; a
# failed install must not strand the machine without either copy.
# Remove the pre-FHS source-install locations so only one copy of each
# binary exists and the systemd units resolve to the installed paths.
sudo rm -f /usr/local/bin/liminad /usr/local/bin/limina \
    /usr/local/bin/limina-bridge /usr/local/bin/limina-agent \
    /usr/local/libexec/limina-helper /usr/local/bin/limina-setup \
    /usr/local/sbin/limina-setup

sudo install -Dm644 packaging/udev/70-limina.rules /usr/lib/udev/rules.d/70-limina.rules
sudo install -Dm644 packaging/modules-load/limina.conf /usr/lib/modules-load.d/limina.conf
sudo install -Dm644 packaging/systemd/limina-helper.service /usr/lib/systemd/system/limina-helper.service
sudo install -Dm644 packaging/systemd/limina-helper.socket /usr/lib/systemd/system/limina-helper.socket
sudo install -Dm644 packaging/systemd/limina-system.service /usr/lib/systemd/system/limina-system.service
sudo install -Dm644 packaging/polkit/50-limina-helper.rules \
    /usr/share/polkit-1/rules.d/50-limina-helper.rules
sudo install -Dm644 packaging/tmpfiles/limina.conf /usr/lib/tmpfiles.d/limina.conf
# Drop source-install copies from /etc so they cannot shadow the /usr/lib
# files installed above (or keep overriding newer versions later).
sudo rm -f /etc/systemd/system/limina-helper.service \
    /etc/systemd/system/limina-helper.socket \
    /etc/systemd/system/limina-system.service \
    /etc/udev/rules.d/70-limina.rules \
    /etc/modules-load.d/limina.conf \
    /etc/tmpfiles.d/limina.conf
sudo install -Dm644 packaging/desktop/limina-agent.desktop /usr/share/applications/limina-agent.desktop
sudo install -Dm644 assets/branding/limina-logo.svg /usr/share/icons/hicolor/scalable/apps/limina.svg
sudo install -Dm755 packaging/limina-askpass.sh /usr/lib/limina/limina-askpass
sudo install -Dm755 packaging/nfpm/postremove.sh /usr/lib/limina/limina-purge
sudo install -Dm644 README.md /usr/local/share/doc/limina/README.md
sudo install -Dm644 README.zh-CN.md /usr/local/share/doc/limina/README.zh-CN.md
sudo install -Dm644 LICENSE-MIT /usr/local/share/doc/limina/LICENSE-MIT
sudo install -Dm644 LICENSE-APACHE /usr/local/share/doc/limina/LICENSE-APACHE
sudo install -Dm644 crates/limina-agent/assets/LICENSE.txt \
    /usr/local/share/doc/limina/fonts-LICENSE.txt
sudo install -Dm644 SECURITY.md /usr/local/share/doc/limina/SECURITY.md
sudo install -Dm644 CONTRIBUTING.md /usr/local/share/doc/limina/CONTRIBUTING.md
sudo install -Dm644 docs/PLATFORMS.md /usr/local/share/doc/limina/docs/PLATFORMS.md
sudo install -Dm644 docs/NETWORKS.md /usr/local/share/doc/limina/docs/NETWORKS.md
sudo install -Dm644 docs/RELEASE-VERIFICATION.md \
    /usr/local/share/doc/limina/docs/RELEASE-VERIFICATION.md
sudo install -Dm644 packaging/README.md /usr/local/share/doc/limina/packaging/README.md
sudo install -Dm644 packaging/windows/README.md \
    /usr/local/share/doc/limina/packaging/windows/README.md
sudo install -d -m755 /usr/share/gnome-shell/extensions/limina@limina.dev
sudo install -m644 assets/gnome-shell/limina@limina.dev/metadata.json \
    assets/gnome-shell/limina@limina.dev/extension.js \
    assets/gnome-shell/limina@limina.dev/geometry.js \
    /usr/share/gnome-shell/extensions/limina@limina.dev/
sudo systemd-tmpfiles --create /usr/lib/tmpfiles.d/limina.conf || true
sudo /sbin/modprobe uinput || true
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=input --action=change
sudo udevadm trigger --name-match=/dev/uinput --action=change || true

sudo install -d -m700 /var/lib/limina
sudo install -d -m755 /run/limina
sudo install -d -m755 /run/limina-helper
sudo chown -R limina:limina /var/lib/limina /run/limina
sudo chown limina-helper:limina-helper /run/limina-helper

sudo install -d -m755 /etc/limina
if [ ! -f /etc/limina/limina.env ]; then
    SEAT="${LIMINA_SEAT:-seat0}"
    if [ -t 0 ] && [ -z "${LIMINA_NONINTERACTIVE:-}" ]; then
        read -r -p "logind seat [$SEAT]: " SEAT_INPUT
        SEAT="${SEAT_INPUT:-$SEAT}"
    fi
    {
        echo "LIMINA_TARGET_UID=$TARGET_UID"
        echo "LIMINA_SEAT=$SEAT"
        echo "LIMINAD_ARGS=--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery"
    } | sudo tee /etc/limina/limina.env >/dev/null
    echo "Wrote /etc/limina/limina.env for symmetric node $TARGET_USER."
fi
if ! grep -q '^LIMINA_TARGET_UID=' /etc/limina/limina.env; then
    echo "LIMINA_TARGET_UID=$TARGET_UID" | sudo tee -a /etc/limina/limina.env >/dev/null
fi
if ! grep -q '^LIMINA_SEAT=' /etc/limina/limina.env; then
    echo "LIMINA_SEAT=seat0" | sudo tee -a /etc/limina/limina.env >/dev/null
fi

# Remove the old per-user daemon unit: the daemon now owns the TLS key and
# peer pins in /var/lib/limina, outside the desktop user's reach. Also drop
# early copies of the tray/bridge units from the user config directory so
# they cannot shadow the system-installed /usr/lib/systemd/user units.
if [ -f "$TARGET_HOME/.config/systemd/user/limina.service" ]; then
    sudo -u "$TARGET_USER" XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
        systemctl --user disable --now limina 2>/dev/null || true
fi
rm -f "$TARGET_HOME/.config/systemd/user/limina.service" \
    "$TARGET_HOME/.config/systemd/user/limina-bridge.service" \
    "$TARGET_HOME/.config/systemd/user/limina-agent.service"

sudo install -Dm644 packaging/systemd/limina-bridge.service /usr/lib/systemd/user/limina-bridge.service
sudo install -Dm644 packaging/systemd/limina-agent.service /usr/lib/systemd/user/limina-agent.service
install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
cp -R assets/kwin/limina/. "$TARGET_HOME/.local/share/kwin/scripts/limina-edge/"
chown -R "$TARGET_USER:$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"

if command -v kwriteconfig6 >/dev/null 2>&1; then
    KWIN_CONFIG="$TARGET_HOME/.config"
    install -d -m755 -o "$TARGET_USER" -g "$TARGET_GID" "$KWIN_CONFIG"
    if ! sudo -u "$TARGET_USER" env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
            kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true; then
        env HOME="$TARGET_HOME" XDG_CONFIG_HOME="$KWIN_CONFIG" \
            kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
    fi
    chown "$TARGET_USER:$TARGET_GID" "$KWIN_CONFIG/kwinrc" 2>/dev/null || true
fi
if [ -S "/run/user/$TARGET_UID/bus" ]; then
    USER_ENV=(XDG_RUNTIME_DIR="/run/user/$TARGET_UID" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus")
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user daemon-reload || true
    if command -v qdbus6 >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting unloadScript limina-edge || true
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting loadScript \
            "$TARGET_HOME/.local/share/kwin/scripts/limina-edge/contents/code/main.js" limina-edge || true
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /Scripting start || true
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure || true
    fi
    # System extensions are rescanned by GNOME Shell at login. Enabling is
    # still attempted for a running GNOME session; a shell that has not seen
    # the new directory yet rejects it, and the setting is picked up after
    # the next login.
    if [ -d /usr/share/gnome-shell/extensions/limina@limina.dev ] \
        && command -v gnome-extensions >/dev/null 2>&1 \
        && pgrep -u "$TARGET_UID" -x gnome-shell >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" \
            gnome-extensions enable limina@limina.dev >/dev/null 2>&1 || true
    fi
fi

sudo systemctl daemon-reload
sudo systemctl reload polkit >/dev/null 2>&1 || true

cat <<EOF

Limina system files installed for $TARGET_USER.

The control socket is owned by $TARGET_USER, so no group re-login is needed.
Review /etc/limina/limina.env and pair:

  journalctl -u limina-system -f
  limina status

The daemon runs as the dedicated 'limina' system user. Its TLS key and peer
pins live in /var/lib/limina (0700, limina:limina), not in the desktop home.

Services installed but not enabled or started. Start them explicitly:

  systemctl --user daemon-reload
  systemctl --user start limina-bridge limina-agent

The helper is socket-activated:
  systemctl status limina-helper.socket
  systemctl status limina-helper
  systemctl status limina-system
EOF
