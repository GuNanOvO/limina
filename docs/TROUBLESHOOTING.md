# Troubleshooting

## Keyboard keys, Caps Lock, and AltGr / IME

Limina forwards physical key positions and scan codes; it does not send text
and does not synchronize keyboard lock or input-method state between machines.
Whether `CapsLock` or `Shift` changes case, whether `NumLock` produces digits or
navigation keys, and how an input method such as Microsoft Pinyin, Rime,
Fcitx5, or IBus composes text or switches languages are interpreted by the
operating system and input method on the computer currently receiving input.
Changing the layout or input method on the source computer does not change the
target, so enable the expected layout and input method on the target itself.

- **Caps Lock or Chinese/English switching toggles unexpectedly.** Check the
  target computer's active layout and input method, then compare the target's
  own `CapsLock` indicator or on-screen keyboard with the expected state. Lock
  state lives on each computer; if the two sides differ, match the target's
  state before crossing the edge. A short `CapsLock` press toggles once;
  capture preserves auto-repeat frames as repeats, but verify on the target
  that its input method and lock-key handling do not turn repeats into extra
  toggles.
- **AltGr produces the wrong character or nothing.** `AltGr` is the physical
  right `Alt` key. Confirm the target layout defines the requested third-level
  character (for example `AltGr+Q` for `@` on a German layout), and check that
  the target input method is not intercepting the combination. Test the same
  combination on the target with a local keyboard first; if it fails there, the
  target layout or input method is the cause. Windows synthetic left `Ctrl` and
  keypad `Shift` records are filtered during capture and are not forwarded.
- **Keys behave differently inside an input method.** While an IME is composing,
  keys such as `Enter`, `Escape`, arrows, and `CapsLock` may be consumed by the
  target IME instead of reaching the application. Commit or cancel composition
  on the target, and place the cursor in the intended field before switching
  windows or crossing edges.

## Action shortcuts and mouse side buttons

Action shortcuts run on this device and are never forwarded to the machine
currently receiving input. While this device controls another machine, a
matched shortcut chord (including its modifiers and release) is consumed
locally, so no part of the hit reaches the remote peer. Action shortcuts can
switch to a numbered online device or the next online device (skipping offline
and Away devices), return home, toggle edge-switch suppression, toggle local
capture, or toggle game mode.

- **Linux local focus cannot swallow bare side buttons.** The local monitor is a
  read-only listener (no exclusive `EVIOCGRAB`), so a standalone `MouseBack` or
  `MouseForward` action shortcut still reaches the foreground application when
  focus is local. Prefer a chord such as `Alt+MouseBack` for actions you also
  want to trigger while working on this machine; configured chords are handled
  as a complete local chord and do not steal the bare side-button from
  applications.
- **Windows local focus.** Side buttons configured as action shortcuts are
  reported to the helper hook: while Limina is forwarding input they are
  consumed locally, and while focus is local configured standalone side buttons
  are also swallowed by the paused hook. The paused hook only covers the
  single-button bindings `MouseBack` and `MouseForward`; a side button used only
  inside a chord (for example `Ctrl+MouseBack`) still triggers its local action,
  but the side-button event is not swallowed and can reach the foreground
  application. Bind the side button by itself when local-focus swallowing
  matters, or accept that chord boundary. Other side-button presses remain
  ordinary application input. Live Windows behavior should be verified on the
  target desktop.
- **Emergency shortcut priority.** The emergency pull-input-back gesture is
  always evaluated first. Settings reject any action shortcut that conflicts
  with the emergency shortcut or the edge-pause shortcut, and action shortcuts
  are suppressed while a hold or multi-tap emergency gesture is in progress.
- **Game mode and pointer comfort.** Game mode is a transient relative-pointer
  mode that lasts only while an outbound link is active and exits on emergency,
  TakeFocus, disconnect, lock/sleep, Away, or helper loss. Per-device scroll
  speed and natural-scroll inversion apply to that target on the source side;
  reserve the configured emergency key as the reliable way out if an unexpected
  edge behavior occurs.

## Visual cues and cursor location

- **The locate-cue ring appears at a cached position or the primary display
  center on Linux.** The installed system-level `limina-helper` runs inside the
  systemd sandbox (`PrivateTmp`, `ProtectHome`, and no desktop session
  `DISPLAY`), so it normally cannot connect to the X server to query the global
  cursor. Locate-cue positioning then uses the local cached/last-known cursor or
  the primary-display center fallback. Precise X11 cursor query is mainly
  available in a portable/non-sandboxed helper session that inherits X11 access;
  this fallback is expected and the helper sandbox is intentionally not
  weakened for cursor lookup. On Wayland, there is no global cursor query at
  all: a non-empty `WAYLAND_DISPLAY` is treated as Wayland, the helper rejects
  X11 queries even when `DISPLAY` is set, and the cue uses the fallback instead
  of stale XWayland coordinates.
- **Cursor cues do not appear.** Confirm visual cues are enabled and the
  `shake_to_locate` setting is on, and verify the target peer advertises the
  visual-cue capability. The 700 ms ring is passive and never intercepts input.

## Connection and firewall

Limina uses UDP 29381 for mesh sessions and input, TCP 29382 for pairing, UDP
29383 for broadcast LAN discovery, and mDNS/DNS-SD on UDP 5353
(`_limina._udp.local.`) for parallel candidate discovery. On trusted LAN or
VPN interfaces, allow these ports through the host firewall on every member:

- Windows: the MSI and bundled service script create Domain/Private firewall
  rules named `Limina`. Confirm the active network profile is Domain or Private
  and that those rules are enabled in Windows Defender Firewall; allow UDP 5353
  for mDNS discovery if the network profile blocks multicast discovery.
- Linux: allow the same ports (including UDP 5353) in `ufw`, `firewalld`, or
  `nftables` for the LAN or VPN interface. Check that client isolation, VLAN
  separation, or a VPN route does not block traffic between peers.
- mDNS is sent only on interfaces allowed by the discovery interface filter and
  does not fall back to the default route when no interface matches. mDNS
  candidates are untrusted hints just like UDP 29383 announcements; pairing
  still requires the one-time SPAKE2 code and pinned Ed25519 mutual TLS. The
  mDNS `psid` field is advertised only while a pairing code is active.
- Discovery is only a candidate hint, not a connectivity requirement. If both
  UDP 29383 and mDNS are blocked, pair with an explicit address such as
  `limina pair join 192.0.2.20:29382 12345678`; `192.0.2.0/24` is RFC 5737
  documentation space. Use `limina status` and `limina discover` to check
  membership and reachability.

Keep these ports on trusted networks or a VPN; do not expose them to the public
internet.

## Manual verification checklist
- [ ] Touchpad on Linux: enable/disable `capture_linux_touchpad`; verify
      one-finger motion, two-finger scrolling and natural-scroll preference,
      taps, clickpad finger-count press mapping, traditional-touchpad dedicated
      physical left/right/middle/side buttons (forwarded unchanged even with
      fingers resting), tap-and-drag, palm rejection, brief suppression after
      typing, and that `PropType::DIRECT` touchscreens are not grabbed.
- [ ] Action shortcuts and mouse side buttons: verify device switching skips
      offline/Away devices, emergency key wins, edge-pause/capture/game-mode
      toggles work, matched chords do not leak to the target, and Windows
      configured standalone side buttons are swallowed in both captured and
      local-focus states; confirm a chord-bound side button still triggers its
      local action while reaching the local application as documented.
- [ ] Per-device scroll speed and natural-scroll inversion: verify high-res and
      legacy wheel frames scale once without double notches, settings persist
      and match the target peer, and lease changes do not carry residual scroll.
- [ ] Game mode: verify entry/exit restores normal pointer scaling and edge
      return on the target; test emergency, lock, sleep, Away, disconnect, and
      edge handoff while active.
- [ ] Shake-to-locate: verify the 700 ms ring appears at the local/target cursor
      (or cached/primary-center fallback on Wayland and sandboxed Linux X11
      helpers), respects `visual_cues` and `shake_to_locate`, and is skipped by
      peers without the capability.
- [ ] Discovery: verify `limina discover` and pairing candidates merge UDP
      29383 and mDNS records on allowed interfaces without leaking to excluded
      interfaces; confirm mDNS works with UDP 5353 open and fails cleanly when
      blocked; verify `psid` appears only during active pairing.
- [ ] Direct send: drag a file/folder onto a connected device card and run
      `limina send <peer> <path>`; accept and decline, cancel with Ctrl+C,
      verify clipboard content is unchanged, files land in `~/Downloads/Limina/`
      with duplicate names and Windows MOTW, and the node never receives local
      file paths.
- [ ] `limina watch --json`, `--raw`, and `--reconnect`: verify NDJSON event
      types, fatal handshake errors do not loop, raw mode stays snapshot-only,
      and no key contents/clipboard payloads appear.

- [ ] Linux to Windows with Microsoft Pinyin active: pressing physical
      `CapsLock` toggles Chinese/English once; repeat frames stay
      distinguishable from fresh presses, and release returns cleanly.
- [ ] Windows to Linux with Fcitx5 active: pressing physical `CapsLock`
      toggles Chinese/English exactly once and leaves the target input method
      responsive after release.
- [ ] Linux to Windows `AltGr` combinations: with a matching European target
      layout, physical right `Alt` plus a key produces the expected third-level
      character (for example `AltGr+Q` for `@`), with no leaked synthetic left
      `Ctrl` and no stuck modifier after release.
- [ ] Windows to Linux `AltGr` combinations: physical right `Alt` plus a key
      produces the expected character under the target layout and Fcitx5
      composition state, with no phantom `Shift` or sticky `Alt` after release.
- [ ] `CapsLock` and `NumLock` remain independent per computer and can be
      matched with the target's own keyboard or lock indicator after crossing
      edges in both directions.
