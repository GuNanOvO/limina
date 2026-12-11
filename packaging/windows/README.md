# Windows packaging templates

These files are templates, not a signed release. Fill the version, publisher,
binary hashes, and download URLs in the release pipeline.

- `build.ps1` stages `limina-node.exe`, `limina-helper.exe`, `limina-bridge.exe`,
  `limina.exe`, and `limina-agent.exe` from a Windows build.
- `limina.wxs` is a WiX v4 MSI template with a service entry for the privileged
  node. Adjust the service account and ACLs to the deployment policy.
- `limina.json` is a Scoop manifest template for per-user installs; Scoop does
  not install a Windows Service.
- `limina.yaml` is a winget manifest template.
- `install-service.ps1` registers the node service after an MSI or ZIP install
  and is intentionally explicit about the binary path.

No template contains a workstation path, username, private key, or real pairing
code. Replace `__VERSION__` and hashes in CI; repository URLs point at GuNanOvO/limina.
