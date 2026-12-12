# Windows packaging templates

These files are templates, not a signed release. Fill the version, publisher,
binary hashes, and download URLs in the release pipeline.

- `build.ps1` stages only the Windows-capable `limina-node.exe`,
  `limina-helper.exe`, and `limina.exe`. It produces a clearly named
  `-unsigned` development zip unless `-Sign` and a certificate are supplied.
  `limina-agent.exe` and `limina-bridge.exe` are Linux-only in this release and
  are not falsely shipped in the Windows package.
- `install-service.ps1` installs the LocalSystem service once from an elevated
  PowerShell. It validates the node/helper binaries, registers the service with
  automatic restart, and starts it. `-RequireSignature` defaults to true and
  requires valid Authenticode signatures on the node/helper/CLI binaries; use
  `-RequireSignature:$false` only for local unsigned development builds.
- `uninstall-service.ps1` stops and deletes the service.
- `install-service.ps1 -Upgrade` performs a controlled stop/delete/recreate for
  script-based upgrades; the WiX MSI uses `MajorUpgrade`. Rollback is provided
  by the previous signed installer/MSI, not by silently mixing versions.
- `service-status.ps1` prints the service state and pipe names.
- `limina.wxs` is a WiX v4 MSI template with a service entry for the privileged
  node and helper/CLI files. `build-msi.ps1` requires WiX v4, explicit stable
  UpgradeCode/component GUIDs, and staged binaries; signed MSI builds require
  `-Sign` and a certificate.
- `limina.json` is a Scoop manifest template for per-user installs; Scoop does
  not install a Windows Service.
- `limina.yaml` is a winget manifest template.

The node runs as LocalSystem and owns the mesh, focus policy, and named-pipe
control endpoint. It never installs low-level hooks or calls `SendInput`.
`limina-helper.exe` runs once per active interactive session as that user and
owns the low-level keyboard/mouse hooks, Raw Input, `SendInput`, and the
pass-through local-key monitor used by emergency focus. The service starts one
helper per active WTS session on an independent per-session pipe and replaces
helpers on session changes.

Ordinary interactive desktops are implemented; hardware verification is still
pending. UAC prompts, the secure desktop,
lock-screen injection, and isolation from other same-user programs are
explicitly outside the Windows support claim. No template contains a
workstation path, username, private key, or real pairing code. Replace
`__VERSION__` and hashes in CI; repository URLs point at GuNanOvO/limina.
