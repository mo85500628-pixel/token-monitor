# Token Monitor v5.1（纯 Rust 原生桌面 + FinOps 网关 + 外部告警 + X-Ray + AI Wrapped）

基于 **Tauri v2 + 纯 Rust 共享内核（双二进制 `TokenMonitor.exe` + `tm.exe`）+ SQLite WAL / FTS5 + Windows DPAPI + AES-256-GCM E2EE** 构建的零依赖 AI 编程全链路监控、主动控费网关、黑匣子归因、Git 真实 ROI、插件自动识别与多机同步套件。

---

## v5.1 新增能力

- **FinOps 网关实用化升级（`gateway.rs` + 网关页）**：
  - **多关键词模型分流（`modelMatch`）**：支持逗号分隔、大小写不敏感子串匹配，优先路由至匹配上游，未匹配时回退至通配上游。
  - **上游一键连通性与延迟测速**：支持界面「测速」按钮与 `tm.exe gateway probe`，自动探测 OpenAI / Anthropic `/v1/models` 与 Gemini `/v1beta/models`，显示 RTT 延迟、可用模型数或鉴权错误。
  - **预算梯度自动降级**：当日网关累计花费达到有效日预算阈值百分比（默认 `80%`）时，自动将匹配的主力模型改写为预设平替模型，并记录 `routeReason` 与估算节省金额 `savedCostCny`。
  - **渠道与模型实测性能榜**：实时统计每个 `(upstream, model)` 的请求数、成功率、429/5xx 率、中位/P95 TTFT、平均 TPS、总 Token 与总花费。
- **声明式插件内置预设与样本自动识别（`plugins.rs` + 插件面板）**：
  - 内置 4 套开箱即用预设：**Aider**、**Continue.dev**、**LiteLLM**、**Cherry Studio**（支持 `tm.exe plugins --presets --json`）。
  - **样本粘贴自动嗅探**：粘贴真实 JSONL 日志即可自动探测模型、输入/输出/缓存读写/推理 Token、时间戳、会话、项目、工作目录与耗时路径，并附带可选事件过滤规则与试运行预览。
- **外部 Webhook 告警通知（`alerts.rs` + 偏好设置页）**：
  - 原生支持**飞书**、**钉钉**、**企业微信**与**通用 JSON** 四类 Webhook 机器人。
  - Webhook URL 通过系统密钥（Windows DPAPI）加密存储于 `data/alerts-config.json`，支持按告警类型开关（预算/异常预警、上下文膨胀止损、网关主动熔断）、签名冷却去重（默认 `300s`）与同步「发送测试消息」。
- **测试验收与工程收尾**：
  - `npm.cmd test` 已统一纳入 Node 回归、压测与前端/IPC/CLI 冒烟测试（`tests/smoke-test.cjs`）。
  - 新增 `tm.exe` 的 `.gitignore` 忽略规则，版本号统一升级至 `5.1.0`。

---

## 核心能力全景（v3.0 ~ v5.0 延续）

- **纯 Rust 零 Node 依赖双二进制架构（`TokenMonitor.exe` + `tm.exe`）**：桌面端无边框三窗口（主面板 `1280×860` / 托盘快捷浮窗 / 桌面悬浮胶囊）与轻量 CLI 共用同一套 Rust 内核与 SQLite WAL 账本，内置 `notify` 递归文件监听实现毫秒级增量刷新。
- **本地 AI FinOps 网关（默认 `127.0.0.1:8641`）**：兼容 OpenAI / Anthropic / Gemini 协议，内置主动止损熔断器（单会话/日预算上限、60s 死循环拦截、上下文上限）、短请求自动降级与 429/5xx 自动故障转移。
- **Agent 黑匣子（X-Ray 瀑布图）+ SQLite FTS5 全文检索 + Git 真实 ROI**：逐轮拆解工具/MCP 返回体积、Thinking Tokens 与返工循环；联动 `.git` 计算真实 ¥/Commit 与 ¥/100 行代码成本。
- **AI-Native 闭环（MCP Server + Statusline + Hooks + 滚动配额）**：
  - `tm.exe mcp`：标准 stdio JSON-RPC 2.0 MCP Server（6 大只读 FinOps/X-Ray 工具）。
  - `tm.exe statusline`：`< 20ms` 响应，兼容 Claude Code `statusLine` 与终端提示。
  - `tm.exe hook <post-tool|stop|prompt>`：捕获超胖工具输出、缓存断档与超预算提醒。
  - 多维滚动配额（5h / 7d / 自然月）预测燃尽率 ETA 与回本倍率。
- **AI Coding Wrapped 分享战报**：支持周/月/年/全周期 3x 超清海报渲染、4 套主题与脱敏导出（`tm.exe wrapped --period month --redact`）。
- **高精度阶梯计费 + 在线费率同步 + WSL2 发现 + E2EE 多机同步**：支持长上下文分段阶梯价、`🔒` 单价锁定与一键回滚，自动探测 `\\wsl.localhost` 日志目录，基于 Gzip + PBKDF2-HMAC-SHA256 + AES-256-GCM 的零后端多机账本同步。
- **全量多源日志与真实余额对账**：支持 Kimi Code、Claude Code、Codex、Antigravity、OpenCode、Gemini CLI、Cline、Roo Code 与 9router SQLite，DPAPI 加密存储 DeepSeek / OpenRouter / SiliconFlow / Moonshot / NewAPI 余额密钥。

---

## 启动与 CLI 常用命令

- 直接双击 **[TokenMonitor.exe](TokenMonitor.exe)** 即可运行（无需 Node.js）。
- 伴随 CLI 工具 **`tm.exe`**：

```powershell
.\tm.exe --version --json
.\tm.exe status --json
.\tm.exe quota --json
.\tm.exe gateway status
.\tm.exe gateway probe
.\tm.exe plugins --presets --json
.\tm.exe wrapped --period month --redact
.\tm.exe xray --json
```

---

## 目录结构

```text
token-monitor/
├── TokenMonitor.exe           # 纯 Rust 单二进制无边框原生桌面端（已忽略）
├── tm.exe                     # 纯 Rust 伴随命令行工具（已忽略）
├── monitor-config.json        # 数据源、供应商分组、费率与预警阈值配置
├── package.json               # 测试与 Tauri 构建脚本
├── app/                       # 模块化前端视图（monitor-ui.html / js/ / styles/ / popover.html / hud.html）
├── data/                      # 运行时数据（SQLite 账本、DPAPI 密文、网关/告警配置、快照）
├── src-tauri/                 # Rust 核心引擎（alerts/gateway/plugins/wrapped/xray/git_roi/sync/mcp...）
├── src/                       # Node 回归与并发压测基准套件
├── docs/                      # 设计与架构文档
└── tests/                     # Node 回归、压测与前端/IPC/CLI 冒烟测试
```

---

## 开发、测试与编译

```powershell
# 1. 运行 Rust 全量单元测试（含 v5.1 网关/嗅探器/Webhook 测试）
cargo test --manifest-path src-tauri/Cargo.toml --release -- --nocapture

# 2. 运行 Node 回归 + 并发压测 + 前端/IPC/CLI 冒烟测试
npm.cmd test

# 3. 编译发布版双二进制
cargo build --manifest-path src-tauri/Cargo.toml --release --bin tm --no-default-features
Copy-Item src-tauri\target\release\tm.exe tm.exe -Force

cargo build --manifest-path src-tauri/Cargo.toml --release --bin token-monitor-desktop
Copy-Item src-tauri\target\release\token-monitor-desktop.exe TokenMonitor.exe -Force
```
