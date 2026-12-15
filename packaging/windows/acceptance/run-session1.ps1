param(
    [Parameter(Mandatory = $true)][string]$ScriptPath,
    [string[]]$ScriptArguments = @(),
    [int]$SessionId = 1,
    [switch]$RestrictedToken,
    [int]$TimeoutSeconds = 90
)

$ErrorActionPreference = 'Stop'
$resolved = (Resolve-Path -LiteralPath $ScriptPath).Path
$powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
function ConvertTo-NativeArgument([string]$Value) {
    if ($Value -notmatch '[\s"]') { return $Value }
    $escaped = $Value -replace '(\\*)"', '$1$1\"'
    $escaped = $escaped -replace '(\\+)$', '$1$1'
    return '"' + $escaped + '"'
}
$argumentLine = '-NoProfile -ExecutionPolicy Bypass -File ' + (ConvertTo-NativeArgument $resolved)
foreach ($argument in $ScriptArguments) {
    $argumentLine += ' ' + (ConvertTo-NativeArgument $argument)
}
$commandLine = '"' + $powershell + '" ' + $argumentLine

$source = @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
public static class LiminaAcceptLauncher {
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool DuplicateTokenEx(IntPtr existing, uint access, IntPtr attrs, int impersonation, int type, out IntPtr duplicate);
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool CreateRestrictedToken(IntPtr existing, uint flags, uint disableCount, IntPtr disableSids, uint deleteCount, IntPtr deletePrivs, uint restrictCount, IntPtr restrictSids, out IntPtr newToken);
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool SetTokenInformation(IntPtr token, int cls, ref uint info, uint len);
    [DllImport("userenv.dll", SetLastError=true)] static extern bool CreateEnvironmentBlock(out IntPtr env, IntPtr token, bool inherit);
    [DllImport("userenv.dll", SetLastError=true)] static extern bool DestroyEnvironmentBlock(IntPtr env);
    [DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool CreateProcessAsUserW(IntPtr token, string app, StringBuilder cmd, IntPtr pa, IntPtr ta, bool inherit, uint flags, IntPtr env, string cwd, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
    [DllImport("kernel32.dll", SetLastError=true)] static extern uint WaitForSingleObject(IntPtr h, uint ms);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern bool TerminateProcess(IntPtr h, uint code);
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    struct STARTUPINFO { public int cb; public string lpReserved; public string lpDesktop; public string lpTitle; public int dwX; public int dwY; public int dwXSize; public int dwYSize; public int dwXCountChars; public int dwYCountChars; public int dwFillAttribute; public int dwFlags; public short wShowWindow; public short cbReserved2; public IntPtr lpReserved2; public IntPtr hStdInput; public IntPtr hStdOutput; public IntPtr hStdError; }
    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_INFORMATION { public IntPtr hProcess; public IntPtr hThread; public int dwProcessId; public int dwThreadId; }
    public static string Run(string commandLine, uint session, bool restricted, uint timeoutMs) {
        IntPtr own = IntPtr.Zero, dup = IntPtr.Zero, token = IntPtr.Zero, env = IntPtr.Zero;
        try {
            if (!OpenProcessToken(new IntPtr(-1), 0x000F01FF, out own)) throw new Win32Exception(Marshal.GetLastWin32Error());
            if (!DuplicateTokenEx(own, 0x000F01FF, IntPtr.Zero, 2, 1, out dup)) throw new Win32Exception(Marshal.GetLastWin32Error());
            if (restricted) {
                if (!CreateRestrictedToken(dup, 1, 0, IntPtr.Zero, 0, IntPtr.Zero, 0, IntPtr.Zero, out token)) throw new Win32Exception(Marshal.GetLastWin32Error());
            } else {
                token = dup;
                dup = IntPtr.Zero;
            }
            uint sid = session;
            if (!SetTokenInformation(token, 12, ref sid, 4)) throw new Win32Exception(Marshal.GetLastWin32Error());
            if (!CreateEnvironmentBlock(out env, token, false)) throw new Win32Exception(Marshal.GetLastWin32Error());
            var si = new STARTUPINFO(); si.cb = Marshal.SizeOf(typeof(STARTUPINFO)); si.lpDesktop = "winsta0\\default";
            PROCESS_INFORMATION pi; var cmd = new StringBuilder(commandLine);
            if (!CreateProcessAsUserW(token, null, cmd, IntPtr.Zero, IntPtr.Zero, false, 0x00000400 | 0x08000000, env, null, ref si, out pi)) throw new Win32Exception(Marshal.GetLastWin32Error());
            uint wait = WaitForSingleObject(pi.hProcess, timeoutMs);
            if (wait != 0) {
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
                return "timeout pid=" + pi.dwProcessId;
            }
            CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
            return "completed pid=" + pi.dwProcessId;
        } finally {
            if (env != IntPtr.Zero) DestroyEnvironmentBlock(env);
            if (token != IntPtr.Zero) CloseHandle(token);
            if (dup != IntPtr.Zero) CloseHandle(dup);
            if (own != IntPtr.Zero) CloseHandle(own);
        }
    }
}
'@
Add-Type -TypeDefinition $source -Language CSharp
if (-not ([Security.Principal.WindowsIdentity]::GetCurrent().IsSystem)) {
    throw 'run-session1.ps1 must be executed as LocalSystem (for example by a SYSTEM scheduled task)'
}
$result = [LiminaAcceptLauncher]::Run($commandLine, [uint32]$SessionId, [bool]$RestrictedToken, [uint32]($TimeoutSeconds * 1000))
Write-Output $result
if ($result -like 'timeout*') { exit 1 }
