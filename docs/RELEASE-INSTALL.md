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

## 2. 首次启动与填写模型 API Key

1. 启动 **Axon Soma** 桌面应用（基于 WebView2；若系统缺失 WebView2，安装器会自动拉取引导程序）。
2. 点击输入框右下角的 **连接模型**（或左下角 **设置 → 模型连接**）。
3. 选择预设并填写参数：
   - **OpenAI 兼容**：接口地址如 `https://api.openai.com`（或任意兼容 OpenAI Chat Completions 的网关）
   - **Anthropic**：接口地址 `https://api.anthropic.com`
   - **本地 Ollama**：接口地址 `http://127.0.0.1:11434`（无需 API Key）
4. 填写默认模型名与 API Key，点击 **保存并启用**。

> **密钥安全说明**：在界面里填写的 API Key **仅保存在当前进程内存中**，关闭应用即清空，绝不写入磁盘。若需持久化免重复输入，可在工作区 `.soma/config.json` 中使用 `api_key_env` 指向环境变量名。

## 3. 跑通首个对话与工具审批任务

1. 点击左侧导航 **工作区**（或右侧边栏 **文件与工作区**），将根目录指向一个测试文件夹。
2. 在输入框发送一个会修改文件的任务，例如：
   > 在当前工作区创建 `hello.txt`，写入 `hello from axon soma`
3. Axon Soma 对所有写文件（`write_file`）和运行命令（`run_command`）默认开启 **审批门禁**：
   - 界面会弹出琥珀色 **Approval Card**，并展示完整 Unified Diff 预览。
   - 核对变更后点击 **Approve & Execute**（或点击 **Reject** 拒绝）。
4. 可选的双界面体验：
   - `Ctrl+Shift+T`：在 **Studio ↔ Geek TUI** 视图之间切换。
   - 左下角 **设置 → 打开原生终端**：热切换到独立的 `soma-tui.exe` 窗口，与桌面端实时同步同一会话。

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
