<#
.SYNOPSIS
    Capture a PNG screenshot of the Lumos UI window (retro follow-up #6).

.DESCRIPTION
    Launches lumos.exe --ui (Flyout) or --ui --dashboard against the
    already-running daemon, waits for the top-level window handle,
    brings it to the foreground, captures its screen rectangle to a
    PNG, then closes the UI process. Requires an interactive desktop
    session and a running daemon (the UI connects over the named pipe;
    without one it still opens, showing disconnected state).

    Screen capture (CopyFromScreen) is used rather than PrintWindow:
    GPUI renders through a DirectX swapchain, which PrintWindow
    typically captures as black. The window must be unoccluded at
    capture time for a faithful image.

    Prints RESULT lines (path, size, window rect). Exit code 1 if no
    window handle appeared within the timeout.
#>
[CmdletBinding()]
param(
    [string]$Binary = "",
    [ValidateSet("dashboard", "flyout")]
    [string]$Mode = "dashboard",
    [string]$Output = "",
    [int]$TimeoutSeconds = 15,
    [int]$SettleMilliseconds = 1500
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path $PSScriptRoot -Parent
if (-not $Binary) {
    $Binary = Join-Path $RepoRoot "target\release\lumos.exe"
    if (-not (Test-Path $Binary)) {
        $Binary = Join-Path $RepoRoot "target\debug\lumos.exe"
    }
}
if (-not (Test-Path $Binary)) {
    throw "Binary not found: $Binary (build with: cargo build --release -p lumos-bin)"
}
if (-not $Output) {
    $Output = Join-Path $env:TEMP "lumos-ui-capture.png"
}

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class LumosWin32 {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, IntPtr lpdwProcessId);
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
}
"@

$arguments = if ($Mode -eq "dashboard") { "--ui --dashboard" } else { "--ui" }
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $Binary
$psi.Arguments = $arguments
$psi.UseShellExecute = $false
$psi.CreateNoWindow = $true

$proc = $null
$exitCode = 0
try {
    $proc = [System.Diagnostics.Process]::Start($psi)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $handle = [IntPtr]::Zero
    while ($sw.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        if ($proc.HasExited) { break }
        $proc.Refresh()
        if ($proc.MainWindowHandle -ne 0) { $handle = $proc.MainWindowHandle; break }
        Start-Sleep -Milliseconds 50
    }
    $sw.Stop()
    if ($handle -eq [IntPtr]::Zero) {
        throw "no top-level window handle appeared within ${TimeoutSeconds}s (process exited: $($proc.HasExited))"
    }
    Write-Host ("RESULT ui_handle_ms={0}" -f [math]::Round($sw.Elapsed.TotalMilliseconds))

    Start-Sleep -Milliseconds $SettleMilliseconds

    # Foreground activation: SetForegroundWindow alone is subject to the
    # foreground lock when called from a background process. Attach to the
    # current foreground thread's input queue first (standard workaround),
    # then verify this window actually became foreground before capturing;
    # otherwise CopyFromScreen photographs whatever occludes the rect.
    $activated = $false
    foreach ($attempt in 1..3) {
        $fg = [LumosWin32]::GetForegroundWindow()
        if ($fg -eq $handle) { $activated = $true; break }
        $fgThread = [LumosWin32]::GetWindowThreadProcessId($fg, [IntPtr]::Zero)
        $curThread = [LumosWin32]::GetCurrentThreadId()
        $attached = [LumosWin32]::AttachThreadInput($curThread, $fgThread, $true)
        try {
            $null = [LumosWin32]::BringWindowToTop($handle)
            $activated = [LumosWin32]::SetForegroundWindow($handle)
        } finally {
            if ($attached) {
                $null = [LumosWin32]::AttachThreadInput($curThread, $fgThread, $false)
            }
        }
        Start-Sleep -Milliseconds 250
        if ([LumosWin32]::GetForegroundWindow() -eq $handle) { $activated = $true; break }
    }
    Write-Host ("RESULT foreground_activated={0}" -f $activated)
    if (-not $activated) {
        Write-Warning "window did not become foreground; capture may show an occluding window"
    }
    Start-Sleep -Milliseconds 300

    $rect = New-Object LumosWin32+RECT
    $ok = [LumosWin32]::GetWindowRect($handle, [ref]$rect)
    if (-not $ok) { throw "GetWindowRect failed" }
    $width = $rect.Right - $rect.Left
    $height = $rect.Bottom - $rect.Top
    if ($width -le 0 -or $height -le 0) { throw "invalid window rect ${width}x${height}" }

    $bitmap = New-Object System.Drawing.Bitmap($width, $height)
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    try {
        $graphics.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bitmap.Size)
    } finally {
        $graphics.Dispose()
    }
    $bitmap.Save($Output, [System.Drawing.Imaging.ImageFormat]::Png)
    $bitmap.Dispose()

    $bytes = (Get-Item $Output).Length
    Write-Host ("RESULT screenshot_path={0}" -f $Output)
    Write-Host ("RESULT screenshot_bytes={0} width={1} height={2} rect_l={3} rect_t={4}" -f $bytes, $width, $height, $rect.Left, $rect.Top)
} catch {
    Write-Host "ERROR: $_" -ForegroundColor Red
    $exitCode = 1
} finally {
    if ($proc -and -not $proc.HasExited) {
        $null = $proc.CloseMainWindow()
        if (-not $proc.WaitForExit(3000)) {
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
        }
    }
}
exit $exitCode
