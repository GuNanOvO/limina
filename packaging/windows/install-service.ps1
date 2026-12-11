param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [string]$ServiceName = "LiminaNode"
)

$ErrorActionPreference = "Stop"
$resolved = (Resolve-Path $Binary).Path
if (-not (Test-Path $resolved -PathType Leaf)) {
    throw "binary not found: $Binary"
}
if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
    throw "service already exists: $ServiceName"
}
& sc.exe create $ServiceName binPath= "`"$resolved`" --service" start= auto
if ($LASTEXITCODE -ne 0) { throw "sc.exe create failed" }
& sc.exe description $ServiceName "Limina privileged input service"
Write-Output "installed service $ServiceName"
