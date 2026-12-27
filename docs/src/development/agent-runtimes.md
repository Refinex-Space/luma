# Agent runtime internals

To trace a request, check the connection selected in **New Thread**. The same model can run through several processes with different permissions. See [Chat setup](../ai/native-runtimes.md), [runtime capabilities](#capabilities) and [the tool migration table](./agent-tool-migration.md) to find the owner of a request.

## Execution owners {#owners}

| Selection          | Entry point under `crates/`                                   | Execution and storage                                                                                 |
| ------------------ | ------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| Codex · App Server | `agent_servers/src/native/codex.rs`                           | Codex App Server owns the thread, model, approval policy, sandbox, tools and history.                 |
| Claude Code · SDK  | `agent_servers/src/native/claude.mjs`                         | The official SDK runs Claude Code with streaming input, permission callbacks and persistent sessions. |
| OpenCode · Server  | `agent_servers/src/native/opencode.mjs`                       | OpenCode runs its own HTTP server, event stream, model plugins, sessions and permissions.             |
| ACP                | `agent_servers/src/custom.rs` and `agent_servers/src/acp/`    | Registry and custom command agents negotiate capabilities. The agent owns any supported history.      |
| Terminal           | `agent_ui/src/agent_panel.rs`, `terminal` and `terminal_view` | Luma owns the PTY and tab. The CLI or shell owns its input, output and session.                       |

`agent_ui::Agent::NativeRuntime` identifies a provider. `Agent::LegacyHistory` opens the read-only reader in `ide_ai/src/history.rs` and has no server connection. The reader never creates a session, replays a tool call or writes to the legacy store. A provider implements `AgentServer`, so the connection cache can reuse a project connection. Each native session gets a separate process tree, input queue, event sequence, authorization map and cancellation boundary. This costs more memory than a shared daemon and isolates simultaneous runs and their approvals.

`agent_servers/src/native.rs` implements `AgentConnection`. It checks the requested project, reserves a session key during resume, and attaches a driver to a weak GPUI thread handle. `AcpThread` provides the existing GPUI timeline, permission cards, token display and submission tracking. The native drivers use their vendor protocols on the wire.

The project and workspace own Git worktrees, notifications, sidebar activity and editable handoff drafts. `ide_ai/src/prompt_enhancer.rs` builds a bounded rewrite request for an explicit model. `agent_ui/src/agent_panel/summary.rs` previews the last visible text exchange before requesting a summary. Neither model receives tools or the runtime's session ID. A handoff can cross providers without forwarding approvals, tool state, credentials or internal protocol frames. Each target starts a new session. A fork stays with the original provider.

## Runtime capabilities {#capabilities}

Read each column against the current connection and model. A catalog entry shows what you can request. Check the response to learn what the runtime applied. Missing usage and cost stay unknown. See [approval boundaries](./agent-tool-migration.md#chat-routes) for the separate rules on IDE operations.

| Capability         | Codex                                                                                            | Claude Code                                                     | OpenCode                                                       | ACP                                                            | Terminal                                       |
| ------------------ | ------------------------------------------------------------------------------------------------ | --------------------------------------------------------------- | -------------------------------------------------------------- | -------------------------------------------------------------- | ---------------------------------------------- |
| Identity           | Codex-managed ChatGPT or API key                                                                 | First-party Anthropic API key from the environment              | Provider and project on the private server                     | Adapter sign-in and reported status                            | CLI login or shell environment                 |
| Model              | App Server `model/list`                                                                          | SDK `supportedModels` and `setModel`                            | Enabled agent, provider and model ID                           | Negotiated model options                                       | CLI picker or flags                            |
| Reasoning          | Supported efforts per model                                                                      | SDK effort choices per model                                    | Named variants, including non-reasoning variants               | Advertised reasoning options                                   | CLI settings                                   |
| Speed              | Catalog tiers for a session or supported turn                                                    | Fast if the SDK and model allow it                              | Linked faster model of the same provider                       | Advertised speed options                                       | CLI settings                                   |
| Cost               | No per-turn price from this driver                                                               | SDK total and per-model estimates when reported                 | Reported step cost                                             | Amount and currency when supplied                              | CLI or provider billing                        |
| Usage              | Thread tokens and ChatGPT quota windows                                                          | Main loop, cumulative model usage and observed rate limits      | Step tokens, cache and eligible Go or Console limits           | Agent usage events and optional quota query                    | CLI display only                               |
| Commands           | Skills, `/plan`, `/compact` and review                                                           | SDK command list, including compact when offered                | Commands, skills and session compaction                        | Adapter commands                                               | CLI commands or shell input                    |
| Approvals          | Sandbox and reviewer policy, per-call or turn grants                                             | Permission mode and SDK callback                                | Server rules and permission requests                           | Session permission requests                                    | CLI prompts, separate pairing consent          |
| Session operations | Steer and interrupt. Verified ChatGPT history supports resume, fork, rename, archive and revert. | Steer, interrupt, resume or fork under the original API profile | Queue, steer, cancel, interrupt, resume or fork in the project | Cancel, list, load, resume or fork as negotiated               | CLI resume if supported. No chat conversion.   |
| Verification       | App Server 0.179.0, local Responses service                                                      | SDK 0.3.358 with CLI 2.1.358, local Messages service            | Matching client and server 2.4.4 and 2.6.7, local model        | OpenCode ACP on both versions negotiated v1. v2 used fixtures. | Three installed CLIs and a shell in local PTYs |

These checks used isolated macOS projects. The installed programs ran against local model substitutes. Fixtures cover additional controls, including account limits, rejected settings and delivery races. OpenCode 2.6.4 has a matching launcher entry but lacks the same installed-server checks. Paid access, subscription eligibility, real bills, organization policies and Windows or Linux desktop behavior remain unverified.

**New terminal session** launches a fresh CLI directly. **Terminal** runs the ordinary shell and honors `agent.terminal_init_command`. Optional pairing on supported macOS and Linux installations uses a separate process and grants one project count per approval. Codex binds the first verified root thread, OpenCode binds the new session and Claude binds the CLI process. Revoke pairing before changing accounts. Luma cannot detect every identity change inside that process.

## Upgrading an existing profile {#retirement}

The desktop depends on `agent_servers`, `agent_ui`, `acp_thread` and `ide_ai`. The former `agent` and `eval_cli` packages, `NativeAgentServer`, `NativeAgentConnection`, `run_turn_internal` and `SiblingThreadHost` are retired. `script/check-agent-retirement.mjs` verifies the two server implementations, native IDs, default keymaps, dependencies and optional unstripped binary symbols.

The stored ID `Zed Agent` and display name `Luma Agent` identify [read-only history](../ai/zed-agent.md). Bare legacy values such as `NativeAgent` and `TextThread` decode as `Agent::LegacyHistory`. An explicit custom connection can retain a matching display name. The old `agent::ManageProfiles` key binding opens settings.

The reader opens `threads/threads.db` read-only and limits each record to 64 MiB. It shows an original draft separately from the last visible exchange. Keep the original store if a record is damaged or its project is ambiguous.

In `agent_ui/src/thread_metadata_store.rs`, `ThreadMetadataDb::index_history` adds missing sidebar entries by agent, session and project. A savepoint protects draft rows and worktree links when an older sidebar still has a cleanup migration pending. The original SQL stays unchanged. The `interrupted_upgrade_preserves_draft_and_worktree_in_a_copy` test interrupts an upgrade on a copy and checks recovery.

Existing external chats keep their connection IDs. If the previous default was the retired agent, choose a new recipient explicitly. A handoff copies up to 16 KiB of reviewed text into a local draft. Connecting leaves it unsent. Use [profile migration](../ai/agent-profiles.md) to check retained denials. Old grants, sandbox exceptions and model choices cannot authorize the new chat. The `agent` settings namespace still covers panel behavior and [IDE assistance](../ai/agent-settings.md#feature-specific-models).

## Protocols and identity {#protocols}

### Codex {#codex}

The driver launches `codex app-server --listen stdio://`. It sends `initialize` with the stable client name `luma`, title and app version, waits for the response, then sends `initialized`. Session connections declare `experimentalApi` because the granular approval policy for full access requires it. The dedicated sign-in process leaves this flag off. Neither path requests token sharing. See [App Server](https://developers.openai.com/codex/app-server) and [Codex authentication](https://developers.openai.com/codex/auth).

An explicit `modelProvider` can override the saved selection on resume. The driver reads the thread before resuming or forking, validates the provider, directory and ID, and checks the stored model and effort against `model/list`. It passes only `model` and `config.model_reasoning_effort` from that selection. The server response determines the displayed settings. An RPC refusal of `turn/start` or `thread/compact/start` reaches the composer with the method and error code. Luma never resends the prompt automatically.

`account/read` must identify a managed ChatGPT user or an API key session. Check the runtime instance, authentication generation and workspace route before reuse. A user-confirmed identity change retires older sessions. Browser and device sign-in use the official App Server flow. Only the initiating view receives a device code. Cancellation targets its login ID. Luma verifies an existing API key identity through Codex and never collects the key. Only a scoped ChatGPT history lookup can authorize preview, resume or fork.

The separate [Sign in with ChatGPT host flow](https://developers.openai.com/siwc/token-sharing-open-source) requires host identity, client registration, consent, token validation and renewal by the host. Its [App Server configuration](https://developers.openai.com/siwc/token-sharing-open-source/codex-app-server) uses a host-authorized Responses provider. Luma uses the managed Codex path and supplies no OAuth token. The older `openai_subscribed` model client retains its own OAuth, refresh and backend endpoints for compatibility. Those endpoints are private implementation details of that path. Do not copy them or its credentials into the native driver.

The driver checks the returned provider, working directory and initial policy. It resolves skill names against `skills/list` for that directory. Manual compaction uses `thread/compact/start` and waits for the corresponding turn to finish. `model/list` provides catalog metadata, including supported efforts, image modalities and speed tiers. Only successful inference proves access. `turn/start` includes the chosen policy. `turn/steer` names the expected turn, and `turn/interrupt` waits for a terminal event. The projector joins item deltas with final snapshots, preserves command output, file patches, MCP calls, subagent activity, usage and compaction, and checks terminal status.

On Unix, `wire.rs` unblocks `SIGCHLD` in the child immediately before exec. macOS dispatch workers can start with this signal masked. Without it, App Server can miss child exit notifications and wait for an already exited Stop hook until its timeout. The launching thread keeps its mask. Hook execution and the provider’s stop decision stay intact.

`permissions.rs` checks the runtime’s effective constraints, permission profiles and reviewer availability. The composer binds a selection to the live thread and rechecks trust and pending work after confirmation. Each `turn/start` explicitly sends all three fields, `approvalPolicy`, `approvalsReviewer` and `sandboxPolicy`, because overrides can survive across turns. A steering message belongs to the existing turn. Restoring model picker defaults cannot elevate a session.

The driver normally settles a turn on `turn/completed`. A final message or a thread status change schedules a metadata check if the terminal event is missing. `thread/read` must report the same thread as idle or in error. `thread/turns/list` must then return the exact turn ID, a completion timestamp and an explicit terminal status. Both requests share the asynchronous control channel so approvals, interruptions and late completions remain usable. A slow read cannot by itself cancel a turn. Further output clears the progress hint.

The Usage tab loads `account/rateLimits/read` after opening a ChatGPT session. Manual refreshes merge in-flight notifications by bucket and field. Account limits and thread token counts have separate lifecycles. The model catalog supplies selectable service tiers. A successful `turn/start` alone cannot confirm which tier was applied.

The Codex driver owns the single writer in `agent_servers/src/session.rs`. The adapter in `native/events.rs` translates live and replayed items before applying view changes. Only public reasoning summaries enter this path. The foreground pump materializes approved changes in the existing GPUI views. A turn ID binds one local submission. A stop received before acknowledgement waits for that submission. Control traffic continues while adjacent output waits in a bounded queue.

The project overview, editor and resource tools use the experimental dynamic tool channel. Only the overview accepts an empty argument object. A live per-call permit can query the trusted project index. A resolved request, revocation, stop or identity change invalidates it. Codex's own tools follow its policies. See [native runtime controls](../ai/native-runtimes.md#codex).

For offline checks on macOS, use `node script/check-codex-session.mjs` to inspect the installed schema, then build the visual runner as described below. Use `node script/agent-replay.mjs --phase=02` for the synthetic timeline and `node script/agent-replay.mjs --phase=02 recorded` to replay the sanitized Stop hook trace from the installed App Server and local model fixture.

### Claude Code and OpenCode {#sdks}

The Rust launcher installs exact package versions through Luma's managed npm resource, with install scripts disabled, outside the project. `host.mjs` and the selected driver run in one private module. A single instance receives an opening request, returns replay and capabilities, then handles isolated turns. Requests and notifications use bounded newline-delimited JSON. A host approval ID is unique for the process lifetime. The originating SDK stays responsible for executing the tool.

- [Claude Agent SDK](https://code.claude.com/docs/en/agent-sdk/typescript) 0.3.358 ships Claude Code 2.1.358 and runs `query` with a stream of user messages. The driver checks the reported API provider and identity source before accepting a turn. It uses `canUseTool`, `interrupt`, `getSessionMessages` and `forkSession`. The package runs locally under [Anthropic's terms](https://github.com/anthropics/claude-agent-sdk-typescript#license-and-terms). Project settings are excluded from SDK settings sources. The adapter handles [clarifying questions](https://code.claude.com/docs/en/agent-sdk/user-input), MCP form elicitation and the declared `resume_return` dialog. Unknown dialog kinds return the SDK cancellation result.
- [OpenCode client](https://opencode.ai/docs/build/client/) uses the [OpenCode 2 HTTP API](https://opencode.ai/docs/build/api). The launcher checks the executable before installing the matching client, protocol and schema in a versioned folder. It verifies the reported server version on the authenticated connection. The driver spawns `serve --stdio --hostname 127.0.0.1 --port 0`, supplies a random per-process password, validates the server origin and version, and rejects proxies and redirects for the local connection. It subscribes before submitting, checks the actual model and variant before sending, confirms inbox delivery, checks durable sequence numbers and maps [OpenCode forms](https://github.com/anomalyco/opencode/blob/dev/packages/schema/src/form.ts) into typed questions. The service does not offer an atomic lock against another client changing the model between the final check and the request. The MIT-licensed client and the installed server are versioned separately.
- [ACP](https://agentclientprotocol.com/) remains available. The default path uses v1. With `acp-beta`, initialization first negotiates v2 with controlled v1 fallback. The [Codex ACP adapter](https://github.com/agentclientprotocol/codex-acp) can itself run App Server. Its negotiated features and model mapping remain adapter-specific. MCP connects tools and context to an agent. The native runtimes use their own MCP configuration.

The Claude adapter reads `supportedModels()`, `supportedCommands()`, `supportedAgents()`, `accountInfo()` and `mcpServerStatus()` from the query instance. The model list alone does not prove access. A missing image flag leaves attachment input unavailable. The host acknowledges submission after settings checks and stream insertion. It keeps a bounded map between input UUIDs and host turns so a late task notification cannot settle another turn.

For ACP, the optional [session/options](https://agentclientprotocol.com/announcements/session-options-stabilized) probe validates saved preferences against the available choices before creating a session. Only confirmed model, reasoning and [speed](https://agentclientprotocol.com/announcements/speed-config-category-stabilized) options can become defaults. Restore uses the agent's saved settings. A legacy mode change applies to its current session.

Luma offers a separate stdio server in [ACP v1](https://agentclientprotocol.com/protocol/v1/session-setup) and when [ACP v2](https://agentclientprotocol.com/protocol/v2/session-setup) advertises stdio. The desktop executable handles the relay before opening a window. Each session gets a distinct loopback listener and a one-use environment value. The host matches the session identifier in MCP metadata to the active root thread. OpenCode supplies this as `ai.opencode/sessionID`. A provider with no verifiable identifier can discover the tool but cannot read the index. The host rechecks the project, current turn and permit after approval. Never persist the relay environment, its endpoint or an approval in the thread store.

The Claude SDK MCP server exposes the same three IDE tools as Codex. Each request needs a matching SDK tool-use ID, a live IDE permit and the original trusted worktree. Terminal pairing uses a separate stdio MCP configuration and verifies the local socket peer and its parent process. Removing the pairing closes the stream. Only the overview is available there.

## Composer predictions {#predictions}

See [Composer Predictions](../ai/agent-panel.md#composer-predictions) for setup. A `ThreadView` arms the predictor only for a human composer submission. The submission and the foreground activity can settle in either order. Wait for successful idle, a matching user echo and a visible root reply. Recheck the active workspace, thread entity, session, submission, activity generation, agent, model, policy and editor before showing or accepting text. Each view owns one cancellable task. Sampling times out after 12 seconds and displayed offers expire after two minutes. An ACP replacement resets the offer. Nothing is serialized with a thread.

| Route                   | Contract and limitations                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Configured IDE fallback | `ide_ai/src/prompt_prediction.rs` selects bounded text from up to 64 recent entries and 12 tool outcomes. The request has no tools, thread ID or main cache key. It requests at most 384 output tokens. Suppress incomplete, repeated, command-like, sensitive or oversized suggestions. Missing or unauthenticated models fail closed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Codex                   | The experimental [protocol in 0.164.0](https://github.com/openai/codex/blob/rust-v0.164.0/codex-rs/app-server-protocol/src/protocol/common.rs) includes sampling and cancellation. [0.163.0](https://github.com/openai/codex/blob/rust-v0.163.0/codex-rs/app-server-protocol/src/protocol/common.rs) lacks both. Luma checks the reported version and the session's experimental handshake. The [App Server](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/app-server/src/thread_sample.rs) samples an ephemeral fork of a loaded, persistent root. Send the latest completed ID as `expectedTurnId`, omit the model override and request low effort by default. The server may ignore effort for cache compatibility. Accept only the final matching `sourceTurnId` and nonempty `text`. Discard provisional deltas. Cancel by request ID, and suppress further sampling on method-not-found. |
| Claude SDK              | The [TypeScript SDK](https://github.com/anthropics/claude-agent-sdk-typescript) version 0.3.358 accepts `promptSuggestions` on `query`. Keep consuming after `result`. Match an acknowledged human result and session, then associate at most one `prompt_suggestion` with that host turn. The SDK omits a source turn ID. A new input closes the window. [Claude Code](https://code.claude.com/docs/en/interactive-mode#prompt-suggestions) uses its own model and prompt cache. Short or cold sessions, errors, plan mode, account limits and repeated inactivity can suppress suggestions.                                                                                                                                                                                                                                                                                                                |
| ACP                     | The [experimental proposal](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/rfds/prompt-suggestions.mdx) is available in the pinned Rust SDK 5.8.0 and schema 1.24.0. Advertise `session.promptSuggestions: {}` under v1 `clientCapabilities` or v2 `capabilities`. Only a negotiated, live session can publish `prompt_suggestions_update`. Take the first complete text-only prompt and skip mixed blocks as a unit. Empty lists withdraw the offer. Ignore replay. [Claude Agent ACP](https://github.com/agentclientprotocol/claude-agent-acp/blob/main/src/prompt-suggestions.ts) supports this channel. Luma ignores the legacy AIR metadata extension.                                                                                                                                                                                                                     |
| OpenCode                | The supported `@opencode/client` versions and [server API](https://opencode.ai/docs/build/api) expose no equivalent predicted prompt event. Keep the main session idle and use only the explicitly configured Luma fallback.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |

ACP has no turn ID or matching agent capability for this update. A conforming agent discards obsolete predictions. Luma rejects early updates without a current assistant reply and checks the local submission again before display. A client cannot reliably identify a misbehaving peer's stale text after a newer reply. Reconnect to change a capability already announced to a provider. Disabling suggestions locally stops Luma requests and display immediately. A remote agent controls its own generation.

[T3's shared sampler](https://github.com/pingdotgg/t3code/blob/91e863f9e9346812ba0ed6a06b92c1d88fe89752/packages/provider-core/src/server/promptSuggestion.ts) filters automation and cancels superseded work. Its [Codex adapter](https://github.com/pingdotgg/t3code/blob/91e863f9e9346812ba0ed6a06b92c1d88fe89752/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts) samples a thread while its [Pi adapter](https://github.com/pingdotgg/t3code/blob/91e863f9e9346812ba0ed6a06b92c1d88fe89752/packages/provider-pi/src/server/adapter.ts) uses a disposable copy. These are client implementation choices. [OpenAI's product eligibility and billing rules](https://help.openai.com/en/articles/20001601-composer-predictions) apply to its own [composer](https://learn.chatgpt.com/docs/features/composer-predictions). Luma uses provider APIs and makes no claim of free predictions.

## Interactive turns {#interactions}

The SDK host assigns a fresh request ID to each approval and question. `approve` resolves to a boolean. `ask` resolves to an action, with typed content only on acceptance. Each request belongs to a single live turn. Withdrawal, interruption or completion makes late answers ineligible. No answer is used as a permission grant.

`interaction.rs` converts ordinary fields to the existing GPUI elicitation form and passes string patterns to the bounded validator. Form schemas are limited to 256 KiB, 64 fields and 256 choices per field. A native form marker and a known provider are both required to enable custom input. Unknown types, unsupported privileged requests, hidden fields and suspected credential requests fail closed. The checks cannot identify every sensitive instruction. Keep user answers out of logs and diagnostic exports.

`wire.rs` allocates independent IDs for steering and interruption. `runtime.rs` keeps processing incoming events and reverse requests during delivery. One steering request can be outstanding per session. A receipt for another turn cannot confirm it. The timeout pauses while the driver waits for user input. The UI retains a failed or unconfirmed item for explicit review.

- Codex binds `turn/steer` to the expected turn. `item/tool/requestUserInput` preserves the question IDs and the option labels, including when `isOther` is enabled. A privileged `mcp_tool_call` request with an empty schema opens a one-time approval. The reply never echoes offered persistent grants. A changed patch replaces the previous approval ticket.
- Claude uses [streaming input](https://code.claude.com/docs/en/agent-sdk/streaming-vs-single-mode) with unique message UUIDs and `priority: "next"`. The CLI can consume input in the same segment or start a second segment after returning an intermediate result. Only a matching start or consumption event confirms delivery. With unread input, closing the query prevents an ordinary interrupt from leaving a follow-up runnable. The SDK receives the original `AskUserQuestion` questions plus answers. The driver converts multiple selections to the SDK's comma-separated text.
- OpenCode separates HTTP admission, enqueue, delivery and execution. A matching delivery event or a verified history entry can establish delivery. A command returns no inbox ID, so the driver checks the new input after the session’s starting sequence. The adapter checks the originating session, message and active tool call for tool-scoped requests. It evaluates `when` against earlier answers, groups the visible fields and sends one final reply to `session.form.reply`. It registers cancellation before reading the first snapshot and verifies the final snapshot before replying.

OpenCode uses a durable sequence per session. An event gap pauses local decisions. The driver reads the session log before and after fetching state, history, inbox and pending permission and form requests. A log may contain only a synchronization marker. A missing outcome leaves the turn unconfirmed. The driver never retransmits a prompt or tool call to fill a gap.

For project overview reads, the host checks a private MCP connection, the server-provided `ai.opencode/sessionID` metadata and an unambiguous live tool call. The IDE checks the original worktree and approval again before returning a count. A borrowed service never receives a temporary registration or a shutdown request. The standalone CLI uses its own connection and session.

## Recovery and extension points {#recovery}

`launch.rs` verifies a visible, trusted local directory. Removing the worktree, sharing the project or revoking trust ends execution. `wire.rs` uses the existing Unix process group or Windows job wrapper, drains ordered frames and times out unanswered control requests. A frame can contain up to 32 MiB. A queued reply backlog over 64 MiB fails explicitly. Platform job setup can fail on Windows, so verify descendant cleanup on real Windows installations.

`runtime.rs` owns the active turn, outstanding requests and terminal acknowledgements. Unsupported requests fail closed. Normal approval grants one action. A Codex permission profile can instead apply through the rest of the turn and must say so. The UI renders native command details as literal text. A failed steering receipt leaves existing approvals intact. An ordinary close gives the SDK host a bounded opportunity to flush history and release child processes. A trust revocation revokes execution immediately. Unexpected disconnects invalidate pending actions. The in-memory recovery snapshot binds pending input to the original provider, session and working folder. Reopen the saved thread and inspect history before retrying any side effect.

`media.rs` validates inline raster data against the MIME type and dimensions on a worker. The Codex driver projects each page before fetching the next. The limits cover encoded bytes, dimensions and the combined pixels of animation frames. It never resolves history paths through the local filesystem. The conversation and Markdown preview reuse the workspace image inspector.

Codex `imageView` items record read operations. Keep the native item ID for updates and replay. The path does not authorize a client-side file read. Generated image bytes still follow the separate `imageGeneration` path.

Only new assistant message bodies can initiate automatic Markdown image requests. The renderer checks project trust, the user preference and proxy settings, and limits requests to HTTPS raster links without a query or fragment. Direct requests use the validated DNS answers for the actual connection and preserve the original TLS hostname. A matching HTTPS proxy uses the existing application client after local address checks. The trusted proxy controls final resolution. Unconfirmed routes and proxy exclusions keep the manual action. Both paths allow only same-origin redirects and require an explicit retry after failure. Keep file references, tool output and history replay outside this automatic download path.

`domain.rs` maps model-specific capabilities, messages, tool calls, file changes, approvals, usage and extensions. A recent event window is scoped to a process instance and limited to 512 frames and 2 MiB. The journal keeps only bounded event classes and host correlation metadata. It excludes prompts, paths, command text and tool results. Never log, persist, export or hand off the window.

The existing SQLite `sidebar_threads` table stores thread metadata. The native session key includes the provider, a format version and its opaque session ID. The driver validates the key and the original project on recovery. The provider supplies the transcript. Existing ACP and Luma keys are unchanged. Returning to an older build leaves native sessions in the provider store. Use a build that understands the native keys to reopen them.

The separation between a driver instance and a thread follows the pattern in [T3 Code's adapter registry](https://github.com/pingdotgg/t3code/blob/169a96ec61a9/apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts). Its [event sink](https://github.com/pingdotgg/t3code/blob/169a96ec61a9/apps/server/src/orchestration-v2/EventSink.ts) persists a transactional event log for multi-client recovery. Luma uses the existing local sidebar index and native replay, avoiding a second authoritative transcript.

### Add a runtime {#add-runtime}

For a process that already implements ACP, [add a custom connection](../ai/external-agents.md#custom-agents) and test the capabilities it negotiates. For a new native protocol, work under `crates/agent_servers/src/`.

1. Add a stable ID to `NativeProvider` and `ALL` in `native.rs`. Keep the versioned session key distinct from ACP and legacy IDs. Check the **New Thread** menu in `agent_ui/src/agent_panel/entry.rs`, the connection diagnostic, both locales and the explicit provider list in `script/check-agent-retirement.mjs`.
2. In `native/launch.rs`, verify the executable, version, working folder and trust before starting a child. Limit the environment and keep authentication scoped to the provider. Use the existing `AgentServer` and `AgentConnection` interfaces. Expose a terminal option only if you can launch and identify that CLI independently.
3. Implement the handshake and event mapping in `native/runtime.rs` and the provider adapter. Keep one owner for a running session. Bind every submission, response and approval to its instance. Map replay, messages and tool results into existing thread entries. Use `native/catalog.rs` for advertised choices and confirmed settings.
4. Test open, send, steering where supported, interrupt, disconnect and shutdown. Test two simultaneous instances with repeated request IDs, late replies, a changed account and an incompatible executable. Reopen and fork under the original owner only. Keep unsupported controls unavailable and preserve unsent input on a failed connection.

## Trace an editor request {#editor-service}

Start with `agent_servers/src/code.rs`. The versioned tool `luma_code_v1` has one action schema. Codex receives it through dynamic tools. Claude Code uses an SDK MCP server, OpenCode uses its session's isolated MCP connection and compatible ACP agents use the desktop stdio relay. The terminal relay advertises only the project overview.

The initial `selection` request takes no reference. Later requests must carry the opaque reference from the last successful response. An edit or undo rotates it. Results contain a version, action, reference, data and locations. A location identifies a relative path in the shared working tree and a one-based line and UTF-8 byte column. The host retains the full buffer clock. The revision label alone grants no access.

Follow the request through `code/binding.rs` for ownership and approval, `code/semantic.rs` for language services and `code/verification.rs` for Git, paused locations and fixed tasks. The host allows at most 8 KiB of selected text, 32 KiB of serialized results and 16 edited buffers. It preflights all targets before applying edits. A stopped or timed-out request can leave effects that began before cancellation. Inspect the editor and task state before retrying.

Run `node script/check-ide-session.mjs` to check the local Maven, TypeScript and Git fixture. For a full workbench replay, build `zed-visual-test-runner` with `--features visual-tests`, set `LUMA_TEST_SPRING_JAR` to the Spring Boot language server and run `node script/agent-replay.mjs --phase=09 ide-420`. The replay needs JDK 25, JDT LS, Maven with the example dependencies cached locally, vtsls and tsc. Its controlled ACP peer is registered as a task-capable test session. Production ACP mode names cannot grant host process execution.

## Resource calls in Chat {#resource-service}

The four Chat routes advertise `luma_resources_v1` independently of `luma_code_v1`. The paired terminal advertises the overview only. For shared resources start with `database.list`, `ssh.list` or `browser.list`. If the user names a saved server, call `ssh.resolve` directly without a reference. The host checks the original typed turn, target, authorization, provider, project and SSH identity before issuing a short-lived reference. Use the returned `reference` for a single resource. The optional `value` is a JSON object encoded as a string. The host rejects extra routing fields. A tool call carries no connection secrets.

In `agent_servers/src/resources.rs`, `Target::share` binds a grant to the workspace, root conversation and connection generation for up to 30 minutes. Database grants own child sessions. SSH grants pin the profile version and connection generation. Fixed diagnostics can use a command channel independently of SFTP. Browser grants pin one tab and origin. The registry stores weak handles and checks for revocation when a reply leaves the host. Database changes, arbitrary SSH commands, configuration changes and uploads use their existing native review dialogs. Treat `verify_state` as an instruction to inspect the target before retrying.

Use the group prefix and action together, for example `ssh.read`. The mode check below follows `resources::mutating`. A list can be empty. A read requires a valid grant and the applicable approval. An authorized `ssh.resolve` can issue a new grant and return initial evidence. For long commands, `ssh.run` returns a job ID after review. Use `ssh.job` or `ssh.cancel` with the original reference. When the chat has no shared tab, `browser.open` can request a new loopback preview.

| Prefix      | Read actions                                                                             | Actions requiring a writable mode                                                                               |
| ----------- | ---------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `database.` | `list`, `catalog`, `describe`, `browse`, `query`, `read_result`                          | `open_console` (draft only), `request_change`                                                                   |
| `ssh.`      | `list`, `resolve`, `diagnose`, `browse`, `read`, `stat`, `tail`, `diff`, `job`           | `execute`, `run`, `cancel`, `upload`, `download`, `apply`                                                       |
| `browser.`  | `list`, `snapshot`, `inspect`, `screenshot`, `diagnostics`, `performance`, `annotations` | `open`, `click`, `hover`, `type`, `select`, `scroll`, `key`, `drag`, `emulate`, `resolve`, `navigate`, `reload` |

On macOS, `node script/agent-replay.mjs --phase=10 ide-420` extends the editor replay with an isolated SQLite file and an ACP peer. Use `node script/check-browser-resource.mjs --gpui` for a separate local browser and TSX replay with a matching installed runtime. These tests use synthetic data.

### Add an IDE tool or action {#add-ide-tool}

Start with the [migration table](./agent-tool-migration.md). If you need the live editor, follow `selection` and `replace`. For an independently shared asset, follow `database.catalog` from `agent_servers/src/resources.rs` to `database_ui/src/integration.rs`.

1. Extend the appropriate versioned action list, input validation and result schema in `code.rs` or `resources.rs`. Classify changes and process execution explicitly. Reject extra fields, caller-supplied identities, arbitrary paths outside the grant and stale references. Keep credentials inside the owning service.
2. In `code/binding.rs`, validate the root thread, project, mode and current selection. Prepare a preview against the actual document versions. For a resource, use `Target::share`, retain its `Grant` in the owning panel and check `Call::validate` again after asynchronous work. Recheck approval before dispatch and the permit before releasing the reply. Never replay an uncertain write.
3. For a new tool name, update discovery and dispatch together. Follow `native/codex.rs` for dynamic tools, `native/runtime.rs` and `native/host.mjs` for SDK schemas, `native/claude.mjs` and `native/opencode_ide.mjs` for MCP identity checks, and `native/ide.rs` plus `native/ide/acp.rs` for the ACP relay. Keep the terminal relay limited to the overview.
4. Add the preview, reason for denial, stop-sharing action and accessible labels to the existing GPUI views. Extend `native/fixtures/code-contract.json` for actions that require a selection reference, or `resources/tests.rs` for grants. Exercise approval, refusal, revocation while waiting, replay after reconnect and a second session. Check the actual editor, service or disk separately from the transport test.

### Exercise SSH against loopback Linux

Run the following from the workspace root with Node, Docker, OpenSSH and the local `testcontainers/sshd:1.3.0` image. Each ignored integration case needs its own test process and test data directory. The helper generates temporary authentication material, publishes a loopback port and checks container ownership before cleanup. It never reads the operator's SSH profile.

```sh
export LUMA_SSH_FIXTURE_DIR="$(node script/ssh-fixture.mjs start)"
trap 'node script/ssh-fixture.mjs stop "$LUMA_SSH_FIXTURE_DIR"' EXIT
cargo test --locked -p server_ui --lib --no-run
node script/ssh-fixture.mjs refresh
cargo test --locked -p server_ui --lib cold_start_native_composer -- --ignored --nocapture
node script/ssh-fixture.mjs counts
LUMA_SSH_FIRST_USE=1 cargo test --locked -p server_ui --lib cold_start_resolves -- --ignored --nocapture
LUMA_SSH_CONCURRENT=1 cargo test --locked -p server_ui --lib cold_start_resolves -- --ignored --nocapture
LUMA_SSH_OPERATIONS=long cargo test --locked -p server_ui --lib cold_start_resolves -- --ignored --nocapture
cargo test --locked -p server_ui --lib ssh_agent_reviews_changes_and_uploads -- --ignored --nocapture
cargo test --locked -p server_core --lib isolated_linux_sftp_relay_and_recovery -- --ignored --nocapture
```

The native composer case sends typed Chinese input through the GPUI chat, a simulated OpenCode driver and the real SSH subsystem. It checks tool registration, delivery, focus, redaction and server evidence. Inspect the counter deltas and confirm each filter ran one test. The other cases exercise typed resource requests, local approval and revocation, a job that runs longer than 85 seconds, and file operations. The Linux fixture has no systemd. A failed service check can validate an approved file rollback but cannot demonstrate a healthy production reload.

Use separate fixtures started with `start command` and `start sftp` for capability tests. Use `start inode` with `cold_start_resolves` to verify a Java write error against a real, isolated 64-inode tmpfs. The mount has free data blocks but no available inodes. A second SFTP fixture in `LUMA_SSH_RELAY_FIXTURE_DIR` exercises independent server identities. On macOS, set `VISUAL_TEST_OUTPUT_DIR` and point `LUMA_SSH_ASKPASS_EXE` to the built desktop binary. Run `servers_visual` and `isolated_ssh_resource_review` one at a time. Enable `LUMA_SSH_VISUAL_TRANSFERS=1` and `LUMA_SSH_VISUAL_WORKSPACE=1` for the extended matrix. Run `password_login_and_agent_access` with a dedicated `start password` fixture. Stop each fixture separately.

## Verify changes {#verify}

Run from the repository root with Node.js 22 or newer for the protocol fixtures. Use Node.js 24 for the replay scripts. The Rust protocol fixtures use a local Node process. The default JavaScript tests inject SDK doubles.

```sh
cargo test --locked -p agent_servers --lib native::
cargo test --locked -p ide_ai -p agent_settings -p settings_content --lib
cargo test --locked -p agent_ui -p acp_thread -p sidebar -p ui -p settings_ui --lib
node --test crates/agent_servers/src/native/*.test.mjs
node script/check-i18n.mjs
cargo build --locked -p zed --bin zed
```

Run `cargo test --locked -p agent_servers --lib` to include ACP, editor transactions, session state and resource policy tests.

For an offscreen macOS replay, build the visual runner and run the retirement check against both unstripped binaries. The complete replay includes the [editor fixture prerequisites](#editor-service). To inspect history and the handoff draft alone, append `legacy-420` to the last command. The script prints a fresh output folder with `run.json`, frame timestamps and screenshots.

```sh
cargo build --locked -p zed --bin zed-visual-test-runner --features visual-tests
node script/check-agent-retirement.mjs target/debug/zed target/debug/zed-visual-test-runner
node script/agent-replay.mjs --phase=12
```

Check the local resource handlers separately. The SSH case needs macOS with `/usr/libexec/sftp-server`. The browser replay needs the [browser runtime](../browser.md#setup) and `tsc` on `PATH`. Set `LUMA_BROWSER_RUNTIME` to the absolute Electron version folder. The example uses the default macOS location. These checks use temporary data and a local development page.

```sh
cargo test --locked -p database_core -p database_ui --features database_ui/test-support --lib --test workbench
cargo test --locked -p server_ui --lib ops::tests::ssh_resources_are_isolated_on_a_real_sftp_subsystem -- --exact
LUMA_BROWSER_RUNTIME="$HOME/Library/Application Support/Luma/browser/45.7.0" LUMA_REBUILD_PHASE=12 node script/check-browser-resource.mjs --gpui
```

On macOS, run the Claude contracts and local Messages service in an isolated home. Supply the directory containing an existing pinned npm installation as the last argument to reuse it. Running without an argument installs into a temporary folder. The check verifies the version, the platform binary against the distribution manifest and the SDK methods used by the adapter.

```sh
node script/check-claude-session.mjs
```

On macOS, `node script/check-opencode-session.mjs` checks the CLI on PATH, verifies the matching package contracts and runs the isolated OpenCode tests against a loopback model. Set `LUMA_TEST_OPENCODE_EXECUTABLE` to select another supported CLI. An optional directory argument reuses an installation containing the corresponding `node_modules`.

To exercise both real SDKs against local deterministic model servers on macOS or Linux, install OpenCode 2 first. The npm install needs registry access. The tests use temporary homes and synthetic credentials. The Claude test runs a local stdio MCP server. The OpenCode test performs an approved write inside its temporary project and reads it back.

```sh
work=$(mktemp -d)
node_exe=$(command -v node)
opencode_exe=$(command -v opencode)
version=$("$opencode_exe" --version | sed 's/^opencode v//')
case "$version" in
  2.4.4|2.6.4|2.6.7) ;;
  *) echo "Use a supported OpenCode 2 release"; exit 1 ;;
esac
cp crates/agent_servers/src/native/*.mjs "$work/"
(
  cd "$work" || exit 1
  npm install --ignore-scripts --save-exact --no-audit --no-fund @anthropic-ai/claude-agent-sdk@0.3.358 "@opencode/client@$version"
  env -i HOME="$work" TMPDIR="$work" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
    LUMA_TEST_CLAUDE_SDK=1 LUMA_TEST_OPENCODE=1 \
    LUMA_TEST_OPENCODE_EXECUTABLE="$opencode_exe" \
    "$node_exe" --test --test-concurrency=1 claude.test.mjs opencode.test.mjs opencode_ide.test.mjs
)
```

After the npm installation above, use the same temporary folder and an installed Claude CLI on macOS. These tests cover the overview, editor and resource calls, revocation and the separate CLI stdio transport. The OpenCode command runs the equivalent checks against the installed server and CLI. Local model fixtures supply the responses.

```sh
LUMA_TEST_CLAUDE_ROOT="$work" LUMA_TEST_CLAUDE_SDK=1 cargo test --locked -p agent_servers --features e2e --lib real_claude_ -- --ignored --test-threads=1
LUMA_TEST_OPENCODE_ROOT="$work" LUMA_TEST_OPENCODE_EXECUTABLE="$opencode_exe" LUMA_TEST_OPENCODE=1 cargo test --locked -p agent_servers --features e2e --lib real_open_code_ -- --ignored --test-threads=1
```

On macOS, install the native Codex CLI and run the following check to exercise two turns through Luma’s actual transport with a local Responses fixture and a synchronous Stop hook. The first request exercises the granular full-access policy and the second switches back to read-only. The fixture returns only text. An outer `/usr/bin/sandbox-exec` sandbox restricts writes to the temporary directory and limits network access to the loopback server.

```sh
cargo test --locked -p agent_servers --features e2e --lib codex_finishes_two_turns_with_real_stop_hooks
```

Run the Codex editor and resource exchange against the local Responses service. The second command checks that a new App Server process cannot recover resource access by resuming or forking a thread.

```sh
cargo test --locked -p agent_servers --features e2e --lib real_app_server_ -- --test-threads=1
node script/check-resource-resume.mjs
```

For a macOS offscreen UI run with a simulated Codex process, use the visual test binary. Set `LUMA_NATIVE_GALLERY=1` to check immediate follow-up, image previews, the permission picker, thread menus and history replay. Repeat with `LUMA_NATIVE_SIGNED_OUT=1` to inspect the sign-in prompt. Set `LUMA_NATIVE_DETAILS=1` to exercise image input, a missing terminal notification, the resizable inspector, menus and runtime settings. Add `LUMA_NATIVE_LIGHT=1` to check Luma Light.

```sh
cargo build --locked -p zed --bin zed-visual-test-runner --features visual-tests
work=$(mktemp -d)
env -i HOME="$work" TMPDIR="$work" USER=test LOGNAME=test PATH=/usr/bin:/bin LANG=en_US.UTF-8 \
  ZED_STATELESS=1 LUMA_NATIVE_VISUAL="$work/screens" "$PWD/target/debug/zed-visual-test-runner"
```

Live account consent, paid model access, OAuth refresh, organizational policy and platform-specific process cleanup need separate verification.

## Check ACP interoperability on macOS {#acp-interop}

Install OpenCode 2.4.4 or 2.6.7. The test starts the installed ACP agent, passes the built desktop binary as a stdio server, and uses a loopback model in a temporary home. It checks an approved read, revocation while waiting, a later denial and history reopening. The terminal checks also require Codex CLI and Claude Code.

```sh
cargo build --locked -p zed --bin zed
LUMA_TEST_ACP_RELAY="$PWD/target/debug/zed" LUMA_TEST_OPENCODE_EXECUTABLE="$(command -v opencode)" cargo test --locked -p agent_servers --features e2e --lib real_acp -- --ignored --test-threads=1 --nocapture
LUMA_TEST_OPENCODE_EXECUTABLE="$(command -v opencode)" cargo test --locked -p agent_servers --features e2e --lib native::ide::terminal:: -- --include-ignored --test-threads=1
```
