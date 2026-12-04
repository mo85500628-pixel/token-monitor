# Token Monitor Server - live local dashboard for AI coding tool token usage.
# Serves http://127.0.0.1:8640/ with auto-refreshing data (JSON rescanned every 30s).
param(
    [int]$Port = 8640,
    # 模型分组 / 价格 / 额度全部在 monitor-config.json 中配置
    [string]$ConfigPath = '',
    # 由外部启动器打开页面时使用，避免重复打开浏览器
    [switch]$NoBrowser,
    # 无请求多少分钟后自动退出；0 表示不退出。按需启动时靠它释放内存。
    [int]$IdleExitMinutes = 30,
    [string]$ScanOutput = '',
    [switch]$OfflineScan,
    [switch]$ParentCommit,
    [switch]$PersistentWorker,
    [int]$WorkerParentProcessId = 0
)

$ErrorActionPreference = 'Continue'
$script:processStartedAt = Get-Date
$OutDir = $PSScriptRoot

# 重定义 Write-Host：一律写日志文件而不是 stdout。
# stdout 管道无人消费时，写日志会把请求线程卡死（压测实证端口 Listen 但无响应），
# 服务端禁用控制台输出可彻底避免这个阻塞点。
function Write-Host {
    param([Parameter(ValueFromRemainingArguments = $true)]$Msg)
    try {
        $line = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss') + ' ' + (($Msg | ForEach-Object { "$_" }) -join ' ')
        [IO.File]::AppendAllText((Join-Path $OutDir 'monitor.log'), $line + "`n", [Text.UTF8Encoding]::new($false))
    } catch { }
}

# 响应写入必须异步+限时：客户端半开/提前断开时，同步 Write 会把单线程
# 请求循环卡死几十秒（压测实证"信号灯超时"后整个服务无响应）。
function Get-WorkerFileFingerprint([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return 'absent' }
    try { return (Get-FileHash -LiteralPath $path -Algorithm SHA256 -ErrorAction Stop).Hash }
    catch { throw "无法校验工作状态文件：$([IO.Path]::GetFileName($path))" }
}

function Send-Buf($res, [byte[]]$buf) {
    try {
        $task = $res.OutputStream.WriteAsync($buf, 0, $buf.Length)
        if (-not $task.Wait(800)) {
            try { $res.Abort() } catch { }
            return $false
        }
        return $true
    } catch {
        try { $res.Abort() } catch { }
        return $false
    }
}

# 纯 .NET 异步关闭响应：PowerShell scriptblock 丢线程池会因无 Runspace
# 崩掉进程，这里用 Add-Type 编译一次的 C# 委托执行，异常就地吞掉。
if (-not ('RespCloser' -as [type])) {
    Add-Type -TypeDefinition @"
using System.Threading;
using System.Net;
public static class RespCloser {
    public static void CloseAsync(HttpListenerResponse res) {
        ThreadPool.QueueUserWorkItem(delegate(object _unused) {
            try { res.Close(); } catch { }
        });
    }
}
"@
}

function Close-Res($res) {
    # Close 会等 http.sys 把响应发完，客户端半开时可卡很久（压测实证）；
    # 交给线程池关闭，主循环不等。数据已由 Send-Buf 写完，此处只是提交。
    try {
        [RespCloser]::CloseAsync($res)
    } catch {
        try { $res.Abort() } catch { }
    }
}

# 单实例：同端口只允许一个进程，且在任何扫描之前检查，避免重复实例白跑一次全量扫描
$mutexName = if ($ScanOutput) { "Global\TokenMonitorScan_$Port" } else { "Global\TokenMonitor_$Port" }
$instMutex = New-Object System.Threading.Mutex($false, $mutexName)
$mutexOk = $false
try { $mutexOk = $instMutex.WaitOne(0) }
catch [System.Threading.AbandonedMutexException] { $mutexOk = $true }
if (-not $mutexOk) { Write-Host "已有 Token Monitor 实例在端口 $Port"; exit 1 }
$ConfigFile = if ($ConfigPath) { $ConfigPath } else { Join-Path $OutDir 'monitor-config.json' }
function Get-MonitorConfigFingerprint([string]$path) {
    $raw = Get-Content -LiteralPath $path -Raw -Encoding UTF8 | ConvertFrom-Json
    foreach ($key in @('runtime','sources','priceUpdatedAt','priceEffectiveFrom','pricingVersion')) { if ($raw.PSObject.Properties[$key]) { $raw.PSObject.Properties.Remove($key) } }
    $json = ConvertTo-Json -InputObject $raw -Depth 16 -Compress
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($json))).Replace('-', '') }
    finally { $sha.Dispose() }
}
$script:costCachePricingFingerprint = ''
try { $script:costCachePricingFingerprint = Get-MonitorConfigFingerprint $ConfigFile } catch { }
. (Join-Path $OutDir 'monitor-common.ps1')
. (Join-Path $OutDir 'heatmap-rollups.ps1')
. (Join-Path $OutDir 'monitor-sources.ps1')
. (Join-Path $OutDir 'pricing-history.ps1')
. (Join-Path $OutDir 'backup-management.ps1')

$script:lastGoodConfig = $null
$script:configError = $null
function Get-MonitorConfig {
    try {
        $c = Load-MonitorConfig $ConfigFile
        $newFingerprint = Get-MonitorConfigFingerprint $ConfigFile
        if ($newFingerprint -ne $script:costCachePricingFingerprint) { $script:costCachePricingFingerprint = $newFingerprint }
        $script:lastGoodConfig = $c
        $script:configError = $null
        return $c
    } catch {
        $script:configError = [string]$_.Exception.Message
        if ($script:lastGoodConfig) {
            Write-Host "配置文件读取失败，沿用上次配置: $($_.Exception.Message)"
            return $script:lastGoodConfig
        }
        Write-Host "配置文件读取失败，使用空配置: $($_.Exception.Message)"
        return [pscustomobject]@{
            path = $ConfigFile; version = 0; usdToCny = 7.1; primaryGroupId = 'unknown'; groups = @()
            fallbackGroup = [pscustomobject]@{
                id = 'unknown'; label = '未分类模型'; plan = '未配置'; match = @()
                quotaMonthlyTokens = 0; quotaKind = 'unknown'; warnFraction = (1.0 / 3.0)
                trackCache = $true; currency = 'CNY'; memberFeeCny = 0; notify = $false
                pricing = [pscustomobject]@{ models = @(); default = $null }
            }
        }
    }
}

# ---- Local log scanning ----
function New-Rec { [pscustomobject]@{ input = 0L; output = 0L; cacheRead = 0L; cacheWrite = 0L; requests = 0L; trackedInput = 0L; trackedRead = 0L; trackedWrite = 0L } }
function Add-Usage($rec, [long]$i, [long]$o, [long]$cr, [long]$cw, [bool]$trackCache = $true) {
    $rec.input += $i; $rec.output += $o; $rec.cacheRead += $cr; $rec.cacheWrite += $cw; $rec.requests++
    if ($trackCache) { $rec.trackedInput += $i; $rec.trackedRead += $cr; $rec.trackedWrite += $cw }
}

function Get-ProjectInsightSummary([object[]]$records, $projectDayCost = $null) {
    $projects = @{}
    foreach ($record in @($records)) {
        $project = if ($record.project) { [string]$record.project } else { '(未关联项目)' }
        if (-not $projects.ContainsKey($project)) { $projects[$project] = @{ tokens = 0L; requests = 0L; sessions = @{}; models = @{}; lastDay = '' } }
        $entry = $projects[$project]
        $tokens = [long]($record.input + $record.output + $record.cacheRead + $record.cacheWrite)
        $entry.tokens += $tokens; $entry.requests++
        $entry.sessions[[string]$record.session] = $true
        if ($record.model) { $entry.models[[string]$record.model] = $true }
        if ([string]$record.day -gt [string]$entry.lastDay) { $entry.lastDay = [string]$record.day }
    }
    return @($projects.GetEnumerator() | ForEach-Object {
        $v = $_.Value
        $costCny = 0.0
        if ($projectDayCost -and $projectDayCost.ContainsKey([string]$_.Key)) { foreach ($dayCost in $projectDayCost[[string]$_.Key].Values) { $costCny += [double]$dayCost } }
        [ordered]@{ name = [string]$_.Key; tokens = [long]$v.tokens; requests = [long]$v.requests; costCny = [math]::Round($costCny, 2); sessions = [int]$v.sessions.Count; models = [int]$v.models.Count; lastDay = [string]$v.lastDay }
    } | Sort-Object tokens -Descending)
}

function Get-AnomalySessionSummary([object[]]$records) {
    $groups = @{}
    foreach ($record in @($records)) {
        $session = [string]$record.session
        if (-not $session) { continue }
        $tokens = [long]($record.input + $record.output + $record.cacheRead + $record.cacheWrite)
        if (-not $groups.ContainsKey($session)) { $groups[$session] = @{ total = 0L; requests = 0L; maxTokens = 0L; maxAt = ''; maxModel = ''; cacheDrop = $false } }
        $entry = $groups[$session]
        $entry.total += $tokens
        $entry.requests++
        if ($tokens -gt [long]$entry.maxTokens) {
            $entry.maxTokens = $tokens
            $entry.maxModel = [string]$record.model
            try { $entry.maxAt = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$record.ts).ToString('o') } catch { $entry.maxAt = [string]$record.day }
        }
        if ($tokens -ge 100000 -and [long]$record.cacheRead -eq 0) { $entry.cacheDrop = $true }
    }
    $result = @()
    foreach ($session in $groups.Keys) {
        $entry = $groups[$session]
        if ($entry.requests -le 0) { continue }
        $average = [double]$entry.total / [double]$entry.requests
        $ratio = if ($average -gt 0) { [double]$entry.maxTokens / $average } else { 0.0 }
        $reasons = @()
        if ($ratio -ge 3.0 -and $entry.maxTokens -ge 100000) { $reasons += "单次请求达到会话平均值的 $([math]::Round($ratio,1)) 倍" }
        if ($entry.cacheDrop) { $reasons += '大上下文请求没有缓存读取' }
        if ($reasons.Count -eq 0) { continue }
        $severity = if ($ratio -ge 4.0 -or $entry.maxTokens -ge 500000) { 'critical' } else { 'warning' }
        $result += [ordered]@{ session = [string]$session; requests = [long]$entry.requests; totalTokens = [long]$entry.total; averageTokens = [long][math]::Round($average); maxTokens = [long]$entry.maxTokens; maxAt = [string]$entry.maxAt; maxModel = [string]$entry.maxModel; ratio = [math]::Round($ratio,1); severity = $severity; reasons = @($reasons) }
    }
    return @($result | Sort-Object @{Expression = {[int]($_.severity -eq 'critical')}; Descending = $true}, @{Expression = {[long]$_.maxTokens}; Descending = $true} | Select-Object -First 10)
}

function Ensure-UsageRecordEventIds([object[]]$records) {
    $changed = $false
    $ordinal = 0L
    foreach ($record in @($records)) {
        if ($null -eq $record) { continue }
        $eventId = if ($record.PSObject.Properties['eventId']) { [string]$record.eventId } else { '' }
        if (-not $eventId) {
            $record | Add-Member -Force -NotePropertyName eventId -NotePropertyValue "record:$ordinal"
            $changed = $true
        }
        $ordinal++
    }
    return $changed
}

function Ensure-UsageRecordSession([object[]]$records, [string]$session) {
    $changed = $false
    foreach ($record in @($records)) {
        if ($null -eq $record) { continue }
        if ([string]$record.session -ne $session) {
            $record.session = $session
            $changed = $true
        }
    }
    return $changed
}

function Get-SessionProjects {
    $map = @{}
    $idx = Join-Path $HOME '.kimi-code\session_index.jsonl'
    if (Test-Path $idx) {
        foreach ($line in [IO.File]::ReadLines($idx)) {
            if (-not $line.Trim()) { continue }
            try {
                $j = $line | ConvertFrom-Json
                $wd = ([string]$j.workDir) -replace '/', '\'
                $wd = $wd -replace '\\+$', ''
                $map[[string]$j.sessionId] = $wd
            } catch { }
        }
    }
    return $map
}

# ---- Incremental file reading (only newly appended bytes are parsed) ----
$script:fileState = @{}
$script:scanCostCacheHits = 0L
$script:scanCostCacheMisses = 0L
$script:scanSavingCacheHits = 0L
$script:scanSavingCacheMisses = 0L
$script:overallRollupCache = $null
$script:overallRollupFingerprint = ''
$script:scanFilesSeen = @{}
$script:overallRollupInvalidated = $false
$script:overallRollupDeltas = @()
$script:sessionMeta = @{}
$script:sourceWatchers = @()
$script:sourceWatchDirty = $false
$script:sourceWatchError = ''
$script:resumeGapSeconds = 60
$script:lastLoopAt = Get-Date
$script:resumeCount = 0L
$script:lastResumeAt = [datetime]::MinValue
$script:resumeScanPending = $false
$script:lastStateCompactionAt = [datetime]::MinValue
$script:autoAuditProcess = $null
$script:autoAuditLastStartedAt = [datetime]::MinValue
$script:autoAuditLastCompletedAt = [datetime]::MinValue
$script:autoAuditLastStatus = ''
$script:autoAuditLastReport = ''
$script:lastAnomalySignature = ''
$script:backupIntegrityProcess = $null
$script:routerCache = $null
$script:routerCacheAt = [datetime]::MinValue
$script:routerRefreshRequested = $false
$script:stateDirty = $false
$script:stateSaveIntervalSeconds = 60
$script:workerMemoryHardLimitMB = 1536
$script:lastStateSaveAt = [datetime]::MinValue
$script:lastStateCheckpointed = $false
$script:notifyLevel = 0
$script:notifyMonth = ''
$script:pricingHistoryVersions = @()
$script:pricingVersion = $null
$stateFile = Join-Path $OutDir 'monitor-state.json'
$NotesFile = Join-Path $OutDir 'heatmap-notes.json'
$UiFile = Join-Path $OutDir 'heatmap-config.json'
$HistoryFile = Join-Path $OutDir 'history.json'
$SnapshotFile = Join-Path $OutDir 'snapshot.json'
$ScanLogFile = Join-Path $OutDir 'monitor.log'
$AutoAuditStateFile = Join-Path $OutDir 'auto-audit-state.json'
$BackupIntegrityStateFile = Join-Path $OutDir 'backup-integrity-audit.json'
$LedgerFile = Join-Path $OutDir 'usage-ledger.sqlite'
$LedgerScript = Join-Path $OutDir 'token-ledger.js'
function Write-ScanLog([string]$msg) {
    try {
        $line = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss') + ' ' + $msg
        [IO.File]::AppendAllText($ScanLogFile, $line + "`n", [Text.UTF8Encoding]::new($false))
        if ((Get-Item $ScanLogFile).Length -gt 1MB) { Move-Item -LiteralPath $ScanLogFile -Destination "$ScanLogFile.1" -Force }
    } catch { }
}

function Invoke-UsageLedgerCommand([string]$command, [string]$argument = '') {
    if (-not (Test-Path -LiteralPath $LedgerScript -PathType Leaf) -or -not (Test-Path -LiteralPath $LedgerFile -PathType Leaf)) { return $null }
    $tempOutput = Join-Path $OutDir ("ledger-output-$PID-" + [guid]::NewGuid().ToString('N') + '.json')
    try {
        $node = Get-Command node -ErrorAction SilentlyContinue
        if (-not $node) { throw 'node 不可用，无法读取事件账本' }
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $node.Source; $args = @('"' + $LedgerScript + '"', $command, '"' + $LedgerFile + '"'); if ($argument) { $args += ('"' + $argument + '"') }; $args += ('"' + $tempOutput + '"'); $psi.Arguments = [string]::Join(' ', $args)
        $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
        $proc = [Diagnostics.Process]::Start($psi); $outTask = $proc.StandardOutput.ReadToEndAsync(); $errTask = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit(15000)) { try { $proc.Kill() } catch { }; throw '事件账本查询超时' }
        [void]$outTask.Result; $errText = [string]$errTask.Result
        if ($proc.ExitCode -ne 0) { throw ($errText.Trim() -or '事件账本查询失败') }
        if (-not (Test-Path -LiteralPath $tempOutput)) { throw '事件账本查询没有返回结果' }
        return ([IO.File]::ReadAllText($tempOutput, [Text.Encoding]::UTF8) | ConvertFrom-Json)
    } catch { Write-ScanLog "ledger command failed command=$command error=$($_.Exception.Message)"; return $null }
    finally { Remove-Item -LiteralPath $tempOutput -Force -ErrorAction SilentlyContinue }
}

function Invoke-UsageLedgerSync([object[]]$records, [string]$generatedAt, [bool]$Incremental = $false) {
    if (-not (Test-Path -LiteralPath $LedgerScript -PathType Leaf)) { return $null }
    $tempInput = Join-Path $OutDir ("ledger-input-$PID-" + [guid]::NewGuid().ToString('N') + '.json')
    $tempOutput = Join-Path $OutDir ("ledger-output-$PID-" + [guid]::NewGuid().ToString('N') + '.json')
    $scanId = [guid]::NewGuid().ToString('N')
    try {
        [IO.File]::WriteAllText($tempInput, (@{ scanId = $scanId; generatedAt = $generatedAt; incremental = $Incremental; records = @($records) } | ConvertTo-Json -Depth 8 -Compress), [Text.UTF8Encoding]::new($false))
        $node = Get-Command node -ErrorAction SilentlyContinue
        if (-not $node) { throw 'node 不可用，无法更新事件账本' }
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $node.Source; $psi.Arguments = ('"' + $LedgerScript + '" sync "' + $LedgerFile + '" "' + $tempInput + '" "' + $tempOutput + '"')
        $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
        $proc = [Diagnostics.Process]::Start($psi)
        $outTask = $proc.StandardOutput.ReadToEndAsync(); $errTask = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit(30000)) { try { $proc.Kill() } catch { }; throw '事件账本同步超时' }
        [void]$outTask.Result; $errText = [string]$errTask.Result
        if ($proc.ExitCode -ne 0) { throw ($errText.Trim() -or '事件账本同步失败') }
        if (-not (Test-Path -LiteralPath $tempOutput)) { throw '事件账本没有返回结果' }
        return ([IO.File]::ReadAllText($tempOutput, [Text.Encoding]::UTF8) | ConvertFrom-Json)
    } catch { Write-ScanLog "ledger sync failed: $($_.Exception.Message)"; return $null }
    finally { Remove-Item -LiteralPath $tempInput,$tempOutput -Force -ErrorAction SilentlyContinue }
}

. (Join-Path $OutDir 'monitor-runtime.ps1')
. (Join-Path $OutDir 'monitor-worker-protocol.ps1')
Load-AutoAuditState

function Get-LogBoundaryHash([string]$path, [long]$position) {
    $stream = [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite')
    try {
        if ($position -lt 0 -or $stream.Length -lt $position) { return '' }
        $buffer = New-Object byte[] 65536
        $remaining = $position
        $hash = [Security.Cryptography.SHA256]::Create()
        try {
            while ($remaining -gt 0) {
                $count = [int][math]::Min([long]$buffer.Length, $remaining)
                $n = $stream.Read($buffer, 0, $count)
                if ($n -le 0) { return '' }
                [void]$hash.TransformBlock($buffer, 0, $n, $buffer, 0)
                $remaining -= $n
            }
            [void]$hash.TransformFinalBlock([byte[]]::new(0), 0, 0)
            return [Convert]::ToBase64String($hash.Hash)
        } finally { $hash.Dispose() }
    } finally { $stream.Dispose() }
}

function Read-KimiFile($f, $projects) {
    $path = $f.FullName
    $len = [long]$f.Length
    $sessionDir = Split-Path $f.DirectoryName -Parent
    if ((Split-Path $sessionDir -Leaf) -eq 'agents') { $sessionDir = Split-Path $sessionDir -Parent }
    $session = Split-Path $sessionDir -Leaf
    $project = if ($projects.ContainsKey($session)) { $projects[$session] } else { '' }

    # 会话元数据：标题（state.json）+ 项目目录，供界面展示
    $meta = @{ title = ''; project = $project }
    $stateJson = Join-Path $sessionDir 'state.json'
    if (Test-Path $stateJson) {
        try {
            $st = Get-Content $stateJson -Raw -Encoding UTF8 | ConvertFrom-Json
            if ($st.title) { $meta.title = [string]$st.title }
        } catch { }
    }
    $script:sessionMeta[$session] = $meta

    $writeTicks = $f.LastWriteTimeUtc.Ticks
    $creationTicks = $f.CreationTimeUtc.Ticks
    $cached = if ($script:fileState.ContainsKey($path)) { $script:fileState[$path] } else { $null }
    $sameFile = $cached -and -not $cached.archived -and (-not $cached.creationTicks -or $cached.creationTicks -eq $creationTicks)
    if ($sameFile -and $cached.size -eq $len -and (-not $cached.writeTicks -or $cached.writeTicks -eq $writeTicks)) {
        if ([string]$cached.project -ne [string]$project) {
            foreach ($r in @($cached.recs)) { $r.project = $project }
            $cached.project = $project
            $cached.heatmapRollup = $null
            $cached.heatmapRollupFingerprint = ''
            $cached.heatmapRollupCount = 0
            $cached.heatmapRollupAppendStart = -1
            $script:overallRollupInvalidated = $true
            $script:recordChanges[$path] = @{ mode = 'replace' }
            $script:stateDirty = $true
        }
        if (Ensure-UsageRecordSession ([object[]]$cached.recs) $session) {
            $cached.heatmapRollup = $null
            $cached.heatmapRollupFingerprint = ''
            $cached.heatmapRollupCount = 0
            $cached.heatmapRollupAppendStart = -1
            $script:overallRollupInvalidated = $true
            $script:recordChanges[$path] = @{ mode = 'replace' }
            $script:stateDirty = $true
        }
        if (-not $cached.writeTicks -or -not $cached.creationTicks -or -not $cached.boundaryHash) {
            $cached.writeTicks = $writeTicks; $cached.creationTicks = $creationTicks; $cached.kind = 'kimi'
            $cached.boundaryHash = Get-LogBoundaryHash $path ([long]$cached.pos)
            $cached.hashVersion = 2
            $script:recordChanges[$path] = @{ mode = 'replace' }
            $script:stateDirty = $true
        }
        if (Ensure-UsageRecordEventIds ([object[]]$cached.recs)) {
            $script:recordChanges[$path] = @{ mode = 'replace' }
            $script:stateDirty = $true
        }
        return $cached.recs
    }
    $recs = [System.Collections.Generic.List[object]]::new()
    $invalidRecords = 0
    $eventIdsChanged = $false
    $sessionChanged = $false
    $startPos = 0L
    if ($sameFile -and [string]$cached.project -eq [string]$project -and $len -gt $cached.size -and $len -ge $cached.pos -and $cached.hashVersion -eq 2 -and $cached.boundaryHash) {
        $boundaryHash = Get-LogBoundaryHash $path ([long]$cached.pos)
        if ($boundaryHash -and $boundaryHash -eq $cached.boundaryHash) {
            if (Ensure-UsageRecordEventIds ([object[]]$cached.recs)) {
                $eventIdsChanged = $true
                $script:stateDirty = $true
            }
            if (Ensure-UsageRecordSession ([object[]]$cached.recs) $session) {
                $sessionChanged = $true
                $script:overallRollupInvalidated = $true
                $script:stateDirty = $true
            }
            foreach ($record in @($cached.recs)) { $recs.Add($record) }
            $startPos = [long]$cached.pos
        }
    }
    if ($startPos -gt 0) { $invalidRecords = if ($cached.invalidRecordsKnown) { [int]$cached.invalidRecords } else { $null } }

    $fs = [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite')
    $fs.Position = $startPos
    $sr = New-Object IO.StreamReader($fs, [Text.Encoding]::UTF8)
    $lineNumber = 0L
    $recordOrdinal = [long]$recs.Count
    $pendingLine = $null
    try {
        while ($null -ne ($line = $sr.ReadLine())) {
            $lineNumber++
            if ($null -ne $pendingLine) {
                if ($pendingLine.Contains('"type":"usage.record"')) {
                    try { $j = $pendingLine | ConvertFrom-Json } catch { if ($null -ne $invalidRecords) { $invalidRecords++ }; $j = $null }
                    if ($j) {
                        if (-not $j.usage) { if ($null -ne $invalidRecords) { $invalidRecords++ } }
                        else {
                            try {
                                $dt = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$j.time).LocalDateTime
                                $recs.Add([pscustomobject]@{
                                    eventId = "record:$recordOrdinal"; tool = 'Kimi Code'; sourceFile = $path; model = [string]$j.model; day = $dt.ToString('yyyy-MM-dd'); hour = $dt.ToString('HH')
                                    ts = [long]$j.time
                                    session = $session; project = $project
                                    input = [long]$j.usage.inputOther; output = [long]$j.usage.output
                                    cacheRead = [long]$j.usage.inputCacheRead; cacheWrite = [long]$j.usage.inputCacheCreation
                                })
                                $recordOrdinal++
                            } catch { if ($null -ne $invalidRecords) { $invalidRecords++ } }
                        }
                    }
                }
            }
            $pendingLine = $line
        }
    } finally {
        $sr.Close(); $fs.Close()
    }
    $tail = [IO.File]::Open($path, 'Open', 'Read', 'Read')
    try {
        $tail.Position = [math]::Max(0L, $len - 1L)
        $lastByte = if ($len -gt 0) { $tail.ReadByte() } else { 10 }
    } finally { $tail.Close() }
    if ($null -ne $pendingLine -and $lastByte -eq 10) {
        if ($pendingLine.Contains('"type":"usage.record"')) {
            try { $j = $pendingLine | ConvertFrom-Json } catch { if ($null -ne $invalidRecords) { $invalidRecords++ }; $j = $null }
            if ($j) {
                if (-not $j.usage) { if ($null -ne $invalidRecords) { $invalidRecords++ } }
                else {
                    try {
                        $dt = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$j.time).LocalDateTime
                        $recs.Add([pscustomobject]@{
                            eventId = "record:$recordOrdinal"; tool = 'Kimi Code'; sourceFile = $path; model = [string]$j.model; day = $dt.ToString('yyyy-MM-dd'); hour = $dt.ToString('HH')
                            ts = [long]$j.time
                            session = $session; project = $project
                            input = [long]$j.usage.inputOther; output = [long]$j.usage.output
                            cacheRead = [long]$j.usage.inputCacheRead; cacheWrite = [long]$j.usage.inputCacheCreation
                        })
                        $recordOrdinal++
                    } catch { if ($null -ne $invalidRecords) { $invalidRecords++ } }
                }
            }
        }
    }
    if ($startPos -eq 0 -and $cached -and -not $cached.archived) { Copy-UsageCostMetadata @($cached.recs) ([object[]]$recs.ToArray()) ([string]$cfg.priceUpdatedAt) }
    $newPos = if ($lastByte -eq 10) { $len } else { $len - [Text.Encoding]::UTF8.GetByteCount([string]$pendingLine) }
    $heatmapRollup = $null; $heatmapRollupFingerprint = ''; $heatmapRollupCount = 0; $heatmapRollupAppendStart = -1
    if ($startPos -gt 0 -and $cached.heatmapRollup -and [string]$cached.project -eq [string]$project) {
        $heatmapRollup = $cached.heatmapRollup
        $heatmapRollupFingerprint = [string]$cached.heatmapRollupFingerprint
        $heatmapRollupCount = [int]$cached.heatmapRollupCount
        $heatmapRollupAppendStart = @($cached.recs).Count
    }
    if ($startPos -eq 0 -or -not $heatmapRollup) { $script:overallRollupInvalidated = $true }
    $changeMode = if ($eventIdsChanged -or $sessionChanged) { 'replace' } elseif ($startPos -gt 0 -and $cached -and -not $cached.archived) { 'append' } elseif ($cached -and -not $cached.archived) { 'replace' } else { 'add' }
    $script:recordChanges[$path] = @{ mode = $changeMode; appendStart = $(if ($changeMode -eq 'append') { @($cached.recs).Count } else { 0 }) }
    $invalidRecordsKnown = ($null -ne $invalidRecords)
    $script:fileState[$path] = @{ size = $len; pos = $newPos; recs = $recs.ToArray(); invalidRecords = $invalidRecords; invalidRecordsKnown = $invalidRecordsKnown; kind = 'kimi'; project = $project; writeTicks = $writeTicks; creationTicks = $creationTicks; boundaryHash = (Get-LogBoundaryHash $path $newPos); hashVersion = 2; heatmapRollup = $heatmapRollup; heatmapRollupFingerprint = $heatmapRollupFingerprint; heatmapRollupCount = $heatmapRollupCount; heatmapRollupAppendStart = $heatmapRollupAppendStart }
    $script:stateDirty = $true
    return ,$recs.ToArray()
}

function Assert-HistoryFileReadable {
    if (-not (Test-Path -LiteralPath $HistoryFile -PathType Leaf)) { return }
    try {
        $historyObject = [IO.File]::ReadAllText($HistoryFile, [Text.Encoding]::UTF8) | ConvertFrom-Json
        if ($null -eq $historyObject -or $historyObject -isnot [pscustomobject]) { throw '历史文件不是有效对象' }
        foreach ($property in $historyObject.PSObject.Properties) {
            $value = $property.Value
            if ($null -eq $value -or $null -eq $value.PSObject.Properties['tokens'] -or $null -eq $value.PSObject.Properties['requests'] -or $null -eq $value.PSObject.Properties['costCny']) { throw "历史记录 $($property.Name) 不完整" }
        }
    } catch { throw "历史文件读取失败，未覆盖原文件：$($_.Exception.Message)" }
}

function Invoke-Scan {
    Assert-HistoryFileReadable
    $scanSw = [Diagnostics.Stopwatch]::StartNew()
    Write-ScanLog 'scan start'
    $script:lastStateCheckpointed = $false
    $records = @()
    $script:scanCostCacheHits = 0L
    $script:scanCostCacheMisses = 0L
    $script:scanSavingCacheHits = 0L
    $script:scanSavingCacheMisses = 0L
    $script:scanFilesSeen = @{}
    $script:sessionMeta = @{}
    $script:recordChanges = @{}
    $script:recordTransferForceFull = $false
    $script:filesKnownBeforeScan = @{}
    foreach ($knownPath in @($script:fileState.Keys)) {
        if (-not $script:fileState[$knownPath].archived) { $script:filesKnownBeforeScan[[string]$knownPath] = $true }
    }
    $script:rollupsRebuiltNewFiles = 0
    $script:rollupsRebuiltExistingFiles = 0
    $script:rollupsArchivedFiles = 0
    $previousRollupFingerprint = [string]$script:overallRollupFingerprint
    $script:overallRollupInvalidated = $false
    $projects = Get-SessionProjects
    $cfg = Get-MonitorConfig
    if ($script:configError) { throw "配置读取失败，保留上次数据：$($script:configError)" }
    $script:sourceWatchReconcileSeconds = [int]$cfg.sourceInventoryReconcileSeconds
    $script:stateSaveIntervalSeconds = [int]$cfg.stateSaveIntervalSeconds
    $script:workerMemoryHardLimitMB = [long]$cfg.workerMemoryHardLimitMB
    $script:resumeGapSeconds = [int]$cfg.resumeGapSeconds
    $script:sourceWatchEnabled = [bool]$cfg.sourceChangeWatchEnabled
    $script:sourceWatchScanAll = $false
    $basePricingFingerprint = [string]$script:costCachePricingFingerprint
    $versionFingerprint = "$basePricingFingerprint|$($cfg.priceUpdatedAt)|$($cfg.priceEffectiveFrom)|$($cfg.pricingVersion)"
    $script:pricingVersion = Ensure-PricingHistoryVersion $cfg $versionFingerprint
    $script:costCachePricingFingerprint = "$basePricingFingerprint|$($script:pricingVersion.fingerprint)|$($cfg.pricingHistoryMode)"
    $cfg | Add-Member -Force -NotePropertyName basePricingFingerprint -NotePropertyValue $basePricingFingerprint
    $cfg | Add-Member -Force -NotePropertyName priceCachePricingFingerprint -NotePropertyValue $script:costCachePricingFingerprint
    $cfg | Add-Member -Force -NotePropertyName pricingHistoryVersions -NotePropertyValue @($script:pricingHistoryVersions)
    $script:pricingHistorySummary = Get-PricingHistorySummary ([string]$script:pricingVersion.fingerprint) $cfg
    try { [void](Load-UsageSourceAdapters $cfg.sources) }
    catch { throw "配置读取失败，来源配置无效：$($_.Exception.Message)" }
    $adapters = @(Get-UsageSourceAdapters)
    [void](Set-UsageSourceWatchers $adapters ([bool]$cfg.sourceChangeWatchEnabled))
    Read-UsageSourceWatchEvents
    $script:sourceWatchScanAll = [bool]$script:sourceWatchDirty
    $script:sourceWatchDirty = $false
    $script:sourceWatchSignalWritten = $false
    $script:scanRoots = @($adapters | ForEach-Object { [string]$_.root })
    $script:scanIncompleteRoots = @()
    $script:scanSourceDiagnostics = @()
    foreach ($adapter in $adapters) {
        $root = [string]$adapter.root
        $sourceSw = [Diagnostics.Stopwatch]::StartNew()
        $source = [ordered]@{ id = [string]$adapter.id; tool = [string]$adapter.tool; optional = [bool]$adapter.optional; rootPresent = (Test-Path -LiteralPath $root -PathType Container); status = 'ok'; files = 0; inventoryMode = ''; cachedFiles = 0; records = 0; invalidRecords = 0; invalidRecordsKnown = $true; failedFiles = 0; elapsedMs = 0; error = '' }
        if (-not $adapter.enabled) {
            $source.inventoryMode = 'disabled'
            $script:sourceInventoryModes[[string]$adapter.id] = 'disabled'
            $source.status = 'disabled'
            $source.error = '来源已在配置中停用；历史记录归档'
            $source.elapsedMs = $sourceSw.ElapsedMilliseconds
            $script:scanSourceDiagnostics += $source
            continue
        }
        if (-not $source.rootPresent) {
            if ($PersistentWorker) { [void](Get-UsageSourceFiles $adapter $false); $source.inventoryMode = [string]$script:sourceInventoryModes[[string]$adapter.id] }
            else { $source.inventoryMode = 'missing'; $script:sourceInventoryModes[[string]$adapter.id] = 'missing' }
            $source.status = 'missing'
            $source.error = '来源目录不存在或未安装；已有记录归档'
            $source.elapsedMs = $sourceSw.ElapsedMilliseconds
            $script:scanSourceDiagnostics += $source
            continue
        }
        try {
            $files = if ($PersistentWorker) { @(Get-UsageSourceFiles $adapter ([bool]$source.rootPresent)) } else { @(Get-ChildItem -LiteralPath $root -Recurse -Filter ([string]$adapter.filter) -ErrorAction Stop) }
            $source.inventoryMode = if ($PersistentWorker) { [string]$script:sourceInventoryModes[[string]$adapter.id] } else { 'full' }
            $source.files = $files.Count
            foreach ($file in $files) {
                $script:scanFilesSeen[$file.FullName] = $true
                try {
                    $parser = [string]$adapter.parser
                    $parsed = & $parser $file $projects
                    if ($null -eq $parsed) { $parsed = @() }
                    elseif ($parsed -is [array] -and $parsed.Count -eq 1 -and $parsed[0] -is [array]) { $parsed = $parsed[0] }
                    elseif ($parsed -isnot [array]) { $parsed = @($parsed) }
                    foreach ($record in $parsed) {
                        if (-not $record -or [string]$record.tool -ne [string]$adapter.tool) { throw "来源适配器 $($adapter.id) 返回了无效统一记录" }
                    }
                    $records += $parsed
                    $source.records += $parsed.Count
                    if ($script:fileState.ContainsKey($file.FullName)) { if (-not $script:fileState[$file.FullName].invalidRecordsKnown) { $source.invalidRecordsKnown = $false } else { $source.invalidRecords += [int]$script:fileState[$file.FullName].invalidRecords } }
                } catch {
                    $source.failedFiles++
                    $source.status = 'partial'
                    if (-not $source.error) { $source.error = '一个或多个文件读取/解析失败' }
                    Write-ScanLog ("source file error id={0} file={1}: {2}" -f $adapter.id, $file.Name, $_.Exception.Message)
                    if ($script:fileState.ContainsKey($file.FullName) -and -not $script:fileState[$file.FullName].archived) {
                        $cachedRecords = @($script:fileState[$file.FullName].recs)
                        $records += $cachedRecords
                        $source.records += $cachedRecords.Count
                        $source.cachedFiles++
                        if (-not $script:fileState[$file.FullName].invalidRecordsKnown) { $source.invalidRecordsKnown = $false } else { $source.invalidRecords += [int]$script:fileState[$file.FullName].invalidRecords }
                    }
                }
            }
        } catch {
            $source.status = 'error'
            $source.failedFiles++
            $source.error = '来源目录无法枚举；本轮沿用已缓存记录'
            $script:scanIncompleteRoots += $root
            Write-ScanLog ("source enumeration error id={0}: {1}" -f $adapter.id, $_.Exception.Message)
            foreach ($path in @($script:fileState.Keys)) {
                $prefix = $root.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
                if (-not [string]$path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) -or $script:fileState[$path].archived) { continue }
                $script:scanFilesSeen[$path] = $true
                $cachedRecords = @($script:fileState[$path].recs)
                $records += $cachedRecords
                $source.records += $cachedRecords.Count
                $source.cachedFiles++
                if (-not $script:fileState[$path].invalidRecordsKnown) { $source.invalidRecordsKnown = $false } else { $source.invalidRecords += [int]$script:fileState[$path].invalidRecords }
            }
        }
        if (-not $source.invalidRecordsKnown) { $source.invalidRecords = $null }
        $source.elapsedMs = $sourceSw.ElapsedMilliseconds
        $script:scanSourceDiagnostics += $source
    }
    Write-ScanLog ("scan adapters={0} files={1}" -f $adapters.Count,$script:scanFilesSeen.Count)

    foreach ($path in @($script:fileState.Keys)) {
        $underScannedRoot = $false
        $incompleteRoot = $false
        foreach ($scanRoot in $script:scanRoots) {
            $prefix = $scanRoot.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
            if ([string]$path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
                $underScannedRoot = $true
                if ($script:scanIncompleteRoots -contains $scanRoot) { $incompleteRoot = $true }
                break
            }
        }
        $shouldArchive = (-not $underScannedRoot) -or ($underScannedRoot -and -not $incompleteRoot -and -not $script:scanFilesSeen.ContainsKey([string]$path))
        if ($shouldArchive -and -not $script:fileState[$path].archived) {
            $script:fileState[$path].archived = $true
            $script:fileState[$path].archivedAt = (Get-Date).ToString('o')
            $script:recordChanges[[string]$path] = @{ mode = 'remove' }
            if ($script:filesKnownBeforeScan.ContainsKey([string]$path)) { $script:rollupsArchivedFiles++ }
            $script:overallRollupInvalidated = $true
            $script:stateDirty = $true
        }
    }
    Write-ScanLog ("scan sources elapsed={0}ms" -f $scanSw.ElapsedMilliseconds)
    # Aggregate
    $today = (Get-Date).ToString('yyyy-MM-dd')
    $baseRollupStart = $scanSw.ElapsedMilliseconds
    $rollupFingerprint = "$($script:costCachePricingFingerprint)|overall-v6"
    $script:recordTransferForceFull = (-not $script:overallRollupCache -or $previousRollupFingerprint -ne $rollupFingerprint)
    $overallReusable = $script:overallRollupCache -and $script:overallRollupFingerprint -eq $rollupFingerprint -and -not $script:overallRollupInvalidated
    $rollupDeltas = @()
    $newFileRollups = @()
    $rollupsRebuilt = 0; $rollupsExtended = 0; $rollupsReused = 0; $rollupPricingMs = 0.0; $rollupsRebuiltPricingModels = 0
    foreach ($path in @($script:fileState.Keys)) {
        if (-not (Test-Path -LiteralPath $path)) { continue }
        $file = $script:fileState[$path]
        $recordCount = @($file.recs).Count
        if (-not $file.heatmapRollup -or [string]$file.heatmapRollupFingerprint -ne $rollupFingerprint) {
            $file.heatmapRollup = New-HeatmapFileRollup -records ([object[]]@($file.recs)) -cfg $cfg
            $file.heatmapRollupFingerprint = $rollupFingerprint
            $file.heatmapRollupCount = $recordCount
            $file.heatmapRollupAppendStart = -1
            $script:stateDirty = $true
            $rollupsRebuilt++
            if ($script:filesKnownBeforeScan.ContainsKey([string]$path)) { $script:rollupsRebuiltExistingFiles++ } else { $script:rollupsRebuiltNewFiles++; $newFileRollups += ,$file.heatmapRollup }
            $rollupsRebuiltPricingModels += [int]$file.heatmapRollup.pricingModels
            $rollupPricingMs += [double]$file.heatmapRollup.pricingElapsedMs
        } elseif ([int]$file.heatmapRollupAppendStart -ge 0 -and [int]$file.heatmapRollupAppendStart -le $recordCount) {
            $appendStart = [int]$file.heatmapRollupAppendStart
            if ($appendStart -lt $recordCount) {
                $deltaRecords = @($file.recs[$appendStart..($recordCount - 1)])
                $deltaRollup = New-HeatmapFileRollup -records ([object[]]$deltaRecords) -cfg $cfg
                $file.heatmapRollup = ConvertTo-RollupData $file.heatmapRollup
                Merge-RollupData $file.heatmapRollup $deltaRollup
                $file.heatmapRollup.pricingElapsedMs = [double]$deltaRollup.pricingElapsedMs
                $rollupDeltas += ,$deltaRollup
                $rollupsRebuiltPricingModels += [int]$deltaRollup.pricingModels
                $rollupPricingMs += [double]$deltaRollup.pricingElapsedMs
                $rollupsExtended++
            } else { $rollupsReused++ }
            $file.heatmapRollupCount = $recordCount
            $file.heatmapRollupAppendStart = -1
            $script:stateDirty = $true
        } elseif ([int]$file.heatmapRollupCount -ne $recordCount) {
            $file.heatmapRollup = New-HeatmapFileRollup -records ([object[]]@($file.recs)) -cfg $cfg
            $file.heatmapRollupCount = $recordCount
            $file.heatmapRollupAppendStart = -1
            $script:stateDirty = $true
            $rollupsRebuilt++
            if ($script:filesKnownBeforeScan.ContainsKey([string]$path)) { $script:rollupsRebuiltExistingFiles++ } else { $script:rollupsRebuiltNewFiles++; $newFileRollups += ,$file.heatmapRollup }
            $rollupsRebuiltPricingModels += [int]$file.heatmapRollup.pricingModels
            $rollupPricingMs += [double]$file.heatmapRollup.pricingElapsedMs
        } else { $rollupsReused++ }
    }
    if ($script:rollupsRebuiltExistingFiles -gt 0 -or $script:rollupsArchivedFiles -gt 0) { $script:recordTransferForceFull = $true }
    $fullMergeMs = 0.0
    $incrementalMergeMs = 0.0
    $incrementalMergeFiles = 0
    if ($overallReusable -and $rollupsRebuilt -eq 0) {
        $mergedRollup = if ($ParentCommit) { $script:overallRollupCache } else { ConvertTo-RollupData $script:overallRollupCache }
        foreach ($delta in $rollupDeltas) { Merge-RollupData $mergedRollup $delta }
    } elseif ($script:overallRollupCache -and $script:overallRollupFingerprint -eq $rollupFingerprint -and $rollupsRebuiltExistingFiles -eq 0 -and $rollupsArchivedFiles -eq 0 -and $rollupsRebuilt -eq $rollupsRebuiltNewFiles) {
        $incrementalMergeStart = $scanSw.ElapsedMilliseconds
        $mergedRollup = if ($ParentCommit) { $script:overallRollupCache } else { ConvertTo-RollupData $script:overallRollupCache }
        foreach ($delta in $rollupDeltas) { Merge-RollupData $mergedRollup $delta }
        foreach ($newRollup in $newFileRollups) { Merge-RollupData $mergedRollup $newRollup; $incrementalMergeFiles++ }
        $incrementalMergeMs = $scanSw.ElapsedMilliseconds - $incrementalMergeStart
    } else {
        $fullMergeStart = $scanSw.ElapsedMilliseconds
        $mergedRollup = New-HeatmapFileRollup -records ([object[]]@()) -cfg $cfg
        foreach ($path in @($script:fileState.Keys)) {
            $file = $script:fileState[$path]
            if (-not $file.archived -and $file.heatmapRollup) { Merge-RollupData $mergedRollup (ConvertTo-RollupData $file.heatmapRollup) }
        }
        $fullMergeMs = $scanSw.ElapsedMilliseconds - $fullMergeStart
    }
    $actualRecordMutation = $false
    foreach ($changedPath in @($script:recordChanges.Keys)) {
        $change = $script:recordChanges[$changedPath]; $file = $script:fileState[$changedPath]
        if (-not $file) { $actualRecordMutation = $true; break }
        if ([string]$change.mode -eq 'append') { if ([int]$change.appendStart -lt @($file.recs).Count) { $actualRecordMutation = $true; break } }
        elseif ([string]$change.mode -eq 'add') { if (@($file.recs).Count -gt 0) { $actualRecordMutation = $true; break } }
        else { $actualRecordMutation = $true; break }
    }
    $rollupChanged = (-not $overallReusable) -or $rollupsRebuilt -gt 0 -or $actualRecordMutation -or $script:rollupsArchivedFiles -gt 0
    $script:overallRollupCache = $mergedRollup
    $script:overallRollupFingerprint = $rollupFingerprint
    $script:overallRollupInvalidated = $false
    if ($rollupChanged) { $script:stateDirty = $true }
    $total = $mergedRollup.total
    $byTool = $mergedRollup.byTool; $byModel = $mergedRollup.byModel; $byDay = $mergedRollup.byDay
    $bySession = $mergedRollup.bySession; $byProject = $mergedRollup.byProject
    Write-ScanLog ("scan aggregate elapsed={0}ms rebuiltFiles={1} newFiles={2} extendedFiles={3} reusedFiles={4} pricing={5}ms pricingModelsResolved={6} fullMerge={7}ms incrementalMerge={8}ms incrementalMergeFiles={9} globalCacheHit={10}" -f ($scanSw.ElapsedMilliseconds - $baseRollupStart), $rollupsRebuilt, $rollupsRebuiltNewFiles, $rollupsExtended, $rollupsReused, [math]::Round($rollupPricingMs,1), $rollupsRebuiltPricingModels, $fullMergeMs, $incrementalMergeMs, $incrementalMergeFiles, [bool]($overallReusable -and $rollupsRebuilt -eq 0))
    $todayRec = if ($byDay.ContainsKey($today)) { $byDay[$today] } else { New-Rec }

    # 今日分时段用量（24 小时）
    $hours = @()
    for ($h = 0; $h -lt 24; $h++) { $hours += 0L }
    if ($mergedRollup.hourDay.ContainsKey($today)) {
        foreach ($hour in $mergedRollup.hourDay[$today].Keys) { $hours[[int]$hour] = [long]$mergedRollup.hourDay[$today][$hour] }
    }

    $days = @()
    for ($i = 29; $i -ge 0; $i--) {
        $d = (Get-Date).Date.AddDays(-$i).ToString('yyyy-MM-dd')
        $rec = if ($byDay.ContainsKey($d)) { $byDay[$d] } else { New-Rec }
        $days += [pscustomobject]@{ day = $d; total = ($rec.input + $rec.output + $rec.cacheRead + $rec.cacheWrite) }
    }

    # 热力图：近 182 天按天 + 近 28 天按星期×小时 + 项目/模型矩阵
    $notes = Read-HeatmapNotes
    $ui = Read-HeatmapUi
    $script:hideTitles = [bool]$ui.hideSessionTitles
    $dayCost = @{}
    $dayCurrentCostCny = @{}
    $dayFirstCostCny = @{}
    $dayModelTokens = @{}
    $projDay = @{}
    $modelDay = @{}
    $projDayCost = @{}
    $modelDayCost = @{}
    $heatHours = @()
    for ($wd = 0; $wd -lt 7; $wd++) {
        $row = @()
        for ($h = 0; $h -lt 24; $h++) { $row += 0L }
        $heatHours += ,$row
    }
    $hourCutoff = (Get-Date).Date.AddDays(-27)
    $cumByGroup = [ordered]@{}
    $cacheSavingCny = [double]$mergedRollup.cacheSavingCny
    $heatAggregateStarted = $scanSw.ElapsedMilliseconds
    $heatmapRollup = $mergedRollup
    foreach ($day in $heatmapRollup.hourDay.Keys) {
        $dt = [datetime]::MinValue
        if (-not [datetime]::TryParseExact([string]$day, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$dt)) { continue }
        if ($dt -lt $hourCutoff) { continue }
        $wd = (([int]$dt.DayOfWeek + 6) % 7)
        foreach ($hour in $heatmapRollup.hourDay[$day].Keys) { $heatHours[$wd][[int]$hour] += [long]$heatmapRollup.hourDay[$day][$hour] }
    }
    $dayCurrentCostCny = $heatmapRollup.dayCurrentCostCny
    $dayFirstCostCny = $heatmapRollup.dayFirstCostCny
    $dayCost = if ([string]$cfg.pricingHistoryMode -eq 'preserve-first') { $dayFirstCostCny } else { $dayCurrentCostCny }
    $dayModelTokens = $heatmapRollup.dayModelTokens
    $projDay = $heatmapRollup.projectDay
    $modelDay = $heatmapRollup.modelDay
    $projDayCost = $heatmapRollup.projectDayCost
    $modelDayCost = $heatmapRollup.modelDayCost
    $projDayRequests = $heatmapRollup.projectDayRequests
    $modelDayRequests = $heatmapRollup.modelDayRequests
    $cumByGroup = [ordered]@{}
    foreach ($id in $heatmapRollup.groups.Keys) { $cumByGroup[$id] = $heatmapRollup.groups[$id] }
    $cacheSavingCny = [double]$heatmapRollup.cacheSavingCny
    $heatAggregateMs = $scanSw.ElapsedMilliseconds - $heatAggregateStarted
    Write-ScanLog ("scan heatmap aggregation elapsed={0}ms pricing={1}ms pricingModels={2} rebuiltFiles={3} extendedFiles={4} reusedFiles={5} costHits={6} costMisses={7} savingHits={8} savingMisses={9}" -f $heatAggregateMs, [math]::Round($rollupPricingMs,1), $rollupsRebuiltPricingModels, $rollupsRebuilt, $rollupsExtended, $rollupsReused, $script:scanCostCacheHits, $script:scanCostCacheMisses, $script:scanSavingCacheHits, $script:scanSavingCacheMisses)
    $heatDaysStarted = $scanSw.ElapsedMilliseconds
    $heatDays = @()
    for ($i = 181; $i -ge 0; $i--) {
        $d = (Get-Date).Date.AddDays(-$i).ToString('yyyy-MM-dd')
        $dayTokens = if ($heatmapRollup.dayTokens.ContainsKey($d)) { [long]$heatmapRollup.dayTokens[$d] } else { 0L }
        $dayRequests = if ($heatmapRollup.dayRequests.ContainsKey($d)) { [long]$heatmapRollup.dayRequests[$d] } else { 0L }
        $main = ''
        $best = -1L
        if ($dayModelTokens.ContainsKey($d)) {
            foreach ($k in $dayModelTokens[$d].Keys) {
                $tokensForModel = [long]$dayModelTokens[$d][$k]
                if ($tokensForModel -gt $best -or ($tokensForModel -eq $best -and $main -and [string]::CompareOrdinal([string]$k, $main) -lt 0)) { $best = $tokensForModel; $main = [string]$k }
            }
        }
        $heatDays += [pscustomobject]@{
            day = $d
            tokens = $dayTokens
            requests = $dayRequests
            costCny = [math]::Round([double]$dayCost[$d], 2)
            mainModel = $main
            note = [string]$notes[$d]
        }
    }

    Write-ScanLog ("scan heatmap day-cells elapsed={0}ms" -f ($scanSw.ElapsedMilliseconds - $heatDaysStarted))
    $heatRowsStarted = $scanSw.ElapsedMilliseconds
    function Build-HeatRows($map, $costMap, $requestMap) {
        $totals = @{}
        foreach ($k in $map.Keys) {
            $s = 0L
            foreach ($v in $map[$k].Values) { $s += [long]$v }
            $totals[$k] = $s
        }
        $top = $totals.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First 6
        $topKeys = @{}
        $rows = @()
        foreach ($e in $top) {
            $topKeys[$e.Key] = $true
            $vals = @()
            $costs = @()
            $requests = @()
            foreach ($h in $heatDays) {
                $vals += [long]$map[$e.Key][$h.day]
                $costs += [math]::Round([double]$costMap[$e.Key][$h.day], 2)
                $requests += [long]$(if ($requestMap -and $requestMap.ContainsKey($e.Key)) { $requestMap[$e.Key][$h.day] } else { 0 })
            }
            $rows += [ordered]@{ name = [string]$e.Key; members = @([string]$e.Key); total = [long]$e.Value; values = $vals; costs = $costs; requests = $requests }
        }
        if ($totals.Count -gt $topKeys.Count) {
            $vals = @()
            $costs = @()
            $requests = @()
            $otherMembers = @($totals.Keys | Where-Object { -not $topKeys.ContainsKey($_) } | ForEach-Object { [string]$_ })
            $sumAll = 0L
            foreach ($h in $heatDays) {
                $sum = 0L
                $csum = 0.0
                $requestSum = 0L
                foreach ($k in $totals.Keys) {
                    if (-not $topKeys.ContainsKey($k)) {
                        $sum += [long]$map[$k][$h.day]
                        $csum += [double]$costMap[$k][$h.day]
                        if ($requestMap -and $requestMap.ContainsKey($k)) { $requestSum += [long]$requestMap[$k][$h.day] }
                    }
                }
                $vals += $sum
                $costs += [math]::Round($csum, 2)
                $requests += $requestSum
                $sumAll += $sum
            }
            $rows += [ordered]@{ name = '其他'; members = $otherMembers; total = $sumAll; values = $vals; costs = $costs; requests = $requests }
        }
        return ,$rows
    }
    $projRows = Build-HeatRows $projDay $projDayCost $projDayRequests
    $modelRows = Build-HeatRows $modelDay $modelDayCost $modelDayRequests
    Write-ScanLog ("scan heatmap rows elapsed={0}ms" -f ($scanSw.ElapsedMilliseconds - $heatRowsStarted))
    Write-ScanLog ("scan heatmap elapsed={0}ms" -f $scanSw.ElapsedMilliseconds)

    $script:pricingHistorySummary = Get-PricingHistorySummary ([string]$script:pricingVersion.fingerprint) $cfg
    $totalValueCny = 0.0
    foreach ($e in $cumByGroup.Values) { $totalValueCny += $e.cny }

    Write-ScanLog ("scan pricing elapsed={0}ms" -f $scanSw.ElapsedMilliseconds)
    $historyStageStart = $scanSw.ElapsedMilliseconds
    $historyNeedsRebuild = (-not $overallReusable) -or $rollupsRebuilt -gt 0 -or $script:rollupsArchivedFiles -gt 0
    $historyDeltaRecords = [System.Collections.Generic.List[object]]::new()
    $historyDeltaApplied = $false
    foreach ($changedPath in @($script:recordChanges.Keys)) {
        $change = $script:recordChanges[$changedPath]; $changedFile = $script:fileState[$changedPath]
        if (-not $changedFile -or [string]$change.mode -notin @('append','add')) { $historyNeedsRebuild = $true; break }
        if ([string]$change.mode -eq 'append') {
            $start = [int]$change.appendStart; $count = @($changedFile.recs).Count
            if ($start -lt 0 -or $start -gt $count) { $historyNeedsRebuild = $true; break }
            if ($start -lt $count) { foreach ($record in @($changedFile.recs[$start..($count - 1)])) { $historyDeltaRecords.Add($record) } }
        } elseif ([string]$change.mode -eq 'add') {
            foreach ($record in @($changedFile.recs)) { $historyDeltaRecords.Add($record) }
        }
    }
    # 历史留存：即使日志被清理也能保留每日总量
    if (-not $historyNeedsRebuild -and $historyDeltaRecords.Count -gt 0 -and $script:recordChanges.Keys.Count -gt 0) {
        try {
            $historyObject = if (Test-Path -LiteralPath $HistoryFile) { [IO.File]::ReadAllText($HistoryFile, [Text.Encoding]::UTF8) | ConvertFrom-Json } else { [pscustomobject]@{} }
            foreach ($record in $historyDeltaRecords) {
                $day = [string]$record.day; if (-not $day) { continue }
                $p = $historyObject.PSObject.Properties[$day]
                $current = if ($p) { $p.Value } else { [pscustomobject]@{tokens=0;requests=0;costCny=0;currentCostCny=0;firstEstimateCostCny=0;pricingVersions=@()} }
                $tokens = [long]($record.input + $record.output + $record.cacheRead + $record.cacheWrite)
                $cost = 0.0; $currentCost = 0.0; $firstCost = 0.0; $priced = $false; $versionId = ''
                if ($record.model) { $c = Get-RecordCost $cfg (Get-RecordGroup $cfg $record.model) $record; $cost=[double]$c[1]; $priced=[bool]$c[2]; $versionId=$(if ($cfg.pricingHistoryMode -eq 'preserve-first' -and $record.firstCostPricingFingerprint) { [string]$record.firstCostPricingFingerprint } else { [string]$script:pricingVersion.fingerprint }); $currentCost=if($record.PSObject.Properties['currentCostCnyValue']){[double]$record.currentCostCnyValue}else{$cost};$fc=Get-FirstRecordCostEstimate $record;$firstCost=if($fc){[double]$fc[1]}else{$cost} }
                $current.tokens=[long]$current.tokens+$tokens;$current.requests=[long]$current.requests+1;$current.costCny=[math]::Round([double]$current.costCny+$cost,2);$current.currentCostCny=[math]::Round([double]$current.currentCostCny+$currentCost,2);$current.firstEstimateCostCny=[math]::Round([double]$current.firstEstimateCostCny+$firstCost,2)
                if ($priced -and $versionId) { $versions=@($current.pricingVersions); if ($versions -notcontains $versionId) { Add-Member -InputObject $current -Force -NotePropertyName pricingVersions -NotePropertyValue @($versions + $versionId) } }; if ($p) { $p.Value=$current } else { $historyObject | Add-Member -NotePropertyName $day -NotePropertyValue $current }
            }
            $historyDays=@($historyObject.PSObject.Properties).Count
            $tmpHist="$HistoryFile.$PID.tmp";[IO.File]::WriteAllText($tmpHist,($historyObject|ConvertTo-Json -Depth 3 -Compress),[Text.UTF8Encoding]::new($false));Move-Item -LiteralPath $tmpHist -Destination $HistoryFile -Force
            $historyDeltaApplied = $true
            Write-ScanLog ("scan history delta elapsed={0}ms records={1}" -f ($scanSw.ElapsedMilliseconds-$historyStageStart),$historyDeltaRecords.Count)
        } catch { $historyNeedsRebuild=$true; Write-ScanLog "scan history delta failed, rebuilding: $($_.Exception.Message)" }
    }
    if (-not $historyNeedsRebuild -and ($historyDeltaRecords.Count -eq 0 -or $historyDeltaApplied)) {
        $historyDays = 0
        try { $historyDays = @(([IO.File]::ReadAllText($HistoryFile, [Text.Encoding]::UTF8) | ConvertFrom-Json).PSObject.Properties).Count }
        catch { throw "历史文件读取失败，未覆盖原文件：$($_.Exception.Message)" }
        Write-ScanLog ("scan history cache hit elapsed={0}ms" -f ($scanSw.ElapsedMilliseconds - $historyStageStart))
    } else { 
    $history = @{}
    if (Test-Path $HistoryFile) {
        try {
            $h = Get-Content $HistoryFile -Raw -Encoding UTF8 | ConvertFrom-Json
            if ($null -eq $h -or $h -isnot [pscustomobject]) { throw '历史文件不是有效对象' }
            foreach ($p in $h.PSObject.Properties) {
                $v = $p.Value
                if ($null -eq $v -or $null -eq $v.PSObject.Properties['tokens'] -or $null -eq $v.PSObject.Properties['requests'] -or $null -eq $v.PSObject.Properties['costCny']) { throw "历史记录 $($p.Name) 不完整" }
                $history[[string]$p.Name] = @{ tokens = [long]$v.tokens; requests = [long]$v.requests; costCny = [double]$v.costCny; currentCostCny = $(if ($null -ne $v.currentCostCny) { [double]$v.currentCostCny } else { [double]$v.costCny }); firstEstimateCostCny = $(if ($null -ne $v.firstEstimateCostCny) { [double]$v.firstEstimateCostCny } else { [double]$v.costCny }); recordedCostCny = $(if ($null -ne $v.recordedCostCny) { [double]$v.recordedCostCny } else { [double]$v.costCny }); recordedPricingFingerprint = [string]$v.recordedPricingFingerprint; recordedEffectiveFrom = [string]$v.recordedEffectiveFrom; pricingVersions = @($v.pricingVersions) }
            }
        } catch { throw "历史文件读取失败，未覆盖原文件：$($_.Exception.Message)" }
    }
    $archivedDays = @{}
    foreach ($path in @($script:fileState.Keys)) {
        if (Test-Path -LiteralPath $path) { continue }
        foreach ($r in @($script:fileState[$path].recs)) {
            $day = [string]$r.day
            if (-not $day) { continue }
            if (-not $archivedDays.ContainsKey($day)) { $archivedDays[$day] = @{ tokens = 0L; requests = 0L; costCny = 0.0; currentCostCny = 0.0; firstEstimateCostCny = 0.0; pricingVersions = @() } }
            $archivedDays[$day].tokens += [long]($r.input + $r.output + $r.cacheRead + $r.cacheWrite)
            $archivedDays[$day].requests++
            if ($r.model) {
                $archivedCost = Get-RecordCost $cfg (Get-RecordGroup $cfg $r.model) $r
                $archivedDays[$day].costCny += [double]$archivedCost[1]
                $archivedDays[$day].currentCostCny += [double]$(if ($r.PSObject.Properties['currentCostCnyValue']) { $r.currentCostCnyValue } else { $archivedCost[1] })
                $firstCost = Get-FirstRecordCostEstimate $r
                $archivedDays[$day].firstEstimateCostCny += [double]$(if ($firstCost) { $firstCost[1] } else { $archivedCost[1] })
                $versionId = if ($cfg.pricingHistoryMode -eq 'preserve-first' -and $r.firstCostPricingFingerprint) { [string]$r.firstCostPricingFingerprint } else { [string]$script:pricingVersion.fingerprint }
                if ($archivedCost[2] -and $versionId -and $archivedDays[$day].pricingVersions -notcontains $versionId) { $archivedDays[$day].pricingVersions += $versionId }
            }
        }
    }
    $historyDates = @{}; foreach ($d in $byDay.Keys) { if ($d) { $historyDates[[string]$d] = $true } }; foreach ($d in $archivedDays.Keys) { $historyDates[[string]$d] = $true }
    foreach ($d in $historyDates.Keys) {
        $rec = $byDay[$d]
        $archived = $archivedDays[$d]
        $pricingVersions = @($history[[string]$d].pricingVersions)
        foreach ($versionId in @($heatmapRollup.dayPricingVersions[$d])) { if ($versionId -and $pricingVersions -notcontains [string]$versionId) { $pricingVersions += [string]$versionId } }
        if ($archived) { foreach ($versionId in @($archived.pricingVersions)) { if ($versionId -and $pricingVersions -notcontains [string]$versionId) { $pricingVersions += [string]$versionId } } }
        $history[[string]$d] = @{
            tokens = $(if ($rec) { [long]($rec.input + $rec.output + $rec.cacheRead + $rec.cacheWrite) } else { 0L }) + $(if ($archived) { [long]$archived.tokens } else { 0L })
            requests = $(if ($rec) { [long]$rec.requests } else { 0L }) + $(if ($archived) { [long]$archived.requests } else { 0L })
            costCny = [math]::Round(([double]$dayCost[$d] + $(if ($archived) { [double]$archived.costCny } else { 0.0 })), 2)
            currentCostCny = [math]::Round(([double]$heatmapRollup.dayCurrentCostCny[$d] + $(if ($archived) { [double]$archived.currentCostCny } else { 0.0 })), 2)
            firstEstimateCostCny = [math]::Round([double]$heatmapRollup.dayFirstCostCny[$d] + $(if ($archived) { [double]$archived.firstEstimateCostCny } else { 0.0 }), 2)
            pricingVersions = $pricingVersions
        }
    }
    $histCut = (Get-Date).Date.AddDays(-365).ToString('yyyy-MM-dd')
    foreach ($k in @($history.Keys)) { if ([string]$k -lt $histCut) { $history.Remove($k) } }
    $historyDays = $history.Count
    try {
        $tmpHist = "$HistoryFile.$PID.tmp"
        [IO.File]::WriteAllText($tmpHist, ($history | ConvertTo-Json -Depth 3 -Compress), [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmpHist -Destination $HistoryFile -Force
    } catch {
        Remove-Item -LiteralPath $tmpHist -Force -ErrorAction SilentlyContinue
        if ($ParentCommit) { throw }
    }
    }

    Write-ScanLog ("scan history elapsed={0}ms" -f ($scanSw.ElapsedMilliseconds - $historyStageStart))
    $anomaly = Get-UsageAnomaly $heatDays $cfg.anomalyDetection
    if ($anomaly.isAnomaly) {
        $anomalySignature = "{0}|{1}|{2}" -f $anomaly.today, $anomaly.severity, ([string]::Join('|', @($anomaly.reasons)))
        if ($cfg.anomalyDetection.notify -and $anomalySignature -ne $script:lastAnomalySignature) {
            $reasonText = if (@($anomaly.reasons).Count) { [string]::Join('；', @($anomaly.reasons)) } else { '今日用量超过安全基线' }
            Send-Toast 'Token Monitor 异常消耗预警' "$($anomaly.today)：$reasonText"
            $script:lastAnomalySignature = $anomalySignature
        }
    } else {
        $script:lastAnomalySignature = ''
    }
    $budget = @(Get-BudgetEvaluation $records $cfg $today)
    foreach ($breach in @($budget | Where-Object { $_.notify -and $_.status -in @('warning','critical') })) {
        $signature = "budget|$($breach.id)|$($breach.status)|$($breach.today)"
        if ($signature -ne $script:lastAnomalySignature) { Send-Toast 'Token Monitor 预算预警' "$($breach.id)：Tokens $($breach.tokens) / $($breach.tokenLimit)，费用 ¥$($breach.costCny) / ¥$($breach.costLimitCny)"; $script:lastAnomalySignature = $signature }
    }

    # 价格表时效
    $priceStaleDays = 0
    if ($cfg.priceUpdatedAt) {
        try { $priceStaleDays = [math]::Max(0, ((Get-Date).Date - [datetime]$cfg.priceUpdatedAt).Days) } catch { }
    }

    # 界面版本（用于提示旧标签页刷新）
    $uiVersion = ''
    try { $uiVersion = [string](Get-Item (Join-Path $OutDir 'monitor-ui.html')).LastWriteTimeUtc.Ticks } catch { }

    function Rec-ToObj($rec) {
        $totIn = $rec.input + $rec.cacheRead + $rec.cacheWrite
        # 缓存命中率仅统计配置为参与缓存统计的分组
        $trackedIn = $rec.trackedInput + $rec.trackedRead + $rec.trackedWrite
        [ordered]@{
            input = $rec.input; output = $rec.output
            cacheRead = $rec.cacheRead; cacheWrite = $rec.cacheWrite
            requests = $rec.requests; totalTokens = $totIn + $rec.output
            cacheHitRate = $(if ($trackedIn -gt 0) { [math]::Round(100.0 * $rec.trackedRead / $trackedIn, 1) } else { 0 })
            cacheTracked = ($trackedIn -gt 0)
        }
    }

    $data = [ordered]@{
        generatedAt = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
        today = $today
        totals = Rec-ToObj $total
        todayTotals = Rec-ToObj $todayRec
        estimatedCostCny = [math]::Round($totalValueCny, 2)
        estimatedCostCurrentCny = [math]::Round([double]$heatmapRollup.currentCostCny, 2)
        estimatedCostFirstCny = [math]::Round([double]$heatmapRollup.firstEstimateCny, 2)
        cacheSavingsCny = [math]::Round($cacheSavingCny, 2)
        anomaly = $anomaly
        budget = @($budget)
        providerPlugins = @($cfg.providerPlugins)
        pricing = [ordered]@{ updatedAt = $cfg.priceUpdatedAt; effectiveFrom = $cfg.priceEffectiveFrom; version = $cfg.pricingVersion; staleDays = $priceStaleDays; history = $script:pricingHistorySummary; mode = $cfg.pricingHistoryMode }
        backupPolicy = [ordered]@{ retention = $cfg.backupRetention; mirrorEnabled = [bool]$cfg.backupMirrorPath }
        uiVersion = $uiVersion
        historyDays = $historyDays
        usdToCny = $cfg.usdToCny
        costByGroup = @()
        configError = $script:configError
        diagnostics = [ordered]@{ sourceFiles = $script:scanFilesSeen.Count; records = $records.Count; sources = @($script:scanSourceDiagnostics); sourceInventoryFull = @($script:scanSourceDiagnostics | Where-Object { [string]$_.inventoryMode -like 'full*' }).Count; sourceInventoryCached = @($script:scanSourceDiagnostics | Where-Object { [string]$_.inventoryMode -eq 'cached' }).Count; sourceInventoryMode = $(if (@($script:scanSourceDiagnostics | Where-Object { [string]$_.inventoryMode -eq 'full-event' }).Count) { 'full-event' } elseif (@($script:scanSourceDiagnostics | Where-Object { [string]$_.inventoryMode -eq 'full-periodic' }).Count) { 'full-periodic' } elseif (@($script:scanSourceDiagnostics | Where-Object { [string]$_.inventoryMode -eq 'cached' }).Count) { 'cached' } else { 'full' }); sourceInventoryModes = $script:sourceInventoryModes; sourceInventoryReconcileSeconds = $script:sourceWatchReconcileSeconds; sourceChangeDebounceSeconds = [int]$cfg.sourceChangeDebounceSeconds; stateSaveIntervalSeconds = [int]$cfg.stateSaveIntervalSeconds; resumeGapSeconds = $script:resumeGapSeconds; resumeCount = [long]$script:resumeCount; lastResumeAt = $(if ($script:lastResumeAt -eq [datetime]::MinValue) { '' } else { $script:lastResumeAt.ToString('o') }); autoAuditEnabled = [bool]$cfg.autoAuditEnabled; autoAuditIntervalHours = [int]$cfg.autoAuditIntervalHours; autoAuditIdleSeconds = [int]$cfg.autoAuditIdleSeconds; autoAuditRunning = [bool]$script:autoAuditProcess; autoAuditLastStatus = [string]$script:autoAuditLastStatus; autoAuditLastCompletedAt = $(if ($script:autoAuditLastCompletedAt -eq [datetime]::MinValue) { '' } else { $script:autoAuditLastCompletedAt.ToString('o') }); autoAuditLastReport = [string]$script:autoAuditLastReport; stateCompactionEnabled = [bool]$cfg.stateCompactionEnabled; stateArchivedRetentionDays = [int]$cfg.stateArchivedRetentionDays; lastStateCompactionAt = $(if ($script:lastStateCompactionAt -eq [datetime]::MinValue) { '' } else { $script:lastStateCompactionAt.ToString('o') }); staleDataWarningSeconds = $cfg.staleDataWarningSeconds; sourceWatchEnabled = [bool]($PersistentWorker -and $cfg.sourceChangeWatchEnabled -and $script:sourceWatchers.Count -gt 0); sourceWatchEvents = [long]$script:sourceWatchEvents; sourceWatchError = [string]$script:sourceWatchError; overallCacheHit = [bool]($overallReusable -and $rollupsRebuilt -eq 0); rebuiltFiles = $rollupsRebuilt; extendedFiles = $rollupsExtended; reusedFiles = $rollupsReused; pricingMs = [math]::Round($rollupPricingMs,1); pricingModelsResolved = $rollupsRebuiltPricingModels; fullMergeMs = $fullMergeMs; incrementalMergeMs = $incrementalMergeMs; incrementalMergeFiles = $incrementalMergeFiles }
        byTool = @{}; byModel = @{}; bySession = @{}; byProject = @{}; byDayAll = @{}
        days = $days
        heatmap = [ordered]@{
            days = $heatDays; hours = $heatHours; hourDays = 28; dayDays = 182
            projectRows = $projRows; modelRows = $modelRows
        }
        notes = $notes
        ui = $ui
        todayHours = $hours
        quota = $null
        router = $null
        anomalySessions = @()
    }
    foreach ($e in @($cumByGroup.Values | Sort-Object { [string]$_.id })) {
        $up = @(@($e.unpriced) | ForEach-Object { [string]$_ } | Sort-Object -Unique)
        $data.costByGroup += [ordered]@{
            id = $e.id; label = $e.label; currency = $e.currency
            cost = [math]::Round($e.cost, 4); cny = [math]::Round($e.cny, 2)
            unpricedModels = $up
        }
    }
    foreach ($k in $byTool.Keys)    { $data.byTool[$k] = Rec-ToObj $byTool[$k] }
    foreach ($k in $byModel.Keys)   { $data.byModel[$k] = Rec-ToObj $byModel[$k] }
    foreach ($k in $byProject.Keys) { $data.byProject[$k] = Rec-ToObj $byProject[$k] }
    foreach ($k in $byDay.Keys)     { $data.byDayAll[$k] = Rec-ToObj $byDay[$k] }
    $topSessions = $bySession.GetEnumerator() | Sort-Object @{ Expression = { $_.Value.input + $_.Value.output + $_.Value.cacheRead }; Descending = $true }, @{ Expression = { [string]$_.Key }; Descending = $false } | Select-Object -First 15
    foreach ($e in $topSessions) { $data.bySession[$e.Key] = Rec-ToObj $e.Value }
    $metaOut = @{}
    foreach ($k in $script:sessionMeta.Keys) {
        $m = $script:sessionMeta[$k]
        $metaOut[$k] = @{ title = $(if ($script:hideTitles) { '' } else { [string]$m.title }); project = [string]$m.project }
    }
    $data.sessionMeta = $metaOut
    $profileSummaryStart = $scanSw.ElapsedMilliseconds
    $data.projectInsights = @(Get-ProjectInsightSummary $records $heatmapRollup.projectDayCost)
    Write-ScanLog ("scan project insights elapsed={0}ms" -f ($scanSw.ElapsedMilliseconds - $profileSummaryStart))
    $profileAnomalyStart = $scanSw.ElapsedMilliseconds
    $data.anomalySessions = @(Get-AnomalySessionSummary $records)
    Write-ScanLog ("scan anomaly sessions elapsed={0}ms" -f ($scanSw.ElapsedMilliseconds - $profileAnomalyStart))
    $data.recommendations = Get-CostRecommendations $data $cfg

    # 数据质量：把来源完整性、未知模型、价格覆盖和缓存可观测性集中成一个可读评分
    $ignoredQualityModels = @($ui.ignoredUnpricedModels | ForEach-Object { [string]$_ })
    $unknownModels = @(); $unpricedModels = @(); $ignoredModels = @(); $cacheUnsupportedModels = @()
    $allModelTokens = 0L; $pricedModelTokens = 0L
    foreach ($modelName in @($byModel.Keys)) {
        $modelRec = Rec-ToObj $byModel[$modelName]; $modelTokens = [long]$modelRec.totalTokens
        if ($modelTokens -le 0) { continue }
        $allModelTokens += $modelTokens
        $groupForModel = Get-RecordGroup $cfg $modelName
        $isIgnored = $ignoredQualityModels -contains $modelName
        $isUnpriced = $false
        foreach ($cg in @($data.costByGroup)) { if ($cg.unpricedModels -contains $modelName) { $isUnpriced = $true; break } }
        if ($isIgnored) { $ignoredModels += $modelName }
        elseif ($isUnpriced) { $unpricedModels += $modelName }
        else { $pricedModelTokens += $modelTokens }
        if ($groupForModel.id -eq $cfg.fallbackGroup.id) { $unknownModels += $modelName }
        if ($modelRec.cacheTracked -eq $false) { $cacheUnsupportedModels += $modelName }
    }
    $invalidRecords = [long](@($script:scanSourceDiagnostics | ForEach-Object { [long]$_.invalidRecords } | Measure-Object -Sum).Sum)
    $sourceFailures = [long](@($script:scanSourceDiagnostics | ForEach-Object { [long]$_.failedFiles } | Measure-Object -Sum).Sum)
    $sourceProblems = @($script:scanSourceDiagnostics | Where-Object { $_.status -in @('partial','error') -or [long]$_.failedFiles -gt 0 -or [long]$_.invalidRecords -gt 0 })
    $coverage = if ($allModelTokens -gt 0) { [math]::Round(100.0 * $pricedModelTokens / $allModelTokens, 1) } else { $null }
    $qualityScore = 100
    if ($sourceFailures -gt 0) { $qualityScore -= [math]::Min(30, [int]$sourceFailures * 5) }
    if ($invalidRecords -gt 0) { $qualityScore -= [math]::Min(25, [int]$invalidRecords) }
    if ($unknownModels.Count -gt 0) { $qualityScore -= [math]::Min(20, $unknownModels.Count * 3) }
    if ($coverage -ne $null -and $coverage -lt 100) { $qualityScore -= [math]::Min(25, [int][math]::Ceiling((100 - $coverage) / 4)) }
    $qualityScore = [math]::Max(0, [math]::Min(100, $qualityScore))
    $qualityStatus = if ($qualityScore -ge 90) { 'good' } elseif ($qualityScore -ge 70) { 'warning' } else { 'critical' }
    $qualityChecks = @(
        [ordered]@{ id = 'sources'; label = '来源完整性'; status = $(if ($sourceFailures -eq 0) { 'pass' } else { 'warn' }); value = "$sourceFailures 个文件失败" },
        [ordered]@{ id = 'records'; label = '记录解析'; status = $(if ($invalidRecords -eq 0) { 'pass' } else { 'warn' }); value = "$invalidRecords 条异常记录" },
        [ordered]@{ id = 'pricing'; label = '价格覆盖'; status = $(if ($coverage -eq $null -or $coverage -ge 95) { 'pass' } elseif ($coverage -ge 70) { 'warn' } else { 'fail' }); value = $(if ($coverage -eq $null) { '暂无模型用量' } else { "$coverage% Tokens" }) },
        [ordered]@{ id = 'models'; label = '模型归类'; status = $(if ($unknownModels.Count -eq 0) { 'pass' } else { 'warn' }); value = "$($unknownModels.Count) 个未归类" },
        [ordered]@{ id = 'cache'; label = '缓存可观测性'; status = $(if ($cacheUnsupportedModels.Count -eq 0) { 'pass' } else { 'info' }); value = "$($cacheUnsupportedModels.Count) 个模型未上报缓存" }
    )
    $data.quality = [ordered]@{
        score = $qualityScore; status = $qualityStatus; records = [long]$records.Count; files = [long]$script:scanFilesSeen.Count
        sourceFailures = $sourceFailures; invalidRecords = $invalidRecords; sourceProblemCount = $sourceProblems.Count
        totalModelTokens = $allModelTokens; pricedModelTokens = $pricedModelTokens; pricedCoverage = $coverage
        unknownModels = @($unknownModels | Select-Object -Unique); unpricedModels = @($unpricedModels | Select-Object -Unique); ignoredModels = @($ignoredModels | Select-Object -Unique); cacheUnsupportedModels = @($cacheUnsupportedModels | Select-Object -Unique)
        checks = @($qualityChecks)
    }

    $month = (Get-Date).ToString('yyyy-MM')
    $groupMonth = [ordered]@{}
    if ($mergedRollup.monthGroups.ContainsKey($month)) {
        foreach ($groupId in $mergedRollup.monthGroups[$month].Keys) {
            $group = $cfg.groups | Where-Object { $_.id -eq $groupId } | Select-Object -First 1
            if (-not $group -and $cfg.fallbackGroup.id -eq $groupId) { $group = $cfg.fallbackGroup }
            if (-not $group) { continue }
            $entry = $mergedRollup.monthGroups[$month][$groupId]
            $rec = New-Rec
            foreach ($field in @('input','output','cacheRead','cacheWrite','requests')) { $rec.$field = [long]$entry[$field] }
            $groupMonth[$groupId] = [pscustomobject]@{ group = $group; rec = $rec; cost = [double]$entry.cost; cny = [double]$entry.cny; unpriced = @($entry.unpriced) }
        }
    }

    # 配置里声明的分组都展示；未分类组仅在有数据时出现
    $orderedGroups = @()
    $seenGroup = @{}
    foreach ($g in @($cfg.groups)) {
        if (-not $seenGroup.ContainsKey($g.id)) { $seenGroup[$g.id] = $true; $orderedGroups += $g }
    }
    if (-not $seenGroup.ContainsKey($cfg.fallbackGroup.id)) { $orderedGroups += $cfg.fallbackGroup }

    $providers = @()
    $totalUsed = 0L
    $totalQuota = 0L
    $valueCny = 0.0
    foreach ($g in $orderedGroups) {
        $st = $null
        if ($groupMonth.Contains($g.id)) { $st = $groupMonth[$g.id] }
        $used = $(if ($st) { [long]($st.rec.input + $st.rec.output + $st.rec.cacheRead + $st.rec.cacheWrite) } else { 0L })
        $isFallback = ($g.id -eq $cfg.fallbackGroup.id)
        if ($isFallback -and $used -eq 0 -and $cfg.primaryGroupId -ne $g.id) { continue }
        $req = $(if ($st) { [long]$st.rec.requests } else { 0L })
        $cost = $(if ($st) { [double]$st.cost } else { 0.0 })
        $cny = $(if ($st) { [double]$st.cny } else { 0.0 })
        $unpriced = @()
        if ($st) { $unpriced = @(@($st.unpriced) | ForEach-Object { [string]$_ } | Sort-Object -Unique) }
        $q = [long]$g.quotaMonthlyTokens
        $pct = $(if ($q -gt 0) { [math]::Round(100.0 * $used / $q, 2) } else { $null })
        $warnAt = [long]($q * $g.warnFraction)
        $over = $(if ($q -gt 0) { $used -ge $warnAt } else { $false })
        $payback = $(if ($g.memberFeeCny -gt 0) { [math]::Round($cny / $g.memberFeeCny, 2) } else { $null })
        $providers += [ordered]@{
            id = $g.id; label = $g.label; plan = $g.plan; kind = $g.quotaKind
            used = $used; quota = $q; usedPercent = $pct; warnThreshold = $warnAt; overWarn = $over
            requests = $req; cost = [math]::Round($cost, 4); costCny = [math]::Round($cny, 2)
            currency = $g.currency; payback = $payback; memberFeeCny = $g.memberFeeCny
            unpricedModels = $unpriced
        }
        $totalUsed += $used
        if ($q -gt 0) { $totalQuota += $q }
        $valueCny += $cny
    }

    $primary = $null
    foreach ($p in $providers) { if ($p.id -eq $cfg.primaryGroupId) { $primary = $p; break } }
    if ($null -eq $primary) { foreach ($p in $providers) { if ($p.quota -gt 0) { $primary = $p; break } } }
    if ($null -eq $primary) { $primary = $providers | Select-Object -First 1 }

    $data.quota = [ordered]@{
        month = $month
        plan = $(if ($null -ne $primary) { [string]$primary.plan } else { '' })
        monthlyQuota = $(if ($null -ne $primary) { [long]$primary.quota } else { 0 })
        warnThreshold = $(if ($null -ne $primary) { [long]$primary.warnThreshold } else { 0 })
        used = $(if ($null -ne $primary) { [long]$primary.used } else { 0 })
        usedPercent = $(if (($null -ne $primary) -and ($null -ne $primary.usedPercent)) { $primary.usedPercent } else { 0 })
        overWarn = $(if ($null -ne $primary) { [bool]$primary.overWarn } else { $false })
        valueCny = [math]::Round($valueCny, 2)
        memberFeeCny = $(if ($null -ne $primary) { [double]$primary.memberFeeCny } else { 0 })
        payback = $(if (($null -ne $primary) -and ($null -ne $primary.payback)) { $primary.payback } else { 0 })
        totalUsed = $totalUsed
        totalQuota = $totalQuota
        totalPercent = $(if ($totalQuota -gt 0) { [math]::Round(100.0 * $totalUsed / $totalQuota, 2) } else { $null })
        usdToCny = $cfg.usdToCny
        providers = $providers
    }
    if ($null -ne $primary -and $primary.quota -gt 0) {
        $now = Get-Date
        $elapsed = $now.Day
        $dim = [datetime]::DaysInMonth($now.Year, $now.Month)
        $avg = $(if ($elapsed -gt 0) { [double]$primary.used / $elapsed } else { 0 })
        $projected = $avg * $dim
        $daysLeft = $(if ($avg -gt 0) { [math]::Max(0, [math]::Floor(([double]$primary.quota - [double]$primary.used) / $avg)) } else { $null })
        $data.quota.runway = [ordered]@{
            dayOfMonth = $elapsed; daysInMonth = $dim
            avgPerDay = [math]::Round($avg, 0); projectedUsed = [math]::Round($projected, 0)
            daysToQuota = $daysLeft
        }
    }

    # 额度预警：只针对 notify=true 且有额度的分组，保持 1/3、80%、100% 三档
    $notifyGroup = $cfg.groups | Where-Object { $_.notify -and $_.quotaMonthlyTokens -gt 0 } | Select-Object -First 1
    if ($notifyGroup) {
        $np = $null
        foreach ($p in $providers) { if ($p.id -eq $notifyGroup.id) { $np = $p; break } }
        if ($script:notifyMonth -ne $month) { $script:notifyLevel = 0; $script:notifyMonth = $month }
        $ratio = $(if (($null -ne $np) -and ($np.quota -gt 0)) { $np.used / $np.quota } else { 0 })
        $level = 0
        if ($ratio -ge 1.0) { $level = 3 } elseif ($ratio -ge 0.8) { $level = 2 } elseif ($ratio -ge (1.0 / 3.0)) { $level = 1 }
        if ($level -gt $script:notifyLevel) {
            $label = [string]$notifyGroup.label
            $texts = @('', "$label 本月用量已超过额度的 1/3 预警线", "$label 本月用量已达额度的 80%", "$label 本月额度已用尽")
            Send-Toast 'Token Monitor 额度预警' $texts[$level]
            $script:notifyLevel = $level
            $script:stateDirty = $true
        }
    }

    $script:pricingHistorySummary = Get-PricingHistorySummary ([string]$script:pricingVersion.fingerprint) $cfg
    $data.pricing.history = $script:pricingHistorySummary
    $cfg | Add-Member -Force -NotePropertyName pricingHistoryVersions -NotePropertyValue @($script:pricingHistoryVersions)
    if ($script:scanCostCacheMisses -gt 0) { $script:stateDirty = $true }
    $stateMaintenanceStarted = $scanSw.ElapsedMilliseconds
    $compactionBefore = $script:lastStateCompactionAt
    Invoke-StateCompaction $cfg
    $stateCompactionMs = $scanSw.ElapsedMilliseconds - $stateMaintenanceStarted
    $compactionChanged = $compactionBefore -ne $script:lastStateCompactionAt
    $stateShouldPersist = @($script:recordChanges.Keys).Count -gt 0 -or $rollupChanged -or $script:scanCostCacheMisses -gt 0 -or $compactionChanged
    $stateSaveStarted = $scanSw.ElapsedMilliseconds
    if ($stateShouldPersist) {
        if ($PersistentWorker) { [void](Save-State) } else { [void](Save-State -Force) }
    } elseif (-not $script:stateDirty) { $script:stateDirty = $false }
    Write-ScanLog ("scan state maintenance elapsed={0}ms compaction={1}ms save={2}ms checkpointed={3} deferred={4}" -f ($scanSw.ElapsedMilliseconds - $stateMaintenanceStarted), $stateCompactionMs, ($scanSw.ElapsedMilliseconds - $stateSaveStarted), [bool]$script:lastStateCheckpointed, [bool]($stateShouldPersist -and -not $script:lastStateCheckpointed))

    # 9router 路由用量：自动扫描使用短 TTL 缓存，手动刷新才强制重读 SQLite
    $routerTtl = [int]$cfg.routerUsageCacheSeconds
    $routerAge = if ($script:routerCacheAt -eq [datetime]::MinValue) { [double]::PositiveInfinity } else { ((Get-Date) - $script:routerCacheAt).TotalSeconds }
    $useRouterCache = $script:routerCache -and -not $script:routerRefreshRequested -and $routerTtl -gt 0 -and $routerAge -lt $routerTtl
    if ($useRouterCache) {
        $data.router = $script:routerCache
        Write-ScanLog ("router cache hit age={0}s ttl={1}s" -f [math]::Round($routerAge,1), $routerTtl)
    } else {
        Write-ScanLog 'router start'
        $routerFresh = $null
        try {
            $nodeCmd = Get-Command node -ErrorAction SilentlyContinue
            $nodeExe = if ($nodeCmd) { $nodeCmd.Source } else { 'C:\Program Files\nodejs\node.exe' }
            $jsPath = Join-Path $OutDir 'router-usage.js'
            $tmpBase = [IO.Path]::Combine([IO.Path]::GetTempPath(), 'tm-router-' + [guid]::NewGuid().ToString('N'))
            $routerOut = $tmpBase + '.json'; $routerErr = $tmpBase + '.err'
            try {
                $psi = New-Object System.Diagnostics.ProcessStartInfo
                $psi.FileName = $nodeExe; $psi.Arguments = '"' + $jsPath + '" "' + $routerOut + '"'
                $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
                $proc = [System.Diagnostics.Process]::Start($psi)
                $outTask = $proc.StandardOutput.ReadToEndAsync(); $errTask = $proc.StandardError.ReadToEndAsync()
                if (-not $proc.WaitForExit(8000)) { try { $proc.Kill() } catch { }; throw 'router-usage.js 执行超时（8s）' }
                [void]$outTask.Result; $errText = [string]$errTask.Result
                if (Test-Path $routerOut) {
                    $jsonText = Get-Content $routerOut -Raw -Encoding UTF8
                    if ($jsonText) { $routerFresh = $jsonText | ConvertFrom-Json } else { throw 'router-usage.js 未返回数据' }
                } else { throw ($errText.Trim() -or 'node 未返回数据') }
                $proc.Dispose()
            } finally { Remove-Item $routerOut, $routerErr -Force -ErrorAction SilentlyContinue }
        } catch {
            if ($script:routerCache) {
                $routerFresh = $script:routerCache | ConvertTo-Json -Depth 10 -Compress | ConvertFrom-Json
                $routerFresh | Add-Member -Force -NotePropertyName stale -NotePropertyValue $true
                $routerFresh | Add-Member -Force -NotePropertyName staleError -NotePropertyValue ([string]$_.Exception.Message)
                Write-ScanLog "router refresh failed, using cached result: $($_.Exception.Message)"
            } else { $routerFresh = @{ available = $false; error = [string]$_.Exception.Message } }
        }
        $data.router = $routerFresh
        if ($routerFresh -and $routerFresh.available) { $script:routerCache = $routerFresh; $script:routerCacheAt = Get-Date }
        Write-ScanLog 'router done'
    }
    $ledgerNeedsSync = -not (Test-Path -LiteralPath $LedgerFile -PathType Leaf) -or $actualRecordMutation -or [bool]$script:overallRollupInvalidated -or $rollupsRebuilt -gt 0
    $ledgerIncremental = $false
    $ledgerRecords = @($records)
    if ($ledgerNeedsSync -and (Test-Path -LiteralPath $LedgerFile -PathType Leaf) -and -not [bool]$script:overallRollupInvalidated -and $rollupsRebuilt -eq 0 -and @($script:recordChanges.Keys).Count -gt 0) {
        $deltaRecords = [System.Collections.Generic.List[object]]::new()
        $onlyAppend = $true
        foreach ($changedPath in @($script:recordChanges.Keys)) {
            $change = $script:recordChanges[$changedPath]; $file = $script:fileState[$changedPath]
            if (-not $file -or @('add','append') -notcontains [string]$change.mode) { $onlyAppend = $false; break }
            $start = if ([string]$change.mode -eq 'append') { [int]$change.appendStart } else { 0 }
            $fileRecords = @($file.recs)
            if ($start -lt 0 -or $start -gt $fileRecords.Count) { $onlyAppend = $false; break }
            if ($start -lt $fileRecords.Count) { foreach ($item in @($fileRecords[$start..($fileRecords.Count - 1)])) { $deltaRecords.Add($item) } }
        }
        if ($onlyAppend -and $deltaRecords.Count -gt 0) { $ledgerRecords = $deltaRecords.ToArray(); $ledgerIncremental = $true }
    }
    $ledgerResult = $null
    $ledgerStarted = $scanSw.ElapsedMilliseconds
    if ($ledgerNeedsSync) {
        $ledgerResult = Invoke-UsageLedgerSync $ledgerRecords ([string]$data.generatedAt) $ledgerIncremental
        Write-ScanLog ("ledger sync elapsed={0}ms records={1} mode={2}" -f ($scanSw.ElapsedMilliseconds - $ledgerStarted), @($ledgerRecords).Count, $(if ($ledgerIncremental) { 'incremental' } else { 'full' }))
    } else {
        Write-ScanLog 'ledger cache hit unchanged records'
    }
    $data.ledger = @{ enabled = (Test-Path -LiteralPath $LedgerScript -PathType Leaf); available = [bool]($ledgerResult -or (Test-Path -LiteralPath $LedgerFile -PathType Leaf)); path = $LedgerFile; lastSyncAt = $(if ($ledgerResult) { (Get-Date).ToString('o') } else { '' }) }

    if (-not $ParentCommit) {
        try {
            $snapJson = $data | ConvertTo-Json -Depth 6 -Compress
            $tmpSnap = "$SnapshotFile.$PID.tmp"
            [IO.File]::WriteAllText($tmpSnap, $snapJson, [Text.UTF8Encoding]::new($false))
            Move-Item -LiteralPath $tmpSnap -Destination $SnapshotFile -Force
            $script:snapshotData = $null
        } catch {
            Remove-Item -LiteralPath $tmpSnap -Force -ErrorAction SilentlyContinue
        }
    }
    $script:recordsCache = $records
    $script:cfgCache = $cfg
    $script:notesCache = $notes
    Write-ScanLog ("scan end {0}ms records={1}" -f $scanSw.ElapsedMilliseconds, $records.Count)
    return $data
}

# ---- Data cache (rescan at most every 30s unless forced) ----
$script:cache = $null
$script:cacheTime = [DateTime]::MinValue
function Ensure-State {
    if (-not $script:stateLoaded) {
        Load-State
        $script:stateLoaded = $true
    }
}

function Get-Data([bool]$force) {
    Ensure-State
    if ($force -or -not $script:cache -or ((Get-Date) - $script:cacheTime).TotalSeconds -gt 60) {
        if (-not $PersistentWorker) { $script:routerRefreshRequested = [bool]$force }
        if ($PersistentWorker) { $script:routerRefreshRequested = [bool]$script:routerRefreshRequested }
        try { $script:cache = Invoke-Scan } finally { if (-not $PersistentWorker) { $script:routerRefreshRequested = $false } }
        $script:cacheTime = Get-Date
    }
    return $script:cache
}

function New-RecordTransfer($request) {
    $recordCount = @($script:recordsCache).Count
    $mode = 'full'
    if ([bool]$request.recordsReady -and -not $script:recordTransferForceFull) {
        $mode = 'delta'
        foreach ($path in @($script:recordChanges.Keys)) {
            if (@('add','append') -notcontains [string]$script:recordChanges[$path].mode) { $mode = 'full'; break }
        }
    }
    if ($mode -eq 'full') {
        $files = [System.Collections.Generic.List[object]]::new()
        foreach ($path in @($script:fileState.Keys)) {
            $file = $script:fileState[$path]
            if (-not $file.archived) { $files.Add([pscustomobject]@{ path = [string]$path; records = [object[]]@($file.recs) }) }
        }
        Write-ScanLog ("record transfer mode=full files={0} records={1} forced={2}" -f $files.Count, $recordCount, [bool]$script:recordTransferForceFull)
        return @{ mode = 'full'; baseRecordCount = 0; recordCount = $recordCount; recordsTransferred = $recordCount; files = $files.ToArray(); changes = @() }
    }
    $changes = [System.Collections.Generic.List[object]]::new()
    $recordsTransferred = 0
    foreach ($path in @($script:recordChanges.Keys)) {
        $file = $script:fileState[$path]
        $change = $script:recordChanges[$path]
        if ([string]$change.mode -eq 'add') {
            $startCount = 0
            $records = [object[]]@($file.recs)
        } else {
            $startCount = [int]$change.appendStart
            $count = @($file.recs).Count
            if ($startCount -lt 0 -or $startCount -gt $count) { throw '扫描记录追加边界无效' }
            if ($startCount -lt $count) { $records = [object[]]@($file.recs[$startCount..($count - 1)]) } else { $records = [object[]]@() }
        }
        Write-ScanLog ("record transfer change path={0} mode={1} start={2} count={3} delta={4}" -f [IO.Path]::GetFileName($path), [string]$change.mode, $startCount, @($file.recs).Count, $records.Count)
        $recordsTransferred += $records.Count
        $changes.Add([pscustomobject]@{ path = [string]$path; mode = [string]$change.mode; startCount = $startCount; records = $records })
    }
    Write-ScanLog ("record transfer mode=delta changes={0} records={1} base={2}" -f $changes.Count, $recordsTransferred, [int]$request.recordCount)
    return @{ mode = 'delta'; baseRecordCount = [int]$request.recordCount; recordCount = $recordCount; recordsTransferred = $recordsTransferred; files = @(); changes = $changes.ToArray() }
}

function Build-RecordCacheCandidate($bundle) {
    if (-not $script:workerPersistent) {
        if ($null -eq $bundle.records) { throw '扫描结果缺少完整记录集合' }
        return @{ records = @($bundle.records); byFile = @{}; ready = $false }
    }
    $transfer = $bundle.recordTransfer
    if (-not $transfer) { throw '扫描结果缺少记录交接内容' }
    $nextByFile = @{}
    if ([string]$transfer.mode -eq 'full') {
        foreach ($entry in @($transfer.files)) {
            $path = [string]$entry.path
            if (-not $path -or $nextByFile.ContainsKey($path)) { throw '全量记录交接包含无效或重复文件路径' }
            $nextByFile[$path] = @($entry.records)
        }
    } elseif ([string]$transfer.mode -eq 'delta') {
        if (-not $script:recordCacheReady -or [int]$transfer.baseRecordCount -ne @($script:recordsCache).Count) { throw '记录差量基线不匹配' }
        foreach ($path in $script:recordsByFile.Keys) { $nextByFile[[string]$path] = @($script:recordsByFile[$path]) }
        foreach ($change in @($transfer.changes)) {
            $path = [string]$change.path
            if (-not $path) { throw '记录差量缺少文件路径' }
            if ([string]$change.mode -eq 'remove') {
                if (-not $nextByFile.ContainsKey($path)) { throw '记录差量删除了不存在的文件' }
                [void]$nextByFile.Remove($path)
            } elseif ([string]$change.mode -eq 'replace') {
                if (-not $nextByFile.ContainsKey($path)) { throw '记录差量改写了不存在的文件' }
                $nextByFile[$path] = @($change.records)
            } elseif ([string]$change.mode -eq 'add') {
                if ($nextByFile.ContainsKey($path)) { throw '记录差量新增了已存在的文件' }
                $nextByFile[$path] = @($change.records)
            } elseif ([string]$change.mode -eq 'append') {
                if (-not $nextByFile.ContainsKey($path) -or @($nextByFile[$path]).Count -ne [int]$change.startCount) { throw '记录追加差量基线不匹配' }
                $nextByFile[$path] = @(@($nextByFile[$path]) + @($change.records))
            } else { throw '记录差量模式不支持' }
        }
    } else { throw '记录交接模式不支持' }
    $allRecords = [System.Collections.Generic.List[object]]::new()
    foreach ($path in $nextByFile.Keys) { foreach ($record in @($nextByFile[$path])) { if ($null -ne $record) { $allRecords.Add($record) } } }
    if ($allRecords.Count -ne [int]$transfer.recordCount) { throw '记录交接数量与扫描汇总不一致' }
    return @{ records = $allRecords.ToArray(); byFile = $nextByFile; ready = $true }
}
function Update-Worker {
    if (-not $script:worker) { return }
    try {
        $script:worker.Refresh()
        if (-not $script:worker.HasExited) {
            $script:workerPeakBytes = [math]::Max($script:workerPeakBytes, [long]$script:worker.WorkingSet64)
            $script:workerCpuSeconds = [math]::Round($script:worker.TotalProcessorTime.TotalSeconds, 2)
        }
    } catch { }
    if ($script:workerMemoryHardLimitMB -gt 0 -and $script:scanInFlight -and $script:worker -and -not $script:worker.HasExited -and $script:workerPeakBytes -ge ($script:workerMemoryHardLimitMB * 1MB)) {
        $script:workerError = "扫描超过内存硬限制 $($script:workerMemoryHardLimitMB) MB，已保留上次数据"
        $script:workerErrorCode = 'memory-limit'
        $script:workerFailedAt = Get-Date
        try { $script:worker.Kill(); [void]$script:worker.WaitForExit(3000); $script:worker.Dispose() } catch { }
        $script:worker = $null; $script:workerPersistent = $false; $script:scanInFlight = $false
        Remove-Item -LiteralPath $script:workerOutput, "$($script:workerOutput).state", "$($script:workerOutput).history", "$($script:workerOutput).error", "$($script:workerOutput).timing", "$($script:workerOutput).busy", "$($script:workerOutput).watch", $script:workerRequestFile -Force -ErrorAction SilentlyContinue
        Write-ScanLog $script:workerError
        return
    }
    if ($script:workerPersistent) {
        if ($script:worker.HasExited) {
            if ($script:scanInFlight) {
                $script:workerError = '常驻扫描进程意外退出，已保留上次数据'; $script:workerErrorCode = 'scan'; $script:workerFailedAt = Get-Date
                try { $failure=[IO.File]::ReadAllText("$($script:workerOutput).error",[Text.Encoding]::UTF8)|ConvertFrom-Json;if(@('config','history','scan') -contains [string]$failure.code){$script:workerErrorCode=[string]$failure.code} } catch { }
                Write-ScanLog $script:workerError
            }
            try { $script:worker.Dispose() } catch { }
            $script:worker = $null; $script:workerPersistent = $false; $script:scanInFlight = $false
            Remove-Item -LiteralPath $script:workerOutput, "$($script:workerOutput).state", "$($script:workerOutput).history", "$($script:workerOutput).error", "$($script:workerOutput).timing", "$($script:workerOutput).busy", "$($script:workerOutput).watch", $script:workerRequestFile -Force -ErrorAction SilentlyContinue
            return
        }
        if (-not $script:scanInFlight) { return }
        if (((Get-Date) - $script:lastScanStarted).TotalSeconds -ge 300) {
            $script:workerError = '扫描超过 5 分钟，已请求停止并保留上次数据'; $script:workerErrorCode = 'timeout'; $script:workerFailedAt = Get-Date
            try { $script:worker.Kill(); [void]$script:worker.WaitForExit(3000); $script:worker.Dispose() } catch { }
            $script:worker = $null; $script:workerPersistent = $false; $script:scanInFlight = $false
            Remove-Item -LiteralPath $script:workerOutput, "$($script:workerOutput).state", "$($script:workerOutput).history", "$($script:workerOutput).error", "$($script:workerOutput).timing", "$($script:workerOutput).busy", "$($script:workerOutput).watch", $script:workerRequestFile -Force -ErrorAction SilentlyContinue
            Write-ScanLog $script:workerError
            return
        }
        if (-not (Test-Path -LiteralPath $script:workerOutput)) { return }
    } elseif (-not $script:worker.HasExited) {
        if (((Get-Date) - $script:lastScanStarted).TotalSeconds -lt 300) { return }
        $script:workerTimedOut = $true
        try { $script:worker.Kill(); [void]$script:worker.WaitForExit(3000) } catch { }
        $script:workerError = '扫描超过 5 分钟，已请求停止并保留上次数据'
        $script:workerErrorCode = 'timeout'
        $script:workerFailedAt = Get-Date
        Write-ScanLog $script:workerError
        return
    }
    $scanAccepted = $false
    $recyclePersistentWorker = $false
    try {
        if ($script:workerTimedOut) { throw '扫描超过 5 分钟，已停止并保留上次数据' }
        if (-not $script:workerPersistent -and -not $script:workerAdopted -and $script:worker.ExitCode -ne 0) {
            $script:workerErrorCode = 'scan'
            try {
                $failure = [IO.File]::ReadAllText("$($script:workerOutput).error", [Text.Encoding]::UTF8) | ConvertFrom-Json
                if (@('config', 'history', 'scan') -contains [string]$failure.code) { $script:workerErrorCode = [string]$failure.code }
            } catch { }
            throw "worker exit $($script:worker.ExitCode)"
        }
        $handoffStartedAt = Get-Date
        $bundle = Read-WorkerJson $script:workerOutput
        if ($null -eq $bundle) { throw 'worker bundle 为空' }
        if ($script:workerPersistent -and [int]$bundle.protocolVersion -ne 1) { throw 'worker bundle 协议版本不支持' }
        if ($script:workerPersistent -and [string]$bundle.requestId -ne $script:workerRequestId) { throw '常驻扫描结果请求编号不匹配' }
        if ($script:workerPersistent) { Assert-WorkerRecordTransfer $bundle.recordTransfer | Out-Null }
        $bundleReadMs = [math]::Round(((Get-Date) - $handoffStartedAt).TotalMilliseconds)
        if (-not $bundle.data -or -not $bundle.data.totals -or -not $bundle.data.todayTotals -or -not $bundle.data.heatmap -or $bundle.data.configError -or -not $bundle.config -or ($script:workerPersistent -and -not $bundle.recordTransfer) -or (-not $script:workerPersistent -and $null -eq $bundle.records)) { throw 'incomplete or invalid scan bundle' }
        $recordCandidate = Build-RecordCacheCandidate $bundle
        $bundleBytes = [long](Get-Item -LiteralPath $script:workerOutput).Length
        if ($bundle.baseStateFingerprint -and (Get-WorkerFileFingerprint $stateFile) -ne [string]$bundle.baseStateFingerprint) { $script:workerErrorCode='scan';throw '提交期间扫描状态被外部修改，拒绝覆盖' }
        if ($bundle.baseHistoryFingerprint -and (Get-WorkerFileFingerprint $HistoryFile) -ne [string]$bundle.baseHistoryFingerprint) { $script:workerErrorCode='history';throw '提交期间历史汇总被外部修改，拒绝覆盖' }
        $config = $bundle.config
        $config.groupCache = @{}
        $config.priceCache = @{}
        $script:costCachePricingFingerprint = [string]$config.priceCachePricingFingerprint
        $script:pricingHistoryVersions = @($config.pricingHistoryVersions)
        $script:pricingHistorySummary = $bundle.data.pricing.history
        if ($bundle.data.pricing.history) { $script:pricingVersion = [pscustomobject]@{ fingerprint = [string]$bundle.data.pricing.history.fingerprint; effectiveFrom = [string]$bundle.data.pricing.history.effectiveFrom; label = [string]$bundle.data.pricing.history.label } }
        $meta = @{}
        foreach ($p in $bundle.sessionMeta.PSObject.Properties) { $meta[$p.Name] = $p.Value }
        $notes = Read-HeatmapNotes
        foreach ($day in @($bundle.data.heatmap.days)) { if ($day) { $day.note = [string]$notes[[string]$day.day] } }
        $bundle.data.notes = [pscustomobject]$notes
        $stagedHistory = "$($script:workerOutput).history"
        $stagedState = "$($script:workerOutput).state"
        $commitStartedAt = Get-Date
        Commit-ScanFiles $stagedState $stagedHistory $bundle.data
        $commitMs = [math]::Round(((Get-Date) - $commitStartedAt).TotalMilliseconds)
        $memoryLimitMB = [long]$config.workerMemoryLimitMB
        if ($script:workerPersistent -and $memoryLimitMB -gt 0 -and $script:workerPeakBytes -ge ($memoryLimitMB * 1MB)) { $recyclePersistentWorker = $true }
        $workerTimings = $null
        try { $workerTimings = [IO.File]::ReadAllText("$($script:workerOutput).timing", [Text.Encoding]::UTF8) | ConvertFrom-Json } catch { }
        $transferMode = if ($bundle.recordTransfer) { [string]$bundle.recordTransfer.mode } else { 'one-shot-full' }
        $recordsTransferred = if ($bundle.recordTransfer) { [int]$bundle.recordTransfer.recordsTransferred } else { @($recordCandidate.records).Count }
        $script:lastScanTimings = [pscustomobject]@{ workerBootstrapMs = $workerTimings.workerBootstrapMs; stateLoadMs = $workerTimings.stateLoadMs; workerScanMs = $workerTimings.scanMs; bundleWriteMs = $workerTimings.bundleWriteMs; bundleReadMs = $bundleReadMs; bundleBytes = $bundleBytes; recordTransferMode = $transferMode; recordsTransferred = $recordsTransferred; commitMs = $commitMs }
        Write-ScanLog ("scan handoff workerBootstrap={0}ms stateLoad={1}ms workerScan={2}ms bundleWrite={3}ms bundleRead={4}ms bundleBytes={5} recordMode={6} recordsTransferred={7} recordCount={8} commit={9}ms" -f $workerTimings.workerBootstrapMs, $workerTimings.stateLoadMs, $workerTimings.scanMs, $workerTimings.bundleWriteMs, $bundleReadMs, $bundleBytes, $transferMode, $recordsTransferred, @($recordCandidate.records).Count, $commitMs)
        $script:notesCache = $notes
        $script:recordsCache = @($recordCandidate.records)
        $script:recordsByFile = $recordCandidate.byFile
        $script:recordCacheReady = [bool]$recordCandidate.ready
        $script:sessionMeta = $meta
        $script:hideTitles = [bool]($bundle.data.ui.hideSessionTitles)
        $script:cfgCache = $config
        $script:cache = $bundle.data
        $script:snapshotData = $bundle.data
        $script:archivedResponse = $bundle.archived
        $script:cacheTime = Get-Date
        $script:lastScanDurationMs = [math]::Round(($script:cacheTime - $script:lastScanStarted).TotalMilliseconds)
        Save-PeriodicBackup
        Write-RuntimeObservation $bundle.data
        $script:workerError = ''
        $script:workerErrorCode = ''
        $scanAccepted = $true
        $script:scanInFlight = $false
    } catch { if (-not $script:workerErrorCode) { $script:workerErrorCode = 'scan' }; $script:workerError = [string]$_.Exception.Message; $script:workerFailedAt = Get-Date; Write-ScanLog "worker result error: $script:workerError" }
    finally {
        $script:lastWorkerPeakBytes = $script:workerPeakBytes; $script:lastWorkerCpuSeconds = $script:workerCpuSeconds
        Remove-Item -LiteralPath $script:workerOutput, "$($script:workerOutput).state", "$($script:workerOutput).history", "$($script:workerOutput).error", "$($script:workerOutput).timing", "$($script:workerOutput).busy" -Force -ErrorAction SilentlyContinue
        if ($script:workerPersistent -and $scanAccepted) {
            $script:scanInFlight = $false
            if ($recyclePersistentWorker) {
                Write-ScanLog "persistent worker recycled after committed scan memoryMB=$([math]::Round($script:workerPeakBytes/1MB,1)) limitMB=$memoryLimitMB"
                try { if (-not $script:worker.HasExited) { $script:worker.Kill(); [void]$script:worker.WaitForExit(3000) }; $script:worker.Dispose() } catch { }
                $script:worker = $null; $script:workerPersistent = $false
                Remove-Item -LiteralPath "$($script:workerOutput).persistent-state", "$($script:workerOutput).persistent-history" -Force -ErrorAction SilentlyContinue
            }
        } else {
            if ($script:workerPersistent -and $script:worker) { try { $script:worker.Kill(); [void]$script:worker.WaitForExit(3000) } catch { } }
            if ($script:worker) { try { $script:worker.Dispose() } catch { } }
            $script:worker = $null; $script:workerPersistent = $false; $script:scanInFlight = $false
        }
    }
}
function Send-PersistentScanRequest {
    if (-not $script:worker -or $script:worker.HasExited -or $script:scanInFlight) { return }
    Remove-WorkerArtifacts $script:workerOutput
    $script:workerRequestId = [guid]::NewGuid().ToString('N')
    $script:lastScanStarted = Get-Date
    $resume = [bool]$script:resumeScanPending
    try {
        $request = @{id=$script:workerRequestId;startedAt=$script:lastScanStarted.ToString('o');recordsReady=[bool]$script:recordCacheReady;recordCount=[int](@($script:recordsCache).Count);resume=$resume;routerRefresh=[bool]$script:routerRefreshRequested;protocolVersion=1}
        Assert-WorkerRequest $request | Out-Null
        Write-WorkerJsonAtomic $script:workerRequestFile $request 4
        $script:resumeScanPending = $false
        $script:scanInFlight = $true
        $script:workerError = ''; $script:workerErrorCode = ''
        $script:workerPeakBytes = 0L; $script:workerCpuSeconds = $null
    } catch { Remove-Item -LiteralPath $script:workerRequestFile -Force -ErrorAction SilentlyContinue; throw }
}
function Start-Scan {
    Update-Worker
    if (Test-Path -LiteralPath $script:commitMarker) { $script:workerError = '扫描恢复未完成，请重启服务并检查 monitor.log'; $script:workerErrorCode = 'recovery'; $script:workerFailedAt = Get-Date; return }
    if ($script:worker) {
        if ($script:workerPersistent -and -not $script:scanInFlight) { try { Send-PersistentScanRequest } catch { $script:workerErrorCode='launch';$script:workerError=[string]$_.Exception.Message;$script:workerFailedAt=Get-Date }; return }
        return
    }
    $script:workerPeakBytes = 0L; $script:workerCpuSeconds = $null
    try {
        $existing = Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" -ErrorAction Stop | Where-Object {
            $_.ProcessId -ne $PID -and $_.CommandLine -and $_.CommandLine.IndexOf($script:workerOutput,[StringComparison]::OrdinalIgnoreCase) -ge 0 -and $_.CommandLine.IndexOf($PSCommandPath,[StringComparison]::OrdinalIgnoreCase) -ge 0 -and $_.CommandLine -match '(?i)-ScanOutput\b'
        } | Select-Object -First 1
        if ($existing) {
            $script:worker = Get-Process -Id $existing.ProcessId -ErrorAction Stop
            $script:workerPersistent = ($existing.CommandLine -match '(?i)-PersistentWorker\b')
            $script:workerAdopted = -not $script:workerPersistent; $script:workerTimedOut = $false; $script:workerError = ''
            if ($script:workerPersistent) {
                $activity = $null
                foreach ($candidate in @($script:workerOutput,"$($script:workerOutput).busy",$script:workerRequestFile)) {
                    if (-not (Test-Path -LiteralPath $candidate)) { continue }
                    try { $activity = [IO.File]::ReadAllText($candidate,[Text.Encoding]::UTF8)|ConvertFrom-Json; $script:workerRequestId=[string]$activity.requestId; if(-not $script:workerRequestId){$script:workerRequestId=[string]$activity.id}; break } catch { }
                }
                if ($activity) { $script:scanInFlight=$true; $script:lastScanStarted=if($activity.startedAt){[datetime]::Parse([string]$activity.startedAt)}else{$script:worker.StartTime} }
                else { $script:scanInFlight=$false; Send-PersistentScanRequest }
                Write-ScanLog "adopted persistent scan worker pid=$($existing.ProcessId) active=$($script:scanInFlight)"
            } else { $script:scanInFlight=$true; $script:lastScanStarted=$script:worker.StartTime; Write-ScanLog "adopted running one-shot scan pid=$($existing.ProcessId)" }
            return
        }
        Remove-Item -LiteralPath $script:workerOutput, "$($script:workerOutput).state", "$($script:workerOutput).history", "$($script:workerOutput).error", "$($script:workerOutput).timing", "$($script:workerOutput).busy",$script:workerRequestFile -Force -ErrorAction SilentlyContinue
        $quotedScript='"'+$PSCommandPath+'"';$quotedConfig='"'+$ConfigFile+'"';$quotedOutput='"'+$script:workerOutput+'"'
        $workerArgs=@('-NoProfile','-ExecutionPolicy','Bypass','-File',$quotedScript,'-Port',"$Port",'-ConfigPath',$quotedConfig,'-ScanOutput',$quotedOutput,'-ParentCommit','-PersistentWorker','-WorkerParentProcessId',"$PID")
        if($OfflineScan){$workerArgs+='-OfflineScan'}
        $script:lastScanStarted=Get-Date
        $script:worker=Start-Process powershell.exe -WindowStyle Hidden -PassThru -ArgumentList $workerArgs
        $script:workerPersistent=$true;$script:workerAdopted=$false;$script:workerTimedOut=$false;$script:scanInFlight=$false;$script:workerError=''
        Send-PersistentScanRequest
    } catch {
        if($script:worker){try{$script:worker.Kill();$script:worker.Dispose()}catch{}}
        $script:worker=$null;$script:workerPersistent=$false;$script:scanInFlight=$false
        $script:workerErrorCode='launch';$script:workerError=[string]$_.Exception.Message;$script:workerFailedAt=Get-Date;Write-ScanLog "worker launch error: $script:workerError"
    }
}
function Process-SourceWatchSignal {
    $signal = "$($script:workerOutput).watch"
    if (-not (Test-Path -LiteralPath $signal)) { return }
    $createdAt = Get-Date
    try {
        $payload = [IO.File]::ReadAllText($signal, [Text.Encoding]::UTF8) | ConvertFrom-Json
        if ($payload.createdAt) { $createdAt = [datetime]::Parse([string]$payload.createdAt) }
    } catch { }
    Remove-Item -LiteralPath $signal -Force -ErrorAction SilentlyContinue
    $script:sourceWatchPending = $true
    if ($script:sourceWatchPendingAt -eq [datetime]::MinValue -or $createdAt -lt $script:sourceWatchPendingAt) { $script:sourceWatchPendingAt = $createdAt }
    Write-ScanLog 'source watcher requested scan (debounced)'
    $script:scanQueued = $true
}
function Update-ScanSchedule([bool]$force, [bool]$allowAutomatic) {
    Update-Worker
    if ($force) {
        $script:sourceWatchPending = $false
        $script:sourceWatchPendingAt = [datetime]::MinValue
        if ($script:scanInFlight) { $script:scanQueued = $true; return }
        $script:scanQueued = $false; $script:routerRefreshRequested = $true; Start-Scan; return
    }
    $debounceSeconds = if ($script:cfgCache -and [int]$script:cfgCache.sourceChangeDebounceSeconds -gt 0) { [int]$script:cfgCache.sourceChangeDebounceSeconds } else { 10 }
    $debounceReady = -not $script:sourceWatchPending -or $script:sourceWatchPendingAt -eq [datetime]::MinValue -or ((Get-Date) - $script:sourceWatchPendingAt).TotalSeconds -ge $debounceSeconds
    if ($script:scanQueued -and -not $script:scanInFlight -and $debounceReady) {
        $script:scanQueued = $false; $script:sourceWatchPending = $false; $script:sourceWatchPendingAt = [datetime]::MinValue; $script:routerRefreshRequested = $false; Start-Scan; return
    }
    if (-not $debounceReady -or -not $allowAutomatic -or $script:scanInFlight) { return }
    $sinceStart = if ($script:lastScanStarted -ne [datetime]::MinValue) { ((Get-Date) - $script:lastScanStarted).TotalSeconds } else { [double]::PositiveInfinity }
    $retryAllowed = -not $script:workerError -or ((Get-Date) - $script:workerFailedAt).TotalSeconds -ge 60
    $rested = -not $script:cache -or ((Get-Date) - $script:cacheTime).TotalSeconds -ge 10
    $fallbackInterval = if ($script:sourceWatchEnabled -and @($script:sourceWatchers).Count -gt 0) { [math]::Max(30, [int]$script:sourceWatchReconcileSeconds) } else { 30 }
    if ($retryAllowed -and $rested -and $sinceStart -ge $fallbackInterval) { $script:routerRefreshRequested = $false; Start-Scan }
}
function Handle-SystemResumeGap {
    $now = Get-Date
    $previous = $script:lastLoopAt
    $script:lastLoopAt = $now
    if ($previous -eq [datetime]::MinValue) { return $false }
    $gap = ($now - $previous).TotalSeconds
    $threshold = if ($script:resumeGapSeconds -ge 10) { [double]$script:resumeGapSeconds } else { 60.0 }
    if ($gap -lt $threshold -or $gap -lt 0) { return $false }
    $script:resumeCount++
    $script:lastResumeAt = $now
    $script:resumeScanPending = $true
    Write-ScanLog ("system resume detected gap={0}s threshold={1}s" -f [math]::Round($gap,1), $threshold)
    if ($script:scanInFlight) { $script:scanQueued = $true } else { Start-Scan }
    return $true
}

$script:archivedAnalysisCache = $null
$script:archivedAnalysisFingerprint = ''
$script:archivedResponse = $null
function Get-ArchivedAnalysisSummary {
    Ensure-State
    if (-not $script:overallRollupCache) { [void](Get-Data $false) }
    $archivedFiles = @($script:fileState.GetEnumerator() | Where-Object { $_.Value.archived })
    $parts = @{ modelDay=@{}; modelDayCost=@{}; modelDayRequests=@{}; projectDay=@{}; projectDayCost=@{}; projectDayRequests=@{}; records=0L }
    $fingerprint = [string]$script:costCachePricingFingerprint + '|' + [string]$archivedFiles.Count + '|' + [string](($archivedFiles | ForEach-Object { @($_.Value.recs).Count } | Measure-Object -Sum).Sum)
    if ($script:archivedAnalysisCache -and $script:archivedAnalysisFingerprint -eq $fingerprint) { return $script:archivedAnalysisCache }
    foreach ($entry in $archivedFiles) {
        foreach ($record in @($entry.Value.recs)) {
            $day = [string]$record.day; if (-not $day) { continue }
            $model = if ($record.model) { [string]$record.model } else { '(unknown)' }
            $project = if ($record.project) { [string]$record.project } else { '(未关联项目)' }
            $tokens = [long]($record.input + $record.output + $record.cacheRead + $record.cacheWrite)
            $cost = 0.0; if ($record.model) { $costResult = Get-RecordCost $script:cfgCache (Get-RecordGroup $script:cfgCache ([string]$record.model)) $record; $cost = [double]$costResult[1] }
            foreach ($pair in @(@($parts.modelDay,$model),@($parts.projectDay,$project))) { $map=$pair[0];$key=$pair[1];if(-not $map.ContainsKey($key)){$map[$key]=@{}};$map[$key][$day]=[long]$map[$key][$day]+$tokens }
            foreach ($pair in @(@($parts.modelDayCost,$model),@($parts.projectDayCost,$project))) { $map=$pair[0];$key=$pair[1];if(-not $map.ContainsKey($key)){$map[$key]=@{}};$map[$key][$day]=[double]$map[$key][$day]+$cost }
            foreach ($pair in @(@($parts.modelDayRequests,$model),@($parts.projectDayRequests,$project))) { $map=$pair[0];$key=$pair[1];if(-not $map.ContainsKey($key)){$map[$key]=@{}};$map[$key][$day]=[long]$map[$key][$day]+1 }
            $parts.records++
        }
    }
    $script:archivedAnalysisCache = [pscustomobject]$parts
    $script:archivedAnalysisFingerprint = $fingerprint
    return $script:archivedAnalysisCache
}
function ConvertTo-AnalysisRows($map,$costMap,$requestMap,[object[]]$dates) {
    $rows=@()
    foreach($key in $map.Keys){$values=@();$costs=@();$requests=@();foreach($day in $dates){$values += [long]$map[$key][$day];$costs += [math]::Round([double]$costMap[$key][$day],2);$requests += [long]$requestMap[$key][$day]};$rows += [ordered]@{name=[string]$key;members=@([string]$key);total=[long](($values|Measure-Object -Sum).Sum);values=$values;costs=$costs;requests=$requests}}
    return @($rows|Sort-Object total -Descending)
}
function Get-ArchivedAnalysisResponse {
    $part=ConvertTo-RollupData (Get-ArchivedAnalysisSummary)
    $current=ConvertTo-RollupData $script:overallRollupCache
    $modelDay=$part.modelDay; $modelDayCost=$part.modelDayCost; $modelDayRequests=$part.modelDayRequests
    $projectDay=$part.projectDay; $projectDayCost=$part.projectDayCost; $projectDayRequests=$part.projectDayRequests
    foreach($name in @('modelDay','modelDayCost','modelDayRequests','projectDay','projectDayCost','projectDayRequests')) {
        $target=Get-Variable -Name $name -ValueOnly
        $source=$current[$name]
        if($source){Merge-RollupData $target $source}
    }
    $dates=@();for($i=181;$i-ge 0;$i--){$dates += (Get-Date).Date.AddDays(-$i).ToString('yyyy-MM-dd')}
    $allRecords=[System.Collections.Generic.List[object]]::new(); foreach ($fileEntry in @($script:fileState.Values)) { if ($null -eq $fileEntry) { continue }; foreach ($fileRecord in @($fileEntry.recs)) { if ($null -ne $fileRecord) { $allRecords.Add($fileRecord) } } }; $allRecordArray = $allRecords.ToArray(); $projectInsights=@(Get-ProjectInsightSummary $allRecordArray $projectDayCost)
    return [ordered]@{ok=$true;archivedRecords=[long]$part.records;days=$dates;modelRows=@(ConvertTo-AnalysisRows $modelDay $modelDayCost $modelDayRequests $dates);projectRows=@(ConvertTo-AnalysisRows $projectDay $projectDayCost $projectDayRequests $dates);projectInsights=@($projectInsights|Sort-Object tokens -Descending)}
}
function Get-ArchivedBundleSection {
    try { return Get-ArchivedAnalysisResponse } catch { Write-ScanLog "archived analysis failed: $($_.Exception.Message)"; return $null }
}

if ($ScanOutput -and $PersistentWorker) {
    $ErrorActionPreference = 'Stop'
    $persistentMainStateFile = $stateFile
    $persistentMainHistoryFile = $HistoryFile
    $privateState = "$ScanOutput.persistent-state"
    $privateHistory = "$ScanOutput.persistent-history"
    Remove-Item -LiteralPath $privateState,$privateHistory -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $stateFile) { Copy-Item -LiteralPath $stateFile -Destination $privateState -Force -ErrorAction Stop }
    if (Test-Path -LiteralPath $HistoryFile) { Copy-Item -LiteralPath $HistoryFile -Destination $privateHistory -Force -ErrorAction Stop }
    $stateFile = $privateState
    $HistoryFile = $privateHistory
    $script:persistentExpectedStateHash = Get-WorkerFileFingerprint $persistentMainStateFile
    $script:persistentExpectedHistoryHash = Get-WorkerFileFingerprint $persistentMainHistoryFile
    $script:persistentErrorCode = ''
    $requestFile = "$ScanOutput.request"
    $stateLoadStarted = Get-Date
    try { Ensure-State } catch { Write-ScanLog "persistent worker state load failed: $_"; exit 1 }
    $script:persistentStateLoadMs = [math]::Round(((Get-Date)-$stateLoadStarted).TotalMilliseconds)
    $script:persistentBootstrapMs = [math]::Round(((Get-Date)-$script:processStartedAt).TotalMilliseconds)
    $parentCheckAt = Get-Date
    while ($true) {
        if ($WorkerParentProcessId -gt 0 -and ((Get-Date)-$parentCheckAt).TotalSeconds -ge 2) {
            $parentCheckAt = Get-Date
            if (-not (Get-Process -Id $WorkerParentProcessId -ErrorAction SilentlyContinue)) {
                Write-ScanLog 'persistent worker parent exited'
                Remove-Item -LiteralPath $privateState,$privateHistory,$requestFile,"$ScanOutput.busy" -Force -ErrorAction SilentlyContinue
                exit 0
            }
        }
        if (-not (Test-Path -LiteralPath $requestFile)) { Read-UsageSourceWatchEvents; Update-UsageSourceWatchSignal; Start-Sleep -Milliseconds 200; continue }
        $request = $null
        try { $request = Read-WorkerJson $requestFile; Assert-WorkerRequest $request | Out-Null; Remove-Item -LiteralPath $requestFile -Force -ErrorAction Stop; $script:badRequestReads = 0 } catch { $script:badRequestReads = [int]$script:badRequestReads + 1; if ($script:badRequestReads -ge 50) { Write-ScanLog ('worker request rejected after {0} reads: {1}' -f $script:badRequestReads, $_.Exception.Message); Remove-Item -LiteralPath $requestFile -Force -ErrorAction SilentlyContinue; $script:badRequestReads = 0 }; Start-Sleep -Milliseconds 100; continue }
        $requestId = [string]$request.id
        $workerRequestStarted = if ($request.startedAt) { [datetime]::Parse([string]$request.startedAt) } else { Get-Date }
        $script:routerRefreshRequested = [bool]$request.routerRefresh
        if ([bool]$request.resume) {
            $script:sourceWatchSignature = ''
            $script:sourceWatchDirty = $true
            $script:sourceWatchScanAll = $true
            foreach ($sourceId in @($script:sourceWatchDirtyById.Keys)) { $script:sourceWatchDirtyById[$sourceId] = $true }
            Write-ScanLog 'system resume requested source inventory reconciliation'
        }
        Write-WorkerJsonAtomic "$ScanOutput.busy" @{id=$requestId;startedAt=$workerRequestStarted.ToString('o')} 4
        $script:persistentErrorCode = ''
        try {
            $baseStateHash = Get-WorkerFileFingerprint $persistentMainStateFile
            $baseHistoryHash = Get-WorkerFileFingerprint $persistentMainHistoryFile
            if ($baseStateHash -ne $script:persistentExpectedStateHash) { $script:persistentErrorCode='scan'; throw '已提交扫描状态在工作进程运行期间被外部修改' }
            if ($baseHistoryHash -ne $script:persistentExpectedHistoryHash) { $script:persistentErrorCode='history'; throw '历史汇总在工作进程运行期间被外部修改' }
            $workerScanStarted = Get-Date
            $result = Get-Data $true
            $workerScanMs = [math]::Round(((Get-Date)-$workerScanStarted).TotalMilliseconds)
            if ((Get-WorkerFileFingerprint $persistentMainStateFile) -ne $baseStateHash) { $script:persistentErrorCode='scan'; throw '已提交扫描状态在扫描期间被外部修改' }
            if ((Get-WorkerFileFingerprint $persistentMainHistoryFile) -ne $baseHistoryHash) { $script:persistentErrorCode='history'; throw '历史汇总在扫描期间被外部修改' }
            $script:persistentExpectedStateHash = Get-WorkerFileFingerprint $stateFile
            $script:persistentExpectedHistoryHash = Get-WorkerFileFingerprint $HistoryFile
            $recordTransfer = New-RecordTransfer $request
            Assert-WorkerRecordTransfer $recordTransfer | Out-Null
            $bundle = @{ protocolVersion = 1; requestId = $requestId; baseStateFingerprint=$baseStateHash; baseHistoryFingerprint=$baseHistoryHash; data = $result; archived = (Get-ArchivedBundleSection); recordTransfer = $recordTransfer; sessionMeta = $script:sessionMeta; config = $script:cfgCache }
            $bundleTmp = "$ScanOutput.$PID.tmp"
            Remove-Item -LiteralPath "$ScanOutput.state" -Force -ErrorAction SilentlyContinue
            if ($script:lastStateCheckpointed -and (Test-Path -LiteralPath $stateFile)) { Copy-Item -LiteralPath $stateFile -Destination "$ScanOutput.state" -Force }
            if (Test-Path -LiteralPath $HistoryFile) { Copy-Item -LiteralPath $HistoryFile -Destination "$ScanOutput.history" -Force }
            $bundleWriteStarted = Get-Date
            Write-WorkerJsonAtomic $bundleTmp $bundle 12
            $bundleWriteMs=[math]::Round(((Get-Date)-$bundleWriteStarted).TotalMilliseconds)
            $bundleBytes=[long](Get-Item -LiteralPath $bundleTmp).Length
            Write-WorkerJsonAtomic "$ScanOutput.timing" @{workerBootstrapMs=$script:persistentBootstrapMs;stateLoadMs=$script:persistentStateLoadMs;scanMs=$workerScanMs;bundleWriteMs=$bundleWriteMs;bundleBytes=$bundleBytes;recordTransferMode=$recordTransfer.mode;recordsTransferred=$recordTransfer.recordsTransferred} 4
            Move-Item -LiteralPath $bundleTmp -Destination $ScanOutput -Force -ErrorAction Stop
            $script:persistentBootstrapMs = 0
            $script:persistentStateLoadMs = 0
            Remove-Item -LiteralPath "$ScanOutput.busy" -Force -ErrorAction SilentlyContinue
        } catch {
            $message=[string]$_.Exception.Message
            $code=if($script:persistentErrorCode){$script:persistentErrorCode}elseif($message.StartsWith('配置读取失败')){'config'}elseif($message.StartsWith('历史文件读取失败')){'history'}else{'scan'}
            try { Write-WorkerJsonAtomic "$ScanOutput.error" @{requestId=$requestId;code=$code} 4 } catch { }
            Write-ScanLog "persistent worker failed: $message"
            Remove-Item -LiteralPath $privateState,$privateHistory,"$ScanOutput.busy" -Force -ErrorAction SilentlyContinue
            exit 1
        }
    }
}

if ($ScanOutput -and -not $PersistentWorker) {
    try {
        $ErrorActionPreference = 'Stop'
        $baseStateFingerprint = Get-WorkerFileFingerprint $stateFile
        $baseHistoryFingerprint = Get-WorkerFileFingerprint $HistoryFile
        if ($ParentCommit) {
            $stagedState = "$ScanOutput.state"
            $stagedHistory = "$ScanOutput.history"
            foreach ($pair in @(@($stateFile, $stagedState), @($HistoryFile, $stagedHistory))) {
                if (Test-Path -LiteralPath $pair[0]) { Copy-Item -LiteralPath $pair[0] -Destination $pair[1] -Force }
                else { Remove-Item -LiteralPath $pair[1] -Force -ErrorAction SilentlyContinue }
            }
            $stateFile = $stagedState
            $HistoryFile = $stagedHistory
        }
        $workerBootstrapMs = [math]::Round(((Get-Date) - $script:processStartedAt).TotalMilliseconds)
        $stateLoadStartedAt = Get-Date
        Ensure-State
        $stateLoadMs = [math]::Round(((Get-Date) - $stateLoadStartedAt).TotalMilliseconds)
        $scanStartedAt = Get-Date
        $result = Get-Data $true
        $scanMs = [math]::Round(((Get-Date) - $scanStartedAt).TotalMilliseconds)
        $timings = @{ workerBootstrapMs = $workerBootstrapMs; stateLoadMs = $stateLoadMs; scanMs = $scanMs }
        $bundle = @{ baseStateFingerprint=$baseStateFingerprint; baseHistoryFingerprint=$baseHistoryFingerprint; data = $result; archived = (Get-ArchivedBundleSection); records = @($script:recordsCache); sessionMeta = $script:sessionMeta; config = $script:cfgCache; timings = $timings }
        $bundleWriteStartedAt = Get-Date
        $tmp = "$ScanOutput.$PID.tmp"
        [IO.File]::WriteAllText($tmp, ($bundle | ConvertTo-Json -Depth 12 -Compress), [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $ScanOutput -Force
        $bundleWriteMs = [math]::Round(((Get-Date) - $bundleWriteStartedAt).TotalMilliseconds)
        [IO.File]::WriteAllText("$ScanOutput.timing", (@{ workerBootstrapMs = $workerBootstrapMs; stateLoadMs = $stateLoadMs; scanMs = $scanMs; bundleWriteMs = $bundleWriteMs } | ConvertTo-Json -Compress), [Text.UTF8Encoding]::new($false))
        exit 0
    } catch {
        $message = [string]$_.Exception.Message
        $code = if ($message.StartsWith('配置读取失败')) { 'config' } elseif ($message.StartsWith('历史文件读取失败')) { 'history' } else { 'scan' }
        try { [IO.File]::WriteAllText("$ScanOutput.error", (@{ code = $code } | ConvertTo-Json -Compress), [Text.UTF8Encoding]::new($false)) } catch { }
        Write-ScanLog "worker failed: $message"; exit 1
    }
    finally { try { $instMutex.ReleaseMutex(); $instMutex.Dispose() } catch { } }
}

. (Join-Path $OutDir 'commit-recovery.ps1')
if (Test-Path -LiteralPath $script:commitMarker) {
    try {
        Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" -ErrorAction Stop | Where-Object { $_.ProcessId -ne $PID -and $_.CommandLine -and $_.CommandLine.IndexOf($PSCommandPath,[StringComparison]::OrdinalIgnoreCase) -ge 0 -and $_.CommandLine.IndexOf((Join-Path $OutDir "scan-bundle-$Port.json"),[StringComparison]::OrdinalIgnoreCase) -ge 0 -and $_.CommandLine -match '(?i)-PersistentWorker\b' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    } catch { }
}
try { Restore-PendingCommit } catch { Write-ScanLog "scan recovery failed: $($_.Exception.Message)"; exit 1 }

$script:worker = $null
$script:workerAdopted = $false
$script:workerPersistent = $false
$script:scanInFlight = $false
$script:workerRequestId = ''
$script:workerRequestFile = ''
$script:workerTimedOut = $false
$script:scanQueued = $false
$script:sourceWatchPending = $false
$script:sourceWatchPendingAt = [datetime]::MinValue
$script:workerOutput = Join-Path $OutDir "scan-bundle-$Port.json"
$script:workerRequestFile = "$($script:workerOutput).request"
$script:workerError = ''
$script:workerErrorCode = ''
$script:workerFailedAt = [datetime]::MinValue
$script:lastScanStarted = [datetime]::MinValue
$script:lastScanDurationMs = $null
$script:lastScanTimings = $null
$script:workerPeakBytes = 0L
$script:workerCpuSeconds = $null
$script:lastWorkerPeakBytes = $null
$script:lastWorkerCpuSeconds = $null
$script:sourceWatchEvents = 0L
$script:sourceWatchError = ''
function Get-ApiData([bool]$force) {
    Update-ScanSchedule $force $true
    if ($script:cache) { return $script:cache }
    if ($script:snapshotData) { return $script:snapshotData }
    return $null
}
function Get-PrivacyExportData($data) {
    if ($null -eq $data) { return $null }
    $copy = ($data | ConvertTo-Json -Depth 12 -Compress | ConvertFrom-Json)
    foreach ($name in @('byProject','bySession','sessionMeta','notes')) {
        if ($copy.PSObject.Properties[$name]) { $copy.PSObject.Properties.Remove($name) }
    }
    if ($copy.PSObject.Properties['heatmap'] -and $copy.heatmap.PSObject.Properties['projectRows']) { $copy.heatmap.PSObject.Properties.Remove('projectRows') }
    $copy | Add-Member -Force -NotePropertyName privacyExport -NotePropertyValue ([pscustomobject]@{ redacted = $true; removed = @('projects','sessions','sessionMeta','notes','heatmap.projectRows') })
    return $copy
}
function Test-LocalApiOrigin([string]$Origin) {
    return [string]::IsNullOrWhiteSpace($Origin) -or $Origin -match '^https?://(127\.0\.0\.1|localhost)(:\d+)?$'
}
function Get-AuditReportPayload {
    $report = $null
    $reportId = [string]$script:autoAuditLastReport
    if ($reportId) {
        $reportPath = Join-Path (Join-Path $OutDir 'rebuild-previews') (Join-Path $reportId 'preview.json')
        if (Test-Path -LiteralPath $reportPath -PathType Leaf) {
            try { $report = [IO.File]::ReadAllText($reportPath, [Text.Encoding]::UTF8) | ConvertFrom-Json } catch { }
        }
    }
    return [ordered]@{ ok = $true; enabled = [bool]$script:cfgCache.autoAuditEnabled; running = [bool]$script:autoAuditProcess; status = [string]$script:autoAuditLastStatus; startedAt = $(if ($script:autoAuditLastStartedAt -eq [datetime]::MinValue) { '' } else { $script:autoAuditLastStartedAt.ToString('o') }); completedAt = $(if ($script:autoAuditLastCompletedAt -eq [datetime]::MinValue) { '' } else { $script:autoAuditLastCompletedAt.ToString('o') }); reportId = $reportId; report = $report }
}
function Get-RecentPerformanceTrend([int]$Days = 7) {
    $cutoff = (Get-Date).AddDays(-[math]::Max(1, [math]::Min(30, $Days)))
    $rows = @()
    $path = Join-Path $OutDir 'runtime-observations.jsonl'
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        foreach ($line in @(Get-Content -LiteralPath $path -Tail 1000 -ErrorAction SilentlyContinue)) {
            try { $row = $line | ConvertFrom-Json; if ($row.time -and ([datetime]::Parse([string]$row.time) -ge $cutoff)) { $rows += $row } } catch { }
        }
    }
    $durations = @($rows | ForEach-Object { [double]$_.scanDurationMs } | Where-Object { $_ -ge 0 })
    $stateBytes = @($rows | ForEach-Object { [long]$_.stateBytes } | Where-Object { $_ -ge 0 })
    $workerPeak = @($rows | ForEach-Object { [double]$_.workerPeakMB } | Where-Object { $_ -ge 0 })
    $avg = if ($durations.Count) { [math]::Round(($durations | Measure-Object -Average).Average, 1) } else { $null }
    $sorted = @($durations | Sort-Object)
    $p95 = if ($sorted.Count) { [math]::Round([double]$sorted[[math]::Min($sorted.Count - 1, [math]::Floor($sorted.Count * 0.95))], 1) } else { $null }
    return [ordered]@{ days = $Days; samples = $rows.Count; avgScanDurationMs = $avg; p95ScanDurationMs = $p95; maxScanDurationMs = $(if ($durations.Count) { [math]::Round(($durations | Measure-Object -Maximum).Maximum, 1) } else { $null }); maxStateBytes = $(if ($stateBytes.Count) { [long](($stateBytes | Measure-Object -Maximum).Maximum) } else { $null }); maxWorkerPeakMB = $(if ($workerPeak.Count) { [math]::Round(($workerPeak | Measure-Object -Maximum).Maximum, 1) } else { $null }); lastSampleAt = $(if ($rows.Count) { [string]$rows[-1].time } else { '' }) }
}

# 启动：先加载上次快照并立即监听，不在绑定端口前解析状态或跑扫描
$script:snapshotData = $null
$script:snapshotServed = $false
if (Test-Path $SnapshotFile) {
    try {
        $snapText = [IO.File]::ReadAllText($SnapshotFile, [Text.Encoding]::UTF8)
        if ($snapText) { $script:snapshotData = $snapText | ConvertFrom-Json }
    } catch { }
}
if ($script:snapshotData) { Write-Host '已加载上次快照，等待首次刷新' } else { Write-Host '等待首次扫描' }

$listener = $null
$try = New-Object System.Net.HttpListener
$try.Prefixes.Add("http://127.0.0.1:$Port/")
# http.sys 连接卫生：慢速/半开连接由 http.sys 自己断掉，不让它拖累请求循环
try {
    $try.TimeoutManager.IdleConnection = [TimeSpan]::FromSeconds(10)
    $try.TimeoutManager.HeaderWait = [TimeSpan]::FromSeconds(5)
    $try.TimeoutManager.EntityBody = [TimeSpan]::FromSeconds(5)
    $try.TimeoutManager.MinSendRate = 1024
} catch { }
try { $try.Start(); $listener = $try }
catch {
    $try.Close(); $instMutex.ReleaseMutex(); $instMutex.Dispose()
    Write-Host "端口 $Port 被占用"; exit 1
}
if (-not $listener) { Write-Host '监听失败'; exit 1 }
Write-Host "Token Monitor: http://127.0.0.1:$Port/  (关闭此窗口即停止)"
if (-not $NoBrowser) { Start-Process "http://127.0.0.1:$Port/" }

$utf8 = [Text.UTF8Encoding]::new($false)
$script:lastRequest = Get-Date
$idleSpan = $(if ($IdleExitMinutes -gt 0) { [TimeSpan]::FromMinutes($IdleExitMinutes) } else { [TimeSpan]::MaxValue })
$pending = $listener.GetContextAsync()
$exitReason = 'unknown'
try {
    while ($listener.IsListening) {
        $got = $false
        try {
            $got = $pending.Wait(1000)
        } catch {
            # GetContextAsync 任务 faulted（如底层 socket 异常）时 Wait 会抛错；
            # 不处理会让整个服务无声退出。重建 pending 继续服务，listener 已死才退出。
            Write-ScanLog "pending wait error: $($_.Exception.Message)"
            if (-not $listener.IsListening) { $exitReason = 'listener stopped after pending error'; break }
            try {
                if ($pending) { try { $pending.Dispose() } catch { } }
                $pending = $listener.GetContextAsync()
            } catch {
                $exitReason = "listener dead: $($_.Exception.Message)"
                break
            }
            continue
        }
        Process-SourceWatchSignal
        Update-Worker
        [void](Handle-SystemResumeGap)
        Start-AutoAuditIfDue
        Start-AutoBackupIntegrityAuditIfDue
        $idleFor = ((Get-Date) - $script:lastRequest).TotalSeconds
        if (-not $got -and $idleFor -ge $idleSpan.TotalSeconds -and -not $script:scanInFlight) { $exitReason = "idle $IdleExitMinutes min"; break }
        Update-ScanSchedule $false ($idleFor -lt 90)
        if (-not $got) { continue }
        $ctx = $null
        try {
            $ctx = $pending.Result
            $pending = $listener.GetContextAsync()
        $script:lastRequest = Get-Date
        $req = $ctx.Request; $res = $ctx.Response
        $res.Headers.Add('Cache-Control', 'no-store')
        $path = $req.Url.LocalPath
        if ($path -like '/api/*' -and -not (Test-LocalApiOrigin ([string]$req.Headers['Origin']))) {
            $res.StatusCode = 403
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $utf8.GetBytes((@{ ok = $false; error = '来源不允许' } | ConvertTo-Json -Compress)))
            Close-Res $res
            continue
        }
        Update-Worker
        $validDetail = $true
        if ($path -eq '/api/day') {
            $parsed = [datetime]::MinValue
            $validDetail = [datetime]::TryParseExact([string]$req.QueryString['date'], 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$parsed)
        } elseif ($path -eq '/api/range') {
            $validDetail = (@('model', 'project') -contains [string]$req.QueryString['dimension']) -and -not [string]::IsNullOrEmpty([string]$req.QueryString['value'])
        }
        if ((($path -eq '/api/day' -or $path -eq '/api/range') -and $validDetail -and $null -eq $script:cfgCache) -or (($path -eq '/api/export.csv' -or $path -eq '/api/export.json') -and -not $script:cache -and -not $script:snapshotData)) {
            if (-not $script:workerError) { Start-Scan }
            $res.StatusCode = 503
            $res.ContentType = 'application/json; charset=utf-8'
            $err = if ($script:workerError) { '扫描失败，请点击立即扫描重试' } else { '扫描进行中，请稍后重试' }
            [void](Send-Buf $res $utf8.GetBytes((@{ ok = $false; error = $err; scanPending = [bool]$script:scanInFlight } | ConvertTo-Json -Compress)))
            Close-Res $res
            continue
        }
        if ($path -eq '/loading.html') {
            $loadingPath = Join-Path $OutDir 'loading.html'
            $html = [IO.File]::ReadAllText($loadingPath, [Text.Encoding]::UTF8)
            $buf = $utf8.GetBytes($html)
            $res.ContentType = 'text/html; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/' -or $path -eq '/index.html') {
            $uiPath = Join-Path $OutDir 'monitor-ui.html'
            $ver = ''
            try { $ver = [string](Get-Item $uiPath).LastWriteTimeUtc.Ticks } catch { }
            $html = [IO.File]::ReadAllText($uiPath, [Text.Encoding]::UTF8).Replace('__UI_VERSION_VALUE__', $ver)
            $buf = $utf8.GetBytes($html)
            $res.ContentType = 'text/html; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/health') {
            # 只要进程能响应就算健康；首次运行可能还没有数据
            $ready = ($null -ne $script:cache -or $null -ne $script:snapshotData)
            $gen = $(if ($script:cache) { [string]$script:cache.generatedAt } elseif ($script:snapshotData) { [string]$script:snapshotData.generatedAt } else { '' })
            $ago = $(if ($script:cacheTime -ne [datetime]::MinValue) { [math]::Round(((Get-Date) - $script:cacheTime).TotalSeconds, 1) } else { -1 })
            $buf = $utf8.GetBytes((@{ ok = $true; service = 'token-monitor'; ready = $ready; generatedAt = $gen; cacheAgeSeconds = $ago } | ConvertTo-Json -Compress))
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/prepare') {
            if ($req.QueryString['refresh'] -eq '1' -and -not $script:scanInFlight) { [void](Get-ApiData $true) }
            else { [void](Get-ApiData $false) }
            $ready = [bool]($script:cache -and $script:cfgCache -and -not $script:scanInFlight -and -not $script:workerError)
            $result = @{ ok = $true; service = 'token-monitor'; ready = $ready; scanPending = [bool]$script:scanInFlight; scanError = [bool]$script:workerError; scanErrorCode = $script:workerErrorCode }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $utf8.GetBytes(($result | ConvertTo-Json -Compress)))
        } elseif ($path -eq '/api/archived') {
            if ($req.HttpMethod -ne 'GET') { $res.StatusCode=405; $buf=$utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else { $payload = if ($null -ne $script:archivedResponse) { $script:archivedResponse } else { [ordered]@{ ok = $false; error = '归档统计尚未生成' } }; $buf=$utf8.GetBytes(($payload | ConvertTo-Json -Depth 8 -Compress)) }
            $res.ContentType='application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/data') {
            $d = Get-ApiData ($req.QueryString['refresh'] -eq '1')
            if ($null -eq $d) {
                $res.StatusCode = 503
                $res.ContentType = 'application/json; charset=utf-8'
                $err = if ($script:workerError) { '扫描失败，请点击立即扫描重试' } else { '首次扫描进行中' }
                [void](Send-Buf $res $utf8.GetBytes((@{ ok = $false; error = $err; scanPending = [bool]$script:scanInFlight; scanErrorCode = $script:workerErrorCode } | ConvertTo-Json -Compress)))
                Close-Res $res
                continue
            }
            $d | Add-Member -Force -NotePropertyName scanPending -NotePropertyValue ([bool]$script:scanInFlight)
            $d | Add-Member -Force -NotePropertyName scanQueued -NotePropertyValue ([bool]$script:scanQueued)
            $d | Add-Member -Force -NotePropertyName scanStartedAt -NotePropertyValue $(if ($script:scanInFlight) { $script:lastScanStarted.ToString('o') } else { '' })
            $d | Add-Member -Force -NotePropertyName scanRetryAt -NotePropertyValue $(if ($script:workerError -and -not $script:scanInFlight) { $script:workerFailedAt.AddSeconds(60).ToString('o') } else { '' })
            $d | Add-Member -Force -NotePropertyName scanError -NotePropertyValue ([bool]$script:workerError)
            $d | Add-Member -Force -NotePropertyName scanErrorCode -NotePropertyValue $script:workerErrorCode
            $d | Add-Member -Force -NotePropertyName scanErrorMessage -NotePropertyValue $(if ($script:workerError) { '后台扫描未完成或结果异常；已保留上次数据，可重试。详情见 monitor.log' } else { '' })
            $d | Add-Member -Force -NotePropertyName scanFinishedAt -NotePropertyValue $(if ($script:cacheTime -eq [datetime]::MinValue) { '' } else { $script:cacheTime.ToString('o') })
            $d | Add-Member -Force -NotePropertyName scanDurationMs -NotePropertyValue $script:lastScanDurationMs
            $d | Add-Member -Force -NotePropertyName scanTimings -NotePropertyValue $script:lastScanTimings
            $d | Add-Member -Force -NotePropertyName backupIntegrity -NotePropertyValue (Get-BackupIntegrityAuditState)
            $serviceMemory = $null; $workerMemory = $null
            try { $serviceMemory = [math]::Round((Get-Process -Id $PID).WorkingSet64 / 1MB, 1) } catch { }
            try { if ($script:worker -and -not $script:worker.HasExited) { $workerMemory = [math]::Round($script:worker.WorkingSet64 / 1MB, 1) } } catch { }
            $resources = [pscustomobject]@{ servicePid = [int]$PID; workerPid = $(if ($script:worker) { [int]$script:worker.Id } else { $null }); serviceMemoryMB = $serviceMemory; workerMemoryMB = $workerMemory; lastWorkerPeakMB = $(if ($null -ne $script:lastWorkerPeakBytes) { [math]::Round($script:lastWorkerPeakBytes / 1MB, 1) } else { $null }); lastWorkerCpuSeconds = $script:lastWorkerCpuSeconds }
            $d | Add-Member -Force -NotePropertyName resourceStats -NotePropertyValue $resources
            try { $d.uiVersion = [string](Get-Item (Join-Path $OutDir 'monitor-ui.html')).LastWriteTimeUtc.Ticks } catch { }
            $json = $d | ConvertTo-Json -Depth 6 -Compress
            $buf = $utf8.GetBytes($json)
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/quality') {
            if ($req.HttpMethod -ne 'GET') { $res.StatusCode = 405; $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else {
                $d = Get-ApiData $false
                if ($null -eq $d -or $null -eq $d.quality) { $res.StatusCode = 503; $buf = $utf8.GetBytes('{"ok":false,"error":"扫描数据尚未就绪"}') }
                else { $buf = $utf8.GetBytes((@{ ok = $true; quality = $d.quality; providerPlugins = $d.providerPlugins } | ConvertTo-Json -Depth 8 -Compress)) }
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/export.csv') {
            $d = Get-ApiData $false
            $dimension = [string]$req.QueryString['dimension']; if (@('day','model','project','tool') -notcontains $dimension) { $dimension = 'day' }
            $redacted = $req.QueryString['redact'] -eq '1'
            $map = switch ($dimension) { 'model' { $d.byModel } 'project' { $d.byProject } 'tool' { $d.byTool } default { $d.byDayAll } }
            $label = switch ($dimension) { 'model' { 'model' } 'project' { 'project' } 'tool' { 'tool' } default { 'date' } }
            $sb = New-Object Text.StringBuilder
            [void]$sb.AppendLine("$label,input,output,cacheRead,cacheWrite,totalTokens,requests")
            foreach ($p in @($map.PSObject.Properties | Sort-Object Name)) {
                $key = [string]$p.Name
                if ($redacted -and $dimension -eq 'project') {
                    $sha = [Security.Cryptography.SHA256]::Create(); try { $key = 'project-' + [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($key))).Replace('-', '').Substring(0, 16) } finally { $sha.Dispose() }
                }
                $key = $key.Replace('"','""')
                if ($key -match '[,\"\r\n]') { $key = '"' + $key + '"' }
                $r = $p.Value
                [void]$sb.AppendLine("$key,$($r.input),$($r.output),$($r.cacheRead),$($r.cacheWrite),$($r.totalTokens),$($r.requests)")
            }
            $csvBytes = [byte[]](0xEF, 0xBB, 0xBF) + $utf8.GetBytes($sb.ToString())
            $res.ContentType = 'text/csv; charset=utf-8'
            $suffix = if ($redacted) { '-redacted' } else { '' }
            $res.Headers.Add('Content-Disposition', ('attachment; filename="token-usage-' + $dimension + $suffix + '.csv"'))
            [void](Send-Buf $res $csvBytes)
        } elseif ($path -eq '/api/export.json') {
            $exportData = Get-ApiData $false
            $redacted = $req.QueryString['redact'] -eq '1'
            if ($redacted) { $exportData = Get-PrivacyExportData $exportData }
            $json = $exportData | ConvertTo-Json -Depth 12 -Compress
            $buf = $utf8.GetBytes($json)
            $res.ContentType = 'application/json; charset=utf-8'
            $filename = if ($redacted) { 'token-usage-redacted.json' } else { 'token-usage.json' }
            $res.Headers.Add('Content-Disposition', ('attachment; filename="' + $filename + '"'))
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/day') {
            $date = [string]$req.QueryString['date']
            $parsedDate = [datetime]::MinValue
            if (-not [datetime]::TryParseExact($date, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$parsedDate)) {
                $res.StatusCode = 400
                $buf = $utf8.GetBytes('{"ok":false,"error":"日期格式错误"}')
            } else {
                if ($null -eq $script:cfgCache) { [void](Get-Data $false) }
                $modelFilter = [string]$req.QueryString['model']
                $projectFilter = [string]$req.QueryString['project']
                # 支持 || 分隔的多值筛选（合并显示行的下钻要匹配多个原始名）
                $modelVals = @(); if ($modelFilter) { $modelVals = @($modelFilter -split '\|\|') }
                $projectVals = @(); if ($projectFilter) { $projectVals = @($projectFilter -split '\|\|') }
                $rows = @($script:recordsCache | Where-Object {
                    if ($_.day -ne $date) { return $false }
                    if ($modelVals.Count) {
                        $mk = [string]$_.model
                        $hit = $false
                        foreach ($v in $modelVals) {
                            if ($v -eq '(unknown)') { if (-not $mk) { $hit = $true; break } }
                            elseif ($mk -eq $v) { $hit = $true; break }
                        }
                        if (-not $hit) { return $false }
                    }
                    if ($projectVals.Count) {
                        $pk = [string]$_.project
                        $hit = $false
                        foreach ($v in $projectVals) {
                            if ($v -eq '(未关联项目)') { if (-not $pk) { $hit = $true; break } }
                            elseif ($pk -eq $v) { $hit = $true; break }
                        }
                        if (-not $hit) { return $false }
                    }
                    return $true
                })
                $cfg = $script:cfgCache
                $models = @{}; $projects = @{}; $sessions = @{}
                $total = 0L; $cost = 0.0
                foreach ($r in $rows) {
                    $tk = [long]($r.input + $r.output + $r.cacheRead + $r.cacheWrite)
                    $total += $tk
                    $mk = $(if ($r.model) { [string]$r.model } else { '(unknown)' })
                    if (-not $models.ContainsKey($mk)) { $models[$mk] = @{ tokens = 0L; cost = 0.0 } }
                    $models[$mk].tokens += $tk
                    $pk = $(if ($r.project) { [string]$r.project } else { '(未关联项目)' })
                    if (-not $projects.ContainsKey($pk)) { $projects[$pk] = @{ tokens = 0L; cost = 0.0 } }
                    $projects[$pk].tokens += $tk
                    $sk = [string]$r.session
                    if (-not $sessions.ContainsKey($sk)) { $sessions[$sk] = @{ tokens = 0L; cost = 0.0; model = '' } }
                    $sessions[$sk].tokens += $tk
                    if (-not $sessions[$sk].model) { $sessions[$sk].model = $mk }
                    elseif ($sessions[$sk].model -ne $mk) { $sessions[$sk].model = '多个模型' }
                    if ($r.tool -eq 'Kimi Code' -and $r.model -and $cfg) {
                        $g = Get-RecordGroup $cfg $r.model
                        $c = Get-RecordCost $cfg $g $r
                        $cost += $c[1]
                        $models[$mk].cost += $c[1]
                        $projects[$pk].cost += $c[1]
                        $sessions[$sk].cost += $c[1]
                    }
                }
                $modelList = @()
                foreach ($k in $models.Keys) {
                    $modelList += [ordered]@{ name = $k; tokens = [long]$models[$k].tokens; costCny = [math]::Round($models[$k].cost, 2) }
                }
                $modelList = @($modelList | Sort-Object { $_.tokens } -Descending | Select-Object -First 10)
                $projList = @()
                foreach ($k in $projects.Keys) {
                    $projList += [ordered]@{ name = $k; tokens = [long]$projects[$k].tokens; costCny = [math]::Round($projects[$k].cost, 2) }
                }
                $projList = @($projList | Sort-Object { $_.tokens } -Descending | Select-Object -First 10)
                $sessList = @()
                foreach ($k in $sessions.Keys) {
                    $meta = $script:sessionMeta[$k]
                    $sessList += [ordered]@{
                        id = $k
                        title = $(if ($script:hideTitles) { '' } elseif ($meta) { [string]$meta.title } else { '' })
                        project = $(if ($meta) { [string]$meta.project } else { '' })
                        model = [string]$sessions[$k].model
                        tokens = [long]$sessions[$k].tokens
                        costCny = [math]::Round($sessions[$k].cost, 2)
                    }
                }
                $sessList = @($sessList | Sort-Object { $_.tokens } -Descending | Select-Object -First 10)
                $notes = Read-HeatmapNotes
                $payload = [ordered]@{
                    date = $date; tokens = $total; costCny = [math]::Round($cost, 2)
                    mainModel = $(if ($modelList.Count -gt 0) { [string]$modelList[0].name } else { '' })
                    note = [string]$notes[$date]
                    models = $modelList; projects = $projList; sessions = $sessList
                }
                $buf = $utf8.GetBytes(($payload | ConvertTo-Json -Depth 5 -Compress))
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/range') {
            $dim = [string]$req.QueryString['dimension']
            $val = [string]$req.QueryString['value']
            $days = 120
            $daysParam = [string]$req.QueryString['days']
            if ($daysParam) {
                $tmp = 0
                if ([int]::TryParse($daysParam, [ref]$tmp) -and $tmp -gt 0) { $days = [math]::Min(366, $tmp) }
            }
            $fromDate = [string]$req.QueryString['from']
            $toDate = [string]$req.QueryString['to']
            $fromParsed = [datetime]::MinValue
            $toParsed = [datetime]::MinValue
            $rangeDays = $days
            $hasCustomRange = $false
            if ($fromDate -or $toDate) {
                $hasCustomRange = [datetime]::TryParseExact($fromDate, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$fromParsed) -and [datetime]::TryParseExact($toDate, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$toParsed) -and $fromParsed -le $toParsed
                if ($hasCustomRange) { $rangeDays = [math]::Min(366, [math]::Max(1, ($toParsed - $fromParsed).Days + 1)) }
            }
            if (@('model', 'project') -notcontains $dim -or -not $val -or (($fromDate -or $toDate) -and -not $hasCustomRange)) {
                $res.StatusCode = 400
                $buf = $utf8.GetBytes('{"ok":false,"error":"维度或值错误"}')
            } else {
                if ($null -eq $script:cfgCache) { [void](Get-Data $false) }
                $cutoff = (Get-Date).Date.AddDays(-($days - 1)).ToString('yyyy-MM-dd')
                $rangeFrom = if ($hasCustomRange) { $fromParsed.ToString('yyyy-MM-dd') } else { $cutoff }
                $rangeTo = if ($hasCustomRange) { $toParsed.ToString('yyyy-MM-dd') } else { (Get-Date).ToString('yyyy-MM-dd') }
                # 支持 || 分隔的多值筛选（合并显示行的下钻要匹配多个原始名）
                $vals = @($val -split '\|\|')
                $rows = @($script:recordsCache | Where-Object {
                    if (-not $_.day -or [string]$_.day -lt $rangeFrom -or [string]$_.day -gt $rangeTo) { return $false }
                    foreach ($v in $vals) {
                        if ($dim -eq 'model') {
                            if ($v -eq '(unknown)') { if (-not [string]$_.model) { return $true } }
                            elseif ([string]$_.model -eq $v) { return $true }
                        } else {
                            if ($v -eq '(未关联项目)') { if (-not [string]$_.project) { return $true } }
                            elseif ([string]$_.project -eq $v) { return $true }
                        }
                    }
                    return $false
                })
                $cfg = $script:cfgCache
                $total = 0L
                $cost = 0.0
                $requests = 0L
                $sessions = @{}
                $dayMap = @{}
                foreach ($r in $rows) {
                    $tk = [long]($r.input + $r.output + $r.cacheRead + $r.cacheWrite)
                    $total += $tk
                    $requests++
                    $sk = [string]$r.session
                    if (-not $sessions.ContainsKey($sk)) { $sessions[$sk] = @{ tokens = 0L; cost = 0.0; model = '' } }
                    $sessions[$sk].tokens += $tk
                    $mk = $(if ($r.model) { [string]$r.model } else { '(unknown)' })
                    if (-not $sessions[$sk].model) { $sessions[$sk].model = $mk }
                    elseif ($sessions[$sk].model -ne $mk) { $sessions[$sk].model = '多个模型' }
                    if (-not $dayMap.ContainsKey([string]$r.day)) { $dayMap[[string]$r.day] = @{ tokens = 0L; cost = 0.0 } }
                    $dayMap[[string]$r.day].tokens += $tk
                    if ($r.tool -eq 'Kimi Code' -and $r.model -and $cfg) {
                        $g = Get-RecordGroup $cfg $r.model
                        $c = Get-RecordCost $cfg $g $r
                        $cost += $c[1]
                        $sessions[$sk].cost += $c[1]
                        $dayMap[[string]$r.day].cost += $c[1]
                    }
                }
                $sessList = @()
                foreach ($k in $sessions.Keys) {
                    $meta = $script:sessionMeta[$k]
                    $sessList += [ordered]@{
                        id = $k
                        title = $(if ($script:hideTitles) { '' } elseif ($meta) { [string]$meta.title } else { '' })
                        project = $(if ($meta) { [string]$meta.project } else { '' })
                        model = [string]$sessions[$k].model
                        tokens = [long]$sessions[$k].tokens
                        costCny = [math]::Round($sessions[$k].cost, 2)
                    }
                }
                $sessList = @($sessList | Sort-Object { $_.tokens } -Descending | Select-Object -First 5)
                $dayList = @()
                foreach ($k in $dayMap.Keys) {
                    $dayList += [ordered]@{ date = $k; tokens = [long]$dayMap[$k].tokens; costCny = [math]::Round($dayMap[$k].cost, 2) }
                }
                $dayList = @($dayList | Sort-Object { $_.tokens } -Descending | Select-Object -First 5)
                $payload = [ordered]@{
                    dimension = $dim; value = $val; days = $rangeDays; from = $rangeFrom; to = $rangeTo
                    tokens = $total; requests = $requests; costCny = [math]::Round($cost, 2)
                    sessions = $sessList; topDays = $dayList
                }
                $buf = $utf8.GetBytes(($payload | ConvertTo-Json -Depth 5 -Compress))
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/audit') {
            if ($req.HttpMethod -ne 'GET') { $res.StatusCode = 405; $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else { $buf = $utf8.GetBytes((Get-AuditReportPayload | ConvertTo-Json -Depth 12 -Compress)) }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/observations') {
            if ($req.HttpMethod -ne 'GET') { $res.StatusCode = 405; $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else {
                $days = 7; $parsedDays = 0
                if ([int]::TryParse([string]$req.QueryString['days'], [ref]$parsedDays) -and $parsedDays -gt 0) { $days = [math]::Min(30, $parsedDays) }
                $buf = $utf8.GetBytes((@{ ok = $true; trend = (Get-RecentPerformanceTrend $days) } | ConvertTo-Json -Depth 6 -Compress))
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/backups') {
            if ($req.HttpMethod -ne 'GET') { $res.StatusCode = 405; $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else { $buf = $utf8.GetBytes((@{ ok = $true; backups = (Get-BackupInventory) } | ConvertTo-Json -Depth 5 -Compress)) }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/backups/preview') {
            if ($req.HttpMethod -ne 'GET') { $res.StatusCode = 405; $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else {
                try {
                    $backup = Get-VerifiedBackupSet ([string]$req.QueryString['id'])
                    $restorable = $true; $restoreError = ''
                    try { [void](Test-RestorableBackupSet $backup) } catch { $restorable = $false; $restoreError = '备份内容无法安全恢复，请勿使用' }
                    $payload = @{ ok = $true; id = $backup.id; createdAt = $backup.createdAt; sizeBytes = $backup.sizeBytes; valid = $backup.valid; restorable = $restorable; restoreError = $restoreError; files = @($backup.files) }
                    $buf = $utf8.GetBytes(($payload | ConvertTo-Json -Depth 5 -Compress))
                } catch { $res.StatusCode = 400; $buf = $utf8.GetBytes((@{ok=$false;error='备份不存在或哈希校验失败'}|ConvertTo-Json -Compress)) }
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/backups/restore') {
            if ($req.HttpMethod -ne 'POST') { $res.StatusCode = 405; $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else {
                try {
                    $origin = [string]$req.Headers['Origin']
                    if ($origin -and $origin -notmatch '^https?://(127\.0\.0\.1|localhost)(:\d+)?$') { $res.StatusCode=403; throw '来源不允许' }
                    if ([string]$req.ContentType -notmatch '(?i)application/json') { $res.StatusCode=415; throw 'Content-Type 必须是 application/json' }
                    if ($req.ContentLength -gt 4096) { throw '请求过大' }
                    $reader = New-Object IO.StreamReader($req.InputStream,[Text.Encoding]::UTF8); $body=$reader.ReadToEnd(); $reader.Close()
                    if ($body.Length -gt 4096) { throw '请求过大' }
                    $j = $body | ConvertFrom-Json
                    if (-not [bool]$j.confirm) { throw '必须明确确认恢复' }
                    if ($script:scanInFlight) { $res.StatusCode=409; throw '扫描进行中，请稍后再恢复' }
                    $backup = Get-VerifiedBackupSet ([string]$j.backupId)
                    [void](Test-RestorableBackupSet $backup)
                    $result = Restore-BackupSelection $backup
                    $buf = $utf8.GetBytes(($result|ConvertTo-Json -Compress))
                } catch {
                    if ($res.StatusCode -eq 200) { $res.StatusCode=400 }
                    $msg = if ($res.StatusCode -eq 409) { '扫描进行中，请稍后再恢复' } elseif ($res.StatusCode -eq 403) { '来源不允许' } elseif ($res.StatusCode -eq 415) { '请求类型不支持' } else { [string]$_.Exception.Message }
                    $buf = $utf8.GetBytes((@{ok=$false;error=$msg}|ConvertTo-Json -Compress))
                }
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/history') {
            $json = '[]'
            if (Test-Path $HistoryFile) {
                try {
                    $h = Get-Content $HistoryFile -Raw -Encoding UTF8 | ConvertFrom-Json
                    $list = @()
                    foreach ($p in $h.PSObject.Properties) {
                        $list += [ordered]@{ date = $p.Name; tokens = [long]$p.Value.tokens; requests = [long]$p.Value.requests; costCny = [double]$p.Value.costCny; firstEstimateCostCny = [double]$p.Value.firstEstimateCostCny; currentCostCny = $(if ($null -ne $p.Value.currentCostCny) { [double]$p.Value.currentCostCny } else { [double]$p.Value.costCny }); pricingVersions = @($p.Value.pricingVersions) }
                    }
                    if ($list.Count -gt 0) { $json = @($list | Sort-Object { $_.date }) | ConvertTo-Json -Depth 4 -Compress }
                } catch { }
            }
            $buf = $utf8.GetBytes($json)
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/notes') {
            if ($req.HttpMethod -ne 'POST') {
                $res.StatusCode = 405
                $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}')
            } else {
                try {
                    $origin = [string]$req.Headers['Origin']
                    if ($origin -and $origin -notmatch '^https?://(127\.0\.0\.1|localhost)(:\d+)?$') {
                        $res.StatusCode = 403
                        throw '来源不允许'
                    }
                    if ([string]$req.ContentType -notmatch '(?i)application/json') {
                        $res.StatusCode = 415
                        throw 'Content-Type 必须是 application/json'
                    }
                    if ($req.ContentLength -gt 10000) { throw '请求过大' }
                    $reader = New-Object IO.StreamReader($req.InputStream, [Text.Encoding]::UTF8)
                    $body = $reader.ReadToEnd(); $reader.Close()
                    if ($body.Length -gt 10000) { throw '请求过大' }
                    $j = $body | ConvertFrom-Json
                    $date = [string]$j.date
                    $note = ([string]$j.note).Trim()
                    $parsedDate = [datetime]::MinValue
                    if (-not [datetime]::TryParseExact($date, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$parsedDate)) { throw '日期格式错误' }
                    if ($note.Length -gt 200) { $note = $note.Substring(0, 200) }
                    $notes = Read-HeatmapNotes
                    if ($note) { $notes[$date] = $note } else { $notes.Remove($date) }
                    if (-not (Save-HeatmapNotes $notes)) { throw '保存失败' }
                    $script:notesCache = $notes
                    $buf = $utf8.GetBytes((@{ ok = $true; date = $date; note = $note } | ConvertTo-Json -Compress))
                } catch {
                    if ($res.StatusCode -eq 200) { $res.StatusCode = 400 }
                    $buf = $utf8.GetBytes((@{ ok = $false; error = [string]$_.Exception.Message } | ConvertTo-Json -Compress))
                }
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/session-analysis') {
            if ($req.HttpMethod -ne 'GET') { $res.StatusCode = 405; $buf = $utf8.GetBytes('{"ok":false,"error":"method not allowed"}') }
            else {
                $sessionId = [string]$req.QueryString['id']
                if (-not $sessionId) { $res.StatusCode = 400; $buf = $utf8.GetBytes('{"ok":false,"error":"缺少会话 id"}') }
                else {
                    $analysis = Invoke-UsageLedgerCommand 'analyze' $sessionId
                    if ($analysis) { $buf = $utf8.GetBytes(($analysis | ConvertTo-Json -Depth 8 -Compress)) }
                    else { $res.StatusCode = 503; $buf = $utf8.GetBytes('{"ok":false,"error":"事件账本尚未就绪"}') }
                }
            }
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } elseif ($path -eq '/api/session') {
            $id = [string]$req.QueryString['id']
            $limit = 20
            $requestedLimit = 0
            if ([int]::TryParse([string]$req.QueryString['limit'], [ref]$requestedLimit) -and $requestedLimit -gt 0) { $limit = [math]::Min(200, $requestedLimit) }
            $detail = @()
            $root = Join-Path $HOME '.kimi-code\sessions'
            if ($id -and (Test-Path $root)) {
                $file = Get-ChildItem $root -Recurse -Filter wire.jsonl | Where-Object { $_.FullName -like "*$id*" } | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
                if ($file) {
                    foreach ($line in [IO.File]::ReadLines($file.FullName)) {
                        if (-not $line.Contains('"type":"usage.record"')) { continue }
                        try { $j = $line | ConvertFrom-Json } catch { continue }
                        if (-not $j.usage) { continue }
                        $timestamp = [long]$j.time
                        $dt = [DateTimeOffset]::FromUnixTimeMilliseconds($timestamp).LocalDateTime
                        $detail += [ordered]@{
                            timestamp = $timestamp; time = $dt.ToString('yyyy-MM-dd HH:mm:ss'); model = [string]$j.model
                            input = [long]$j.usage.inputOther; output = [long]$j.usage.output
                            cacheRead = [long]$j.usage.inputCacheRead; cacheWrite = [long]$j.usage.inputCacheCreation
                        }
                    }
                }
            }
            $orderedDetail = @($detail | Sort-Object { [long]$_.timestamp } -Descending)
            $items = @($orderedDetail | Select-Object -First $limit)
            $payload = [ordered]@{ sessionId = $id; total = $orderedDetail.Count; shown = $items.Count; hasMore = ($orderedDetail.Count -gt $items.Count); latestAt = $(if ($orderedDetail.Count) { [string]$orderedDetail[0].time } else { '' }); items = $items }
            $buf = $utf8.GetBytes(($payload | ConvertTo-Json -Depth 5 -Compress))
            $res.ContentType = 'application/json; charset=utf-8'
            [void](Send-Buf $res $buf)
        } else {
            $res.StatusCode = 404
        }
        Close-Res $res
    } catch {
        Write-Host "请求处理错误 [$path]: $_"
        Write-Host $_.ScriptStackTrace
        try { if ($ctx) { $ctx.Response.Abort() } } catch { }
        if ($pending -and ($pending.IsFaulted -or $pending.IsCanceled)) {
            try { $pending = $listener.GetContextAsync() } catch { break }
        }
    }
    }
} catch {
    $exitReason = "fatal: $($_.Exception.Message)"
    Write-Host "服务致命错误: $_"
    Write-Host $_.ScriptStackTrace
} finally {
    try { $listener.Stop(); $listener.Close() } catch { }
    if ($script:workerPersistent -and $script:worker) {
        try { if (-not $script:worker.HasExited) { $script:worker.Kill(); [void]$script:worker.WaitForExit(3000) }; $script:worker.Dispose() } catch { }
        Remove-Item -LiteralPath "$($script:workerOutput).persistent-state", "$($script:workerOutput).persistent-history", "$($script:workerOutput).watch", $script:workerRequestFile -Force -ErrorAction SilentlyContinue
    }
    try { $instMutex.ReleaseMutex(); $instMutex.Dispose() } catch { }
    Write-ScanLog "server exit ($exitReason)"
}
