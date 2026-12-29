# Windows packaging templates

These files are templates, not a signed release. Nothing here claims that a
signed or released package exists: an unsigned build is explicitly named
`-unsigned`, and signing only happens when `-Sign` and a real certificate are
supplied by the release pipeline.

## Build

- `build.ps1` builds all four Windows binaries from one Cargo invocation:
  `limina-node.exe` (service), `limina-helper.exe` (per-session input helper),
  `limina-agent.exe` (tray UI), and `limina.exe` (CLI). Each embeds bilingual
  `VERSIONINFO` blocks (`040904b0` English and `080404b0` Simplified Chinese)
  with descriptions `Limina Service`/`Limina 后台服务`,
  `Limina Input Helper`/`Limina 输入引擎`, `Limina Desktop`/`Limina 桌面应用`,
  and `Limina CLI`/`Limina 命令行工具`. It fails if any binary
  is missing, has no `FileVersion` resource, or reports a different version
  from the others. The ZIP contains the binaries, `README.md`,
  `README.zh-CN.md`, `SECURITY.md`, `CONTRIBUTING.md`, `docs/NETWORKS.md`,
  `docs/PLATFORMS.md`, `docs/RELEASE-VERIFICATION.md`,
  `packaging/README.md`, `packaging/windows/README.md`,
  `packaging/nfpm.yaml`, `LICENSE-MIT`, `LICENSE-APACHE`, the bundled Inter
  font license under `crates/limina-agent/assets/LICENSE.txt`, and a `scripts/`
  directory with the service install/uninstall/status scripts and package
  templates. The MSI
  installs `LICENSE-MIT`, `LICENSE-APACHE`, and `LICENSE-INTER.txt` with the
  binaries. Developer build scripts and `limina.wxs` stay in the source tree;
  they cannot resolve the repository root from a flattened ZIP.
  `tools/check_windows_resources.py`
  can verify the bilingual `VERSIONINFO` blocks on built `.exe` files.
- `build-msi.ps1` requires a numeric `Major.Minor.Build` ProductVersion, WiX
  5 (`wix.exe`) with the Firewall, Util, and UI extensions, all four staged
  binaries, and the staged license files `LICENSE-MIT`, `LICENSE-APACHE`, and
  `crates/limina-agent/assets/LICENSE.txt`. It validates `app.manifest`
  (PerMonitorV2) and `assets/limina.ico`, then passes the icon to the MSI.
- `limina.wxs` is WiX 5 schema. It uses `<MediaTemplate EmbedCab="yes" />`
  (single-file MSI), explicitly installs the four executables, adds the
  install directory to the system `PATH`, and registers the node as an
  auto-start LocalSystem service with
  `--service --discovery --config-dir "[CommonAppDataFolder]Limina\config"
  `--runtime-dir "[CommonAppDataFolder]Limina\runtime"` (clipboard sharing is
  enabled by default; clearing the default-enabled `Clipboard` feature appends
  `--no-clipboard`, including on Modify/Repair). Also included: restart on all three service failures at
  5-second intervals (reset after one day), `LIMINA_LOG_FILE` in the service
  key, a `PermissionEx` service ACL that adds query/start/stop for the
  local Console Logon group while SYSTEM and Administrators keep full
  control, inbound firewall rules grouped as `Limina` for UDP 29381 (QUIC mesh),
  TCP 29382 (pairing), UDP 29383 (broadcast discovery), and UDP 5353
  (mDNS/DNS-SD discovery on trusted networks; not required for explicit
  pairing), plus a `limina-node.exe` program rule covering fallback ports
  29384..=29390, all on Domain + Private only (Public is never opened), a default
  Start Menu shortcut, an optional desktop shortcut, default per-machine
  autostart under `HKLM\Software\Microsoft\Windows\CurrentVersion\Run`, and a
  post-install/upgrade/repair launch of `limina-agent.exe` through the
  interactive shell so it stays at medium integrity.
- The MSI uses the standard `WixUI_Advanced` feature-tree UI. `APPLICATIONFOLDER`
  is the public install-directory property, so an interactive user can browse,
  or automation can pass `APPLICATIONFOLDER=D:\Apps\Limina`. Start Menu
  (`FeatureStartMenu`), `Autostart`, and `Clipboard` are Level-1 features
  selected by default; the desktop shortcut (`FeatureDesktop`) stays Level-2
  and is selectable in the full feature tree or with
  `ADDLOCAL=FeatureDesktop`. The default `Clipboard` feature keeps clipboard sharing enabled without adding a service
  argument; clearing it appends `--no-clipboard` to disable clipboard sharing.
  Modify/Repair preserves that state.
  Autostart writes an
  `HKLM\Software\Microsoft\Windows\CurrentVersion\Run` entry for
  `limina-agent.exe --minimized` so it matches the per-machine package scope
  and is removed on uninstall.

## Service scripts

- `install-service.ps1` must run elevated. It validates all four binaries
  (existence, non-empty and equal FileVersion, optional Authenticode), writes a
  fully quoted `ImagePath` directly into the service key, stores
  `LIMINA_LOG_FILE` in the service `Environment` value, configures automatic
  restart (all three failures restart after 5 seconds, reset after one day),
  applies the same Console Logon query/start/stop service ACL used by the MSI
  (`sc.exe sdset`, SID `S-1-2-1`; SYSTEM and Administrators retain full
  control), creates the same Domain + Private firewall rules in group `Limina`
  (including UDP 5353 mDNS discovery; optional for explicit pairing and never
  opened on the Public profile), and protects
  `%ProgramData%\Limina`, `config`, and `runtime` with an explicit
  SYSTEM + Administrators DACL using well-known SIDs. `-Upgrade` stops the
  existing service, waits for `Stopped`, takes ownership of data files that
  the running service hardened to SYSTEM-only (`takeown /a`), resets their
  DACLs, waits for the service key to disappear, then recreates it. Keep the
  four executables outside `-DataRoot`: the service intentionally makes data
  files SYSTEM-only, so co-locating the CLI/agent there would lock them out.
  Clipboard sharing is enabled by default. Pass `-NoClipboard` to disable it
  by appending `--no-clipboard` to the service command line. The script registers the
  service and per-session helper but does not install or autostart the tray
  agent. The ACL is reapplied when `-Upgrade` recreates the service, so the
  tray can start/stop it without another UAC prompt; the agent first tries a
  non-elevated SCM start and only falls back to UAC when the ACL is missing.
  The Settings “Start Limina at login” switch writes the per-user Run entry
  and changes the service start type to automatic (on) or manual/on-demand
  (off); service changes use the controlled UAC helper. Disabling also removes
  a legacy machine Run entry so a reboot cannot silently start the service. Unsigned development ZIPs
  require `-RequireSignature:$false` after reviewing the binaries; signed
  releases use the default signature check.
- `uninstall-service.ps1` waits for `Stopped` before deleting the service,
  waits for the service to disappear, and removes all firewall rules in the
  `Limina` group. It keeps `%ProgramData%\Limina` by default; pass
  `-PurgeData` to remove the service configuration and pairing data while the
  service is stopped and before the service key is deleted.
- The tray autostart setting is the source of truth for login behavior. The
  service start type is kept in sync: automatic while enabled, manual while
  disabled. Portable mode has no service and only manages the per-user Run
  entry.
- `service-status.ps1` lists the control and helper named pipes, attempts a
  short connection to the control pipe, reports `limina-helper` processes
  with PID, session, start time, and path, shows the effective service SDDL,
  and shows whether the service command line has `--no-clipboard` (disabled)
  or leaves clipboard sharing enabled by default.

## Uninstall and data retention

A normal MSI uninstall and every MSI upgrade keep `%ProgramData%\Limina` so the
identity, TLS key/certificate, peer pins, networks, settings, and alignment
survive a reinstall. The MSI exposes a public, default-off
`LIMINA_PURGE_DATA` property for the explicit removal path:

```powershell
# Uninstall the MSI and also remove local configuration/pairing data.
msiexec /x .\limina.msi LIMINA_PURGE_DATA=1 /qn /norestart

# An installed product has no original MSI path: use its ProductCode.
msiexec /x "{ProductCode}" LIMINA_PURGE_DATA=1 /qn /norestart

# Script/service install: stop the service, remove it, then purge data.
.\uninstall-service.ps1 -PurgeData

# Standalone elevated helper, also shipped in the ZIP scripts directory.
.\purge-data.ps1 -DataRoot "$env:ProgramData\Limina" -ConfirmPurge
```

The property defaults to `0`, the action only runs for `REMOVE~="ALL"` and
`NOT UPGRADINGPRODUCTCODE`, and the helper runs after `StopServices` while the
installed payload still exists. `purge-data.ps1` requires elevation, refuses a
custom data root unless `-AllowCustomRoot` is supplied for a disposable test
tree, and refuses a reparse-point data root. Links inside the tree are deleted
as links, never followed. The service key and firewall rules are removed by
the normal MSI service/firewall components; `-PurgeData` removes the data root
as well.

## Paths and private files

Portable mode prefers `%APPDATA%\limina` for configuration and
`%LOCALAPPDATA%\Temp\limina` for runtime state. Configuration falls back to
`%USERPROFILE%\AppData\Roaming`, then `HOME\.config`; runtime falls back to
`%TEMP%`, then `%TMP%`, then `%USERPROFILE%\AppData\Local\Temp`. `HOME` is never
required, and it is not preferred over `APPDATA`, so Git Bash and PowerShell
resolve the same identity. Service mode always uses the explicit
`%ProgramData%\Limina` paths above.

Identity and TLS private keys are written through a `name.tmp.<pid>` file,
closed before the atomic rename, and renamed with a short retry for transient
Windows sharing violations. On Windows the service takes ownership, resets
the DACL to remove every explicit ACE, and grants only the process user,
SYSTEM, and (for directories) Administrators. A failed SID lookup or an
untrusted/reparse-point path fails closed. The MSI only creates the
`%ProgramData%` directories; it deliberately performs no owner/DACL rewrite
that could follow a pre-created junction. The service hardens the whole data
root before it opens the log or loads its identity, and the script installer
rejects reparse points before taking ownership.

## Scope

The node runs as LocalSystem and owns the mesh, focus policy, and named-pipe
control endpoint. It never installs low-level hooks or calls `SendInput` in
service mode. `limina-helper.exe` runs once per active interactive session as
that user and owns the low-level keyboard/mouse hooks, Raw Input, `SendInput`,
and the pass-through local-key monitor used by emergency focus. The service
starts one helper per active WTS session on an independent per-session pipe and
replaces helpers on session changes. Portable mode instead embeds the
ordinary-user helper as a thread in the portable node, so it runs as two
processes (agent + node) and shutting down the agent cannot leave a helper
child behind.

Ordinary interactive desktops are implemented. Lock-screen and UAC/secure
desktop input are limited to the installed LocalSystem service's privileged
helper, which is launched only when both local settings `allow_admin_windows`
(`limina admin-windows on`) and `remote_unlock` (`limina remote-unlock on`)
are enabled. Optional remote SAS (`limina remote-sas on`, also gated by
`admin-windows`) calls `SendSAS(FALSE)` (documented ABI `void SendSAS(BOOL)`)
from the service only when enterprise policy has `DisableCAD=0` and the service
bit of `SoftwareSASGeneration` (bit 0; values 1 and 3 allow services, value 2
allows only Ease of Access, and 0/absent rejects) is set. It is default-off,
unavailable in portable mode, and not physically verified on a domain-joined
host. Portable mode continues to use the ordinary-user helper and pauses at
secure desktops. Lock-screen unlock and UAC consent are QEMU-verified;
physical-hardware verification remains pending, and isolation from other
same-user programs is unsupported.

## Acceptance

On a clean elevated Windows runner, after building the unsigned development
MSI, run:

```powershell
./packaging/windows/acceptance/msi-smoke.ps1 -MsiPath dist/windows/limina.msi
```

The script installs silently, asserts the service, binaries, data directories,
the Console Logon service ACL (before and after a same-version upgrade), and
Domain/Private firewall rules (including UDP 5353 mDNS discovery), then
uninstalls and asserts their removal.
It refuses to run when a Limina service or firewall rules already exist. The
Windows CI workflow runs this smoke test and the release workflow gates
Windows packages on the Windows format, clippy, and test job.

For interactive-session injection acceptance (QEMU or a disposable VM), run
`acceptance/helper-injection.ps1` in an elevated interactive PowerShell, or
launch it in session 1 as SYSTEM through `acceptance/run-session1.ps1` from a
SYSTEM scheduled task. Supply the built `limina-helper.exe`, a unique pipe
name, and `-Privileged -AllowSecureDesktop` for the privileged path. Add
`-LockTest -Password <password>` to verify winlogon unlock; the script writes
a bounded text result and rejects when keyboard/pointer injection fails.

No template contains a workstation path, username, private key, or real pairing
code. Replace `__VERSION__`, `UpgradeCode`, `ServiceComponentGuid`, and hashes
in CI; repository URLs point at GuNanOvO/limina.
