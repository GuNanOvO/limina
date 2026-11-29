# Limina packaging

This tree contains the system integration for the current build.

## Groups and devices

- `limina-helper`: owns `/dev/input/event*` and `/dev/uinput` via the udev
  rule. Only the root helper runs with this group.
- `limina`: may connect to `/run/limina/helper.sock`; add your desktop user
  with `usermod -aG limina $USER` and re-login.

## Install

```bash
sudo ./packaging/install.sh
```

Then edit `~/.config/limina/daemon.env`, start the user daemon, and pair:

```bash
systemctl --user start limina

# On the controlled machine:
liminad --pair --role controlled --pair-listen 0.0.0.0:7382
# On the controller:
limina pair --connect <controlled-ip>:7382 --code <code>
limina status
```

The `limina-agent` user unit owns the tray and short-code pairing window.
Enable it after login:

```bash
systemctl --user enable --now limina-agent
```

Pairing uses SPAKE2 over plaintext and pins the peer's self-signed TLS
certificate only after confirmation. Session traffic requires mutual TLS; both
sides reject unpinned certificates.

## Helper verification

```bash
systemctl status limina-helper
journalctl -u limina-helper -f
```

The helper starts disarmed; it opens devices only after an explicit `grab`
request. It never grants focus or scans peer input.
