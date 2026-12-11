param(
    [Parameter(Mandatory = $true)][string]$Version,
    [string]$Configuration = "release",
    [string]$Output = "dist/windows"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$target = "x86_64-pc-windows-msvc"
$stage = Join-Path $root $Output
$cargoArgs = @(
    "build", "--$Configuration", "--target", $target,
    "-p", "limina-node", "-p", "limina-helper", "-p", "limina-bridge",
    "-p", "limina-cli", "-p", "limina-agent"
)

Push-Location $root
try {
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    $bin = Join-Path $root "target/$target/$Configuration"
    foreach ($name in @("limina-node.exe", "limina-helper.exe", "limina-bridge.exe", "limina.exe", "limina-agent.exe")) {
        Copy-Item (Join-Path $bin $name) (Join-Path $stage $name) -Force
    }
    $zip = Join-Path $stage "limina-$Version-windows-x86_64.zip"
    Compress-Archive -Path (Join-Path $stage "*.exe") -DestinationPath $zip -Force
    Get-FileHash $zip -Algorithm SHA256 | Format-List
}
finally {
    Pop-Location
}
