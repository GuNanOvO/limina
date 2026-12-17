# Limina

<p align="center">
  <img src="assets/branding/limina-wordmark-banner.svg" alt="Limina wordmark" width="520">
</p>

**The threshold between machines.**

Limina is a software KVM: one keyboard and mouse control multiple computers
over the LAN, with input following accepted links across configured screen
edges.

## Status

Limina is now a symmetric KVM mesh. There is no controller/controlled role:
every node captures its local physical keyboard and pointer, joins the same
peer mesh, and offers that input to the target it is currently linked to. A
node has one outbound link (the node it operates); inbound links are one in
the default exclusive conflict mode and may be multiple in blend mode. The
outbound and inbound directions are independent. The target accepts the link
and injects input. Focus is only a UI/compatibility projection of the outbound
link, not a routing authority.

- SPAKE2 one-time-code pairing with pinned Ed25519 identities and mutual TLS;
- network objects with member snapshots and full-mesh peer sessions; a node may
  store several networks but only one is active; mesh wire
  `MESH_VERSION = 9` rejects mismatched peers at `Hello` with structured
  diagnostics;
- per-target accepted leases; a source sends input only to its active outbound
  target, and the target validates each claim and release;
- network-wide topology: every machine has at most one neighbour on each side,
  reciprocal edges are validated, and edits converge by Lamport revision/author;
- physical input from any node can move the pointer or type on its accepted
  target; capture-off targets still accept input and the return edge;
- session edge bridge: KWin D-Bus script on KDE Plasma, pointer polling on X11,
  wlroots layer-shell capture bars on Sway/Hyprland/compatible compositors,
  selected at runtime;
- privileged evdev/uinput helper that captures local devices on every node;
- tray agent with light/dark themes, responsive topology and shortcut dialogs, native-paced wheel scrolling, staged pairing with cancel, and visible capture/sync diagnostics;
- root-owned system daemon and state.

## Architecture

| Crate | Purpose |
|---|---|
| `limina-node` | Symmetric node daemon: capture, per-target leases, helper injection |
| `limina-mesh` | Full-mesh TLS transport and deterministic session dedup |
| `limina-pair` | SPAKE2 v2 pairing, encrypted metadata, and pinned Ed25519 identities |
| `limina-config` | Identity, TLS certificate, pinned peers |
| `limina-helper` | Socket-activated, unprivileged evdev grab / uinput injection service |
| `limina-layout` | Validated device topology and local edge projection |
| `limina-agent` | Tray, networks, pairing, status, and topology UI |
| `limina-bridge` | Session edge bridge; backend selected at runtime |
| `limina-ipc` | JSON-line control protocol |
| `limina-cli` | `limina` CLI |

The `limina-agent` window and tray UI render `egui` through a `winit` +
`glutin` + `egui_glow` stack rather than `eframe`.

Flow: every node's helper grabs local input → `limina-node` resolves the active
outbound target → target accepts the claim and injects through uinput → the
source sends input only while the lease is active. Reaching the entry edge from
inside the target releases the lease and returns input locally.

## Install

One-line install from a published GitHub release (POSIX `sh`, works over SSH
without a GUI):

```sh
curl -fsSL https://github.com/GuNanOvO/limina/releases/latest/download/get-limina.sh \
  | LIMINA_VERSION=0.4.0 sh
```

Or use a local checkout:

```sh
LIMINA_VERSION=0.4.0 ./packaging/get-limina.sh
```

The installer detects APT/DNF/pacman distributions, downloads the matching
package plus `SHA256SUMS`, verifies the checksum, installs it, and offers
`limina setup` only when a controlling terminal is available. Immutable
ostree/NixOS/SteamOS systems are detected and receive layering instructions
instead of a forced `/usr` write. `LIMINA_REPO_BASE` can point at a mirror or
the static repository described in `packaging/README.md`.

### Static APT/RPM repository

The release workflow publishes signed-or-clearly-unsigned APT metadata under
`apt/` and RPM `repodata` under `rpm/` on GitHub Pages when Pages deployment is
enabled. Configure your client with the URL printed by your fork's Pages
deployment; the repository never hardcodes an owner or domain.

## Pair and run

All machines use the same configuration. Install, run `sudo limina-setup` once,
then open the tray:

- **Add device**: any member of the active network can show a code; the joining
  device enters the address and code and is admitted to the whole network.
  Pairing v2 runs SPAKE2 with role/session-bound confirmations, then exchanges
  the self-signed Ed25519 certificate, network/device metadata, and explicit
  join/create/auto intent in ChaCha20-Poly1305-encrypted metadata followed by an
  encrypted acknowledgement.
- **Network & devices**: each machine is a card with Left/Right/Top/Bottom
  neighbours. The graph is network-wide and synchronized; a node can edit any
  member's sides.
- **Networks**: a node can keep multiple networks, but only one is active.
  *Pause capture* stops local capture and forwarding but keeps inbound input and
  the return edge available. *Away from network* ends links touching this node
  and temporarily pauses this node's participation without dropping membership. *Leave network*
  removes this node's membership.
  *Remove device* lets any member remove another member from the active network
  (equal-member authority). The removal is tombstoned, propagates through a
  higher-epoch snapshot, and the removed device disconnects and must be added
  again. *Dissolve network* removes it for every connected member (a tombstone
  prevents an old invitation from resurrecting it).
- Capture is opt-in per session; there is no per-boot Enable step.

The CLI can query status, discovery, pairing, and topology:

```bash
limina status
limina discover
limina pair join 192.0.2.20:7382 12345678
limina discover --interface tailscale0 --target 100.64.0.2:7384
```

Discovery skips loopback and default container bridges. Overlay/VPN interfaces
can be selected explicitly with `--interface PATTERN` or
`LIMINA_DISCOVERY_INCLUDE`; `LIMINA_DISCOVERY_EXCLUDE` removes interfaces.
Because Tailscale/WireGuard/TUN are usually point-to-point, use
`--target IP:PORT` (or `LIMINA_DISCOVERY_TARGET`) for directed discovery.
The agent UI follows the same environment configuration. The main status view
shows capture blockers and effective-capture state, online device counts, and
peer or snapshot-sync errors; long-running control requests and Windows UAC
prompts run outside the worker loop so status updates, navigation, and exit
remain responsive.

An edge crossing is resolved locally by the node producing physical input; it
claims the peer on that side. In exclusive mode the target admits one inbound
source and rejects a conflicting claim; blend mode admits multiple sources and
lets local input coexist. Capture-off targets still accept injected input and
can return it through their entry edge.

To play a full-screen game without accidental edge switching, pause edge
switching temporarily with `limina suppress on` (resume with
`limina suppress off`) or the configurable shortcut, default
`Ctrl+Alt+Shift+Pause` (configurable). Change it with
`limina suppress-shortcut set --shortcut "Ctrl+Alt+Shift+Pause"` (query with
`limina suppress-shortcut get`). When input is remote, pressing the shortcut
toggles the pause on the currently controlled device. The remote feedback is
an in-window toast in `limina-agent`, so it is not guaranteed visible while the
agent window is hidden or minimized to the tray. The pause is memory-only:
it is never saved, and disconnect, watchdog recovery, lock/sleep/secure-desktop
blocking, reconnect, or the pull-input-back shortcut clears it and returns
local control. The pause blocks edge-triggered switching only; manual
`limina operate`/`limina focus` remains available.

Clipboard sync remains off by default on Linux and for Windows script, portable,
and archive installs: start `liminad --clipboard` and `limina-bridge --clipboard`,
or use `install-service.ps1 -Clipboard` on Windows. The Windows MSI's
default-enabled `Clipboard` feature appends `--clipboard` to the service; it
can be deselected in the interactive feature tree or excluded from unattended
installs with feature properties. Clipboard text, PNG images, and `text/uri-list` files are
chunked over the reliable TCP mesh; the UDP pointer path is never used. The
Windows clipboard sync supports plain Unicode text (`CF_UNICODETEXT`) and
bounded PNG images, reading a native PNG format when present or converting an
uncompressed 24/32-bit CF_DIB to PNG; remote images are written back as CF_DIB
plus PNG. Windows file clipboard transfer (`CF_HDROP`) is not implemented and
file formats are not advertised (Linux helpers support text, PNG images, and
`text/uri-list` files). Coexistence with external Windows clipboard managers
under rapid alternating copies remains a real-desktop validation boundary.
Offers
mentioning `x-kde-passwordManagerHint` are abandoned before any data is read,
and received
files are written only to a private `$XDG_RUNTIME_DIR/limina/clipboard/`
directory after path/hash validation.

## Installation

See `packaging/README.md`. The tarball installer creates the `limina` system
user and groups, installs root-owned `/etc/limina/limina.env`, the system
daemon/helper units, the udev rules, and the per-user agent/bridge units.

For Debian/Ubuntu, `packaging/nfpm/build.sh` builds `.deb`, `.rpm`, and Arch
`.pkg.tar.zst` packages from one config, and `packaging/deb/make-repo.sh`
creates a local file:// APT repository from the nfpm-built `.deb`. Release
builds run on an Ubuntu 22.04 glibc baseline. No autostart entry is active
by default; the Settings page can enable a per-user one, and packages ship
`/usr/share/limina/autostart/limina.desktop` as an opt-in template. The unit
chowns the control socket to the desktop UID; no group re-login is needed. The
**Limina** application-menu entry opens the tray window.
`sudo /usr/local/bin/limina-setup` is the explicit setup step: it preserves an
existing `/etc/limina/limina.env`, installs the KWin edge plugin for KDE
Plasma, and starts the services.

Set `LIMINA_TARGET_UID` to each desktop user's UID; every node uses
`--listen 0.0.0.0:7381 --pair-listen 0.0.0.0:7382 --discovery`.

Closing the Limina window asks whether to hide it in the tray or quit when a
tray can hide the window. Hiding only hides the window; capture and networking
continue. Native Wayland and tray-less sessions offer quit or cancel instead,
because the toplevel cannot be hidden there. A service-backed agent quit only
exits the tray UI and leaves the system daemon/helper running; a portable agent
quit sends `Shutdown` and stops its child node. The portable node embeds the
ordinary-user helper, so a portable install runs two processes (agent + node)
and leaves no helper process behind. A signal from
a logout or user-unit restart only sends `Suspend`, so the system services
survive the session. On a single-keyboard setup,
`Ctrl+Alt+Shift+F12` is consumed locally even when this node is not the
outbound owner; it cancels every link touching this node and returns input
locally.

## Security invariants

- Inter-node input is sent only to the node that accepted the sender's active
  outbound lease.
- A target injects only while its inbound lease names that source and epoch;
  claims, releases, and session changes clear stale grants.
- Lease claims, acknowledgements, and releases carry epochs; stale or
  mismatched messages are rejected and do not restore a lease.
- Pairing is SPAKE2 v2 with role/session-bound directional confirmations and a
  single-use code. After both confirmations succeed, the self-signed Ed25519
  certificate (whose SPKI derives the peer id), network metadata, and explicit
  pairing intent travel in ChaCha20-Poly1305-encrypted metadata authenticated by
  the transcript, followed by an encrypted acknowledgement; pairing hello frames
  carry no separate Ed25519 proof.
- Mesh transport is mutual TLS requiring valid self-signed Ed25519 peer
  certificates whose derived peer ids match trusted paired members.
- The helper starts disarmed, owns evdev/uinput, and never decides links.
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
