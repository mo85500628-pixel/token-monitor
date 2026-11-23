# Token Monitor 共享模块：模型分组、计价、额度配置
# 由 MonitorServer.ps1 和 legacy/TokenMonitor.ps1 dot-source 使用。
# 所有分类与价格都来自 monitor-config.json，代码里不再写死模型名。

function Get-ConfigProp($obj, [string]$name, $default) {
    if ($null -eq $obj) { return $default }
    $p = $obj.PSObject.Properties[$name]
    if ($null -eq $p -or $null -eq $p.Value) { return $default }
    return $p.Value
}

function ConvertTo-ConfigBool($v, [bool]$default) {
    if ($null -eq $v) { return $default }
    if ($v -is [bool]) { return $v }
    $s = ([string]$v).Trim().ToLowerInvariant()
    if ($s -in @('true', '1', 'yes', 'on')) { return $true }
    if ($s -in @('false', '0', 'no', 'off', '')) { return $false }
    return $default
}

function ConvertTo-MonitorGroup($g) {
    $id = [string](Get-ConfigProp $g 'id' 'unknown')
    $track = ConvertTo-ConfigBool (Get-ConfigProp $g 'trackCache' $null) $true
    $policy = [string](Get-ConfigProp $g 'cachePolicy' '')
    if (-not $policy) { $policy = if ($track) { 'track' } else { 'exclude' } }
    $pricing = Get-ConfigProp $g 'pricing' $null
    if ($null -eq $pricing) { $pricing = [pscustomobject]@{ models = @(); default = $null } }
    return [pscustomobject]@{
        id = $id
        label = [string](Get-ConfigProp $g 'label' '未分类模型')
        providerId = [string](Get-ConfigProp $g 'providerId' $id)
        enabled = ConvertTo-ConfigBool (Get-ConfigProp $g 'enabled' $null) $true
        plan = [string](Get-ConfigProp $g 'plan' '')
        match = @(Get-ConfigProp $g 'match' @())
        cachePolicy = $policy
        quotaMonthlyTokens = [long](Get-ConfigProp $g 'quotaMonthlyTokens' 0)
        quotaKind = [string](Get-ConfigProp $g 'quotaKind' 'unknown')
        warnFraction = [double](Get-ConfigProp $g 'warnFraction' (1.0 / 3.0))
        trackCache = $track
        currency = ([string](Get-ConfigProp $g 'currency' 'CNY')).ToUpperInvariant()
        memberFeeCny = [double](Get-ConfigProp $g 'memberFeeCny' 0)
        notify = ConvertTo-ConfigBool (Get-ConfigProp $g 'notify' $null) $false
        pricing = $pricing
    }
}

function ConvertTo-MonitorProviderPlugin($plugin, [string]$fallbackId = 'unknown', [string]$fallbackLabel = '未分类模型', [string]$fallbackGroupId = 'unknown') {
    $groups = @(Get-ConfigProp $plugin 'groupIds' @($fallbackGroupId)) | ForEach-Object { [string]$_ } | Where-Object { $_ }
    $sources = @(Get-ConfigProp $plugin 'sourceIds' @()) | ForEach-Object { [string]$_ } | Where-Object { $_ }
    return [pscustomobject]@{
        id = [string](Get-ConfigProp $plugin 'id' $fallbackId)
        label = [string](Get-ConfigProp $plugin 'label' $fallbackLabel)
        enabled = ConvertTo-ConfigBool (Get-ConfigProp $plugin 'enabled' $null) $true
        groupIds = @($groups)
        sourceIds = @($sources)
        billingMode = [string](Get-ConfigProp $plugin 'billingMode' 'usage')
        cachePolicy = [string](Get-ConfigProp $plugin 'cachePolicy' 'track')
        pricingVersion = [string](Get-ConfigProp $plugin 'pricingVersion' '')
    }
}

function Assert-RateObject($group, [string]$label, $rate) {
    if ($null -eq $rate) { return }
    foreach ($f in 'input', 'output', 'cacheRead', 'cacheWrite') {
        $v = Get-ConfigProp $rate $f $null
        if ($null -ne $v) {
            try { $number = [double]$v }
            catch { throw "分组 $($group.id) 的 $label.$f 不是数字: $v" }
            if ([double]::IsNaN($number) -or [double]::IsInfinity($number) -or $number -lt 0) {
                throw "分组 $($group.id) 的 $label.$f 必须是非负有限数字: $v"
            }
        }
    }
}

function Assert-MonitorGroup($g) {
    if (@('CNY', 'USD') -notcontains $g.currency) {
        throw "分组 $($g.id) 的 currency 不支持: $($g.currency)（仅支持 CNY/USD）"
    }
    if ($g.quotaMonthlyTokens -lt 0) { $g.quotaMonthlyTokens = 0 }
    if ($g.memberFeeCny -lt 0) { $g.memberFeeCny = 0 }
    if ($g.warnFraction -le 0 -or $g.warnFraction -gt 1) { $g.warnFraction = 1.0 / 3.0 }

    $pricing = $g.pricing
    if ($null -eq $pricing) { return }
    foreach ($m in @(Get-ConfigProp $pricing 'models' @())) {
        $pat = [string](Get-ConfigProp $m 'match' '')
        if ([string]::IsNullOrWhiteSpace($pat)) { throw "分组 $($g.id) 有一条价格规则缺少 match" }
        Assert-RateObject $g "模型 $pat" $m
    }
    Assert-RateObject $g 'default' (Get-ConfigProp $pricing 'default' $null)
    Assert-RateObject $g 'peak' (Get-ConfigProp $pricing 'peak' $null)
    Assert-RateObject $g 'offpeak' (Get-ConfigProp $pricing 'offpeak' $null)

    foreach ($w in @(Get-ConfigProp $pricing 'peakHoursUtc' @())) {
        $arr = @($w)
        if ($arr.Count -lt 2) { throw "分组 $($g.id) 的 peakHoursUtc 格式错误: $w" }
        $a = 0; $b = 0
        try { $a = [int]$arr[0]; $b = [int]$arr[1] }
        catch { throw "分组 $($g.id) 的 peakHoursUtc 不是数字: $w" }
        if ($a -lt 0 -or $b -gt 24 -or $a -ge $b) { throw "分组 $($g.id) 的 peakHoursUtc 范围错误: $a-$b" }
    }
}

function Load-MonitorConfig([string]$path) {
    if (-not (Test-Path $path)) { throw "配置文件不存在: $path" }
    $raw = Get-Content $path -Raw -Encoding UTF8 | ConvertFrom-Json
    $groupsRaw = Get-ConfigProp $raw 'groups' $null
    if (-not $groupsRaw) { throw "配置缺少 groups" }

    $groups = @()
    $seenIds = @{}
    foreach ($rawG in @($groupsRaw)) {
        $id = [string](Get-ConfigProp $rawG 'id' '')
        if ([string]::IsNullOrWhiteSpace($id)) { throw "有一个分组缺少 id" }
        if ($seenIds.ContainsKey($id)) { throw "分组 id 重复: $id" }
        $seenIds[$id] = $true
        $g = ConvertTo-MonitorGroup $rawG
        Assert-MonitorGroup $g
        $groups += $g
    }
    if ($groups.Count -eq 0) { throw "配置 groups 为空" }

    $fallbackDefault = [pscustomobject]@{
        id = 'unknown'; label = '未分类模型'; plan = '未配置'; match = @()
        quotaMonthlyTokens = 0; quotaKind = 'unknown'; trackCache = $false
        currency = 'CNY'; pricing = [pscustomobject]@{ models = @(); default = $null }
    }
    $fallback = ConvertTo-MonitorGroup (Get-ConfigProp $raw 'fallbackGroup' $fallbackDefault)
    Assert-MonitorGroup $fallback

    $providerPlugins = @()
    $providerRaw = @(Get-ConfigProp $raw 'providerPlugins' @())
    if ($providerRaw.Count -gt 0) {
        $seenProviderIds = @{}
        foreach ($rawProvider in $providerRaw) {
            $plugin = ConvertTo-MonitorProviderPlugin $rawProvider
            if ([string]::IsNullOrWhiteSpace($plugin.id)) { throw 'providerPlugins 中有插件缺少 id' }
            if ($seenProviderIds.ContainsKey($plugin.id)) { throw "provider plugin id 重复: $($plugin.id)" }
            $seenProviderIds[$plugin.id] = $true
            $providerPlugins += $plugin
        }
    } else {
        foreach ($g in $groups) {
            if (-not ($providerPlugins | Where-Object { $_.id -eq $g.providerId })) {
                $providerPlugins += ConvertTo-MonitorProviderPlugin ([pscustomobject]@{ id = $g.providerId; label = $g.label; groupIds = @($g.id); billingMode = $g.quotaKind; cachePolicy = $g.cachePolicy }) $g.providerId $g.label $g.id
            }
        }
    }

    $runtime = Get-ConfigProp $raw 'runtime' $null
    $workerMemoryLimitMB = 1024L
    try { if ($null -ne (Get-ConfigProp $runtime 'workerMemoryLimitMB' $null)) { $workerMemoryLimitMB = [long](Get-ConfigProp $runtime 'workerMemoryLimitMB' 1024) } } catch { throw 'runtime.workerMemoryLimitMB 必须是整数 MB' }
    if ($workerMemoryLimitMB -lt 0) { throw 'runtime.workerMemoryLimitMB 不可为负数，设为 0 可关闭回收' }
    $workerMemoryHardLimitMB = [long](Get-ConfigProp $runtime 'workerMemoryHardLimitMB' 1536)
    if ($workerMemoryHardLimitMB -lt 0) { throw 'runtime.workerMemoryHardLimitMB 不可为负数，设为 0 可关闭硬限制' }
    if ($workerMemoryHardLimitMB -gt 0 -and $workerMemoryLimitMB -gt 0 -and $workerMemoryHardLimitMB -le $workerMemoryLimitMB) { throw 'runtime.workerMemoryHardLimitMB 必须大于 workerMemoryLimitMB' }
    $sourceChangeWatchEnabled = ConvertTo-ConfigBool (Get-ConfigProp $runtime 'sourceChangeWatchEnabled' $null) $true
    $sourceChangeDebounceSeconds = [int](Get-ConfigProp $runtime 'sourceChangeDebounceSeconds' 10)
    if ($sourceChangeDebounceSeconds -lt 1 -or $sourceChangeDebounceSeconds -gt 300) { throw 'runtime.sourceChangeDebounceSeconds 必须在 1-300 之间' }
    $sourceInventoryReconcileSeconds = 300
    try { if ($null -ne (Get-ConfigProp $runtime 'sourceInventoryReconcileSeconds' $null)) { $sourceInventoryReconcileSeconds = [int](Get-ConfigProp $runtime 'sourceInventoryReconcileSeconds' 300) } } catch { throw 'runtime.sourceInventoryReconcileSeconds 必须是整数秒' }
    if ($sourceInventoryReconcileSeconds -lt 30 -or $sourceInventoryReconcileSeconds -gt 3600) { throw 'runtime.sourceInventoryReconcileSeconds 必须在 30-3600 之间' }
    $resumeGapSeconds = [int](Get-ConfigProp $runtime 'resumeGapSeconds' 60)
    if ($resumeGapSeconds -lt 10 -or $resumeGapSeconds -gt 3600) { throw 'runtime.resumeGapSeconds 必须在 10-3600 之间' }
    $stateSaveIntervalSeconds = [int](Get-ConfigProp $runtime 'stateSaveIntervalSeconds' 60)
    if ($stateSaveIntervalSeconds -lt 1 -or $stateSaveIntervalSeconds -gt 3600) { throw 'runtime.stateSaveIntervalSeconds 必须在 1-3600 之间' }
    $stateCompactionEnabled = ConvertTo-ConfigBool (Get-ConfigProp $runtime 'stateCompactionEnabled' $null) $true
    $stateArchivedRetentionDays = [int](Get-ConfigProp $runtime 'stateArchivedRetentionDays' 30)
    if ($stateArchivedRetentionDays -lt 1 -or $stateArchivedRetentionDays -gt 3650) { throw 'runtime.stateArchivedRetentionDays 必须在 1-3650 之间' }
    $stateCompactionIntervalHours = [int](Get-ConfigProp $runtime 'stateCompactionIntervalHours' 24)
    if ($stateCompactionIntervalHours -lt 1 -or $stateCompactionIntervalHours -gt 720) { throw 'runtime.stateCompactionIntervalHours 必须在 1-720 之间' }
    $autoAuditEnabled = ConvertTo-ConfigBool (Get-ConfigProp $runtime 'autoAuditEnabled' $null) $true
    $backupIntegrityAuditEnabled = ConvertTo-ConfigBool (Get-ConfigProp $runtime 'backupIntegrityAuditEnabled' $null) $true
    $autoAuditIntervalHours = [int](Get-ConfigProp $runtime 'autoAuditIntervalHours' 168)
    if ($autoAuditIntervalHours -lt 24 -or $autoAuditIntervalHours -gt 8760) { throw 'runtime.autoAuditIntervalHours 必须在 24-8760 之间' }
    $autoAuditIdleSeconds = [int](Get-ConfigProp $runtime 'autoAuditIdleSeconds' 180)
    if ($autoAuditIdleSeconds -lt 30 -or $autoAuditIdleSeconds -gt 3600) { throw 'runtime.autoAuditIdleSeconds 必须在 30-3600 之间' }
    $backupRetention = [int](Get-ConfigProp $runtime 'backupRetention' 8)
    if ($backupRetention -lt 1 -or $backupRetention -gt 100) { throw 'runtime.backupRetention 必须在 1-100 之间' }
    $deploymentBackupRetention = [int](Get-ConfigProp $runtime 'deploymentBackupRetention' 3)
    if ($deploymentBackupRetention -lt 1 -or $deploymentBackupRetention -gt 20) { throw 'runtime.deploymentBackupRetention 必须在 1-20 之间' }
    $staleDataWarningSeconds = [int](Get-ConfigProp $runtime 'staleDataWarningSeconds' 90)
    if ($staleDataWarningSeconds -lt 30 -or $staleDataWarningSeconds -gt 3600) { throw 'runtime.staleDataWarningSeconds 必须在 30-3600 之间' }
    $rebuildPreviewRetention = [int](Get-ConfigProp $runtime 'rebuildPreviewRetention' 3)
    if ($rebuildPreviewRetention -lt 1 -or $rebuildPreviewRetention -gt 20) { throw 'runtime.rebuildPreviewRetention 必须在 1-20 之间' }
    $pricingHistoryMode = [string](Get-ConfigProp $runtime 'pricingHistoryMode' 'current')
    if (@('current','preserve-first') -notcontains $pricingHistoryMode) { throw 'runtime.pricingHistoryMode 只支持 current 或 preserve-first' }
    $anomalyRaw = Get-ConfigProp $runtime 'anomalyDetection' $null
    $anomalyWindowDays = [int](Get-ConfigProp $anomalyRaw 'windowDays' 14)
    if ($anomalyWindowDays -lt 3 -or $anomalyWindowDays -gt 90) { throw 'runtime.anomalyDetection.windowDays 必须在 3-90 之间' }
    $anomalyWarnRatio = [double](Get-ConfigProp $anomalyRaw 'warnRatio' 2.5)
    $anomalyCriticalRatio = [double](Get-ConfigProp $anomalyRaw 'criticalRatio' 4.0)
    $anomalyBurstTokens = [long](Get-ConfigProp $anomalyRaw 'burstTokens' 0)
    $anomalyDailyBudgetCny = [double](Get-ConfigProp $anomalyRaw 'dailyBudgetCny' 0)
    $anomalyNotify = ConvertTo-ConfigBool (Get-ConfigProp $anomalyRaw 'notify' $null) $true
    if ($anomalyWarnRatio -lt 1 -or $anomalyCriticalRatio -lt $anomalyWarnRatio) { throw 'runtime.anomalyDetection 的 ratio 必须满足 1 <= warnRatio <= criticalRatio' }
    if ($anomalyBurstTokens -lt 0 -or $anomalyDailyBudgetCny -lt 0) { throw 'runtime.anomalyDetection 的阈值不能为负数' }
    $anomalyDetection = [pscustomobject]@{ enabled = ConvertTo-ConfigBool (Get-ConfigProp $anomalyRaw 'enabled' $null) $true; windowDays = $anomalyWindowDays; warnRatio = $anomalyWarnRatio; criticalRatio = $anomalyCriticalRatio; burstTokens = $anomalyBurstTokens; dailyBudgetCny = $anomalyDailyBudgetCny; notify = $anomalyNotify }
    $budgetPolicies = @((Get-ConfigProp $runtime 'budgetPolicies' @()))
    $routerUsageCacheSeconds = [int](Get-ConfigProp $runtime 'routerUsageCacheSeconds' 120)
    if ($routerUsageCacheSeconds -lt 0 -or $routerUsageCacheSeconds -gt 3600) { throw 'runtime.routerUsageCacheSeconds 必须在 0-3600 之间' }
    $backupMirrorPath = [string](Get-ConfigProp $runtime 'backupMirrorPath' '')
    if ($backupMirrorPath -match '(?i)^\\\\|^https?://') { throw 'runtime.backupMirrorPath 仅支持本机绝对路径' }
    if ($backupMirrorPath -and -not [IO.Path]::IsPathRooted([Environment]::ExpandEnvironmentVariables($backupMirrorPath))) { throw 'runtime.backupMirrorPath 必须是本机绝对路径' }
    $priceEffectiveFrom = [string](Get-ConfigProp $raw 'priceEffectiveFrom' '')
    if ($priceEffectiveFrom) { $parsedEffectiveFrom = [datetime]::MinValue; if (-not [datetime]::TryParseExact($priceEffectiveFrom, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$parsedEffectiveFrom)) { throw 'priceEffectiveFrom 必须使用 yyyy-MM-dd' } }

    [pscustomobject]@{
        path           = $path
        version        = [int](Get-ConfigProp $raw 'version' 1)
        workerMemoryLimitMB = $workerMemoryLimitMB
        workerMemoryHardLimitMB = $workerMemoryHardLimitMB
        sourceChangeWatchEnabled = $sourceChangeWatchEnabled
        sourceChangeDebounceSeconds = $sourceChangeDebounceSeconds
        sourceInventoryReconcileSeconds = $sourceInventoryReconcileSeconds
        resumeGapSeconds = $resumeGapSeconds
        stateSaveIntervalSeconds = $stateSaveIntervalSeconds
        stateCompactionEnabled = $stateCompactionEnabled
        stateArchivedRetentionDays = $stateArchivedRetentionDays
        stateCompactionIntervalHours = $stateCompactionIntervalHours
        autoAuditEnabled = $autoAuditEnabled
        backupIntegrityAuditEnabled = $backupIntegrityAuditEnabled
        autoAuditIntervalHours = $autoAuditIntervalHours
        autoAuditIdleSeconds = $autoAuditIdleSeconds
        backupRetention = [int](Get-ConfigProp $runtime 'backupRetention' 8)
        deploymentBackupRetention = [int](Get-ConfigProp $runtime 'deploymentBackupRetention' 3)
        staleDataWarningSeconds = [int](Get-ConfigProp $runtime 'staleDataWarningSeconds' 90)
        rebuildPreviewRetention = [int](Get-ConfigProp $runtime 'rebuildPreviewRetention' 3)
        backupMirrorPath = [string](Get-ConfigProp $runtime 'backupMirrorPath' '')
        pricingHistoryMode = [string](Get-ConfigProp $runtime 'pricingHistoryMode' 'current')
        anomalyDetection = $anomalyDetection
        budgetPolicies = $budgetPolicies
        routerUsageCacheSeconds = $routerUsageCacheSeconds
        usdToCny       = [double](Get-ConfigProp $raw 'usdToCny' 7.1)
        primaryGroupId = [string](Get-ConfigProp $raw 'primaryGroupId' '')
        priceUpdatedAt = [string](Get-ConfigProp $raw 'priceUpdatedAt' '')
        priceEffectiveFrom = $priceEffectiveFrom
        pricingVersion = [string](Get-ConfigProp $raw 'pricingVersion' '')
        sources        = @(Get-ConfigProp $raw 'sources' @())
        providerPlugins = $providerPlugins
        groups         = $groups
        fallbackGroup  = $fallback
        groupCache     = @{}   # 每次加载配置对应一次扫描，模型 -> 分组缓存
        priceCache     = @{}   # 分组+模型 -> 价格缓存
    }
}

# 按 match 模式做字面子串匹配（最长优先）；匹配不到归入 fallbackGroup
function Get-BudgetEvaluation([object[]]$records, $cfg, [string]$today = '') {
    $policies = @($cfg.budgetPolicies)
    $policies = @($policies | Where-Object { [long](Get-ConfigProp $_ 'dailyTokenLimit' 0) -gt 0 -or [double](Get-ConfigProp $_ 'dailyCostLimitCny' 0) -gt 0 })
    if (-not $policies.Count) { return @() }
    $rows = @($records | Where-Object { -not $today -or [string]$_.day -eq $today })
    $result = @()
    foreach ($policy in $policies) {
        if ($null -eq $policy) { continue }
        $id = [string](Get-ConfigProp $policy 'id' 'budget')
        $scope = [string](Get-ConfigProp $policy 'scope' 'global')
        $match = [string](Get-ConfigProp $policy 'match' '')
        $selected = @($rows | Where-Object {
            if ($scope -eq 'global' -or -not $match) { return $true }
            if ($scope -eq 'model') { return [string]$_.model -eq $match }
            if ($scope -eq 'project') { return [string]$_.project -eq $match }
            if ($scope -eq 'session') { return [string]$_.session -eq $match }
            if ($scope -eq 'provider') { return [string](Get-RecordGroup $cfg ([string]$_.model)).providerId -eq $match -or [string](Get-RecordGroup $cfg ([string]$_.model)).id -eq $match }
            return $false
        })
        $tokens = [long]0; $cost = 0.0; $requests = 0L
        foreach ($r in $selected) {
            $tokens += [long]$r.input + [long]$r.output + [long]$r.cacheRead + [long]$r.cacheWrite; $requests++
            $g = Get-RecordGroup $cfg ([string]$r.model); $cost += [double](Get-RecordCost $cfg $g $r)[1]
        }
        $tokenLimit = [long](Get-ConfigProp $policy 'dailyTokenLimit' 0); $costLimit = [double](Get-ConfigProp $policy 'dailyCostLimitCny' 0); $warnFraction = [double](Get-ConfigProp $policy 'warnFraction' 0.8)
        $tokenRatio = if ($tokenLimit -gt 0) { $tokens / $tokenLimit } else { 0.0 }; $costRatio = if ($costLimit -gt 0) { $cost / $costLimit } else { 0.0 }; $ratio = [math]::Max($tokenRatio, $costRatio)
        $status = if ($ratio -ge 1) { 'critical' } elseif ($ratio -ge $warnFraction) { 'warning' } else { 'normal' }
        $result += [ordered]@{ id = $id; scope = $scope; match = $match; today = $today; tokens = $tokens; costCny = [math]::Round($cost,2); requests = $requests; tokenLimit = $tokenLimit; costLimitCny = $costLimit; warnFraction = $warnFraction; tokenRatio = [math]::Round($tokenRatio,3); costRatio = [math]::Round($costRatio,3); status = $status; notify = ConvertTo-ConfigBool (Get-ConfigProp $policy 'notify' $null) $true }
    }
    return @($result)
}

function Get-CostRecommendations {
    param($data, $cfg)
    $opportunities = @()
    $options = @()
    foreach ($name in @($data.byModel.Keys)) {
        $record = $data.byModel[$name]
        $tokens = [long]$record.totalTokens
        if ($tokens -le 0) { continue }
        $group = Get-RecordGroup $cfg $name
        $price = Get-GroupPrice $cfg $group $name
        if ($record.cacheTracked -eq $true -and [long]$record.cacheRead -gt 0 -and [double]$record.cacheHitRate -lt 50) {
            $opportunities += [ordered]@{ type = 'cache'; model = $name; severity = 'warning'; detail = 'cache hit rate below 50 percent'; tokens = $tokens }
        }
        if ($null -eq $price) {
            $opportunities += [ordered]@{ type = 'pricing'; model = $name; severity = 'warning'; detail = 'model has no configured price'; tokens = $tokens }
        }
    }
    foreach ($group in @($cfg.groups)) {
        $pricing = Get-ConfigProp $group 'pricing' $null
        foreach ($modelPrice in @(Get-ConfigProp $pricing 'models' @())) {
            $inputPrice = [double](Get-ConfigProp $modelPrice 'input' 0)
            $outputPrice = [double](Get-ConfigProp $modelPrice 'output' 0)
            if ($inputPrice -le 0 -and $outputPrice -le 0) { continue }
            $currencyFactor = 1.0
            if ([string]$group.currency -eq 'USD') { $currencyFactor = [double]$cfg.usdToCny }
            $average = (($inputPrice + $outputPrice) / 2.0) * $currencyFactor
            $options += [ordered]@{ group = [string]$group.label; model = [string](Get-ConfigProp $modelPrice 'match' ''); estimatedCnyPerMillion = [math]::Round($average,4); currency = [string]$group.currency }
        }
    }
    $options = @($options | Sort-Object estimatedCnyPerMillion | Select-Object -First 12)
    return [ordered]@{ generatedAt = (Get-Date).ToString('o'); opportunities = @($opportunities | Sort-Object tokens -Descending | Select-Object -First 12); cheapestOptions = $options; note = 'price options are advisory only' }
}

function Get-RecordGroup($cfg, [string]$model) {
    $m = [string]$model
    $cache = $null
    if ($cfg.PSObject.Properties['groupCache']) { $cache = $cfg.groupCache }
    else { $cache = @{}; $cfg | Add-Member -NotePropertyName groupCache -NotePropertyValue $cache }
    if ($cache.ContainsKey($m)) { return $cache[$m] }

    $best = $null
    $bestLen = -1
    foreach ($g in @($cfg.groups)) {
        if ($g.PSObject.Properties['enabled'] -and -not [bool]$g.enabled) { continue }
        if ($cfg.PSObject.Properties['providerPlugins']) {
            $plugin = @($cfg.providerPlugins | Where-Object { $_.id -eq $g.providerId }) | Select-Object -First 1
            if ($plugin -and $plugin.enabled -eq $false) { continue }
        }
        foreach ($p in @($g.match)) {
            $s = [string]$p
            if ($s.Length -gt 0 -and $s.Length -gt $bestLen -and $m.IndexOf($s, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                $best = $g
                $bestLen = $s.Length
            }
        }
    }
    $result = $(if ($null -ne $best) { $best } else { $cfg.fallbackGroup })
    $cache[$m] = $result
    return $result
}

# 组内按模型最长匹配取价格；没有匹配返回 default（可为 null），带 peak/offpeak 时把 pricing 当费率
function Get-GroupPrice($cfg, $group, [string]$model) {
    $m = [string]$model
    $cache = $null
    if ($cfg.PSObject.Properties['priceCache']) { $cache = $cfg.priceCache }
    else { $cache = @{}; $cfg | Add-Member -NotePropertyName priceCache -NotePropertyValue $cache }
    $key = [string]$group.id + '|' + $m
    if ($cache.ContainsKey($key)) { return $cache[$key] }

    $pricing = Get-ConfigProp $group 'pricing' $null
    $result = $null
    if ($null -ne $pricing) {
        $best = $null
        $bestLen = -1
        foreach ($x in @(Get-ConfigProp $pricing 'models' @())) {
            $s = [string](Get-ConfigProp $x 'match' '')
            if ($s.Length -gt 0 -and $s.Length -gt $bestLen -and $m.IndexOf($s, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                $best = $x
                $bestLen = $s.Length
            }
        }
        if ($null -ne $best) { $result = $best }
        else {
            $def = Get-ConfigProp $pricing 'default' $null
            if ($null -ne $def) { $result = $def }
            elseif ((Get-ConfigProp $pricing 'peak' $null) -or (Get-ConfigProp $pricing 'offpeak' $null)) { $result = $pricing }
        }
    }
    $cache[$key] = $result
    return $result
}

# 高峰/低谷：ts 缺失时按高峰（偏保守）
function Get-PriceRate($group, $price, [long]$tsMs) {
    $peak = $price.peak
    if ($null -ne $peak) {
        $off = $price.offpeak
        $isPeak = $true
        if ($tsMs -gt 0) {
            $dt = [DateTimeOffset]::FromUnixTimeMilliseconds($tsMs).UtcDateTime
            $weekday = ($dt.DayOfWeek -ne [DayOfWeek]::Saturday -and $dt.DayOfWeek -ne [DayOfWeek]::Sunday)
            $pricing = $group.pricing
            $weekdaysOnly = $true
            if ($null -ne $pricing -and $null -ne $pricing.weekdaysOnly) { $weekdaysOnly = ConvertTo-ConfigBool $pricing.weekdaysOnly $true }
            $isPeak = $false
            if ((-not $weekdaysOnly) -or $weekday) {
                foreach ($w in @($pricing.peakHoursUtc)) {
                    if ($null -eq $w) { continue }
                    if ($dt.Hour -ge [int]$w[0] -and $dt.Hour -lt [int]$w[1]) { $isPeak = $true; break }
                }
            }
        }
        if ($isPeak -and $null -ne $peak) { return $peak }
        if (-not $isPeak -and $null -ne $off) { return $off }
    }
    return $price
}

function Set-RecordFirstCostEstimate($rec, [string]$fingerprint, $result, [string]$effectiveFrom) {
    if (-not [bool]$result[2] -or $rec.PSObject.Properties['firstCostPricingFingerprint']) { return }
    $rec | Add-Member -Force -NotePropertyMembers @{
        firstCostPricingFingerprint = $fingerprint
        firstCostEffectiveFrom = $effectiveFrom
        firstCostValue = [double]$result[0]
        firstCostCnyValue = [double]$result[1]
        firstCostCurrency = [string]$result[3]
    }
    if ($fingerprint -and $script:pricingVersion -and $script:pricingHistoryFingerprintSet -and -not $script:pricingHistoryFingerprintSet.ContainsKey($fingerprint)) {
        $script:pricingHistoryVersions += ,([pscustomobject]@{ fingerprint = $fingerprint; label = '旧版缓存估价（规则未留存）'; effectiveFrom = $(if ($effectiveFrom) { $effectiveFrom } else { '未知' }); recordedAt = (Get-Date).ToString('o'); priceUpdatedAt = ''; usdToCny = $null; groups = @(); legacyOnly = $true })
        $script:pricingHistoryFingerprintSet[$fingerprint] = $true
        $script:stateDirty = $true
    }
    $script:stateDirty = $true
}

function Get-FirstRecordCostEstimate($rec) {
    if (-not $rec.PSObject.Properties['firstCostPricingFingerprint']) { return $null }
    return ,@([double]$rec.firstCostValue, [double]$rec.firstCostCnyValue, $true, [string]$rec.firstCostCurrency)
}

function Get-UsageRecordCostKey($record) {
    $parts = @([string]$record.ts, [string]$record.model, [string]$record.input, [string]$record.output, [string]$record.cacheRead, [string]$record.cacheWrite)
    return [string]::Join([string][char]31, [string[]]$parts)
}

function Copy-FirstCostMetadata($source, $target, [string]$legacyEffectiveFrom) {
    $copiedCost = @{}
    foreach ($name in @('costPricingFingerprint','costValue','costCnyValue','currentCostCnyValue','costIsPriced','costCurrency')) {
        if ($source.PSObject.Properties[$name]) { $copiedCost[$name] = $source.$name }
    }
    if ($copiedCost.Count) { $target | Add-Member -Force -NotePropertyMembers $copiedCost }
    $first = Get-FirstRecordCostEstimate $source
    if (-not $first -and $source.PSObject.Properties['costIsPriced'] -and [bool]$source.costIsPriced) { $first = @([double]$source.costValue, [double]$source.costCnyValue, $true, [string]$source.costCurrency) }
    if ($first) {
        $fingerprint = if ($source.PSObject.Properties['firstCostPricingFingerprint']) { [string]$source.firstCostPricingFingerprint } else { [string]$source.costPricingFingerprint }
        $effectiveFrom = if ($source.PSObject.Properties['firstCostEffectiveFrom']) { [string]$source.firstCostEffectiveFrom } else { $legacyEffectiveFrom }
        Set-RecordFirstCostEstimate $target $fingerprint $first $effectiveFrom
    }
    $copiedSaving = @{}
    foreach ($name in @('cacheSavingPricingFingerprint','cacheSavingsCny','firstCacheSavingPricingFingerprint','firstCacheSavingsCny')) { if ($source.PSObject.Properties[$name]) { $copiedSaving[$name] = $source.$name } }
    if ($copiedSaving.Count) { $target | Add-Member -Force -NotePropertyMembers $copiedSaving }
}

function Copy-UsageCostMetadata([object[]]$oldRecords, [object[]]$newRecords, [string]$legacyEffectiveFrom = '') {
    $queues = @{}
    foreach ($old in $oldRecords) {
        $key = Get-UsageRecordCostKey $old
        if (-not $queues.ContainsKey($key)) { $queues[$key] = [System.Collections.Generic.Queue[object]]::new() }
        $queues[$key].Enqueue($old)
    }
    foreach ($record in $newRecords) {
        $key = Get-UsageRecordCostKey $record
        if ($queues.ContainsKey($key) -and $queues[$key].Count -gt 0) { Copy-FirstCostMetadata $queues[$key].Dequeue() $record $legacyEffectiveFrom }
    }
}

function Set-RecordCostCache($rec, [string]$fingerprint, $result) {
    $rec | Add-Member -Force -NotePropertyMembers @{
        costPricingFingerprint = $fingerprint
        costValue = [double]$result[0]
        costCnyValue = [double]$result[1]
        currentCostCnyValue = [double]$result[1]
        costIsPriced = [bool]$result[2]
        costCurrency = [string]$result[3]
    }
    Set-RecordFirstCostEstimate $rec ([string]$script:pricingVersion.fingerprint) $result ([string]$script:pricingVersion.effectiveFrom)
    return ,$result
}

# 单条记录费用：cost 为组本币，cny 为折算人民币，priced=false 表示未配置价格
function Get-RecordCost($cfg, $group, $rec, $resolvedPrice = $null, [bool]$priceResolved = $false, $resolvedRate = $null, [bool]$rateResolved = $false) {
    $fingerprint = [string]$script:costCachePricingFingerprint
    $properties = $rec.PSObject.Properties
    if ([string]$cfg.pricingHistoryMode -eq 'preserve-first') {
        $firstEstimate = Get-FirstRecordCostEstimate $rec
        if (-not $firstEstimate -and $properties['costIsPriced'] -and [bool]$rec.costIsPriced) {
            $legacyEstimate = @([double]$rec.costValue, [double]$rec.costCnyValue, $true, [string]$rec.costCurrency)
            $legacyEffectiveFrom = [string]$cfg.priceUpdatedAt; if (-not $legacyEffectiveFrom) { $legacyEffectiveFrom = [string]$script:pricingVersion.effectiveFrom }
            Set-RecordFirstCostEstimate $rec ([string]$rec.costPricingFingerprint) $legacyEstimate $legacyEffectiveFrom
            $firstEstimate = Get-FirstRecordCostEstimate $rec
        }
        if ($firstEstimate -and $properties['costPricingFingerprint'] -and [string]$rec.costPricingFingerprint -eq $fingerprint) { $script:scanCostCacheHits++; return ,$firstEstimate }
    }
    if ($fingerprint -and $properties['costPricingFingerprint'] -and [string]$rec.costPricingFingerprint -eq $fingerprint -and $properties['costValue'] -and $properties['costCnyValue'] -and $properties['costIsPriced'] -and $properties['costCurrency']) {
        $script:scanCostCacheHits++
        $cachedResult = @([double]$rec.costValue, [double]$rec.costCnyValue, [bool]$rec.costIsPriced, [string]$rec.costCurrency)
        Set-RecordFirstCostEstimate $rec ([string]$script:pricingVersion.fingerprint) $cachedResult ([string]$script:pricingVersion.effectiveFrom)
        if ([string]$cfg.pricingHistoryMode -eq 'preserve-first') {
            $cachedFirstEstimate = Get-FirstRecordCostEstimate $rec
            if ($cachedFirstEstimate) { return ,$cachedFirstEstimate }
        }
        return ,$cachedResult
    }
    $script:scanCostCacheMisses++
    $currency = [string](Get-ConfigProp $group 'currency' 'CNY')
    $price = if ($priceResolved) { $resolvedPrice } else { Get-GroupPrice $cfg $group ([string]$rec.model) }
    if ($null -eq $price) {
        $unpricedResult = Set-RecordCostCache $rec $fingerprint @(0.0, 0.0, $false, $currency)
        $firstUnpricedEstimate = Get-FirstRecordCostEstimate $rec
        if ([string]$cfg.pricingHistoryMode -eq 'preserve-first' -and $firstUnpricedEstimate) { return ,$firstUnpricedEstimate }
        return ,$unpricedResult
    }
    $ts = 0L
    if ($properties['ts'] -and $rec.ts) { $ts = [long]$rec.ts }
    $rate = if ($rateResolved) { $resolvedRate } else { Get-PriceRate $group $price $ts }
    $inP = 0.0; $outP = 0.0; $crP = 0.0; $cwP = 0.0
    if ($null -ne $rate.input) { $inP = [double]$rate.input }
    if ($null -ne $rate.output) { $outP = [double]$rate.output }
    if ($null -ne $rate.cacheRead) { $crP = [double]$rate.cacheRead }
    if ($null -ne $rate.cacheWrite) { $cwP = [double]$rate.cacheWrite }
    $cost = (([double]$rec.input * $inP) + ([double]$rec.cacheWrite * $cwP) + ([double]$rec.cacheRead * $crP) + ([double]$rec.output * $outP)) / 1e6
    $cny = if ($currency -eq 'USD') { $cost * [double]$cfg.usdToCny } else { $cost }
    $currentResult = Set-RecordCostCache $rec $fingerprint @($cost, $cny, $true, $currency)
    if ([string]$cfg.pricingHistoryMode -eq 'preserve-first') { return ,(Get-FirstRecordCostEstimate $rec) }
    return ,$currentResult
}

function Test-GroupTrackCache($group) {
    return [bool](Get-ConfigProp $group 'trackCache' $true)
}

function Set-RecordCacheSavingCny($rec, [string]$fingerprint, [double]$saving) {
    $updates = @{ cacheSavingPricingFingerprint = $fingerprint; cacheSavingsCny = $saving }
    if (-not $rec.PSObject.Properties['firstCacheSavingPricingFingerprint']) {
        $updates.firstCacheSavingPricingFingerprint = $fingerprint
        $updates.firstCacheSavingsCny = $saving
        $script:stateDirty = $true
    }
    $rec | Add-Member -Force -NotePropertyMembers $updates
    return $saving
}

function Get-UsageAnomaly($heatDays, $settings) {
    $days = @($heatDays)
    $window = [int](Get-ConfigProp $settings 'windowDays' 14)
    $enabled = ConvertTo-ConfigBool (Get-ConfigProp $settings 'enabled' $null) $true
    $warnRatio = [double](Get-ConfigProp $settings 'warnRatio' 2.5)
    $criticalRatio = [double](Get-ConfigProp $settings 'criticalRatio' 4.0)
    $burstTokens = [long](Get-ConfigProp $settings 'burstTokens' 0)
    $dailyBudget = [double](Get-ConfigProp $settings 'dailyBudgetCny' 0)
    $today = if ($days.Count) { $days[$days.Count - 1] } else { $null }
    $baseline = @()
    if ($days.Count -gt 1) {
        $start = [math]::Max(0, $days.Count - 1 - $window)
        for ($i = $start; $i -lt $days.Count - 1; $i++) {
            $v = [double](Get-ConfigProp $days[$i] 'tokens' 0)
            if ($v -gt 0 -and -not [double]::IsNaN($v) -and -not [double]::IsInfinity($v)) { $baseline += $v }
        }
    }
    $sorted = @($baseline | Sort-Object)
    $median = if ($sorted.Count) { [double]$sorted[[int][math]::Floor(($sorted.Count - 1) / 2)] } else { 0.0 }
    $p90Index = if ($sorted.Count) { [int][math]::Min($sorted.Count - 1, [math]::Ceiling(0.9 * ($sorted.Count - 1))) } else { 0 }
    $p90 = if ($sorted.Count) { [double]$sorted[$p90Index] } else { 0.0 }
    $todayTokens = [double](Get-ConfigProp $today 'tokens' 0)
    $todayRequests = [long](Get-ConfigProp $today 'requests' 0)
    $todayCost = [double](Get-ConfigProp $today 'costCny' 0)
    $ratio = if ($median -gt 0) { $todayTokens / $median } else { 0.0 }
    $budgetRatio = if ($dailyBudget -gt 0) { $todayCost / $dailyBudget } else { 0.0 }
    $severity = 'normal'; $reasons = @()
    if (-not $enabled) { $severity = 'disabled' }
    elseif ($todayTokens -le 0) { $severity = 'normal' }
    else {
        if ($ratio -ge $criticalRatio) { $severity = 'critical'; $reasons += "Tokens 达到历史中位数 $([math]::Round($ratio,1)) 倍" }
        elseif ($ratio -ge $warnRatio) { $severity = 'warning'; $reasons += "Tokens 达到历史中位数 $([math]::Round($ratio,1)) 倍" }
        if ($p90 -gt 0 -and $todayTokens -gt $p90) { $reasons += '超过历史 P90' }
        if ($burstTokens -gt 0 -and $todayTokens -ge $burstTokens) { $severity = if ($severity -eq 'critical') { 'critical' } else { 'warning' }; $reasons += "超过单日阈值 $([math]::Round($burstTokens,0)) Tokens" }
        if ($dailyBudget -gt 0 -and $todayCost -ge $dailyBudget) { $severity = 'critical'; $reasons += "费用达到日预算 $([math]::Round($todayCost,2)) / $([math]::Round($dailyBudget,2)) 元" }
        elseif ($dailyBudget -gt 0 -and $todayCost -ge ($dailyBudget * 0.8)) { if ($severity -eq 'normal') { $severity = 'warning' }; $reasons += '费用接近日预算' }
    }
    [ordered]@{
        enabled = $enabled; isAnomaly = ($severity -in @('warning','critical'))
        today = [string](Get-ConfigProp $today 'day' '')
        todayTokens = [long]$todayTokens; todayRequests = $todayRequests; todayCostCny = [math]::Round($todayCost, 2)
        baselineDays = $sorted.Count; baselineMedian = [long]$median; baselineP90 = [long]$p90
        ratio = [math]::Round($ratio, 2); budgetRatio = [math]::Round($budgetRatio, 2)
        severity = $severity; reasons = @($reasons)
        config = [ordered]@{ windowDays = $window; warnRatio = $warnRatio; criticalRatio = $criticalRatio; burstTokens = $burstTokens; dailyBudgetCny = $dailyBudget }
    }
}

# 缓存节省：cacheRead 相比正常输入价少花的钱（折算人民币）
function Get-RecordCacheSavingCny($cfg, $group, $rec, $resolvedPrice = $null, [bool]$priceResolved = $false, $resolvedRate = $null, [bool]$rateResolved = $false) {
    $fingerprint = [string]$script:costCachePricingFingerprint
    $properties = $rec.PSObject.Properties
    if ([string]$cfg.pricingHistoryMode -eq 'preserve-first') {
        if ($properties['firstCacheSavingPricingFingerprint']) { $script:scanSavingCacheHits++; return [double]$rec.firstCacheSavingsCny }
        if ($properties['cacheSavingsCny']) { [void](Set-RecordCacheSavingCny $rec ([string]$rec.cacheSavingPricingFingerprint) ([double]$rec.cacheSavingsCny)); $script:scanSavingCacheHits++; return [double]$rec.firstCacheSavingsCny }
    }
    if ($fingerprint -and $properties['cacheSavingPricingFingerprint'] -and [string]$rec.cacheSavingPricingFingerprint -eq $fingerprint -and $properties['cacheSavingsCny']) {
        $script:scanSavingCacheHits++
        if ([string]$cfg.pricingHistoryMode -eq 'preserve-first') {
            [void](Set-RecordCacheSavingCny $rec $fingerprint ([double]$rec.cacheSavingsCny))
            return [double]$rec.firstCacheSavingsCny
        }
        return [double]$rec.cacheSavingsCny
    }
    $script:scanSavingCacheMisses++
    if (-not $rec.cacheRead -or [long]$rec.cacheRead -le 0) { return (Set-RecordCacheSavingCny $rec $fingerprint 0.0) }
    $price = if ($priceResolved) { $resolvedPrice } else { Get-GroupPrice $cfg $group ([string]$rec.model) }
    if ($null -eq $price) { return (Set-RecordCacheSavingCny $rec $fingerprint 0.0) }
    $ts = 0L
    if ($properties['ts'] -and $rec.ts) { $ts = [long]$rec.ts }
    $rate = if ($rateResolved) { $resolvedRate } else { Get-PriceRate $group $price $ts }
    $inP = 0.0; $crP = 0.0
    if ($null -ne $rate.input) { $inP = [double]$rate.input }
    if ($null -ne $rate.cacheRead) { $crP = [double]$rate.cacheRead }
    if ($inP -le $crP) { return (Set-RecordCacheSavingCny $rec $fingerprint 0.0) }
    $s = ([double]$rec.cacheRead * ($inP - $crP)) / 1e6
    if ([string]$group.currency -eq 'USD') { $s *= [double]$cfg.usdToCny }
    return (Set-RecordCacheSavingCny $rec $fingerprint $s)
}
