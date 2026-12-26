# Axon Soma 安装与 5 分钟上手指南

本指南面向首次安装 **Axon Soma** Windows 桌面端或独立终端 (`soma-tui.exe`) 的外部开发者。

## 1. 下载与校验产物

从 GitHub Releases（或 Actions Artifacts）下载以下任一产物及 `SHA256SUMS.txt`：

| 产物 | 适用场景 |
| --- | --- |
| `Axon Soma_<version>_x64-setup.exe` | **推荐**。NSIS 当前用户安装器，免管理员权限 |
| `Axon Soma_<version>_x64_en-US.msi` | 企业/统一部署用 MSI 安装包 |
| `axon-soma-tui-<version>-x86_64-pc-windows-msvc.zip` | 独立纯 Rust 原生终端（含 `soma-tui.exe`） |

在 PowerShell 中核对 SHA-256 哈希：

```powershell
Get-FileHash ".\Axon Soma_<version>_x64-setup.exe" -Algorithm SHA256
Get-Content ".\SHA256SUMS.txt"
```

> **关于未签名测试包（Unsigned Pre-release）**：当发布说明标注「未签名测试包」时，表示该流水线未配置 Windows Authenticode 证书。首次运行安装器可能触发 SmartScreen 提示「未知发布者」；确认哈希与 `SHA256SUMS.txt` 一致后，点击「更多信息 → 仍要运行」。

## 2. 首次启动与「30 秒连接模型」向导

1. 启动 **Axon Soma** 桌面应用（基于 WebView2；若系统缺失 WebView2，安装器会自动拉取引导程序）。
2. 未配置任何模型 API Key 时，直接发送首条消息会自动弹出 **30 秒连接模型** 向导（也可随时点击输入框右下角的 **连接模型** 或左下角 **设置 → 模型连接**）。
3. 选择主流预设（或手动输入）并填写参数：
   - **OpenAI**：`https://api.openai.com/v1`（默认模型 `gpt-4o-mini`）
   - **Anthropic**：`https://api.anthropic.com`（协议 `anthropic_messages`）
   - **DeepSeek**：`https://api.deepseek.com/v1`（默认模型 `deepseek-chat`）
   - **Gemini**：`https://generativelanguage.googleapis.com/v1beta/openai`（默认模型 `gemini-2.5-flash`）
   - **本地 Ollama**：`http://127.0.0.1:11434/v1`（API Key 可留空）
   - **自定义兼容端点**：任意兼容 OpenAI Chat Completions / Responses / Anthropic Messages / Gemini 原生的网关
4. 可点击 **测试连通性** 一键探测端点与鉴权状态（返回延迟与可用模型数），也可点击输入框旁的 **显示** 按钮核对密钥。
5. 选择 **密钥与配置保存方式**：
   - **仅内存模式（默认）**：API Key 与配置仅保留在当前进程内存中，关闭应用即清空，绝不写入磁盘。
   - **本地安全保存**：将端点、模型与环境变量名（`api_key_env`，如 `DEEPSEEK_API_KEY`）保存到用户配置目录，**原始密钥绝不落盘**。
6. 若只想先体验流程，可点击向导顶部的 **先用离线预览（Dry-Run）**。

> **独立单机模式说明**：如果本机未安装或未启动 `:4771` `axon-rs` 算力池，界面会友好显示为 **独立单机模式（可选接入 Axon 算力池）**，不会报错或弹出连接失败警告；普通对话、文件读写与工具审批均可独立正常使用。

> **反馈问题与脱敏诊断**：遇到问题时，打开左下角 **设置 → 复制诊断信息（已脱敏）**，自动脱敏 API Key、Bearer Token、私网 IP 与用户目录用户名后，可直接粘贴到 GitHub Issue。

### 独立终端 (`soma-tui.exe`) 首次运行

解压并运行 `soma-tui.exe --embedded` 后，若未检测到模型环境变量或配置文件，启动画面会自动展示中英双语首次使用引导；随时输入 `/setup` 可重新查看 30 秒连接模型指引，输入 `/doctor` 可查看运行诊断。

## 3. 跑通首个对话与工具审批任务

1. 点击左侧导航 **工作区**（或右侧边栏 **文件与工作区**），将根目录指向一个测试文件夹。
2. 在输入框发送一个会修改文件的任务，例如：
   > 在当前工作区创建 `hello.txt`，写入 `hello from axon soma`
3. Axon Soma 对所有写文件（`write_file`）和运行命令（`run_command`）默认开启 **审批门禁**：
   - 界面会弹出琥珀色 **Approval Card**，并展示完整 Unified Diff 预览。
   - 核对变更后点击 **确认并应用**（或点击 **取消** 拒绝）。
4. 左下角 **设置 → 打开原生终端**：热切换到独立的 `soma-tui.exe` 窗口，与桌面端实时同步同一会话。

## 4. 运行目录与常用环境变量

默认数据目录（桌面安装版不会向 `Program Files` 写入任何文件）：

```text
%LOCALAPPDATA%\dev.axon.soma\soma
```

可选环境变量（均为可选，按需设置后启动）：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `SOMA_PORT` | `4780`（被占用时自动回退随机端口） | 本地回环服务端口 |
| `SOMA_DATA_DIR` | `%LOCALAPPDATA%\dev.axon.soma\soma` | 会话、记忆与审计日志目录 |
| `SOMA_WORKSPACE` | 用户主目录 | 默认工作区根目录 |
| `SOMA_BRIDGE_URL` | 未设置（内嵌模式） | 附着到已有的回环 `soma-core`（如 `http://127.0.0.1:4780`） |
| `SOMA_ENGINE_URL` | `http://127.0.0.1:4771` | 可选的本地 `axon-rs` 算力池地址 |
| `SOMA_NO_ENGINE` | `0` | 设为 `1` 可禁用 `4771` 算力池探测 |
