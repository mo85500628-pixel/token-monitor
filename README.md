# Token Monitor v5.3

<p align="center">
  <a href="https://github.com/mo85500628-pixel/token-monitor/releases/tag/v5.3.0"><img alt="Release" src="https://img.shields.io/badge/release-v5.3.0-0A84FF?style=flat-square"></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-Windows%20x64%20%7C%20macOS%20arm64%20%26%20x64-5E5CE6?style=flat-square">
  <img alt="Built with Rust" src="https://img.shields.io/badge/pure%20Rust-Tauri%20v2-F74C00?style=flat-square">
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-MIT-30D158?style=flat-square"></a>
</p>

<p align="center">
  <a href="#english"><b>English</b></a> · <a href="#chinese"><b>简体中文</b></a>
</p>

---

<a id="english"></a>

## Local-First AI Coding FinOps & Three-Layer Zero-Degradation Cost-Saving Gateway

**Token Monitor** is a pure-Rust native desktop app (**Tauri v2**, companion `tm` CLI, SQLite WAL / FTS5, OS-native secret encryption) that tracks token spend across **Claude Code, Codex, Kimi Code, Gemini CLI, Cline, Roo Code, Antigravity, and OpenCode** — and cuts real API bills through a **Three-Layer Zero-Degradation Local Gateway**.

Zero Node.js runtime. Zero cloud backend. All logs, API keys, and cost ledgers stay on your machine.

### Screenshots

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/assets/preview-overview.png" alt="Token Monitor Overview Dashboard" width="100%">
      <br><sub><b>FinOps Overview</b> — 30-day trend, P90 line, multi-provider quotas & real balances</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/assets/preview-shield.png" alt="Three-Layer Zero-Degradation FinOps Shield" width="100%">
      <br><sub><b>Three-Layer FinOps Shield</b> — Cache Guard, Local Offloading, Re-Read Rate & Aux Routing</sub>
    </td>
  </tr>
  <tr>
    <td align="center" colspan="2">
      <img src="docs/assets/preview-wrapped.png" alt="AI Coding Wrapped 3x Poster Studio" width="58%">
      <br><sub><b>AI Coding Wrapped Studio</b> — Export 3x HiDPI shareable cards with one-click redaction</sub>
    </td>
  </tr>
</table>

<sub><i>* Screenshots use 100% synthetic demo data — no real API keys, paths, or private projects.</i></sub>

### Real-World 3v3 Coding A/B Benchmark

On a 4-turn debugging benchmark (locating a buried root cause across a `43KB` `test.log`, a buggy `2.8KB` `pricingCalc.js`, and a `19.7KB` `fixtures.json` with 120 records, graded by 6 automated Node assertions), **3 direct runs vs. 3 shielded runs**:

| Group | Pass Rate | Avg Total Input Tokens (incl. cache) | Avg Cache Hit | Avg Output Tokens | Kimi Cost Ref | Opus Cost Ref |
|---|---:|---:|---:|---:|---:|---:|
| Direct (Baseline) | 3 / 3 PASS | 72,843 | 59,166 (81.2%) | 3,044 | ¥0.0689 | ¥1.2185 |
| **Shield (Enabled)** | **3 / 3 PASS** | **12,839 (-82.4%)** | **10,001 (77.9%)** | **2,910** | **¥0.0370 (-46.3%)** | **¥0.6436 (-47.2%)** |

- **`cacheDriftCount: 0`** across all runs (zero KV prefix cache invalidation).
- Even when the direct baseline hit **99.4%** upstream cross-session cache, the shield still reduced single-run cost by **30.3%** via context volume reduction.

### How the Three-Layer Shield Works

1. **Layer 1 · Cache Guard (0% Degradation)** — Deterministic `tools` sorting, automatic Anthropic `cache_control` breakpoints, per-session SHA-256 prefix drift tracking (isolating concurrent sessions automatically), and exact drift attribution (`system` / `tools` / `history`).
2. **Layer 2 · Local Offloading + Verbatim Replay** — Compresses oversized tool outputs across **OpenAI Chat, Anthropic Messages, Codex `/v1/responses`, and Gemini**, saves secret-redacted originals as content-addressed `offload-{hash16}.txt` + exact `.summary.txt` sidecars (4096-entry LRU), never rewrites historical turns, protects source code via `tool_calls` file extension awareness, compacts large `git diff` outputs, enforces a `200MB` disk quota, and tracks live **Re-Read Rate** (`offloadReReadRatePct`) to verify the model isn't losing critical context.
3. **Layer 3 · Aux Intent Routing** — Locks flagship models whenever `tools` are present or technical debugging keywords appear, while routing standalone low-risk tasks (`commit message`, `translate`, `summarize`, etc.) to a fast/free auxiliary model. Optional fail-open bridge to [Headroom Proxy](http://127.0.0.1:8787).

**Also included:** OpenAI / Anthropic / Gemini local gateway with failover & circuit breakers · Agent X-Ray waterfall & SQLite FTS5 black-box search · Git ROI (cost per commit / 100 LoC) · Declarative JSON log plugins · Feishu / DingTalk / WeCom / generic Webhook alerts · `tm mcp` (6 read-only tools), `tm statusline` (`<20ms`), `tm hook` · AI Coding Wrapped 3x poster studio · AES-256-GCM zero-backend multi-device sync.

### Quick Start (Windows & macOS)

Download the zero-data clean builds from [**GitHub Releases**](https://github.com/mo85500628-pixel/token-monitor/releases/tag/v5.3.0):

#### Windows (x64)
1. Download `TokenMonitor-v5.3.0-win-x64.zip` and extract.
2. Double-click **`TokenMonitor.exe`** (uses built-in Windows 10/11 WebView2; generates `monitor-config.json` and `data/` in the same folder).

#### macOS (Apple Silicon `arm64` & Intel `x64`)
1. Download the matching `.dmg` (or `.tar.gz` bundle with the `tm` CLI):
   - Apple Silicon (M1–M4): `TokenMonitor-v5.3.0-macos-arm64.dmg` / `.tar.gz`
   - Intel Mac: `TokenMonitor-v5.3.0-macos-x64.dmg` / `.tar.gz`
2. Drag **`Token Monitor.app`** into `/Applications`.
3. **First launch (unsigned open-source build):** If macOS Gatekeeper warns that the developer cannot be verified, run once in Terminal:
   ```bash
   xattr -cr "/Applications/Token Monitor.app"
   ```
   *(Or right-click the app in Finder → **Open** → **Open**.)*
4. Config and local data are stored in `~/Library/Application Support/TokenMonitor` and automatically shared between the desktop app and the `tm` CLI.

#### Enable the Gateway & `tm` CLI
Point your coding agent's Base URL to the local gateway (`http://127.0.0.1:8641/v1` for OpenAI, `http://127.0.0.1:8641` for Anthropic, `http://127.0.0.1:8641/v1beta` for Gemini):

```bash
tm --version --json
tm status --json
tm quota --json
tm gateway status
tm gateway shield
tm wrapped --period month --redact
tm xray --json
```

---

<a id="chinese"></a>

# 中文完整文档

纯 Rust 原生桌面端（**Tauri v2 + 单二进制 `TokenMonitor.exe` / `Token Monitor.app` + 伴随 CLI `tm` + SQLite WAL / FTS5 + Windows DPAPI / macOS AES-256-GCM**）的 AI 编程全链路用量监控与**三层零降质省钱网关**。

无需安装 Node.js 或其他运行时，解压即用；所有监控数据、密钥与日志均保存在本机（Windows 位于程序同目录 `data/`，macOS 位于 `~/Library/Application Support/TokenMonitor`，零云端依赖）。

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

### 网关可靠性与长期运行有界性（`gateway.rs` + `tm` CLI）

- 兼容 **OpenAI / Anthropic / Gemini** 三协议，支持多关键词 `modelMatch`、`/models` 一键测速、预算梯度自动降级、429/5xx 故障转移、主动止损熔断器（会话/日预算、死循环、上下文上限）与渠道/模型 TTFT/TPS 性能榜。
- **重启自动恢复今日账本**：启动时回放 `data/gateway-events.jsonl` 中的今日事件，保持今日预算熔断与 KPI 不断档。
- **有界内存与日志轮转**：`prefix_tracker`（256 LRU）、`session_cost_cny` / `recent_fingerprints`（2000 会话上限）、`gateway-events.jsonl`（20MB 自动滚动至 `.1.jsonl`）、回读去重窗口（2048）。
- **`tm gateway shield/status`**：支持 `GET /_tm/status`，CLI 在线直连运行中的网关，离线或旧版网关自动回退读取 `gateway-events.jsonl`。
- **流水护盾明细**：每条请求可展开查看各段工具输出的处理明细（字节变化、命中回放或跳过原因）。

---

## 其他核心能力

- **全量多源日志与真实余额对账**：支持 Kimi Code、Claude Code、Codex、Antigravity、OpenCode、Gemini CLI、Cline、Roo Code、9router SQLite，原生加密存储 DeepSeek / OpenRouter / SiliconFlow / Moonshot / NewAPI 余额密钥。
- **Agent 黑匣子（X-Ray 瀑布图）+ SQLite FTS5 全文检索 + Git 真实 ROI**：逐轮拆解工具/MCP 返回体积、Thinking Tokens 与返工循环，联动 `.git` 计算真实 ¥/Commit 与 ¥/100 行代码成本。
- **声明式插件自动识别 + 外部 Webhook 告警**：内置 Aider / Continue.dev / LiteLLM / Cherry Studio 预设与 JSONL 样本自动嗅探；原生支持飞书 / 钉钉 / 企业微信 / 通用 JSON 机器人告警。
- **AI-Native 闭环 & E2EE 多机同步**：`tm mcp`（6 个只读 FinOps/X-Ray 工具）、`tm statusline`（`<20ms`）、`tm hook`、滚动配额预测、AI Coding Wrapped 3x 超清战报导出与 AES-256-GCM 零后端多机同步。
- **侧边栏 7 项精简导航**：`概览`、`趋势与分布`、`本地网关`（网关与遥测 / 三层省钱引擎 / MCP · Hooks 联动）、`会话与 X-Ray`、`省钱与 ROI`、`战报与导出`、`偏好设置`。

---

## 快速开始（零数据绿色版）

直接从 [**GitHub Releases**](https://github.com/mo85500628-pixel/token-monitor/releases/tag/v5.3.0) 下载对应平台产物（零个人数据、零预置密钥）：

### Windows (x64)
1. 下载 **`TokenMonitor-v5.3.0-win-x64.zip`** 并解压（仅依赖 Windows 10/11 自带 WebView2）。
2. 双击 **`TokenMonitor.exe`**，首次运行会自动在同目录生成 `monitor-config.json` 与 `data/`。

### macOS（Apple Silicon `arm64` / Intel `x64`）
1. 按芯片架构下载 `.dmg` 安装包（或包含 `tm` CLI 的 `.tar.gz` 压缩包）：
   - Apple Silicon（M1–M4）：`TokenMonitor-v5.3.0-macos-arm64.dmg` / `.tar.gz`
   - Intel Mac：`TokenMonitor-v5.3.0-macos-x64.dmg` / `.tar.gz`
2. 将 **`Token Monitor.app`** 拖入 `/Applications`。
3. **首次打开说明（未公证开源构建）：** 若 macOS Gatekeeper 提示「无法验证开发者」或「已损坏」，在终端执行一次以下命令即可正常打开：
   ```bash
   xattr -cr "/Applications/Token Monitor.app"
   ```
   （也可在访达中右键点击应用 → **打开** → **仍要打开**。）
4. 配置与本地数据统一存放在 `~/Library/Application Support/TokenMonitor`，桌面端与 `tm` CLI 自动共享。

### 启用网关与常用 CLI 命令

在界面「本地网关」添加上游并启动（默认 `http://127.0.0.1:8641`），将客户端 Base URL 指向该地址即可。

```bash
./tm --version --json
./tm status --json
./tm quota --json
./tm gateway status
./tm gateway probe
./tm gateway shield
./tm plugins --presets --json
./tm wrapped --period month --redact
./tm xray --json
```

---

## 开发、测试与构建

```powershell
# 1. 运行全量 Rust 单元测试（49 项）
cargo test --manifest-path src-tauri/Cargo.toml --release

# 2. 运行 Node 回归 + 并发压测 + 前端/IPC/CLI 冒烟测试（11 项）
npm.cmd test

# 3. 编译发布版双二进制（Windows）
cargo build --manifest-path src-tauri/Cargo.toml --release --bin tm --no-default-features
Copy-Item src-tauri\target\release\tm.exe tm.exe -Force

cargo build --manifest-path src-tauri/Cargo.toml --release --bin token-monitor-desktop
Copy-Item src-tauri\target\release\token-monitor-desktop.exe TokenMonitor.exe -Force
```

macOS 双架构 `.dmg` / `.tar.gz` 与 Windows `.zip` 由 `.github/workflows/release.yml` 自动构建并挂载到对应 GitHub Release。
