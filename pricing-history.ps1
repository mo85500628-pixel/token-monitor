function Get-PricingEffectiveDate([string]$value) {
    if ([string]::IsNullOrWhiteSpace($value)) { return $null }
    $parsed = [datetime]::MinValue
    if ([datetime]::TryParseExact($value, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$parsed)) {
        return $parsed.Date.ToString('yyyy-MM-ddT00:00:00.0000000K')
    }
    try { return ([DateTimeOffset]::Parse($value)).ToString('o') } catch { throw "价格生效时间格式无效: $value" }
}

function Ensure-PricingHistoryVersion($cfg, [string]$fingerprint) {
    if (-not $script:pricingHistoryVersions) { $script:pricingHistoryVersions = @() }
    $script:pricingHistoryFingerprintSet = @{}
    foreach ($knownVersion in @($script:pricingHistoryVersions)) { if ($knownVersion.fingerprint) { $script:pricingHistoryFingerprintSet[[string]$knownVersion.fingerprint] = $true } }
    foreach ($version in @($script:pricingHistoryVersions)) {
        if ([string]$version.fingerprint -eq $fingerprint) {
            return [pscustomobject]@{ fingerprint = $fingerprint; effectiveFrom = [string]$version.effectiveFrom; recordedAt = [string]$version.recordedAt; label = [string]$version.label; versionCount = @($script:pricingHistoryVersions).Count; mode = [string]$cfg.pricingHistoryMode }
        }
    }
    $now = Get-Date
    $latest = $script:pricingHistoryVersions | Sort-Object { [DateTimeOffset]::Parse([string]$_.effectiveFrom) } | Select-Object -Last 1
    $effectiveFrom = '0001-01-01T00:00:00.0000000+00:00'
    if ($latest) {
        $effectiveFrom = $now.ToString('o')
        $requested = Get-PricingEffectiveDate ([string]$cfg.priceEffectiveFrom)
        if ($requested -and $requested -ne [string]$latest.configuredPriceEffectiveFrom) { $effectiveFrom = $requested }
        elseif ($cfg.priceUpdatedAt -and [string]$cfg.priceUpdatedAt -ne [string]$latest.priceUpdatedAt) {
            $updatedAt = Get-PricingEffectiveDate ([string]$cfg.priceUpdatedAt)
            if ($updatedAt) { $effectiveFrom = $updatedAt }
        }
    } elseif ($cfg.priceUpdatedAt) {
        $initialDate = Get-PricingEffectiveDate ([string]$cfg.priceUpdatedAt)
        if ($initialDate) { $effectiveFrom = $initialDate }
    }
    $recordedAt = $now.ToString('o')
    $label = if ($cfg.pricingVersion) { [string]$cfg.pricingVersion } else { $fingerprint.Substring(0, [math]::Min(12, $fingerprint.Length)) }
    $version = [pscustomobject]@{
        fingerprint = $fingerprint
        label = $label
        effectiveFrom = $effectiveFrom
        configuredPriceEffectiveFrom = [string]$cfg.priceEffectiveFrom
        recordedAt = $recordedAt
        priceUpdatedAt = [string]$cfg.priceUpdatedAt
        usdToCny = [double]$cfg.usdToCny
        primaryGroupId = [string]$cfg.primaryGroupId
        groups = @($cfg.groups)
        fallbackGroup = $cfg.fallbackGroup
    }
    $script:pricingHistoryVersions += ,$version
    $script:pricingHistoryFingerprintSet[$fingerprint] = $true
    $script:pricingHistoryVersions = @($script:pricingHistoryVersions | Sort-Object { [DateTimeOffset]::Parse([string]$_.effectiveFrom) }, { [DateTimeOffset]::Parse([string]$_.recordedAt) })
    $script:stateDirty = $true
    return [pscustomobject]@{ fingerprint = $fingerprint; effectiveFrom = $effectiveFrom; recordedAt = $recordedAt; label = $label; versionCount = @($script:pricingHistoryVersions).Count; mode = [string]$cfg.pricingHistoryMode }
}

function Add-PricingVersionToDailyHistory($history, [string]$day, [string]$fingerprint) {
    if (-not $history.ContainsKey($day)) { return }
    $entry = $history[$day]
    if (-not $entry.ContainsKey('pricingVersions')) { $entry.pricingVersions = @() }
    if (@($entry.pricingVersions) -notcontains $fingerprint) { $entry.pricingVersions += $fingerprint }
}

function Get-PricingHistorySummary([string]$fingerprint, $cfg) {
    $selected = $null
    foreach ($version in @($script:pricingHistoryVersions)) { if ([string]$version.fingerprint -eq $fingerprint) { $selected = $version; break } }
    return [ordered]@{
        mode = [string]$cfg.pricingHistoryMode
        fingerprint = $fingerprint
        label = $(if ($selected) { [string]$selected.label } else { '' })
        effectiveFrom = $(if ($selected) { [string]$selected.effectiveFrom } else { [string]$cfg.priceUpdatedAt })
        versionCount = @($script:pricingHistoryVersions).Count
        versions = @($script:pricingHistoryVersions | ForEach-Object { [ordered]@{ fingerprint = [string]$_.fingerprint; label = [string]$_.label; effectiveFrom = [string]$_.effectiveFrom; recordedAt = [string]$_.recordedAt; priceUpdatedAt = [string]$_.priceUpdatedAt } })
    }
}
