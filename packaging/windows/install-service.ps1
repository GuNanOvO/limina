param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [string]$ServiceName = "LiminaNode",
    [string]$Helper = "",
    [string]$Agent = "",
    [string]$Cli = "",
    [string]$DataRoot = "",
    [bool]$RequireSignature = $true,
    [switch]$NoClipboard,
    [switch]$Upgrade
)

$ErrorActionPreference = "Stop"

function Assert-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "Run this script from an elevated PowerShell (one UAC prompt is required to install the service)."
    }
}

function Resolve-Binary([string]$Path, [string]$Label) {
    if (-not (Test-Path $Path -PathType Leaf)) {
        throw "$Label binary not found: $Path"
    }
    return (Resolve-Path $Path).Path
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

function Assert-NotReparsePoint([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -LiteralPath $Path -Force
    if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "refusing to change ownership/DACL through a reparse point: $Path"
    }
}

function Protect-LiminaDirectory([string]$Path) {
    Assert-NotReparsePoint $Path
    New-Item -ItemType Directory -Force -Path $Path | Out-Null
    $icacls = Join-Path $env:SystemRoot "System32\icacls.exe"
    $takeown = Join-Path $env:SystemRoot "System32\takeown.exe"
    # Take ownership first: a standard user can pre-create the ProgramData
    # tree and retain access through ownership even after /inheritance:r.
    & $icacls $Path /setowner "*S-1-5-18" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "could not take ownership of $Path"
    }
    $system = [System.Security.Principal.SecurityIdentifier]::new("S-1-5-18")
    $admins = [System.Security.Principal.SecurityIdentifier]::new("S-1-5-32-544")
    $inherit = [System.Security.AccessControl.InheritanceFlags]"ContainerInherit,ObjectInherit"
    $propagate = [System.Security.AccessControl.PropagationFlags]::None
    $allow = [System.Security.AccessControl.AccessControlType]::Allow
    $acl = New-Object System.Security.AccessControl.DirectorySecurity
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($sid in @($system, $admins)) {
        $rule = [System.Security.AccessControl.FileSystemAccessRule]::new(
            $sid, [System.Security.AccessControl.FileSystemRights]::FullControl, $inherit, $propagate, $allow)
        $acl.AddAccessRule($rule)
    }
    Set-Acl -Path $Path -AclObject $acl
    # Existing pre-created files must be re-owned and reset too; adding a
    # directory ACE alone would leave their old DACLs in place.
    foreach ($file in @(Get-ChildItem -LiteralPath $Path -Force -File -ErrorAction SilentlyContinue)) {
        Assert-NotReparsePoint $file.FullName
        # Private files are SYSTEM-only after the service hardens them, so an
        # Administrator cannot open their DACL. takeown /a transfers ownership
        # to Administrators (a trusted SID) without weakening the file to
        # Users; the DACL reset below then grants only SYSTEM and
        # Administrators. The running service re-hardens data files.
        & $takeown /f $file.FullName /a | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "could not take ownership of $($file.FullName)" }
        $fileAcl = New-Object System.Security.AccessControl.FileSecurity
        $fileAcl.SetAccessRuleProtection($true, $false)
        foreach ($sid in @($system, $admins)) {
            $rule = [System.Security.AccessControl.FileSystemAccessRule]::new(
                $sid, [System.Security.AccessControl.FileSystemRights]::FullControl,
                [System.Security.AccessControl.InheritanceFlags]::None,
                [System.Security.AccessControl.PropagationFlags]::None, $allow)
            $fileAcl.AddAccessRule($rule)
        }
        Set-Acl -Path $file.FullName -AclObject $fileAcl
    }
}

function Set-LiminaFirewallRules([string]$NodePath) {
    Get-NetFirewallRule -Group "Limina" -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    Get-NetFirewallRule -DisplayName "Limina *" -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    $rules = @(
        @{ Description = "Limina QUIC mesh"; Protocol = "UDP"; Port = 29381 },
        @{ Description = "Limina pairing"; Protocol = "TCP"; Port = 29382 },
        @{ Description = "Limina discovery"; Protocol = "UDP"; Port = 29383 },
        @{ Description = "Limina mDNS discovery"; Protocol = "UDP"; Port = 5353 }
    )
    foreach ($rule in $rules) {
        # Domain and Private only: the Public profile is never opened.
        New-NetFirewallRule -DisplayName "$($rule.Description) ($($rule.Protocol) $($rule.Port))" `
            -Group "Limina" -Direction Inbound -Action Allow -Protocol $rule.Protocol `
            -LocalPort $rule.Port -Profile Domain,Private -Enabled True | Out-Null
    }
    # Program-path rule keeps fallback QUIC ports 29384..=29390 reachable.
    if ($NodePath -and (Test-Path -LiteralPath $NodePath)) {
        New-NetFirewallRule -DisplayName "Limina node (limina-node.exe, mesh/fallback)" `
            -Group "Limina" -Direction Inbound -Action Allow -Program $NodePath `
            -Profile Domain,Private -Enabled True | Out-Null
    }
}

Assert-Administrator

$resolved = Resolve-Binary $Binary "node"
if ($Helper -eq "") { $Helper = Join-Path (Split-Path $resolved) "limina-helper.exe" }
if ($Agent -eq "") { $Agent = Join-Path (Split-Path $resolved) "limina-agent.exe" }
if ($Cli -eq "") { $Cli = Join-Path (Split-Path $resolved) "limina.exe" }
$resolvedHelper = Resolve-Binary $Helper "helper"
$resolvedAgent = Resolve-Binary $Agent "agent"
$resolvedCli = Resolve-Binary $Cli "cli"

# All four binaries come from one build; mismatched versions would put the
# service and its per-session helper out of protocol sync.
$binaries = @{
    "limina-node.exe" = $resolved
    "limina-helper.exe" = $resolvedHelper
    "limina-agent.exe" = $resolvedAgent
    "limina.exe" = $resolvedCli
}
$versions = @()
foreach ($entry in $binaries.GetEnumerator()) {
    $version = (Get-Item $entry.Value).VersionInfo.FileVersion
    if (-not $version) { throw "$($entry.Key) has no FileVersion resource: $($entry.Value)" }
    $versions += $version
}
$distinct = @($versions | Sort-Object -Unique)
if ($distinct.Count -ne 1) {
    $detail = ($binaries.GetEnumerator() | ForEach-Object { "$($_.Key)=$((Get-Item $_.Value).VersionInfo.FileVersion)" }) -join ", "
    throw "binary version mismatch: $detail"
}

if ($RequireSignature) {
    foreach ($entry in $binaries.GetEnumerator()) {
        $signature = Get-AuthenticodeSignature -FilePath $entry.Value
        if ($signature.Status -ne "Valid") {
            throw "Authenticode signature is not valid for $($entry.Value) ($($signature.Status)); use -RequireSignature:`$false only for local development"
        }
    }
} else {
    Write-Warning "Signature verification is disabled; do not deploy this service outside local development."
}

$serviceExisted = [bool](Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)
if ($serviceExisted) {
    if (-not $Upgrade) {
        throw "service already exists: $ServiceName; use -Upgrade for a controlled reinstall"
    }
    & sc.exe stop $ServiceName | Out-Null
    if (-not (Wait-ServiceState $ServiceName "Stopped" 30)) {
        throw "service did not stop before upgrade: $ServiceName"
    }
    & sc.exe delete $ServiceName | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "could not remove the existing service for upgrade" }
    if (-not (Wait-ServiceState $ServiceName "Absent" 30)) {
        throw "service is still marked for deletion: $ServiceName"
    }
}

if ($DataRoot -eq "") { $DataRoot = Join-Path $env:ProgramData "Limina" }
if ((Split-Path -Leaf $DataRoot) -ne "Limina") {
    throw "-DataRoot must end with a dedicated `Limina` directory: $DataRoot"
}
if (-not $serviceExisted -and (Test-Path -LiteralPath $DataRoot)) {
    Assert-NotReparsePoint $DataRoot
    $ownerSid = (Get-Acl -LiteralPath $DataRoot).GetOwner(
        [System.Security.Principal.SecurityIdentifier]).Value
    if ($ownerSid -notin @("S-1-5-18", "S-1-5-32-544")) {
        # A fresh install must not adopt a standard user's pre-created tree;
        # deleting it also removes any planted identity/TLS/peer files.
        Remove-Item -LiteralPath $DataRoot -Recurse -Force
    }
}
$configDir = Join-Path $DataRoot "config"
$runtimeDir = Join-Path $DataRoot "runtime"
Protect-LiminaDirectory $DataRoot
Protect-LiminaDirectory $configDir
Protect-LiminaDirectory $runtimeDir

# Quote every path explicitly and write ImagePath directly. Passing this
# through sc.exe or letting New-Service build the command line is where spaces
# and escaped backslashes go wrong.
$imagePath = '"{0}" --service --discovery --config-dir "{1}" --runtime-dir "{2}"' -f `
    $resolved, $configDir, $runtimeDir
$defaultHelper = Join-Path (Split-Path $resolved) "limina-helper.exe"
if ($resolvedHelper -ne $defaultHelper) {
    $imagePath += (' --helper-exe "{0}"' -f $resolvedHelper)
}
if ($RequireSignature) {
    $imagePath += " --require-signature"
}
if ($NoClipboard) {
    $imagePath += " --no-clipboard"
}

New-Service -Name $ServiceName -BinaryPathName $imagePath -DisplayName "Limina Node" `
    -StartupType Automatic | Out-Null
$serviceKey = "HKLM:\SYSTEM\CurrentControlSet\Services\$ServiceName"
New-ItemProperty -Path $serviceKey -Name ImagePath -PropertyType ExpandString -Value $imagePath -Force | Out-Null
$logFile = Join-Path $DataRoot "node.log"
New-ItemProperty -Path $serviceKey -Name Environment -PropertyType MultiString `
    -Value @("LIMINA_LOG_FILE=$logFile") -Force | Out-Null

& sc.exe failure $ServiceName reset= 86400 actions= restart/5000/restart/5000/restart/5000 | Out-Null
if ($LASTEXITCODE -ne 0) { throw "could not configure the service restart policy" }
& sc.exe description $ServiceName "Limina input service (opt-in lock/UAC secure-desktop input)" | Out-Null
if ($LASTEXITCODE -ne 0) { throw "could not set the service description" }

# Keep in sync with PermissionEx in limina.wxs. Only members of Console Logon
# (the local physical console, not RDP) may query, start, and stop this
# service; SYSTEM and Administrators retain full control. IU/AU would also
# cover remote interactive logons and is deliberately not granted.
$serviceSddl = 'D:(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPWPLOCRRC;;;S-1-2-1)'
& sc.exe sdset $ServiceName $serviceSddl | Out-Null
if ($LASTEXITCODE -ne 0) { throw "could not set the service security descriptor" }

Set-LiminaFirewallRules $resolved

Start-Service -Name $ServiceName
if (-not (Wait-ServiceState $ServiceName "Running" 30)) {
    throw "service $ServiceName did not reach Running; inspect: sc.exe queryex $ServiceName"
}

Write-Output "installed and started service $ServiceName"
Write-Output "image:   $imagePath"
Write-Output "config:  $configDir"
Write-Output "runtime: $runtimeDir"
Write-Output "log:     $logFile"
Write-Output "firewall: inbound UDP 29381, TCP 29382, UDP 29383, UDP 5353 plus limina-node.exe fallback rule on Domain + Private only"
Write-Output "service ACL: console users may query/start/stop; SYSTEM and Administrators retain full control"
Write-Output "clipboard: $(if ($NoClipboard) { 'disabled (-NoClipboard)' } else { 'enabled (default)' })"
Write-Output "lock-screen/UAC input: opt-in via 'limina admin-windows on' and 'limina remote-unlock on' (installed service only)"
