#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

TARGET_USER="${SUDO_USER:-$USER}"
if [ "$TARGET_USER" = "root" ]; then
    echo "Run this installer through sudo from the desktop user, not as root directly." >&2
    exit 1
fi
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"
TARGET_UID="$(id -u "$TARGET_USER")"
TARGET_GID="$(id -g "$TARGET_USER")"

if [ ! -x target/release/liminad ] || [ ! -x target/release/limina ] \
    || [ ! -x target/release/limina-bridge ] || [ ! -x target/release/limina-agent ] \
    || [ ! -x target/release/limina-helper ]; then
    CARGO="${CARGO:-$(command -v cargo 2>/dev/null || true)}"
    CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"
    "$CARGO" build --release -p liminad -p limina-cli -p limina-bridge -p limina-agent -p limina-helper
fi

sudo groupadd --system limina-helper 2>/dev/null || true
sudo groupadd --system limina 2>/dev/null || true
if ! id limina >/dev/null 2>&1; then
    sudo useradd --system --gid limina --home-dir /var/lib/limina \
        --no-create-home --shell /usr/sbin/nologin limina
fi

sudo install -Dm755 target/release/liminad /usr/local/bin/liminad
sudo install -Dm755 target/release/limina /usr/local/bin/limina
sudo install -Dm755 target/release/limina-bridge /usr/local/bin/limina-bridge
sudo install -Dm755 target/release/limina-agent /usr/local/bin/limina-agent
sudo install -Dm755 target/release/limina-helper /usr/local/libexec/limina-helper
sudo install -Dm755 packaging/limina-setup.sh /usr/local/bin/limina-setup
sudo ln -sf ../bin/limina-setup /usr/local/sbin/limina-setup

sudo install -Dm644 packaging/udev/70-limina.rules /etc/udev/rules.d/70-limina.rules
sudo install -Dm644 packaging/systemd/limina-helper.service /etc/systemd/system/limina-helper.service
sudo install -Dm644 packaging/systemd/limina-system.service /etc/systemd/system/limina-system.service
sudo install -Dm644 packaging/tmpfiles/limina.conf /etc/tmpfiles.d/limina.conf
sudo install -Dm644 packaging/autostart/limina.desktop /etc/xdg/autostart/limina.desktop
sudo install -Dm644 packaging/desktop/limina-agent.desktop /usr/share/applications/limina-agent.desktop
sudo systemd-tmpfiles --create /etc/tmpfiles.d/limina.conf || true
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=input --action=change

sudo install -d -m700 -o limina -g limina /var/lib/limina
sudo install -d -m755 -o limina -g limina /run/limina
sudo install -d -m755 /run/limina-helper
sudo rm -f /run/limina/helper.sock

sudo install -d -m755 /etc/limina
if [ ! -f /etc/limina/limina.env ]; then
    ROLE="${LIMINA_ROLE:-}"
    PEER="${LIMINA_PEER:-}"
    SEAT="${LIMINA_SEAT:-}"
    REMOTE_UNLOCK="${LIMINA_REMOTE_UNLOCK:-}"
    REQUIRE_ARM="${LIMINA_REQUIRE_ARM:-}"
    if [ -t 0 ] && [ -z "${LIMINA_NONINTERACTIVE:-}" ]; then
        if [ -z "$ROLE" ]; then
            read -r -p "Role [controlling/controlled]: " ROLE
        fi
        case "$ROLE" in
            controlling|controller)
                ROLE=controlling
                if [ -z "$PEER" ]; then
                    read -r -p "Controlled address (host:7381): " PEER
                fi
                ;;
            controlled|controlled)
                ROLE=controlled
                ;;
            *)
                echo "Unknown role '$ROLE'; leaving the template for manual editing." >&2
                ROLE=""
                ;;
        esac
        if [ -n "$ROLE" ] && [ -z "$SEAT" ]; then
            SEAT_FROM_LOGIND="$(loginctl show-session "${XDG_SESSION_ID:-}" -p Seat --value 2>/dev/null || true)"
            SEAT="${SEAT_FROM_LOGIND:-seat0}"
            read -r -p "logind seat [$SEAT]: " SEAT_INPUT
            SEAT="${SEAT_INPUT:-$SEAT}"
        fi
        if [ -n "$ROLE" ] && [ -z "$REMOTE_UNLOCK" ]; then
            read -r -p "Allow remote unlock? [y/N]: " REMOTE_UNLOCK
        fi
        if [ "$ROLE" = controlled ] && [ -z "$REQUIRE_ARM" ]; then
            read -r -p "Require local arm before remote focus? [y/N]: " REQUIRE_ARM
        fi
    fi
    if [ "$ROLE" = controlling ] && [ -z "$PEER" ]; then
        ROLE=""
    fi
    if [ -n "$ROLE" ]; then
        ARGS="--role $ROLE"
        if [ "$ROLE" = controlling ]; then
            ARGS="$ARGS --connect $PEER"
        else
            ARGS="$ARGS --listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382"
        fi
        case "$REMOTE_UNLOCK" in
            y|Y|yes|YES|1|true) ARGS="$ARGS --allow-remote-unlock" ;;
        esac
        if [ "$ROLE" = controlled ]; then
            case "$REQUIRE_ARM" in
                y|Y|yes|YES|1|true) ARGS="$ARGS --require-arm" ;;
            esac
        fi
        {
            echo "LIMINA_TARGET_UID=$TARGET_UID"
            echo "LIMINA_SEAT=${SEAT:-seat0}"
            echo "LIMINAD_ARGS=$ARGS"
        } | sudo tee /etc/limina/limina.env >/dev/null
        echo "Wrote /etc/limina/limina.env for role $ROLE."
    else
        sudo install -m644 packaging/systemd/limina.env.example /etc/limina/limina.env
        sudo sed -i "s/^LIMINA_TARGET_UID=.*/LIMINA_TARGET_UID=$TARGET_UID/" /etc/limina/limina.env
        echo "Edit /etc/limina/limina.env (role, peer address, remote unlock) before pairing."
    fi
fi
if ! grep -q '^LIMINA_TARGET_UID=' /etc/limina/limina.env; then
    echo "LIMINA_TARGET_UID=$TARGET_UID" | sudo tee -a /etc/limina/limina.env >/dev/null
fi
if ! grep -q '^LIMINA_SEAT=' /etc/limina/limina.env; then
    echo "LIMINA_SEAT=seat0" | sudo tee -a /etc/limina/limina.env >/dev/null
fi

# Remove the old per-user daemon unit: the daemon now owns the TLS key and
# peer pins in /var/lib/limina, outside the desktop user's reach.
if [ -f "$TARGET_HOME/.config/systemd/user/limina.service" ]; then
    sudo -u "$TARGET_USER" XDG_RUNTIME_DIR="/run/user/$TARGET_UID" \
        systemctl --user disable --now limina 2>/dev/null || true
    rm -f "$TARGET_HOME/.config/systemd/user/limina.service"
fi

install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.config/systemd/user"
install -d -o "$TARGET_USER" -g "$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"
install -Dm644 -o "$TARGET_USER" -g "$TARGET_GID" packaging/systemd/limina-bridge.service "$TARGET_HOME/.config/systemd/user/limina-bridge.service"
install -Dm644 -o "$TARGET_USER" -g "$TARGET_GID" packaging/systemd/limina-agent.service "$TARGET_HOME/.config/systemd/user/limina-agent.service"
cp -r assets/kwin/limina/. "$TARGET_HOME/.local/share/kwin/scripts/limina-edge/"
chown -R "$TARGET_USER:$TARGET_GID" "$TARGET_HOME/.local/share/kwin/scripts/limina-edge"

if command -v kwriteconfig6 >/dev/null 2>&1; then
    sudo -u "$TARGET_USER" kwriteconfig6 --file kwinrc --group Plugins --key limina-edgeEnabled true || true
fi
if [ -S "/run/user/$TARGET_UID/bus" ]; then
    USER_ENV=(XDG_RUNTIME_DIR="/run/user/$TARGET_UID" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$TARGET_UID/bus")
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user daemon-reload || true
    sudo -u "$TARGET_USER" env "${USER_ENV[@]}" systemctl --user enable --now limina-agent limina-bridge || true
    if command -v qdbus6 >/dev/null 2>&1; then
        sudo -u "$TARGET_USER" env "${USER_ENV[@]}" qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure || true
    fi
fi

sudo systemctl daemon-reload
sudo systemctl enable --now limina-helper
sudo systemctl enable limina-system
sudo systemctl restart limina-system

cat <<EOF

Limina system files installed for $TARGET_USER.

The control socket is owned by $TARGET_USER, so no group re-login is needed.
Review /etc/limina/limina.env and pair:

  journalctl -u limina-system -f
  limina status

The daemon runs as the dedicated 'limina' system user. Its TLS key and peer
pins live in /var/lib/limina (0700, limina:limina), not in the desktop home.

Agent and edge bridge are enabled when a user systemd bus was available.
They start immediately when the bus is present. If they did not:

  systemctl --user daemon-reload
  systemctl --user enable --now limina-bridge limina-agent

Check the helper:
  systemctl status limina-helper
  systemctl status limina-system
