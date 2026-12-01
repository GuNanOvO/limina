# Limina packaging

This tree contains the system integration for the current build.

## Trust boundary

- `limina-helper` runs as root, owns `/dev/input/event*` and `/dev/uinput`, and
  requires the client to run as the dedicated `limina` user inside
  `/system.slice/limina-system.service`.
- `limina-system.service` runs `liminad` as the dedicated `limina` system user.
  Its TLS key, pinned peers, and per-boot state live in `/var/lib/limina`
  (0700, `limina:limina`). The desktop user cannot read them.
- `/etc/limina/limina.env` is root-owned. It selects the target desktop UID and
  the common mesh listen/pair addresses; there is no controller role.
- The desktop user owns `/run/limina/control.sock` (the unit chowns it to
  `LIMINA_TARGET_UID`) and may use it for status, pairing, enable/disable, and
  edge hints. The helper socket itself requires the `limina` system-user uid.

## Install

From a tarball/source tree:

```bash
sudo ./packaging/install.sh
```

Or build a Debian package and local APT repository:

```bash
packaging/deb/build.sh
packaging/deb/make-repo.sh
sudo apt install ./dist/deb/limina_0.3.20_amd64.deb
sudo limina-setup
```

A KDE autostart entry starts the tray and bridge at graphical login, and the
application menu gets a **Limina** entry (`limina-agent --show`).
`/usr/local/bin/limina-setup` writes the common node configuration, installs
and enables the KWin edge plugin, and starts the tray/bridge. The tray exposes
symmetric pairing and screen arrangement through **Pair** and **Layout**. No
logout is required for the control socket.

The installer creates the `limina` system user, installs the units, and, when
run from a terminal, asks for the role, peer address, seat, remote-unlock, and
arm policy. It enables the agent/bridge and KWin edge plugin when a user systemd
bus is available. To avoid prompts, set `LIMINA_ROLE`, `LIMINA_PEER`,
`LIMINA_SEAT`, `LIMINA_REMOTE_UNLOCK=1`, and `LIMINA_REQUIRE_ARM=1` (or
`LIMINA_NONINTERACTIVE=1`).

If `/etc/limina/limina.env` already exists it is left untouched. Edit it as
root:

```bash
sudoedit /etc/limina/limina.env
```

Every node uses the same configuration:

```bash
LIMINA_TARGET_UID=1000
LIMINAD_ARGS=--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery
```

After editing:

```bash
sudo systemctl restart limina-system
journalctl -u limina-system -f
```

X11 sessions use the same bridge binary; it switches to root-pointer polling
automatically when `XDG_SESSION_TYPE=x11` (or with `--x11`).

The wizard starts the per-user pieces when it can reach the user systemd bus;
otherwise start them after login:

```bash
systemctl --user daemon-reload
systemctl --user enable --now limina-bridge
systemctl --user enable --now limina-agent
```

Input capture starts with the daemon; there is no per-boot Enable step.

Pair through the tray's **Pair device** page. One node shows the one-time code;
enter it with the other node's address on another node.

## Helper verification

```bash
systemctl status limina-helper
journalctl -u limina-helper -f
limina status
```

The helper starts disarmed; it opens devices only after an explicit `grab`
request. It never grants focus or scans peer input. `WatchdogSec=30s` on both
the helper and daemon makes a stuck writer or loop fatal instead of leaving
input grabbed.

The full path was exercised in QEMU Plasma: seat0 Wayland sessions, symmetric
pairing, a real KWin cursor edge crossing, target warp, local
capture/injection, remote input from a non-focus node, non-focus cursor
hiding, and helper restarts that leave the mesh intact. The remaining field
test is physical hardware.
