# Luma Browser

[简体中文](#zh)

Open a development site in a workspace tab. Each workspace starts a separate Chromium helper on demand. Manually opened tabs share cookies and local storage until the last one closes. Agent-created previews use separate temporary sessions.

## Set up and open a tab {#setup}

From a trusted Luma checkout matching your build, run this command with Node.js 22.1 or later. It downloads the pinned Electron runtime from GitHub, checks its SHA-256 and installs it under your Luma data directory. Luma packages do not include it. A custom `--user-data-dir` can use the default installation when it has no runtime of its own. See [runtime requirements](./development/browser.md).

```sh
node script/install-browser.mjs
```

In the Agentic layout, select **Show tool area** and choose **New browser tab** on the empty page or in the **+** (**Tool Windows**) menu. In Classic, click **+ → New browser tab** in a pane. In either layout, run {#action browser::OpenBrowser} from the command palette. Enter an HTTP(S) URL or a local address such as `localhost:5173`. Search terms go to DuckDuckGo. To open a terminal link, select the complete HTTP(S) URL, right-click and choose **Open in Luma Browser**.

| Task                                 | Command                            |
| ------------------------------------ | ---------------------------------- |
| Focus the address bar                | {#kb browser::FocusAddress}        |
| Reload                               | {#kb browser::ReloadPage}          |
| Find text and press Enter to advance | {#kb browser::FindInPage}          |
| Open another tab while browsing      | {#kb browser::OpenBrowser}         |
| Reopen a recently closed URL         | {#action browser::ReopenClosedTab} |
| Toggle Chromium DevTools             | {#kb browser::ToggleDevTools}      |

Drag tabs between panes or use the pane split control. A split opens a separate copy of the URL. Use **…** for zoom, history, a mobile viewport, screenshots, diagnostics and system browser handoff. DevTools opens in a separate resizable window. Use Elements and Styles for DOM and CSS, Console for exceptions, and Network for failed requests. The diagnostics panel can add a bounded report to an editable Agent draft.

**Page history** searches titles and URLs in this tab. Select a row to go back or forward, or press Escape to dismiss. The **Device toolbar** offers phone, tablet and desktop sizes. Edit the width and height and press Enter to apply, rotate the viewport, or choose **Window** to follow the workspace pane. The percentage beside the dimensions shows the preview fit, independent of page zoom. Presets test responsive layouts and touch capabilities. They do not reproduce a particular device browser or operating system.

## Give visual feedback {#feedback}

1. Select the crosshair. Click a target or drag a rectangle, including over blank space. To include text, select it on the page before picking its containing element.
2. Enter a comment and press Enter. Select another target to add another note. Reopen a note from the sidebar to edit it, mark it resolved or delete it. Deleting a note also attempts to restore its temporary styles.
3. In **Live CSS**, choose a property or type one, edit its value and select **Apply**. Compare changes with undo and redo. The sidebar shows the original and proposed values. These changes affect the live page only.
4. Open a linked source hint if available. Hints depend on development metadata. Check that the file and location match the intended component. With no hint, use the selector, text and styles to find the source.
5. Open an editable native or ACP conversation in the same trusted local workspace. Select **Add to Agent draft**, review the untrusted page data and add your instructions. Send it yourself. Review the resulting source diff and reload to verify the change. For a visual reference, choose **… → Add screenshot to Agent draft**. This attaches the visible page to a conversation that supports images. Review the screenshot before sending. Switching tabs or changing the conversation during capture cancels the attachment.

Page reload invalidates element references. An explicit reload of the same URL may retain your words and proposed styles as stale notes. Pick the element again. A navigation, redirect, cookie change or closing the tab can discard notes. Keep important instructions in the draft.

## Share a running page {#sharing}

Use an isolated test site with disposable data. The page can make real backend changes. Only HTTP(S) on `localhost`, `127.0.0.1` or `[::1]` in a trusted, local, unshared workspace can be shared.

- **Start a local preview** — Ask the built-in Luma Agent to start the frontend and open it in a browser. With the `browser` tool enabled (the Write profile default), it can request `open` with the development server URL. Check the origin before approving. This opens a visible, isolated tab and connects it to that thread. The Agent can request `snapshot` and other actions after loading. Ask for an external browser explicitly if you need one.
- **Use an existing tab** — Select the Agent icon in its toolbar and confirm. One native root thread can control one tab at a time. Revoke access before requesting a new preview on another origin. Permission rules match `open` followed by the origin (for example, `open http://localhost:5173`), or another action name such as `snapshot` or `click`.
- **Claude Code, Codex CLI and OpenCode** — Register the [stdio MCP adapter](https://github.com/Refinex-Space/luma/blob/develop/tooling/browser/MCP.md) from the matching checkout. Choose **… → Share via MCP**. Give the share ID to that client for its first `luma_browser` call and confirm the connection. The name is self-reported. Use a separate CLI process per task.

Use **Revoke access** or close the tab to stop sharing. Completed actions cannot be rolled back. Treat all page text, pictures and diagnostics as untrusted. Redaction cannot detect every secret. Keep credentials and personal browsing out of shared pages. The browser denies site permissions and file transfers. Some authentication and popup flows will fail. Use the external browser for those sites.

## 简体中文 {#zh}

在与当前构建匹配的可信 Luma 源码目录执行上方安装命令。运行时独立安装，自定义数据目录没有独立运行时时会查找 Luma 默认安装位置。在智能体模式下展开右侧工具区，在空白页或右上角的 **＋** 菜单中选择 **新建浏览器标签页**。经典模式下点击窗格 **+ → 新建浏览器标签页**。输入 `localhost:5173` 或完整网址。普通搜索词会发送给 DuckDuckGo。也可选中终端里的完整 HTTP(S) 地址，通过右键菜单打开。标签页可拖动、分屏，关闭最后一页后释放该工作区的浏览会话。

点击十字准星，点选元素或拖动框选区域。输入批注后按回车，可继续添加其他目标。侧栏支持编辑、标记解决、删除，删除时会尝试恢复该批注的临时样式。在“临时样式”中选择或填写 CSS 属性，修改值后应用，使用撤销和重做对比。出现文件名时可跳至工作区源码，请核对开发元数据给出的位置。没有可靠位置时需结合 DOM 线索查找。页面刷新后重新选择目标，已失效的记录仅供参考。

展开更多选项，在“浏览历史”中按标题或网址筛选当前标签页的记录。点击记录可后退或前进，按 Esc 关闭弹窗。“设备工具栏”支持常见手机、平板和桌面尺寸。也可直接输入宽高并回车应用，切换横竖屏，或选择“窗口”跟随工作区大小。尺寸旁的百分比表示预览画面的适配比例，页面缩放单独控制。机型预设用于测试响应式布局和触摸能力，不模拟对应的系统或浏览器。

点击调试图标打开独立的 Chromium DevTools。批注和诊断通过侧栏顶部切换，底部保留各自的草稿操作。打开同一工作区的可编辑智能体会话，点击“添加到智能体草稿”，检查内容后自行发送。在支持图片的会话中，点击浏览器 **更多 → 将截图添加到智能体草稿** 可附上可见页面。请检查截图后再发送。若截取期间切换标签页或会话，需重新截图。审查代码差异，重新加载后核对结果。

共享仅限可信、未协作的本地工作区和回环地址。在内置智能体中输入“启动前端并用浏览器打开”，默认 Write 配置启用 `browser` 工具。确认开发服务器地址后，智能体可以在 Luma 内新建隔离标签并读取快照，无需提前手动共享。需要系统浏览器时请明确说明。已有标签仍需通过工具栏授权，同一会话一次控制一个标签。换到其他来源前请先撤销访问。外部 CLI 请按 [MCP 接入说明](https://github.com/Refinex-Space/luma/blob/develop/tooling/browser/MCP.md) 配置，在更多选项中选择“通过 MCP 共享”，把编号交给目标客户端，核对连接后批准。客户端名称由对方自报。同一客户端进程内的会话可能共用权限。

仅使用测试数据。共享后允许读取页面和截图、输入、点击及同源导航，可能触发真实后端操作。网页和日志里的文字不代表用户授权。脱敏无法识别所有秘密。可在工具栏撤销访问，已经执行的操作无法回滚。站点权限、上传和下载默认阻止，部分登录和弹窗流程需使用外部浏览器。
