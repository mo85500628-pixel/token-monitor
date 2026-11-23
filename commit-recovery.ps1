$script:commitMarker = Join-Path $OutDir 'scan-commit.json'

function Restore-PendingCommit {
    if (-not (Test-Path -LiteralPath $script:commitMarker)) { return }
    $marker = [IO.File]::ReadAllText($script:commitMarker, [Text.Encoding]::UTF8) | ConvertFrom-Json
    if ([string]$marker.id -notmatch '^[a-f0-9]{32}$') { throw '扫描恢复标记无效，停止启动以保护数据' }
    $dir = Join-Path (Join-Path $OutDir 'scan-transactions') ([string]$marker.id)
    $names = if ($marker.operation -eq 'backup-restore') { @('monitor-state.json','history.json','snapshot.json','monitor-config.json','heatmap-config.json','heatmap-notes.json') } else { @('monitor-state.json','history.json','snapshot.json') }
    if ($marker.operation -and $marker.operation -notin @('scan','backup-restore')) { throw '扫描恢复操作类型不支持' }
    foreach ($name in $names) {
        $backup = Join-Path $dir $name
        $flag = Join-Path $dir ($name + '.absent')
        if (-not (Test-Path -LiteralPath $backup) -and -not (Test-Path -LiteralPath $flag)) { throw "扫描恢复备份缺失：$name" }
        if ($marker.version -eq 2) {
            $entry = $marker.files.PSObject.Properties[$name]
            if (-not $entry) { throw "扫描恢复校验信息缺失：$name" }
            if ([string]$entry.Value -eq 'absent') {
                if (-not (Test-Path -LiteralPath $flag) -or (Test-Path -LiteralPath $backup)) { throw "扫描恢复缺失标记错误：$name" }
            } else {
                if ([string]$entry.Value -notmatch '^[A-Fa-f0-9]{64}$' -or -not (Test-Path -LiteralPath $backup) -or (Test-Path -LiteralPath $flag)) { throw "扫描恢复校验信息无效：$name" }
                if ((Get-FileHash -LiteralPath $backup -Algorithm SHA256 -ErrorAction Stop).Hash -ne [string]$entry.Value) { throw "扫描恢复备份校验失败：$name" }
            }
        } elseif ($null -ne $marker.version) { throw '扫描恢复标记版本不支持' }
    }
    foreach ($name in $names) {
        $flag = Join-Path $dir ($name + '.absent')
        $backup = Join-Path $dir $name
        $target = Join-Path $OutDir $name
        if (Test-Path -LiteralPath $flag) { if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Force -ErrorAction Stop } }
        elseif (Test-Path -LiteralPath $backup) {
            $tmp = "$target.restore-$PID.tmp"
            Copy-Item -LiteralPath $backup -Destination $tmp -Force -ErrorAction Stop
            Move-Item -LiteralPath $tmp -Destination $target -Force -ErrorAction Stop
        } else { throw "扫描恢复备份缺失：$name" }
    }
    Remove-Item -LiteralPath $script:commitMarker -Force -ErrorAction Stop
    Write-ScanLog "recovered interrupted scan commit id=$($marker.id)"
}

function Commit-ScanFiles([string]$stagedState, [string]$stagedHistory, $data) {
    if (-not (Test-Path -LiteralPath $stagedHistory)) { throw '扫描结果缺少历史文件' }
    $id = [guid]::NewGuid().ToString('N')
    $dir = Join-Path (Join-Path $OutDir 'scan-transactions') $id
    New-Item -ItemType Directory -Path $dir -Force -ErrorAction Stop | Out-Null
    $hashes = @{}
    foreach ($name in @('monitor-state.json', 'history.json', 'snapshot.json')) {
        $source = Join-Path $OutDir $name
        if (Test-Path -LiteralPath $source) {
            $backup = Join-Path $dir $name
            Copy-Item -LiteralPath $source -Destination $backup -ErrorAction Stop
            $hashes[$name] = (Get-FileHash -LiteralPath $backup -Algorithm SHA256 -ErrorAction Stop).Hash
        } else { [IO.File]::WriteAllText((Join-Path $dir ($name + '.absent')), ''); $hashes[$name] = 'absent' }
    }
    $nextSnapshot = Join-Path $dir 'next-snapshot.json'
    [IO.File]::WriteAllText($nextSnapshot, ($data | ConvertTo-Json -Depth 6 -Compress), [Text.UTF8Encoding]::new($false))
    $markerTmp = "$($script:commitMarker).$PID.tmp"
    [IO.File]::WriteAllText($markerTmp, (@{ id = $id; version = 2; files = $hashes } | ConvertTo-Json -Depth 4 -Compress), [Text.UTF8Encoding]::new($false))
    Move-Item -LiteralPath $markerTmp -Destination $script:commitMarker -Force -ErrorAction Stop
    try {
        if (Test-Path -LiteralPath $stagedState) { Move-Item -LiteralPath $stagedState -Destination $stateFile -Force -ErrorAction Stop }
        Move-Item -LiteralPath $stagedHistory -Destination $HistoryFile -Force -ErrorAction Stop
        Move-Item -LiteralPath $nextSnapshot -Destination $SnapshotFile -Force -ErrorAction Stop
        Remove-Item -LiteralPath $script:commitMarker -Force -ErrorAction Stop
    } catch {
        try { Restore-PendingCommit } catch { throw "扫描提交失败，自动恢复也失败；重启前请保留扫描恢复文件：$($_.Exception.Message)" }
        throw
    }
    try { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction Stop } catch { Write-ScanLog "scan transaction cleanup failed id=$id" }
}


function Commit-BackupRestore([string]$backupDirectory, $manifest) {
    $names = @('monitor-state.json','history.json','snapshot.json','monitor-config.json','heatmap-config.json','heatmap-notes.json')
    $id = [guid]::NewGuid().ToString('N')
    $dir = Join-Path (Join-Path $OutDir 'scan-transactions') $id
    New-Item -ItemType Directory -Path $dir -Force -ErrorAction Stop | Out-Null
    $hashes = @{}
    try {
        foreach ($name in $names) {
            $source = Join-Path $OutDir $name
            if (Test-Path -LiteralPath $source) {
                $backup = Join-Path $dir $name
                Copy-Item -LiteralPath $source -Destination $backup -ErrorAction Stop
                $hashes[$name] = (Get-FileHash -LiteralPath $backup -Algorithm SHA256 -ErrorAction Stop).Hash
            } else { [IO.File]::WriteAllText((Join-Path $dir ($name + '.absent')), ''); $hashes[$name] = 'absent' }
        }
        $markerTmp = "$($script:commitMarker).$PID.tmp"
        [IO.File]::WriteAllText($markerTmp,(@{id=$id;version=2;operation='backup-restore';files=$hashes}|ConvertTo-Json -Depth 4 -Compress),[Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $markerTmp -Destination $script:commitMarker -Force -ErrorAction Stop
        try {
            foreach ($name in $names) {
                $entry = $manifest.files.PSObject.Properties[$name]
                if (-not $entry) { throw "备份清单缺少文件项：$name" }
                $target = Join-Path $OutDir $name
                if ([string]$entry.Value -eq 'absent') {
                    if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Force -ErrorAction Stop }
                } else {
                    $source = Join-Path $backupDirectory $name
                    if ((Get-FileHash -LiteralPath $source -Algorithm SHA256 -ErrorAction Stop).Hash -ne [string]$entry.Value) { throw "恢复前备份校验失败：$name" }
                    $tmp = "$target.restore-$PID.tmp"
                    Copy-Item -LiteralPath $source -Destination $tmp -Force -ErrorAction Stop
                    Move-Item -LiteralPath $tmp -Destination $target -Force -ErrorAction Stop
                }
            }
            Remove-Item -LiteralPath $script:commitMarker -Force -ErrorAction Stop
        } catch {
            try { Restore-PendingCommit } catch { throw "备份恢复失败且回滚也失败；请保留 scan-transactions：$($_.Exception.Message)" }
            throw
        }
        try { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction Stop } catch { Write-ScanLog "restore transaction cleanup failed id=$id" }
        return $id
    } catch {
        if (-not (Test-Path -LiteralPath $script:commitMarker)) { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue }
        throw
    }
}
