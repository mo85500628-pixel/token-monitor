function ConvertTo-RollupData($value) {
    if ($null -eq $value) { return $null }
    if ($value -is [System.Collections.IDictionary]) {
        $result = @{}
        foreach ($key in $value.Keys) { $result[[string]$key] = ConvertTo-RollupData $value[$key] }
        return ,$result
    }
    if ($value -is [pscustomobject]) {
        $result = @{}
        foreach ($property in $value.PSObject.Properties) { $result[[string]$property.Name] = ConvertTo-RollupData $property.Value }
        return ,$result
    }
    if ($value -is [array]) {
        $result = @()
        foreach ($item in $value) { $result += ,(ConvertTo-RollupData $item) }
        return ,$result
    }
    return $value
}

function Merge-RollupData([System.Collections.IDictionary]$target, [System.Collections.IDictionary]$source) {
    foreach ($key in $source.Keys) {
        $value = $source[$key]
        if ([string]$key -eq 'unpriced') {
            $combined = @(); if ($target.Contains($key)) { $combined = @($target[$key]) }
            foreach ($item in @($value)) { if ($combined -notcontains $item) { $combined += $item } }
            $target[$key] = $combined
        } elseif ($value -is [System.Collections.IDictionary]) {
            if (-not $target.Contains($key) -or $target[$key] -isnot [System.Collections.IDictionary]) { $target[$key] = @{} }
            Merge-RollupData $target[$key] $value
        } elseif ($value -is [array]) {
            if (-not $target.Contains($key)) { $target[$key] = @() }
            foreach ($item in $value) { if ($target[$key] -notcontains $item) { $target[$key] += $item } }
        } elseif ($value -is [string] -or $value -is [bool]) {
            $target[$key] = $value
        } else {
            if ($target.Contains($key)) { $target[$key] += $value } else { $target[$key] = $value }
        }
    }
}

function New-RollupRecord($record, [bool]$trackCache) {
    $result = @{ input = [long]$record.input; output = [long]$record.output; cacheRead = [long]$record.cacheRead; cacheWrite = [long]$record.cacheWrite; requests = 1L; trackedInput = 0L; trackedRead = 0L; trackedWrite = 0L }
    if ($trackCache) { $result.trackedInput = [long]$record.input; $result.trackedRead = [long]$record.cacheRead; $result.trackedWrite = [long]$record.cacheWrite }
    return $result
}

function Add-RollupRecord($map, [string]$key, $record, [bool]$trackCache) {
    if (-not $map.ContainsKey($key)) { $map[$key] = New-RollupRecord $record $trackCache; return }
    $entry = $map[$key]
    $entry.input += [long]$record.input; $entry.output += [long]$record.output
    $entry.cacheRead += [long]$record.cacheRead; $entry.cacheWrite += [long]$record.cacheWrite
    $entry.requests++
    if ($trackCache) { $entry.trackedInput += [long]$record.input; $entry.trackedRead += [long]$record.cacheRead; $entry.trackedWrite += [long]$record.cacheWrite }
}

function New-HeatmapFileRollup {
    param([object[]]$records, $cfg)
    $rollup = @{
        total = @{ input = 0L; output = 0L; cacheRead = 0L; cacheWrite = 0L; requests = 0L; trackedInput = 0L; trackedRead = 0L; trackedWrite = 0L }
        byTool = @{}; byModel = @{}; byDay = @{}; bySession = @{}; byProject = @{}
        dayTokens = @{}; dayRequests = @{}; dayCost = @{}; dayCurrentCostCny = @{}; dayModelTokens = @{}; dayPricingVersions = @{}; dayFirstCostCny = @{}
        projectDay = @{}; modelDay = @{}; projectDayCost = @{}; modelDayCost = @{}; projectDayRequests = @{}; modelDayRequests = @{}
        hourDay = @{}; groups = @{}; monthGroups = @{}; cacheSavingCny = 0.0; firstEstimateCny = 0.0; currentCostCny = 0.0; pricingElapsedMs = 0.0
    }
    $pricingTicks = 0L
    $recordPricing = @{}
    foreach ($record in $records) {
        $tokens = [long]($record.input + $record.output + $record.cacheRead + $record.cacheWrite)
        $model = [string]$record.model
        if (-not $recordPricing.ContainsKey($model)) {
            $group = if ($model) { Get-RecordGroup $cfg $model } else { $null }
            $price = if ($group) { Get-GroupPrice $cfg $group $model } else { $null }
            $fixedRate = if ($price -and $null -eq (Get-ConfigProp $price 'peak' $null)) { $price } else { $null }
            $recordPricing[$model] = @{ group = $group; price = $price; fixedRate = $fixedRate; trackCache = [bool]($group -and (Test-GroupTrackCache $group)) }
        }
        $pricingInfo = $recordPricing[$model]
        $group = $pricingInfo.group
        $cost = $null
        $trackCache = [bool]$pricingInfo.trackCache
        $rollup.total.input += [long]$record.input; $rollup.total.output += [long]$record.output
        $rollup.total.cacheRead += [long]$record.cacheRead; $rollup.total.cacheWrite += [long]$record.cacheWrite; $rollup.total.requests++
        if ($trackCache) { $rollup.total.trackedInput += [long]$record.input; $rollup.total.trackedRead += [long]$record.cacheRead; $rollup.total.trackedWrite += [long]$record.cacheWrite }
        Add-RollupRecord $rollup.byTool ([string]$record.tool) $record $trackCache
        Add-RollupRecord $rollup.bySession ([string]$record.session) $record $trackCache
        $projectName = if ($record.project) { [string]$record.project } else { '(未关联项目)' }
        Add-RollupRecord $rollup.byProject $projectName $record $trackCache
        if ($record.model) { Add-RollupRecord $rollup.byModel ([string]$record.model) $record $trackCache }
        Add-RollupRecord $rollup.byDay ([string]$record.day) $record $trackCache
        $pricingStart = [Diagnostics.Stopwatch]::GetTimestamp()
        if ($group) {
            $rate = $pricingInfo.fixedRate
            $rateResolved = ($null -ne $rate)
            if (-not $rateResolved -and $pricingInfo.price) {
                $ts = 0L
                if ($record.PSObject.Properties['ts'] -and $record.ts) { $ts = [long]$record.ts }
                $rate = Get-PriceRate $group $pricingInfo.price $ts
                $rateResolved = $true
            }
            $cost = Get-RecordCost $cfg $group $record $pricingInfo.price $true $rate $rateResolved
            $firstCostEstimate = Get-FirstRecordCostEstimate $record
            if ($firstCostEstimate) { $rollup.firstEstimateCny += [double]$firstCostEstimate[1] } else { $rollup.firstEstimateCny += [double]$cost[1] }
            $rollup.currentCostCny += [double]$(if ($record.PSObject.Properties['currentCostCnyValue']) { $record.currentCostCnyValue } else { $cost[1] })
            if (-not $rollup.groups.ContainsKey($group.id)) {
                $rollup.groups[$group.id] = @{ id = $group.id; label = $group.label; currency = $group.currency; requests = 0L; cost = 0.0; cny = 0.0; unpriced = @() }
            }
            $groupTotal = $rollup.groups[$group.id]
            $groupTotal.requests++
            $groupTotal.cost += [double]$cost[0]
            $groupTotal.cny += [double]$cost[1]
            if (-not $cost[2] -and $groupTotal.unpriced -notcontains [string]$record.model) { $groupTotal.unpriced += [string]$record.model }
            if ($record.tool -eq 'Kimi Code' -and $record.day -match '^\d{4}-\d{2}-\d{2}') {
                $month = $record.day.Substring(0,7)
                if (-not $rollup.monthGroups.ContainsKey($month)) { $rollup.monthGroups[$month] = @{} }
                if (-not $rollup.monthGroups[$month].ContainsKey($group.id)) { $rollup.monthGroups[$month][$group.id] = @{ input = 0L; output = 0L; cacheRead = 0L; cacheWrite = 0L; requests = 0L; cost = 0.0; cny = 0.0; unpriced = @() } }
                $monthEntry = $rollup.monthGroups[$month][$group.id]
                $monthEntry.input += [long]$record.input; $monthEntry.output += [long]$record.output
                $monthEntry.cacheRead += [long]$record.cacheRead; $monthEntry.cacheWrite += [long]$record.cacheWrite; $monthEntry.requests++
                $monthEntry.cost += [double]$cost[0]; $monthEntry.cny += [double]$cost[1]
                if (-not $cost[2] -and $monthEntry.unpriced -notcontains [string]$record.model) { $monthEntry.unpriced += [string]$record.model }
            }
            $rollup.cacheSavingCny += Get-RecordCacheSavingCny $cfg $group $record $pricingInfo.price $true $rate $rateResolved
        }
        $pricingTicks += [Diagnostics.Stopwatch]::GetTimestamp() - $pricingStart
        if (-not $record.day) { continue }
        $day = [string]$record.day
        $project = if ($record.project) { [string]$record.project } else { '(未关联项目)' }
        $model = if ($record.model) { [string]$record.model } else { '(unknown)' }
        $rollup.dayTokens[$day] = [long]$rollup.dayTokens[$day] + $tokens
        $rollup.dayRequests[$day] = [long]$rollup.dayRequests[$day] + 1
        if (-not $rollup.projectDay.ContainsKey($project)) { $rollup.projectDay[$project] = @{}; $rollup.projectDayCost[$project] = @{}; $rollup.projectDayRequests[$project] = @{} }
        if (-not $rollup.modelDay.ContainsKey($model)) { $rollup.modelDay[$model] = @{}; $rollup.modelDayCost[$model] = @{}; $rollup.modelDayRequests[$model] = @{} }
        $rollup.projectDay[$project][$day] = [long]$rollup.projectDay[$project][$day] + $tokens
        $rollup.modelDay[$model][$day] = [long]$rollup.modelDay[$model][$day] + $tokens
        $rollup.projectDayRequests[$project][$day] = [long]$rollup.projectDayRequests[$project][$day] + 1
        $rollup.modelDayRequests[$model][$day] = [long]$rollup.modelDayRequests[$model][$day] + 1
        if ($null -ne $cost) {
            $rollup.dayCost[$day] = [double]$rollup.dayCost[$day] + [double]$cost[1]
            $currentCost = if ($record.PSObject.Properties['currentCostCnyValue']) { [double]$record.currentCostCnyValue } else { [double]$cost[1] }
            $rollup.dayCurrentCostCny[$day] = [double]$rollup.dayCurrentCostCny[$day] + $currentCost
            $firstCost = Get-FirstRecordCostEstimate $record
            if ($firstCost) { $rollup.dayFirstCostCny[$day] = [double]$rollup.dayFirstCostCny[$day] + [double]$firstCost[1] }
            if ($cost[2]) {
                if (-not $rollup.dayPricingVersions.ContainsKey($day)) { $rollup.dayPricingVersions[$day] = @() }
                $versionFingerprint = if ($cfg.pricingHistoryMode -eq 'preserve-first' -and $record.firstCostPricingFingerprint) { [string]$record.firstCostPricingFingerprint } else { [string]$script:pricingVersion.fingerprint }
                if ($versionFingerprint -and $rollup.dayPricingVersions[$day] -notcontains $versionFingerprint) { $rollup.dayPricingVersions[$day] += $versionFingerprint }
            }
            if (-not $rollup.dayModelTokens.ContainsKey($day)) { $rollup.dayModelTokens[$day] = @{} }
            $rollup.dayModelTokens[$day][$record.model] = [long]$rollup.dayModelTokens[$day][$record.model] + $tokens
            $rollup.projectDayCost[$project][$day] = [double]$rollup.projectDayCost[$project][$day] + [double]$cost[1]
            $rollup.modelDayCost[$model][$day] = [double]$rollup.modelDayCost[$model][$day] + [double]$cost[1]
        }
        if ($record.PSObject.Properties['hour'] -and $record.hour) {
            if (-not $rollup.hourDay.ContainsKey($day)) { $rollup.hourDay[$day] = @{} }
            $hour = [string]$record.hour
            $rollup.hourDay[$day][$hour] = [long]$rollup.hourDay[$day][$hour] + $tokens
        }
    }
    $rollup.pricingElapsedMs = [math]::Round(1000.0 * $pricingTicks / [Diagnostics.Stopwatch]::Frequency, 1)
    $rollup.pricingModels = $recordPricing.Count
    return $rollup
}

