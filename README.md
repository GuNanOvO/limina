# Limina

**The threshold between machines.**

Limina is a software KVM: one keyboard and mouse control multiple computers
over the LAN, with focus following the pointer across screen edges.

## Status

The repository is in early scaffolding: a Rust workspace with the focus/lock
state machine, protocol types, and backend seams. There is no functional
daemon yet.

## Architecture

| Crate | Role | State |
|---|---|---|
| `limina-core` | Focus/lock state machine, shared errors | Implemented, unit-tested, zero deps |
| `limina-proto` | Versioned wire messages | Types + postcard tests; negotiation not implemented |
| `limina-linux-kde` | KDE/Wayland backend seams | Traits and placeholder only |
| `limina-cli` | `limina` CLI | clap skeleton |
| `liminad` | Daemon entry point | Tokio skeleton |

The intended flow is: platform backend (cursor/edge/lock) → `SessionState` →
protocol messages → authenticated transport. None of that is wired yet.

## Development

Rust stable ≥ 1.85 (edition 2024) is required. The current host does not have a
Rust toolchain installed; install it with `rustup` first.

```bash
cargo build
cargo test --workspace --all-targets
cargo clippy --all-targets --all-features
cargo fmt --check
```

Use package selection (`-p liminad`, `-p limina-cli`, …); there is no
`default-members` and bare `cargo run` is ambiguous.

## Name

*Limina* is the plural of Latin *limen* ("threshold").
