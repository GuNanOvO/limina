# Limina packaging

This tree contains the system integration for the current loopback current build.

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
limina pair --connect 127.0.0.1:7382 --code <code-from-controlled-side>
limina enable
limina status
```

The current transport rejects non-loopback addresses because peer TLS is not
implemented yet. That restriction is enforced in `liminad`, not just in the
CLI.

## Helper verification

```bash
systemctl status limina-helper
journalctl -u limina-helper -f
```

The helper starts disarmed; it opens devices only after an explicit `grab`
request. It never grants focus or scans peer input.
