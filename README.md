# Limina

**The threshold between machines.**

Limina is a software KVM: one keyboard and mouse control multiple computers
over the LAN, with focus following the pointer across screen edges.

## Status

This repository implements the core of a two-machine system:

- versioned framed protocol with role handshake, focus epochs, and sequenced input;
- fail-closed focus/lock state machine for controlling and controlled sides;
- SPAKE2 one-time-code pairing with pinned Ed25519 identities and TLS certificates;
- per-boot enable permits stored under `/run/limina`;
- mutual TLS with explicitly pinned self-signed certificates;
- a KWin edge script and D-Bus bridge, plus an X11 root-pointer bridge;
- a privileged evdev/uinput helper;
- a tray agent with a short-code pairing window and LAN discovery;
- a dedicated system daemon with root-owned configuration and state;
- CLI, systemd units, udev rules, UDP discovery, and an N-machine layout graph.

In progress: the N-machine layout graph and announcements, UDP discovery, and
hotplug-add capture exist; simultaneous multi-peer sessions and local cursor
hiding/edge pushback are not complete. Post-login remote unlock is implemented
and was validated against a real Plasma Wayland lock screen in QEMU.

Two daemons have been exercised on separate hosts over a LAN with mutual TLS.
A virtual evdev source and the laptop's physical keyboard were grabbed on the
controller, forwarded, and delivered through the controlled helper's uinput
device. The controlled virtual keyboard produced the expected `A` press/release
and other physical key events. The installed KWin edge script also triggered a
real handoff through the D-Bus bridge without a CLI edge command.

The system deployment was validated in a privileged systemd container and in
two QEMU Debian guests with a Plasma Wayland seat0 session. The QEMU test
covered paired TLS, enable, edge handoff, QEMU keyboard capture, controlled
uinput injection (`KEY_A`/`KEY_B` observed by evtest), local preemption, and
remote unlock of the real Plasma lock screen. A physical two-machine deployment
is still the remaining field test.

## Architecture

| Crate | Role |
|---|---|
| `limina-proto` | Versioned wire messages and frame encoding |
| `limina-core` | Focus/lock/lease state machine |
| `limina-net` | Async framed transport and Hello handshake |
| `limina-tls` | Pinned mutual TLS |
| `limina-pair` | SPAKE2 pairing, key confirmation, wire framing |
| `limina-session` | Role-aware handoff, input batches, acknowledgements |
| `limina-config` | Identity, TLS certificate, pinned peers, per-boot permit |
| `limina-input` | evdev capture and uinput injection |
| `limina-helper` | Root service that owns input devices and the helper socket |
| `limina-agent` | Tray controls and short-code pairing window |
| `limina-ipc` | JSON-line control protocol |
| `limina-bridge` | KWin D-Bus edge bridge |
| `limina-cli` | `limina` CLI |
| `liminad` | Session daemon |

Flow: KWin script → D-Bus bridge → daemon control socket → `SessionState` →
pinned TLS → framed protocol → peer daemon → privileged helper → evdev/uinput.

## Pair and run

The installed daemon runs as the dedicated `limina` system user with its
keys and peer pins in `/var/lib/limina`; role, target desktop UID, and the
remote-unlock flag live in root-owned `/etc/limina/limina.env`. The desktop
user controls it through `/run/limina/control.sock`, owned by the desktop UID.

After login, the `limina-agent` tray icon opens a status window. The same
window has **Setup** and **Layout** pages:

- **Setup** chooses whether this machine controls or is controlled, the other
  machine's session address, auto-enable, remote unlock, and arm policy. Applying
  asks for administrator authentication and restarts the daemon.
- **Layout** shows this screen with four edge slots. Put a paired machine on
  any edge with the slot menu, then press **Apply arrangement**. The daemon uses
  that graph to decide which edge is allowed to take focus.

On the controlled machine choose **Pair device…** to show the one-time code; on
the controller enter the code there. Pairing alone does not forward input: each
boot begins disabled unless `--allow-unenabled` was selected in `limina-setup`
or the desktop user presses **Enable input** in the tray. On a controlled machine with
`--require-arm` in `LIMINAD_ARGS`, press **Arm remote input** in the agent before
the controller can take over. The CLI can query status/discovery and issue the
same control commands as the agent:

```bash
limina status
limina discover       # if the daemon runs with --discovery
```

If multiple peers are pinned, pass `--peer-id <32-hex>` to the controller for the
single-link mode. For N links, add `--multi` to the controller's
`LIMINAD_ARGS`, then use the visual **Layout** page or configure edges with:

```bash
limina layout --revision 1 \
  --edge 0:right:<peer-hex>:0 \
  --edge 0:left:<other-peer-hex>:0
```

The daemon dials every pinned peer that has a session address and permits only
one Held owner at a time. `--multi` mode is still experimental.

## Installation

See `packaging/README.md`. The tarball installer creates the `limina` system
user and groups, installs root-owned `/etc/limina/limina.env`, the system
daemon/helper units, the udev rules, and the per-user agent/bridge units.

For Debian/Ubuntu, `packaging/deb/build.sh` builds an installable `.deb`, and
`packaging/deb/make-repo.sh` creates a local file:// APT repository. A KDE
autostart entry starts the tray and bridge at graphical login, even before the
daemon is configured, so the tray's **Setup** page can choose the role and
address from the GUI. The unit chowns the control socket to the desktop UID;
no group re-login is needed. The **Limina** application-menu entry opens the
tray window; `sudo /usr/local/bin/limina-setup` remains available as a CLI
fallback and the **Layout** page configures screen placement afterwards.

For a two-machine test, set `LIMINA_TARGET_UID` to each desktop user's UID and
choose one role in `/etc/limina/limina.env`; TLS is required unless an
explicit `--insecure-loopback` test is added to `LIMINAD_ARGS`.

## Security invariants

- No grab or injection without a matching focus epoch and `FocusGranted`.
- A locked or unknown lock state forces local safety and releases ownership.
- Local controlled-side input preempts remote injection and blocks immediate
  remote re-focus for two seconds.
- Loss of the controller's capture stream or helper heartbeat releases focus.
- Remote unlock is opt-in (`--allow-remote-unlock` on both peers), still requires
  the per-boot enable permit, and only applies to a locked post-login session.
  Greeter, LUKS, and pre-login screens are out of scope; the Plasma Wayland
  lock-screen path is covered by the QEMU integration test.
- `--require-arm` on the controlled side rejects `TakeFocus` until the local
  agent arms remote input for a 30-second window.
- Input sequences must increase; the receiver acknowledges the applied sequence.
- Pairing is SPAKE2 with a transcript-bound HMAC confirmation and a single-use
  code. Each pairing hello carries an Ed25519 proof binding the peer id to the
  self-signed TLS certificate; the certificate is pinned only after confirmation.
- Session transport is mutual TLS; each side rejects any certificate except the
  one pinned during pairing.
- The helper starts disarmed, owns all evdev/uinput access, and never decides
  focus. The daemon runs as a dedicated system user; desktop users only get
  the control socket group, not the helper socket or state directory.
- The control socket is owned by `LIMINA_TARGET_UID`; other local UIDs are
  rejected at `SO_PEERCRED`, so group membership and a logout are not part of
  the authorization path.
- The helper requires the client uid and exact system cgroup; it does not
  authorize by executable path alone. Physical and virtual input nodes remove
  `uaccess`.
- `--insecure-loopback` is an explicit test-only escape hatch and requires a
  loopback address.

The daemon, TLS private key, and peer pins are owned by the dedicated `limina`
system user (`/var/lib/limina`, mode 0700). The helper requires the connecting
client to run as the dedicated `limina` system user inside
`/system.slice/limina-system.service`; the desktop user cannot edit that unit or
its environment file. System mode resolves the lock state from active logind
sessions of `LIMINA_TARGET_UID` on `LIMINA_SEAT`, and rejects a mixed
locked/unlocked result.

The control socket is a UID API for the desktop user, not a process
attestation boundary. Without `--require-arm`, the controlled side still trusts
a paired controller's `TakeFocus`; only the post-preemption cooldown prevents an
immediate re-grab.

## Development

Rust stable ≥ 1.85 (edition 2024) is required.

```bash
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets --all-features
cargo fmt --check
```

The uinput smoke test is ignored by default because `/dev/uinput` is normally
root- or group-restricted. After temporarily adding your test user to
`limina-helper`:

```bash
sudo -u <user> sg limina-helper -c 'cargo test -p limina-input -- --ignored'
```

## Name

*Limina* is the plural of Latin *limen* ("threshold").
