# Token Monitor（无边框原生桌面版）

基于 **Tauri v2（Rust + WebView2）+ Node.js + SQLite WAL** 构建的本地 AI 编程工具 Token 用量与费用监控桌面客户端。

---

## 核心特性

- **极轻无边框原生桌面端（`TokenMonitor.exe`，~3.4 MB）**：
  - 无系统标题栏，内置与 6 套主题自适应的自定义拖拽顶栏（最小化 / 最大化 / 隐藏至托盘）。
  - 系统托盘常驻：左键唤起窗口，右键支持打开面板、刷新、彻底退出。
  - 自动检测并无窗口拉起本地 Node.js 监控引擎（`127.0.0.1:8640`）。
- **多数据源实时监控**：
  - **Kimi Code**：`{home}\.kimi-code\sessions\**\wire.jsonl`
  - **Claude Code**：`{home}\.claude\projects\**\*.jsonl`
  - **Codex**：`{home}\.codex\sessions\**\*.jsonl`
  - **Antigravity**：`{home}\.gemini\antigravity\brain\**\.system_generated\logs\transcript.jsonl`（自动识别工作区项目归因）
  - **9router**：进程内直连只读 SQLite 账本
- **高性能增量引擎**：
  - `fs.watch` 目录变更监听 + 文件级增量扫描 + SQLite WAL 按文件增量同步（`preserve-first` 历史费率冻结）。
  - 6,681 条记录增量热扫 ~35 ms，300 并发压测 0 失败。

---

## 启动方式

- 直接双击 **[TokenMonitor.exe](TokenMonitor.exe)**（或 `Start-TokenMonitor.bat` / `Open-TokenMonitor.vbs`）即可打开无边框桌面客户端。
- 开机自启：`Install-AutoStart.bat` / `Uninstall-AutoStart.bat`。

---

## 目录结构

```text
token-monitor/
├── TokenMonitor.exe           # 无边框原生桌面端（双击即用）
├── monitor-config.json        # 数据源、模型分组、费率与异常检测配置
├── README.md                  # 项目说明
├── package.json               # 自动化测试与构建脚本
├── app/                       # 前端界面（monitor-ui.html + 启动页 index.html）
├── data/                      # 运行时数据（SQLite 账本、快照、历史、日志、备份）
├── scripts/                   # 开机自启与辅助启动脚本
├── src/                       # Node.js 监控后端源码
├── src-tauri/                 # Tauri v2 Rust 桌面壳与多分辨率图标
├── docs/                      # 架构与迁移规划文档
└── tests/                     # 单元测试、CORS 压测与高负载增量压测
```

---

## 开发与测试

```powershell
# 运行全部自动化测试与压测
npm.cmd test

# 重新编译无边框桌面端
npm.cmd run desktop:build -- --no-bundle
```
