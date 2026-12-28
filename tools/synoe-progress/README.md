# Synoe Progress Dashboard (`tools/synoe-progress`)

本地只读实时开发进度看板工具，用于在 `127.0.0.1:4781` 上聚合展示 Synoe 开发清单、Axon 任务状态、批次绑定与验收证据，同时支持导出离线单文件 HTML 快照。
A local, read-only development progress dashboard on `127.0.0.1:4781` that aggregates Synoe manifest items, Axon job states, batch bindings, and verification evidence, with optional offline HTML snapshot export.

---

## 1. Architecture & Read-Only Boundary / 架构与只读边界

- **Local Server (`src/server.mjs`)**: 仅监听 `127.0.0.1:<Port>`（默认 `4781`），提供 `/api/health`、`/api/state` 与看板页面。
- **Strict Read-Only Toward Axon & Synoe**: 对 Axon（默认 `http://127.0.0.1:4771`）仅发起只读 `GET /api/jobs` 查询；不向 Axon 派发/取消/修改任务，也不改动 Synoe 业务代码或数据库。
- **Local State Isolation**: 所有运行态文件（`bindings.json`、`evidence.json`、`server.pid`、日志与离线 HTML 快照）均写入 `<repoRoot>\.local\synoe-progress`（或 `-DataDir` 指定目录）。

---

## 2. Quick Start & Stop / 快速启停

```powershell
# 启动看板（可选传入源 HTML 以同时生成离线快照）
./tools/synoe-progress/start-dashboard.ps1 -SourceHtml ".\path\to\source.html"

# 仅启动后台服务，不自动打开浏览器，自定义端口或数据目录
./tools/synoe-progress/start-dashboard.ps1 -Port 4781 -DataDir ".\.local\synoe-progress" -AxonUrl "http://127.0.0.1:4771" -NoBrowser

# 停止看板服务（仅校验并停止 server.pid 对应的 node 进程，绝不触碰 Axon :4771 或 Synoe）
./tools/synoe-progress/stop-dashboard.ps1 -DataDir ".\.local\synoe-progress"
```

---

## 3. Field-to-Source Mapping / 字段来源映射

| Dashboard Field / 看板字段 | Source / 数据来源 | Authority & Notes / 权威性与说明 |
| --- | --- | --- |
| 模块、任务编号、标题、优先级、计划批次 | `manifest`（源清单 / 基准 HTML） | 静态基线定义，描述计划项结构 |
| 实时执行状态、运行耗时、Worker、错误摘要 | Axon `GET /api/jobs` (`:4771`) | 运行态只读事实源，Axon 不可达时降级显示离线/缓存态 |
| 清单项 ↔ Axon Job/Batch 关联关系 | `<DataDir>/bindings.json` | 人工或脚本登记的显式映射，避免模糊猜测 |
| 验证命令、测试结果、提交 SHA、验收备注 | `<DataDir>/evidence.json` | 闭环验收证据；无证据时不自动标记为“已验收” |

---

## 4. Registering Future Batches (`cli_register.mjs`) / 登记后续批次

使用 `tools/synoe-progress/src/cli_register.mjs` 管理绑定、证据与离线快照：

```powershell
# 1) 绑定任务项到 Axon job / batch
node tools/synoe-progress/src/cli_register.mjs bind --data-dir ".\.local\synoe-progress" --item-id "S1-01" --job-id "job_xxx" --batch "V1.1-B2"

# 2) 记录验收证据（测试结果 / commit / 说明）
node tools/synoe-progress/src/cli_register.mjs evidence --data-dir ".\.local\synoe-progress" --item-id "S1-01" --status passed --summary "cargo test --workspace passed"

# 3) 生成离线只读快照 HTML
node tools/synoe-progress/src/cli_register.mjs snapshot --data-dir ".\.local\synoe-progress" --source-html ".\path\to\source.html" --output ".\.local\synoe-progress\Synoe-V1.1-实时开发进度看板.html"

# 4) 检查当前聚合状态与绑定完整性
node tools/synoe-progress/src/cli_register.mjs inspect --data-dir ".\.local\synoe-progress"
```

---

## 5. Real vs Demo Mode Isolation / 真实模式与演示模式隔离

- **Real Mode（默认）**: 读取真实 `<DataDir>` 下的 `bindings.json`、`evidence.json` 以及本地 Axon `:4771` 只读接口，数据与离线快照严格反映真实工程状态。
- **Demo / Offline Preview Mode**: 仅用于界面联调或静态演示；演示数据必须使用独立临时 `-DataDir` 或显式 demo 开关，**禁止**写入默认 `.local/synoe-progress`，确保演示数据不会污染真实进度与验收证据。

---

## 6. Security Invariants / 安全不变量

- **Loopback Only**: 服务固定绑定 `127.0.0.1`，不对外网或局域网暴露端口。
- **Zero Secrets & Zero Hardcoded Paths**: 仓库内不保存任何个人绝对路径、Token、API Key 或凭据。
- **Zero Auto-Start / Persistence**: 不创建计划任务、开机自启项、系统服务或注册表项。
- **Safe Process Control**: `stop-dashboard.ps1` 仅终止 `server.pid` 记录且进程名为 `node` 的进程，不会误杀 Axon 或 Synoe。
- **Zero CDN / Safe DOM**: 离线快照与页面不依赖外网 CDN，避免不安全的 HTML 注入。

---

## 7. Rollback Instructions / 回滚步骤

1. 停止本地看板服务：
   ```powershell
   ./tools/synoe-progress/stop-dashboard.ps1
   ```
2. 清理本地运行数据与快照（不影响仓库源码与 Axon 服务）：
   ```powershell
   Remove-Item -LiteralPath ".\.local\synoe-progress" -Recurse -Force -ErrorAction SilentlyContinue
   ```
3. 如需彻底移除工具代码，通过 `git revert` 或还原 `tools/synoe-progress/` 目录即可。
