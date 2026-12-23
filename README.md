# Limina

<p align="center">
  <img src="assets/branding/limina-wordmark-banner.svg" alt="Limina wordmark" width="520">
</p>

<p align="center">
  <strong>The threshold between machines.</strong>
</p>

<p align="center">
  English | <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="https://github.com/GuNanOvO/limina/actions/workflows/ci.yml"><img src="https://github.com/GuNanOvO/limina/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/GuNanOvO/limina/actions/workflows/windows.yml"><img src="https://github.com/GuNanOvO/limina/actions/workflows/windows.yml/badge.svg" alt="Windows CI"></a>
  <a href="https://github.com/GuNanOvO/limina/releases"><img src="https://img.shields.io/github/v/release/GuNanOvO/limina?display_name=tag" alt="Latest release"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0"></a>
  <a href="#platform-support"><img src="https://img.shields.io/badge/platform-Linux%20%7C%20Windows-lightgrey.svg" alt="Platforms: Linux and Windows"></a>
</p>

Limina is a symmetric, peer-to-peer software KVM for Linux and Windows. One
physical keyboard and mouse can control several computers over a LAN. Every
machine is an equal member of a network: there is no controller/controlled
role, no server, and no central broker.

Input follows explicit edge crossings between adjacent screens and per-target
accepted leases. A node that is not sharing its own keyboard and mouse can
still be operated and can hand input back through the edge it entered.

## Highlights

- **Peer-to-peer mesh** — any member can show a one-time pairing code; a new
  device joins the whole network through any existing member. Multiple
  networks can be stored, with one active at a time.
- **End-to-end authenticated transport** — SPAKE2 one-time-code pairing with
  pinned Ed25519 identities and mutual TLS 1.3 over QUIC on UDP 29381,
  carrying the LWP v1 five-lane protocol (Lane 0 pointer/calibration
  datagrams, Lane 1 input, Lane 2 control, Lane 3/4 bulk streams). Pairing
  uses TCP 29382 and LAN discovery uses UDP 29383; discovery is only a
  candidate hint and never grants trust.
- **Linux, including headless setups** — the node runs as the dedicated
  unprivileged `limina` system user; `limina-helper` runs as the unprivileged
  `limina-helper` user with an empty capability set and owns `evdev`/`uinput`
  through udev. KDE Plasma (KWin script), GNOME Wayland (Shell extension +
  bridge), X11, and wlroots/compatible compositors are supported through the
  runtime-selected `limina-bridge`. A keyboard-less SSH host can be configured
  with the CLI.
- **Windows** — the MSI installs a `LiminaNode` service (Session 0,
  LocalSystem), a per-session `limina-helper`, and a medium-integrity tray
  agent with per-machine autostart. The bundled `install-service.ps1` script
  registers the same service and per-session helper layout for portable ZIPs;
  it does not install or autostart the tray agent. Portable mode (running
  `limina-node.exe` directly without `--service`) embeds the ordinary-user
  helper in the node process. UIPI and secure-desktop boundaries fail closed
  by default; lock-screen and UAC secure-desktop input are explicit opt-ins
  on the installed service.
- **Symmetric capture model** — “Capture” controls whether a node's own
  keyboard and mouse may leave it; it does not block inbound input or the
  return edge. Per-target leases, conflict modes, emergency watchdog, and a
  configurable edge-suppress shortcut keep multi-machine setups recoverable.
- **Opt-in clipboard** — Linux Wayland (through the `limina-bridge`
  data-control backend) supports text, PNG images, and `text/uri-list` files;
  X11 clipboard sync is unsupported. Windows supports bounded Unicode text and
  PNG images. Clipboard transports are off by default on Linux, portable, and
  script installs and can be excluded from the Windows MSI feature tree.
- **Tray UI and CLI** — a light/dark `egui` desktop UI covers pairing,
  networks, topology, status, diagnostics, settings, and shortcuts; `limina`
  exposes status, discovery, pairing, topology, leases, and diagnostics.

## Interface

<p align="center">
  <img src="docs/screenshots/status-en.png" alt="Status view showing a paused sharing session with two connected devices" width="620">
</p>

<p align="center">
  <img src="docs/screenshots/layout-en.png" alt="Network topology view showing two connected devices with side-by-side screens and the screen-edge calibration button" width="680">
</p>

<p align="center">
  <img src="docs/screenshots/calibration-en.png" alt="Full-screen screen-edge calibration overlay with range lines and save, restore, and cancel controls" width="680">
</p>

The screenshots show the English desktop UI captured on Linux/X11 with two
dry-run nodes on a loopback network.

## Install

### Linux

One-line install from a published GitHub release (POSIX `sh`, works over SSH
without a GUI):

```sh
curl -fsSL https://github.com/GuNanOvO/limina/releases/latest/download/get-limina.sh \
  | LIMINA_VERSION=0.4.0 sh
```

Or run the installer script from a local checkout (it downloads the selected
published package):

```sh
LIMINA_VERSION=0.4.0 ./packaging/get-limina.sh
```

The installer detects APT/DNF/pacman distributions, downloads the matching
package plus `SHA256SUMS`, verifies the checksum, installs it, and offers setup
when a controlling terminal is available. Immutable ostree systems
(Silverblue/Kinoite/Bazzite) layer the RPM through `rpm-ostree` and ask for a
reboot instead of writing into `/usr`; SteamOS and NixOS are reported as
unsupported package targets with guidance instead of a forced install.
`LIMINA_REPO_BASE` can point at a mirror or a static repository described in
[`packaging/README.md`](packaging/README.md).

Local builds produce `.deb`, `.rpm`, and Arch `.pkg.tar.zst` packages from
[`packaging/nfpm.yaml`](https://github.com/GuNanOvO/limina/blob/main/packaging/nfpm.yaml):

```sh
packaging/nfpm/build.sh
sudo apt install ./dist/packages/limina_0.4.0_amd64.deb
sudo limina-setup
```

The Linux packages install a dedicated `limina` system user, the
`limina-helper` user, systemd units, udev rules, desktop entry, and per-user
agent/bridge units. They create `/etc/limina`, and the one-time
`sudo limina-setup` writes the root-owned `/etc/limina/limina.env`. No
autostart entry is active by default; the Settings page can create one and
also enables/disables the system and user units needed at the next login.

### Windows

Download the MSI or portable ZIP from
[GitHub Releases](https://github.com/GuNanOvO/limina/releases). Current
public builds are **unsigned development packages** unless a release was
signed; Windows code signing is not required to evaluate the app, but
SmartScreen may warn on an unsigned download.

The MSI installs `limina-node.exe` as the `LiminaNode` service with
Domain/Private firewall rules, a Start Menu shortcut, per-machine autostart,
and an optional clipboard feature (`Clipboard` is selected by default in the
interactive feature tree and can be deselected). It launches the
medium-integrity agent through Explorer after interactive installation or
upgrade. Closing the window follows the local hide/ask/quit setting; **Quit
Limina** releases capture and stops the service, helper, and bridge. The login
autostart switch also changes the service start type and removes a legacy
machine Run entry when disabled. The portable ZIP can run the same four binaries directly without
installing a service. Its bundled `scripts/install-service.ps1` registers the same
LocalSystem service and per-session helper layout as the MSI and accepts
`-Clipboard`; it does not install or autostart the tray agent. For an unsigned
development ZIP, pass `-RequireSignature:$false` to the script after reviewing
the binaries; signed releases use the default signature check. Portable and
script installs default to clipboard sharing off. See
[`packaging/windows/README.md`](packaging/windows/README.md) for
WiX/manifest details.

### Verify release downloads

Official releases include `SHA256SUMS.txt`, `SHA256SUMS`, and GitHub
build-provenance attestations for every uploaded asset. Verify the checksum and
provenance before installing:

```sh
sha256sum -c --ignore-missing SHA256SUMS.txt
gh attestation verify limina_0.4.0_amd64.deb --repo GuNanOvO/limina
```

See [`docs/RELEASE-VERIFICATION.md`](docs/RELEASE-VERIFICATION.md) for the
asset list and verification commands for Linux packages, Windows ZIP/MSI
files, and `get-limina.sh`.

## Quick start

1. **Install** on each computer and complete the one-time system setup
   (`sudo limina-setup` on Linux; the Windows MSI configures the service).
2. **Pair a device** — on any member, open **Add device** (or run
   `limina pair start --wait`) to show a one-time 8-digit code for 120 seconds;
   on the joining computer enter the member's address and code (or use the
   tray's staged pairing flow). Pairing exchanges pinned Ed25519 certificates
   and joins the whole network.
3. **Arrange topology** — in the network layout view, each machine is a card
   with Left/Right/Top/Bottom neighbours. The graph is network-wide and
   synchronized; edits converge by Lamport revision/author. Enable **Capture**
   on the machine whose keyboard and mouse you are using, then cross a shared
   edge to operate a neighbour.

Useful CLI commands:

```sh
limina status
limina discover
limina pair join 192.0.2.20:29382 12345678
limina discover --interface tailscale0 --target 100.64.0.2:29383
```

`192.0.2.0/24` is RFC 5737 documentation space; `100.64.0.2` is an example of
shared/CGNAT address space commonly used by Tailscale. See
[`docs/NETWORKS.md`](docs/NETWORKS.md) for pairing intents, network actions,
lease semantics, topology convergence, and persistence.

### Capture, away, and recovery

- **Pause capture** stops local input capture and forwarding while keeping the
  node connected; inbound input and the return edge remain available.
- **Away from network** ends links touching this node and pauses its
  participation without dropping membership. **Reconnect** rebuilds mesh
  sessions but does not create a link.
- **Control modes** support an exclusive default (one inbound source) and
  blend mode (multiple sources with local input coexistence).
- **Emergency focus** returns control to the local physical keyboard/mouse and
  cancels every link touching this node. The default pull-back chord is
  `Ctrl+Alt+Shift+F12`.
- **Temporary edge switching pause** is `limina suppress on` / `off`, or the
  configurable shortcut (default `Ctrl+Alt+Shift+Pause`). The pause is
  memory-only and clears on disconnect, watchdog recovery, lock/sleep/secure
  desktop blocking, reconnect, or the pull-input-back shortcut. The shortcut's
  remote feedback is an in-window toast and is not guaranteed visible while
  the agent window is hidden; the default is configurable in Settings.

### Clipboard

Linux clipboard sync is off by default and uses the Wayland
`limina-bridge` backend, which requires a Wayland compositor exposing
`ext_data_control_manager_v1` or `zwlr_data_control_manager_v1`; X11 clipboard
sync is not supported. To opt in on a Linux service install, add `--clipboard`
to `LIMINAD_ARGS` in `/etc/limina/limina.env`, restart `limina-system`, and run
`limina-bridge --clipboard` via a user-unit drop-in or directly. The
installer/setup scripts do not enable clipboard sharing.

The Windows MSI's default-enabled `Clipboard` feature appends `--clipboard`
to the service; deselect it in the interactive feature tree or use feature
properties for unattended installs. For script or portable installs, clipboard
sharing is explicit opt-in: pass `-Clipboard` to `install-service.ps1` or start
the portable node with `--clipboard`. Transfers use reliable LWP stream
lanes over the QUIC mesh and never use the Lane 0 pointer datagram path.

Linux supports Unicode text, PNG images, and `text/uri-list` files; received
files stay under a private `$XDG_RUNTIME_DIR/limina/clipboard/` directory with
path validation, and offers carrying `x-kde-passwordManagerHint` are
abandoned before any data is read. Windows supports bounded Unicode text
(`CF_UNICODETEXT`) and PNG images (reading native PNG or converting 24/32-bit
`CF_DIB`; writing `CF_DIB` plus PNG). Windows file clipboard transfer
(`CF_HDROP`) is not implemented and file formats are not advertised.
Clipboard transfer is gated to an active network, an allowed session, and no
lock-down or sleep state; see [`docs/PLATFORMS.md`](docs/PLATFORMS.md) for the
full platform matrix and validation boundaries.

## Platform support

| Platform | Status |
|---|---|
| **Linux** | KDE Plasma 6 Wayland, GNOME Wayland, X11, and wlroots/compatible Wayland compositors are implemented. Input uses the unprivileged `limina-helper` (`evdev`/`uinput`); the edge bridge is selected at runtime. Some paths are unit-tested and still await physical/compositor verification — check [`docs/PLATFORMS.md`](docs/PLATFORMS.md). |
| **Windows** | Ordinary interactive desktop is implemented with an installed Session 0 service or portable mode. Opt-in lock-screen/UAC secure-desktop input is available only in installed service mode with `limina admin-windows on` and `limina remote-unlock on`; physical-hardware acceptance and signed release packaging remain unverified boundaries. |
| **macOS** | **Unsupported / not started.** No macOS functionality or signing is claimed. |

The public capability matrix, including what is implemented versus what still
requires hardware acceptance, is maintained in [`docs/PLATFORMS.md`](docs/PLATFORMS.md).

## Security model

- **Pairing is explicit and short-lived** — a one-time 8-digit SPAKE2 v2 code,
  role/session-bound confirmations, encrypted certificate/network metadata,
  and rate-limited pairing endpoints; discovery never grants trust.
- **Every mesh connection is pinned** — mutual TLS requires a valid self-signed
  Ed25519 certificate whose SPKI-derived `PeerId` is a trusted member.
  Mesh sessions use QUIC/TLS 1.3 with disabled 0-RTT/resumption, ALPN
  `limina/1`, and structured close codes; Lane 0 datagrams inherit the
  authenticated QUIC protection.
- **Least privilege on Linux** — `liminad` runs as the dedicated `limina` user;
  `limina-helper` runs as `limina-helper` with no network capability and is
  reachable only through its systemd socket with executable/UID checks. The
  control socket is restricted to the configured desktop UID and allowed
  executables.
- **Session boundaries fail closed** — lock, sleep, user switch, unknown
  session state, and Windows UIPI/secure-desktop boundaries stop capture and
  release grants. Remote lock-screen/UAC input is default-off and requires
  both installed service mode and explicit local opt-ins.
- **No keystroke logging** — logs, diagnostics, and persisted configuration do
  not record typed key contents or clipboard payloads.
- **Clipboard is gated and opt-in** — sensitive offers are dropped before
  reading; transfer size and path validation are enforced.

Report vulnerabilities privately through GitHub Security Advisories; see
[`SECURITY.md`](SECURITY.md). The detailed trust model and platform
capabilities are in [`docs/PLATFORMS.md`](docs/PLATFORMS.md),
[`docs/NETWORKS.md`](docs/NETWORKS.md), and [`packaging/README.md`](packaging/README.md).

## Architecture

Limina is a 14-crate Rust workspace (Rust stable, edition 2024; `Cargo.toml`
declares a workspace `rust-version = 1.89`, which the current locked
dependencies require):

| Crate | Purpose | Platform |
|---|---|---|
| `limina-proto` | Keymap tables, input event frames, clipboard validation, and the sans-IO LWP v1 wire core | Cross-platform |
| `limina-tls` | Ed25519 identity, self-signed certificates, pinned mTLS verification | Cross-platform |
| `limina-pair` | SPAKE2 v2 one-time-code pairing and encrypted metadata exchange | Cross-platform |
| `limina-config` | Identity/certificate storage, peers, networks, settings, paths | Cross-platform |
| `limina-layout` | Validated 2D topology, outer-edge projection, seam geometry | Cross-platform |
| `limina-discovery` | LAN UDP discovery and interface filters | Cross-platform |
| `limina-mesh` | QUIC/TLS 1.3 LWP v1 five-lane session engine | Cross-platform |
| `limina-ipc` | Control protocol and transports (Unix socket / Windows named pipe) | Cross-platform |
| `limina-node` | Peer node daemon: capture policy, leases, routing, clipboard, service | Cross-platform |
| `limina-input` | Input capture/injection and shortcut filtering | Cross-platform |
| `limina-helper` | Isolated input executor for Linux and Windows | Cross-platform |
| `limina-bridge` | Linux desktop edge bridge and Wayland clipboard worker | Linux only |
| `limina-agent` | Tray, pairing, networks, topology, status, settings UI | Cross-platform |
| `limina-cli` | Headless `limina` command-line interface | Cross-platform |

Flow: a node's input layer captures local devices → the node resolves the
active outbound lease → the target validates the claim and injects through its
helper → reaching the entry edge from inside the target releases the lease and
returns input locally. The `limina-agent` window and tray use `egui` through a
`winit` + `glutin` + `egui_glow` stack rather than `eframe`.

## Documentation

- [`docs/PLATFORMS.md`](docs/PLATFORMS.md) — public platform/capability matrix
  and hardware-verification boundaries
- [`docs/NETWORKS.md`](docs/NETWORKS.md) — networks, pairing flow, leases,
  topology algorithm, persistence, and transport/protocol limits
- [`docs/RELEASE-VERIFICATION.md`](docs/RELEASE-VERIFICATION.md) — checksum and
  GitHub build-provenance verification for release artifacts
- [`packaging/README.md`](packaging/README.md) — Linux packaging, systemd/udev,
  setup, upgrade, and uninstall behavior
- [`packaging/windows/README.md`](packaging/windows/README.md) — Windows ZIP/MSI
  layout, WiX requirements, and acceptance scripts
- [`SECURITY.md`](SECURITY.md) — vulnerability reporting and security boundaries
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — local development, checks, and PR rules
- [`README.zh-CN.md`](README.zh-CN.md) — 简体中文说明

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
python3 tools/arch_report.py --check
```

Additional repository checks:

```sh
python3 tools/test_arch_report.py
python3 tools/test_check_windows_resources.py
sh packaging/test-get-limina.sh
cargo audit
cargo deny check
```

The `limina-bridge` crate is Linux-only and is excluded from Windows target
checks. The Windows workflows build the Windows-capable crates with the MSVC
toolchain, validate bilingual PE resources, build the unsigned MSI, and run
the PowerShell/WiX checks. The Linux CI runs formatting, Clippy,
unit/integration tests, installer checks, dependency audit/policy checks, and
CycloneDX SBOM generation.
See [`CONTRIBUTING.md`](CONTRIBUTING.md) for the full contribution workflow.

The uinput smoke test is ignored by default because `/dev/uinput` is normally
restricted. After temporarily adding your test user to `limina-helper`:

```sh
sudo -u <user> sg limina-helper -c 'cargo test -p limina-input -- --ignored'
```

## License

Limina is dual-licensed under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option. The workspace
metadata and package manifests use `MIT OR Apache-2.0`; the crate version is
`0.4.0`.

The bundled Inter font files in `crates/limina-agent/assets/` are distributed
under the SIL Open Font License 1.1. The Phosphor icon font is embedded through
`egui-phosphor` and distributed under the MIT license. Both notices are in
[`crates/limina-agent/assets/LICENSE.txt`](crates/limina-agent/assets/LICENSE.txt).
Linux packages, the Windows ZIP, and the Windows MSI include the project
license texts and the bundled-font license notices.

## Name

*Limina* is the plural of Latin *limen* (“threshold”).
