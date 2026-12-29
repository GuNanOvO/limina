# Platform status and capability boundary

This document is the public support statement. A feature marked **implemented**
has code and automated tests; it is not a hardware-verification claim. A
feature marked **unverified** must not be presented as working on that desktop
or machine.

## Capability matrix

| Capability | KDE Wayland | GNOME Wayland | X11 | Windows | macOS |
|---|---|---|---|---|---|
| Ordinary interactive desktop | implemented; hardware unverified | implemented; hardware unverified | implemented; hardware unverified | implemented; hardware unverified | unsupported |
| Edge/approach bridge | KWin script | GNOME Shell extension + bridge | XRandR/XCB bridge | service/helper backend; no desktop-edge bridge claim | unsupported |
| Physical input capture | Linux helper (`evdev`) | Linux helper (`evdev`) | Linux helper (`evdev`) | per-session helper (low-level hooks/Raw Input) | unsupported |
| Input injection | Linux helper (`uinput`) | Linux helper (`uinput`) | Linux helper (`uinput`) | `SendInput`; UIPI boundary applies | unsupported |
| Lock-screen input | Linux only, explicit opt-in; hardware unverified | not supported as a verified path; lock screen not assumed | not verified | installed service only, explicit `admin-windows` + `remote_unlock` opt-in; QEMU-unlocked, physical hardware unverified | **unsupported** |
| UAC / secure desktop | not applicable | not applicable | not applicable | installed service only, same explicit opt-ins; QEMU-tested secure desktop and UAC consent, physical hardware unverified | not applicable |
| Multi-monitor / per-output topology | implemented in layout/bridge; hardware unverified | implemented in layout/bridge; hardware unverified | implemented in X11 bridge/layout; hardware unverified | display geometry code exists; hardware unverified | unsupported |
| Opt-in passive visual cues | layer-shell Overlay from KWin bridge; live compositor unverified | GNOME Shell extension overlay; live Shell unverified | XFixes ARGB click-through overlay when a compositor is present; live unverified | layered no-activate click-through topmost window; cross-target compile only, live unverified | unsupported |
| Action shortcuts, mouse side buttons, per-device scroll, game mode | implemented; live desktop unverified | implemented; live desktop unverified | implemented; live desktop unverified | implemented; compile/unit-tested, live unverified | unsupported |
| Linux touchpad translation (`capture_linux_touchpad`) | implemented; evdev hardware unverified | implemented; evdev hardware unverified | implemented; evdev hardware unverified | not applicable | not applicable |
| mDNS/DNS-SD candidate discovery | implemented; live multicast/multi-interface unverified | implemented; live multicast/multi-interface unverified | implemented; live multicast/multi-interface unverified | implemented; live Windows multicast unverified | not applicable |
| Explicit direct file/folder send | implemented; live desktop/multi-host flow unverified | implemented; live desktop/multi-host flow unverified | implemented; live desktop/multi-host flow unverified | implemented; worker compile/unit-tested, live unverified | unsupported |
| SSH / no-keyboard CLI configuration | CLI tests pass; hardware unverified | CLI tests pass; hardware unverified | CLI tests pass; hardware unverified | CLI named-pipe path implemented; Windows host/CI unverified | not applicable |
| Signed production package | Linux packaging separate | Linux packaging separate | Linux packaging separate | unsigned development package only; QEMU install/lifecycle smoke passed; no signed release or physical run | no |

Implemented opt-in visual cues (off by default; enable with `limina visual-cues
on`) are passive edge flashes, screen identification, cross-in entry rings, and
the 700 ms shake-to-find-cursor ring. The ring follows the `shake_to_locate`
setting (default on) and still requires visual cues to be enabled. Targets
resolve their own cursor position through the helper where the desktop exposes
it and otherwise fall back to a cached/last-known or primary-display center
point. Wayland has no global cursor query; a non-empty `WAYLAND_DISPLAY` is
treated as Wayland and the helper rejects the X11 query instead of trusting
stale XWayland coordinates even when `DISPLAY` is set. On Linux X11, the
installed system-level helper runs in its systemd sandbox (`PrivateTmp`,
`ProtectHome`, and no desktop session `DISPLAY`), so it normally cannot query
the X server and the locate cue uses the same cached/primary-center fallback;
precise X11 cursor queries are mainly available in a portable/non-sandboxed
helper session that has X11 access. All cue rendering is
unit/integration-tested; live compositor and Windows desktop rendering remain
unverified.

Physical-hardware verification remains pending; QEMU lifecycle or
secure-desktop smoke results are not physical-hardware verification.
Weak-network simulations, coalescing/RTT unit tests, and architecture checks
run in software only; they do not change any matrix row to hardware-verified.
Seam-calibration persistence and offline failover, calibration-overlay drag
and redraw stabilization, 1000 Hz pointer pacing with `SYN_REPORT`
aggregation and a scoped high-resolution timer guard, and the tray/status
"Unstick keys & return" emergency entry are implemented and covered by
unit/integration tests; they remain hardware-unverified until the physical
three-machine run is recorded.
The desktop agent UI (light/dark themes with five semantic color roles, unified
standard-height controls, the independent self-drawn shortcuts window with a
compact fallback on small displays, topology card clipping, staged pairing and
cancellation, the reorganized settings page with per-device pointer speed, and
responsive status/IPC sync) is implemented and covered by unit/layout tests on
Linux; live Wayland window decoration/focus behavior, wheel feel, and Windows
rendering/DPI/scroll behavior remain hardware-unverified. The calibration
overlay refinements (pixel-snapped laser rays, edge-docked vertex handles,
selected-range fill, and the non-blocking guidance HUD) are covered by
unit/layout tests; multi-output Wayland still uses the documented single-window
fallback and live compositor behavior remains unverified. The remote
edge-suppress toggle hint is an in-window toast in `limina-agent`, not
guaranteed visible while the agent window is hidden or minimized to the tray.
The default edge-suppress shortcut is `Ctrl+Alt+Shift+Pause` and can be changed
in Settings.

Limina forwards physical key positions; dead keys, AltGr, Caps/Num Lock, and IME
composition are interpreted by the target OS layout. See
[`TROUBLESHOOTING.md`](TROUBLESHOOTING.md) for keyboard/IME guidance, connection
checks, and the manual verification checklist.

Display geometry is exchanged in logical pixels; Windows reports physical panel
pixels and converts them with `OutputAnnounce.scale_milli` to logical size.
`TopologyAnnounce.aligned=true` uses exact coordinates on one logical canvas,
while `aligned=false` uses proportional along-edge mapping.

Clipboard sync carries copied text, rich text, and images over LWP Lane 3
self-delimited bulk streams, and files or folders over Lane 4 with BLAKE3
verification and resumable partial files, while input acknowledgements and
output reports stay isolated on Lane 1. Clipboard sharing is enabled by
default and can be set to All content, Text and images, or Off in Settings;
`liminad --no-clipboard` hard-disables it for a run. The legacy `--clipboard`
switch, Lane 2 clipboard chunks, and the `limina-bridge --clipboard` worker are
no longer accepted. Offers within the automatic file threshold transfer after
focus dwell; larger offers wait for explicit confirmation through native
notifications, the desktop UI, or `limina clipboard accept`. The automatic and
maximum file thresholds are configurable in settings.

Diagnostic input latency measures source-to-target receipt for keyboard and
button events (`InputApplied` acknowledged before helper injection), not
end-to-end injection latency; Lane 0 pointer delivery and helper apply time
are excluded.

“Linux only” lock-screen support means the daemon follows logind lock state
and, when remote unlock is explicitly enabled, lets authenticated network
members enter the lock screen to unlock. After unlock the target returns to
normal unlocked sharing for every authenticated member, with no post-unlock
grace window or source restriction; local physical keyboard and mouse input
remains off until explicitly resumed. It does not mean that a lock screen can
be remotely unlocked on every Linux desktop.

## Cross-platform feature boundaries

- Action shortcuts (device switching, return home, edge-pause/capture/game-mode
  toggles) and mouse side-button bindings run in the desktop agent; per-device
  scroll speed and natural scroll are applied on the source side before input
  leaves the machine, and game mode is a transient relative-pointer mode that
  suppresses target edge return. Linux local focus uses a read-only input
  monitor, so bare side buttons cannot be swallowed there; bind a chord such as
  `Alt+MouseBack` when local focus swallowing matters. On Windows local focus,
  the paused hook swallows only standalone `MouseBack`/`MouseForward` action
  bindings; a side button bound only inside a chord (for example
  `Ctrl+MouseBack`) still triggers its local action but can also reach the
  foreground application. Bind the side button by itself when local-focus
  swallowing matters, or accept that chord boundary. Game mode always exits
  on emergency/TakeFocus, disconnect, lock/sleep, Away, and helper loss. Live
  desktop input feel remains unverified.
- mDNS/DNS-SD discovery advertises and queries `_limina._udp.local.` on
  `224.0.0.251:5353` only on interfaces allowed by the discovery interface
  filter, alongside UDP 29383 broadcast. Candidates are untrusted hints and
  still require SPAKE2 pairing and pinned Ed25519 mTLS; `psid` appears in TXT
  only while pairing is active. Firewalls on trusted LAN/VPN interfaces must
  allow UDP 5353 (and UDP 29383) for discovery. IPv6 mDNS is currently
  bind/join only; discovered addresses are not yet added to the peer candidate
  store.
- Explicit direct file/folder send streams user-space reads and writes through
  LWP Lane 4 with BLAKE3 verification and Lane 4 manifests. The daemon never
  receives local file paths or touches user files; the sender is the CLI or
  desktop agent and the receiver worker saves accepted offers to
  `~/Downloads/Limina/` (XDG/Known-Folder resolution, duplicate-safe names,
  no-follow checks, and Windows MOTW). Explicit consent does not depend on the
  clipboard mode and does not overwrite clipboard content, but still obeys
  lock/sleep/Away/network safety gates. Live multi-host transfers and Windows
  worker notifications remain unverified.
- The agent canvas can hide individual outputs (shown as dashed translucent
  outlines with an eye toggle); hidden outputs are excluded from effective
  edges, and all-hidden nodes never reappear as output 0. `limina watch --json`
  provides a read-only NDJSON event stream over the status subscription and
  emits only whitelisted focus/capture/peer/suppression/game-mode changes.

## Linux / KDE Wayland

Status: primary implementation, historically exercised in QEMU; physical
hardware verification pending.

- KWin script reports outer-edge hints over D-Bus.
- `limina-bridge` forwards hints to the control endpoint.
- `limina-helper` owns evdev/uinput and is the only input grabber/injector.
- logind supplies active-session/lock state; remote unlock requires explicit
  opt-in and admits authenticated members while locked. After unlock, normal
  unlocked sharing resumes for all members with no grace window or source
  restriction, and local physical input stays off until resumed.
- Per-output topology and multi-screen edge projection are implemented in the
  layout layer; the KWin/bridge geometry path still needs a real multi-monitor
  run before it can be called verified.
- Linux input is event-driven: `/dev/input` hotplug is detected with inotify
  (no periodic polling) and new devices join monitoring/capture. Linux
  multitouch touchpads are captured through a translated relative-motion path
  when `capture_linux_touchpad` is enabled (default on): one-finger motion,
  two-finger scrolling with natural-scroll preference, taps, tap-and-drag,
  palm rejection, and 250 ms typing suppression. Clickpads without dedicated
  right/middle buttons map physical left presses by finger count; traditional
  touchpads that advertise dedicated right/middle buttons forward physical
  left/right/middle/side buttons unchanged instead of rewriting them by finger
  count. Touchscreens marked `PropType::DIRECT`, stylus/tablet devices, and
  single-axis absolute devices remain excluded. Desktop touchpad preferences
  are read from KDE `kcminputrc` or GNOME `gsettings` by the bridge and reported
  to the helper.
  Touchpad-only laptops also provide the push barrier for edge crossing.
  uinput advertises side/forward/back/task buttons and extended media/function
  keys, and `SYN_DROPPED` resynchronises key releases. KWin bridge writes a
  recovery state file before changing `kwinrc`/`hidecursor` and rolls it back on
  the next launch after a crash. These paths have unit tests and cross-target
  compile checks, but physical touchpad, preference, and live-compositor
  verification remains pending.
- Seam calibration is stored per machine/output/edge and projects effective
  edges for online peers, including offline middle-node failover. Calibration
  overlays redraw only dirty surfaces and pair drag updates; pointer pacing
  targets 1000 Hz with `SYN_REPORT` aggregation and a scoped high-resolution
  timer guard. These paths have unit/integration tests; physical
  multi-machine calibration, drag stability, and 1000 Hz mouse polling remain
  unverified.
- Opt-in visual cues (`limina visual-cues on`, off by default) use a visual-only
  `wlr-layer-shell` Overlay surface with an empty input region while the KWin
  D-Bus bridge continues to own edge reporting. Cue rendering, including the
  700 ms locate-cursor ring, is unit-tested; KWin Plasma 6 live verification is
  still pending.
- Linux packages are built exclusively by `packaging/nfpm/build.sh` from
  `packaging/nfpm.yaml` (`.deb`, `.rpm`, Arch `.pkg.tar.zst`); `packaging/deb/make-repo.sh`
  consumes the nfpm-built `.deb` for a local APT repository. Install/upgrade
  hooks recursively fix `/var/lib/limina` ownership, remove shadowing user-unit
  copies, smoothly replace manually started agent/bridge processes, refresh the
  KWin layout with `kwriteconfig6`/`qdbus6 ... reconfigure`, and keep fresh
  installs idle. Uninstall hooks stop/disable target-user agent/bridge units,
  remove copied KWin scripts, and run `udevadm control --reload-rules` plus
  `udevadm trigger --subsystem-match=input --subsystem-match=misc` so device
  permissions recover without a reboot. `limina-setup` preserves an existing
  `/etc/limina/limina.env` and fixes `/run/limina-helper` ownership. Script
  syntax is checked; live Debian package install/upgrade/uninstall remains
  hardware/VM verification only.

## Linux / GNOME Wayland

Status: implemented bridge/extension path; physical hardware verification
pending.

- The GNOME backend and Shell extension are present under
  `crates/limina-bridge` and `assets/gnome-shell`.
- The extension uses Shell/Mutter barriers and reports screens; the input
  capture/injection path is the same Linux helper as KDE.
- The extension does not provide a lock-screen edge bridge. GNOME lock-screen
  behavior is not claimed as supported or verified.
- A GNOME logout/login or extension reload may be required after installation.
- Opt-in visual cues use the Shell extension's passive non-reactive overlay for
  edge flashes, entry rings, and the locate-cursor ring. Live GNOME Shell
  rendering remains unverified.

## Linux / X11

Status: implemented XRandR/XCB bridge; physical hardware verification pending.

- XRandR monitor geometry is used for per-output edges and internal-seam
  suppression.
- XFixes cursor hide/show is paired; XTest is not used for capture.
- Opt-in visual cues use a passive ARGB override-redirect window with an empty
  XFixes input region, and skip drawing when no compositing manager, 32-bit
  TrueColor ARGB visual, or XFixes 2.0 is available. Live X11 compositor
  rendering and click-through remain unverified.
- Locate-cue cursor lookup uses the X11 global pointer query only when the
  helper process can reach the X server. The installed systemd-sandboxed
  `limina-helper` (`PrivateTmp`, `ProtectHome`, no session `DISPLAY`) normally
  cannot, so the cue falls back to the cached/last-known cursor or
  primary-display center; precise X11 cursor queries are mainly available in a
  portable/non-sandboxed helper session with X11 access. A Wayland session
  (including a non-empty `WAYLAND_DISPLAY`) always uses the fallback and does
  not query X11 even when `DISPLAY` is set.
- Lock-screen behavior and traditional screensavers remain unverified.
- Root-screen and nested/multi-monitor geometry need field acceptance before
  being called verified.

## Windows

Status: ordinary interactive desktop implemented; opt-in lock-screen/secure
desktop input available in installed service mode; physical hardware
verification pending.

- The LocalSystem service owns mesh/state/control; one helper runs per active
  WTS session on an independent named pipe. Portable mode embeds the
  ordinary-user helper in the node process, so a portable session is two
  processes (agent + node) rather than three; closing the agent kills the node
  through its Job Object and leaves no helper child.
- The tray close button follows the local close setting (hide/ask/quit). Full
  **Quit Limina** releases capture, stops the service/helper and bridge, then
  exits. The login-autostart switch also updates the service start type
  (automatic when on, manual when off) and removes a legacy machine Run entry
  when disabled, so a reboot does not silently restart the daemon.
- The tray and status page expose **Unstick keys & return**, which sends
  `TakeFocus`; the node unconditionally releases all injected keys/buttons and
  local capture even when the session is blocked, locked down, or no network
  is active. Unit-tested; physical tray/desktop verification remains pending.
- The helper owns low-level hooks, Raw Input, `SendInput`, and read-only local
  key monitoring for emergency focus. Ordinary mode runs as the interactive
  user and pauses fail-closed at UIPI/secure-desktop boundaries. Transient
  foreground-window query failures are retried once (30 ms) before
  `CaptureBlocked`; deterministic secure-desktop, higher-integrity, and
  access-denied boundaries still fail closed immediately. Paused monitor
  events carrying injected flags are ignored so IME/TSF synthesis is not
  mistaken for local physical preemption.
- Inbound `Win+L` is detected after blocked-shortcut filtering and sent to the
  Windows helper as a dedicated lock request; the helper releases injected
  modifiers before calling `LockWorkStation`. Remote Ctrl+Alt+Del queues
  `ReleaseAll` before `SendSAS(FALSE)`. Cursor-hide and temporary MouseKeys
  state use session-scoped recovery sentinels, helper shutdown gets a 500 ms
  graceful window before forced termination, and low-level hook liveness is
  monitored for release/reconnect. These behaviors are compile-checked and
  unit-tested; Windows physical-hardware verification remains pending.
- With local opt-ins `allow_admin_windows` (`limina admin-windows on`) and
  `remote_unlock` (`limina remote-unlock on`), the service launches a SYSTEM
  privileged helper in the active session on a SYSTEM-only pipe and attaches
  to the current input desktop before injection. Portable mode stays on the
  ordinary-user helper.
- Optional remote SAS is default-off and requires the installed LocalSystem
  service plus both opt-ins: `limina admin-windows on` and
  `limina remote-sas on` (both settings changes require an elevated control
  client). A remote Ctrl+Alt+Del chord calls `SendSAS(FALSE)` (documented ABI
  `void SendSAS(BOOL)`, so readiness is the only pre-call signal) only when
  enterprise policy has `DisableCAD=0` and the service bit of
  `SoftwareSASGeneration` (bit 0; values 1 and 3 allow services, value 2 allows
  only Ease of Access, and 0/absent rejects) is set; both conditions are also
  rechecked immediately before the call. This path is not available to
  portable mode and has no physical enterprise-domain acceptance run yet.
- Control/helper pipes use DACL, executable identity, session checks, and an
  optional Authenticode requirement; node/helper protocol and package versions
  must match.
- Windows binaries embed bilingual `VERSIONINFO` resources (`040904b0` English
  and `080404b0` Simplified Chinese) with unified descriptions: `Limina
  Desktop`/`Limina 桌面应用`, `Limina Service`/`Limina 后台服务`, `Limina Input
  Helper`/`Limina 输入引擎`, and `Limina CLI`/`Limina 命令行工具`. The MSI
  leaves the interactive feature tree available, defaults Start Menu,
  Autostart and Clipboard to Level 1, keeps the desktop shortcut at Level 2,
  adds the install directory to system `PATH`, writes per-machine autostart
  under `HKLM\Software\Microsoft\Windows\CurrentVersion\Run` (the tray
  setting can later remove it with controlled elevation), keeps clipboard
  sharing enabled by default and appends `--no-clipboard` when the Clipboard
  feature is cleared (preserved on Modify/Repair), launches the non-elevated
  agent through Explorer after interactive install/upgrade/repair, and groups
  its Domain/Private firewall rules under `Limina` with 5-second service
  restart intervals matching `install-service.ps1`. Cross-compile and resource
  inspection cover the template and PE metadata; physical Windows Task Manager
  language selection, MSI Modify/Repair and new-terminal PATH behavior remain
  hardware-unverified.
- Opt-in visual cues use a layered topmost no-activate click-through popup
  window (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST |
  WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`) and allocate drawing resources only
  while a cue is active. Cross-target compilation and unit tests pass; live
  Windows rendering remains unverified.
- The Windows service supervises a per-session clipboard worker by default,
  including a headless `limina-agent.exe --clipboard-worker` process launched
  in the interactive session and a kill-on-close job object. Clearing the MSI
  `Clipboard` feature or passing `install-service.ps1 -NoClipboard` appends
  `--no-clipboard` to disable clipboard sharing. Text, rich text, and image
  clipboard transfer use in-memory native formats and `CF_HDROP` plus
  Zone.Identifier marking for files. The same worker independently handles
  explicit direct-file receive subscriptions and exports accepted offers to
  the user Downloads/Limina folder with MOTW marking and open-folder
  notification; clipboard state and content are not modified. Windows
  action-side-button swallowing in local focus is implemented through the
  helper hook and passes compile/unit checks; it swallows only standalone
  `MouseBack`/`MouseForward` action bindings. A side button bound only inside a
  chord such as `Ctrl+MouseBack` triggers its local action, but the paused hook
  does not swallow that side-button event, so the foreground application may
  still receive it. Bind the side button by itself when local-focus swallowing
  matters, or accept that boundary; live Windows behavior remains unverified.
- Clipboard-worker behavior with external Windows clipboard managers remains a
  real-desktop validation boundary for clipboard synchronization. Direct-send
  worker notifications, acceptance/decline interaction, and Downloads export
  are also real-desktop validation boundaries.
- **Explicitly unsupported:** isolation from other same-user programs,
  claiming physical-hardware acceptance before those checks are recorded, and
  macOS support.
- A disposable QEMU Windows 10 VM passed the unsigned development MSI
  install, same-version upgrade with a running agent, and uninstall lifecycle
  smoke, and ran the portable node + agent as two processes with no helper
  child and zero process residue after shutdown. Windows physical hardware,
  ordinary-user behavior, UIPI outcomes, simultaneous console/RDP operation,
  and a signed release remain unverified; the CI workflow and unsigned
  development package exist.

## macOS

**Unsupported / not started.** No macOS functionality, signing, permission
onboarding, Retina/multi-Space behavior, Secure Input handling, or
loginwindow/lock-screen support is claimed. Do not install or describe the
current release as macOS-capable.

## Cross-platform boundary

The cross-platform physical acceptance matrix remains **unverified**: a
three-machine Linux + Windows setup must still demonstrate fresh reset/pairing
(<2 s, all three devices visible), kick/leave consistency without member
resurrection or `TopologyMembersMismatch`, remote unlock beyond 90 seconds with
local capture off, Windows remote `Win+L` with sticky-free unlock, Task Manager
+ Chinese IME input without focus bounce, helper-kill and daemon-restart stress
with 5 MB clipboard + typing, and the GUI theme/dialog/topology/wheel/Task
Manager language acceptance. Automated unit, layout, syntax, target-compile and
PE-resource checks in this repository do not replace those hardware results.
The physical three-machine run must also cover seam calibration with all
hosts online and with the Windows host offline (including boot-time offline
failover), drag stability on the other hosts, 1000 Hz mouse polling across
Linux/Windows links, display hotplug/scale recovery, UAC safe fallback,
disconnect key/button release, remote `Win+L` unlock, the tray emergency
release entry, MSI upgrade, bilingual Task Manager names, and autostart-off
reboot behavior.

Platform-neutral: `limina-proto`, `limina-mesh`, `limina-pair`, `limina-tls`,
`limina-layout`, discovery, and the core focus/input state policy.

Platform adapters own: edge/cursor observation, display topology, local
lock/session state, input capture/injection, and first-run permission UX.
