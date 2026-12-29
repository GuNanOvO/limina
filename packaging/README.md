# Limina packaging

This tree contains the system integration for the current build.

## Trust boundary

- `limina-helper` runs as the unprivileged `limina-helper` system user with an
  empty capability set. Socket activation owns the `0660` helper socket
  (group `limina`, so only the dedicated `limina` user can connect). The
  helper owns keyboard/mouse/touchpad `/dev/input/event*` and `/dev/uinput`
  through the `limina-helper` group, and requires the client to run as the
  dedicated `limina` user inside `/system.slice/limina-system.service`.
- `limina-system.service` runs `liminad` as the dedicated `limina` system user.
  Its TLS key, pinned peers, and per-boot state live in `/var/lib/limina`
  (0700, `limina:limina`). The desktop user cannot read them.
- `/etc/limina/limina.env` is root-owned. It selects the target desktop UID and
  the common mesh listen/pair addresses; there is no controller role.
- The desktop user owns `/run/limina/control.sock` (the unit chowns it to
  `LIMINA_TARGET_UID`) and may use it for status, pairing, enable/disable, and
  edge hints. The helper socket itself requires the `limina` system-user uid.
- `/usr/share/polkit-1/rules.d/50-limina-helper.rules` grants only a locally
  active graphical session permission to start or stop
  `limina-helper.service` through systemd's `manage-units` action. The rule
  does not cover other units, other verbs, remote sessions, inactive users,
  or the daemon/helper's control channels. The user-level `limina-agent` and
  `limina-bridge` units continue to use direct `systemctl --user`.

## Security audit log

`liminad --audit-log /var/lib/limina/audit.jsonl` enables an optional JSONL
security audit log (schema `limina.audit.v1`). It records control command
names/outcomes and pairing outcomes (success, confirmation mismatch, malformed
frames), never input events, clipboard contents, pairing codes, addresses, or
user-entered text. On Unix the file is created `0600` under the `0700
limina:limina` `/var/lib/limina` directory and rotates to `audit.jsonl.1` at
4 MiB. On Windows it inherits the service config directory ACL. It is
disabled by default; append the flag to `LIMINAD_ARGS` in
`/etc/limina/limina.env` to enable it. A failed preflight write refuses the
security-relevant control or inbound pairing operation instead of proceeding
unaudited; post-operation write failures are logged and the started record is
retained.

## Immutable distributions

`get-limina.sh` detects ostree-based systems (`/run/ostree-booted`,
Silverblue, Kinoite, Bazzite), SteamOS, and NixOS. On ostree systems it installs
the RPM through `rpm-ostree` and asks for a reboot instead of writing into
`/usr`. SteamOS and NixOS are reported as unsupported package targets: use a
mutable host/VM for the RPM, or a future native NixOS module. The source-tree
`install.sh` refuses immutable layouts for the same reason. See the installer
dry-run (`sh packaging/get-limina.sh --dry-run`) for the detected family and
asset. Detection, RPM layering, and refusal paths are covered by
`packaging/test-get-limina.sh`; actual ostree/SteamOS/NixOS boot and
`rpm-ostree` deployment remain real-device validation.

## Transport

All mesh traffic (control, input, leases, clipboard messages, and Lane 0
pointer/calibration datagrams) runs over QUIC/TLS 1.3 on **UDP 29381**.
Pairing uses **TCP 29382**. LAN broadcast discovery uses **UDP 29383**, and
optional mDNS/DNS-SD discovery uses **UDP 5353** multicast on trusted
LAN/VPN interfaces. When the default mesh port is unavailable, the node
falls back to `29384..=29390` (then an ephemeral port) and never uses the
discovery port; pairing falls back over the same TCP range. Explicit custom
ports do not fall back. Allow **UDP 29381**, **TCP 29382**, **UDP 29383**,
and **UDP 5353** on the local firewall; on Linux allow UDP 5353 alongside
29381-29383 as needed. To cover fallback ports on Linux allow
`29384..=29390` for UDP mesh and TCP pairing (or a program-path rule where
the firewall supports it). The Windows MSI includes Domain/Private port
rules for UDP 29381, TCP 29382, UDP 29383, and UDP 5353, plus program rules
for the node executable; mDNS discovery is not required for explicit pairing
and the Public profile is never opened. When a node is behind port
forwarding, pass
`--advertise-port <public-port>` so discovery, pairing, and `SessionHello`
advertise the forwarded UDP port.

## One-line install

```sh
curl -fsSL https://github.com/GuNanOvO/limina/releases/latest/download/get-limina.sh \
  | LIMINA_VERSION=0.4.0 sh
```

`get-limina.sh` is POSIX `sh`, checks `SHA256SUMS`, supports APT/DNF/pacman,
detects immutable ostree/NixOS/SteamOS layouts, and only reads prompts from
`/dev/tty` so `curl | sh` cannot consume the script body. Set
`LIMINA_REPO_BASE` to a mirror or static repository root. Run
`packaging/test-get-limina.sh` for syntax, bashism, hardcoding, and dry-run
checks.

The release workflow builds Linux and Windows packages in parallel, verifies
the complete asset set, writes `SHA256SUMS.txt` (plus `SHA256SUMS` for
`get-limina.sh` compatibility), attests the staged artifacts, and publishes
only after all checks pass. It creates a draft release first, uploads and
verifies every asset, then makes the release public; a failed upload therefore
leaves a draft, not a partial public release. Static APT/RPM Pages publishing
remains intentionally disabled.

Release assets include the three Linux packages, the Windows ZIP/MSI (signed
when the signing secret is configured), `get-limina.sh`, and both checksum
files. Verify a downloaded artifact with:

```bash
sha256sum -c --ignore-missing SHA256SUMS.txt
gh attestation verify limina_0.4.0_amd64.deb --repo GuNanOvO/limina
```

`gh attestation verify` uses the GitHub CLI and checks the build provenance
attestation against this repository; it does not require a commercial code
signing certificate. See [`../docs/RELEASE-VERIFICATION.md`](../docs/RELEASE-VERIFICATION.md)
for the full asset list and commands covering Windows ZIP/MSI files and the
one-line installer.

## Install

From a tarball/source tree:

```bash
./packaging/install.sh
```

The script builds as the invoking desktop user and asks for `sudo` only to
install system files; run it as root and it exits with instructions.

Or build the three native packages and a local APT repository from the single
nfpm config (requires nfpm v2.49+ and a release build):

```bash
packaging/nfpm/build.sh
packaging/deb/make-repo.sh
sudo apt install ./dist/packages/limina_0.4.0_amd64.deb
sudo limina-setup
```

`packaging/nfpm/build.sh` produces:

```text
dist/packages/limina_<version>_amd64.deb
dist/packages/limina-<version>-1.x86_64.rpm
dist/packages/limina-<version>-1-x86_64.pkg.tar.zst
dist/packages/SHA256SUMS
```

`packaging/deb/make-repo.sh` copies the nfpm-built `.deb` from
`dist/packages/` into `dist/apt/`.

The script builds `limina-bridge` in its own cargo invocation so eframe/winit
cannot unify the system `libwayland` feature into the bridge, then fails if
`wayland-sys` still selects the system client. The same split is used by
`.github/workflows/release.yml`, which builds on Ubuntu 22.04 for an older
glibc baseline and uploads the three packages plus checksums to the GitHub
release.

No autostart entry is active by default. The application menu gets a
**Limina** entry (`limina-agent --show`), and the Settings page can create a
per-user autostart entry. Packages also ship the desktop-neutral autostart
template at `/usr/share/limina/autostart/limina.desktop` for manual opt-in.
The same switch enables/disables `limina-system.service` and
`limina-helper.socket` plus the user `limina-agent`/`limina-bridge` units
through `limina-setup --autostart on|off`; enabled units start at the next
login, disabling does not interrupt the current session. The agent unit runs
`ExecStopPost` to stop the bridge if the tray crashes or is killed.
Both desktop entries have no `OnlyShowIn` restriction, so they also work on
GNOME, wlroots, and plain X11 sessions. `/usr/bin/limina-setup` is the explicit privileged setup step:
it writes the common node configuration, installs the KWin edge plugin for KDE
Plasma, enables the bundled GNOME Shell extension on GNOME, and starts the
system daemon/helper plus the user tray/bridge. The
session bridge selects its backend at runtime: the KWin D-Bus script on KDE
Plasma, pointer polling on X11, and pure-Rust wlroots layer-shell bars on
Sway/Hyprland/compatible compositors. The tray exposes symmetric pairing and
shared network topology through **Pair** and **Layout**. No logout is required
for the control socket.

The installer creates the `limina` system user, installs the units, and, when
run from a terminal, asks only for the logind seat. It writes the same
symmetric configuration on every node; peers are added later through pairing.
It enables the agent/bridge when a user systemd bus is available, enables the
KWin edge plugin when KDE tooling is present, and enables the GNOME Shell
extension when a GNOME Shell session is running. Set `LIMINA_SEAT` to choose
the seat without a prompt, or `LIMINA_NONINTERACTIVE=1` to accept the default.

If `/etc/limina/limina.env` already exists, valid values are preserved and
missing or invalid mandatory fields are filled; edit it as root:

```bash
sudoedit /etc/limina/limina.env
```

Every node uses the same configuration:

```bash
LIMINA_TARGET_UID=1000
LIMINAD_ARGS=--listen [::]:29381 --pair-listen [::]:29382 --discovery
```

After editing:

```bash
sudo systemctl restart limina-system
journalctl -u limina-system -f
```

### Upgrade an installed package

Reinstalling is enough; no manual `systemctl restart` is needed:

```bash
sudo apt install ./dist/packages/limina_0.4.0_amd64.deb
```

The package restarts only components that were running before the upgrade:
an active daemon and helper socket, a running helper process, bridge, and
tray are stopped, replaced, and started again from the new package binaries.
The post-install hook also installs/reloads the narrow helper polkit rule so
existing sessions can start or stop the helper without broadening systemd
unit management.
If no Limina process was running, the install leaves every service stopped
and does not open the GUI. Manual tray or bridge processes are detected as
running too. The hook recursively fixes `/var/lib/limina` ownership, removes
old `~/.config/systemd/user/{limina-agent,limina-bridge,limina}.service`
shadow copies for the configured target user, refreshes the KWin script and
runs `kwriteconfig6` + `qdbus6 org.kde.KWin /KWin org.kde.KWin.reconfigure`.
Uninstall stops/disables the target user's agent/bridge units, removes the
copied KWin script/configuration, and reloads/triggers udev for input and misc
devices so `/dev/input/event*` and `/dev/uinput` permissions recover without a
reboot. `limina-setup` preserves existing `/etc/limina/limina.env` values such
as `--no-clipboard` and fixes `/run/limina-helper` ownership. The KWin script
cache occasionally survives even `unloadScript`; log out and back in once if
the edge behavior does not change. The GNOME Shell extension files are
replaced by the package and load at the next login.

### Uninstall and data retention

A normal uninstall and every upgrade always preserve local configuration and
pairing state. Removing the package stops the services and removes the copied
KWin script, but `/etc/limina/limina.env`, `/var/lib/limina` (identity,
certificate, peer pins, networks, settings, alignment), and the desktop user's
`~/.config/limina` stay in place so a reinstall is reversible:

```bash
sudo apt remove limina
sudo dnf remove limina
sudo pacman -R limina
sudo ./packaging/uninstall.sh          # source/tarball install
```

The purge path is explicit and default-off. It requires root, refuses to
follow symlinks, and only removes Limina-owned paths. It removes
`/etc/limina/limina.env`, `/var/lib/limina`, and the configured target user's
`~/.config/limina`. It keeps the `limina` system users, unrelated files in
`/etc/limina`, and any symlink target; a root, empty, or unrelated home is
refused with a warning instead of being deleted.

```bash
# Debian: postrm receives the standard purge token.
sudo apt purge limina

# RPM: export the explicit switch so the postun script performs a purge.
sudo env LIMINA_PURGE=1 dnf remove limina
sudo env LIMINA_PURGE=1 rpm -e limina   # direct rpm fallback

# Arch: the same explicit switch is read by post_remove.
sudo env LIMINA_PURGE=1 pacman -R limina

# Source/tarball install: the uninstaller calls the installed purge helper.
sudo ./packaging/uninstall.sh --purge

# Manual helper, for a source tree or before removing package files.
sudo /usr/lib/limina/limina-purge --purge
```

Package upgrades never purge even when `LIMINA_PURGE=1` is present. The
post-remove hook exits early for the Debian/RPM upgrade tokens before looking
at the purge switch. `packaging/test-uninstall-retention.sh` exercises upgrade,
normal remove, Debian purge, RPM/Arch uninstall, symlink refusal, and the
`/etc/limina` unrelated-file case in temporary trees.

X11 sessions use the same bridge binary; it switches to root-pointer polling
automatically when `XDG_SESSION_TYPE=x11`. KDE Plasma uses
the KWin D-Bus script. Known layer-shell compositors (Hyprland, Sway, Wayfire,
River, Labwc, COSMIC, Niri, Treeland, and similar) select the pure-Rust
layer-shell backend. GNOME Wayland uses the bundled `limina@limina.dev`
GNOME Shell extension; GNOME on X11 uses the X11 backend. The backend is
chosen at runtime, so the same package and autostart entry serve every
supported desktop.

### GNOME Shell extension

All package formats and `packaging/install.sh` install the extension under
`/usr/share/gnome-shell/extensions/limina@limina.dev/`. `limina-setup` runs
`gnome-extensions enable limina@limina.dev` when the `gnome-extensions` tool
exists, the target user's session bus is reachable, and a `gnome-shell`
process is running. Failures are ignored, so KDE, wlroots, X11, and headless
installations are unaffected and do not depend on `gnome-shell`.

GNOME Shell only rescans the system extension directory at login. If the
extension was installed after the current login, log out and back in once,
then enable it:

```bash
gnome-extensions enable limina@limina.dev
```

The extension exports `org.limina.GnomeShell` at `/org/limina/GnomeShell`
(interface `org.limina.GnomeShell.Bridge`) on the session bus. It reports
output geometry and outer-edge crossings, and hides or restores the pointer
through `SetCursorHidden`. It is not active on the lock screen and always
restores the cursor when the shell disables it.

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
systemctl status limina-helper.socket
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

## Windows

`packaging/windows/` contains WiX, Scoop, winget, ZIP staging, and
service-registration templates. They use `__VERSION__` and hash placeholders;
repository URLs point at `GuNanOvO/limina` and are replaced only by the release
pipeline where needed. Scoop installs per-user and
does not register a service. The MSI template installs `limina-node` as the
`LiminaNode` service, selects Start Menu/Autostart/Clipboard by default,
leaves Desktop optional in the feature tree, adds the install directory to
the system PATH, writes per-machine autostart under HKLM Run, and groups
Domain/Private firewall rules as `Limina` for UDP 29381, TCP 29382, UDP 29383,
and UDP 5353 mDNS discovery (not required for explicit pairing; Public
profiles stay closed). Clipboard sharing is enabled by default;
`install-service.ps1 -NoClipboard` appends `--no-clipboard` to disable it. The four Windows
binaries embed English and Simplified Chinese `VERSIONINFO` descriptions;
`tools/check_windows_resources.py` verifies the built `.exe` resources. UAC/UIPI
behavior still depends on the signed binary and service account policy. No
kernel filter or virtual HID driver is shipped.
