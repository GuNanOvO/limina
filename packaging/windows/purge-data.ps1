param(
    [Parameter(Mandatory = $true)][string]$DataRoot,
    [switch]$ConfirmPurge,
    [switch]$AllowCustomRoot
)

$ErrorActionPreference = "Stop"

function Assert-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    if ($identity.User.Value -eq "S-1-5-18") {
        return
    }
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "Run this script from an elevated PowerShell."
    }
}

function Get-DefaultDataRoot {
    Join-Path $env:ProgramData "Limina"
}

function Assert-NotReparsePoint([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if (-not $item) { return }
    if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "refusing to purge through a reparse point: $Path"
    }
}

function Assert-NoReparseAncestors([string]$Path) {
    $current = $Path
    while ($current) {
        Assert-NotReparsePoint $current
        $next = Split-Path -Parent $current
        if (-not $next -or $next -eq $current) { break }
        $current = $next
    }
}

function Grant-LiminaControl([string]$Path) {
    # The running service hardens data files to owner SYSTEM + SYSTEM only;
    # an elevated Administrator cannot even open their DACL. takeown transfers
    # ownership to Administrators, then the explicit ACE makes deletion
    # possible. This never follows a reparse point because the caller handles
    # links before reaching here.
    $takeown = Join-Path $env:SystemRoot "System32\takeown.exe"
    $icacls = Join-Path $env:SystemRoot "System32\icacls.exe"
    & $takeown /f $Path /a | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "could not take ownership of $Path"
    }
    & $icacls $Path /grant "*S-1-5-32-544:(F)" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "could not grant Administrators control of $Path"
    }
}

function Remove-LiminaEntry([System.IO.FileSystemInfo]$Entry) {
    if (($Entry.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        # Delete the link itself. Directory.Delete(false) on a junction/symlink
        # never descends into the target.
        if ($Entry.PSIsContainer) {
            [System.IO.Directory]::Delete($Entry.FullName, $false)
        } else {
            [System.IO.File]::Delete($Entry.FullName)
        }
        return
    }
    Grant-LiminaControl $Entry.FullName
    if ($Entry.PSIsContainer) {
        foreach ($child in @(Get-ChildItem -LiteralPath $Entry.FullName -Force)) {
            Remove-LiminaEntry $child
        }
        if (($Entry.Attributes -band [System.IO.FileAttributes]::ReadOnly) -ne 0) {
            $Entry.Attributes = $Entry.Attributes -bxor [System.IO.FileAttributes]::ReadOnly
        }
        [System.IO.Directory]::Delete($Entry.FullName, $false)
    } else {
        if (($Entry.Attributes -band [System.IO.FileAttributes]::ReadOnly) -ne 0) {
            $Entry.Attributes = $Entry.Attributes -bxor [System.IO.FileAttributes]::ReadOnly
        }
        [System.IO.File]::Delete($Entry.FullName)
    }
}

Assert-Administrator
if (-not $ConfirmPurge) {
    throw "Pass -ConfirmPurge to remove local configuration and pairing data."
}

if ([string]::IsNullOrWhiteSpace($DataRoot)) {
    $DataRoot = Get-DefaultDataRoot
}
$resolved = [System.IO.Path]::GetFullPath($DataRoot)
if ((Split-Path -Leaf $resolved) -ne "Limina") {
    throw "-DataRoot must end with a dedicated Limina directory: $DataRoot"
}
$defaultRoot = [System.IO.Path]::GetFullPath((Get-DefaultDataRoot))
if (-not $AllowCustomRoot -and
    -not [string]::Equals($resolved.TrimEnd([char[]]@('\')), $defaultRoot.TrimEnd([char[]]@('\')),
        [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "-DataRoot is not the default ProgramData path; pass -AllowCustomRoot for a test tree."
}

$parent = Split-Path -Parent $resolved
if ($parent) {
    Assert-NoReparseAncestors $parent
}
Assert-NotReparsePoint $resolved

if (-not (Test-Path -LiteralPath $resolved)) {
    Write-Output "no Limina data directory at $resolved"
    return
}
$rootItem = Get-Item -LiteralPath $resolved -Force
if (-not $rootItem.PSIsContainer) {
    throw "Limina data path is not a directory: $resolved"
}
if (($rootItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
    throw "refusing to purge a reparse-point data root: $resolved"
}

# Preflight the entries this process can see before deleting anything. A
# standard user can plant links before the service hardens the tree; they are
# removed as links, never followed.
foreach ($child in @(Get-ChildItem -LiteralPath $resolved -Force)) {
    $null = $child.Attributes
}

# The service may have hardened the root and its files to SYSTEM-only. Take
# ownership of the root itself first; child entries are handled individually
# so no recursive tool can follow a junction.
Grant-LiminaControl $resolved

foreach ($child in @(Get-ChildItem -LiteralPath $resolved -Force)) {
    Remove-LiminaEntry $child
}
[System.IO.Directory]::Delete($resolved, $false)

if (Test-Path -LiteralPath $resolved) {
    throw "Limina data directory still exists after purge: $resolved"
}
Write-Output "removed Limina configuration and pairing data: $resolved"
