# Token Monitor 后端迁移至 Node.js 分阶段规划

## 1. 为什么迁移

当前项目已经具备非常扎实的稳定性设计（增量扫描、差量传输、WAL SQLite 账本、自动核查、1000+ 行回归测试），但受限于 Windows PowerShell 5.1 运行时，存在以下结构性瓶颈：

1. **多技术栈胶水成本高**：同时维护 PowerShell（~4,300 行）、内嵌 C#（`RespCloser`）、Node.js（`token-ledger.js` / `router-usage.js`）以及 VBS/BAT 启动脚本。
2. **扫描与序列化开销**：全缓存命中时扫描 225 个文件仍需 ~2.7–3.0 秒；主进程与 Worker 之间需要通过临时 JSON bundle 文件传递数据。
3. **单文件状态膨胀**：`monitor-state.json` 已达 ~14 MB，每次全量读写与 GC 压力大，且与 `usage-ledger.sqlite`（~26 MB）存在双重存储。
4. **并发能力受限**：PowerShell `HttpListener` 单线程循环不得不靠各种超时与线程池技巧规避阻塞。

而项目**已经依赖 Node.js（含内置 `node:sqlite` 和 `node:test`）**，因此将后端逐步收拢到纯 Node.js（零或极少第三方依赖）是投入产出比最高的演进路线。

---

## 2. 迁移原则

- **渐进替换，不推倒重来**：每个阶段结束后都能通过现有 `tests/regression.cjs` 验收，现网随时可回滚。
- **契约先行**：保持 `monitor-config.json`、`snapshot.json`、`history.json` 和所有 `/api/*` JSON 响应结构 100% 兼容，前端 `monitor-ui.html` 零改动即可无缝切换。
- **数据安全第一**：切换存储引擎前先跑双写/对账（复用 `Rebuild-Preview` 思路），确认 Totals / Cost / Heatmap 逐字段一致后再下线旧逻辑。

---

## 3. 分阶段实施路线

### 阶段 1：抽离并重写「扫描与聚合引擎」（已完成 ✅）

**目标**：用 Node.js 实现独立的扫描器 `src/scanner.mjs`，替代 PowerShell 持久化 Worker，彻底消除 2.7–3s 的扫描耗时。

- **拆分模块**：
  - `src/config.mjs`：加载与校验 `monitor-config.json`（含配置指纹、热加载与错误回退）。
  - `src/sources/`：
    - `kimi.mjs`（支持字节偏移增量读取与边界哈希校验）
    - `claude.mjs`
    - `codex.mjs`（支持 `turn_context` 分段模型归因）
    - `antigravity.mjs`（读取 `transcript.jsonl` 并忽略 `transcript_full.jsonl`）
  - `src/pricing.mjs`：模型匹配、UTC 峰谷费率、汇率换算与 `preserve-first` 历史费率冻结。
  - `src/aggregator.mjs`：按天/小时热力图、会话/项目/模型汇总、异常检测与数据质量评分。
- **过渡集成方式**：
  - `MonitorServer.ps1` 通过 CLI 参数调用 `node src/scanner.mjs --output <bundle>`，沿用现有 `monitor-worker-protocol.ps1` 交接协议。
- **验收标准**：
  - 现有 `tests/regression.cjs` 全量通过。
  - 与 PowerShell 扫描器输出逐字段 `deepEqual` 一致（`totals`、`costByGroup`、`heatmap`、`byModel`、`bySession`）。
  - 225 个文件全缓存命中扫描时间从 ~2.8s 降至 **< 100ms**。

---

### 阶段 2：替换 HTTP 服务与文件监听（已完成 ✅）

**目标**：用 Node.js 原生 `node:http` + `fs.watch` 实现主服务 `src/server.mjs`，接管全部 API 路由、静态资源、空闲退出与单实例锁。

- **核心模块**：
  - `src/server.mjs`：监听 `127.0.0.1:8640`，原生异步非阻塞 I/O（彻底告别 `RespCloser` 和半开连接卡死问题）。
  - `src/watcher.mjs`：基于 `fs.watch` + 防抖 + 定期全量兜底核对，直接触发内存内增量扫描（不再需要跨进程 Worker 协议与 `scan-bundle-*.json` 临时文件）。
  - `src/maintenance.mjs`：迁移自动核查、备份镜像、备份完整性校验和日志轮转逻辑。
  - `src/lock.mjs`：单实例端口/锁文件机制与优雅退出（`IdleExitMinutes`）。
- **目录整理（同步完成）**：
  - 源码收拢到 `src/`，前端资源收拢到 `public/`，运行时数据（状态、SQLite、日志、备份）收拢到 `data/`。
  - 简化启动脚本：`Start-TokenMonitor.bat` 直接拉起 `node src/server.mjs`，保留无黑框 VBS 封装。
- **验收标准**：
  - `tests/regression.cjs`、`tests/stress.cjs`、`tests/soak.cjs` 全量通过。
  - 常驻内存稳定在 **< 120 MB**（相比当前 PowerShell 的 1024 MB 软上限大幅下降）。

---

### 阶段 3：SQLite-First 存储统一（下线 14 MB `monitor-state.json`）

**目标**：以 `usage-ledger.sqlite`（WAL 模式）作为唯一事实来源，移除重复维护的 `monitor-state.json`。

- **Schema 扩展**：
  - 新增 `source_files` 表：记录每个日志文件的 `path`、`size`、`mtime_ns`、`ctime_ns`、`read_offset`、`boundary_hash`、`invalid_count`、`archived`。
  - 新增 `pricing_snapshots` 表：持久化历史费率版本与指纹。
  - 保留 `usage_events` 表并补充 `first_cost_cny` / `first_cache_saving_cny` 字段以原生支持 `preserve-first`。
- **数据迁移**：
  - 启动时自动检测旧 `monitor-state.json`，一次性导入 `firstCost` 历史缓存并备份旧文件为 `monitor-state.json.migrated`。
- **收益**：
  - 增量写入从「整文件序列化 14 MB JSON」变为「单事务写入几行 SQLite」，彻底消除磁盘写放大与大对象 GC 卡顿。
  - 历史查询、按日期/模型/会话筛选、热力图聚合可直接走 SQL 索引。

---

## 4. 风险与应对

| 风险 | 应对措施 |
| --- | --- |
| 历史费用（`preserve-first`）在切换引擎时出现微小精度漂移 | 阶段 1 与阶段 3 上线前强制跑双引擎对账脚本，误差容忍度设为 0（或浮点 `1e-6` 内） |
| Windows `fs.watch` 递归监听偶发漏事件或重复事件 | 保留现有 10s 防抖 + 300s 定期全量核对兜底机制 |
| 开机自启 / 桌面快捷方式失效 | 阶段 2 保持根目录 `Start-TokenMonitor.bat`、`Open-TokenMonitor.vbs` 等入口文件名不变，仅修改其内部调用命令 |

---

## 5. 建议推进节奏

- **第 1 步（可随时开始）**：执行阶段 1，先实现 `src/scanner.mjs` 并与现网 PowerShell 扫描结果对账。
- **第 2 步**：执行阶段 2，切换主服务并整理 `src/` / `data/` 目录。
- **第 3 步**：执行阶段 3，统一到 SQLite-First 存储并退役 `monitor-state.json`。
