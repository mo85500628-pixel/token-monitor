param([switch]$NoOpen)

$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$stamp = (Get-Date).ToString('yyyyMMdd-HHmmss') + '-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
$run = Join-Path (Join-Path $root 'rebuild-previews') $stamp
$backup = Join-Path $run 'backup'
$stage = Join-Path $run 'work'

function Get-RecordAuditDifferences($before, $after, [string[]]$fields) {
    $differences = [ordered]@{}
    foreach ($field in $fields) {
        $beforeValue = 0L; $afterValue = 0L
        try { if ($null -ne $before -and $before.PSObject.Properties[$field]) { $beforeValue = [long]$before.$field } } catch { }
        try { if ($null -ne $after -and $after.PSObject.Properties[$field]) { $afterValue = [long]$after.$field } } catch { }
        if ($beforeValue -ne $afterValue) { $differences[$field] = [ordered]@{ before = $beforeValue; after = $afterValue; delta = $afterValue - $beforeValue } }
    }
    return $differences
}

function Get-MapAuditDifferences($before, $after, [string[]]$fields, [int]$limit = 100) {
    $names = @{}
    foreach ($map in @($before, $after)) {
        if ($null -ne $map) { foreach ($property in $map.PSObject.Properties) { $names[[string]$property.Name] = $true } }
    }
    $items = [System.Collections.Generic.List[object]]::new()
    foreach ($name in @($names.Keys | Sort-Object)) {
        $beforeRow = if ($before -and $before.PSObject.Properties[[string]$name]) { $before.PSObject.Properties[[string]$name].Value } else { $null }
        $afterRow = if ($after -and $after.PSObject.Properties[[string]$name]) { $after.PSObject.Properties[[string]$name].Value } else { $null }
        $rowDifferences = Get-RecordAuditDifferences $beforeRow $afterRow $fields
        if ($rowDifferences.Count -gt 0) { [void]$items.Add([pscustomobject]@{ key = [string]$name; differences = $rowDifferences }) }
    }
    $all = $items.ToArray()
    return [pscustomobject]@{ mismatchCount = $all.Count; truncated = ($all.Count -gt $limit); differences = @($all | Select-Object -First $limit) }
}

function Compare-UsageStatistics($before, $after) {
    $fields = @('input','output','cacheRead','cacheWrite','requests','totalTokens')
    $overall = Get-RecordAuditDifferences $before.totals $after.totals $fields
    $dimensions = [ordered]@{}
    $mismatchCount = $overall.Count
    foreach ($name in @('byDayAll','byModel','byProject','byTool','bySession')) {
        $beforeMap = if ($before.PSObject.Properties[$name]) { $before.PSObject.Properties[$name].Value } else { $null }
        $afterMap = if ($after.PSObject.Properties[$name]) { $after.PSObject.Properties[$name].Value } else { $null }
        $dimension = Get-MapAuditDifferences $beforeMap $afterMap $fields
        $dimensions[$name] = $dimension
        $mismatchCount += [int]$dimension.mismatchCount
    }
    return [pscustomobject]@{ mismatchCount = $mismatchCount; overall = $overall; dimensions = $dimensions }
}

function Get-AuditSourceState {
    $configPath = Join-Path $root 'monitor-config.json'
    $config = [IO.File]::ReadAllText($configPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
    $entries = [System.Collections.Generic.List[string]]::new()
    $summaries = [System.Collections.Generic.List[object]]::new()
    $definitions = @($config.sources)
    $homePath = [string]$HOME
    foreach ($source in $definitions) {
        $id = [string]$source.id
        $enabled = if ($null -eq $source.PSObject.Properties['enabled']) { $true } else { [bool]$source.enabled }
        $optional = if ($null -eq $source.PSObject.Properties['optional']) { $false } else { [bool]$source.optional }
        $template = [string]$source.root
        $sourceRoot = [Environment]::ExpandEnvironmentVariables($template).Replace('{home}', $homePath).Replace('{app}', $root)
        if (-not [IO.Path]::IsPathRooted($sourceRoot)) { $sourceRoot = Join-Path $root $sourceRoot }
        $sourceRoot = [IO.Path]::GetFullPath($sourceRoot)
        $summary = [ordered]@{ id = $id; enabled = $enabled; optional = $optional; rootPresent = $false; files = 0; error = '' }
        if (-not $enabled) {
            $summary.error = 'disabled'
            $summaries.Add([pscustomobject]$summary)
            $entries.Add("$id|disabled")
            continue
        }
        if (-not (Test-Path -LiteralPath $sourceRoot -PathType Container)) {
            $summaries.Add([pscustomobject]$summary)
            $entries.Add("$id|missing")
            continue
        }
        $summary.rootPresent = $true
        try {
            $files = @(Get-ChildItem -LiteralPath $sourceRoot -Recurse -Filter ([string]$source.filter) -File -ErrorAction Stop | Sort-Object FullName)
            foreach ($file in $files) {
                $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256 -ErrorAction Stop).Hash
                $relative = $file.FullName.Substring($sourceRoot.Length).TrimStart([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
                $entries.Add("$id|$relative|$hash")
            }
            $summary.files = $files.Count
        } catch {
            $summary.error = 'enumeration-or-hash-failed'
            $entries.Add("$id|error|$($_.Exception.Message)")
        }
        if ($source.useProjectIndex) {
            $indexPath = Join-Path $homePath '.kimi-code\session_index.jsonl'
            if (Test-Path -LiteralPath $indexPath -PathType Leaf) {
                try { $indexHash = (Get-FileHash -LiteralPath $indexPath -Algorithm SHA256 -ErrorAction Stop).Hash; $entries.Add("$id|session-index|$indexHash") } catch { $entries.Add("$id|session-index-error") }
            } else { $entries.Add("$id|session-index-missing") }
        }
        $summaries.Add([pscustomobject]$summary)
    }
    $configHash = (Get-FileHash -LiteralPath $configPath -Algorithm SHA256 -ErrorAction Stop).Hash
    $entries.Add("config|$configHash")
    $text = [string]::Join("`n", @($entries | Sort-Object))
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $fingerprint = [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($text))).Replace('-', '') } finally { $sha.Dispose() }
    return [pscustomobject]@{ fingerprint = $fingerprint; configFingerprint = $configHash; entries = @($entries | Sort-Object); sources = $summaries.ToArray(); fileCount = @($entries | Where-Object { $_ -notmatch '\|(missing|disabled|error|session-index)' }).Count }
}

function Test-PreviewTreeSafe([string]$Directory) {
    $pending = New-Object 'System.Collections.Generic.Stack[string]'
    $pending.Push($Directory)
    try {
        while ($pending.Count -gt 0) {
            $current = $pending.Pop()
            foreach ($entry in @(Get-ChildItem -LiteralPath $current -Force -ErrorAction Stop)) {
                if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $false }
                if ($entry.PSIsContainer) { $pending.Push($entry.FullName) }
            }
        }
        return $true
    } catch { return $false }
}

function Remove-OldCompletedPreviewRuns([string]$CurrentRun) {
    $retention = 3
    try {
        $config = [IO.File]::ReadAllText((Join-Path $root 'monitor-config.json'), [Text.Encoding]::UTF8) | ConvertFrom-Json
        $configured = [int]$config.runtime.rebuildPreviewRetention
        if ($configured -ge 1 -and $configured -le 20) { $retention = $configured }
    } catch { }
    $previewRoot = [IO.Path]::GetFullPath((Join-Path $root 'rebuild-previews'))
    $prefix = $previewRoot.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
    $runs = [System.Collections.Generic.List[object]]::new()
    foreach ($directory in @(Get-ChildItem -LiteralPath $previewRoot -Directory -Force -ErrorAction SilentlyContinue)) {
        if ($directory.Name -notmatch '^\d{8}-\d{6}-[a-fA-F0-9]{8}$' -or ($directory.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
        $reportPath = Join-Path $directory.FullName 'preview.json'
        $htmlPath = Join-Path $directory.FullName 'preview.html'
        if (-not (Test-Path -LiteralPath $reportPath -PathType Leaf) -or -not (Test-Path -LiteralPath $htmlPath -PathType Leaf) -or -not (Test-PreviewTreeSafe $directory.FullName)) { continue }
        try {
            $savedReport = [IO.File]::ReadAllText($reportPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
            if (-not $savedReport.PSObject.Properties['afterTokens']) { continue }
            $runs.Add($directory)
        } catch { }
    }
    $ordered = @($runs.ToArray() | Sort-Object LastWriteTimeUtc -Descending)
    $keepNames = @($ordered | Select-Object -First $retention | ForEach-Object { $_.Name })
    $currentName = [IO.Path]::GetFileName([IO.Path]::GetFullPath($CurrentRun))
    if ($keepNames -notcontains $currentName) { $keepNames += $currentName }
    $removed = 0
    foreach ($oldRun in $ordered) {
        $fullPath = [IO.Path]::GetFullPath($oldRun.FullName)
        if ($keepNames -contains $oldRun.Name -or -not $fullPath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { continue }
        try { Remove-Item -LiteralPath $fullPath -Recurse -Force -ErrorAction Stop; if (-not (Test-Path -LiteralPath $fullPath)) { $removed++ } } catch { }
    }
    return [pscustomobject]@{ retention = $retention; removed = $removed; completed = $ordered.Count }
}

New-Item -ItemType Directory -Path $backup, $stage -Force | Out-Null

try {
    foreach ($name in @('monitor-state.json', 'snapshot.json', 'history.json', 'monitor-config.json', 'heatmap-config.json', 'heatmap-notes.json')) {
        $source = Join-Path $root $name
        if (Test-Path -LiteralPath $source) { Copy-Item -LiteralPath $source -Destination (Join-Path $backup $name) }
    }
    foreach ($name in @('MonitorServer.ps1', 'monitor-runtime.ps1', 'monitor-worker-protocol.ps1', 'monitor-common.ps1', 'monitor-sources.ps1', 'pricing-history.ps1', 'backup-management.ps1', 'heatmap-rollups.ps1', 'monitor-config.json', 'heatmap-config.json', 'heatmap-notes.json', 'router-usage.js')) {
        $source = Join-Path $root $name
        if (Test-Path -LiteralPath $source) { Copy-Item -LiteralPath $source -Destination (Join-Path $stage $name) }
    }
    if (Test-Path -LiteralPath (Join-Path $backup 'history.json')) { Copy-Item -LiteralPath (Join-Path $backup 'history.json') -Destination (Join-Path $stage 'history.json') }
    $sourceBefore = Get-AuditSourceState
    $resultPath = Join-Path $stage 'result.json'
    & (Join-Path $PSHOME 'powershell.exe') -NoProfile -ExecutionPolicy Bypass -File (Join-Path $stage 'MonitorServer.ps1') -Port 18687 -ScanOutput $resultPath -OfflineScan
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $resultPath)) { throw '重建扫描失败，备份和隔离日志仍保留在本次目录。' }
    $rebuilt = [IO.File]::ReadAllText($resultPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
    if (-not $rebuilt.data -or $rebuilt.data.configError) { throw '重建结果无效或配置读取失败。' }
    $sourceAfter = Get-AuditSourceState
    $old = $null
    $oldPath = Join-Path $backup 'snapshot.json'
    if (Test-Path -LiteralPath $oldPath) { $old = [IO.File]::ReadAllText($oldPath, [Text.Encoding]::UTF8) | ConvertFrom-Json }
    $comparison = [pscustomobject]@{ mismatchCount = 0; overall = [ordered]@{}; dimensions = [ordered]@{} }
    if ($old) { $comparison = Compare-UsageStatistics $old $rebuilt.data }
    $liveAfterAudit = $null
    try { $liveAfterAudit = [IO.File]::ReadAllText((Join-Path $root 'snapshot.json'), [Text.Encoding]::UTF8) | ConvertFrom-Json } catch { }
    $baselineChangedDuringAudit = $false
    if ($old -and $liveAfterAudit) { $baselineChangedDuringAudit = (Compare-UsageStatistics $old $liveAfterAudit).mismatchCount -gt 0 }
    elseif ($old) { $baselineChangedDuringAudit = $true }

    $sourceChangedDuringAudit = [string]$sourceBefore.fingerprint -ne [string]$sourceAfter.fingerprint
    $sourceIssues = [System.Collections.Generic.List[object]]::new()
    foreach ($source in @($rebuilt.data.diagnostics.sources)) {
        $sourceStatus = [string]$source.status
        $optional = $source.PSObject.Properties['optional'] -and [bool]$source.optional
        $failedFiles = if ($source.PSObject.Properties['failedFiles']) { [int]$source.failedFiles } else { 0 }
        $invalidRecords = if ($source.PSObject.Properties['invalidRecords']) { [int]$source.invalidRecords } else { 0 }
        $invalidRecordsKnown = $source.PSObject.Properties['invalidRecordsKnown'] -and [bool]$source.invalidRecordsKnown
        $expectedMissing = $optional -and $sourceStatus -eq 'missing'
        if (-not $expectedMissing -and $sourceStatus -ne 'disabled' -and ($sourceStatus -ne 'ok' -or $failedFiles -gt 0 -or $invalidRecords -gt 0 -or -not $invalidRecordsKnown)) {
            $sourceIssues.Add(@{ id = [string]$source.id; status = $sourceStatus; optional = $optional; failedFiles = $failedFiles; invalidRecords = $invalidRecords; invalidRecordsKnown = [bool]$invalidRecordsKnown })
        }
    }
    $status = if (-not $old) { 'no-baseline' } elseif ($baselineChangedDuringAudit -or $sourceChangedDuringAudit -or $sourceIssues.Count -gt 0) { 'inconclusive' } elseif ($comparison.mismatchCount -gt 0) { 'mismatch' } else { 'consistent' }
    $noteParts = [System.Collections.Generic.List[string]]::new()
    $noteParts.Add('仅根据核查时仍存在的本地日志冷重算；已删除日志无法恢复。')
    $noteParts.Add('这是只读预览，不会替换正式扫描状态或快照；离线核查不请求官方额度。')
    if ($baselineChangedDuringAudit) { $noteParts.Add('核查期间正式统计发生变化，结果标为需复核；可在扫描完成后重新运行。') }
    if ($sourceChangedDuringAudit) { $noteParts.Add('核查期间来源日志、会话索引或配置发生变化，结果标为需复核；请在来源稳定后重新运行。') }
    if ($sourceIssues.Count -gt 0) { $noteParts.Add('存在缺失、格式异常或扫描失败的必需来源，结果不能视为完整。') }
    if (-not $old) { $noteParts.Add('没有可用的正式基准快照，无法判断差异。') }

    $days = @{}
    if ($old -and $old.byDayAll) { foreach ($p in $old.byDayAll.PSObject.Properties) { $days[$p.Name] = $true } }
    if ($rebuilt.data.byDayAll) { foreach ($p in $rebuilt.data.byDayAll.PSObject.Properties) { $days[$p.Name] = $true } }
    $changes = @()
    foreach ($day in @($days.Keys | Sort-Object -Descending)) {
        $oldValue = if ($old -and $old.byDayAll -and $old.byDayAll.PSObject.Properties[$day]) { [long]$old.byDayAll.$day.totalTokens } else { 0L }
        $newValue = if ($rebuilt.data.byDayAll -and $rebuilt.data.byDayAll.PSObject.Properties[$day]) { [long]$rebuilt.data.byDayAll.$day.totalTokens } else { 0L }
        if ($oldValue -ne $newValue) { $changes += @{ date = [string]$day; before = $oldValue; after = $newValue; delta = $newValue - $oldValue } }
    }
    $report = [ordered]@{
        status = $status
        createdAt = (Get-Date).ToString('o')
        baselineGeneratedAt = if ($old) { [string]$old.generatedAt } else { '' }
        rebuiltGeneratedAt = [string]$rebuilt.data.generatedAt
        baselineChangedDuringAudit = [bool]$baselineChangedDuringAudit
        sourceChangedDuringAudit = [bool]$sourceChangedDuringAudit
        sourceAudit = [ordered]@{ beforeFingerprint = [string]$sourceBefore.fingerprint; afterFingerprint = [string]$sourceAfter.fingerprint; beforeConfigFingerprint = [string]$sourceBefore.configFingerprint; afterConfigFingerprint = [string]$sourceAfter.configFingerprint; beforeFileCount = [int]$sourceBefore.fileCount; afterFileCount = [int]$sourceAfter.fileCount; beforeSources = @($sourceBefore.sources); afterSources = @($sourceAfter.sources) }
        sourceIssues = @($sourceIssues.ToArray())
        beforeTokens = if ($old) { [long]$old.totals.totalTokens } else { 0L }
        afterTokens = [long]$rebuilt.data.totals.totalTokens
        beforeRequests = if ($old) { [long]$old.totals.requests } else { 0L }
        afterRequests = [long]$rebuilt.data.totals.requests
        comparison = $comparison
        changedDays = $changes
        note = [string]::Join(' ', [string[]]$noteParts.ToArray())
    }
    $json = $report | ConvertTo-Json -Depth 12 -Compress
    $reportPath = Join-Path $run 'preview.json'
    [IO.File]::WriteAllText($reportPath, $json, [Text.UTF8Encoding]::new($false))
    $data = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($json))
    $html = @'
<!doctype html>
<html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Token Monitor 一致性核查</title>
<style>body{font:14px/1.6 "Microsoft YaHei",sans-serif;background:#0d1117;color:#e6edf3;margin:24px;max-width:1100px}h1{font-size:21px}h2{font-size:16px;margin-top:24px}p{color:#b1bac4}.status{padding:12px;border:1px solid #30363d;border-radius:8px;margin:12px 0}.consistent{color:#3fb950;border-color:#238636}.mismatch{color:#ff7b72;border-color:#da3633}.inconclusive,.no-baseline{color:#f2cc60;border-color:#9e6a03}.note{color:#b1bac4}table{border-collapse:collapse;width:100%}th,td{padding:8px;border-bottom:1px solid #30363d;text-align:left;vertical-align:top}.diff-row{padding:6px 0;border-bottom:1px solid #30363d;overflow-wrap:anywhere}.empty{color:#3fb950}.source-issues{color:#f2cc60}</style>
<h1>只读统计一致性核查</h1><div id="status" class="status"></div><p class="note" id="note"></p><div id="summary"></div><div id="overall"></div><div id="dimensions"></div><h2>每日 Token 差异</h2><table><thead><tr><th>日期</th><th>之前</th><th>重算</th><th>差异</th></tr></thead><tbody id="days"></tbody></table>
<script>
const d=JSON.parse(new TextDecoder().decode(Uint8Array.from(atob('__DATA__'),c=>c.charCodeAt(0))));
const fmt=n=>Number(n||0).toLocaleString('zh-CN');
const statusLabels={consistent:'核对一致',mismatch:'发现统计差异',inconclusive:'结果需复核','no-baseline':'没有可用的基准快照'};
const status=document.querySelector('#status');status.textContent=`${statusLabels[d.status]||'核查完成'} · 差异字段 ${fmt(d.comparison?.mismatchCount)}`;status.className=`status ${d.status||'inconclusive'}`;
document.querySelector('#note').textContent=d.note||'';
document.querySelector('#summary').textContent=`基准：${d.baselineGeneratedAt||'无'}；全量重算：${d.rebuiltGeneratedAt}；总 Tokens：${fmt(d.beforeTokens)} → ${fmt(d.afterTokens)}；请求：${fmt(d.beforeRequests)} → ${fmt(d.afterRequests)}；核对字段：输入、输出、缓存读写、请求和 Tokens（费用估算不参与一致性判定）`;
const fields={input:'输入',output:'输出',cacheRead:'缓存读取',cacheWrite:'缓存写入',requests:'请求',totalTokens:'Tokens'};
function describe(values){return Object.entries(values||{}).map(([key,v])=>`${fields[key]||key}：${fmt(v.before)} → ${fmt(v.after)}（Δ ${fmt(v.delta)}）`).join('；')}
const overall=document.querySelector('#overall');const overallDiff=d.comparison?.overall||{};const overallHeading=document.createElement('h2');overallHeading.textContent='总计差异';overall.appendChild(overallHeading);const overallText=document.createElement('p');overallText.className=Object.keys(overallDiff).length?'':'empty';overallText.textContent=Object.keys(overallDiff).length?describe(overallDiff):'总计一致';overall.appendChild(overallText);
const labels={byDayAll:'按天',byModel:'按模型',byProject:'按项目',byTool:'按工具',bySession:'按会话'};const dimensions=document.querySelector('#dimensions');
for(const [key,label] of Object.entries(labels)){const report=d.comparison?.dimensions?.[key];if(!report)continue;const section=document.createElement('section');const heading=document.createElement('h2');heading.textContent=`${label}：${fmt(report.mismatchCount)} 项差异`;section.appendChild(heading);if(!report.mismatchCount){const p=document.createElement('p');p.className='empty';p.textContent='一致';section.appendChild(p)}else{for(const item of report.differences||[]){const row=document.createElement('div');row.className='diff-row';row.textContent=`${item.key}：${describe(item.differences)}`;section.appendChild(row)}if(report.truncated){const more=document.createElement('p');more.textContent='差异明细仅显示前 100 项；完整数量仍计入差异总数。';section.appendChild(more)}}dimensions.appendChild(section)}
if((d.sourceIssues||[]).length){const issues=document.createElement('p');issues.className='source-issues';issues.textContent='来源异常：'+d.sourceIssues.map(x=>`${x.id}（${x.status}，失败文件 ${x.failedFiles}，异常记录 ${x.invalidRecords}）`).join('；');document.body.appendChild(issues)}
const tbody=document.querySelector('#days');for(const item of d.changedDays||[]){const tr=document.createElement('tr');for(const value of [item.date,fmt(item.before),fmt(item.after),fmt(item.delta)]){const td=document.createElement('td');td.textContent=value;tr.appendChild(td)}tbody.appendChild(tr)}if(!(d.changedDays||[]).length){const tr=document.createElement('tr'),td=document.createElement('td');td.colSpan=4;td.className='empty';td.textContent='没有发现每日 Token 差异';tr.appendChild(td);tbody.appendChild(tr)}
</script></html>
'@
    $htmlPath = Join-Path $run 'preview.html'
    [IO.File]::WriteAllText($htmlPath, $html.Replace('__DATA__', $data), [Text.UTF8Encoding]::new($false))
    $rotation = Remove-OldCompletedPreviewRuns $run
    Write-Host "一致性核查报告：$htmlPath"
    Write-Host "核查历史保留 $($rotation.retention) 份；本次清理 $($rotation.removed) 份旧报告。"
    Write-Host "备份目录：$backup"
    if (-not $NoOpen) { Start-Process $htmlPath }
} catch {
    Write-Host "重建预览失败：$($_.Exception.Message)"
    Write-Host "保留目录：$run"
    exit 1
}
