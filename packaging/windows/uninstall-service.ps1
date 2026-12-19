param(
    [string]$ServiceName = "LiminaNode",
    [switch]$PurgeData,
    [string]$DataRoot = ""
)

$ErrorActionPreference = "Stop"

function Assert-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "Run this script from an elevated PowerShell."
    }
}

function Invoke-PurgeData {
    if ($DataRoot -eq "") {
        $DataRoot = Join-Path $env:ProgramData "Limina"
        $allowCustom = $false
    } else {
        $allowCustom = $true
    }
    $purge = Join-Path $PSScriptRoot "purge-data.ps1"
    if (-not (Test-Path -LiteralPath $purge -PathType Leaf)) {
        throw "purge helper not found: $purge"
    }
    $arguments = @{ DataRoot = $DataRoot; ConfirmPurge = $true }
    if ($allowCustom) { $arguments.AllowCustomRoot = $true }
    & $purge @arguments
}

function Wait-ServiceState([string]$Name, [string]$Desired, [int]$Seconds) {
    for ($i = 0; $i -lt ($Seconds * 2); $i++) {
        $service = Get-Service -Name $Name -ErrorAction SilentlyContinue
        if ($Desired -eq "Absent") {
            if (-not $service) { return $true }
        } elseif ($service -and $service.Status -eq $Desired) {
            return $true
        }
        Start-Sleep -Milliseconds 500
    }
    return $false
}

Assert-Administrator

if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
    & sc.exe stop $ServiceName | Out-Null
    if (-not (Wait-ServiceState $ServiceName "Stopped" 60)) {
        throw "service did not reach Stopped: $ServiceName"
    }
    if ($PurgeData) {
        Invoke-PurgeData
    }
    # The SCM keeps the service key until every handle is released, so wait
    # for the delete to actually take effect before reporting success.
    & sc.exe delete $ServiceName | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "sc.exe delete failed: $ServiceName" }
    if (-not (Wait-ServiceState $ServiceName "Absent" 60)) {
        throw "service is still marked for deletion: $ServiceName"
    }
    Write-Output "removed service $ServiceName"
} else {
    Write-Output "service does not exist: $ServiceName"
    if ($PurgeData) {
        Invoke-PurgeData
    }
}

try {
    $rules = @()
    $rules += @(Get-NetFirewallRule -Group "Limina" -ErrorAction SilentlyContinue)
    $rules += @(Get-NetFirewallRule -DisplayName "Limina *" -ErrorAction SilentlyContinue)
    $rules = @($rules | Sort-Object -Property Name -Unique)
} catch {
    $rules = @()
}
if ($rules.Count -gt 0) {
    $rules | Remove-NetFirewallRule
    Write-Output "removed $($rules.Count) Limina firewall rule(s)"
} else {
    Write-Output "no Limina firewall rules to remove"
}
