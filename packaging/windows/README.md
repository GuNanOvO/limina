# Windows packaging templates

These files are templates, not a signed release. Nothing here claims that a
signed or released package exists: an unsigned build is explicitly named
`-unsigned`, and signing only happens when `-Sign` and a real certificate are
supplied by the release pipeline.

## Build

- `build.ps1` builds all four Windows binaries from one Cargo invocation:
  `limina-node.exe` (service), `limina-helper.exe` (per-session input helper),
  `limina-agent.exe` (tray UI), and `limina.exe` (CLI). It fails if any binary
  is missing, has no `FileVersion` resource, or reports a different version
  from the others. The ZIP contains the binaries, the root `README.md`,
  `LICENSE` when the repository has one, and a `scripts/` directory with the
  service install/uninstall/status scripts and package templates. Developer
  build scripts and `limina.wxs` stay in the source tree; they cannot resolve
  the repository root from a flattened ZIP.
- `build-msi.ps1` requires a numeric `Major.Minor.Build` ProductVersion, WiX
  v4/v5 (`wix.exe`) with the Firewall, Util, and UI extensions, and all four
  staged binaries. It validates `app.manifest` (PerMonitorV2) and
  `assets/limina.ico`, then passes the icon to the MSI.
- `limina.wxs` is WiX v4/v5 schema. It uses `<MediaTemplate EmbedCab="yes" />`
  (single-file MSI), explicitly installs the four executables, and registers
  the node as an auto-start LocalSystem service with
  `--service --discovery --config-dir "[CommonAppDataFolder]Limina\config"
  --runtime-dir "[CommonAppDataFolder]Limina\runtime"` (plus `--clipboard`
  only when the optional Level-2 `Clipboard` feature is selected). Also included:
  restart on all three service failures, `LIMINA_LOG_FILE` in the
  service key, inbound firewall rules for TCP 7381/7382 and UDP 7383/7384 on
  Domain + Private only (Public is never opened), an optional Start Menu
  shortcut, an optional desktop shortcut, and a post-install launch of
  `limina-agent.exe` through the interactive shell so it stays at medium
  integrity.
- The MSI uses the standard `WixUI_Advanced` feature-tree UI. `APPLICATIONFOLDER`
  is the public install-directory property, so an interactive user can browse,
  or automation can pass `APPLICATIONFOLDER=D:\Apps\Limina`. Start Menu and
  desktop shortcuts are Level-2 features:
  `ADDLOCAL=FeatureStartMenu,FeatureDesktop`. The `Autostart` feature is also
  optional (`ADDLOCAL=Autostart`), and `Clipboard` is an optional feature
  (`ADDLOCAL=Main,Clipboard` for unattended installs, or select it in the
  feature tree) that appends `--clipboard` to the service command line so the
  node forwards clipboard messages to the ordinary-user agent's listener. It
  is off by default.
  Autostart writes an
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` entry for
  `limina-agent.exe --minimized` for the account that runs the installer; the
  agent tray toggle remains the reliable per-user path.

## Service scripts

- `install-service.ps1` must run elevated. It validates all four binaries
  (existence, non-empty and equal FileVersion, optional Authenticode), writes a
  fully quoted `ImagePath` directly into the service key, stores
  `LIMINA_LOG_FILE` in the service `Environment` value, configures automatic
  restart, creates the same Domain + Private firewall rules, and protects
  `%ProgramData%\Limina`, `config`, and `runtime` with an explicit
  SYSTEM + Administrators DACL using well-known SIDs. `-Upgrade` stops the
  existing service, waits for `Stopped`, takes ownership of data files that
  the running service hardened to SYSTEM-only (`takeown /a`), resets their
  DACLs, waits for the service key to disappear, then recreates it. Keep the
  four executables outside `-DataRoot`: the service intentionally makes data
  files SYSTEM-only, so co-locating the CLI/agent there would lock them out.
  Pass `-Clipboard` to opt into clipboard sharing by appending `--clipboard`
  to the service command line; it is off by default.
- `uninstall-service.ps1` waits for `Stopped` before deleting the service,
  waits for the service to disappear, and removes all firewall rules in the
  `Limina` group.
- `service-status.ps1` lists the control and helper named pipes, attempts a
  short connection to the control pipe, reports `limina-helper` processes
  with PID, session, start time, and path, and shows whether the service
  command line has `--clipboard` enabled.

## Paths and private files

Portable mode prefers `%APPDATA%\limina` for configuration and
`%LOCALAPPDATA%\Temp\limina` for runtime state, falling back to
`%USERPROFILE%`, then `TEMP`/`TMP`. `HOME` is never required, and it is not
preferred over `APPDATA`, so Git Bash and PowerShell resolve the same identity.
Service mode always uses the explicit `%ProgramData%\Limina` paths above.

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
and Domain/Private firewall rules, then uninstalls and asserts their removal.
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
