$files = @('MonitorServer.ps1', 'monitor-common.ps1', 'Open-TokenMonitor.ps1')
$bom = [byte[]](0xEF, 0xBB, 0xBF)
foreach ($f in $files) {
    $p = Join-Path $PSScriptRoot $f
    if (-not (Test-Path $p)) { continue }
    $b = [IO.File]::ReadAllBytes($p)
    if ($b.Length -lt 3 -or $b[0] -ne 0xEF -or $b[1] -ne 0xBB -or $b[2] -ne 0xBF) {
        [IO.File]::WriteAllBytes($p, $bom + $b)
        Write-Host "BOM restored: $f"
    }
}
