# Token Monitor v3.0（纯 Rust 原生桌面版）

基于 **Tauri v2 + 纯 Rust 原生扫描/计费引擎 + 内置 SQLite WAL + Windows DPAPI** 构建的零依赖单二进制 AI 编程工具 Token 用量、真实余额与 FinOps 省钱监控客户端。

---

## v3.0 四大核心能力

- **纯 Rust 零 Node 依赖单二进制架构（`TokenMonitor.exe`）**：
  - 彻底移除运行时外部 `node.exe` 进程与 `127.0.0.1:8640` 端口依赖，前端通过 Tauri `invoke` IPC 与 `scan-updated` 原生事件总线毫秒级直连 Rust 内核。
  - 内置 `rusqlite (bundled)` SQLite WAL 事件账本与 `notify` 递归文件监听，750ms 突发写入合并推送，零轮询。
- **苹果 MenuBar 级桌面交互体验**：
  - **无边框主面板（`1280×860`）**：深空暗色 / 浅色磨砂双外观、统一矢量窗口按钮、极细滚动条。
  - **托盘快捷浮窗（`340×448`）**：左键点击系统托盘图标即在鼠标上方弹出实时额度、最近一轮消耗与省钱提醒，失焦自动收起。
  - **桌面实时悬浮胶囊（`276×48`）**：透明置顶迷你胶囊，实时脉冲展示每一轮对话新增 Token、费用与缓存命中率，双击直达主面板。
- **FinOps 省钱教练 & What-If 换模型沙盘**：
  - **上下文膨胀止损预警**：当今日活跃会话单轮上下文超过阈值（默认 `120K`）且缓存命中率偏低或单轮高耗时，自动通过状态栏、胶囊与 Windows Toast 提醒执行 `/compact` 止损。
  - **历史账本换模型沙盘**：基于本地 SQLite 真实请求回放，测算将 `≤ 16K / 32K / 64K` 轻中度请求平替至高性价比模型（如 Flash / DeepSeek / K2）可节省的精确金额与比例。
- **本地估算 + 真实账户余额双轨对账**：
  - 支持配置 **DeepSeek**、**OpenRouter**、**SiliconFlow（硅基流动）**、**Moonshot（Kimi）** 与 **NewAPI / OneAPI** 兼容接口的 API Key。
  - 密钥通过 **Windows DPAPI (`CryptProtectData`)** 绑定当前系统账户加密存储于 `data/secrets.json`，绝不明文落盘。
- **全量多源日志与自定义扩展**：
  - 原生内置 `kimi-code`、`claude-jsonl`、`codex-jsonl`、`antigravity-jsonl`（含自动工作区项目归因）、`generic-jsonl` 五大解析器与 `9router` SQLite 直读，支持在「偏好设置」可视化增删自定义供应商、模型单价与本地日志目录。

---

## 启动方式

- 直接双击 **[TokenMonitor.exe](TokenMonitor.exe)** 即可运行（无需安装 Node.js 或任何运行时）。
- 系统托盘：左键打开快捷浮窗，右键可打开主面板、切换桌面悬浮胶囊、立即扫描或退出程序。
- 开机自启：可在应用内「偏好设置 → 开机自动启动」一键开关。

---

## 目录结构

```text
token-monitor/
├── TokenMonitor.exe           # 纯 Rust 单二进制无边框原生桌面端（双击即用）
├── monitor-config.json        # 数据源、供应商分组、费率与预警阈值配置
├── README.md                  # 项目说明
├── package.json               # 自动化测试与构建脚本
├── app/                       # 嵌入式前端视图（monitor-ui.html / popover.html / hud.html）
├── data/                      # 运行时数据（SQLite 账本、DPAPI 密文、UI 状态、快照、历史、备注）
├── src-tauri/                 # Rust 核心引擎（config/pricing/sources/ledger/aggregator/balance/main）
├── src/                       # 兼容回归测试基准套件（运行时不再依赖）
├── docs/                      # 架构文档
└── tests/                     # 回归与并发压测套件
```

---

## 开发与压测

```powershell
# 1. 运行 Rust 单元测试与 10,000 条日志 + FinOps 沙盘基准压测
cd src-tauri
cargo test --release -- --nocapture

# 2. 运行回归测试套件
cd ..
npm.cmd test

# 3. 编译单二进制桌面端
npm.cmd run desktop:build -- --no-bundle
```

## 新增特性（v3.0 持续增强）
- **多源自动识别（8 大默认数据源）**：支持 Kimi Code（v2 `projects.json` 工作区项目归因）、Claude Code、Codex、Antigravity（智能工作区归因）、OpenCode、Gemini CLI、Cline、Roo Code。
- **7/30 天周期复盘与 Markdown 报告**：按 `preserve-first` 同口径统计周期花费、请求数、缓存省额、Top 3 模型与项目，支持一键复制 Markdown。
- **费率导入 / 导出 & 模型库一键合并**：支持导出纯净费率 JSON 分享、导入同步，以及老配置无损合并最新默认模型库与未分类模型一键归类。
- **同能力模型平替与预算提醒**：按「旗舰档 / 均衡档 / 轻量档」同级对比，支持项目与会话粒度预算阈值提醒及真实余额偏差校准。
- **增量安全扫描与重建索引**：「立即扫描」与托盘「立即扫描刷新」统一走增量字节 offset 续读（带文件头前缀与同大小改写校验），「数据质量健康度」内提供「重建索引」全量重解析入口。
