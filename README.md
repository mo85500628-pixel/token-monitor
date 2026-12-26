# Token Monitor v5.3

纯 Rust 原生桌面端（**Tauri v2 + 单二进制 `TokenMonitor.exe` + 伴随 CLI `tm.exe` + SQLite WAL / FTS5 + Windows DPAPI + AES-256-GCM**）的 AI 编程全链路用量监控与**三层零降质省钱网关**。

无需安装 Node.js 或其他运行时，解压即用；所有监控数据、密钥与日志均保存在本机 `data/` 目录（已被 `.gitignore` 排除，零云端依赖）。

---

## 实测效果：真实编程任务 3v3 A/B 对比

在 4 轮多轮排错任务上（从 `43KB` 含埋藏报错的 `test.log`、`2.8KB` 含 2 个 Bug 的 `pricingCalc.js`、`19.7KB` 含 120 条记录的 `fixtures.json` 中定位根因并输出修复代码，通过 6 条隔离 Node 断言自动判分），连续 3 次直连 vs 3 次走本机护盾网关：

| 组别 | 任务通过率 | 平均总 Input Tokens (含缓存) | 平均缓存命中 | 平均 Output Tokens | Kimi 计费参考 | Opus 计费参考 |
|---|---:|---:|---:|---:|---:|---:|
| Direct（直连基线） | 3 / 3 PASS | 72,843 | 59,166 (81.2%) | 3,044 | ¥0.0689 | ¥1.2185 |
| **Shield（开启护盾）** | **3 / 3 PASS** | **12,839 (-82.4%)** | **10,001 (77.9%)** | **2,910** | **¥0.0370 (-46.3%)** | **¥0.6436 (-47.2%)** |

- 全程 **`cacheDriftCount: 0`**（零 KV 前缀漂移）。
- 即使在直连组吃满上游跨会话缓存（99.4% 命中）的轮次，护盾组依然靠 -82.4% 的上下文体积把单次账单压低 **30.3%**。

---

## v5.3 核心亮点

### 三层零降质 FinOps 省钱引擎（`finops_shield.rs`）

- **第 1 层 · 缓存保活（Cache Guard，0% 降质）**：
  - `tools` 列表确定性排序、Anthropic 协议自动补 `cache_control: {"type":"ephemeral"}` 断点。
  - 按会话（缺省自动派生 `auto-<hash>` 隔离多会话）对比 `system` / `tools` / `messages` SHA-256 哈希，精确定位漂移位置（如 `history_mutated(msg#3,4200B->4090B)`）并按 `sys / tools / hist` 分项计数。
  - 独立拆出 `toolsCheckedCount` / `toolsStabilizedCount` / `anthropicBreakpointsCount`。
- **第 2 层 · 胖工具输出原件落盘 + 确定性回放（Local Offloading）**：
  - **多协议覆盖**：OpenAI Chat (`messages[]`)、Anthropic Messages (`tool_result`)、Codex Responses API (`input[].function_call_output`) 与 Gemini (`contents[].parts[].functionResponse`)。
  - **零漂移确定性回放**：内容寻址命名 `offload-{hash16}.txt` + 精确摘要边车 `.summary.txt` + 4096 条真 LRU 索引；历史轮次只读回放绝不改写，彻底杜绝原文回弹打穿 KV 缓存。
  - **`tool_calls` 上下文精准判源码 + `git diff` 专用压缩器**：优先按工具名与文件扩展名（`.go`/`.java`/`.rs`/`.ts`/`.py`/`.c` 等）保护源码；`Bash` 输出即使含 `let`/`const` 也正常压缩；大 `git diff` 保留全部文件头与 `@@` hunk；超大源码支持保留带行号声明骨架（`largeCodeMinBytes`，默认 `24576`，`0`=永不压）。
  - **无损重复去重 & 缓存折算计费**：同请求内重复 `>=2KB` 工具输出指向首次消息编号；严格区分「首次非缓存节省」与「后续轮次缓存价节省」（单事件 `round4` 累加避免小数截断归零），采用中英文加权 Token 估算（ASCII `/3.8`，非 ASCII `/2.0`）。
  - **密钥脱敏与磁盘配额**：落盘原件与摘要默认遮蔽 PEM 私钥、`sk-`/`ghp_`/`github_pat_`/`AIza`/`AKIA`/`xox*-`、`Bearer ` 及 `password=`/`api_key=`/`cookie:` 等敏感信息；默认 `200MB` 总容量上限，超限时优先淘汰最旧大原件，保护小体积 `.summary.txt`。
  - **「回读率」在线质量哨兵**：追踪 `assistant` 工具调用中有多少次去 Read/Grep 了 `offload-*.txt`，在线计算 `offloadReReadRatePct`，直观判断压缩是否误裁关键信息。
- **第 3 层 · 辅助意图分流（Aux Intent Routing）**：
  - 带 `tools` 的主编程轮次锁死主力模型绝不降级；无工具调用时采用句首指令词匹配 + 技术追问硬排除词（`为什么`/`死锁`/`报错`/`堆栈`/`原理` 等），同时保证独立的 `commit message` / `git commit` / `翻译成` 请求正常分流至轻量/免费模型。
  - UI 实时徽章明确区分「已关闭 / 未填目标模型·未生效 / 已生效 → `<model>`」。
- **可选 Headroom Proxy 桥接**：支持探测 `http://127.0.0.1:8787/stats`，默认 `fail_open: true`（未启动或异常时自动无缝直连上游）。

### 网关可靠性与长期运行有界性（`gateway.rs` + `tm.exe`）

- 兼容 **OpenAI / Anthropic / Gemini** 三协议，支持多关键词 `modelMatch`、`/models` 一键测速、预算梯度自动降级、429/5xx 故障转移、主动止损熔断器（会话/日预算、死循环、上下文上限）与渠道/模型 TTFT/TPS 性能榜。
- **重启自动恢复今日账本**：启动时回放 `data/gateway-events.jsonl` 中的今日事件，保持今日预算熔断与 KPI 不断档。
- **有界内存与日志轮转**：`prefix_tracker`（256 LRU）、`session_cost_cny` / `recent_fingerprints`（2000 会话上限）、`gateway-events.jsonl`（20MB 自动滚动至 `.1.jsonl`）、回读去重窗口（2048）。
- **`tm.exe gateway shield/status`**：新增 `GET /_tm/status`，CLI 在线直连运行中的网关，离线或旧版网关自动回退读取 `gateway-events.jsonl`。
- **流水护盾明细**：每条请求可展开查看各段工具输出的处理明细（字节变化、命中回放或跳过原因）。

---

## 其他核心能力

- **全量多源日志与真实余额对账**：支持 Kimi Code、Claude Code、Codex、Antigravity、OpenCode、Gemini CLI、Cline、Roo Code、9router SQLite，DPAPI 加密存储 DeepSeek / OpenRouter / SiliconFlow / Moonshot / NewAPI 余额密钥。
- **Agent 黑匣子（X-Ray 瀑布图）+ SQLite FTS5 全文检索 + Git 真实 ROI**：逐轮拆解工具/MCP 返回体积、Thinking Tokens 与返工循环，联动 `.git` 计算真实 ¥/Commit 与 ¥/100 行代码成本。
- **声明式插件自动识别 + 外部 Webhook 告警**：内置 Aider / Continue.dev / LiteLLM / Cherry Studio 预设与 JSONL 样本自动嗅探；原生支持飞书 / 钉钉 / 企业微信 / 通用 JSON 机器人告警。
- **AI-Native 闭环 & E2EE 多机同步**：`tm.exe mcp`（6 个只读 FinOps/X-Ray 工具）、`tm.exe statusline`（`<20ms`）、`tm.exe hook`、滚动配额预测、AI Coding Wrapped 3x 超清战报导出与 AES-256-GCM 零后端多机同步。
- **侧边栏 7 项精简导航**：`概览`、`趋势与分布`、`本地网关`（网关与遥测 / 三层省钱引擎 / MCP · Hooks 联动）、`会话与 X-Ray`、`省钱与 ROI`、`战报与导出`、`偏好设置`。

---

## 快速开始（零数据绿色版）

不想本地编译的用户可直接下载 Release 里的 **`TokenMonitor-v5.3.0-win-x64.zip`**（零个人数据、零预置密钥，仅依赖 Windows 10/11 自带 WebView2）：

1. 解压后双击 **`TokenMonitor.exe`**，首次运行会自动在同目录生成 `monitor-config.json` 与 `data/`。
2. 如需启用三层省钱网关，在界面「本地网关」添加上游并启动（默认 `http://127.0.0.1:8641`），将客户端 Base URL 指向该地址即可。
3. 伴随命令行工具 **`tm.exe`** 常用指令：

```powershell
.\tm.exe --version --json
.\tm.exe status --json
.\tm.exe quota --json
.\tm.exe gateway status
.\tm.exe gateway probe
.\tm.exe gateway shield
.\tm.exe plugins --presets --json
.\tm.exe wrapped --period month --redact
.\tm.exe xray --json
```

---

## 开发、测试与构建

```powershell
# 1. 运行全量 Rust 单元测试（48 项）
cargo test --manifest-path src-tauri/Cargo.toml --release

# 2. 运行 Node 回归 + 并发压测 + 前端/IPC/CLI 冒烟测试（11 项）
npm.cmd test

# 3. 编译发布版双二进制
cargo build --manifest-path src-tauri/Cargo.toml --release --bin tm --no-default-features
Copy-Item src-tauri\target\release\tm.exe tm.exe -Force

cargo build --manifest-path src-tauri/Cargo.toml --release --bin token-monitor-desktop
Copy-Item src-tauri\target\release\token-monitor-desktop.exe TokenMonitor.exe -Force
```

## 目录结构

```text
token-monitor/
├── TokenMonitor.exe              # 纯 Rust 单二进制无边框桌面端（已忽略）
├── tm.exe                        # 纯 Rust 伴随 CLI 工具（已忽略）
├── monitor-config.example.json   # 脱敏配置模板
├── package.json                  # 测试与 Tauri 构建脚本
├── app/                          # 模块化前端视图（monitor-ui.html / js/ / styles/ / popover.html / hud.html）
├── data/                         # 运行时数据（SQLite 账本、DPAPI 密文、网关配置、快照，已忽略）
├── release/                      # 无数据绿色分享包输出目录（已忽略）
├── src-tauri/                    # Rust 核心引擎与双二进制入口
├── src/                          # Node 回归与并发压测基准套件
├── docs/                         # 设计与架构文档
└── tests/                        # Node 回归、压测与前端/IPC/CLI 冒烟测试
```

## License

MIT
