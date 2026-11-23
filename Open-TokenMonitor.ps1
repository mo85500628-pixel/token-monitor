param([switch]$NoOpen)

$port = 8640
$page = "http://127.0.0.1:$port/loading.html"
$server = Join-Path $PSScriptRoot 'MonitorServer.ps1'

# 防止连点产生多个启动器
$launcherMutex = New-Object System.Threading.Mutex($false, 'Global\TokenMonitorLauncher')
$launcherOk = $false
try { $launcherOk = $launcherMutex.WaitOne(0) }
catch [System.Threading.AbandonedMutexException] { $launcherOk = $true }
if (-not $launcherOk) { exit 0 }

function Write-Trace([string]$m) {
    try {
        $log = Join-Path $PSScriptRoot 'launcher-trace.log'
        if ((Test-Path $log) -and (Get-Item $log).Length -gt 65536) { Remove-Item $log -Force }
        [IO.File]::AppendAllText($log, ((Get-Date).ToString('MM-dd HH:mm:ss.fff') + ' ' + $m + "`n"), [Text.UTF8Encoding]::new($false))
    } catch { }
}

function Test-Health([int]$timeoutMs = 1500) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $ar = $client.BeginConnect('127.0.0.1', $port, $null, $null)
        if (-not $ar.AsyncWaitHandle.WaitOne($timeoutMs)) { return $false }
        $client.EndConnect($ar)
        $client.ReceiveTimeout = $timeoutMs
        $stream = $client.GetStream()
        $req = [Text.Encoding]::ASCII.GetBytes("GET /api/health HTTP/1.0`r`nHost: 127.0.0.1`r`nConnection: close`r`n`r`n")
        $stream.Write($req, 0, $req.Length)
        $reader = New-Object IO.StreamReader($stream)
        $text = $reader.ReadToEnd()
        return ($text -match '^HTTP/1\.[01] 200' -and $text -match '"ok"\s*:\s*true' -and $text -match '"service"\s*:\s*"token-monitor"')
    } catch { return $false } finally { $client.Close() }
}

function Test-PortOpen([int]$timeoutMs = 500) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $ar = $client.BeginConnect('127.0.0.1', $port, $null, $null)
        if (-not $ar.AsyncWaitHandle.WaitOne($timeoutMs)) { return $false }
        $client.EndConnect($ar)
        return $true
    } catch { return $false } finally { $client.Close() }
}

function Start-Server {
    Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -ArgumentList @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $server + '"'), '-Port', "$port", '-NoBrowser'
    ) | Out-Null
}

function Start-DeploymentBackupCleanup {
    $cleanupScript = Join-Path $PSScriptRoot 'Prune-DeploymentBackups.ps1'
    if (-not (Test-Path -LiteralPath $cleanupScript -PathType Leaf)) { return }
    try {
        Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -ArgumentList @(
            '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $cleanupScript + '"')
        ) | Out-Null
        Write-Trace 'deployment backup cleanup scheduled'
    } catch { Write-Trace "deployment backup cleanup launch failed: $($_.Exception.Message)" }
}

function Start-TokenMonitorSupervisor {
    $watchScript = Join-Path $PSScriptRoot 'Watch-TokenMonitor.ps1'
    if (-not (Test-Path -LiteralPath $watchScript -PathType Leaf)) { return }
    try {
        Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -ArgumentList @(
            '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + $watchScript + '"'), '-Port', "$port", '-Root', ('"' + $PSScriptRoot + '"')
        ) | Out-Null
        Write-Trace 'fault supervisor scheduled'
    } catch { Write-Trace "fault supervisor launch failed: $($_.Exception.Message)" }
}

try {
    Write-Trace "enter pid=$PID"
    $healthy = Test-Health 800
    $portOpen = Test-PortOpen 200
    Write-Trace "probe healthy=$healthy portOpen=$portOpen"

    if (-not $healthy -and $portOpen) {
        Write-Trace "port is listening but service identity is unverified"
        for ($i = 0; $i -lt 30 -and -not $healthy; $i++) {
            Start-Sleep -Milliseconds 300
            $healthy = Test-Health 600
        }
        if (-not $healthy) {
            Write-Trace "port occupied or Token Monitor unresponsive"
            try {
                Add-Type -AssemblyName System.Windows.Forms
                [void][System.Windows.Forms.MessageBox]::Show('端口 8640 已被占用，或 Token Monitor 暂时无响应。请检查占用端口的程序后重试。', 'Token Monitor')
            } catch { }
            exit 1
        }
    }

    if (-not $healthy) {
        Write-Trace "spawn server: $server"
        Start-Server
        for ($i = 0; $i -lt 100 -and -not $healthy; $i++) {
            Start-Sleep -Milliseconds 200
            $healthy = Test-Health 500
        }
        Write-Trace "wait done healthy=$healthy"
    }

    if (-not $healthy) {
        $log = Join-Path $PSScriptRoot 'launcher.log'
        try {
            [IO.File]::AppendAllText($log, (Get-Date).ToString('yyyy-MM-dd HH:mm:ss') + " failed to start`n", [Text.UTF8Encoding]::new($false))
        } catch { }
        try {
            Add-Type -AssemblyName System.Windows.Forms
            [void][System.Windows.Forms.MessageBox]::Show('Token Monitor 启动失败，请查看 token-monitor\launcher.log', 'Token Monitor')
        } catch { }
        exit 1
    }

    Start-DeploymentBackupCleanup
    Start-TokenMonitorSupervisor
    if (-not $NoOpen) { Start-Process $page }
} finally {
    $launcherMutex.ReleaseMutex()
    $launcherMutex.Dispose()
}
