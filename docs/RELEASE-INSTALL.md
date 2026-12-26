# Axon Soma 安装与 5 分钟上手指南

官网：https://axonsoma.com · 问题反馈：https://github.com/DongLiKVK/axon-soma/issues

本指南面向首次安装 **Axon Soma** 统一 CLI (`soma`)、Windows 桌面端或独立终端 (`soma-tui`) 的外部开发者。

## 1. 一键安装 CLI（免管理员权限，强制 SHA-256 校验）

**Windows（PowerShell）：**

```powershell
irm https://github.com/DongLiKVK/axon-soma/releases/latest/download/install.ps1 | iex
```

**macOS / Linux：**

```bash
curl -fsSL https://github.com/DongLiKVK/axon-soma/releases/latest/download/install.sh | bash
```

支持的可选环境变量：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `SOMA_VERSION` | `latest` | 指定发布标签（例如 `v0.1.0`） |
| `SOMA_MIRROR_URL` | GitHub Releases 下载地址 | 切换自定义镜像源或内网文件服务器 |
| `SOMA_INSTALL_DIR` | Windows: `%LOCALAPPDATA%\AxonSoma\bin`；Unix: `~/.local/bin` | 自定义安装目录 |

脚本会先下载 `SHA256SUMS.txt`，强制校验压缩包 SHA-256 哈希；校验失败会立即中止并清理临时文件。安装完成后会自动运行 `soma version` 确认可用。

## 2. 全平台手动下载产物与校验

从 GitHub Releases 下载对应产物与 `SHA256SUMS.txt`：

| 产物 | 适用场景 |
| --- | --- |
| `Axon Soma_<version>_x64-setup.exe` | **推荐（Windows 桌面）**。NSIS 当前用户安装器，免管理员权限 |
| `Axon Soma_<version>_x64_en-US.msi` | 企业/统一部署用 Windows MSI 安装包 |
| `axon-soma-cli-<version>-x86_64-pc-windows-msvc.zip` | Windows CLI 全家桶（`soma.exe`, `soma-core.exe`, `soma-tui.exe`） |
| `axon-soma-cli-<version>-x86_64-unknown-linux-gnu.tar.gz` | Linux `x86_64` CLI 全家桶（`soma`, `soma-core`, `soma-tui`） |
| `axon-soma-cli-<version>-aarch64-apple-darwin.tar.gz` | macOS Apple Silicon CLI 全家桶 |
| `axon-soma-cli-<version>-x86_64-apple-darwin.tar.gz` | macOS Intel CLI 全家桶 |
| `axon-soma-tui-<version>-x86_64-pc-windows-msvc.zip` | 向后兼容的独立 `soma-tui.exe` 压缩包 |

校验示例（PowerShell）：

```powershell
Get-FileHash ".\axon-soma-cli-<version>-x86_64-pc-windows-msvc.zip" -Algorithm SHA256
Get-Content ".\SHA256SUMS.txt"
```

> **关于未签名测试包（Unsigned Pre-release）**：当发布说明标注「未签名测试包」时，表示流水线未配置 Windows Authenticode 证书。首次运行安装器可能触发 SmartScreen 提示「未知发布者」；确认哈希与 `SHA256SUMS.txt` 一致后，点击「更多信息 → 仍要运行」。

## 3. 统一 `soma` 命令与从 Claude Code 一键迁移

```bash
soma                                      # 启动原生嵌入式 TUI（支持 -c / -r [id] / --workspace）
soma -p "检查当前仓库结构"                 # 非交互 Headless 模式（支持管道 stdin 与全部 CI 参数）
git diff | soma -p "review"               # 管道评审
soma doctor                               # 检查沙箱等级、网关、模型档位、LSP、:4771 与技能/MCP
soma doctor --json                        # 输出机器可读 JSON 诊断
soma migrate --from-claude                # 默认只读预览迁移报告（绝不修改 .claude/，绝不落盘明文密钥）
soma migrate --from-claude --apply        # 安全写入 .soma/config.json、permissions.json、commands/、skills/ 与 MCP 清单
soma daemon                               # 启动本地 :4780 会话桥（别名：soma serve）
soma desktop                              # 启动同目录 soma-desktop 桌面端（若已安装）
soma version                              # 打印统一版本、协议版本与 LicenseRef-MITNC-1.1
```

## 4. 首次启动与「30 秒连接模型」向导

1. 启动 **Axon Soma** 桌面应用（基于 WebView2；若系统缺失 WebView2，安装器会自动拉取引导程序）或运行 `soma`。
2. 未配置任何模型 API Key 时，直接发送首条消息会自动弹出 **30 秒连接模型** 向导（也可随时在输入框右下角点击 **连接模型**，或在 TUI 内输入 `/setup`）。
3. 选择主流预设（OpenAI / Anthropic / DeepSeek / Gemini / 本地 Ollama / 自定义兼容端点）。
4. 选择保存方式：
   - **仅内存模式（默认）**：API Key 仅留在当前进程内存中，关闭即清空。
   - **本地安全保存**：仅保存端点、模型与环境变量名（`api_key_env`），**原始密钥绝不落盘**。

> **独立单机模式说明**：如果本机未安装或未启动 `:4771` `axon-rs` 算力池，界面和 `soma doctor` 会友好显示为 `standalone_mode`（独立单机模式），不会报错；普通对话、文件读写与工具审批均可独立正常使用。

> **渐进式工具加载**：默认启用 `tool_loading_mode = "progressive"`，首轮仅发送 8 个核心工作区工具和 `load_tools`，其余 LSP、git、Plan、子代理、后台进程及 MCP 工具按需加载，显著降低首轮 Prompt 体积并保持 KV-Cache 前缀稳定。可在 `.soma/config.json` 或环境变量 `SOMA_TOOL_LOADING_MODE=full` 切换。

## 5. 跑通首个对话与工具审批任务

1. 将工作区指向测试文件夹（例如 `soma --workspace ./demo`）。
2. 发送一个会修改文件的任务：
   > 在当前工作区创建 `hello.txt`，写入 `hello from axon soma`
3. Axon Soma 对所有写操作与命令执行默认开启 **审批门禁**，展示完整 Unified Diff 预览后再决定确认或拒绝。

## 6. 常用环境变量

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `SOMA_PORT` | `4780` | 本地回环服务端口 |
| `SOMA_DATA_DIR` | `%LOCALAPPDATA%\dev.axon.soma\soma`（桌面端）/ `.soma`（CLI） | 会话、记忆与审计日志目录 |
| `SOMA_WORKSPACE` | 当前目录或用户主目录 | 默认工作区根目录 |
| `SOMA_TOOL_LOADING_MODE` | `progressive` | 工具 Schema 加载策略：`progressive` 或 `full` |
| `SOMA_BRIDGE_URL` | 未设置（内嵌模式） | 附着到已有的回环 `soma-core`（如 `http://127.0.0.1:4780`） |
| `SOMA_ENGINE_URL` | `http://127.0.0.1:4771` | 可选的本地 `axon-rs` 算力池地址 |
| `SOMA_NO_ENGINE` | `0` | 设为 `1` 可禁用 `4771` 算力池探测 |
