param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [string]$ServiceName = "LiminaNode",
    [string]$Helper = "",
    [bool]$RequireSignature = $true,
    [switch]$Upgrade
)

$ErrorActionPreference = "Stop"
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Run this script from an elevated PowerShell (one UAC prompt is required to install the service)."
}

$resolved = (Resolve-Path $Binary).Path
if (-not (Test-Path $resolved -PathType Leaf)) {
    throw "binary not found: $Binary"
}
if ($Helper -eq "") {
    $Helper = Join-Path (Split-Path $resolved) "limina-helper.exe"
}
$resolvedHelper = (Resolve-Path $Helper).Path
if (-not (Test-Path $resolvedHelper -PathType Leaf)) {
    throw "helper binary not found: $Helper"
}
$nodeVersion = (Get-Item $resolved).VersionInfo.FileVersion
$helperVersion = (Get-Item $resolvedHelper).VersionInfo.FileVersion
if ($nodeVersion -and $helperVersion -and ($nodeVersion -ne $helperVersion)) {
    throw "node/helper version mismatch: node=$nodeVersion helper=$helperVersion"
}
if ($RequireSignature) {
    foreach ($candidate in @($resolved, $resolvedHelper)) {
        $signature = Get-AuthenticodeSignature -FilePath $candidate
        if ($signature.Status -ne "Valid") {
            throw "Authenticode signature is not valid for $candidate ($($signature.Status)); use -RequireSignature:`$false only for local development"
        }
    }
}
if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
    if (-not $Upgrade) {
        throw "service already exists: $ServiceName; use -Upgrade for a controlled reinstall"
    }
    & sc.exe stop $ServiceName | Out-Null
    for ($i = 0; $i -lt 60; $i++) {
        $existing = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
        if (-not $existing -or $existing.Status -eq "Stopped") { break }
        Start-Sleep -Milliseconds 500
    }
    if ($existing -and $existing.Status -ne "Stopped") {
        throw "service did not stop before upgrade: $ServiceName"
    }
    & sc.exe delete $ServiceName | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "could not remove the existing service for upgrade" }
    for ($i = 0; $i -lt 60; $i++) {
        if (-not (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Milliseconds 500
    }
    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        throw "service is still marked for deletion: $ServiceName"
    }
}

$dataRoot = Join-Path (Split-Path $resolved) "data"
$configDir = Join-Path $dataRoot "config"
$runtimeDir = Join-Path $dataRoot "runtime"
New-Item -ItemType Directory -Force -Path $configDir, $runtimeDir | Out-Null
$binPath = "`"$resolved`" --service --config-dir `"$configDir`" --runtime-dir `"$runtimeDir`""
if ($resolvedHelper -ne (Join-Path (Split-Path $resolved) "limina-helper.exe")) {
    $binPath += " --helper-exe `"$resolvedHelper`""
}
if ($RequireSignature) {
    $binPath += " --require-signature"
}
& sc.exe create $ServiceName binPath= $binPath start= auto obj= LocalSystem
if ($LASTEXITCODE -ne 0) { throw "sc.exe create failed" }
& sc.exe description $ServiceName "Limina privileged input service (ordinary interactive desktop only)"
if ($LASTEXITCODE -ne 0) { throw "sc.exe description failed" }
$logFile = Join-Path $dataRoot "node.log"
try {
    Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\$ServiceName" `
        -Name Environment -Value @("LIMINA_LOG_FILE=$logFile") -Type MultiString -ErrorAction Stop
} catch {
    Write-Warning "could not set service log file: $($_.Exception.Message)"
}
& sc.exe failure $ServiceName reset= 86400 actions= restart/5000/restart/5000/none/0
if ($LASTEXITCODE -ne 0) { throw "sc.exe failure policy failed" }
& sc.exe start $ServiceName
if ($LASTEXITCODE -ne 0) { throw "sc.exe start failed" }
Write-Output "installed and started service $ServiceName"
Write-Output "config: $configDir"
Write-Output "runtime: $runtimeDir"
Write-Output "log: $logFile"
Write-Output "helper: $resolvedHelper"
Write-Output "UAC, secure desktop, and lock-screen injection are intentionally not supported."
