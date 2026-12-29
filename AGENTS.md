# Axon Soma 开发与算力池协同规则

## 1. 使用 Axon 免费池协同开发（接入 `axon` MCP 时）
1. 开工先调用 `axon_status` 检查 `:4771` 可用槽位；有空闲 `free_pool` 槽位时，优先派工而非主会话全量手撸，由 Axon 派出的子任务严禁递归派工。
2. 多文件排查、架构/红队复核走 `axon_dispatch(role="readonly", maxCostTier="free_pool", async=true)`，空回执不算通过。
3. 可拆分的独立文件改动走 `axon_dispatch(role="writer", isolation="worktree", maxCostTier="free_pool")`，`workspaceKey` 指向**当前 Git 工作树根目录**（多会话并行时各自指向自己的 worktree），严格限定独占 `ownedFiles`；主会话审阅真实 diff 并跑测试后再用 `axon_apply_worktree` 合入。
4. 严禁发送凭据/密钥；未经用户同意不得提升 `maxCostTier` 至付费档位；若 `:4771` 不可达或无空闲槽位则说明原因后回退主会话。

## 2. 仓库硬约束
- 全仓保持 `#![forbid(unsafe_code)]`，`apps/soma-desktop/ui/` 保持零 `innerHTML`、零 CDN。
- 改动完成后本地验证：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`、`cargo test --workspace --locked --offline`。

## 3. 隔离编译目录回收（防爆盘）
- 本机已启用全局 `sccache`；验证脚本使用独立 `CARGO_TARGET_DIR`（如 `.local/runs/<run>/cargo-target-<round>`）时，须用 `try { ... } finally { if (Test-Path $env:CARGO_TARGET_DIR) { Remove-Item -LiteralPath $env:CARGO_TARGET_DIR -Recurse -Force } }` 在本轮结束即删，且覆写临时快照文件后须刷新 mtime。
- 兜底回收命令：`python -I -B -X utf8 scripts/reclaim_local_targets.py --apply`（默认 10 分钟空闲 + 20 GiB LRU 上限 + 100 GiB 剩余空间底线，进程感知不删在跑目录；系统定时任务 `Axon-Soma-Target-GC` 每 10 分钟自动执行）。
