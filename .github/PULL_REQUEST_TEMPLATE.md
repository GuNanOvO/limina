## Summary

<!-- What problem does this change solve, and what user-visible behavior changes? -->

## Testing

<!-- Commands run and their results. Also list physical/live checks performed. -->

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- [ ] `cargo test --workspace --all-targets`
- [ ] `python3 tools/arch_report.py --check`
- [ ] `cargo audit`
- [ ] `cargo deny check`

Platforms or environments verified:

- <!-- e.g. Linux KDE Plasma Wayland, Windows 11 MSI smoke, none (docs/CI only) -->

Not verified / known boundaries:

- <!-- e.g. physical hardware, live compositor rendering, signed Windows package -->

## Checklist

- [ ] Behavior changes have tests or a documented reason they cannot be automated.
- [ ] Public docs (`README.md`, `README.zh-CN.md`, `docs/`, packaging docs) are updated when commands, capabilities, security boundaries, or platform support change.
- [ ] No credentials, private keys, local usernames/hostnames/IPs, absolute home paths, logs, build output, or local planning files are included.
- [ ] Windows-only changes were checked on Windows or covered by the Windows workflow/CI plan.
- [ ] Security-sensitive changes state their trust boundary and fail-closed behavior.
- [ ] I agree my contribution is licensed under MIT OR Apache-2.0.
