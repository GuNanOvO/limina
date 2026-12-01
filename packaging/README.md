# Limina packaging

This tree contains the system integration for the current build.

## Trust boundary

- `limina-helper` runs as root, owns `/dev/input/event*` and `/dev/uinput`, and
  requires the client to run as the dedicated `limina` user inside
  `/system.slice/limina-system.service`.
- `limina-system.service` runs `liminad` as the dedicated `limina` system user.
  Its TLS key, pinned peers, and per-boot state live in `/var/lib/limina`
  (0700, `limina:limina`). The desktop user cannot read them.
- `/etc/limina/limina.env` is root-owned. It selects the role, target desktop
  UID, peer address, and whether remote unlock is allowed.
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
sudo apt install ./dist/deb/limina_0.0.0_amd64.deb
sudo limina-setup
```

A KDE autostart entry starts the tray and bridge at graphical login, and the
application menu gets a **Limina** entry (`limina-agent --show`). The tray's
**Setup** page can bootstrap an unconfigured daemon through `pkexec`.
`/usr/local/bin/limina-setup` is also the first-run wizard; it writes `/etc/limina/limina.env`,
installs/enables the KWin edge plugin for the desktop user, starts the tray and
bridge when a graphical session bus exists, and asks for remote-unlock, arm,
and auto-enable policy. The installed tray exposes the same role and screen
arrangement controls through **Setup** and **Layout**; applying from the GUI
uses `pkexec limina-setup` and restarts the daemon. No logout is required for
the control socket.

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

Controller example:

```bash
LIMINA_TARGET_UID=1000
LIMINAD_ARGS=--role controlling --connect 192.0.2.20:7381
```

Controlled example:

```bash
LIMINA_TARGET_UID=1000
LIMINAD_ARGS=--role controlled --listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382
# Add --require-arm to require the agent's Arm remote input action.
# Remote unlock: add --allow-remote-unlock on BOTH peers.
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

Each boot starts disabled. Press **Enable input** in the tray, or answer yes to
the wizard's auto-enable prompt (`LIMINA_AUTO_ENABLE=1` for noninteractive
setup) to add `--allow-unenabled`.

Pair through the tray's **Pair device…** action. The controlled side shows the
one-time code; enter it on the controller.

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

The full path was exercised in QEMU Plasma: seat0 Wayland session, remote
unlock, and controlled uinput injection. The remaining field test is physical
hardware.
