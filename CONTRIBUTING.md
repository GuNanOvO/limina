# Contributing to Limina

Thanks for helping improve Limina. This guide covers the local workflow, checks
expected in a pull request, and the repository's public-documentation rules.

## Prerequisites

- Rust stable (edition 2024). `Cargo.toml` declares the workspace
  `rust-version = 1.85`, while current locked dependencies may require a newer
  stable toolchain.
- Linux builds need the system development packages used by the release and
  packaging workflow (`pkg-config`, Mesa/GL, Wayland, X11/XCB, libudev,
  xkbcommon, and X11 cursor/randr/input development headers). The CI check job
  uses the smaller package list in `.github/workflows/ci.yml`.
- Windows builds use Rust's MSVC toolchain and WiX 5 for the MSI; the Windows
  workflow also runs PowerShell syntax checks and the MSI smoke script.
- `limina-bridge` is Linux-only. Windows checks cover the Windows-capable
  crates and deliberately exclude it.

Use the platform that matches the code you are changing. For Linux and shared
code, run the full workspace checks; for Windows-specific changes, also run
the Windows workflow or an equivalent Windows build/test check.

## Local checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
python3 tools/arch_report.py --check
```

Additional checks:

```sh
python3 tools/test_arch_report.py
python3 tools/test_check_windows_resources.py
sh packaging/test-get-limina.sh
```

Dependency security checks use `cargo-audit` and `cargo-deny` with the
repository's `.cargo/audit.toml` and `deny.toml` policies:

```sh
cargo audit
cargo deny check
```

The optional CycloneDX SBOM job uses `cargo-cyclonedx`:

```sh
cargo cyclonedx --format json --spec-version 1.5 --target all \
  --override-filename limina-sbom.cdx
```

For packaging changes, run the relevant shell syntax checks and, where
available, build/validate the package. For Windows PowerShell changes, verify
syntax with PowerShell and run the WiX validation path if WiX 5 is installed.
The ignored uinput test can be run after temporarily granting the test user
access to `/dev/uinput` and the `limina-helper` group:

```sh
sudo -u <user> sg limina-helper -c 'cargo test -p limina-input -- --ignored'
```

## Pull requests

1. Open a focused pull request against `main`; keep unrelated refactors and
   behavior changes out of the same PR when practical.
2. Describe the user-visible behavior change, the motivation, and the
   platforms tested. State explicitly what was not verified (for example,
   physical hardware, live compositor behavior, or signed Windows packages).
3. Use clear English commit subjects and bodies. Avoid internal project or
   planning identifiers in public commits and documentation.
4. Add or update tests for behavior changes and update public documentation
   (`README.md`, `README.zh-CN.md`, `docs/`) when capabilities, commands, or
   security boundaries change.
5. Run the checks above after your final edit and report the commands and
   results in the pull request template.
6. Keep changes compatible with the workspace size ratchet. Do not raise
   `tools/arch-budget.json` without a clear architectural justification in the
   pull request.

## Public repository hygiene

- Never commit credentials, private keys, local usernames, hostnames, LAN or
  personal IP addresses, absolute home paths, temporary scripts, logs, build
  outputs, or local planning notes.
- Use documentation address ranges such as `192.0.2.0/24`, `198.51.100.0/24`,
  `203.0.113.0/24`, and example domains in fixtures and docs.
- Remove private data from bug reports, logs, screenshots, and `limina diag`
  output before sharing.
- Do not include generated `target/`, `dist/`, or `node_modules/` content in a
  commit.

## Security and licensing

Report security vulnerabilities privately as described in
[`SECURITY.md`](SECURITY.md), not through a public issue or pull request.

By contributing, you agree that your contributions are licensed under either
the MIT License or the Apache License, Version 2.0, at the project's option.
The project does not require a separate contributor license agreement.
