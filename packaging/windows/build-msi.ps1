param(
    [Parameter(Mandatory = $true)][string]$Version,
    [string]$StageDir = "",
    [string]$Output = "dist/windows/limina.msi",
    [string]$UpgradeCode = "",
    [string]$ServiceComponentGuid = "",
    [switch]$Sign,
    [string]$CertificatePath = "",
    [string]$CertificatePassword = "",
    [string]$TimestampUrl = "http://timestamp.digicert.com"
)

$ErrorActionPreference = "Stop"
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.-]+)?$') {
    throw "invalid version: $Version"
}
if ($UpgradeCode -notmatch '^[0-9A-Fa-f-]{36}$' -or $ServiceComponentGuid -notmatch '^[0-9A-Fa-f-]{36}$') {
    throw "UpgradeCode and ServiceComponentGuid must be GUIDs"
}
if (-not (Get-Command wix.exe -ErrorAction SilentlyContinue)) {
    throw "WiX v4 (wix.exe) is required to build the MSI"
}
if ($StageDir -eq "") {
    $StageDir = Join-Path (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) "dist/windows"
}
foreach ($name in @("limina-node.exe", "limina-helper.exe", "limina.exe")) {
    if (-not (Test-Path (Join-Path $StageDir $name) -PathType Leaf)) {
        throw "staged binary missing: $name"
    }
}
$outDir = Split-Path -Parent $Output
if ($outDir) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
$serviceArguments = if ($Sign) { "--service --require-signature" } else { "--service" }
& wix.exe build `
    -arch x64 `
    -d Version=$Version `
    -d StageDir=$StageDir `
    -d UpgradeCode=$UpgradeCode `
    -d ServiceComponentGuid=$ServiceComponentGuid `
    -d "ServiceArguments=$serviceArguments" `
    -o $Output `
    (Join-Path $PSScriptRoot "limina.wxs")
if ($LASTEXITCODE -ne 0) { throw "WiX build failed" }
if ($Sign) {
    if ($CertificatePath -eq "" -or -not (Test-Path $CertificatePath -PathType Leaf)) {
        throw "-Sign requires a valid -CertificatePath"
    }
    & signtool.exe sign /fd SHA256 /f $CertificatePath /p $CertificatePassword `
        /tr $TimestampUrl /td SHA256 $Output
    if ($LASTEXITCODE -ne 0) { throw "MSI signing failed" }
    if ((Get-AuthenticodeSignature -FilePath $Output).Status -ne "Valid") {
        throw "MSI Authenticode signature is invalid"
    }
} else {
    Write-Warning "Building an UNSIGNED development MSI; do not label it as a released/signed package."
}
Write-Output "msi: $Output"
Write-Output "signed: $([bool]$Sign)"
