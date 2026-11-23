param(
    [int]$Port = 8640,
    [string]$Root = $PSScriptRoot,
    [switch]$ClassifyOnly,
    [string]$ExitLogPath = '',
    [string]$ServerStartedAt = ''
)

$ErrorActionPreference = 'Stop'
$rootPath = [IO.Path]::GetFullPath($Root)
$serverScript = Join-Path $rootPath 'MonitorServer.ps1'
$tracePath = Join-Path $rootPath 'launcher-trace.log'
$monitorLogPath = if ($ExitLogPath) { $ExitLogPath } else { Join-Path $rootPath 'monitor.log' }

function Write-WatchTrace([string]$Message) {
    try {
        if ((Test-Path -LiteralPath $tracePath -PathType Leaf) -and (Get-Item -LiteralPath $tracePath).Length -gt 65536) { Remove-Item -LiteralPath $tracePath -Force }
        [IO.File]::AppendAllText($tracePath, ((Get-Date).ToString('MM-dd HH:mm:ss.fff') + ' watchdog ' + $Message + "`n"), [Text.UTF8Encoding]::new($false))
    } catch { }
}

function Get-LastServerExitLine([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return '' }
    try {
        $lines = @(Get-Content -LiteralPath $Path -Tail 50 -ErrorAction Stop)
        for ($i = $lines.Count - 1; $i -ge 0; $i--) { if ([string]$lines[$i] -match 'server exit \(') { return [string]$lines[$i] } }
    } catch { }
    return ''
}

function Test-IntentionalIdleExit([string]$Path, [string]$StartedAt) {
    $line = Get-LastServerExitLine $Path
    $match = [regex]::Match($line, '^(?<time>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}) server exit \(idle \d+ min\)$')
    if (-not $match.Success) { return $false }
    $exitTime = [datetime]::MinValue
    $startTime = [datetime]::MinValue
    if (-not [datetime]::TryParseExact($match.Groups['time'].Value, 'yyyy-MM-dd HH:mm:ss', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::AssumeLocal, [ref]$exitTime)) { return $false }
    try { $startTime = [datetime]::Parse($StartedAt, [Globalization.CultureInfo]::InvariantCulture) } catch { return $false }
    return $exitTime -ge $startTime.AddSeconds(-2)
}

if ($ClassifyOnly) {
    if (Test-IntentionalIdleExit $monitorLogPath $ServerStartedAt) { Write-Output 'intentional-idle' }
    else { Write-Output 'unexpected' }
    exit 0
}

function Test-Health([int]$TimeoutMs = 1500) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $ar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
        if (-not $ar.AsyncWaitHandle.WaitOne($TimeoutMs)) { return $false }
        $client.EndConnect($ar)
        $client.ReceiveTimeout = $TimeoutMs
        $stream = $client.GetStream()
        $request = [Text.Encoding]::ASCII.GetBytes("GET /api/health HTTP/1.0`r`nHost: 127.0.0.1`r`nConnection: close`r`n`r`n")
        $stream.Write($request, 0, $request.Length)
        $reader = New-Object IO.StreamReader($stream)
        $text = $reader.ReadToEnd()
        return ($text -match '^HTTP/1\.[01] 200' -and $text -match '"ok"\s*:\s*true' -and $text -match '"service"\s*:\s*"token-monitor"')
    } catch { return $false } finally { $client.Close() }
}

function Test-PortOpen([int]$TimeoutMs = 500) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $ar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
        if (-not $ar.AsyncWaitHandle.WaitOne($TimeoutMs)) { return $false }
        $client.EndConnect($ar)
        return $true
    } catch { return $false } finally { $client.Close() }
}

function Get-ServerProcess {
    try {
        $process = Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" -ErrorAction Stop | Where-Object {
            $_.ProcessId -ne $PID -and $_.CommandLine -and
            $_.CommandLine.IndexOf($serverScript, [StringComparison]::OrdinalIgnoreCase) -ge 0 -and
            $_.CommandLine -match ("(?i)-Port\s+" + $Port + "\b") -and
            $_.CommandLine -notmatch '(?i)-PersistentWorker\b'
        } | Select-Object -First 1
        if ($process) {
            $started = [datetime]::MinValue
            try { $started = (Get-Process -Id $process.ProcessId -ErrorAction Stop).StartTime } catch { }
            return [pscustomobject]@{ id = [int]$process.ProcessId; startedAt = $started.ToString('o') }
        }
    } catch { }
    return $null
}

function Start-ServerAfterFailure {
    if (Test-PortOpen -TimeoutMs 300) {
        for ($i = 0; $i -lt 20; $i++) {
            if (Test-Health 500) { return (Get-ServerProcess) }
            Start-Sleep -Milliseconds 500
        }
        Write-WatchTrace 'restart skipped: port is occupied by an unverified listener'
        return $null
    }
    $launched = $null
    try {
        $launched = Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -PassThru -ArgumentList @(
            '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $serverScript + '"'), '-Port', "$Port", '-NoBrowser'
        )
    } catch { Write-WatchTrace "server launch failed: $($_.Exception.Message)"; return $null }
    for ($i = 0; $i -lt 60; $i++) {
        try { $launched.Refresh(); if ($launched.HasExited -and -not (Test-PortOpen -TimeoutMs 200)) { return $null } } catch { if (-not (Test-PortOpen -TimeoutMs 200)) { return $null } }
        if (Test-Health 600) {
            $processId = [int]$launched.Id
            $startedAt = [datetime]::MinValue
            try { if (Get-Process -Id $processId -ErrorAction Stop) { $startedAt = (Get-Process -Id $processId -ErrorAction Stop).StartTime } } catch { }
            if ($startedAt -eq [datetime]::MinValue) { $startedAt = Get-Date }
            return [pscustomobject]@{ id = $processId; startedAt = $startedAt.ToString('o') }
        }
        Start-Sleep -Seconds 1
    }
    return $null
}

$mutex = $null
$ownsMutex = $false
try {
    $mutex = New-Object System.Threading.Mutex($false, ("Global\TokenMonitorFaultSupervisor_" + $Port))
    try { $ownsMutex = $mutex.WaitOne(0) }
    catch [System.Threading.AbandonedMutexException] { $ownsMutex = $true }
    if (-not $ownsMutex) { return }

    $serverProcess = $null
    for ($i = 0; $i -lt 40 -and -not $serverProcess; $i++) {
        $serverProcess = Get-ServerProcess
        if (-not $serverProcess) { Start-Sleep -Milliseconds 500 }
    }
    if (-not $serverProcess) { Write-WatchTrace 'no matching server process; supervisor stopped'; return }

    $restartCount = 0
    Write-WatchTrace "watching server pid=$($serverProcess.id)"
    while ($true) {
        Start-Sleep -Seconds 5
        if (Get-Process -Id $serverProcess.id -ErrorAction SilentlyContinue) {
            try { if (((Get-Date) - [datetime]::Parse($serverProcess.startedAt)).TotalMinutes -ge 10) { $restartCount = 0 } } catch { }
            continue
        }

        if (Test-IntentionalIdleExit $monitorLogPath $serverProcess.startedAt) {
            Write-WatchTrace "intentional idle exit observed pid=$($serverProcess.id); no restart"
            break
        }
        if ($restartCount -ge 3) {
            Write-WatchTrace 'restart limit reached; inspect monitor.log and launcher.log'
            break
        }

        $delaySeconds = [int][math]::Min(30, 5 * [math]::Pow(2, $restartCount))
        $restartCount++
        Write-WatchTrace "unexpected exit observed pid=$($serverProcess.id); restart attempt=$restartCount delay=${delaySeconds}s"
        Start-Sleep -Seconds $delaySeconds
        $serverProcess = Start-ServerAfterFailure
        if ($serverProcess) { Write-WatchTrace "server recovered pid=$($serverProcess.id)" }
        else { Write-WatchTrace "server recovery attempt=$restartCount failed" }
    }
} catch {
    Write-WatchTrace "supervisor failed: $($_.Exception.Message)"
    exit 1
} finally {
    if ($ownsMutex -and $mutex) { try { $mutex.ReleaseMutex() } catch { } }
    if ($mutex) { $mutex.Dispose() }
}
