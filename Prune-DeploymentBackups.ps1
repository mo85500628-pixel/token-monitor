param(
    [string]$Root = $PSScriptRoot,
    [switch]$WhatIf
)

$ErrorActionPreference = 'Stop'

function Write-CleanupLog([string]$Message) {
    try {
        $logPath = Join-Path $script:cleanupRoot 'launcher-trace.log'
        if ((Test-Path -LiteralPath $logPath -PathType Leaf) -and (Get-Item -LiteralPath $logPath).Length -gt 65536) {
            Remove-Item -LiteralPath $logPath -Force -ErrorAction Stop
        }
        [IO.File]::AppendAllText($logPath, ((Get-Date).ToString('MM-dd HH:mm:ss.fff') + ' deploy-backup-cleanup ' + $Message + "`n"), [Text.UTF8Encoding]::new($false))
    } catch { }
}

function Test-NoReparsePoints([string]$Directory) {
    $pending = New-Object 'System.Collections.Generic.Stack[string]'
    $pending.Push($Directory)
    while ($pending.Count -gt 0) {
        $current = $pending.Pop()
        foreach ($entry in @(Get-ChildItem -LiteralPath $current -Force -ErrorAction Stop)) {
            if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $false }
            if ($entry.PSIsContainer) { $pending.Push($entry.FullName) }
        }
    }
    return $true
}

function Get-VerifiedDeploymentSnapshot([IO.DirectoryInfo]$Directory, [string]$RootPrefix) {
    $script:validationStage = 'name'
    try {
        if ($Directory.Name -notmatch '^\.deploy-backup-[A-Za-z0-9][A-Za-z0-9._-]*$') { return $null }
        $script:validationStage = 'root'
        if (($Directory.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $null }
        $snapshotPath = [IO.Path]::GetFullPath($Directory.FullName)
        if (-not $snapshotPath.StartsWith($RootPrefix, [StringComparison]::OrdinalIgnoreCase)) { return $null }
        $script:validationStage = 'tree'
        if (-not (Test-NoReparsePoints $snapshotPath)) { return $null }

        $script:validationStage = 'manifest'
        $manifestPath = Join-Path $snapshotPath 'manifest.json'
        if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { return $null }
        $manifestItem = Get-Item -LiteralPath $manifestPath -Force -ErrorAction Stop
        if (($manifestItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $null }
        $manifest = [IO.File]::ReadAllText($manifestPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
        $entries = @($manifest)
        if ($entries.Count -eq 0) { return $null }

        $seen = @{}
        $totalBytes = 0L
        $entryIndex = 0
        foreach ($entry in $entries) {
            $script:validationStage = "entry-$entryIndex"
            $entryIndex++
            $relativePath = [string]$entry.path
            if ([string]::IsNullOrWhiteSpace($relativePath) -or [IO.Path]::IsPathRooted($relativePath) -or $relativePath -match '(^|[\\/])\.\.([\\/]|$)|[:*?]') { return $null }
            $segments = @($relativePath -split '[\\/]')
            if ($segments.Count -eq 0) { return $null }
            foreach ($segment in $segments) { if ([string]::IsNullOrWhiteSpace($segment) -or $segment -eq '.') { return $null } }
            $key = $relativePath.Replace('/', [string][char]92).ToLowerInvariant()
            if ($seen.ContainsKey($key)) { return $null }
            $seen[$key] = $true

            $filePath = [IO.Path]::GetFullPath((Join-Path $snapshotPath $relativePath))
            $snapshotPrefix = $snapshotPath.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
            if (-not $filePath.StartsWith($snapshotPrefix, [StringComparison]::OrdinalIgnoreCase)) { return $null }
            $currentPath = $snapshotPath
            for ($i = 0; $i -lt $segments.Count; $i++) {
                $currentPath = Join-Path $currentPath $segments[$i]
                $part = Get-Item -LiteralPath $currentPath -Force -ErrorAction Stop
                if (($part.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $null }
                if ($i -lt ($segments.Count - 1) -and -not $part.PSIsContainer) { return $null }
                if ($i -eq ($segments.Count - 1) -and $part.PSIsContainer) { return $null }
            }

            $expectedBytes = 0L
            try { $expectedBytes = [long]$entry.bytes } catch { return $null }
            $expectedHash = [string]$entry.sha256
            if ($expectedBytes -lt 0 -or $expectedHash -notmatch '^[A-Fa-f0-9]{64}$' -or $part.Length -ne $expectedBytes) { return $null }
            $actualHash = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256 -ErrorAction Stop).Hash
            if (-not [string]::Equals($actualHash, $expectedHash, [StringComparison]::OrdinalIgnoreCase)) { return $null }
            $totalBytes += $expectedBytes
        }

        $script:validationStage = 'required'
        foreach ($required in @('monitorserver.ps1', 'monitor-common.ps1', 'monitor-config.json', 'monitor-state.json', 'history.json', 'snapshot.json')) {
            if (-not $seen.ContainsKey($required)) { return $null }
        }
        $script:validationStage = 'complete'
        return [pscustomobject]@{
            path = $snapshotPath
            name = $Directory.Name
            lastWriteTimeUtc = $Directory.LastWriteTimeUtc
            sizeBytes = $totalBytes
        }
    } catch {
        Write-CleanupLog "snapshot-validation-error=$($Directory.Name) stage=$script:validationStage error=$($_.Exception.Message)"
        return $null
    }
}

$script:cleanupRoot = [IO.Path]::GetFullPath($Root)
$mutex = $null
$hasMutex = $false
try {
    $rootItem = Get-Item -LiteralPath $script:cleanupRoot -Force -ErrorAction Stop
    if (-not $rootItem.PSIsContainer -or ($rootItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { throw '清理根目录无效' }
    $rootPrefix = $script:cleanupRoot.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar

    $retention = 3
    $configPath = Join-Path $script:cleanupRoot 'monitor-config.json'
    if (Test-Path -LiteralPath $configPath -PathType Leaf) {
        try {
            $config = [IO.File]::ReadAllText($configPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
            $configuredRetention = [int]$config.runtime.deploymentBackupRetention
            if ($configuredRetention -ge 1 -and $configuredRetention -le 20) { $retention = $configuredRetention }
        } catch { }
    }

    $mutex = New-Object System.Threading.Mutex($false, 'Global\TokenMonitorDeploymentBackupPruner')
    try { $hasMutex = $mutex.WaitOne(0) }
    catch [System.Threading.AbandonedMutexException] { $hasMutex = $true }
    if (-not $hasMutex) { return }

    $candidates = @(Get-ChildItem -LiteralPath $script:cleanupRoot -Directory -Force -ErrorAction Stop | Where-Object { $_.Name -like '.deploy-backup-*' })
    $verified = @(
        @(
            foreach ($candidate in $candidates) {
                $snapshot = Get-VerifiedDeploymentSnapshot $candidate $rootPrefix
                if ($null -ne $snapshot) { $snapshot }
                else { Write-CleanupLog "snapshot-skipped=$($candidate.Name) stage=$script:validationStage" }
            }
        ) | Sort-Object -Property lastWriteTimeUtc -Descending
    )

    if ($verified.Count -le $retention) {
        Write-CleanupLog "complete=$($verified.Count) skipped=$($candidates.Count - $verified.Count) retention=$retention removed=0"
        return
    }

    $keep = @($verified | Select-Object -First $retention)
    $keepNames = @($keep | ForEach-Object { $_.name })
    $remove = @($verified | Where-Object { $keepNames -notcontains $_.name })
    $removed = 0
    $removedBytes = 0L
    foreach ($snapshot in $remove) {
        $fullPath = [IO.Path]::GetFullPath($snapshot.path)
        if (-not $fullPath.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) { continue }
        $current = Get-Item -LiteralPath $fullPath -Force -ErrorAction Stop
        if (-not $current.PSIsContainer -or ($current.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
        if ($current.LastWriteTimeUtc -ne $snapshot.lastWriteTimeUtc -or -not (Test-NoReparsePoints $fullPath)) { continue }
        if ($WhatIf) {
            Write-CleanupLog "would-remove=$($snapshot.name) sizeBytes=$($snapshot.sizeBytes)"
            continue
        }
        Remove-Item -LiteralPath $fullPath -Recurse -Force -ErrorAction Stop
        if (-not (Test-Path -LiteralPath $fullPath)) {
            $removed++
            $removedBytes += [long]$snapshot.sizeBytes
        }
    }
    Write-CleanupLog "complete=$($verified.Count) skipped=$($candidates.Count - $verified.Count) retention=$retention kept=$($keep.Count) removed=$removed removedBytes=$removedBytes whatIf=$([bool]$WhatIf)"
} catch {
    Write-CleanupLog "failed=$($_.Exception.Message)"
    exit 1
} finally {
    if ($hasMutex -and $mutex) { try { $mutex.ReleaseMutex() } catch { } }
    if ($mutex) { $mutex.Dispose() }
}
