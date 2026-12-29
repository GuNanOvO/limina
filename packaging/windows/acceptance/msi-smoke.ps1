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

function Assert-LiminaFirewallRules {
    $rules = Get-LiminaRuleSummary
    foreach ($port in @('29381', '29382', '29383', '5353')) {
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
        $profiles = @($matching | ForEach-Object { $_.Profile } | Sort-Object -Unique)
        if ($profiles.Count -ne 2 -or $profiles -notcontains 'Domain' -or $profiles -notcontains 'Private') {
            throw "expected Domain and Private firewall rules for port $port, got $($profiles -join ', ')"
        }
    }

    $programRules = @(Get-LiminaRules | Where-Object {
        $app = $_ | Get-NetFirewallApplicationFilter
        $app.Program -like '*limina-node.exe'
    })
    if ($programRules.Count -ne 2) {
        throw "expected Domain+Private limina-node.exe firewall rules for fallback ports, got $($programRules.Count)"
    }
    foreach ($rule in $programRules) {
        if ($rule.Enabled -ne 'True') { throw "program firewall rule disabled: $($rule.Name)" }
        if ($rule.Direction -ne 'Inbound') { throw "program firewall rule not inbound: $($rule.Name)" }
        if ($rule.Action -ne 'Allow') { throw "program firewall rule not allow: $($rule.Name)" }
        if ($rule.Profile -match 'Public') { throw "program firewall rule opens Public profile: $($rule.Name)" }
    }
    $programProfiles = @($programRules | ForEach-Object { $_.Profile.ToString() } | Sort-Object -Unique)
    if ($programProfiles.Count -ne 2 -or $programProfiles -notcontains 'Domain' -or $programProfiles -notcontains 'Private') {
        throw "expected Domain and Private firewall rules for limina-node.exe, got $($programProfiles -join ', ')"
    }
}

function Assert-ServiceAcl {
    $output = (& sc.exe sdshow LiminaNode 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0) {
        throw "sc.exe sdshow LiminaNode failed: $output"
    }
    if ($output -notmatch ';;;SY\)' -or $output -notmatch ';;;BA\)') {
        throw "LiminaNode ACL is missing SYSTEM or Administrators: $output"
    }
    $match = [regex]::Match($output, '\(A;;([^;]*);;;S-1-2-1\)')
    if (-not $match.Success) {
        throw "LiminaNode ACL is missing the Console Logon ACE: $output"
    }
    $rights = $match.Groups[1].Value
    foreach ($right in @('CC', 'LC', 'SW', 'RP', 'WP', 'LO', 'CR', 'RC')) {
        if ($rights -notmatch $right) {
            throw "LiminaNode Console Logon ACE is missing $right`: $rights"
        }
    }
    foreach ($forbidden in @('DC', 'WD', 'WO', 'SD')) {
        if ($rights -match $forbidden) {
            throw "LiminaNode Console Logon ACE grants forbidden $forbidden`: $rights"
        }
    }
}

function Get-MsiProductVersion([string]$Path) {
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $database = $installer.OpenDatabase($Path, 0)
    $view = $database.OpenView("SELECT Value FROM Property WHERE Property = 'ProductVersion'")
    $null = $view.Execute()
    try {
        $record = $view.Fetch()
        if (-not $record) { throw "MSI ProductVersion property missing: $Path" }
        $record.StringData(1)
    } finally {
        $null = $view.Close()
    }
}

function Assert-InstalledBinaryVersions([string]$Directory, [string]$ProductVersion) {
    $versions = @()
    foreach ($name in @('limina-node.exe', 'limina-helper.exe', 'limina-agent.exe', 'limina.exe')) {
        $path = Join-Path $Directory $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "installed binary missing: $path"
        }
        $fileVersion = (Get-Item -LiteralPath $path).VersionInfo.FileVersion
        if (-not $fileVersion) {
            throw "installed binary has no FileVersion resource: $path"
        }
        if (-not ($fileVersion -eq $ProductVersion -or $fileVersion.StartsWith("${ProductVersion}."))) {
            throw "installed $name FileVersion $fileVersion does not match MSI ProductVersion $ProductVersion"
        }
        $versions += $fileVersion
    }
    if (@($versions | Sort-Object -Unique).Count -ne 1) {
        $detail = ($versions -join ', ')
        throw "installed binaries report inconsistent FileVersion: $detail"
    }
}

Assert-Administrator
$resolved = (Resolve-Path -LiteralPath $MsiPath).Path
if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
    throw "MSI not found: $MsiPath"
}
$productVersion = Get-MsiProductVersion $resolved
$closeTimeoutSeconds = [Math]::Min($TimeoutSeconds, 15)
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
$upgradeLog = Join-Path $work 'upgrade.log'
$uninstallLog = Join-Path $work 'uninstall.log'
$installDir = Join-Path $env:ProgramFiles 'Limina'
$dataRoot = Join-Path $env:ProgramData 'Limina'
$oldAgent = $null

function Get-InstalledAgentProcesses([string]$Directory) {
    @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object {
        $_.Name -eq 'limina-agent.exe' -and $_.ExecutablePath -and
        $_.ExecutablePath.StartsWith($Directory, [System.StringComparison]::OrdinalIgnoreCase)
    })
}

function Get-InstalledTrayAgentProcesses([string]$Directory) {
    @(Get-InstalledAgentProcesses $Directory | Where-Object {
        $_.CommandLine -notmatch '(^|\s)--clipboard-worker(\s|$)'
    })
}

try {
    Invoke-Msiexec @('/i', $resolved) $installLog
    Wait-Until { (Get-Service -Name LiminaNode -ErrorAction SilentlyContinue).Status -eq 'Running' } $TimeoutSeconds 'LiminaNode service Running'

    foreach ($name in @('limina-node.exe', 'limina-helper.exe', 'limina-agent.exe', 'limina.exe')) {
        $path = Join-Path $installDir $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "installed binary missing: $path"
        }
    }
    Assert-InstalledBinaryVersions $installDir $productVersion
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
    Assert-ServiceAcl
    Assert-LiminaFirewallRules

    # Exercise the same-version major upgrade path with an already-running
    # agent, matching the production updater hand-off. A headless CI runner has
    # no Explorer tray host, so the agent exits cleanly there; still exercise
    # the same-version MSI upgrade, but skip only the live-agent hand-off.
    $agentPath = Join-Path $installDir 'limina-agent.exe'
    $oldAgentPid = $null
    # GitHub-hosted Windows runners set CI and do not provide a desktop tray
    # host for the GUI agent; keep this check for interactive local runs.
    $exerciseAgent = $env:CI -ne 'true' -and [bool](Get-Process -Name explorer -ErrorAction SilentlyContinue)
    if ($exerciseAgent) {
        $oldAgent = Start-Process -FilePath $agentPath -ArgumentList @('--minimized') -PassThru
        Start-Sleep -Seconds 2
        if ($oldAgent.HasExited) {
            throw "pre-started limina-agent.exe exited before upgrade (exit code $($oldAgent.ExitCode))"
        }
        $oldAgentPid = $oldAgent.Id
        $oldAgentInfo = Get-CimInstance Win32_Process -Filter "ProcessId=$oldAgentPid" -ErrorAction SilentlyContinue
        if (-not $oldAgentInfo -or $oldAgentInfo.ExecutablePath -ne $agentPath) {
            throw "pre-started limina-agent.exe was not running from $agentPath"
        }
    } else {
        Write-Output "Non-interactive runner: skipping pre-started limina-agent.exe hand-off check"
    }

    Invoke-Msiexec @('/i', $resolved) $upgradeLog
    if ($oldAgentPid) {
        Wait-Until { -not (Get-Process -Id $oldAgentPid -ErrorAction SilentlyContinue) } $closeTimeoutSeconds 'old limina-agent.exe close during same-version upgrade'
    }
    Wait-Until { (Get-Service -Name LiminaNode -ErrorAction SilentlyContinue).Status -eq 'Running' } $TimeoutSeconds 'LiminaNode service Running after same-version upgrade'
    Assert-ServiceAcl
    Assert-LiminaFirewallRules
    $remainingAgents = Get-InstalledTrayAgentProcesses $installDir
    if ($remainingAgents.Count -gt 0) {
        $detail = ($remainingAgents | ForEach-Object { "$($_.ProcessId):$($_.ExecutablePath)" }) -join ', '
        throw "limina-agent.exe still running after same-version upgrade: $detail"
    }
    foreach ($name in @('limina-node.exe', 'limina-helper.exe', 'limina-agent.exe', 'limina.exe')) {
        $path = Join-Path $installDir $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "installed binary missing after same-version upgrade: $path"
        }
    }
    Assert-InstalledBinaryVersions $installDir $productVersion
    if ($oldAgentPid) {
        Write-Output "MSI same-version upgrade closed old agent PID $oldAgentPid"
    } else {
        Write-Output "MSI same-version upgrade PASS without a live tray host"
    }

    if ($KeepInstalled) {
        Write-Output "MSI install/upgrade smoke PASS (kept installed): $resolved"
        return
    }

    Invoke-Msiexec @('/x', $resolved) $uninstallLog
    Wait-Until { -not (Get-Service -Name LiminaNode -ErrorAction SilentlyContinue) } $TimeoutSeconds 'LiminaNode service removal'
    Wait-Until { (Get-LiminaRules).Count -eq 0 } $TimeoutSeconds 'Limina firewall rule removal'
    Wait-Until { (Get-InstalledAgentProcesses $installDir).Count -eq 0 } $TimeoutSeconds 'installed agent process cleanup'
    foreach ($name in @('limina-node.exe', 'limina-helper.exe', 'limina-agent.exe', 'limina.exe')) {
        Wait-Until { -not (Test-Path -LiteralPath (Join-Path $installDir $name)) } $TimeoutSeconds "removal of $name"
    }
    Write-Output "MSI install/upgrade/uninstall smoke PASS: $resolved"
} finally {
    if ($oldAgent -and -not $oldAgent.HasExited) {
        Stop-Process -Id $oldAgent.Id -Force -ErrorAction SilentlyContinue
    }
    if (-not $KeepInstalled) {
        Get-InstalledAgentProcesses $installDir | ForEach-Object {
            Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
        }
        $leftover = Get-Service -Name LiminaNode -ErrorAction SilentlyContinue
        if ($leftover) {
            Stop-Service -Name LiminaNode -Force -ErrorAction SilentlyContinue
            sc.exe delete LiminaNode 2>$null | Out-Null
        }
        Get-NetFirewallRule -DisplayName 'Limina *' -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue
    }
}
