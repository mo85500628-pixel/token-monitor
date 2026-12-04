$script:usageSourceAdapters = [System.Collections.Generic.List[object]]::new()
$script:usageSourceParserMap = @{
    'kimi-code' = 'Read-KimiFile'
    'claude-jsonl' = 'Read-ClaudeUsageFile'
    'codex-jsonl' = 'Read-CodexUsageFile'
}

function Resolve-UsageSourceRoot([string]$template) {
    $expanded = [Environment]::ExpandEnvironmentVariables($template)
    $expanded = $expanded.Replace('{home}', [string]$HOME).Replace('{app}', [string]$OutDir)
    if ([IO.Path]::IsPathRooted($expanded)) { return [IO.Path]::GetFullPath($expanded) }
    return [IO.Path]::GetFullPath((Join-Path $OutDir $expanded))
}

function Register-UsageSourceAdapter([string]$id, [string]$root, [string]$filter, [string]$parser, [string]$tool, [bool]$enabled = $true, [bool]$optional = $false, [switch]$UseProjectIndex) {
    if ([string]::IsNullOrWhiteSpace($id) -or [string]::IsNullOrWhiteSpace($root) -or [string]::IsNullOrWhiteSpace($filter) -or [string]::IsNullOrWhiteSpace($parser) -or [string]::IsNullOrWhiteSpace($tool)) { throw '来源适配器缺少必需字段' }
    if (-not $script:usageSourceParserMap.ContainsKey($parser)) { throw "来源适配器解析器不在白名单中: $parser" }
    if (@($script:usageSourceAdapters | Where-Object { $_.id -eq $id }).Count) { throw "来源适配器 id 重复: $id" }
    $script:usageSourceAdapters.Add([pscustomobject]@{ id = $id; root = (Resolve-UsageSourceRoot $root); filter = $filter; parser = [string]$script:usageSourceParserMap[$parser]; parserKey = $parser; tool = $tool; enabled = $enabled; optional = $optional; useProjectIndex = [bool]$UseProjectIndex })
}

function Get-DefaultUsageSourceDefinitions {
    return @(
        [pscustomobject]@{ id = 'kimi-code'; tool = 'Kimi Code'; root = '{home}\.kimi-code\sessions'; filter = 'wire.jsonl'; parser = 'kimi-code'; useProjectIndex = $true },
        [pscustomobject]@{ id = 'claude-code'; tool = 'Claude Code'; root = '{home}\.claude\projects'; filter = '*.jsonl'; parser = 'claude-jsonl'; useProjectIndex = $false },
        [pscustomobject]@{ id = 'codex'; tool = 'Codex'; root = '{home}\.codex\sessions'; filter = '*.jsonl'; parser = 'codex-jsonl'; useProjectIndex = $false }
    )
}

function Load-UsageSourceAdapters($definitions) {
    if ($null -eq $definitions -or @($definitions).Count -eq 0) { $definitions = Get-DefaultUsageSourceDefinitions }
    $script:usageSourceAdapters.Clear()
    foreach ($source in @($definitions)) {
        $enabled = ConvertTo-ConfigBool (Get-ConfigProp $source 'enabled' $null) $true
        $optional = ConvertTo-ConfigBool (Get-ConfigProp $source 'optional' $null) $false
        Register-UsageSourceAdapter -Id ([string]$source.id) -Tool ([string]$source.tool) -Root ([string]$source.root) -Filter ([string]$source.filter) -Parser ([string]$source.parser) -Enabled $enabled -Optional $optional -UseProjectIndex (ConvertTo-ConfigBool (Get-ConfigProp $source 'useProjectIndex' $null) $false)
    }
    return $script:usageSourceAdapters.ToArray()
}

function Get-UsageSourceAdapters { return $script:usageSourceAdapters.ToArray() }

function Read-ClaudeUsageFile($file, $projects) {
    $path = $file.FullName
    $cached = if ($script:fileState.ContainsKey($path)) { $script:fileState[$path] } else { $null }
    if ($cached -and -not $cached.archived -and $cached.kind -eq 'claude' -and $cached.size -eq $file.Length -and $cached.writeTicks -eq $file.LastWriteTimeUtc.Ticks -and $cached.creationTicks -eq $file.CreationTimeUtc.Ticks) {
        if (Ensure-UsageRecordEventIds ([object[]]$cached.recs)) {
            $script:recordChanges[$path] = @{ mode = 'replace' }
            $script:stateDirty = $true
        }
        return ,$cached.recs
    }
    $script:overallRollupInvalidated = $true
    $fileRecords = [System.Collections.Generic.List[object]]::new()
    $invalidRecords = 0
    $lineNumber = 0L
    $session = [IO.Path]::GetFileNameWithoutExtension($file.Name)
    $project = Split-Path $file.DirectoryName -Leaf
    foreach ($line in [IO.File]::ReadLines($path)) {
        $lineNumber++
        if (-not $line.Contains('"usage"')) { continue }
        try { $j = $line | ConvertFrom-Json } catch { $invalidRecords++; continue }
        $usage = $j.message.usage
        if (-not $usage) { continue }
        try {
            $day = ''
            if ($j.timestamp) { $day = ([DateTime]$j.timestamp).ToLocalTime().ToString('yyyy-MM-dd') }
            $fileRecords.Add([pscustomobject]@{
                eventId = "line:$lineNumber"; tool = 'Claude Code'; sourceFile = $path; model = [string]$j.message.model; day = $day
                session = $session; project = $project
                input = [long]$usage.input_tokens; output = [long]$usage.output_tokens
                cacheRead = [long]$usage.cache_read_input_tokens; cacheWrite = [long]$usage.cache_creation_input_tokens
            })
        } catch { $invalidRecords++ }
    }
    $records = @($fileRecords.ToArray())
    if ($cached -and -not $cached.archived) { Copy-UsageCostMetadata @($cached.recs) ([object[]]$records) ([string]$script:pricingVersion.effectiveFrom) }
    $changeMode = if ($cached -and -not $cached.archived) { 'replace' } else { 'add' }
    $script:recordChanges[$path] = @{ mode = $changeMode }
    $script:fileState[$path] = @{ kind = 'claude'; size = [long]$file.Length; pos = 0L; recs = $records; invalidRecords = $invalidRecords; invalidRecordsKnown = $true; project = $project; writeTicks = $file.LastWriteTimeUtc.Ticks; creationTicks = $file.CreationTimeUtc.Ticks; heatmapRollup = $null; heatmapRollupFingerprint = ''; heatmapRollupCount = 0; heatmapRollupAppendStart = -1; archived = $false }
    $script:stateDirty = $true
    return ,$records
}

function Read-CodexUsageFile($file, $projects) {
    $path = $file.FullName
    $cached = if ($script:fileState.ContainsKey($path)) { $script:fileState[$path] } else { $null }
    if ($cached -and -not $cached.archived -and $cached.kind -eq 'codex' -and $cached.codexParser -eq 2 -and $cached.size -eq $file.Length -and $cached.writeTicks -eq $file.LastWriteTimeUtc.Ticks -and $cached.creationTicks -eq $file.CreationTimeUtc.Ticks) {
        if (Ensure-UsageRecordEventIds ([object[]]$cached.recs)) {
            $script:recordChanges[$path] = @{ mode = 'replace' }
            $script:stateDirty = $true
        }
        return ,$cached.recs
    }
    $script:overallRollupInvalidated = $true
    $fileRecords = @()
    $invalidRecords = 0
    $segmentMarks = [System.Collections.Generic.List[object]]::new()
    $currentModel = '(unknown)'
    $pendingUsage = $null
    foreach ($line in [IO.File]::ReadLines($path)) {
        if ($line.Contains('turn_context')) {
            $nextModel = ''
            try { $turn = $line | ConvertFrom-Json; if ($turn.type -eq 'turn_context' -and $turn.payload -and $turn.payload.model) { $nextModel = [string]$turn.payload.model } } catch { $invalidRecords++ }
            if ($nextModel -and $nextModel -ne $currentModel) {
                if ($pendingUsage) { $segmentMarks.Add([pscustomobject]@{ model = $currentModel; line = $pendingUsage }) }
                $pendingUsage = $null
                $currentModel = $nextModel
            }
            continue
        }
        if ($line.Contains('total_token_usage')) { $pendingUsage = $line }
    }
    if ($pendingUsage) { $segmentMarks.Add([pscustomobject]@{ model = $currentModel; line = $pendingUsage }) }
    $segments = [ordered]@{}
    $prevInput = 0L; $prevOutput = 0L; $prevCached = 0L
    foreach ($mark in $segmentMarks) {
        $usage = $null
        try { $usage = ($mark.line | ConvertFrom-Json).payload.info.total_token_usage } catch { $invalidRecords++; continue }
        if (-not $usage) { continue }
        $totalInput = [long]$usage.input_tokens; $totalOutput = [long]$usage.output_tokens; $totalCached = [long]$usage.cached_input_tokens
        $deltaInput = $totalInput - $prevInput; $deltaOutput = $totalOutput - $prevOutput; $deltaCached = $totalCached - $prevCached
        if ($deltaInput -lt 0 -or $deltaOutput -lt 0 -or $deltaCached -lt 0) { $deltaInput = $totalInput; $deltaOutput = $totalOutput; $deltaCached = $totalCached }
        $prevInput = $totalInput; $prevOutput = $totalOutput; $prevCached = $totalCached
        $key = [string]$mark.model
        if (-not $segments.Contains($key)) { $segments[$key] = @{ input = 0L; output = 0L; cacheRead = 0L } }
        $segments[$key].input += [math]::Max(0L, $deltaInput - $deltaCached)
        $segments[$key].output += $deltaOutput
        $segments[$key].cacheRead += $deltaCached
    }
    $day = $file.LastWriteTime.ToString('yyyy-MM-dd')
    $fileRecords = @(foreach ($key in $segments.Keys) {
        $segment = $segments[$key]
        if ($segment.input -eq 0 -and $segment.output -eq 0 -and $segment.cacheRead -eq 0) { continue }
        [pscustomobject]@{ eventId = 'token-count:' + $key; tool = 'Codex'; sourceFile = $path; model = $key; day = $day; session = $file.BaseName; project = ''; input = [long]$segment.input; output = [long]$segment.output; cacheRead = [long]$segment.cacheRead; cacheWrite = 0 }
    })
    if ($cached -and -not $cached.archived) { Copy-UsageCostMetadata @($cached.recs) ([object[]]$fileRecords) ([string]$script:pricingVersion.effectiveFrom) }
    $changeMode = if ($cached -and -not $cached.archived) { 'replace' } else { 'add' }
    $script:recordChanges[$path] = @{ mode = $changeMode }
    $script:fileState[$path] = @{ kind = 'codex'; codexParser = 2; size = [long]$file.Length; pos = 0L; recs = $fileRecords; invalidRecords = $invalidRecords; invalidRecordsKnown = $true; project = ''; writeTicks = $file.LastWriteTimeUtc.Ticks; creationTicks = $file.CreationTimeUtc.Ticks; heatmapRollup = $null; heatmapRollupFingerprint = ''; heatmapRollupCount = 0; heatmapRollupAppendStart = -1; archived = $false }
    $script:stateDirty = $true
    return ,$fileRecords
}


$script:sourceInventoryById = @{}
$script:sourceInventoryLastFullById = @{}
$script:sourceInventoryModes = @{}
$script:sourceWatchDirtyById = @{}
$script:sourceWatcherEventMap = @{}
$script:sourceWatchSignature = ''
$script:sourceWatchDirty = $false
$script:sourceWatchDirtyAt = [datetime]::MinValue
$script:sourceWatchScanAll = $false
$script:sourceWatchSignalWritten = $false
$script:sourceWatchLastLaunch = [datetime]::MinValue
$script:sourceWatchReconcileSeconds = 300
$script:sourceWatchEnabled = $false
$script:sourceWatchers = @()
$script:sourceWatchError = ''

function Stop-UsageSourceWatchers {
    foreach ($entry in @($script:sourceWatchers)) {
        foreach ($sourceId in @($entry.sourceIds)) {
            try { Get-Event -SourceIdentifier $sourceId -ErrorAction SilentlyContinue | Remove-Event -ErrorAction SilentlyContinue } catch { }
            try { Unregister-Event -SourceIdentifier $sourceId -ErrorAction SilentlyContinue } catch { }
            [void]$script:sourceWatcherEventMap.Remove($sourceId)
        }
        try { $entry.watcher.EnableRaisingEvents = $false; $entry.watcher.Dispose() } catch { }
    }
    $script:sourceWatchers = @()
}

function Set-UsageSourceWatchers($sources, [bool]$watchEnabled = $true) {
    $script:sourceWatchEnabled = $watchEnabled
    $parts = [System.Collections.Generic.List[string]]::new()
    $active = [System.Collections.Generic.List[object]]::new()
    $definitions = [System.Collections.Generic.List[object]]::new()
    foreach ($source in @($sources)) {
        $id = [string](Get-ConfigProp $source 'id' '')
        $enabled = ConvertTo-ConfigBool (Get-ConfigProp $source 'enabled' $null) $true
        $filter = [string](Get-ConfigProp $source 'filter' '*')
        try { $root = Resolve-UsageSourceRoot ([string](Get-ConfigProp $source 'root' '')) } catch { $root = '' }
        $present = $enabled -and $root -and (Test-Path -LiteralPath $root -PathType Container)
        $adapter = [pscustomobject]@{ id = $id; root = $root; filter = $filter; enabled = [bool]$enabled; present = [bool]$present }
        $parts.Add(("{0}|{1}|{2}|{3}|{4}" -f $id, $root, $filter, [bool]$enabled, [bool]$present))
        $definitions.Add($adapter)
        if ($present) { $active.Add($adapter) }
    }
    $parts.Insert(0, ('watchEnabled=' + [bool]$watchEnabled))
    $signature = [string]::Join("`n", [string[]]$parts.ToArray())
    if ($signature -eq $script:sourceWatchSignature) { return $false }
    Stop-UsageSourceWatchers
    $script:sourceWatchSignature = $signature
    $script:sourceInventoryById = @{}
    $script:sourceInventoryLastFullById = @{}
    $script:sourceInventoryModes = @{}
    $script:sourceWatchDirtyById = @{}
    foreach ($adapter in $definitions) { if ($adapter.enabled) { $script:sourceWatchDirtyById[[string]$adapter.id] = $true } }
    $script:sourceWatchError = ''
    if (-not $watchEnabled -or ($ScanOutput -and -not $PersistentWorker)) { return $true }
    $index = 0
    foreach ($adapter in $active) {
        $watcher = $null
        $sourceIds = @()
        try {
            $watcher = [IO.FileSystemWatcher]::new([string]$adapter.root, [string]$adapter.filter)
            $watcher.IncludeSubdirectories = $true
            $watcher.NotifyFilter = [IO.NotifyFilters]::FileName -bor [IO.NotifyFilters]::DirectoryName -bor [IO.NotifyFilters]::LastWrite -bor [IO.NotifyFilters]::Size
            $watcher.InternalBufferSize = 65536
            foreach ($eventName in @('Created','Changed','Deleted','Renamed','Error')) {
                $sourceId = "TokenMonitor.$PID.$index.$eventName"
                Register-ObjectEvent -InputObject $watcher -EventName $eventName -SourceIdentifier $sourceId -ErrorAction Stop | Out-Null
                $sourceIds += $sourceId
                $script:sourceWatcherEventMap[$sourceId] = [string]$adapter.id
            }
            $watcher.EnableRaisingEvents = $true
            $script:sourceWatchers += ,([pscustomobject]@{ id = [string]$adapter.id; watcher = $watcher; sourceIds = $sourceIds })
        } catch {
            foreach ($sourceId in $sourceIds) {
                try { Get-Event -SourceIdentifier $sourceId -ErrorAction SilentlyContinue | Remove-Event -ErrorAction SilentlyContinue } catch { }
                try { Unregister-Event -SourceIdentifier $sourceId -ErrorAction SilentlyContinue } catch { }
                [void]$script:sourceWatcherEventMap.Remove($sourceId)
            }
            if ($watcher) { try { $watcher.Dispose() } catch { } }
            $script:sourceWatchError = '来源目录变更通知不可用；仍由定期全量核对兜底'
            Write-ScanLog "source watcher setup failed id=$($adapter.id): $($_.Exception.Message)"
        }
        $index++
    }
    return $true
}

function Read-UsageSourceWatchEvents {
    foreach ($sourceId in @($script:sourceWatcherEventMap.Keys)) {
        foreach ($event in @(Get-Event -SourceIdentifier $sourceId -ErrorAction SilentlyContinue)) {
            $id = [string]$script:sourceWatcherEventMap[$sourceId]
            $script:sourceWatchDirtyById[$id] = $true
            $script:sourceWatchDirty = $true
            $script:sourceWatchDirtyAt = Get-Date
            $script:sourceWatchSignalWritten = $false
            $script:sourceWatchEvents++
            if ($sourceId.EndsWith('.Error')) { $script:sourceWatchError = '来源目录通知缓冲区异常；已安排全量核对'; Write-ScanLog "source watcher buffer error id=$id" }
            Remove-Event -EventIdentifier $event.EventIdentifier -ErrorAction SilentlyContinue
        }
    }
}

function Update-UsageSourceWatchSignal {
    if (-not $PersistentWorker -or -not $ScanOutput -or -not $script:sourceWatchDirty -or $script:sourceWatchSignalWritten) { return }
    if (((Get-Date) - $script:sourceWatchDirtyAt).TotalSeconds -lt 1) { return }
    if ($script:sourceWatchLastLaunch -ne [datetime]::MinValue -and ((Get-Date) - $script:sourceWatchLastLaunch).TotalSeconds -lt 5) { return }
    $path = "$ScanOutput.watch"
    $tmp = "$path.$PID.tmp"
    try {
        [IO.File]::WriteAllText($tmp, (@{ events = [long]$script:sourceWatchEvents; createdAt = (Get-Date).ToString('o') } | ConvertTo-Json -Compress), [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $path -Force -ErrorAction Stop
        $script:sourceWatchLastLaunch = Get-Date
        $script:sourceWatchSignalWritten = $true
    } catch { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue; Write-ScanLog "source watcher signal failed: $($_.Exception.Message)" }
}

function Get-UsageSourceFiles($adapter, [bool]$rootPresent) {
    $id = [string]$adapter.id
    $root = [string]$adapter.root
    if (-not $rootPresent) {
        $script:sourceInventoryById[$id] = @()
        $script:sourceInventoryLastFullById[$id] = Get-Date
        $script:sourceWatchDirtyById[$id] = $false
        $script:sourceInventoryModes[$id] = 'missing'
        return ,@()
    }
    $hasWatcher = @($script:sourceWatchers | Where-Object { $_.id -eq $id }).Count -gt 0
    $lastFull = if ($script:sourceInventoryLastFullById.ContainsKey($id)) { [datetime]$script:sourceInventoryLastFullById[$id] } else { [datetime]::MinValue }
    $reconcileSeconds = if ($script:sourceWatchReconcileSeconds -ge 30) { [int]$script:sourceWatchReconcileSeconds } else { 300 }
    $scheduled = $lastFull -eq [datetime]::MinValue -or ((Get-Date) - $lastFull).TotalSeconds -ge $reconcileSeconds
    $dirty = [bool]($script:sourceWatchScanAll -or $script:sourceWatchDirtyById[$id])
    $cacheAllowed = $hasWatcher -or -not [bool]$script:sourceWatchEnabled
    $mustEnumerate = -not $script:sourceInventoryById.ContainsKey($id) -or $dirty -or $scheduled -or -not $cacheAllowed
    $files = [System.Collections.Generic.List[object]]::new()
    if (-not $mustEnumerate) {
        $missing = $false
        foreach ($path in @($script:sourceInventoryById[$id])) {
            try {
                $file = Get-Item -LiteralPath $path -ErrorAction Stop
                if ($file.PSIsContainer) { $missing = $true; break }
                $files.Add($file)
            } catch { $missing = $true; break }
        }
        if (-not $missing) {
            $script:sourceInventoryModes[$id] = 'cached'
            return ,$files.ToArray()
        }
        $script:sourceWatchDirtyById[$id] = $true
    }
    try { $files = [System.Collections.Generic.List[object]]::new(); foreach ($file in @(Get-ChildItem -LiteralPath $root -Recurse -Filter ([string]$adapter.filter) -ErrorAction Stop)) { $files.Add($file) } }
    catch { $script:sourceInventoryLastFullById[$id] = [datetime]::MinValue; $script:sourceWatchDirtyById[$id] = $true; throw }
    $script:sourceInventoryById[$id] = @($files | ForEach-Object { [string]$_.FullName })
    $script:sourceInventoryLastFullById[$id] = Get-Date
    $script:sourceWatchDirtyById[$id] = $false
    $script:sourceInventoryModes[$id] = if (-not $PersistentWorker) { 'full' } elseif (-not $hasWatcher) { 'full-no-watcher' } elseif ($dirty) { 'full-event' } elseif ($scheduled) { 'full-periodic' } else { 'full-initial' }
    return ,$files.ToArray()
}
