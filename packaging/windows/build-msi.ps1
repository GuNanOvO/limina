param(
    [Parameter(Mandatory = $true)][string]$Version,
    [string]$StageDir = "",
    [string]$Output = "dist/windows/limina.msi",
    [string]$UpgradeCode = "",
    [string]$ServiceComponentGuid = "",
    [string]$IconPath = "",
    [string]$ManifestPath = "",
    [switch]$Sign,
    [string]$CertificatePath = "",
    [string]$CertificatePassword = "",
    [string]$TimestampUrl = "http://timestamp.digicert.com"
)

$ErrorActionPreference = "Stop"

# MSI ProductVersion is numeric Major.Minor.Build, with the first field <= 255
# and the remaining fields <= 65535. Reject semver suffixes here.
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+$') {
    throw "MSI ProductVersion must be numeric Major.Minor.Build: $Version"
}
$parts = $Version.Split(".")
if (([int]$parts[0] -gt 255) -or ([int]$parts[1] -gt 65535) -or ([int]$parts[2] -gt 65535)) {
    throw "MSI ProductVersion field out of range (major <= 255, minor/build <= 65535): $Version"
}

if ($UpgradeCode -eq "") { throw "-UpgradeCode is required and must be stable across releases" }
if ($ServiceComponentGuid -eq "") { throw "-ServiceComponentGuid is required and must be stable across releases" }
try { $null = [guid]$UpgradeCode } catch { throw "UpgradeCode is not a GUID: $UpgradeCode" }
try { $null = [guid]$ServiceComponentGuid } catch { throw "ServiceComponentGuid is not a GUID: $ServiceComponentGuid" }

if (-not (Get-Command wix.exe -ErrorAction SilentlyContinue)) {
    throw "WiX 5 (wix.exe) is required to build the MSI"
}

$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if ([System.IO.Path]::IsPathRooted($Output)) {
    $msiPath = $Output
} else {
    $msiPath = Join-Path $root $Output
}
if ($StageDir -eq "") { $StageDir = Join-Path $root "dist/windows" }
if ($IconPath -eq "") { $IconPath = Join-Path $root "assets/limina.ico" }
if ($ManifestPath -eq "") { $ManifestPath = Join-Path $root "packaging/windows/app.manifest" }

$binaryVersions = @()
foreach ($name in @("limina-node.exe", "limina-helper.exe", "limina-agent.exe", "limina.exe")) {
    $path = Join-Path $StageDir $name
    if (-not (Test-Path $path -PathType Leaf)) {
        throw "staged binary missing: $path (run build.ps1 first)"
    }
    $fileVersion = (Get-Item $path).VersionInfo.FileVersion
    if (-not $fileVersion) {
        throw "staged binary has no FileVersion resource: $path"
    }
    $binaryVersions += $fileVersion
}
if (@($binaryVersions | Sort-Object -Unique).Count -ne 1) {
    throw "staged binaries report inconsistent FileVersion: $($binaryVersions -join ', ')"
}
$fileVersion = [string]$binaryVersions[0]
$numericFileVersion = ($fileVersion -split '[-+]')[0]
if (-not ($numericFileVersion -eq $Version -or $numericFileVersion.StartsWith("$Version."))) {
    throw "MSI version $Version does not match staged binary FileVersion $fileVersion"
}

$stagedLicenses = @(
    (Join-Path $StageDir "LICENSE-MIT"),
    (Join-Path $StageDir "LICENSE-APACHE"),
    (Join-Path $StageDir "crates/limina-agent/assets/LICENSE.txt")
)
foreach ($license in $stagedLicenses) {
    if (-not (Test-Path $license -PathType Leaf)) {
        throw "staged license missing: $license (run build.ps1 first)"
    }
}
if ($Sign) {
    foreach ($name in @("limina-node.exe", "limina-helper.exe", "limina-agent.exe", "limina.exe")) {
        $path = Join-Path $StageDir $name
        if ((Get-AuthenticodeSignature -FilePath $path).Status -ne "Valid") {
            throw "-Sign would enable --require-signature but $name is not Authenticode-signed"
        }
    }
}
if (-not (Test-Path $IconPath -PathType Leaf)) {
    throw "installer icon not found: $IconPath"
}
if (-not (Test-Path $ManifestPath -PathType Leaf)) {
    throw "application manifest not found: $ManifestPath"
}
$purgeScript = Join-Path $PSScriptRoot "purge-data.ps1"
if (-not (Test-Path $purgeScript -PathType Leaf)) {
    throw "uninstall purge helper not found: $purgeScript"
}
$manifest = Get-Content -Raw -Path $ManifestPath
if ($manifest -notmatch 'PerMonitorV2') {
    throw "app.manifest does not declare PerMonitorV2 DPI awareness: $ManifestPath"
}
$manifestIdentity = [regex]::Match($manifest, 'name="Limina"\s+version="([^"]+)"')
if (-not $manifestIdentity.Success) {
    throw "app.manifest has no Limina assemblyIdentity version: $ManifestPath"
}
$manifestVersion = $manifestIdentity.Groups[1].Value
if ($manifestVersion -ne "__VERSION__" -and $manifestVersion -ne "$Version.0") {
    throw "app.manifest version $manifestVersion does not match MSI version $Version.0: $ManifestPath"
}

$outDir = Split-Path -Parent $msiPath
if ($outDir) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }

$serviceExtraArguments = if ($Sign) { "--require-signature" } else { "" }
$wixArgs = @(
    "build",
    "-arch", "x64",
    "-ext", "WixToolset.Firewall.wixext",
    "-ext", "WixToolset.Util.wixext",
    "-ext", "WixToolset.UI.wixext",
    "-d", "Version=$Version",
    "-d", "StageDir=$StageDir",
    "-d", "IconPath=$IconPath",
    "-d", "UpgradeCode=$UpgradeCode",
    "-d", "ServiceComponentGuid=$ServiceComponentGuid",
    "-d", "ServiceExtraArguments=$serviceExtraArguments",
    "-d", "SourceRoot=$root",
    "-o", $msiPath,
    (Join-Path $PSScriptRoot "limina.wxs")
)
& wix.exe @wixArgs
if ($LASTEXITCODE -ne 0) { throw "WiX build failed" }

if ($Sign) {
    if (-not (Get-Command signtool.exe -ErrorAction SilentlyContinue)) {
        throw "signtool.exe was not found; install the Windows SDK"
    }
    if ($CertificatePath -eq "" -or -not (Test-Path $CertificatePath -PathType Leaf)) {
        throw "-Sign requires a valid -CertificatePath"
    }
    & signtool.exe sign /fd SHA256 /f $CertificatePath /p $CertificatePassword `
        /tr $TimestampUrl /td SHA256 $msiPath
    if ($LASTEXITCODE -ne 0) { throw "MSI signing failed" }
    if ((Get-AuthenticodeSignature -FilePath $msiPath).Status -ne "Valid") {
        throw "MSI Authenticode signature is invalid"
    }
} else {
    Write-Warning "Building an UNSIGNED development MSI; do not label it as a released/signed package."
}
Write-Output "msi: $msiPath"
Write-Output "signed: $([bool]$Sign)"
