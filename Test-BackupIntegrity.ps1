param([string]$Root = $PSScriptRoot)

$ErrorActionPreference = 'Stop'
$scriptFile = $PSCommandPath
$OutDir = [IO.Path]::GetFullPath($Root)
$ModuleRoot = $PSScriptRoot
$statePath = Join-Path $OutDir 'backup-integrity-audit.json'
$mutex = $null
$ownsMutex = $false
$result = [ordered]@{
    schemaVersion = 1
    status = 'failed'
    startedAt = (Get-Date).ToString('o')
    completedAt = ''
    checkedCount = 0
    validCount = 0
    invalidCount = 0
    checkedBackups = @()
    failedBackups = @()
    error = ''
}

try {
    $mutex = New-Object System.Threading.Mutex($false, 'Global\TokenMonitorBackupIntegrityAudit')
    try { $ownsMutex = $mutex.WaitOne(0) }
    catch [System.Threading.AbandonedMutexException] { $ownsMutex = $true }
    if (-not $ownsMutex) { return }

    $commonModule = Join-Path $OutDir 'monitor-common.ps1'
    $backupModule = Join-Path $OutDir 'backup-management.ps1'
    if (-not (Test-Path -LiteralPath $commonModule -PathType Leaf)) { $commonModule = Join-Path $ModuleRoot 'monitor-common.ps1' }
    if (-not (Test-Path -LiteralPath $backupModule -PathType Leaf)) { $backupModule = Join-Path $ModuleRoot 'backup-management.ps1' }
    . $commonModule
    . $backupModule
    $config = Load-MonitorConfig (Join-Path $OutDir 'monitor-config.json')
    $retention = [int]$config.backupRetention
    $backupRoot = Join-Path $OutDir 'backups'
    $directories = @(Get-ChildItem -LiteralPath $backupRoot -Directory -Filter 'backup-*' -ErrorAction SilentlyContinue | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First $retention)
    foreach ($directory in $directories) {
        $result.checkedCount++
        try {
            $backup = Get-VerifiedBackupSet $directory.Name
            [void](Test-RestorableBackupSet $backup)
            $result.validCount++
            $result.checkedBackups += [ordered]@{ id = $directory.Name; createdAt = [string]$backup.createdAt; sizeBytes = [long]$backup.sizeBytes; valid = $true }
        } catch {
            $result.invalidCount++
            $result.failedBackups += [ordered]@{ id = $directory.Name; valid = $false; error = [string]$_.Exception.Message }
        }
    }
    if ($result.checkedCount -eq 0) { $result.status = 'no_backups' }
    elseif ($result.invalidCount -gt 0) { $result.status = 'failed' }
    else { $result.status = 'passed' }
} catch {
    $result.status = 'failed'
    $result.error = [string]$_.Exception.Message
} finally {
    if ($ownsMutex) {
        $result.completedAt = (Get-Date).ToString('o')
        try {
            $temporary = "$statePath.$PID.tmp"
            [IO.File]::WriteAllText($temporary, ($result | ConvertTo-Json -Depth 6 -Compress), [Text.UTF8Encoding]::new($false))
            Move-Item -LiteralPath $temporary -Destination $statePath -Force
        } catch { Remove-Item -LiteralPath $temporary -Force -ErrorAction SilentlyContinue }
        if ($mutex) { try { $mutex.ReleaseMutex() } catch { }; try { $mutex.Dispose() } catch { } }
    }
}

if ($result.status -eq 'failed') { exit 1 }
exit 0
