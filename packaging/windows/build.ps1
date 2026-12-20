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
if ([System.IO.Path]::IsPathRooted($Output)) {
    $stage = $Output
} else {
    $stage = Join-Path $root $Output
}
$bin = Join-Path $root "target/$target/$Configuration"

# The Windows package ships all four binaries: service, per-session helper,
# tray agent, and CLI.
$names = @("limina-node.exe", "limina-helper.exe", "limina-agent.exe", "limina.exe")
$packages = @("limina-node", "limina-helper", "limina-agent", "limina-cli")
$cargoArgs = @("build", "--locked", "--target", $target)
if ($Configuration -eq "release") {
    $cargoArgs += "--release"
} elseif ($Configuration -ne "debug") {
    throw "Configuration must be release or debug"
}
foreach ($package in $packages) {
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

    $staged = @()
    foreach ($name in $names) {
        $path = Join-Path $bin $name
        if (-not (Test-Path $path -PathType Leaf)) {
            throw "build output missing: $path"
        }
        $version = (Get-Item $path).VersionInfo.FileVersion
        if (-not $version) {
            throw "build output has no FileVersion resource: $path"
        }
        $staged += [pscustomobject]@{ Name = $name; Path = $path; Version = $version }
    }
    $versions = @($staged | ForEach-Object { $_.Version } | Sort-Object -Unique)
    if ($versions.Count -ne 1) {
        $detail = ($staged | ForEach-Object { "$($_.Name)=$($_.Version)" }) -join ", "
        throw "staged binaries report inconsistent FileVersion: $detail"
    }
    $binaryVersion = [string]$versions[0]
    if (($binaryVersion -split '[-+]')[0] -ne (($Version -split '[-+]')[0])) {
        throw "package version $Version does not match binary FileVersion $binaryVersion"
    }

    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    Get-ChildItem -Path $stage -Force | Remove-Item -Recurse -Force

    foreach ($item in $staged) {
        Copy-Item $item.Path (Join-Path $stage $item.Name) -Force
    }

    $readme = Join-Path $root "README.md"
    if (-not (Test-Path $readme -PathType Leaf)) { throw "README.md is missing" }
    Copy-Item $readme (Join-Path $stage "README.md") -Force
    $licenses = @(Get-ChildItem -Path $root -File -Filter "LICENSE*" -ErrorAction SilentlyContinue)
    if ($licenses.Count -gt 0) {
        foreach ($license in $licenses) {
            Copy-Item $license.FullName (Join-Path $stage $license.Name) -Force
        }
    } else {
        Write-Warning "No LICENSE* files exist in the repository root; the archive will not contain any."
    }
    $interLicense = Join-Path $root "crates/limina-agent/assets/LICENSE.txt"

    $docFiles = @(
        "README.zh-CN.md", "SECURITY.md", "CONTRIBUTING.md",
        "docs/NETWORKS.md", "docs/PLATFORMS.md", "docs/RELEASE-VERIFICATION.md",
        "packaging/README.md", "packaging/windows/README.md",
        "packaging/nfpm.yaml"
    )
    foreach ($doc in $docFiles) {
        $source = Join-Path $root $doc
        if (-not (Test-Path $source -PathType Leaf)) {
            throw "documentation file missing: $source"
        }
        $destination = Join-Path $stage $doc
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destination) | Out-Null
        Copy-Item $source $destination -Force
    }
    if (-not (Test-Path $interLicense -PathType Leaf)) {
        throw "Inter font license is missing: $interLicense"
    }
    $interLicenseDir = Join-Path $stage "crates/limina-agent/assets"
    New-Item -ItemType Directory -Force -Path $interLicenseDir | Out-Null
    Copy-Item $interLicense (Join-Path $interLicenseDir "LICENSE.txt") -Force

    $scriptDir = Join-Path $stage "scripts"
    New-Item -ItemType Directory -Force -Path $scriptDir | Out-Null
    $scripts = @(
        "install-service.ps1", "uninstall-service.ps1", "purge-data.ps1",
        "service-status.ps1", "limina.json", "limina.yaml"
    )
    foreach ($script in $scripts) {
        Copy-Item (Join-Path $PSScriptRoot $script) (Join-Path $scriptDir $script) -Force
    }
    $manifestTemplate = Get-Content -Raw -Path (Join-Path $PSScriptRoot "app.manifest")
    $numericParts = ($Version -split '[-+]')[0].Split(".")
    $manifestVersion = "$($numericParts[0]).$($numericParts[1]).$($numericParts[2]).0"
    $manifestTemplate.Replace("__VERSION__", $manifestVersion) |
        Set-Content -Path (Join-Path $scriptDir "app.manifest") -Encoding UTF8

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

    $zipName = Split-Path -Leaf $zip
    $items = @(Get-ChildItem -Path $stage -Force | Where-Object { $_.Name -ne $zipName })
    Compress-Archive -Path $items.FullName -DestinationPath $zip -Force
    Get-FileHash $zip -Algorithm SHA256 | Format-List
    Write-Output "package: $zip"
    Write-Output "signed: $([bool]$Sign)"
}
finally {
    Pop-Location
}
