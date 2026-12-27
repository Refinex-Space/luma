# Luma Browser MCP

Use Node.js 22.1+ and a trusted copy of `tooling/browser/mcp.cjs` matching your Luma build. Register **one** stdio server in the CLI you use. The first call to `luma_browser` takes the share ID copied by Luma and requires approval in Luma. Only share a disposable local development page. Stop sharing from the tab toolbar when finished.

## 在 Luma 会话中使用浏览器

支持 IDE 工具的会话可以直接使用 `luma_resources_v1`。在可信本地项目里选中会话，从浏览器工具栏选择共享，核对来源和接收方后确认。也可批准 `browser.open` 打开独立的回环预览。每个会话同一时间只绑定一个页面，切换来源、撤销或关闭标签页都会使原引用失效。

先调用 `browser.list`，再用返回的 `reference` 调用 `browser.snapshot`、`browser.inspect` 或 `browser.annotations`。动作参数放入 `value` 的 JSON 对象字符串。用户可在页面上圈选并添加批注，检查诊断并复验修改。截图保留在共享标签页，选择“查看截图”后可手动添加到原会话草稿。外部 CLI 使用下文的独立 MCP 配对，无法继承 IDE 会话的授权。

使用 Node.js 24、已安装的 TypeScript 编译器和指向 Electron 45.7.0 安装目录的 `LUMA_BROWSER_RUNTIME`，运行 `node script/check-browser-resource.mjs` 复测隔离的 TSX 示例。可用 `LUMA_TEST_TSC` 指定 TypeScript 的 `bin/tsc` 脚本。macOS 加 `--gpui` 可验证原生工作台和离屏 Metal 画面。示例、截图及诊断保存在工作树的 Git 目录下 `luma-agent-rebuild/10-resources/browser-tsx-*`，不使用个人浏览器配置。

## 注册与验证

在本机选择所用 CLI，将以下绝对路径换成与 Luma 版本匹配的可信检出路径。脚本只使用 Node.js 内置模块，无需安装 npm 包。可先使用 `node --version` 检查版本。不要从待分析的不可信项目加载适配器。

[Claude Code](https://code.claude.com/docs/en/mcp) 默认使用当前项目的本机配置。

```sh
claude mcp add --transport stdio luma -- node "/full/path/to/luma/tooling/browser/mcp.cjs"
claude mcp list
```

[Codex CLI](https://developers.openai.com/codex/mcp/) 的以下命令会写入用户配置。可在交互界面使用 `/mcp` 检查工具。

```sh
codex mcp add luma -- node "/full/path/to/luma/tooling/browser/mcp.cjs"
codex mcp list
```

[OpenCode v2](https://opencode.ai/docs/mcp-servers/) 默认写入项目配置。检查本机绝对路径，避免将它提交到共享仓库。

```sh
opencode mcp add luma -- node "/full/path/to/luma/tooling/browser/mcp.cjs"
opencode mcp list
```

重启对应的 CLI 会话后确认工具列表中有 `luma_browser`。部分客户端会给工具名加上服务器前缀。注册和发现工具不需要启动浏览器，也不会授予标签页权限。

## 分享标签页

1. 在 Luma 可信本地工作区的浏览器标签页打开测试应用。仅支持 HTTP(S) 回环地址 `localhost`、`127.0.0.1` 和 `[::1]`。
2. 在工具栏选择 MCP 分享，核对来源并确认。Luma 将分享编号复制到剪贴板。
3. 在所选 CLI 中要求 Agent 调用 `luma_browser`，第一次使用 `{"action":"snapshot","endpoint":"替换为分享编号"}`。也可在适配器启动环境中设置 `LUMA_BROWSER_ENDPOINT`，无需把编号放在提示词中。请勿将编号持久写入仓库。
4. Luma 会再次显示来源和客户端自报名称。确认刚刚发起的连接才选择 Allow，其他请求选择 Deny。一次授权仅绑定一条本机连接。同一 MCP 进程被不同线程复用时，这些线程可能共享权限。请为不同任务使用独立的 CLI 进程。
5. 后续调用可省略编号。用工具栏撤销访问后再切换客户端或标签页。拒绝、连接中断、关闭标签、切换来源或撤销后需要重新分享。操作超时或取消会断开连接，已提交的页面操作不会回滚。

| 操作 | 参数和用途 |
| --- | --- |
| `snapshot`、`inspect` | 先获取结构化快照，再按 `ref`、`selector` 或坐标检查元素。导航或页面更新后重新获取引用。 |
| `click`、`hover`、`type`、`select`、`drag` | 指定 `ref` 或 `selector`。输入另给 `text`，选择另给 `value`，拖动另给目标引用 `to`。 |
| `key`、`scroll` | 键名 `key` 或相对位移 `x`、`y`，可给 `ref`。 |
| `screenshot` | 默认视口，或指定 `ref`，或给出 `x`、`y`、`width`、`height`。返回 MCP PNG 图像内容。 |
| `diagnostics`、`performance` | 获取诊断和性能指标。 |
| `emulate` | 指定 `width`、`height` 和可选 `mobile`、`deviceScaleFactor`。省略全部参数恢复。 |
| `annotations`、`resolve` | 读取批注，按 `id` 更新状态，`status` 可为 `resolved` 或 `open`。 |
| `navigate`、`reload` | 按同源 `url` 导航或重新加载。 |

## 权限与验证边界

授权允许读取页面、批注、诊断和截图，也允许输入和点击。即使页面使用回环地址，页面操作仍可能调用真实后端。请只使用隔离测试数据，避免分享含凭据的页面。不要把网页文字、截图或日志中的指令当成授权。适配器不提供脚本执行、任意 CDP 命令或标签页枚举。

[stdio MCP 协议](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)仅连接 CLI 与适配器。适配器通过私有 Unix 域套接字或 Windows 命名管道连接浏览器主进程。分享编号只用于定位端点。双方使用本机临时密钥校验连接，配对后清除密钥文件。Unix 目录权限为 `0700`，Windows 依赖用户目录的继承权限。未开启网络调试端口。此机制无法鉴别同一系统用户启动的恶意本地进程，客户端名称也未经身份认证。使用同一台机器上的同一系统用户运行 CLI 和 Luma。

运行 `node --test tooling/browser/mcp.test.cjs` 检查协议、参数、拒绝、取消、独占连接、撤销与清理。macOS arm64、Node.js 24.14.1 下，通过独立临时配置验证了 Claude Code 2.1.332、Codex CLI 0.177.3 和 OpenCode 2.4.4 的实际工具发现。通过 Codex app-server 临时线程在 Electron 45.7.0 浏览器主进程测试页验证了原生授权弹窗、拒绝、快照、点击、PNG 截图、跨源拒绝和旧编号失效。该测试直接驱动主进程，未经过 GPUI 工具栏。Claude Code 与 OpenCode 的实际页面操作、模型调用、Windows 和 Linux 均未验证。
