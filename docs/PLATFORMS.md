# Platform roadmap

## Linux / KDE Wayland

Status: primary implementation.

- KWin script reports outer-edge hints over D-Bus.
- `limina-bridge` forwards hints to the daemon control socket.
- `limina-helper` owns evdev/uinput and is the only input grabber/injector.
- logind supplies active-session/lock state; remote unlock is verified on a
  Plasma Wayland lock screen in QEMU.
- N-machine layout announcements, UDP discovery, and capture hotplug exist.

## Linux / X11

Status: implemented edge bridge, needs field validation.

`limina-bridge` detects `XDG_SESSION_TYPE=x11` (or `--x11`) and polls the X11
root pointer with XCB/x11rb. It forwards the same `edge` JSON command as the KWin
bridge; the daemon/helper path is unchanged.

Known limits:

- root-screen outer edges only; nested Xinerama/RandR layouts need per-output
  geometry;
- X11 lock screen handling must still be validated;
- XTest/uinput capture policy remains helper-owned.

## Windows

Feasibility: possible, but not a port of the Linux helper.

Required pieces:

- low-level keyboard/mouse hook (`WH_KEYBOARD_LL`/`WH_MOUSE_LL`) or Raw Input;
- `SendInput` injection with a dedicated process boundary;
- monitor topology from `EnumDisplayMonitors`/`GetMonitorInfo`;
- session lock detection via WTS APIs;
- secure desktop/UAC is explicitly out of scope for remote unlock;
- service/helper split and code-signing.

The wire protocol (`limina-proto`) and pairing/TLS crates are platform-neutral;
the current `limina-helper` is Linux-specific and must not be reused.

## macOS

Feasibility: possible with Accessibility/CGEvent permissions.

Required pieces:

- `CGEventTap` capture and `CGEventPost` injection;
- accessibility permission onboarding;
- `NSScreen`/CoreGraphics display topology;
- loginwindow/lock-screen behavior explicitly out of scope;
- signed app/helper with TCC permissions.

## Cross-platform boundary

Keep these platform-neutral:

- `limina-proto`, `limina-net`, `limina-pair`, `limina-session`, `limina-core`;
- TLS identity/pinning and discovery announcements.

Platform adapters own only:

- edge/cursor observation;
- screen topology;
- local lock/session state;
- input capture/injection;
- first-run permission UX.

The current repository does not claim Windows/macOS support; this document is the
implementation boundary for future ports.
