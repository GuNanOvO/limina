param([string]$ServiceName = "LiminaNode")

$ErrorActionPreference = "Stop"
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Run this script from an elevated PowerShell."
}
if (-not (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)) {
    Write-Output "service does not exist: $ServiceName"
    exit 0
}
& sc.exe stop $ServiceName
# A stopped service can still be in STOP_PENDING briefly; deleting is safe and
# removes it once control returns.
& sc.exe delete $ServiceName
if ($LASTEXITCODE -ne 0) { throw "sc.exe delete failed" }
Write-Output "removed service $ServiceName"
