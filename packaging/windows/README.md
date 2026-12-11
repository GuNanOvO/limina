# Windows packaging templates

These files are templates, not a signed release. Fill the version, publisher,
binary hashes, and download URLs in the release pipeline.

- `build.ps1` stages `limina-node.exe`, `limina-helper.exe`, `limina-bridge.exe`,
  `limina.exe`, and `limina-agent.exe` from a Windows build.
- `install-service.ps1` installs the LocalSystem service once from an elevated
  PowerShell. It validates the node/helper binaries, registers the service with
  automatic restart, and starts it. `-RequireSignature` defaults to true and
  requires valid Authenticode signatures on the node/helper/CLI binaries; use
  `-RequireSignature:$false` only for local unsigned development builds.
- `uninstall-service.ps1` stops and deletes the service.
- `service-status.ps1` prints the service state and pipe names.
- `limina.wxs` is a WiX v4 MSI template with a service entry for the privileged
  node. Adjust the service account and ACLs to the deployment policy.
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

Ordinary interactive desktops are supported. UAC prompts, the secure desktop,
lock-screen injection, and isolation from other same-user programs are
explicitly outside the Windows support claim. No template contains a
workstation path, username, private key, or real pairing code. Replace
`__VERSION__` and hashes in CI; repository URLs point at GuNanOvO/limina.
