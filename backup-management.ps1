function Get-VerifiedBackupSet([string]$id) {
    if ($id -notmatch '^backup-\d{8}-\d{6}-[a-f0-9]{8}$') { throw '备份编号格式无效' }
    $backupRoot = [IO.Path]::GetFullPath((Join-Path $OutDir 'backups'))
    $directory = [IO.Path]::GetFullPath((Join-Path $backupRoot $id))
    $prefix = $backupRoot.TrimEnd([IO.Path]::DirectorySeparatorChar,[IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
    if (-not $directory.StartsWith($prefix,[StringComparison]::OrdinalIgnoreCase) -or -not (Test-Path -LiteralPath $directory -PathType Container)) { throw '备份不存在' }
    $manifest = [IO.File]::ReadAllText((Join-Path $directory 'manifest.json'),[Text.Encoding]::UTF8)|ConvertFrom-Json
    if ([int]$manifest.schema -ne 1 -or -not $manifest.files) { throw '备份清单版本无效' }
    $allowed = @('monitor-state.json','history.json','snapshot.json','monitor-config.json','heatmap-config.json','heatmap-notes.json')
    $entries = @(); $totalBytes = 0L
    foreach ($name in $allowed) {
        $property = $manifest.files.PSObject.Properties[$name]
        if (-not $property) { throw "备份清单缺少文件：$name" }
        $filePath = Join-Path $directory $name
        $expected = [string]$property.Value
        if ($expected -eq 'absent') {
            if (Test-Path -LiteralPath $filePath) { throw "备份缺失标记与文件冲突：$name" }
            $entries += @{ name = $name; present = $false; valid = $true; sizeBytes = 0L }
        } else {
            if ($expected -notmatch '^[A-Fa-f0-9]{64}$' -or -not (Test-Path -LiteralPath $filePath -PathType Leaf)) { throw "备份文件缺失或校验清单无效：$name" }
            $actual = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256 -ErrorAction Stop).Hash
            if ($actual -ne $expected) { throw "备份校验失败：$name" }
            $size = [long](Get-Item -LiteralPath $filePath).Length; $totalBytes += $size
            $entries += @{ name = $name; present = $true; valid = $true; sizeBytes = $size }
        }
    }
    [pscustomobject]@{ id = $id; directory = $directory; createdAt = [string]$manifest.createdAt; configFingerprint = [string]$manifest.configFingerprint; files = @($entries); sizeBytes = $totalBytes; valid = $true; manifest = $manifest }
}

function Test-RestorableBackupSet($backup) {
    foreach ($required in @('monitor-state.json','history.json','snapshot.json','monitor-config.json')) {
        $entry = $backup.manifest.files.PSObject.Properties[$required]
        if (-not $entry -or [string]$entry.Value -eq 'absent') { throw "备份缺少必需文件：$required" }
    }
    [void](Load-MonitorConfig (Join-Path $backup.directory 'monitor-config.json'))
    $state = [IO.File]::ReadAllText((Join-Path $backup.directory 'monitor-state.json'),[Text.Encoding]::UTF8)|ConvertFrom-Json
    if (-not $state.files) { throw '扫描状态文件结构无效' }
    $history = [IO.File]::ReadAllText((Join-Path $backup.directory 'history.json'),[Text.Encoding]::UTF8)|ConvertFrom-Json
    if ($null -eq $history -or $history -isnot [pscustomobject]) { throw '历史汇总文件结构无效' }
    $snapshot = [IO.File]::ReadAllText((Join-Path $backup.directory 'snapshot.json'),[Text.Encoding]::UTF8)|ConvertFrom-Json
    if (-not $snapshot.totals -or -not $snapshot.heatmap) { throw '数据快照结构无效' }
    foreach ($optional in @('heatmap-config.json','heatmap-notes.json')) {
        if ($backup.manifest.files.PSObject.Properties[$optional].Value -ne 'absent') { [void]([IO.File]::ReadAllText((Join-Path $backup.directory $optional),[Text.Encoding]::UTF8)|ConvertFrom-Json) }
    }
    return $true
}

function Get-BackupInventory {
    $root = Join-Path $OutDir 'backups'
    $items = @()
    $retention = 8
    try { if ($script:cfgCache -and $script:cfgCache.backupRetention) { $retention = [int]$script:cfgCache.backupRetention } } catch { }
    if ($retention -lt 1 -or $retention -gt 100) { $retention = 8 }
    foreach ($dir in @(Get-ChildItem -LiteralPath $root -Directory -Filter 'backup-*' -ErrorAction SilentlyContinue | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First $retention)) {
        try {
            $verified = Get-VerifiedBackupSet $dir.Name
            $items += @{ id = $verified.id; createdAt = $verified.createdAt; sizeBytes = $verified.sizeBytes; valid = $true; files = @($verified.files | ForEach-Object { $_.name }) }
        } catch { $items += @{ id = [string]$dir.Name; createdAt = $dir.LastWriteTimeUtc.ToString('o'); sizeBytes = 0L; valid = $false; error = '备份文件缺失或校验未通过' } }
    }
    return ,$items
}


function Restore-BackupSelection($backup) {
    if ($script:scanInFlight) { throw '扫描进行中，稍后再执行恢复' }
    $currentBackup = Save-PeriodicBackup -Force
    if (-not $currentBackup -or -not (Test-Path -LiteralPath (Join-Path $currentBackup 'manifest.json'))) { throw '恢复前备份当前数据失败，未执行恢复' }
    if ($script:worker) {
        try { if (-not $script:worker.HasExited) { $script:worker.Kill(); [void]$script:worker.WaitForExit(5000) }; $script:worker.Dispose() }
        catch { throw '无法安全停止常驻扫描进程，未执行恢复' }
        $script:worker = $null; $script:workerPersistent = $false; $script:scanInFlight = $false
        Remove-Item -LiteralPath "$($script:workerOutput).persistent-state", "$($script:workerOutput).persistent-history", $script:workerRequestFile -Force -ErrorAction SilentlyContinue
    }
    $transactionId = Commit-BackupRestore $backup.directory $backup.manifest
    $script:cache = $null; $script:cacheTime = [datetime]::MinValue
    $script:recordsCache = @(); $script:sessionMeta = @{}; $script:cfgCache = $null
    $script:notesCache = Read-HeatmapNotes
    $script:snapshotData = [IO.File]::ReadAllText($SnapshotFile,[Text.Encoding]::UTF8)|ConvertFrom-Json
    $script:workerError = ''; $script:workerErrorCode = ''; $script:workerFailedAt = [datetime]::MinValue
    Start-Scan
    return @{ ok = $true; backupId = $backup.id; safetyBackup = [IO.Path]::GetFileName($currentBackup); transactionId = $transactionId; scanPending = [bool]$script:scanInFlight }
}
