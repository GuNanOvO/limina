param([string]$ServiceName = "LiminaNode")

$ErrorActionPreference = "Stop"

function Get-LiminaPipeName {
    param([string]$Prefix)
    try {
        return @([System.IO.Directory]::GetFiles('\\.\pipe\') |
            Where-Object { [System.IO.Path]::GetFileName($_) -like "$Prefix" })
    } catch {
        return @()
    }
}

function Test-ControlPipe {
    param([string]$Name)
    $client = $null
    try {
        $client = [System.IO.Pipes.NamedPipeClientStream]::new(
            '.', $Name,
            [System.IO.Pipes.PipeDirection]::InOut,
            [System.IO.Pipes.PipeOptions]::None)
        $client.Connect(300)
        return $true
    } catch {
        return $false
    } finally {
        if ($client) { $client.Dispose() }
    }
}

$service = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if (-not $service) {
    Write-Output "service: not installed ($ServiceName)"
} else {
    Write-Output "service: $($service.Status)"
    $key = "HKLM:\SYSTEM\CurrentControlSet\Services\$ServiceName"
    $imagePath = (Get-ItemProperty -Path $key -Name ImagePath -ErrorAction SilentlyContinue).ImagePath
    if ($imagePath) {
        Write-Output "image:   $imagePath"
        $clipboardDisabled = [regex]::IsMatch($imagePath, '(?i)(^|\s)--no-clipboard(?=\s|$)')
        Write-Output "clipboard: $(if ($clipboardDisabled) { 'disabled' } else { 'enabled' })"
    }
    $sddl = (& sc.exe sdshow $ServiceName 2>$null | Where-Object { $_ -match '^D:' } | Select-Object -First 1)
    if ($sddl) { Write-Output "security: $sddl" }
}

$control = @(Get-LiminaPipeName 'limina-control')
$userControl = @(Get-LiminaPipeName 'limina-control-user')
$helpers = @(Get-LiminaPipeName 'limina-helper-*')
Write-Output "control pipe:      $(if ($control.Count) { $control -join ', ' } else { 'absent' })"
Write-Output "user control pipe: $(if ($userControl.Count) { $userControl -join ', ' } else { 'absent' })"
Write-Output "helper pipes:      $(if ($helpers.Count) { $helpers -join ', ' } else { 'absent' })"

# Directory enumeration of \\.\pipe can fail on locked-down hosts even when
# the pipe is usable. Probe the two stable control names directly as a
# fallback, without pretending the enumeration found them.
$probe = @($control)
if ($probe.Count -eq 0) { $probe = @('\\.\pipe\limina-control') }
foreach ($name in $probe) {
    $pipeName = [System.IO.Path]::GetFileName($name)
    $reachable = Test-ControlPipe $pipeName
    Write-Output "control connect:   $pipeName -> $(if ($reachable) { 'ok' } else { 'failed' })"
}

$processes = @(Get-Process -Name "limina-helper" -ErrorAction SilentlyContinue)
if ($processes.Count -eq 0) {
    Write-Output "helper processes:  none"
} else {
    Write-Output "helper processes:  $($processes.Count)"
    foreach ($process in $processes) {
        $path = ""
        $started = ""
        try { $path = $process.Path } catch { $path = "<hidden>" }
        try { $started = $process.StartTime } catch { $started = "<hidden>" }
        Write-Output ("  pid={0} session={1} started={2} path={3}" -f `
            $process.Id, $process.SessionId, $started, $path)
    }
}
