# Enhance Prompt

[简体中文](#zh)

Type a request in a chat or a local draft in the [Agent Panel](./agent-panel.md) and choose **Enhance Prompt**, the sparkle next to **Add Context**. Luma asks the enhancement model to revise the draft in place. Review the result, edit it, then send it when ready. The model can leave a clear request unchanged.

For example, if you write “Fix pagination here” with a relevant editor open, the revision can name that file and describe the behavior to check. File matches are leads to investigate. Check any assumptions before sending.

- Choose **Cancel enhancement** or press `Esc` while the request runs. Editing the draft, sending it or switching threads also invalidates a pending rewrite.
- Choose **Restore original** while the result is displayed. After further edits use `Cmd+Z` on macOS or `Ctrl+Z` on Linux and Windows. The rewrite is one editor transaction.
- If the provider times out, the answer fails validation or a reference moves, the current draft stays in the editor.

## Choose the model

Open **Settings → AI → AI Assistance → Prompt Enhancement Model** and select an authenticated provider and model. In a chat, you can also use **Session details → Enhancement model**. This selection applies across threads. Clear it to disable enhancement.

A new installation has no enhancement model. Luma keeps your draft if the model is missing or unavailable. You can enhance a local draft before connecting an agent. The IDE never borrows the agent's sign-in or sends your rewrite to the chat automatically.

Each enhancement can use provider quota even if you cancel or keep the original. Hover over the sparkle to check the provider and model before clicking.

## Data and settings

The chosen model receives the draft in a separate request with no tools or main thread ID. Luma uses placeholders for native references, files and images. Anything you paste as plain text is part of the request. Remove private information before enhancing. Automatic checks catch some common credentials and unsafe changes, but cannot guarantee a safe or accurate rewrite.

In a connected chat with a trusted, unshared local project, Luma can include a project-relative path, line numbers, a symbol name and up to three filename matches. These hints can go to a different provider than your agent. A local draft without a connected chat sends only the draft. The enhancer excludes chat history, attachment bodies and repository scripts.

To send only the draft, set `agent.prompt_enhancer_context` to `false` in your user settings. The following example also selects a local model. Use a model that is already available in [LLM Providers](./llm-providers.md).

```json [settings]
{
  "agent": {
    "prompt_enhancer_model": {
      "provider": "ollama",
      "model": "qwen3:4b-instruct"
    },
    "prompt_enhancer_context": false
  }
}
```

Drafts and rewrites are limited to 24 KiB each. A small model context window may require a shorter draft. The request times out after 35 seconds.

## 提示词强化 {#zh}

在 [Agent 面板](./agent-panel.md)输入需求，点击添加上下文按钮旁的星光图标 **提示词强化**。改写结果会直接回填。你可以继续编辑，确认后自行发送。原稿已经清楚时，模型可以保留原文。

例如，打开管理后台的分页配置后输入“筛选条件变化时，这里的页码应该回到第一页”。强化结果可以补上当前文件的相对路径和需要核验的行为。按文件名匹配到的路径仅供排查，发送前请核对。

- 强化期间点击 **取消强化** 或按 `Esc`。继续输入、发送消息或切换会话也会使旧请求失效。
- 回填后点击 **恢复原稿**。继续编辑后可以按 `Cmd+Z`（macOS）或 `Ctrl+Z`（Linux 和 Windows）逐步撤销，整次改写算一次编辑。
- 请求超时、结果未通过校验或引用发生变化时，输入框保留当前内容。

### 模型与费用

在 **设置 → AI → AI 辅助功能 → 提示词强化模型** 中选择已登录的服务商和模型。已连接的会话也可从 **会话详情 → 强化模型** 更改。这个选择适用于所有会话，清除后暂停强化。

初次安装时没有默认强化模型。你可以先写本地草稿，选好模型后直接强化，无需启动智能体。Luma 不会借用智能体的登录状态。模型不可用时，草稿会保留。

悬停在星光图标上可以核对服务商和模型。每次强化均可能消耗模型额度，取消等待或保留原稿也可能产生费用。

### 隐私和设置

强化模型会收到草稿正文。请求不带主会话标识或工具。原生引用、文件和图片在请求中使用占位符，附件正文留在本地。直接粘贴进正文的代码或日志会随草稿发送。请先移除敏感信息，自动检查只能识别部分常见凭据和越权改写。

在已连接的会话中，如果本地项目可信且未参与协作，强化模型还可能收到项目相对路径、行号、符号名和最多三个匹配的文件名。请留意强化模型与会话可能属于不同的服务商。尚未连接的本地草稿只发送草稿正文。强化请求不会附带会话历史。

如需仅发送草稿，在用户设置中把 `agent.prompt_enhancer_context` 设为 `false`。上面的 JSON 还演示了如何用 `agent.prompt_enhancer_model` 指定独立模型，请替换为本机已配置的模型。草稿与结果各限 24 KiB，小上下文模型可能需要更短的输入。请求等待上限为 35 秒。
