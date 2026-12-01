# Limina

**The threshold between machines.**

Limina is a software KVM: one keyboard and mouse control multiple computers
over the LAN, with focus following the pointer across screen edges.

## Status

Limina is now a symmetric KVM mesh. There is no controller/controlled role:
every node captures its local physical keyboard and pointer, joins the same
peer mesh, and sends input to the node that currently holds the logical focus.
The focus node is the only node that injects input and owns the visible pointer.

- SPAKE2 one-time-code pairing with pinned Ed25519 identities and mutual TLS;
- full-mesh peer sessions, with one deterministic dialer per pair;
- one logical focus shared by the peer set; focus moves when the pointer crosses
  a configured screen edge;
- physical input from any node can move the one logical pointer or type on the
  focused node;
- KDE KWin edge script and D-Bus bridge;
- privileged evdev/uinput helper that captures local devices on every node;
- tray agent with symmetric pairing, status, and a visual four-edge layout;
- root-owned system daemon and state.

Verified in two QEMU Debian nodes with real Plasma Wayland sessions and the
privileged helper: pairing, mesh reconnect, focus selection, a real KWin
cursor edge crossing, target warp, non-focus cursor hiding, helper restarts
without dropping the mesh, local capture/injection (`KEY_A`), and remote input
from the non-focused node injected into the focused node (`KEY_C`). Physical
two-host field testing remains open.

## Architecture

| Crate | Purpose |
|---|---|
| `limina-node` | Symmetric node daemon: capture, focus routing, helper injection |
| `limina-mesh` | Full-mesh TLS transport and deterministic session dedup |
| `limina-pair` | SPAKE2 pairing and pinned identity proofs |
| `limina-config` | Identity, TLS certificate, pinned peers |
| `limina-helper` | Root-owned evdev grab / uinput injection service |
| `limina-layout` | Local screen-edge graph |
| `limina-agent` | Tray, pairing, status, and visual layout UI |
| `limina-bridge` | KWin D-Bus edge bridge |
| `limina-ipc` | JSON-line control protocol |
| `limina-cli` | `limina` CLI |

Flow: every node's helper grabs local input → `limina-node` routes events to the
focus node → focus node injects through uinput → KWin edge event → focus
message to the peer on that edge.

## Pair and run

All machines use the same configuration. Install, run `sudo limina-setup` once,
then open the tray:

- **Pair device**: one node shows a code; the other enters the address and code.
- **Layout**: place paired machines on the four edges of this screen. The graph
  is local to each node and persisted under `/var/lib/limina/layout.json`.
- Every node captures its local keyboard and pointer all the time. There is no
  controller role and no per-boot Enable step.

The CLI can query status, discovery, pair, and layout:

```bash
limina status
limina discover
limina pair --connect 192.0.2.20:7382 --code 12345678
limina layout --revision 1 --edge 0:right:<peer-hex>:0
```

A focus edge is only honored on the node that currently holds focus. Input from
any other node is routed to that focus node.

## Installation

See `packaging/README.md`. The tarball installer creates the `limina` system
user and groups, installs root-owned `/etc/limina/limina.env`, the system
daemon/helper units, the udev rules, and the per-user agent/bridge units.

For Debian/Ubuntu, `packaging/deb/build.sh` builds an installable `.deb`, and
`packaging/deb/make-repo.sh` creates a local file:// APT repository. A KDE
autostart entry starts the tray and bridge at graphical login. The unit chowns
the control socket to the desktop UID; no group re-login is needed. The
**Limina** application-menu entry opens the tray window. `sudo
/usr/local/bin/limina-setup` writes the one common node configuration and
installs the KWin edge plugin.

Set `LIMINA_TARGET_UID` to each desktop user's UID; every node uses
`--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery`.

Closing the Limina window, choosing **Stop capture**, or quitting the tray
sends `Suspend` to the daemon before the UI exits. The daemon releases the
helper's device grabs and keeps local input local; the next UI launch offers
**Resume capture**. This is deliberately different from a tray hide. On a
single-keyboard setup, `Ctrl+Alt+Shift+F12` is consumed locally even when this
node is not the focus owner and reclaims focus with an explicit takeover.

## Security invariants

- All inter-node input is sent only to the current focus node.
- A non-focus node never injects; its physical devices are grabbed by the helper
  and its events are routed to the focus node.
- Focus changes are explicit mesh messages with a monotonic generation; stale
  focus messages are ignored.
- Pairing is SPAKE2 with transcript-bound confirmation and a single-use code.
  Each pairing hello carries an Ed25519 proof binding the peer id to the pinned
  self-signed TLS certificate.
- Mesh transport is mutual TLS with explicit certificate pinning.
- The helper starts disarmed, owns evdev/uinput, and never decides focus.
- The daemon runs as the dedicated `limina` user; the control socket is owned by
  `LIMINA_TARGET_UID` and other UIDs are rejected via `SO_PEERCRED`.
- The helper is further restricted to the exact `limina-system.service` cgroup.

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
