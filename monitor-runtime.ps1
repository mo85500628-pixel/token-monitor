function Save-AutoAuditState {
    if ($ScanOutput) { return }
    $tmp = "$AutoAuditStateFile.$PID.tmp"
    try {
        $obj = @{ schemaVersion = 1; lastStartedAt = $(if ($script:autoAuditLastStartedAt -eq [datetime]::MinValue) { '' } else { $script:autoAuditLastStartedAt.ToString('o') }); lastCompletedAt = $(if ($script:autoAuditLastCompletedAt -eq [datetime]::MinValue) { '' } else { $script:autoAuditLastCompletedAt.ToString('o') }); lastStatus = [string]$script:autoAuditLastStatus; lastReport = [string]$script:autoAuditLastReport }
        [IO.File]::WriteAllText($tmp, ($obj | ConvertTo-Json -Compress), [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $AutoAuditStateFile -Force
    } catch { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
}

function Load-AutoAuditState {
    if ($ScanOutput -or -not (Test-Path -LiteralPath $AutoAuditStateFile -PathType Leaf)) { return }
    try {
        $state = [IO.File]::ReadAllText($AutoAuditStateFile, [Text.Encoding]::UTF8) | ConvertFrom-Json
        if ($state.lastStartedAt) { try { $script:autoAuditLastStartedAt = [datetime]::Parse([string]$state.lastStartedAt) } catch { } }
        if ($state.lastCompletedAt) { try { $script:autoAuditLastCompletedAt = [datetime]::Parse([string]$state.lastCompletedAt) } catch { } }
        $script:autoAuditLastStatus = [string]$state.lastStatus
        $script:autoAuditLastReport = [string]$state.lastReport
        if ($script:autoAuditLastStatus -eq 'running' -and $script:autoAuditLastStartedAt -ne [datetime]::MinValue -and ((Get-Date) - $script:autoAuditLastStartedAt).TotalHours -gt 2) {
            $script:autoAuditLastStatus = 'abandoned'
            $script:autoAuditLastCompletedAt = Get-Date
            Save-AutoAuditState
        }
    } catch { }
}

function Update-AutoAuditProcess {
    if (-not $script:autoAuditProcess) { return }
    try { $script:autoAuditProcess.Refresh() } catch { }
    if (-not $script:autoAuditProcess.HasExited) { return }
    $exitCode = 1
    try { $exitCode = [int]$script:autoAuditProcess.ExitCode } catch { }
    $script:autoAuditLastCompletedAt = Get-Date
    $script:autoAuditLastStatus = if ($exitCode -eq 0) { 'completed' } else { 'failed' }
    try {
        $latest = Get-ChildItem -LiteralPath (Join-Path $OutDir 'rebuild-previews') -Directory -Filter '????????-??????-????????' -ErrorAction SilentlyContinue | Where-Object { $_.LastWriteTime -ge $script:autoAuditLastStartedAt } | Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if ($latest -and (Test-Path -LiteralPath (Join-Path $latest.FullName 'preview.json'))) { $script:autoAuditLastReport = [IO.Path]::GetFileName($latest.FullName) }
    } catch { }
    Write-ScanLog "automatic audit finished status=$($script:autoAuditLastStatus) exitCode=$exitCode report=$($script:autoAuditLastReport)"
    Save-AutoAuditState
    try { $script:autoAuditProcess.Dispose() } catch { }
    $script:autoAuditProcess = $null
}

function Start-AutoAuditIfDue {
    if ($ScanOutput -or -not $script:cfgCache -or -not [bool]$script:cfgCache.autoAuditEnabled) { return }
    Update-AutoAuditProcess
    if ($script:autoAuditProcess -or $script:backupIntegrityProcess) { return }
    $idleSeconds = ((Get-Date) - $script:lastRequest).TotalSeconds
    if ($idleSeconds -lt [int]$script:cfgCache.autoAuditIdleSeconds -or $script:scanInFlight) { return }
    if ($script:autoAuditLastCompletedAt -ne [datetime]::MinValue -and ((Get-Date) - $script:autoAuditLastCompletedAt).TotalHours -lt [int]$script:cfgCache.autoAuditIntervalHours) { return }
    $auditScript = Join-Path $OutDir 'Rebuild-Preview.ps1'
    if (-not (Test-Path -LiteralPath $auditScript -PathType Leaf)) { return }
    try {
        $script:autoAuditLastStartedAt = Get-Date
        $script:autoAuditLastStatus = 'running'
        Save-AutoAuditState
        $script:autoAuditProcess = Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -PassThru -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File',('"' + $auditScript + '"'),'-NoOpen')
        $script:autoAuditLastReport = ''
        Write-ScanLog "automatic audit started idleSeconds=$([math]::Round($idleSeconds,0)) intervalHours=$($script:cfgCache.autoAuditIntervalHours)"
    } catch {
        $script:autoAuditLastStatus = 'failed'
        $script:autoAuditLastCompletedAt = Get-Date
        Save-AutoAuditState
        Write-ScanLog "automatic audit launch failed: $($_.Exception.Message)"
        $script:autoAuditProcess = $null
    }
}

function Get-BackupIntegrityAuditState {
    if (-not (Test-Path -LiteralPath $BackupIntegrityStateFile -PathType Leaf)) {
        return [pscustomobject]@{ status='never'; startedAt=''; completedAt=''; checkedCount=0; validCount=0; invalidCount=0; failedBackups=@(); error='' }
    }
    try { return [IO.File]::ReadAllText($BackupIntegrityStateFile,[Text.Encoding]::UTF8) | ConvertFrom-Json }
    catch { return [pscustomobject]@{ status='state_invalid'; startedAt=''; completedAt=''; checkedCount=0; validCount=0; invalidCount=0; failedBackups=@(); error='核查状态文件无法读取' } }
}

function Save-BackupIntegrityAuditState($state) {
    $tmp = "$BackupIntegrityStateFile.$PID.tmp"
    try {
        [IO.File]::WriteAllText($tmp,($state|ConvertTo-Json -Depth 8 -Compress),[Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $BackupIntegrityStateFile -Force
    } catch { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue; throw }
}

function Update-BackupIntegrityAuditProcess {
    if (-not $script:backupIntegrityProcess) { return }
    try { $script:backupIntegrityProcess.Refresh() } catch { }
    if (-not $script:backupIntegrityProcess.HasExited) { return }
    $exitCode = 1
    try { $exitCode = [int]$script:backupIntegrityProcess.ExitCode } catch { }
    $state = Get-BackupIntegrityAuditState
    if ([string]$state.status -eq 'running') {
        $state.status = if ($exitCode -eq 0) { 'completed_without_result' } else { 'failed' }
        $state.completedAt = (Get-Date).ToString('o')
        if (-not $state.error) { $state.error = '核查进程未生成结果文件' }
        try { Save-BackupIntegrityAuditState $state } catch { }
    }
    Write-ScanLog "backup integrity audit finished status=$($state.status) exitCode=$exitCode checked=$($state.checkedCount) invalid=$($state.invalidCount)"
    try { $script:backupIntegrityProcess.Dispose() } catch { }
    $script:backupIntegrityProcess = $null
}

function Start-AutoBackupIntegrityAuditIfDue {
    if ($ScanOutput -or -not $script:cfgCache -or -not [bool]$script:cfgCache.autoAuditEnabled -or -not [bool]$script:cfgCache.backupIntegrityAuditEnabled -or $script:scanInFlight) { return }
    Update-BackupIntegrityAuditProcess
    if ($script:backupIntegrityProcess -or $script:autoAuditProcess) { return }
    $backupRoot = Join-Path $OutDir 'backups'
    if (-not (Get-ChildItem -LiteralPath $backupRoot -Directory -Filter 'backup-*' -ErrorAction SilentlyContinue | Select-Object -First 1)) { return }
    $state = Get-BackupIntegrityAuditState
    if ([string]$state.status -eq 'running') {
        $started = [datetime]::MinValue
        try { $started = [datetime]::Parse([string]$state.startedAt) } catch { }
        if ($started -ne [datetime]::MinValue -and ((Get-Date) - $started).TotalHours -lt 2) { return }
        $state.status = 'interrupted'
        $state.completedAt = (Get-Date).ToString('o')
        $state.error = '上一次备份核查没有正常结束'
        try { Save-BackupIntegrityAuditState $state } catch { }
    }
    $completed = [datetime]::MinValue
    try { if ($state.completedAt) { $completed = [datetime]::Parse([string]$state.completedAt) } } catch { }
    if ($completed -ne [datetime]::MinValue -and ((Get-Date) - $completed).TotalHours -lt [int]$script:cfgCache.autoAuditIntervalHours) { return }
    $auditScript = Join-Path $OutDir 'Test-BackupIntegrity.ps1'
    if (-not (Test-Path -LiteralPath $auditScript -PathType Leaf)) { return }
    $now = Get-Date
    $running = [ordered]@{ schemaVersion=1; status='running'; startedAt=$now.ToString('o'); completedAt=[string]$state.completedAt; checkedCount=0; validCount=0; invalidCount=0; checkedBackups=@(); failedBackups=@(); error='' }
    try {
        Save-BackupIntegrityAuditState $running
        $script:backupIntegrityProcess = Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden -PassThru -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File',('"' + $auditScript + '"'),'-Root',('"' + $OutDir + '"'))
        Write-ScanLog "backup integrity audit started idleSeconds=$([math]::Round($idleSeconds,0)) intervalHours=$($script:cfgCache.autoAuditIntervalHours)"
    } catch {
        $running.status='failed';$running.completedAt=(Get-Date).ToString('o');$running.error='核查进程启动失败'
        try { Save-BackupIntegrityAuditState $running } catch { }
        Write-ScanLog "backup integrity audit launch failed: $($_.Exception.Message)"
        $script:backupIntegrityProcess=$null
    }
}


function Get-CachedUsageSourceRecords([string]$root, $source) {
    $cached = [System.Collections.Generic.List[object]]::new()
    $prefix = $root.TrimEnd([IO.Path]::DirectorySeparatorChar,[IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
    foreach ($path in @($script:fileState.Keys)) {
        if (-not [string]$path.StartsWith($prefix,[StringComparison]::OrdinalIgnoreCase) -or $script:fileState[$path].archived) { continue }
        $script:scanFilesSeen[$path] = $true
        foreach ($record in @($script:fileState[$path].recs)) { $cached.Add($record) }
        $source.cachedFiles++
        $source.records += @($script:fileState[$path].recs).Count
        if (-not $script:fileState[$path].invalidRecordsKnown) { $source.invalidRecordsKnown = $false }
        else { $source.invalidRecords += [int]$script:fileState[$path].invalidRecords }
    }
    return ,$cached.ToArray()
}

function Get-BackupPolicy {
    $cfg = $script:cfgCache
    $retention = 8
    $mirrorPath = ''
    if ($cfg) {
        try { $retention = [int]$cfg.backupRetention } catch { }
        $mirrorPath = [string]$cfg.backupMirrorPath
    }
    if ($retention -lt 1 -or $retention -gt 100) { $retention = 8 }
    return @{ retention = $retention; mirrorPath = $mirrorPath }
}

function Test-BackupMirrorCopy([string]$sourceDirectory, [string]$destinationDirectory, $sourceManifest) {
    try {
        $manifestPath = Join-Path $destinationDirectory 'manifest.json'
        if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { return $false }
        $mirrorManifest = [IO.File]::ReadAllText($manifestPath,[Text.Encoding]::UTF8) | ConvertFrom-Json
        foreach ($entry in $sourceManifest.files.PSObject.Properties) {
            $copyEntry = $mirrorManifest.files.PSObject.Properties[[string]$entry.Name]
            if (-not $copyEntry -or [string]$copyEntry.Value -ne [string]$entry.Value) { return $false }
            if ([string]$entry.Value -eq 'absent') { continue }
            $copyPath = Join-Path $destinationDirectory ([string]$entry.Name)
            if (-not (Test-Path -LiteralPath $copyPath -PathType Leaf) -or (Get-FileHash -LiteralPath $copyPath -Algorithm SHA256 -ErrorAction Stop).Hash -ne [string]$entry.Value) { return $false }
        }
        return $true
    } catch { return $false }
}

function Sync-BackupMirror([string]$sourceDirectory, [string]$mirrorPath, [int]$retention) {
    if ([string]::IsNullOrWhiteSpace($mirrorPath)) { return }
    $staging = ''
    $stale = ''
    try {
        $destinationRoot = [IO.Path]::GetFullPath([Environment]::ExpandEnvironmentVariables($mirrorPath))
        if (-not [IO.Path]::IsPathRooted($destinationRoot) -or $destinationRoot.StartsWith('\\')) { throw '镜像路径必须是本机绝对路径' }
        $appRoot = [IO.Path]::GetFullPath($OutDir).TrimEnd([IO.Path]::DirectorySeparatorChar,[IO.Path]::AltDirectorySeparatorChar)
        $appPrefix = $appRoot + [IO.Path]::DirectorySeparatorChar
        if ([string]::Equals($destinationRoot,$appRoot,[StringComparison]::OrdinalIgnoreCase) -or $destinationRoot.StartsWith($appPrefix,[StringComparison]::OrdinalIgnoreCase)) { throw '镜像目录不能位于 Token Monitor 程序目录内' }
        New-Item -ItemType Directory -Path $destinationRoot -Force -ErrorAction Stop | Out-Null
        $backupName = [IO.Path]::GetFileName($sourceDirectory)
        $destination = Join-Path $destinationRoot $backupName
        $sourceManifest = [IO.File]::ReadAllText((Join-Path $sourceDirectory 'manifest.json'),[Text.Encoding]::UTF8) | ConvertFrom-Json
        if (-not (Test-BackupMirrorCopy $sourceDirectory $destination $sourceManifest)) {
            if (Test-Path -LiteralPath $destination) {
                $stale = Join-Path $destinationRoot ('.stale-' + $backupName + '-' + [guid]::NewGuid().ToString('N'))
                Move-Item -LiteralPath $destination -Destination $stale -ErrorAction Stop
            }
            $staging = Join-Path $destinationRoot ('.staging-' + $backupName + '-' + [guid]::NewGuid().ToString('N'))
            New-Item -ItemType Directory -Path $staging -ErrorAction Stop | Out-Null
            Get-ChildItem -LiteralPath $sourceDirectory -Force -ErrorAction Stop | ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination $staging -Recurse -Force -ErrorAction Stop }
            if (-not (Test-BackupMirrorCopy $sourceDirectory $staging $sourceManifest)) { throw '镜像备份副本哈希校验失败' }
            Move-Item -LiteralPath $staging -Destination $destination -ErrorAction Stop | Out-Null
            $staging = ''
            if ($stale) { Remove-Item -LiteralPath $stale -Recurse -Force -ErrorAction Stop; $stale = '' }
        }
        $copies = @(Get-ChildItem -LiteralPath $destinationRoot -Directory -Filter 'backup-*' -ErrorAction SilentlyContinue | Sort-Object LastWriteTimeUtc -Descending)
        foreach ($old in @($copies | Select-Object -Skip $retention)) { Remove-Item -LiteralPath $old.FullName -Recurse -Force -ErrorAction Stop }
        Write-ScanLog "backup mirror created name=$backupName"
    } catch {
        if ($staging) { Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue }
        if ($stale -and -not (Test-Path -LiteralPath (Join-Path $destinationRoot $backupName))) { Move-Item -LiteralPath $stale -Destination (Join-Path $destinationRoot $backupName) -ErrorAction SilentlyContinue }
        Write-ScanLog "backup mirror failed: $($_.Exception.Message)"
    }
}

function Save-PeriodicBackup([switch]$Force) {
    $backupRoot = Join-Path $OutDir 'backups'
    $backupPolicy = Get-BackupPolicy
    $latest = Get-ChildItem -LiteralPath $backupRoot -Directory -Filter 'backup-*' -ErrorAction SilentlyContinue | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
    $configPath = Join-Path $OutDir 'monitor-config.json'
    $configFingerprint = try { (Get-FileHash -LiteralPath $configPath -Algorithm SHA256 -ErrorAction Stop).Hash } catch { 'missing' }
    if ($latest) {
        try {
            $manifest = [IO.File]::ReadAllText((Join-Path $latest.FullName 'manifest.json'),[Text.Encoding]::UTF8)|ConvertFrom-Json
            $age = (Get-Date).Date - ([datetime]$manifest.createdAt).Date
            if (-not $Force -and $age.TotalDays -lt 7 -and [string]$manifest.configFingerprint -eq $configFingerprint) {
                $complete = @(Get-ChildItem -LiteralPath $backupRoot -Directory -Filter 'backup-*' -ErrorAction SilentlyContinue | Sort-Object LastWriteTimeUtc -Descending)
                foreach ($old in @($complete | Select-Object -Skip $backupPolicy.retention)) { Remove-Item -LiteralPath $old.FullName -Recurse -Force -ErrorAction Stop }
                Sync-BackupMirror $latest.FullName $backupPolicy.mirrorPath $backupPolicy.retention
                return
            }
        } catch { }
    }
    $stamp = (Get-Date).ToString('yyyyMMdd-HHmmss') + '-' + [guid]::NewGuid().ToString('N').Substring(0,8)
    $staging = Join-Path $backupRoot ('.staging-backup-' + $stamp)
    $final = Join-Path $backupRoot ('backup-' + $stamp)
    try {
        New-Item -ItemType Directory -Path $backupRoot -Force -ErrorAction Stop | Out-Null
        New-Item -ItemType Directory -Path $staging -Force -ErrorAction Stop | Out-Null
        $files = @{}
        foreach ($name in @('monitor-state.json','history.json','snapshot.json','monitor-config.json','heatmap-config.json','heatmap-notes.json')) {
            $source = Join-Path $OutDir $name
            if (Test-Path -LiteralPath $source) {
                Copy-Item -LiteralPath $source -Destination (Join-Path $staging $name) -ErrorAction Stop | Out-Null
                $files[$name] = (Get-FileHash -LiteralPath (Join-Path $staging $name) -Algorithm SHA256 -ErrorAction Stop).Hash
            } else { $files[$name] = 'absent' }
        }
        $manifest = @{ schema = 1; createdAt = (Get-Date).ToString('o'); configFingerprint = $configFingerprint; files = $files }
        [IO.File]::WriteAllText((Join-Path $staging 'manifest.json'),($manifest|ConvertTo-Json -Depth 4 -Compress),[Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $staging -Destination $final -ErrorAction Stop | Out-Null
        $complete = @(Get-ChildItem -LiteralPath $backupRoot -Directory -Filter 'backup-*' -ErrorAction SilentlyContinue | Sort-Object LastWriteTimeUtc -Descending)
        foreach ($old in @($complete | Select-Object -Skip $backupPolicy.retention)) { Remove-Item -LiteralPath $old.FullName -Recurse -Force -ErrorAction Stop }
        Sync-BackupMirror $final $backupPolicy.mirrorPath $backupPolicy.retention
        Write-ScanLog "periodic backup created files=$($files.Count) retained=$($backupPolicy.retention) mirrored=$([bool]$backupPolicy.mirrorPath)"
        return [string]$final
    } catch {
        Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue
        Write-ScanLog "periodic backup failed: $($_.Exception.Message)"
        return $null
    }
}

function Write-RuntimeObservation($data) {
    $path = Join-Path $OutDir 'runtime-observations.jsonl'
    try {
        $serviceMemory = $null; $workerMemory = $null; $stateBytes = $null
        try { $serviceMemory = [math]::Round((Get-Process -Id $PID).WorkingSet64 / 1MB,1) } catch { }
        try { if ($script:worker -and -not $script:worker.HasExited) { $workerMemory = [math]::Round($script:worker.WorkingSet64 / 1MB,1) } } catch { }
        try { $stateBytes = [long](Get-Item -LiteralPath $stateFile).Length } catch { }
        $entry = @{ time = (Get-Date).ToString('o'); generatedAt = [string]$data.generatedAt; scanDurationMs = $script:lastScanDurationMs; workerTimings = $script:lastScanTimings; serviceMemoryMB = $serviceMemory; workerMemoryMB = $workerMemory; workerPeakMB = $(if($null -ne $script:lastWorkerPeakBytes){[math]::Round($script:lastWorkerPeakBytes/1MB,1)}else{$null}); workerCpuSeconds = $script:lastWorkerCpuSeconds; stateBytes = $stateBytes; records = @($script:recordsCache).Count }
        [IO.File]::AppendAllText($path,($entry|ConvertTo-Json -Depth 4 -Compress)+"`n",[Text.UTF8Encoding]::new($false))
        if ((Get-Item -LiteralPath $path).Length -gt 1MB) { Move-Item -LiteralPath $path -Destination "$path.1" -Force }
    } catch { Write-ScanLog "runtime observation failed: $($_.Exception.Message)" }
}

$script:hideTitles = $false
$script:recordsCache = @()
$script:recordsByFile = @{}
$script:recordCacheReady = $false
$script:stateLoaded = $false
$script:cfgCache = $null
$script:notesCache = @{}

function Read-HeatmapNotes {
    $h = @{}
    if (Test-Path $NotesFile) {
        try {
            $o = Get-Content $NotesFile -Raw -Encoding UTF8 | ConvertFrom-Json
            foreach ($p in $o.PSObject.Properties) { $h[[string]$p.Name] = [string]$p.Value }
        } catch { }
    }
    return $h
}

function Save-HeatmapNotes($h) {
    $tmp = "$NotesFile.$PID.tmp"
    try {
        $json = $h | ConvertTo-Json -Depth 4 -Compress
        [IO.File]::WriteAllText($tmp, $json, [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $NotesFile -Force
        return $true
    } catch {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        return $false
    }
}

function Read-HeatmapUi {
    $cfg = @{
        defaultDays = 182
        matrixDays = 90
        barDays = 14
        ignoredUnpricedModels = @()
        cell = @{ visual = 18; hit = 24; gap = 5; row = 40; label = 190 }
        aliases = @{}
        hideSessionTitles = $false
        simulator = @{ defaultDays = 30; defaultGrowthPercent = 0; defaultPricePercent = 0; defaultCacheDeltaPercent = 0 }
    }
    if (Test-Path $UiFile) {
        try {
            $o = Get-Content $UiFile -Raw -Encoding UTF8 | ConvertFrom-Json
            if ($null -ne $o.defaultDays) { $cfg.defaultDays = [int]$o.defaultDays }
            if ($null -ne $o.matrixDays) { $cfg.matrixDays = [int]$o.matrixDays }
            if ($null -ne $o.barDays) { $cfg.barDays = [int]$o.barDays }
            if ($o.ignoredUnpricedModels) { $cfg.ignoredUnpricedModels = @($o.ignoredUnpricedModels | ForEach-Object { [string]$_ }) }
            if ($null -ne $o.hideSessionTitles) { $cfg.hideSessionTitles = ConvertTo-ConfigBool $o.hideSessionTitles $false }
            if ($o.simulator) {
                foreach ($k in 'defaultDays', 'defaultGrowthPercent', 'defaultPricePercent', 'defaultCacheDeltaPercent') {
                    if ($null -ne $o.simulator.$k) { $cfg.simulator[$k] = [double]$o.simulator.$k }
                }
            }
            if ($o.cell) {
                foreach ($k in 'visual', 'hit', 'gap', 'row', 'label') {
                    if ($null -ne $o.cell.$k) { $cfg.cell[$k] = [int]$o.cell.$k }
                }
            }
            if ($o.aliases) {
                foreach ($p in $o.aliases.PSObject.Properties) { $cfg.aliases[[string]$p.Name] = [string]$p.Value }
            }
        } catch { }
    }
    return $cfg
}

function Load-State {
    if (-not (Test-Path $stateFile)) { return }
    try {
        $s = Get-Content $stateFile -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($s.files) {
            $priceFingerprintNames = @('costPricingFingerprint','firstCostPricingFingerprint','cacheSavingPricingFingerprint','firstCacheSavingPricingFingerprint')
            $priceFingerprintTable = @($s.pricingFingerprintTable)
            # 价格指纹展开是冷启动热点：Add-Member 单次约 0.8ms/条，上万条记录要近 20 秒。
            # 改复用同一组 PSNoteProperty 实例（属性只读，可安全共享）并直接挂到对象上。
            $pricePropertyCache = @{}
            $loadedFileState = @{}
            foreach ($p in $s.files.PSObject.Properties) {
                $v = $p.Value
                $records = @($v.recs)
                foreach ($record in $records) {
                    if (-not $record -or -not $record.PSObject.Properties['priceRefs']) { continue }
                    $refs = $record.priceRefs
                    for ($i = 0; $i -lt $priceFingerprintNames.Count -and $i -lt $refs.Count; $i++) {
                        $index = [int]$refs[$i]
                        if ($index -lt 0 -or $index -ge $priceFingerprintTable.Count) { continue }
                        $cacheKey = "$i|$index"
                        $noteProperty = $pricePropertyCache[$cacheKey]
                        if (-not $noteProperty) {
                            $noteProperty = New-Object System.Management.Automation.PSNoteProperty($priceFingerprintNames[$i], [string]$priceFingerprintTable[$index])
                            $pricePropertyCache[$cacheKey] = $noteProperty
                        }
                        $record.PSObject.Properties.Add($noteProperty)
                    }
                    $record.PSObject.Properties.Remove('priceRefs')
                }
                $loadedFileState[$p.Name] = @{ size = [long]$v.size; pos = [long]$v.pos; recs = $records; invalidRecords = [int]$v.invalidRecords; invalidRecordsKnown = [bool]($null -ne $v.PSObject.Properties['invalidRecordsKnown'] -and $v.invalidRecordsKnown); kind = [string]$v.kind; project = [string]$v.project; writeTicks = [long]$v.writeTicks; creationTicks = [long]$v.creationTicks; boundaryHash = [string]$v.boundaryHash; hashVersion = [int]$v.hashVersion; heatmapRollup = $v.heatmapRollup; heatmapRollupFingerprint = [string]$v.heatmapRollupFingerprint; heatmapRollupCount = [int]$v.heatmapRollupCount; heatmapRollupAppendStart = [int]$v.heatmapRollupAppendStart; archived = [bool]$v.archived; archivedAt = [string]$v.archivedAt; codexParser = $(if ($null -ne $v.PSObject.Properties['codexParser']) { [int]$v.codexParser } else { 0 }) }
            }
            $script:fileState = $loadedFileState
        }
        $script:notifyLevel = [int]$s.notifyLevel
        $script:notifyMonth = [string]$s.notifyMonth
        if ($s.stateMaintenance -and $s.stateMaintenance.lastCompactionAt) { try { $script:lastStateCompactionAt = [datetime]::Parse([string]$s.stateMaintenance.lastCompactionAt) } catch { } }
        if ($s.priceHistory -and $s.priceHistory.versions) { $script:pricingHistoryVersions = @($s.priceHistory.versions) }
        if ($s.overallRollup -and $s.overallRollupFingerprint) {
            $script:overallRollupCache = ConvertTo-RollupData $s.overallRollup
            $script:overallRollupFingerprint = [string]$s.overallRollupFingerprint
        }
    } catch { }
}

function ConvertTo-CompactFileState($files) {
    $fieldNames = @('costPricingFingerprint','firstCostPricingFingerprint','cacheSavingPricingFingerprint','firstCacheSavingPricingFingerprint')
    $fieldIndexes = @{}; for ($i = 0; $i -lt $fieldNames.Count; $i++) { $fieldIndexes[$fieldNames[$i]] = $i }
    $fingerprintIndexes = @{}
    $fingerprintTable = [System.Collections.Generic.List[string]]::new()
    $compactFiles = @{}
    foreach ($path in $files.Keys) {
        $sourceFile = $files[$path]
        $targetFile = @{}
        foreach ($key in $sourceFile.Keys) { if ([string]$key -ne 'recs') { $targetFile[[string]$key] = $sourceFile[$key] } }
        $records = [System.Collections.Generic.List[object]]::new()
        foreach ($record in @($sourceFile.recs)) {
            if ($null -eq $record) { continue }
            $targetRecord = @{}
            $refs = [int[]]@(-1,-1,-1,-1)
            $hasRefs = $false
            foreach ($property in $record.PSObject.Properties) {
                $name = [string]$property.Name
                if ($fieldIndexes.ContainsKey($name)) {
                    $fingerprint = [string]$property.Value
                    if ($fingerprint) {
                        if (-not $fingerprintIndexes.ContainsKey($fingerprint)) { $fingerprintIndexes[$fingerprint] = $fingerprintTable.Count; $fingerprintTable.Add($fingerprint) }
                        $refs[[int]$fieldIndexes[$name]] = [int]$fingerprintIndexes[$fingerprint]
                        $hasRefs = $true
                    }
                } elseif ($name -ne 'priceRefs') { $targetRecord[$name] = $property.Value }
            }
            if ($hasRefs) { $targetRecord.priceRefs = $refs }
            $records.Add($targetRecord)
        }
        $targetFile.recs = $records.ToArray()
        $compactFiles[[string]$path] = $targetFile
    }
    return @{ files = $compactFiles; fingerprints = $fingerprintTable.ToArray() }
}

function Save-State([switch]$Force) {
    $script:lastStateCheckpointed = $false
    if (-not $script:stateDirty) { return $false }
    $interval = if ($script:stateSaveIntervalSeconds -gt 0) { [int]$script:stateSaveIntervalSeconds } else { 60 }
    $canDefer = $PersistentWorker -and -not $Force -and $script:lastStateSaveAt -ne [datetime]::MinValue -and ((Get-Date) - $script:lastStateSaveAt).TotalSeconds -lt $interval
    if ($canDefer) { return $false }
    $tmp = "$stateFile.$PID.tmp"
    try {
        $compactState = ConvertTo-CompactFileState $script:fileState
        $obj = @{ schemaVersion = 2; pricingFingerprintTable = @($compactState.fingerprints); files = $compactState.files; notifyLevel = $script:notifyLevel; notifyMonth = $script:notifyMonth; stateMaintenance = @{ lastCompactionAt = $(if ($script:lastStateCompactionAt -eq [datetime]::MinValue) { '' } else { $script:lastStateCompactionAt.ToString('o') }) }; overallRollup = $script:overallRollupCache; overallRollupFingerprint = $script:overallRollupFingerprint; priceHistory = @{ versions = @($script:pricingHistoryVersions) } }
        $json = $obj | ConvertTo-Json -Depth 12 -Compress
        [IO.File]::WriteAllText($tmp, $json, [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $stateFile -Force
        $script:stateDirty = $false
        $script:lastStateSaveAt = Get-Date
        $script:lastStateCheckpointed = $true
        return $true
    } catch {
        Write-Host "状态保存失败: $_"
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        if ($ParentCommit) { throw }
        return $false
    }
}

function Invoke-StateCompaction($cfg) {
    if (-not [bool]$cfg.stateCompactionEnabled) { return }
    $intervalHours = if ([int]$cfg.stateCompactionIntervalHours -gt 0) { [int]$cfg.stateCompactionIntervalHours } else { 24 }
    if ($script:lastStateCompactionAt -ne [datetime]::MinValue -and ((Get-Date) - $script:lastStateCompactionAt).TotalHours -lt $intervalHours) { return }
    $retentionDays = if ([int]$cfg.stateArchivedRetentionDays -gt 0) { [int]$cfg.stateArchivedRetentionDays } else { 30 }
    $cutoff = (Get-Date).AddDays(-$retentionDays)
    $removed = 0
    foreach ($path in @($script:fileState.Keys)) {
        $file = $script:fileState[$path]
        if (-not $file.archived -or [string]::IsNullOrWhiteSpace([string]$file.archivedAt)) { continue }
        $archivedAt = [datetime]::MinValue
        try { $archivedAt = [datetime]::Parse([string]$file.archivedAt) } catch { continue }
        if ($archivedAt -ge $cutoff) { continue }
        [void]$script:fileState.Remove([string]$path)
        $removed++
    }
    $script:lastStateCompactionAt = Get-Date
    $script:stateDirty = $true
    Write-ScanLog "state compaction completed archivedRemoved=$removed retentionDays=$retentionDays"
}

function Send-Toast($title, $msg) {
    if ($OfflineScan) { return }
    try {
        [void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
        $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
        $xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$title</text><text>$msg</text></binding></visual></toast>")
        $toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
        [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('TokenMonitor').Show($toast)
    } catch { Write-Host "通知发送失败: $_" }
}

