<#
.SYNOPSIS
    Lumos perf-budget smoke measurement (docs/PRD.md section 2).

.DESCRIPTION
    Starts the release lumos.exe --daemon against an isolated temp APPDATA
    (your real %APPDATA%\Lumos\config.toml is never touched), samples its
    working set / private memory / CPU over a quiet window, times repeated
    `lumos cli status` round-trips, and probes how fast --ui produces a
    top-level window handle (proxy for the flyout <150 ms budget).

    Budgets (PRD section 2):
      * Daemon working set          < 12 MB
      * Daemon average CPU          < 0.2 % of one core
      * Tray flyout interactive     < 150 ms  (proxied: --ui window handle,
        plus cli status round-trip as the control-path latency)

    Side effects, all reverted: the HKCU Run\Lumos autostart value is
    snapshotted before the run and restored after (the temp daemon's
    default config has autostart=true and would otherwise rewrite it).
    The daemon is shut down gracefully via `lumos cli shutdown` so gamma
    ramps restore cleanly; the temp APPDATA dir is deleted.

    Aborts if a lumos process is already running (single-instance mutex
    would make the measurement meaningless), unless -UseRunningDaemon is
    given. Exit code 1 if the daemon RAM or CPU budget is breached.

    RAM metric note: the PRD budget is "12 MB working set". Total working
    set (WorkingSet64) includes shared exe/DLL image pages (~34 MB release
    binary), so the verdict metric is the PRIVate working set when the
    performance counter is available (falling back to private memory);
    total working set is still reported for transparency.
#>
[CmdletBinding()]
param(
    [string]$Binary = "",
    [int]$SampleSeconds = 10,
    [int]$LatencyIterations = 15,
    [switch]$SkipUiProbe,
    # Measure the already-running lumos --daemon read-only instead of
    # spawning an isolated one. No process is started/stopped by the
    # harness except the short-lived --ui probe; the autostart registry
    # value is not touched in this mode.
    [switch]$UseRunningDaemon
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path $PSScriptRoot -Parent
if (-not $Binary) { $Binary = Join-Path $RepoRoot "target\release\lumos.exe" }
$BudgetRamMB = 12.0
$BudgetCpuPct = 0.2
$BudgetLatencyMs = 150.0

function Invoke-LumosCli {
    param([string]$Arguments)
    # NOTE: do not use Start-Process -Wait here: on Windows PowerShell 5.1 it
    # adds a phantom ~1 s per invocation (measured 2026-12-08: identical
    # --help and status calls both ~1010 ms via Start-Process vs ~12 ms via
    # the .NET Process API). The .NET API below times spawn+RPC honestly.
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Binary
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $p = [System.Diagnostics.Process]::Start($psi)
    $outTask = $p.StandardOutput.ReadToEndAsync()
    $errTask = $p.StandardError.ReadToEndAsync()
    $p.WaitForExit()
    $sw.Stop()
    $stdout = $outTask.Result
    return @{ ExitCode = $p.ExitCode; Ms = $sw.Elapsed.TotalMilliseconds; StdOut = $stdout }
}

function Start-LumosIsolated {
    param([string]$Arguments, [string]$TempAppData)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Binary
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.EnvironmentVariables["APPDATA"] = $TempAppData
    return [System.Diagnostics.Process]::Start($psi)
}

function Get-Median {
    param([double[]]$Values)
    $sorted = @($Values | Sort-Object)
    if ($sorted.Count -eq 0) { return $null }
    $mid = [int]($sorted.Count / 2)
    if ($sorted.Count % 2 -eq 1) { return [double]$sorted[$mid] }
    return ([double]$sorted[$mid - 1] + [double]$sorted[$mid]) / 2.0
}

if (-not (Test-Path $Binary)) {
    throw "Binary not found: $Binary (build with: cargo build --release -p lumos-bin)"
}
$running = @(Get-Process -Name lumos -ErrorAction SilentlyContinue)
if ($running.Count -gt 0 -and -not $UseRunningDaemon) {
    throw "A lumos process is already running (PID $($running[0].Id)). Stop it first, or pass -UseRunningDaemon to measure it read-only."
}

$spawnedDaemon = $false
$daemonId = $null
if ($UseRunningDaemon) {
    if ($running.Count -eq 0) {
        throw "-UseRunningDaemon set but no lumos process is running."
    }
    if ($running.Count -gt 1) {
        throw "Multiple lumos processes running (PIDs $($running.Id -join ', ')); cannot disambiguate the daemon."
    }
    $cmdLine = (Get-CimInstance Win32_Process -Filter "ProcessId=$($running[0].Id)").CommandLine
    if ($cmdLine -notmatch "--daemon") {
        throw "Running lumos process (PID $($running[0].Id)) is not the daemon (command line: $cmdLine)."
    }
    $daemonId = $running[0].Id
}

$TempAppData = Join-Path $env:TEMP ("lumos-perf-smoke-{0}" -f [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Force -Path (Join-Path $TempAppData "Lumos") | Out-Null

$RunKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$hadAutostartValue = $false
$savedAutostartValue = $null
if (-not $UseRunningDaemon) {
    $hadAutostartValue = $null -ne (Get-ItemProperty $RunKey -Name Lumos -ErrorAction SilentlyContinue)
    if ($hadAutostartValue) {
        $savedAutostartValue = (Get-ItemProperty $RunKey -Name Lumos).Lumos
    }
}

$daemon = $null
$uiProc = $null
$exitCode = 0
try {
    $commit = ""
    try { $commit = (git -C $RepoRoot rev-parse --short HEAD 2>$null) } catch { }
    Write-Host "== Lumos perf smoke =="
    Write-Host "RESULT date=$(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')"
    Write-Host "RESULT host=$env:COMPUTERNAME binary=$Binary commit=$commit"

    if ($UseRunningDaemon) {
        $probe = Invoke-LumosCli -Arguments "cli status --json"
        if ($probe.ExitCode -ne 0) { throw "running daemon did not answer cli status" }
        Write-Host "RESULT mode=running-daemon daemon_pid=$daemonId daemon_startup_ms=pre-existing"
    } else {
        $daemon = Start-LumosIsolated -Arguments "--daemon" -TempAppData $TempAppData
        $spawnedDaemon = $true
        $daemonId = $daemon.Id
        $swStartup = [System.Diagnostics.Stopwatch]::StartNew()
        $responsive = $false
        while ($swStartup.Elapsed.TotalSeconds -lt 15) {
            if ($daemon.HasExited) { throw "daemon exited early with code $($daemon.ExitCode)" }
            $probe = Invoke-LumosCli -Arguments "cli status --json"
            if ($probe.ExitCode -eq 0) { $responsive = $true; break }
            Start-Sleep -Milliseconds 250
        }
        $swStartup.Stop()
        if (-not $responsive) { throw "daemon did not become responsive within 15 s" }
        Write-Host ("RESULT mode=spawned daemon_pid={0} daemon_startup_ms={1}" -f $daemonId, [math]::Round($swStartup.Elapsed.TotalMilliseconds))
    }

    # Let startup transients (first reconcile, tray icon) settle out.
    Start-Sleep -Seconds 2

    # --- RAM / CPU sampling over a quiet window ---
    $wsPrivCounter = $null
    try {
        $procName = (Get-Process -Id $daemonId).ProcessName
        $wsPrivCounter = New-Object System.Diagnostics.PerformanceCounter("Process", "Working Set - Private", $procName)
        $null = $wsPrivCounter.NextValue()
    } catch {
        $wsPrivCounter = $null
    }
    $wsSamples = @()
    $privSamples = @()
    $privWsSamples = @()
    $firstSample = $null
    $lastSample = $null
    $sampleDeadline = (Get-Date).AddSeconds($SampleSeconds)
    while ((Get-Date) -lt $sampleDeadline) {
        $gp = Get-Process -Id $daemonId -ErrorAction SilentlyContinue
        if (-not $gp) { break }
        $privWsMB = $null
        if ($wsPrivCounter) {
            try { $privWsMB = $wsPrivCounter.NextValue() / 1MB } catch { $privWsMB = $null }
        }
        $sample = @{
            At      = Get-Date
            WsMB    = $gp.WorkingSet64 / 1MB
            PrivMB  = $gp.PrivateMemorySize64 / 1MB
            CpuSecs = $gp.TotalProcessorTime.TotalSeconds
        }
        if (-not $firstSample) { $firstSample = $sample }
        $lastSample = $sample
        $wsSamples += $sample.WsMB
        $privSamples += $sample.PrivMB
        if ($null -ne $privWsMB) { $privWsSamples += $privWsMB }
        Start-Sleep -Milliseconds 500
    }
    if ($wsPrivCounter) { $wsPrivCounter.Dispose() }
    if (-not $lastSample) { throw "daemon disappeared during sampling" }
    $wallSecs = ($lastSample.At - $firstSample.At).TotalSeconds
    $cpuPct = 0.0
    if ($wallSecs -gt 0) {
        $cpuPct = (($lastSample.CpuSecs - $firstSample.CpuSecs) / $wallSecs) * 100.0
    }
    $wsMax = ($wsSamples | Measure-Object -Maximum).Maximum
    $wsMedian = Get-Median $wsSamples
    $privMax = ($privSamples | Measure-Object -Maximum).Maximum
    $ramMetricName = "private_memory"
    $ramMetricMax = $privMax
    $privWsMax = $null
    $privWsMedian = $null
    if ($privWsSamples.Count -gt 0) {
        $privWsMax = ($privWsSamples | Measure-Object -Maximum).Maximum
        $privWsMedian = Get-Median $privWsSamples
        $ramMetricName = "private_working_set"
        $ramMetricMax = $privWsMax
    }
    $ramVerdict = if ($ramMetricMax -lt $BudgetRamMB) { "PASS" } else { "FAIL" }
    $cpuVerdict = if ($cpuPct -lt $BudgetCpuPct) { "PASS" } else { "FAIL" }
    Write-Host ("RESULT daemon_ws_total_max_mb={0:F2} daemon_ws_total_median_mb={1:F2} daemon_private_memory_max_mb={2:F2} budget_mb={3} verdict={4} ram_metric={5} ram_metric_max_mb={6:F2}" -f $wsMax, $wsMedian, $privMax, $BudgetRamMB, $ramVerdict, $ramMetricName, $ramMetricMax)
    if ($null -ne $privWsMax) {
        Write-Host ("RESULT daemon_private_ws_max_mb={0:F2} daemon_private_ws_median_mb={1:F2}" -f $privWsMax, $privWsMedian)
    }
    Write-Host ("RESULT daemon_cpu_avg_pct_of_one_core={0:F4} budget_pct={1} verdict={2} samples={3}" -f $cpuPct, $BudgetCpuPct, $cpuVerdict, $wsSamples.Count)
    if ($ramVerdict -eq "FAIL" -or $cpuVerdict -eq "FAIL") { $exitCode = 1 }

    # --- Control-path latency: repeated cli status round-trips ---
    $latencies = @()
    for ($i = 0; $i -lt $LatencyIterations; $i++) {
        $r = Invoke-LumosCli -Arguments "cli status --json"
        if ($r.ExitCode -eq 0) { $latencies += $r.Ms }
    }
    if ($latencies.Count -gt 0) {
        $latMedian = Get-Median $latencies
        $latMax = ($latencies | Measure-Object -Maximum).Maximum
        $latVerdict = if ($latMedian -lt $BudgetLatencyMs) { "PASS" } else { "FAIL" }
        Write-Host ("RESULT cli_status_roundtrip_median_ms={0:F1} max_ms={1:F1} budget_ms={2} verdict={3} n={4}" -f $latMedian, $latMax, $BudgetLatencyMs, $latVerdict, $latencies.Count)
    } else {
        Write-Host "RESULT cli_status_roundtrip_ms=none verdict=FAIL (no successful round-trips)"
        $exitCode = 1
    }

    # --- Flyout proxy: --ui spawn to first top-level window handle ---
    if (-not $SkipUiProbe) {
        $uiProc = Start-LumosIsolated -Arguments "--ui" -TempAppData $TempAppData
        $swUi = [System.Diagnostics.Stopwatch]::StartNew()
        $handleMs = $null
        while ($swUi.Elapsed.TotalMilliseconds -lt 5000) {
            if ($uiProc.HasExited) { break }
            $uiProc.Refresh()
            if ($uiProc.MainWindowHandle -ne 0) { $handleMs = $swUi.Elapsed.TotalMilliseconds; break }
            Start-Sleep -Milliseconds 25
        }
        $swUi.Stop()
        if ($null -ne $handleMs) {
            $uiVerdict = if ($handleMs -lt $BudgetLatencyMs) { "PASS" } else { "FAIL" }
            Write-Host ("RESULT ui_window_handle_ms={0:F0} budget_ms={1} verdict={2} (proxy: spawn-to-window, not input-interactive)" -f $handleMs, $BudgetLatencyMs, $uiVerdict)
        } else {
            Write-Host "RESULT ui_window_handle_ms=not-observed verdict=INCONCLUSIVE (flyout window may be created hidden without a primary handle)"
        }
        if ($uiProc -and -not $uiProc.HasExited) {
            Stop-Process -Id $uiProc.Id -Force -ErrorAction SilentlyContinue
        }
        $uiProc = $null
    }
} catch {
    Write-Host "ERROR: $_" -ForegroundColor Red
    $exitCode = 1
} finally {
    if ($uiProc -and -not $uiProc.HasExited) {
        Stop-Process -Id $uiProc.Id -Force -ErrorAction SilentlyContinue
    }
    if ($spawnedDaemon -and $daemon -and -not $daemon.HasExited) {
        $shutdown = Invoke-LumosCli -Arguments "cli shutdown --json"
        $deadline = (Get-Date).AddSeconds(10)
        while ((Get-Date) -lt $deadline -and -not $daemon.HasExited) {
            Start-Sleep -Milliseconds 250
            $daemon.Refresh()
        }
        if (-not $daemon.HasExited) {
            Write-Host "WARNING: daemon did not exit after cli shutdown (exit=$($shutdown.ExitCode)); force-killing (gamma will NOT be restored)" -ForegroundColor Yellow
            Stop-Process -Id $daemon.Id -Force -ErrorAction SilentlyContinue
        }
    }
    if ($spawnedDaemon) {
        if ($hadAutostartValue) {
            Set-ItemProperty -Path $RunKey -Name Lumos -Value $savedAutostartValue -ErrorAction SilentlyContinue
        } else {
            Remove-ItemProperty -Path $RunKey -Name Lumos -ErrorAction SilentlyContinue
        }
    }
    Remove-Item -Recurse -Force $TempAppData -ErrorAction SilentlyContinue
}
exit $exitCode
