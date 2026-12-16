param(
    [Parameter(Mandatory = $true)][string]$HelperExe,
    [Parameter(Mandatory = $true)][string]$Pipe,
    [switch]$Privileged,
    [switch]$AllowSecureDesktop,
    [switch]$LockTest,
    [string]$Password = '',
    [string]$ResultPath = (Join-Path $env:TEMP 'limina-helper-injection.txt'),
    [int]$TimeoutSeconds = 45
)

$ErrorActionPreference = 'Stop'
if ($AllowSecureDesktop -and -not $Privileged) {
    throw '-AllowSecureDesktop requires -Privileged'
}
if ($LockTest -and $Password -eq '') {
    throw '-LockTest requires -Password'
}
$resolvedHelper = (Resolve-Path -LiteralPath $HelperExe).Path
$session = (Get-Process -Id $PID).SessionId
$exe = (Get-Process -Id $PID).Path
$pipeName = $Pipe -replace '^\\\\\.\\pipe\\', ''
if ($pipeName -notmatch ('[^0-9]' + $session + '$')) {
    if ($pipeName -match '[0-9]$') { $pipeName += '-' }
    $pipeName += $session
}
$Pipe = '\\.\pipe\' + $pipeName
$lines = New-Object System.Collections.Generic.List[string]
function Log([string]$Message) {
    $lines.Add($Message)
    Write-Output $Message
}
function Save-Result {
    Set-Content -Path $ResultPath -Value ($lines -join "`n") -Encoding UTF8
}

$helper = $null
$client = $null
$form = $null
$passed = $false
try {
    Add-Type -AssemblyName System.Windows.Forms
    $native = @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class LiminaAcceptDesktop {
    [DllImport("user32.dll", SetLastError=true)] static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
    [DllImport("user32.dll", SetLastError=true)] static extern bool CloseDesktop(IntPtr h);
    [DllImport("user32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool GetUserObjectInformationW(IntPtr h, int index, StringBuilder buf, uint len, out uint needed);
    [DllImport("user32.dll", SetLastError=true)] public static extern bool LockWorkStation();
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool attach);
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool BringWindowToTop(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr hwnd, int command);
    public static void Focus(IntPtr hwnd) {
        IntPtr foreground = GetForegroundWindow();
        uint foregroundPid;
        uint foregroundThread = GetWindowThreadProcessId(foreground, out foregroundPid);
        uint currentThread = GetCurrentThreadId();
        AttachThreadInput(currentThread, foregroundThread, true);
        ShowWindow(hwnd, 5);
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        AttachThreadInput(currentThread, foregroundThread, false);
    }
    public static string InputDesktop() {
        IntPtr h = OpenInputDesktop(0, false, 1);
        if (h == IntPtr.Zero) return "ERR:" + Marshal.GetLastWin32Error();
        var sb = new StringBuilder(256); uint needed;
        bool ok = GetUserObjectInformationW(h, 2, sb, (uint)(sb.Capacity * 2), out needed);
        CloseDesktop(h);
        return ok ? sb.ToString() : "ERR:" + Marshal.GetLastWin32Error();
    }
}
'@
    Add-Type -TypeDefinition $native -Language CSharp

    $helperArgs = @('--pipe', $Pipe, '--session', $session, '--require-exe', $exe, '--require-pid', $PID)
    if ($Privileged) { $helperArgs += '--privileged' }
    if ($AllowSecureDesktop) { $helperArgs += '--allow-secure-desktop' }
    Log "helper=$resolvedHelper pipe=$Pipe privileged=$($Privileged.IsPresent) allowSecure=$($AllowSecureDesktop.IsPresent) session=$session"
    $helper = Start-Process -FilePath $resolvedHelper -ArgumentList $helperArgs -PassThru

    $pipeName = $Pipe -replace '^\\\\\.\\pipe\\', ''
    for ($i = 0; $i -lt 40; $i++) {
        try {
            $client = [System.IO.Pipes.NamedPipeClientStream]::new('.', $pipeName, [System.IO.Pipes.PipeDirection]::InOut)
            $client.Connect(500)
            break
        } catch {
            if ($client) { $client.Dispose(); $client = $null }
            Start-Sleep -Milliseconds 250
        }
    }
    if (-not $client) { throw 'helper pipe did not become ready' }

    $writer = [System.IO.StreamWriter]::new($client, [System.Text.Encoding]::ASCII, 1024, $false)
    $writer.AutoFlush = $true
    $reader = [System.IO.StreamReader]::new($client, [System.Text.Encoding]::ASCII, $false, 1024, $false)
    $script:seq = 0
    function Send-Batch([object[]]$events) {
        $script:seq++
        $frame = @{ cmd = 'apply'; batch = @{ epoch = 1; seq = $script:seq; events = $events } }
        $writer.WriteLine(($frame | ConvertTo-Json -Compress -Depth 8))
        for ($i = 0; $i -lt 80; $i++) {
            $line = $reader.ReadLine()
            if ($null -eq $line) { throw 'helper closed the pipe' }
            if ($line -match '"type":"reply"') { return $line }
        }
        throw 'helper apply did not reply'
    }
    function Send-Command([string]$json, [string]$Expected) {
        $writer.WriteLine($json)
        for ($i = 0; $i -lt 80; $i++) {
            $line = $reader.ReadLine()
            if ($null -eq $line) { throw 'helper closed the pipe' }
            if ($line -match '"type":"reply"') {
                Log "command=$Expected reply=$line"
                if ($line -notmatch '"ok":true') { throw "helper command failed: $Expected" }
                return $line
            }
        }
        throw "helper command did not reply: $Expected"
    }
    function Key-Tap([int]$code, [bool]$shift) {
        $events = @()
        if ($shift) { $events += @{ kind=1; code=42; value=1 }, @{ kind=0; code=0; value=0 } }
        $events += @{ kind=1; code=$code; value=1 }, @{ kind=0; code=0; value=0 }
        $events += @{ kind=1; code=$code; value=0 }, @{ kind=0; code=0; value=0 }
        if ($shift) { $events += @{ kind=1; code=42; value=0 }, @{ kind=0; code=0; value=0 } }
        return (Send-Batch $events)
    }

    Send-Command '{"cmd":"ping"}' 'ping' | Out-Null
    Send-Command '{"cmd":"release_all"}' 'release_all' | Out-Null

    $form = New-Object System.Windows.Forms.Form
    $form.Text = 'Limina acceptance injection'
    $form.Width = 440
    $form.Height = 160
    $form.TopMost = $true
    $box = New-Object System.Windows.Forms.TextBox
    $box.Left = 20; $box.Top = 20; $box.Width = 380
    $form.Controls.Add($box)
    $form.Show()
    [LiminaAcceptDesktop]::Focus($form.Handle)
    $form.Activate()
    $box.Focus()
    [System.Windows.Forms.Application]::DoEvents()
    Start-Sleep -Milliseconds 250
    if ((Key-Tap 30 $false) -notmatch '"ok":true') { throw 'keyboard injection rejected' }
    for ($i = 0; $i -lt 12; $i++) {
        [System.Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 50
    }
    $keyboardOk = $box.Text -eq 'a'
    Log "keyboardText=$($box.Text) keyboardOk=$keyboardOk"

    $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    [System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point([int]($screen.Width / 2), [int]($screen.Height / 2))
    $before = [System.Windows.Forms.Cursor]::Position
    $mouse = '{"cmd":"apply","batch":{"epoch":1,"seq":900,"events":[{"kind":2,"code":0,"value":40},{"kind":2,"code":1,"value":0},{"kind":0,"code":0,"value":0}]}}'
    Send-Command $mouse 'pointer' | Out-Null
    Start-Sleep -Milliseconds 250
    $after = [System.Windows.Forms.Cursor]::Position
    $pointerOk = ($after.X -ne $before.X) -or ($after.Y -ne $before.Y)
    Log "cursor before=$($before.X),$($before.Y) after=$($after.X),$($after.Y) pointerOk=$pointerOk"
    Send-Command '{"cmd":"release_all"}' 'release_all' | Out-Null
    if (-not ($keyboardOk -and $pointerOk)) { throw 'default desktop injection failed' }

    if ($LockTest) {
        if ($form) { $form.Close(); $form.Dispose(); $form = $null }
        Start-Sleep -Milliseconds 200
        $preLock = [LiminaAcceptDesktop]::InputDesktop()
        Log "preLockDesktop=$preLock"
        if (-not [LiminaAcceptDesktop]::LockWorkStation()) { throw 'LockWorkStation failed' }
        $sawSecure = $false
        for ($i = 0; $i -lt 30; $i++) {
            Start-Sleep -Milliseconds 250
            $desktop = [LiminaAcceptDesktop]::InputDesktop()
            if ($desktop -ne 'Default') { $sawSecure = $true; Log "secureDesktop=$desktop"; break }
        }
        if (-not $sawSecure) { throw 'workstation did not enter a secure desktop' }
        Start-Sleep -Milliseconds 800
        $spaceReply = Send-Batch (@(@{kind=1;code=57;value=1}, @{kind=0;code=0;value=0}, @{kind=1;code=57;value=0}, @{kind=0;code=0;value=0}))
        Log "wakeReply=$spaceReply"
        if ($spaceReply -notmatch '"ok":true') { throw 'lock-screen wake was rejected' }
        Start-Sleep -Milliseconds 800
        $letters = @{
            'a'=30; 'b'=48; 'c'=46; 'd'=32; 'e'=18; 'f'=33; 'g'=34; 'h'=35; 'i'=23; 'j'=36; 'k'=37; 'l'=38; 'm'=50;
            'n'=49; 'o'=24; 'p'=25; 'q'=16; 'r'=19; 's'=31; 't'=20; 'u'=22; 'v'=47; 'w'=17; 'x'=45; 'y'=21; 'z'=44
        }
        $shifted = @{ '!'=2; '@'=3; '#'=4; '$'=5; '%'=6; '^'=7; '&'=8; '*'=9; '('=10; ')'=11 }
        foreach ($ch in $Password.ToCharArray()) {
            $text = [string]$ch
            $lower = $text.ToLowerInvariant()
            if ($letters.ContainsKey($lower)) {
                $reply = Key-Tap $letters[$lower] ($text -cne $lower)
            } elseif ($text -match '^[0-9]$') {
                $code = if ($text -eq '0') { 11 } else { [int]$text + 1 }
                $reply = Key-Tap $code $false
            } elseif ($shifted.ContainsKey($text)) {
                $reply = Key-Tap $shifted[$text] $true
            } elseif ($text -eq ' ') {
                $reply = Key-Tap 57 $false
            } else {
                throw "unsupported password character: $text"
            }
            if ($reply -notmatch '"ok":true') { throw "password key rejected: $text" }
            Start-Sleep -Milliseconds 120
        }
        if ((Key-Tap 28 $false) -notmatch '"ok":true') { throw 'password enter rejected' }
        $unlocked = $false
        for ($i = 0; $i -lt 30; $i++) {
            Start-Sleep -Milliseconds 300
            if ([LiminaAcceptDesktop]::InputDesktop() -eq 'Default') { $unlocked = $true; break }
        }
        Log "afterLockDesktop=$([LiminaAcceptDesktop]::InputDesktop()) unlocked=$unlocked"
        if (-not $unlocked) { throw 'lock-screen unlock failed' }
        Send-Command '{"cmd":"release_all"}' 'release_all' | Out-Null
    }

    $passed = $true
    Log 'RESULT=PASS'
} catch {
    Log ("EXCEPTION: " + ($_ | Out-String))
    Log 'RESULT=FAIL'
} finally {
    try { if ($client) { $client.Dispose() } } catch {}
    try { if ($form) { $form.Close(); $form.Dispose() } } catch {}
    try { if ($helper -and -not $helper.HasExited) { Stop-Process -Id $helper.Id -Force -ErrorAction SilentlyContinue } } catch {}
    Save-Result
}
if (-not $passed) { exit 1 }
