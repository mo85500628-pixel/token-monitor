# 新供应商接入模板

新增日志来源时，复制 `source-adapter.template.json`，然后完成以下步骤：

1. 在 `monitor-config.json` 的 `sources` 中填写来源 `id`、目录模板、文件过滤器和解析器 key。
2. 在 `monitor-sources.ps1` 的解析器白名单中登记 parser key，并提供解析函数。
3. 解析函数必须返回统一记录字段：
   - `tool`、`model`、`day`、`session`、`project`
   - `input`、`output`、`cacheRead`、`cacheWrite`
4. 为正常日志、未知模型和损坏行各准备一个脱敏 fixture。
5. 在 `tests/regression.cjs` 增加来源数量、记录数量、异常行、缓存字段及未定价模型断言。
6. 不要在 PowerShell 中直接执行配置里的 parser 字符串；只能使用白名单映射。

默认策略：没有缓存字段时不参与缓存命中率；没有价格规则时进入未定价回退组，不当作免费；来源缺失或部分解析失败时统计结果标记为需复核。
