param(
    [Parameter(Mandatory = $true)][string]$MsiPath,
    [int]$TimeoutSeconds = 60,
    [switch]$KeepInstalled
)

$ErrorActionPreference = 'Stop'

function Assert-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'MSI smoke test requires an elevated PowerShell.'
    }
}

function Wait-Until([scriptblock]$Condition, [int]$Seconds, [string]$Description) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    do {
        if (& $Condition) { return }
        Start-Sleep -Milliseconds 500
    } while ((Get-Date) -lt $deadline)
    throw "timed out waiting for $Description"
}

function ConvertTo-NativeArgument([string]$Value) {
    if ($Value -notmatch '[\s"]') { return $Value }
    $escaped = $Value -replace '(\\*)"', '$1$1\"'
    $escaped = $escaped -replace '(\\+)$', '$1$1'
    return '"' + $escaped + '"'
}

function Invoke-Msiexec([string[]]$Arguments, [string]$LogPath) {
    $allArgs = $Arguments + @('/qn', '/norestart', '/L*v', $LogPath)
    $argumentLine = ($allArgs | ForEach-Object { ConvertTo-NativeArgument $_ }) -join ' '
    $process = Start-Process -FilePath 'msiexec.exe' -ArgumentList $argumentLine -Wait -PassThru
    if ($process.ExitCode -notin @(0, 3010)) {
        $tail = if (Test-Path $LogPath) {
            (Get-Content -LiteralPath $LogPath -Tail 40 -ErrorAction SilentlyContinue | Out-String)
        } else {
            'no MSI log produced'
        }
        throw "msiexec $($Arguments -join ' ') failed with exit code $($process.ExitCode): $tail"
    }
}

function Get-LiminaRules {
    @(Get-NetFirewallRule -DisplayName 'Limina *' -ErrorAction SilentlyContinue)
}

function Get-LiminaRuleSummary {
    $items = foreach ($rule in Get-LiminaRules) {
        $port = $rule | Get-NetFirewallPortFilter
        [pscustomobject]@{
            Name = $rule.DisplayName
            Profile = $rule.Profile.ToString()
            Enabled = $rule.Enabled.ToString()
            Direction = $rule.Direction.ToString()
            Action = $rule.Action.ToString()
            Protocol = $port.Protocol
            Port = $port.LocalPort
        }
    }
    @($items)
}

Assert-Administrator
$resolved = (Resolve-Path -LiteralPath $MsiPath).Path
if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
    throw "MSI not found: $MsiPath"
}
if (Get-Service -Name LiminaNode -ErrorAction SilentlyContinue) {
    throw 'LiminaNode service already exists; run this smoke test on a clean Windows runner.'
}
$existingRules = Get-LiminaRules
if ($existingRules.Count -gt 0) {
    throw "pre-existing Limina firewall rules found ($($existingRules.Count)); run this smoke test on a clean Windows runner."
}

$work = Join-Path $env:TEMP "limina-msi-smoke-$PID"
New-Item -ItemType Directory -Force -Path $work | Out-Null
$installLog = Join-Path $work 'install.log'
$uninstallLog = Join-Path $work 'uninstall.log'
$installDir = Join-Path $env:ProgramFiles 'Limina'
$dataRoot = Join-Path $env:ProgramData 'Limina'

try {
    Invoke-Msiexec @('/i', $resolved) $installLog
    Wait-Until { (Get-Service -Name LiminaNode -ErrorAction SilentlyContinue).Status -eq 'Running' } $TimeoutSeconds 'LiminaNode service Running'

    foreach ($name in @('limina-node.exe', 'limina-helper.exe', 'limina-agent.exe', 'limina.exe')) {
        $path = Join-Path $installDir $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "installed binary missing: $path"
        }
    }
    if (-not (Test-Path -LiteralPath (Join-Path $dataRoot 'config') -PathType Container)) {
        throw "config directory missing: $dataRoot\config"
    }
    if (-not (Test-Path -LiteralPath (Join-Path $dataRoot 'runtime') -PathType Container)) {
        throw "runtime directory missing: $dataRoot\runtime"
    }

    $service = Get-CimInstance Win32_Service -Filter "Name='LiminaNode'"
    if (-not $service) { throw 'LiminaNode service missing from WMI' }
    if ($service.StartMode -ne 'Auto') { throw "LiminaNode StartMode is $($service.StartMode), expected Auto" }
    foreach ($token in @('--service', '--discovery', '--config-dir', '--runtime-dir')) {
        if ($service.PathName -notlike "*$token*") {
            throw "service ImagePath missing $token`: $($service.PathName)"
        }
    }

    $rules = Get-LiminaRuleSummary
    foreach ($port in @('7381', '7382', '7383', '7384')) {
        $matching = @($rules | Where-Object { $_.Port -eq $port })
        if ($matching.Count -ne 2) {
            throw "expected 2 firewall rules for port $port, got $($matching.Count)"
        }
        foreach ($rule in $matching) {
            if ($rule.Enabled -ne 'True') { throw "firewall rule disabled: $($rule.Name)" }
            if ($rule.Direction -ne 'Inbound') { throw "firewall rule not inbound: $($rule.Name)" }
            if ($rule.Action -ne 'Allow') { throw "firewall rule not allow: $($rule.Name)" }
            if ($rule.Profile -match 'Public') { throw "firewall rule opens Public profile: $($rule.Name)" }
        }
    }

    if ($KeepInstalled) {
        Write-Output "MSI install smoke PASS (kept installed): $resolved"
        return
    }

    Invoke-Msiexec @('/x', $resolved) $uninstallLog
    Wait-Until { -not (Get-Service -Name LiminaNode -ErrorAction SilentlyContinue) } $TimeoutSeconds 'LiminaNode service removal'
    Wait-Until { (Get-LiminaRules).Count -eq 0 } $TimeoutSeconds 'Limina firewall rule removal'
    Wait-Until { -not (Test-Path -LiteralPath (Join-Path $installDir 'limina-node.exe')) } $TimeoutSeconds 'installed binary removal'
    Write-Output "MSI install/uninstall smoke PASS: $resolved"
} finally {
    if (-not $KeepInstalled) {
        $leftover = Get-Service -Name LiminaNode -ErrorAction SilentlyContinue
        if ($leftover) {
            Stop-Service -Name LiminaNode -Force -ErrorAction SilentlyContinue
            sc.exe delete LiminaNode 2>$null | Out-Null
        }
        Get-NetFirewallRule -DisplayName 'Limina *' -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue
    }
}
