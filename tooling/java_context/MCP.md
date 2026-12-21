# Luma Java Context MCP

在 Luma 中打开已信任、未共享的本地 Java 工程。等待 JDT LS 导入。需要依赖链时先在 Luma 同步 Maven，需要 Bean 和配置时启用 Spring Tools。客户端只访问当前工作树的语义结果。适配器使用 Node.js 内置模块，无需安装 npm 包。

## 注册本地工具

使用 Node.js 22 或更新版本和与 Luma 构建匹配的可信检出。将命令里的路径改成可信适配器的绝对路径。不要从待分析工程运行来历不明的脚本。只执行所用客户端对应的命令。以下注册命令会修改该客户端的 MCP 配置。

[Codex CLI](https://developers.openai.com/codex/mcp/) 可用 `/mcp` 检查工具发现。

```sh
codex mcp add luma-java -- node "/absolute/path/to/luma/tooling/java_context/mcp.cjs"
codex mcp list
```

[Claude Code](https://code.claude.com/docs/en/mcp) 的本机项目配置支持 stdio。

```sh
claude mcp add --transport stdio luma-java -- node "/absolute/path/to/luma/tooling/java_context/mcp.cjs"
claude mcp list
```

[OpenCode v2](https://opencode.ai/docs/mcp-servers/) 默认写入当前项目配置。检查配置范围，避免将本机绝对路径提交到项目。

```sh
opencode mcp add luma-java -- node "/absolute/path/to/luma/tooling/java_context/mcp.cjs"
opencode mcp list
```

如果 OpenCode 冷启动首次返回空列表，等当前工程完成加载后在同一个服务中复查。每次新建私有服务都会重新加载。见 [OpenCode 冷启动问题](https://github.com/anomalyco/opencode/issues/63053)。

## 配对和查询

1. 在 Luma 运行 `agent::ShowJavaContext`。核对工作树，在 MCP 菜单选择“通过 MCP 共享 Java 上下文”。确认后剪贴板中会出现一次性共享编号，90 秒内有效。
2. 在目标客户端请求调用 `java_context`。部分客户端会在名称前加服务器名。将下列示例中的 `endpoint` 换成共享编号，将 `orders` 换成 Luma 中显示的工作树名称。

```json
{
  "endpoint": "<one-time share ID>",
  "operation": "modules",
  "path": "orders",
  "limit": 10
}
```

3. Luma 会要求确认连接。客户端名称由对方提供，仅允许自己刚发起的连接。对需要确认的查询，核对操作和路径。后续调用省略 `endpoint`。多个客户端需要分别配对。
4. 可先用 `symbols` 加 `path` 和 `name` 找到声明，再把返回的文件路径、`range.start.line` 和 `range.start.character` 传给 `symbol_impact` 的 `path`、`line`、`column`。位置是从零开始的 UTF-16 坐标。详见 [24 类操作](../../docs/src/languages/java.md#java-agent-context)。
5. 按需执行 `agent::StopSharingJavaContext`。关闭工作区、撤销信任、更改设置或连接超时后，旧连接失效。取消调用会断开该适配器的连接。请重新分享和配对。

## 数据与权限

- 本机 Unix 域套接字只允许一次连接。目录权限为 `0700`，配对数据文件为 `0600`，成功配对后删除。没有 TCP 监听端口。支持 macOS 和 Linux，Windows 可使用原生工具或在可编辑的 Agent 草稿里手动添加记录。
- 分享限定一个工作区、一个工作树和一个进程连接，连接最长十分钟。同一客户端复用进程时多个会话可能共享连接。配对不能鉴别同一系统用户启动的恶意程序。共享编号只用于定位端点，避免写入仓库和长期设置。
- 返回的名称、相对路径、模块和依赖坐标仍可能包含内部信息。外部客户端可能将结果发送给模型供应商。按需授权和停止共享，已交付的内容无法撤回。敏感工程可只在 Luma 中预览。
- 没有配对也能列出工具。外部内容不能执行 Shell、构建、数据库查询或重构。只发送标识、来源、位置和受限的语义字段，不发送文件全文、配置值、SQL、诊断正文或原始 MCP 错误。对 `java_context_stale` 请刷新查询，遇到权限拒绝请核对 Luma 的工作树和工具规则。

## 本地验证

`node --test tooling/java_context/mcp.test.cjs` 覆盖只读参数、未授权、私有目录、通知取消和分页过期提示。真实 JDT、Spring Tools、Maven、ORM 与本地 MCP 连接的复测方法见本轮 T20 验收记录。
