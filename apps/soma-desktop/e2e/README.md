# Axon Soma Desktop E2E 冒烟测试

零打包器、零前端依赖的 Playwright 真实浏览器端到端冒烟套件，直接拉起编译好的 `soma-desktop`（临时 `--data-dir` + `--no-launch --no-engine --port 0`），驱动 Chromium 验证以下 5 项核心流程：

1. 首屏加载：零 `pageerror`、零 `console.error`，`#welcome-hero`、`#studio-input` 与默认会话可见；
2. 左侧导航切换：覆盖「工作区 / 代码评审 / 算力任务 / 记忆 / 控制台 / 对话」视图切换（兼容旧版无 `#nav-control` / `#nav-chat` 布局）；
3. 右侧辅助栏：展开/收起「浏览器 / 插件 / 等待中」，在预览地址栏尝试同源与合法跨端口 loopback 地址（兼容旧版 `#right-drawer` 布局）；
4. 主题与模式切换：切换浅色/深色主题与 Studio / Geek TUI 模式无报错；
5. 多会话与离线预览落盘：快速创建并切换 2 个会话、输入消息触发 Dry-Run 预览渲染、校验接口记录与磁盘落盘，关闭浏览器后服务干净退出（exit code 0）。

## 运行方式

从仓库根目录运行：

```powershell
cargo build -p soma-desktop --bin soma-desktop --locked --offline
node apps/soma-desktop/e2e/smoke.mjs
```

## 可选环境变量

- `SOMA_DESKTOP_BIN`：指定 `soma-desktop` 可执行文件路径（默认自动查找 `target/debug`、`target/release`，缺失时自动构建）。
- `PLAYWRIGHT_MODULE`：指定 `playwright` 或 `playwright-core` 模块路径（当未在全局 `NODE_PATH` 中安装时）。
- `CHROMIUM_PATH`：指定 Chromium 可执行文件路径（默认自动探测 Playwright 缓存目录 `%LOCALAPPDATA%\ms-playwright\chromium-*\chrome-win64\chrome.exe`）。

## 说明

- 脚本自动在 `127.0.0.1:0` 起一个极简本地静态 HTTP 服务，用于验证右侧预览浏览器的合法跨端口 loopback 地址加载，避免外网依赖。
- 启动 `soma-desktop` 时会自动剥离常见 LLM API Key/Token 环境变量，并在第 5 项前确保切换为离线 Dry-Run 预览，绝不意外消耗真实模型额度。
- 若本机缺少 Playwright 或 Chromium 二进制，脚本会明确打印诊断信息并以非零状态码退出，不会跳过或伪造通过。
- 测试完全兼容 `GET /` 下发的 `SameSite=Strict` 同源 Cookie 鉴权方案。

## 性能与断线重连基准套件（Wave 1 · W1-E）

```powershell
# 1) 长会话滚动帧率与 DOM 规模基准（支持 --turns N，默认 120）
node apps/soma-desktop/e2e/bench_long_session.mjs --turns 120

# 2) 右侧栏拖拽分隔条流畅度基准
node apps/soma-desktop/e2e/bench_rightbar_drag.mjs

# 3) 活跃流中途断线与 Last-Event-ID 游标续传基准（--strict 时丢帧/重复返回非零退出码）
node apps/soma-desktop/e2e/bench_stream_reconnect.mjs --strict
```

