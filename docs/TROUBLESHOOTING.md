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
matched shortcut and its trigger release are consumed locally, so no part of
the hit reaches the remote peer.

- **Linux local focus cannot swallow bare side buttons.** The local monitor is a
  read-only listener (no exclusive `EVIOCGRAB`), so a standalone `MouseBack` or
  `MouseForward` action shortcut still reaches the foreground application when
  focus is local. Prefer a chord such as `Alt+MouseBack` for actions you also
  want to trigger while working on this machine; the chord works everywhere
  and does not steal the bare side-button from applications.
- **Windows local focus.** Side buttons configured as action shortcuts are
  consumed automatically while Limina is forwarding input to another device.
  When focus is local, a bare side button can also reach the foreground
  application (for example browser back/forward); use a modifier chord if that
  matters.
- **Emergency shortcut priority.** The emergency pull-input-back gesture is
  always evaluated first. Settings reject any action shortcut that matches or
  overrides the emergency shortcut or the edge-pause shortcut.

## Connection and firewall

Limina uses UDP 29381 for mesh sessions and input, TCP 29382 for pairing, and
UDP 29383 for LAN discovery. On trusted LAN or VPN interfaces, allow these ports
through the host firewall on every member:

- Windows: the MSI and bundled service script create Domain/Private firewall
  rules named `Limina`. Confirm the active network profile is Domain or Private
  and that those rules are enabled in Windows Defender Firewall.
- Linux: allow the same ports in `ufw`, `firewalld`, or `nftables` for the LAN
  or VPN interface. Check that client isolation, VLAN separation, or a VPN
  route does not block traffic between peers.
- Discovery is only a candidate hint, not a connectivity requirement. If LAN
  discovery is blocked, pair with an explicit address such as
  `limina pair join 192.0.2.20:29382 12345678`; `192.0.2.0/24` is RFC 5737
  documentation space. Use `limina status` and `limina discover` to check
  membership and reachability.

Keep these ports on trusted networks or a VPN; do not expose them to the public
internet.

## Manual verification checklist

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
