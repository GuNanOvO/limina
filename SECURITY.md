# Security Policy

Limina handles keyboard and mouse input across machines, so security reports
are taken seriously. Please do not disclose a vulnerability in a public issue,
discussion, or pull request before a fix is available.

## Supported versions

| Version | Supported |
|---|---|
| `0.4.x` | Yes (current public line) |
| Older versions | No |

## Reporting a vulnerability

Use GitHub's private vulnerability reporting:

<https://github.com/GuNanOvO/limina/security/advisories/new>

Please include:

- affected version (`limina --version`) and platform (Linux desktop environment
  or Windows build);
- a concise impact statement and reproduction steps or proof of concept;
- relevant logs or configuration with **secrets, device names, addresses,
  keystrokes, and clipboard contents removed**;
- whether the issue requires a paired peer, local access, administrator
  access, or a hostile network.

Maintainers will acknowledge the report, assess impact, prepare a fix, and
coordinate disclosure with the reporter. This is a volunteer open-source
project, so response times are best-effort.

## Security model and trust boundaries

Limina is designed around explicit pairing, pinned identities, least
privilege, and fail-closed session boundaries:

- **Pairing** uses a short-lived one-time 8-digit SPAKE2 v2 code with
  role/session-bound confirmations, encrypted certificate/network metadata, and
  rate-limited pairing endpoints. LAN discovery only suggests candidates; it
  never grants trust.
- **Mesh transport** uses QUIC/TLS 1.3 mutual authentication with pinned
  self-signed Ed25519 certificates whose SPKI-derived peer ids must be trusted
  network members. ALPN `limina/1`, disabled 0-RTT/session resumption, a
  dynamic trust table, and structured close codes protect all five LWP v1
  lanes, including Lane 0 pointer/calibration datagrams.
- **Linux privilege split** runs the node as the dedicated `limina` system
  user, while `limina-helper` runs as `limina-helper` with no network
  capability and owns `evdev`/`uinput` through udev. On Linux, the helper
  socket and control socket enforce executable and UID checks, and the helper
  additionally verifies its systemd unit/cgroup. The helper installs a
  seccomp filter before creating its runtime. The helper filter is a
  **denylist-based, allow-by-default BPF program**: it rejects the x32 ABI and
  41 post-exploitation syscalls such as `ptrace`, `bpf`, `perf_event_open`,
  `unshare`/`setns`, mount/module operations, and `io_uring`, while enforcing
  an explicit `ioctl` allowlist for evdev/uinput requests. The systemd unit
  additionally applies the `@system-service` syscall allowlist and
  `RestrictNamespaces=yes`; do not describe the process-local BPF filter alone
  as a strict syscall allowlist. A filter installation failure is fatal. The
  node does not run as root during normal operation.
- **Windows privilege split** uses a Session 0 `LocalSystem` service for
  networking/state/control and a per-session helper for input; the tray agent
  stays at ordinary user integrity. Named pipes enforce restricted DACLs,
  executable/UID/session checks, and optional Authenticode enforcement. UIPI
  and secure-desktop boundaries fail closed.
- **Opt-in sensitive desktop access** — lock-screen/unlock and UAC
  secure-desktop input are disabled by default. On Windows they require the
  installed service mode plus both `limina admin-windows on` and
  `limina remote-unlock on`. Optional remote SAS requires installed service
  mode, `limina admin-windows on`, `limina remote-sas on`, and the documented
  Windows policy settings; it does not require `limina remote-unlock on`.
- **No keystroke logging** — logs, diagnostics, and persisted configuration do
  not record typed key contents or clipboard payloads. An optional
  `liminad --audit-log <absolute path>` JSONL log records only control command
  names/outcomes and pairing success/mismatch/malformed outcomes; it excludes
  input events, clipboard content, pairing codes, addresses, and free-form
  errors. On Unix it is created `0600` under a parent directory that is not
  group/world writable and rotates at 4 MiB; on Windows it must live inside the
  service config directory and inherits its restricted ACL. It is
  disabled by default; when enabled, a failed preflight write refuses the
  security-relevant control/pairing operation rather than proceeding unaudited.
- **Clipboard gating** — clipboard transfer requires an active network, an
  allowed session, and no lock-down or sleep state. Sensitive
  password-manager offers are dropped before reading; transfer size and path
  handling are bounded.

### Supported platforms and boundaries

Linux and Windows are supported; macOS is not. The public capability and
hardware-verification matrix is in [`docs/PLATFORMS.md`](docs/PLATFORMS.md).
Items listed there as hardware-unverified must not be treated as a production
security guarantee.

The following are outside Limina's threat model or explicitly unsupported:

- a compromised local account, administrator/SYSTEM process, kernel, firmware,
  or malicious input device on a participating machine;
- isolation from other same-user processes on Windows;
- remote injection into UIPI-elevated windows, UAC/secure desktops, or lock
  screens without the required local opt-ins and supported service mode;
- code signing or anti-tamper guarantees for unsigned development builds;
- blocking denial-of-service traffic on a shared LAN, or bypassing enterprise
  endpoint controls such as WDAC/AppLocker/Smart App Control;
- anti-cheat or kernel-driver bypasses — Limina does not install kernel
  drivers, and anti-cheat compatibility is not guaranteed.

If you find a gap between these boundaries and the actual behavior, report it
privately so it can be fixed and documented.
