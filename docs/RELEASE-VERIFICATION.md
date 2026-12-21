# Verifying official release artifacts

Official GitHub Releases publish Linux packages, Windows packages, the
one-line installer script, checksum files, and build-provenance attestations
for every uploaded asset. Verify both the checksum and the attestation before
installing or running a release artifact.

The commands below use the GitHub CLI (`gh`). Install GitHub CLI 2.49 or newer
and authenticate if your CLI prompts for it (`gh auth login`). `gh attestation
verify` checks the attestation against this repository and exits non-zero if
the file was not produced by the official release workflow or does not match
the attested digest.

## 1. Download the release and checksums

Set `VERSION` to the release without the leading `v` (for example `0.4.0`),
then download the assets into an empty directory:

```sh
VERSION=0.4.0
mkdir "limina-${VERSION}" && cd "limina-${VERSION}"
gh release download "v${VERSION}" --repo GuNanOvO/limina
```

This downloads every asset, including `get-limina.sh`, `SHA256SUMS.txt`,
`SHA256SUMS`, and the platform packages. `SHA256SUMS.txt` lists the SHA-256
digests of the other release files. `SHA256SUMS` is an identical copy kept for
`get-limina.sh` compatibility.

## 2. Verify checksums

On Linux:

```sh
sha256sum -c --ignore-missing SHA256SUMS.txt
```

On Windows PowerShell, compare the reported hashes with `SHA256SUMS.txt`:

```powershell
Get-FileHash -Algorithm SHA256 .\limina-*.zip, .\limina-*.msi |
  Format-Table Hash, Path -AutoSize
```

Every file you plan to install should report `OK` (or match the corresponding
line in `SHA256SUMS.txt`). Stop if any checksum differs.

## 3. Verify build provenance

Verify each downloaded asset, including Windows ZIP/MSI files, packages, and
`get-limina.sh`:

```sh
for asset in limina_* limina-* get-limina.sh RELEASE-VERIFICATION.md SHA256SUMS.txt SHA256SUMS; do
  [ -f "$asset" ] || continue
  gh attestation verify "$asset" --repo GuNanOvO/limina
done
```

To verify a single artifact directly, for example the Debian package:

```sh
gh attestation verify "limina_${VERSION}_amd64.deb" --repo GuNanOvO/limina
```

The command must succeed for every artifact you intend to use. A non-zero exit
means the file is not covered by this repository's release attestation; do not
install or run it, and download the asset again from the official release.

`gh attestation verify` validates the GitHub build-provenance attestation
(Sigstore-backed) and does not require a commercial code-signing certificate.
It is separate from Authenticode signing of Windows binaries: a signed Windows
release has both an Authenticode signature and a build-provenance attestation,
while an unsigned development package has only the attestation.

## Expected asset names

The release contains these files (plus signed/unsigned Windows naming):

- `limina_<version>_amd64.deb`
- `limina-<version>-1.x86_64.rpm`
- `limina-<version>-1-x86_64.pkg.tar.zst`
- `limina-<version>-windows-x86_64.zip` and `.msi` (signed releases), or
  `limina-<version>-windows-x86_64-unsigned.zip` and `.msi` (unsigned builds)
- `get-limina.sh`
- `RELEASE-VERIFICATION.md` (this guide)
- `SHA256SUMS.txt` and `SHA256SUMS`

If a downloaded file is missing, has an unexpected name, or fails either check,
do not install it.
