# Limina

**The threshold between machines.**

Limina is a software KVM: one keyboard and mouse control multiple computers
over the LAN, with focus following the pointer across screen edges.

## Status

This repository currently implements a **loopback prototype**:

- versioned framed protocol with role handshake, focus epochs, and sequenced input;
- fail-closed focus/lock state machine for both controlling and controlled sides;
- SPAKE2 one-time-code pairing with pinned Ed25519 peer identities;
- per-boot enable permits stored under `$XDG_RUNTIME_DIR`;
- a KWin edge script and D-Bus bridge;
- a privileged evdev/uinput helper;
- daemon, CLI, systemd units, and udev rules.

The transport deliberately rejects non-loopback peer addresses until peer TLS
is implemented. Remote unlock, a tray UI, and multi-machine layout negotiation
are not implemented yet.

## Architecture

| Crate | Role |
|---|---|
| `limina-proto` | Versioned wire messages and frame encoding |
| `limina-core` | Focus/lock/lease state machine |
| `limina-net` | Async framed transport and Hello handshake |
| `limina-pair` | SPAKE2 pairing, key confirmation, wire framing |
| `limina-session` | Role-aware handoff, input batches, acknowledgements |
| `limina-config` | Identity, pinned peers, per-boot permit |
| `limina-input` | evdev capture and uinput injection |
| `limina-helper` | Root service that owns input devices and the helper socket |
| `limina-ipc` | JSON-line control protocol |
| `limina-bridge` | KWin D-Bus edge bridge |
| `limina-cli` | `limina` CLI |
| `liminad` | Session daemon |

Flow: KWin script → D-Bus bridge → daemon control socket → `SessionState` →
framed protocol → peer daemon → privileged helper → evdev/uinput.

## Quick start (single host)

Build:

```bash
cargo build --release
```

Pair two local daemons with separate config/runtime directories:

```bash
# Controlled side: prints an 8-digit code and waits for one pairing.
liminad --pair --role controlled --pair-listen 127.0.0.1:7382 \
  --config-dir /tmp/limina-controlled --runtime-dir /tmp/limina-controlled-run

# Controller side.
limina pair --connect 127.0.0.1:7382 --code <code> --name controlled
```

Run a session (use `--dry-run-input --assume-unlocked --allow-unenabled` for a
headless protocol test):

```bash
liminad --role controlled --listen 127.0.0.1:7381 \
  --config-dir /tmp/limina-controlled --runtime-dir /tmp/limina-controlled-run \
  --helper-socket /run/limina/helper.sock

liminad --role controlling --connect 127.0.0.1:7381 \
  --config-dir ~/.config/limina --runtime-dir "$XDG_RUNTIME_DIR/limina" \
  --helper-socket /run/limina/helper.sock
```

Enable and inspect:

```bash
limina enable
limina status
limina edge right 500   # synthetic edge hint; KWin normally sends this
```

## Installation

See `packaging/README.md`. The installer creates `limina-helper` and `limina`
groups, installs the udev rules and systemd units, and installs the KWin
script. Re-login after adding your user to the `limina` group.

## Security invariants

- No grab or injection without a matching focus epoch and `FocusGranted`.
- A locked or unknown lock state forces local safety and releases ownership.
- Input sequences must increase; the receiver acknowledges the applied sequence.
- Pairing is SPAKE2 with a transcript-bound HMAC confirmation and a single-use
  code; the peer is not pinned until confirmation succeeds.
- The helper starts disarmed, owns all evdev/uinput access, and never decides
  focus. The daemon user only gets the helper socket group.
- Non-loopback peers are rejected until mutual TLS with pinned identities is
  added.

## Development

Rust stable ≥ 1.85 (edition 2024) is required.

```bash
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets --all-features
cargo fmt --check
```

The uinput smoke test is ignored by default because `/dev/uinput` is normally
root- or group-restricted:

```bash
sudo -u <desktop-user> -- group ... # after installing the udev rule
cargo test -p limina-input -- --ignored
```

## Name

*Limina* is the plural of Latin *limen* ("threshold").
