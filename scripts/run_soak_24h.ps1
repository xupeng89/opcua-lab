#Requires -Version 5.1
<#
.SYNOPSIS
Run the 24-hour mixed OPC UA soak on Windows and archive evidence.

.DESCRIPTION
Starts `cargo test -p opcua-server --test soak_24h soak_24h_mixed -- --ignored --nocapture`
as a child process, samples the active opcua-server process at 1 Hz (Get-Process CPU /
WorkingSet64), writes CSV/events/runner logs plus commit, machine specs and config copies
into one artifact directory, and returns the cargo test exit code.

This script is Windows-only. It does not modify repository config files; the Rust soak test
uses a temporary config directory and temporary loopback ports.

.PARAMETER DurationSeconds
Total workload duration inside the test. Default 86400 (24 hours).

.PARAMETER FaultIntervalSeconds
Interval between mixed faults. Default 10800 (3 hours), cycling network freeze,
incremental hot reload and server restart.

.PARAMETER NetworkFaultSeconds
How long each network freeze lasts. Default 15.

.PARAMETER Points
Number of configured points. Default 1000.

.PARAMETER ArtifactDir
Output directory. Default: artifacts\soak-24h-<yyyyMMdd-HHmmss> under repo root.

.PARAMETER Release
Use cargo test --release instead of the default dev profile.

.PARAMETER ConfigurePower
Run powercfg to disable AC standby/hibernate/display/disk timeouts before the run.

.PARAMETER WatchdogSlackSeconds
Extra seconds beyond DurationSeconds before the runner aborts the test tree. Default 7200.

.EXAMPLE
.\scripts\run_soak_24h.ps1 -ConfigurePower
#>
[CmdletBinding()]
param(
    [ValidateRange(1, 604800)]
    [int]$DurationSeconds = 86400,

    [ValidateRange(1, 86400)]
    [int]$FaultIntervalSeconds = 10800,

    [ValidateRange(1, 3600)]
    [int]$NetworkFaultSeconds = 15,

    [ValidateRange(1, 100000)]
    [int]$Points = 1000,

    [string]$ArtifactDir = "",

    [switch]$Release,

    [switch]$ConfigurePower,

    [ValidateRange(60, 86400)]
    [int]$WatchdogSlackSeconds = 7200
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw "run_soak_24h.ps1 is Windows-only. Run it on a Windows machine with the MSVC Rust toolchain."
}

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($ArtifactDir)) {
    $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
    $artifactFull = Join-Path $RepoRoot ("artifacts\soak-24h-" + $stamp)
} elseif ([System.IO.Path]::IsPathRooted($ArtifactDir)) {
    $artifactFull = [System.IO.Path]::GetFullPath($ArtifactDir)
} else {
    $artifactFull = [System.IO.Path]::GetFullPath((Join-Path $RepoRoot $ArtifactDir))
}

if (Test-Path $artifactFull) {
    $existing = @(Get-ChildItem -Path $artifactFull -Force -ErrorAction SilentlyContinue)
    if ($existing.Count -gt 0) {
        throw "Artifact directory already exists and is not empty: $artifactFull"
    }
} else {
    New-Item -ItemType Directory -Path $artifactFull -Force | Out-Null
}

$script:ArtifactDir = $artifactFull
$script:RunnerLogPath = Join-Path $artifactFull "runner.log"

function Write-RunnerLog {
    param([string]$Message)
    $line = "{0} {1}" -f (Get-Date -Format "yyyy-MM-ddTHH:mm:ss.fffK"), $Message
    Write-Host $line
    [System.IO.File]::AppendAllText($script:RunnerLogPath, $line + [Environment]::NewLine, [System.Text.UTF8Encoding]::new($false))
}

function Write-Utf8File {
    param([string]$Path, [string]$Content)
    [System.IO.File]::WriteAllText($Path, $Content, [System.Text.UTF8Encoding]::new($false))
}

function Get-CommandOutput {
    param([string]$Exe, [string[]]$Arguments)
    try {
        $output = & $Exe @Arguments 2>&1 | Out-String
        return $output.Trim()
    } catch {
        return "unavailable: $($_.Exception.Message)"
    }
}

$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if ($null -eq $cargo) {
    throw "cargo was not found in PATH. Install Rust (MSVC toolchain) and reopen PowerShell."
}
$git = Get-Command git -ErrorAction SilentlyContinue
if ($null -eq $git) {
    throw "git was not found in PATH."
}

Write-RunnerLog ("repo={0} artifact_dir={1}" -f $RepoRoot, $artifactFull)

if ($ConfigurePower) {
    Write-RunnerLog "configure_power=true (AC standby/hibernate/display/disk timeouts -> 0)"
    foreach ($setting in @(
        @("standby-timeout-ac", "0"),
        @("hibernate-timeout-ac", "0"),
        @("monitor-timeout-ac", "0"),
        @("disk-timeout-ac", "0")
    )) {
        try {
            $out = & powercfg.exe /change $setting[0] $setting[1] 2>&1 | Out-String
            if ($LASTEXITCODE -ne 0) {
                Write-RunnerLog ("powercfg_failed setting={0} exit={1} output={2}" -f $setting[0], $LASTEXITCODE, $out.Trim())
            } else {
                Write-RunnerLog ("powercfg_ok setting={0} value={1}" -f $setting[0], $setting[1])
            }
        } catch {
            Write-RunnerLog ("powercfg_error setting={0} error={1}" -f $setting[0], $_.Exception.Message)
        }
    }
}

$profileMode = if ($Release) { "release" } else { "dev" }
$cargoArgs = @("test")
if ($Release) {
    $cargoArgs += "--release"
}
$cargoArgs += @(
    "-p", "opcua-server",
    "--test", "soak_24h",
    "soak_24h_mixed",
    "--",
    "--ignored",
    "--nocapture",
    "--test-threads=1"
)
$commandText = "cargo " + ($cargoArgs -join " ")

$commit = Get-CommandOutput $git.Source @("rev-parse", "HEAD")
$branch = Get-CommandOutput $git.Source @("rev-parse", "--abbrev-ref", "HEAD")
$statusLines = @(& $git.Source -C $RepoRoot status --porcelain 2>&1)
$dirty = if ($statusLines.Count -gt 0) { "true" } else { "false" }
$statusText = if ($statusLines.Count -gt 0) { ($statusLines -join " | ") } else { "" }
$rustcVersion = Get-CommandOutput "rustc" @("--version")
$cargoVersion = Get-CommandOutput $cargo.Source @("--version")
$osInfo = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue
$cpuInfo = Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue | Select-Object -First 1
$computerInfo = Get-CimInstance Win32_ComputerSystem -ErrorAction SilentlyContinue
$powerPlan = Get-CommandOutput "powercfg.exe" @("/getactivescheme")
$powerRequests = Get-CommandOutput "powercfg.exe" @("/requests")
$powerPlanFlat = $powerPlan -replace "`r?`n", " / "
$powerRequestsFlat = $powerRequests -replace "`r?`n", " / "

$osCaption = if ($null -ne $osInfo) { $osInfo.Caption } else { "unknown" }
$osVersion = if ($null -ne $osInfo) { $osInfo.Version } else { "unknown" }
$osBuild = if ($null -ne $osInfo) { $osInfo.BuildNumber } else { "unknown" }
$cpuName = if ($null -ne $cpuInfo) { ($cpuInfo.Name).Trim() } else { "unknown" }
$cpuCores = if ($null -ne $cpuInfo) { $cpuInfo.NumberOfCores } else { "unknown" }
$cpuLogical = if ($null -ne $cpuInfo) { $cpuInfo.NumberOfLogicalProcessors } else { "unknown" }
$totalMemory = if ($null -ne $computerInfo) { $computerInfo.TotalPhysicalMemory } else { "unknown" }

$startedLocal = (Get-Date).ToString("yyyy-MM-ddTHH:mm:ss.fffK")
$startedUtc = [DateTimeOffset]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ss.fffZ")
$environmentSnapshot = @(
    "commit=$commit"
    "branch=$branch"
    "worktree_dirty=$dirty"
    "worktree_status=$statusText"
    "repo_root=$RepoRoot"
    "profile=$profileMode"
    "command=$commandText"
    "started_local=$startedLocal"
    "started_utc=$startedUtc"
    "duration_s=$DurationSeconds"
    "fault_interval_s=$FaultIntervalSeconds"
    "network_fault_s=$NetworkFaultSeconds"
    "points=$Points"
    "watchdog_slack_s=$WatchdogSlackSeconds"
    "os=$osCaption"
    "os_version=$osVersion"
    "os_build=$osBuild"
    "cpu=$cpuName"
    "cpu_cores=$cpuCores"
    "cpu_logical=$cpuLogical"
    "memory_bytes=$totalMemory"
    "rustc=$rustcVersion"
    "cargo=$cargoVersion"
    "power_plan=$powerPlanFlat"
    "power_requests=$powerRequestsFlat"
)
Write-Utf8File (Join-Path $artifactFull "metadata.txt") (($environmentSnapshot -join [Environment]::NewLine) + [Environment]::NewLine)

$savedEnv = @{}
$envNames = @(
    "SOAK24_SECS",
    "SOAK24_POINTS",
    "SOAK24_FAULT_INTERVAL_SECS",
    "SOAK24_NETWORK_FAULT_SECS",
    "SOAK24_READ_INTERVAL_SECS",
    "SOAK24_WRITE_INTERVAL_SECS",
    "SOAK24_PROGRESS_SECS",
    "SOAK24_ARTIFACT_DIR",
    "OPCUA_TEST_KEEP_CONFIG"
)
foreach ($name in $envNames) {
    $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
}
$env:SOAK24_SECS = [string]$DurationSeconds
$env:SOAK24_POINTS = [string]$Points
$env:SOAK24_FAULT_INTERVAL_SECS = [string]$FaultIntervalSeconds
$env:SOAK24_NETWORK_FAULT_SECS = [string]$NetworkFaultSeconds
$env:SOAK24_READ_INTERVAL_SECS = "5"
$env:SOAK24_WRITE_INTERVAL_SECS = "30"
$env:SOAK24_PROGRESS_SECS = "600"
$env:SOAK24_ARTIFACT_DIR = $artifactFull
$env:OPCUA_TEST_KEEP_CONFIG = "1"

$stdoutPath = Join-Path $artifactFull "test.stdout.log"
$stderrPath = Join-Path $artifactFull "test.stderr.log"
$csvPath = Join-Path $artifactFull "soak-24h.csv"
$testProc = $null
$csvWriter = $null
$exitCode = 1
$watchdogHit = $false
$runTimer = [System.Diagnostics.Stopwatch]::StartNew()

try {
    Write-RunnerLog ("starting: {0}" -f $commandText)
    $testProc = Start-Process -FilePath $cargo.Source -ArgumentList $cargoArgs `
        -WorkingDirectory $RepoRoot -PassThru `
        -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath `
        -WindowStyle Hidden
    Write-RunnerLog ("test_pid={0}" -f $testProc.Id)

    $csvWriter = [System.IO.StreamWriter]::new($csvPath, $false, [System.Text.Encoding]::ASCII)
    $csvWriter.AutoFlush = $true
    $csvWriter.WriteLine("timestamp,cpu_percent,rss_kb")

    $pidFile = Join-Path $artifactFull "server.pid"
    $lastPid = 0
    $prevCpuSeconds = 0.0
    $prevSampleTime = $null
    $watchdogSeconds = [double]$DurationSeconds + [double]$WatchdogSlackSeconds

    while ($true) {
        try { $testProc.Refresh() } catch { }
        if ($testProc.HasExited) {
            break
        }

        $sampleTime = Get-Date
        $serverPid = 0
        if (Test-Path $pidFile) {
            try {
                $rawPid = [string](Get-Content -Path $pidFile -TotalCount 1 -ErrorAction Stop)
                $parsedPid = 0
                if ([int]::TryParse($rawPid.Trim(), [ref]$parsedPid)) {
                    $serverPid = $parsedPid
                }
            } catch {
                $serverPid = 0
            }
        }

        if ($serverPid -gt 0) {
            $serverProc = $null
            try {
                $serverProc = Get-Process -Id $serverPid -ErrorAction Stop
            } catch {
                $serverProc = $null
            }
            if ($null -ne $serverProc) {
                try {
                    $workingSet = [int64]$serverProc.WorkingSet64
                    $rssKb = [int64]($workingSet / 1024)
                    $cpuSeconds = 0.0
                    if ($null -ne $serverProc.CPU) {
                        $cpuSeconds = [double]$serverProc.CPU
                    }
                    $cpuPercent = 0.0
                    if ($lastPid -eq $serverPid -and $null -ne $prevSampleTime) {
                        $deltaSeconds = ($sampleTime - $prevSampleTime).TotalSeconds
                        if ($deltaSeconds -gt 0.0) {
                            $deltaCpu = $cpuSeconds - $prevCpuSeconds
                            if ($deltaCpu -lt 0.0) { $deltaCpu = 0.0 }
                            $cpuPercent = [Math]::Round(($deltaCpu / $deltaSeconds) * 100.0, 2)
                        }
                    }
                    $ts = [int64]([DateTimeOffset]::UtcNow.ToUnixTimeSeconds())
                    $cpuText = $cpuPercent.ToString("F2", [System.Globalization.CultureInfo]::InvariantCulture)
                    $csvWriter.WriteLine(("{0},{1},{2}" -f $ts, $cpuText, $rssKb))
                    $lastPid = $serverPid
                    $prevCpuSeconds = $cpuSeconds
                    $prevSampleTime = $sampleTime
                } catch {
                    # Process may exit or restart between Get-Process and property reads.
                }
            }
        }

        $totalElapsed = $runTimer.Elapsed.TotalSeconds
        if ($totalElapsed -gt $watchdogSeconds) {
            Write-RunnerLog ("watchdog_timeout elapsed_s={0:N0} killing test process tree pid={1}" -f $totalElapsed, $testProc.Id)
            $watchdogHit = $true
            try { & taskkill.exe /PID $testProc.Id /T /F 2>&1 | Out-Null } catch { }
            break
        }

        Start-Sleep -Milliseconds 1000
    }

    try {
        $testProc.WaitForExit()
        $testProc.Refresh()
        $exitCode = [int]$testProc.ExitCode
    } catch {
        $exitCode = 1
        Write-RunnerLog ("wait_for_exit_error={0}" -f $_.Exception.Message)
    }
    Write-RunnerLog ("test_exit_code={0} watchdog_hit={1} wall_s={2:N1}" -f $exitCode, $watchdogHit, $runTimer.Elapsed.TotalSeconds)
} catch {
    $exitCode = 1
    Write-RunnerLog ("runner_error={0}" -f ($_ | Out-String).Trim())
} finally {
    if ($null -ne $csvWriter) {
        try { $csvWriter.Flush(); $csvWriter.Dispose() } catch { }
    }
    if ($null -ne $testProc) {
        try {
            $testProc.Refresh()
            if (-not $testProc.HasExited) {
                Write-RunnerLog ("cleanup_kill_test_tree pid={0}" -f $testProc.Id)
                & taskkill.exe /PID $testProc.Id /T /F 2>&1 | Out-Null
            }
        } catch { }
    }

    $configDirFile = Join-Path $artifactFull "config_dir.txt"
    if (Test-Path $configDirFile) {
        try {
            $configDir = ([string](Get-Content -Path $configDirFile -Raw -ErrorAction Stop)).Trim()
            if (-not [string]::IsNullOrWhiteSpace($configDir) -and (Test-Path $configDir)) {
                $destConfig = Join-Path $artifactFull "config"
                New-Item -ItemType Directory -Path $destConfig -Force | Out-Null
                foreach ($name in @("server.toml", "points.toml", "active.toml")) {
                    $src = Join-Path (Join-Path $configDir "config") $name
                    if (Test-Path $src) {
                        Copy-Item -Path $src -Destination (Join-Path $destConfig $name) -Force
                    }
                }
                $srcServerLog = Join-Path $configDir "server.log"
                if (Test-Path $srcServerLog) {
                    Copy-Item -Path $srcServerLog -Destination (Join-Path $artifactFull "server.log") -Force
                }
                Write-RunnerLog ("config_archived_from={0}" -f $configDir)
            }
        } catch {
            Write-RunnerLog ("config_archive_error={0}" -f $_.Exception.Message)
        }
    }

    foreach ($name in $envNames) {
        [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], "Process")
    }
}

$eventsPath = Join-Path $artifactFull "events.log"
$completeFound = $false
if (Test-Path $eventsPath) {
    $completeFound = [bool](Select-String -Path $eventsPath -SimpleMatch "phase=complete" -Quiet)
}
$resultText = if ($exitCode -eq 0 -and $completeFound -and -not $watchdogHit) { "PASS" } else { "FAIL" }
$summaryLines = New-Object System.Collections.Generic.List[string]
$summaryLines.Add("result=$resultText")
$summaryLines.Add("test_exit_code=$exitCode")
$summaryLines.Add("watchdog_hit=$watchdogHit")
$summaryLines.Add("complete_marker=$completeFound")
$summaryLines.Add("wall_seconds=" + [Math]::Round($runTimer.Elapsed.TotalSeconds, 1))
$summaryLines.Add("commit=$commit")
$summaryLines.Add("branch=$branch")
$summaryLines.Add("worktree_dirty=$dirty")

if (Test-Path $csvPath) {
    $rows = @(Import-Csv -Path $csvPath)
    if ($rows.Count -gt 0) {
        $cpuSum = 0.0
        $rssSum = 0.0
        $cpuMax = 0.0
        $rssMax = [int64]0
        $rssMin = [int64]::MaxValue
        $maxGap = 0
        $prevTs = $null
        $firstRss = [int64]0
        $lastRss = [int64]0
        $spanStart = $null
        $spanEnd = $null
        foreach ($row in $rows) {
            $cpu = [double]::Parse([string]$row.cpu_percent, [System.Globalization.CultureInfo]::InvariantCulture)
            $rss = [int64]$row.rss_kb
            $ts = [int64]$row.timestamp
            if ($null -eq $spanStart) { $spanStart = $ts; $firstRss = $rss }
            $spanEnd = $ts
            $lastRss = $rss
            $cpuSum += $cpu
            $rssSum += $rss
            if ($cpu -gt $cpuMax) { $cpuMax = $cpu }
            if ($rss -gt $rssMax) { $rssMax = $rss }
            if ($rss -lt $rssMin) { $rssMin = $rss }
            if ($null -ne $prevTs) {
                $gap = $ts - $prevTs
                if ($gap -gt $maxGap) { $maxGap = $gap }
            }
            $prevTs = $ts
        }
        $cpuAvg = $cpuSum / $rows.Count
        $rssAvg = $rssSum / $rows.Count
        $summaryLines.Add("csv_samples=" + $rows.Count)
        $summaryLines.Add("csv_span_s=" + ($spanEnd - $spanStart))
        $summaryLines.Add("csv_max_gap_s=$maxGap")
        $summaryLines.Add("cpu_avg_percent=" + $cpuAvg.ToString("F2", [System.Globalization.CultureInfo]::InvariantCulture))
        $summaryLines.Add("cpu_peak_percent=" + $cpuMax.ToString("F2", [System.Globalization.CultureInfo]::InvariantCulture))
        $summaryLines.Add("rss_avg_kb=" + [Math]::Round($rssAvg, 1))
        $summaryLines.Add("rss_peak_kb=$rssMax")
        $summaryLines.Add("rss_min_kb=$rssMin")
        $summaryLines.Add("rss_first_kb=$firstRss")
        $summaryLines.Add("rss_last_kb=$lastRss")
    } else {
        $summaryLines.Add("csv_samples=0")
    }
} else {
    $summaryLines.Add("csv_missing=true")
}
$summaryText = ($summaryLines -join [Environment]::NewLine) + [Environment]::NewLine
Write-Utf8File (Join-Path $artifactFull "summary.txt") $summaryText
Write-RunnerLog ("done result={0} exit_code={1} artifact_dir={2}" -f $resultText, $exitCode, $artifactFull)

exit $(if ($resultText -eq "PASS") { 0 } else { 1 })