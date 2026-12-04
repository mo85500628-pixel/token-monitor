param([Parameter(Mandatory=$true)][string]$OutputPath)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\monitor-worker-protocol.ps1')
$request = @{ id = ('a' * 32); recordCount = 2; recordsReady = $true; protocolVersion = 1 }
Assert-WorkerRequest $request | Out-Null
Write-WorkerJsonAtomic -Path $OutputPath -Value $request -Depth 4
$read = Read-WorkerJson -Path $OutputPath
if ($read.id -ne $request.id -or [int]$read.recordCount -ne 2) { throw 'roundtrip' }
$transfer = @{ mode = 'delta'; recordCount = 2; recordsTransferred = 1 }
Assert-WorkerRecordTransfer $transfer | Out-Null
try { Assert-WorkerRequest @{ id = 'bad' } | Out-Null; throw 'invalid' } catch { if ($_.Exception.Message -eq 'invalid') { throw } }
try { Assert-WorkerRequest @{ id = ('a' * 32); recordCount = 1; protocolVersion = 2 } | Out-Null; throw 'invalid' } catch { if ($_.Exception.Message -eq 'invalid') { throw } }
Write-Output 'ok'
