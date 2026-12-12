param([string]$ServiceName = "LiminaNode")

$ErrorActionPreference = "Stop"
$service = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if (-not $service) {
    Write-Output "service: not installed ($ServiceName)"
    exit 0
}
Write-Output "service: $($service.Status)"
& sc.exe qc $ServiceName
Write-Output "control pipe: \\.\pipe\limina-control"
Write-Output "helper pipe:  \\.\pipe\limina-helper-<session>"
