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
- `mcp.stdio.v1`：声明式进程外 MCP stdio 服务（命令禁止包含 shell 元字符，密钥仅声明环境变量名 `env_keys`，永不落盘明文）。
- `presets.routing.v1`：建议性路由与成本档位提示（不可覆盖用户设置或免费池约束）。
- `ui.theme.v1`：保留给声明式主题扩展。

## 永久禁止的安全破坏能力

扩展请求以下任一能力时会被直接隔离为 `incompatible`：

- `bypass.approval`
- `bypass.l0`
- `override.provenance`
- `kernel.unsafe`

## HTTP 管理接口

- `GET /v1/extensions` — 查看契约版本、支持能力及所有已加载扩展。
- `POST /v1/extensions/install` — 安装清单 JSON（不兼容清单会安全隔离保存并返回诊断）。
- `POST /v1/extensions/reload` — 从磁盘重新扫描并隔离加载（保留健康扩展原有 `scope_id`）。
- `POST /v1/extensions/{id}/toggle` — 启用或停用扩展（启用分配新 `ExtensionScope`，停用立即回收作用域）。
- `DELETE /v1/extensions/{id}` — 卸载扩展、回收作用域并删除目录。

## 清单示例 (`soma-extension.json`)

```json
{
  "manifest_version": 1,
  "id": "rust-review-helper",
  "name": "Rust 审阅助手",
  "version": "1.0.0",
  "description": "提供克制、可回归的 Rust 代码审阅指引。",
  "required_capabilities": ["skills.v1"],
  "skills": [
    {
      "id": "minimal-diff",
      "title": "最小改动与回归意识",
      "prompt_fragment": "优先给出最小修复差异，并补充一条针对根因的回归测试。",
      "trigger_hint": "审阅或修复 Rust 代码"
    }
  ]
}
```
