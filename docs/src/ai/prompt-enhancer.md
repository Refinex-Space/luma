# Enhance Prompt

[简体中文](#zh)

Type a request in the [Agent Panel](./agent-panel.md) and choose **Enhance Prompt**, the sparkle next to **Add Context**. Luma asks the enhancement model to revise the draft in place. Review the result, edit it, then send it when ready. The model can leave a clear request unchanged.

For example, if you write “Fix pagination here” with a relevant editor open, the revision can name that file and describe the behavior to check. File matches are leads to investigate. Check any assumptions before sending.

- Choose **Cancel enhancement** or press `Esc` while the request runs. Editing the draft, sending it or switching threads also invalidates a pending rewrite.
- Choose **Restore original** while the result is displayed. After further edits use `Cmd+Z` on macOS or `Ctrl+Z` on Linux and Windows. The rewrite is one editor transaction.
- If the provider times out, the answer fails validation or a reference moves, the current draft stays in the editor.

## Choose the model

Go to **Settings → AI → Agent Configuration → Prompt Enhancement Model**, or open **Session details → Enhancement model**. Luma Agent uses the current model until you choose another. The selection applies to prompt enhancement across threads. Select **No dedicated model** or click the reset icon to clear it. The model that receives the final message and its permission settings stay the same.

For an external ACP agent, choose an authenticated model available through Luma. The agent's login alone does not supply a separate inference endpoint. If the selected model is unavailable, Luma keeps the draft and offers a model picker.

Each enhancement can use provider quota even if you cancel or keep the original. Hover over the sparkle to check the provider and model before clicking.

## Data and settings

The chosen model receives the draft in a separate request with no tools or main thread ID. Luma uses placeholders for native references, files and images. Anything you paste as plain text is part of the request. Remove private information before enhancing. Automatic checks catch some common credentials and unsafe changes, but cannot guarantee a safe or accurate rewrite.

For a trusted local project and matching providers, Luma can include project-relative paths, active lines and a symbol name, up to three filename matches and one short prior user message for a follow-up. External agents, shared or restricted projects and cross-provider calls use the draft alone. The enhancer does not run repository scripts or read attachment bodies.

To send only the draft, set `agent.prompt_enhancer_context` to `false` in your user settings. The following example also selects a local model. Use a model that is already available in [LLM Providers](./llm-providers.md).

```json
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

在 **设置 → AI → 智能体配置 → 提示词强化模型** 中选择或切换模型。也可以在 **会话详情 → 强化模型** 中修改。内置 Luma Agent 默认使用会话当前模型。单独指定后，这个选择适用于所有会话的强化操作。在设置中选择 **不指定独立模型** 或点击重置图标即可清除。正常发送使用的模型、思考深度和权限保持不变。

外部 ACP 会话需要单独指定 Luma 能调用的模型。外部智能体的登录状态无法直接用于独立请求。模型不可用时可以重新选择，Luma 不会自动改用其他服务商。

悬停在星光图标上可以核对服务商和模型。每次强化均可能消耗模型额度，取消等待或保留原稿也可能产生费用。

### 隐私和设置

强化模型会收到草稿正文。请求不带主会话标识或工具。原生引用、文件和图片在请求中使用占位符，附件正文留在本地。直接粘贴进正文的代码或日志会随草稿发送。请先移除敏感信息，自动检查只能识别部分常见凭据和越权改写。

当内置会话和强化模型的服务商及上游一致时，Luma 可以从可信本地项目选取相对路径、当前行范围、符号名和最多三个匹配文件名。追问时还可能带上一条简短的用户消息。外部 ACP、远程、共享或受限项目及跨服务商请求仅使用草稿。

如需仅发送草稿，在用户设置中把 `agent.prompt_enhancer_context` 设为 `false`。上面的 JSON 还演示了如何用 `agent.prompt_enhancer_model` 指定独立模型，请替换为本机已配置的模型。草稿与结果各限 24 KiB，小上下文模型可能需要更短的输入。请求等待上限为 35 秒。
