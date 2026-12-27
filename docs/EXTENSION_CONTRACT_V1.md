# Axon Soma Extension Contract v1

> 目标：从架构上根治“内核一更新，插件纷纷爆红”的碎裂问题。

## 五条硬规矩

1. **窄协议与零内链**：插件永不链接 Rust 内部库，只通过纯数据清单（`soma-extension.json`）、进程外标准协议（MCP stdio JSON-RPC / `axon-ops-adapter`）与本地桥 HTTP/SSE（`/v1/*`）接入。
2. **只增不改（Additive-Only Schema）**：`manifest_version: 1` 发布后只允许增加带默认值的可选字段，严禁删除或修改既有字段语义；反序列化**禁止使用** `deny_unknown_fields`，未知字段一律忽略。
3. **能力协商替代版本锁死**：扩展声明 `required_capabilities`（如 `skills.v1`），而不是锁定 `soma` 内部小版本号。只要运行时继续支持对应能力，旧扩展可持续运行。
4. **单点故障隔离**：任一扩展 JSON 损坏、版本不兼容、请求不支持或危险能力时，仅将该扩展标记为 `degraded` 或 `incompatible` 并给出诊断说明，绝不拖垮主程序或其它健康扩展。
5. **契约黄金样本棘轮**：`crates/soma-core/fixtures/extensions/` 中的历史样本由 `cargo test` 永久回归守护，防止未来重构破坏旧扩展兼容性。

## 受支持的 v1 能力

- `skills.v1`：声明式提示词片段，统一以 `SegmentKind::Developer` + `TrustTier::Tool` 注入（按 `(ext_id, skill_id)` 确定性排序以保持 KV-Cache 前缀稳定，绝不冒充 `System` 或 `User`）。
  - **静态校验与 HarnessTax 提示词体积门禁**（`validate_skill_package` / `lint_skills_directory` / `lint_workspace_skills` / `lint_extension_manifest_v1`）：
    - 校验 `SKILL.md` YAML frontmatter 存在且包含非空 `name` 与 `description`。
    - 检测跨包 / 跨目录重名冲突（`duplicate_skill_name`）、路径穿越与符号链接逃逸（`path_traversal`）。
    - 执行提示词体积门禁（默认：单 Skill 描述 `> 512 B` 告警、正文 `> 16 KiB` 告警、`> 64 KiB` 报错；目录合计正文 `> 64 KiB` 告警），防止第三方 Skill 悄悄膨胀系统提示词拉高 HarnessTax。
- `mcp.stdio.v1`：进程外 MCP stdio JSON-RPC 2.0 运行时（纯 Rust 零新依赖实现）：
  - 启动前 `env_clear()`，仅保留最小系统基础变量（Windows：`PATH`/`SYSTEMROOT`/`COMSPEC`/`TEMP`/`TMP`/`PATHEXT`；非 Windows：`PATH`/`HOME`/`TMPDIR`/`LANG`），并仅透传 `env_keys` 中明确声明且不含敏感保留前缀（`AXON_`、`SOMA_INTERNAL_`、`AWS_SECRET_`、`AWS_SESSION_`、`LD_`、`DYLD_` 等）与敏感密钥名的变量。
  - 禁止空命令、shell 元字符（`| & ; \` $ > < \r \n`）、重复 server 名及参数中的 NUL 字节。
  - 外部工具统一命名空间化为 `ext.<ext_id>.<server_name>.<tool_name>`，严禁覆盖内置工具名（`list_files`/`read_file`/`search_text`/`write_file`/`run_command`）。
  - 权限判定：仅当 server 声明 `read_only_hint: true` **且**工具未声明 `destructiveHint: true` 或 `readOnlyHint: false` 时允许映射为 `ReadOnly`；其余一律强制映射为 `Mutating`，进入 `PendingToolApproval` 等待用户显式确认后才发送 `tools/call`。
  - 默认请求超时 `15_000 ms`（`initialize` 握手默认超时 `10_000 ms`，可通过 `mcp_servers[].timeout_ms` 按 server 配置，范围 `100..=120_000 ms`）；握手时校验协商的 `protocolVersion`（支持 `2024-11-05`、`2025-03-26`），不匹配或缺失立即终止进程并输出诊断。
  - **崩溃退避与僵尸回收**：`McpRuntime` 维护按扩展计数的崩溃指数退避与熔断上限（默认 `max_restarts: 3`、`base_backoff_ms: 500`、`max_backoff_ms: 30_000`、`reset_window_ms: 60_000`）；`reap_dead_processes()` 与调用前 `try_wait()` 主动回收已意外退出的子进程句柄，防止僵尸进程泄漏。
  - 输出执行 L0 密钥脱敏，超过 `4 KiB` 自动卸载到 `ResultStore`。
  - 任一子进程启动失败、握手超时、运行中崩溃或返回非法 JSON-RPC 帧时，仅将该扩展隔离为 `degraded` 并硬杀整棵进程树（Windows：`taskkill /PID <pid> /T /F` + `kill()`/`wait()`）。
  - 每个子进程绑定 `ExtensionScope.scope_id`：停用、卸载、`reload()` 清单变更或 `SessionBridge` 析构时立即彻底回收。
- `mcp.http.v1`：远程 Streamable HTTP/SSE MCP 客户端（纯 Rust 零新依赖实现）：
  - `Mcp-Session-Id` 失效（HTTP `404` / `410`）时自动清空旧会话并执行**最多一次** `initialize` 重握手后重试原 RPC，避免无限循环。
  - 对 HTTP `429` / `502` / `503` 执行有限指数退避重试（默认最多 `3` 次、`200 ms..=2_000 ms`，尊重整数秒 `Retry-After` 响应头，且不突破总超时预算）；非重试类 `4xx`（如 `401`/`403`）直接快速失败。
  - 使用 `SseDecoder::with_max_frame_bytes` 强制执行单帧 SSE 大小硬上限（默认 `256 KiB`），防范恶意或异常长帧耗尽内存。
  - 所有 `Debug` 输出、诊断文本与错误体均对 `Authorization` / `Proxy-Authorization` / `X-API-Key` / `Cookie` / `Set-Cookie` 及 `Bearer` / `Basic` 凭据与原始 `auth_env` 值执行脱敏（`[REDACTED]`）。
- `hooks.v1`：确定性生命周期子进程钩子（`pre_tool_use` / `post_tool_use` / `stop`）：
  - `stdin` 异步写入、`stdout`/`stderr` 带硬上限与停止标志的后台线程读取（默认 `64 KiB` / 流），结合 `try_wait` 轮询超时硬截断与进程树清理，确保挂起钩子或其孙进程不会阻塞主循环。
  - 明确区分三类结果（`HookOutcomeKind`）：`Allow`、`PolicyBlock`（退出码 `2` 或 JSON `decision: "deny" | "block"`，`ok: true`，不标为扩展降级）与 `RuntimeError`（命令非法、启动失败、超时、非预期非零退出、信号终止、畸形 JSON 控制输出；`ok: false` 并记入 `degraded_extensions`）。
  - 畸形 JSON 对象输出（如以 `{` 开头但解析失败或含非法 `decision` 值）显式归类为 `RuntimeError(MalformedOutput)`，严禁静默吞错。
- `hooks.v2`（向后兼容 `hooks.v1`）：完整生命周期与受控输入/上下文增强：
  - 新增 5 个生命周期事件：`session_start`、`user_prompt_submit`、`pre_compact`、`subagent_stop`、`notification`。
  - 支持阻塞判定（exit `2` 或 JSON `decision: "deny" | "block"`）与 `fail_closed` 的事件：`pre_tool_use`、`user_prompt_submit`、`pre_compact`。
  - 可选 `additional_context`（字符串，经 L0 密钥脱敏并按 UTF-8 字符边界硬截断至单条 `<= 4 KiB`）：严格以 `TrustTier::Tool`、`cacheable = false` 注入**动态后缀**，绝不污染稳定前缀破坏 KV-Cache，绝不提权至 `TrustTier::User`。
  - `pre_tool_use` 可选 `updated_arguments`（JSON 对象）：支持顺序钩子链式透传，且改写后的参数**强制再次通过完整策略门禁（`evaluate_with_mode` + 显式拒绝规则 + `owned_files` 边界）与 `precheck_tool_arguments`（路径穿越 Containment + OS 沙箱 Fail-Closed）**，严禁借改参绕过任何安全策略。
- `presets.routing.v1`：建议性路由与成本档位提示（`ExtensionsOverview.active_routing_hints`，`advisory_only: true`）；成本档位强制收敛为 `free_pool`，永不覆盖用户 `/v1/gateway` 配置或自动升级付费档位。
- `ui.theme.v1`：白名单 CSS 主题变量（`theme_tokens`）：
  - 仅允许键：`--accent`、`--accent-soft`、`--accent-ink`、`--bg-canvas`、`--bg-rail`、`--bg-surface`、`--bg-user-bubble`。
  - 仅允许安全颜色字面量（`#hex`、`rgb()`、`rgba()`、`hsl()`、`hsla()`、`light-dark()`），严禁 `url(`、`expression(`、`@import`、`var(`、`;`、`{`、`}`、注释及引号等。
  - 违规 Token 仅将该扩展隔离为 `degraded`。
  - 仅在 Studio 桌面模式动态生效，停用/卸载或切入 Geek TUI 时立刻 `removeProperty` 还原默认主题。

## 永久禁止的安全破坏能力

扩展请求以下任一能力时会被直接隔离为 `incompatible`：

- `bypass.approval`
- `bypass.l0`
- `override.provenance`
- `kernel.unsafe`

## HTTP 管理接口

- `GET /v1/extensions` — 查看契约版本、支持能力、已加载扩展（含 MCP 运行态、工具数与诊断）、`active_routing_hints` 与 `active_theme_tokens`。
- `POST /v1/extensions/install` — 安装清单 JSON（不兼容/违规清单会安全隔离保存并返回诊断；健康 MCP 扩展即时握手启动）。
- `POST /v1/extensions/reload` — 从磁盘重新扫描并隔离加载（保留未变更健康扩展原有 `scope_id`，变更清单则重建作用域并重启 MCP 进程）。
- `POST /v1/extensions/{id}/toggle` — 启用或停用扩展（启用分配新 `ExtensionScope` 并启动 MCP，停用立即终止进程树并回收工具与主题）。
- `POST /v1/extensions/{id}/restart` — 仅重启单个已降级或运行中扩展的 MCP 子进程并刷新其导出工具目录。
- `DELETE /v1/extensions/{id}` — 先终止 MCP 子进程释放目录句柄，再回收作用域并删除扩展目录。
- `GET /v1/tools` — 同时返回内置工具与活跃 MCP 扩展导出工具（附加 `tool_sources` 溯源描述）。

## 清单示例 (`soma-extension.json`)

```json
{
  "manifest_version": 1,
  "id": "rust-review-helper",
  "name": "Rust 审阅助手",
  "version": "1.0.0",
  "description": "提供克制、可回归的 Rust 代码审阅指引。",
  "required_capabilities": ["skills.v1", "ui.theme.v1"],
  "skills": [
    {
      "id": "minimal-diff",
      "title": "最小改动与回归意识",
      "prompt_fragment": "优先给出最小修复差异，并补充一条针对根因的回归测试。",
      "trigger_hint": "审阅或修复 Rust 代码"
    }
  ],
  "theme_tokens": {
    "--accent": "#d97706"
  }
}
```

## Contract v1.1 增量能力：`ui.slots.v1`

> 纯数据、声明式、零任意 HTML/JS 注入的桌面 UI 扩展槽位（Additive-Only，向后兼容全部 Contract v1 清单）。

- **能力标识**：`ui.slots.v1`（已加入 `SUPPORTED_EXTENSION_CAPABILITIES`）。
- **挂载目标**（`UiSlotTarget`）：
  - `composer.action` → `#composer-ext-slots`：点击将 `composer_template` 或 `slash_command` 插入 `#studio-input` 并聚焦。
  - `companion.card` → `#companion-ext-slots`：只读卡片，展示标题、可选徽标、描述与最多 `8` 行键值信息（`items`）。
  - `settings.section` → `#settings-ext-slots`：声明式设置表单，支持 `text` / `toggle` / `select` 三种控件，前端按 `localStorage["soma.ext.settings.<ext_id>"]` 持久化。
- **数量与字节上限**：
  - 单扩展 `ui_slots <= 12`、`items <= 8`、`fields <= 16`。
  - `title` / `badge` / `label` / `options[]` `<= 120 B`；`description` / `value` / `default_value` `<= 320 B`；`composer_template <= 1024 B`。
- **校验与单点隔离**：
  - 禁止空/重复/保留 ID（`core`、`system`、`soma`、`internal`、`..`），仅允许 ASCII `[a-z0-9-_]`（`<= 64 B`）。
  - `slash_command` 须匹配 `/[a-z0-9-_]+`；`select` 字段 `options` 不得为空；设置字段 `key` 在单槽内唯一。
  - 拒绝 NUL 字节及 XSS/脚本注入片段（`<script`、`</script`、`javascript:`、`vbscript:`、`data:text/html`、`onerror=`、`onload=`、`onclick=`、`<iframe`、`<svg`）。违规清单仅隔离为 `degraded`。
- **投影与幂等刷新**：
  - `ExtensionRecordView.ui_slots_count` 返回清单声明槽位数。
  - `ExtensionsOverview.slot_epoch` 在 `reload` / `install` / `toggle` / `remove` / `mark_runtime_degraded` 时单调递增。
  - `ExtensionsOverview.active_ui_slots` 仅包含健康且已启用的扩展槽位，按 `(slot.order, extension_id, slot.id)` 确定性排序。
  - 桌面端 `extension_slots.js` 仅使用纯 DOM API 渲染（零 `innerHTML`、零外部 CDN），并按 `slot_epoch` 幂等跳过重复重绘。
