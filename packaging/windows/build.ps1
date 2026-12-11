param(
    [Parameter(Mandatory = $true)][string]$Version,
    [string]$Configuration = "release",
    [string]$Output = "dist/windows",
    [switch]$Sign,
    [string]$CertificatePath = "",
    [string]$CertificatePassword = "",
    [string]$TimestampUrl = "http://timestamp.digicert.com"
)

$ErrorActionPreference = "Stop"
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.-]+)?$') {
    throw "invalid version: $Version"
}
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$target = "x86_64-pc-windows-msvc"
$stage = Join-Path $root $Output
$bin = Join-Path $root "target/$target/$Configuration"
$names = @("limina-node.exe", "limina-helper.exe", "limina.exe")
$cargoArgs = @("build", "--target", $target)
if ($Configuration -eq "release") {
    $cargoArgs += "--release"
} elseif ($Configuration -ne "debug") {
    throw "Configuration must be release or debug"
}
foreach ($name in $names) {
    $package = switch ($name) {
        "limina-node.exe" { "limina-node" }
        "limina-helper.exe" { "limina-helper" }
        "limina.exe" { "limina-cli" }
    }
    $cargoArgs += @("-p", $package)
}

if ($Sign) {
    if ($CertificatePath -eq "" -or -not (Test-Path $CertificatePath -PathType Leaf)) {
        throw "-Sign requires a valid -CertificatePath"
    }
    if (-not (Get-Command signtool.exe -ErrorAction SilentlyContinue)) {
        throw "signtool.exe was not found; install the Windows SDK or run without -Sign for an unsigned development package"
    }
}

Push-Location $root
try {
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    Get-ChildItem -Path $stage -File -ErrorAction SilentlyContinue | Remove-Item -Force
    foreach ($name in $names) {
        Copy-Item (Join-Path $bin $name) (Join-Path $stage $name) -Force
    }
    if ($Sign) {
        foreach ($name in $names) {
            $path = Join-Path $stage $name
            & signtool.exe sign /fd SHA256 /f $CertificatePath /p $CertificatePassword `
                /tr $TimestampUrl /td SHA256 $path
            if ($LASTEXITCODE -ne 0) { throw "signing failed: $name" }
            $signature = Get-AuthenticodeSignature -FilePath $path
            if ($signature.Status -ne "Valid") { throw "invalid signature after signing: $name ($($signature.Status))" }
        }
        $zip = Join-Path $stage "limina-$Version-windows-x86_64.zip"
    } else {
        Write-Warning "Building an UNSIGNED development package; do not label it as a released/signed build."
        $zip = Join-Path $stage "limina-$Version-windows-x86_64-unsigned.zip"
    }
    Compress-Archive -Path (Join-Path $stage "*.exe") -DestinationPath $zip -Force
    Get-FileHash $zip -Algorithm SHA256 | Format-List
    Write-Output "package: $zip"
    Write-Output "signed: $([bool]$Sign)"
}
finally {
    Pop-Location
}
