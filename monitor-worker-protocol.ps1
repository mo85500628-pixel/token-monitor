function Write-WorkerJsonAtomic([string]$Path, $Value, [int]$Depth = 12) {
    $tmp = "$Path.$PID.$([guid]::NewGuid().ToString('N')).tmp"
    try {
        [IO.File]::WriteAllText($tmp, ($Value | ConvertTo-Json -Depth $Depth -Compress), [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $Path -Force -ErrorAction Stop
    } finally {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}

function Read-WorkerJson([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    return [IO.File]::ReadAllText($Path, [Text.Encoding]::UTF8) | ConvertFrom-Json
}

function Remove-WorkerArtifacts([string]$OutputPath, [switch]$KeepError) {
    $paths = @(
        $OutputPath,
        "$OutputPath.state",
        "$OutputPath.history",
        "$OutputPath.timing",
        "$OutputPath.busy",
        "$OutputPath.watch",
        "$OutputPath.request"
    )
    if (-not $KeepError) { $paths += "$OutputPath.error" }
    Remove-Item -LiteralPath $paths -Force -ErrorAction SilentlyContinue
}

function Assert-WorkerRequest($Request) {
    if ($null -eq $Request) { throw 'worker request is null' }
    $id = [string]$Request.id
    if ($id -notmatch '^[a-f0-9]{32}$') { throw 'worker request id is invalid' }
    $count = 0
    if ($null -ne $Request.recordCount) { try { $count = [int]$Request.recordCount } catch { throw 'worker request recordCount is invalid' } }
    if ($count -lt 0) { throw 'worker request recordCount is negative' }
    if ([int]$Request.protocolVersion -ne 1) { throw 'worker request protocol version is unsupported' }
    return $true
}

function Assert-WorkerRecordTransfer($Transfer) {
    if ($null -eq $Transfer) { throw 'worker recordTransfer is null' }
    if (@('full','delta') -notcontains [string]$Transfer.mode) { throw 'worker recordTransfer mode is invalid' }
    $recordCount = 0
    try { $recordCount = [int]$Transfer.recordCount } catch { throw 'worker recordTransfer recordCount is invalid' }
    if ($recordCount -lt 0) { throw 'worker recordTransfer recordCount is negative' }
    $transferred = 0
    try { $transferred = [int]$Transfer.recordsTransferred } catch { throw 'worker recordTransfer recordsTransferred is invalid' }
    if ($transferred -lt 0) { throw 'worker recordTransfer recordsTransferred is negative' }
    return $true
}
