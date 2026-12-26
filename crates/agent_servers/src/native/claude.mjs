import { randomUUID } from "node:crypto";
import { realpath } from "node:fs/promises";
import { isAbsolute } from "node:path";
import { Readable } from "node:stream";

const sessionPattern = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
const sensitiveField = /auth|account|api_?key|secret|password|credential|cookie|headers|signature|token$/i;
const omittedField = /^(?:env|data|partial_json|tool_use_result|errors?|stderr|questions|answers|annotations|requestedSchema)$/i;
const privateLabel = /password|passphrase|api[ _-]?key|credential|private[ _-]?key|access[ _-]?token|refresh[ _-]?token|client[ _-]?secret|\b(?:secret|token|otp|pin)\b|密码|口令|密钥|令牌|验证码/i;
const rejectedStates = new Set(["cancelled", "discarded", "refused"]);
const supportedImages = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);
const toolKinds = new Map([
  ["Bash", "execute"], ["PowerShell", "execute"],
  ["Write", "edit"], ["Edit", "edit"], ["MultiEdit", "edit"], ["NotebookEdit", "edit"],
  ["Read", "read"], ["WebFetch", "read"],
  ["Glob", "search"], ["Grep", "search"], ["WebSearch", "search"],
]);

function claudeContent(content) {
  if (!Array.isArray(content) || !content.length) throw new Error("Empty Claude message.");
  return content.map(block => {
    if (block?.type === "text" && typeof block.text === "string") {
      return { type: "text", text: block.text };
    }
    if (block?.type === "image" && supportedImages.has(block.mimeType)
      && typeof block.data === "string" && block.data.length && /^[A-Za-z0-9+/]+={0,2}$/.test(block.data)) {
      return { type: "image", source: { type: "base64", media_type: block.mimeType, data: block.data } };
    }
    throw new Error("Unsupported Claude message content.");
  });
}

// The SDK echoes inputs, process output and full API failures in multiple envelopes.
// Scrub before projection so the same policy covers history and live extensions.
function sanitize(value, depth = 0, omitLinks = false) {
  if (depth > 16) return "[omitted]";
  if (typeof value === "string") {
    return value.replaceAll(process.env.ANTHROPIC_API_KEY, "[redacted]")
      .replace(/\b(?:Bearer\s+|sk-ant-)[\w.+/=-]+/gi, "[redacted]")
      .replace(/([?&](?:[^=&\s]*(?:token|key|secret|password|signature)|code)=)[^&#\s]*/gi, "$1[redacted]")
      .replace(/(https?:\/\/)[^/\s]+@/gi, "$1[redacted]@");
  }
  if (Array.isArray(value)) return value.map(item => sanitize(item, depth + 1, omitLinks));
  if (!value || typeof value !== "object") return value;
  const entries = [];
  for (const [key, item] of Object.entries(value)) {
    if (sensitiveField.test(key) || omittedField.test(key) || (omitLinks && /(?:url|uri)$/i.test(key))) continue;
    entries.push([key, sanitize(item, depth + 1, omitLinks)]);
  }
  return Object.fromEntries(entries);
}

function toolEvent(id, title, input) {
  const path = input?.file_path ?? input?.notebook_path ?? input?.path;
  return {
    type: "tool", id, title, kind: toolKinds.get(title) ?? "other", status: "running",
    ...(typeof path === "string" ? { path } : {}),
    ...(typeof input?.command === "string" ? { output: input.command } : {}),
  };
}

// Only an actual image block may reintroduce base64 after sanitization.
// Never put the unsanitized envelope into raw or a tool's text summary.
function projectedImage(block) {
  const source = block?.source;
  if (source?.type === "base64" && supportedImages.has(source.media_type) &&
      typeof source.data === "string" && source.data.length <= 16 * 1024 * 1024) {
    return { type: "image", mimeType: source.media_type, data: source.data };
  }
  return { type: "unavailableImage" };
}

function outputText(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content.filter(block => block.type !== "image").map(block => block.text).filter(Boolean).join("\n");
}

// The SDK wraps some interrupted streams and API failures in a success envelope.
function resultStatus(message) {
  if (["aborted_tools", "aborted_streaming"].includes(message.terminal_reason)) return "interrupted";
  if (message.subtype !== "success" || message.is_error || message.api_error_status >= 400) return "failed";
  if (message.terminal_reason && !["completed", "conversation_ended"].includes(message.terminal_reason)) return "failed";
  return "completed";
}

function createProjection() {
  const tools = new Map();
  const privateTools = new Set();
  let stream;
  let latestModel;
  let latestUsage;
  let hasText = false;

  function project(message, replay, send) {
    if (message.type === "auth_status" || message.type === "prompt_suggestion") return;
    const failed = message.error || (message.type === "result" && resultStatus(message) !== "completed");
    const raw = failed
      ? { type: message.type, subtype: message.subtype, uuid: message.uuid, is_error: true }
      : sanitize(message, 0, true);
    let dispatched = false;
    function push(event) {
      send(dispatched ? event : { ...event, raw });
      dispatched = true;
      if (event.type === "text") hasText = true;
    }
    const parent = raw.parent_tool_use_id ?? "";
    const body = raw.message;
    if (raw.type === "user" && Array.isArray(body?.content)) {
      // AskUserQuestion echoes the entire form and answers in its tool_result,
      // including on history replay. Keep only the tool's identity and status.
      for (const block of body.content) {
        if (block.type === "tool_result" && privateTools.has(block.tool_use_id)) delete block.content;
      }
    }
    if (raw.type === "stream_event" && !parent) {
      const event = raw.event;
      if (event.type === "message_start") {
        stream = { id: event.message.id, blocks: new Map() };
        latestModel = event.message.model;
        latestUsage = event.message.usage;
      } else if (event.type === "message_delta" && event.usage) {
        latestUsage = { ...latestUsage, ...event.usage };
      }
      if (stream && event.type === "content_block_delta") {
        const delta = event.delta;
        const text = delta.type === "text_delta" ? delta.text
          : delta.type === "thinking_delta" ? delta.thinking : null;
        if (text) {
          const type = delta.type === "text_delta" ? "text" : "thought";
          const block = stream.blocks.get(event.index) ?? { index: event.index, type, text: "" };
          block.text += text;
          stream.blocks.set(event.index, block);
          push({ type, text, id: `${stream.id}:${event.index}` });
        }
      }
    } else if (raw.type === "assistant" && Array.isArray(body?.content)) {
      if (!parent && body.usage && (!latestUsage || stream?.id !== body.id)) {
        latestModel = body.model;
        latestUsage = body.usage;
      }
      for (const [index, block] of body.content.entries()) {
        if (block.type === "tool_use") {
          const tool = toolEvent(block.id, block.name, block.input);
          if (tool.title === "AskUserQuestion") privateTools.add(tool.id);
          tools.set(tool.id, tool);
          push(tool);
        } else if (!parent && block.type === "image") {
          push({ type: "message", role: "assistant", id: raw.uuid + ":" + index,
            content: [projectedImage(message.message?.content?.[index])] });
        } else if (!parent && (block.type === "text" || block.type === "thinking")) {
          const type = block.type === "text" ? "text" : "thought";
          const text = block.text ?? block.thinking;
          // The CLI usually emits a one-block snapshot at each block stop,
          // so its array index isn't necessarily the streaming block index.
          let suffix = text;
          let id = `${raw.uuid}:${index}`;
          if (stream && stream.id === body.id) {
            const part = body.content.length > 1 ? stream.blocks.get(index)
              : [...stream.blocks.values()].find(item => !item.done && item.type === type);
            if (part?.type === type && text.startsWith(part.text)) {
              suffix = text.slice(part.text.length);
              id = `${stream.id}:${part.index}`;
              part.done = true;
              part.text = text;
            }
          }
          if (suffix) push({
            type, text: suffix, id,
          });
        }
      }
    } else if (raw.type === "user") {
      if (replay && !parent && !raw.isSynthetic) {
        const text = outputText(body?.content);
        if (text === "[Request interrupted by user]" || text === "[Request interrupted by user for tool use]") {
          push({ type: "extension", title: text });
        } else if (Array.isArray(body?.content) && body.content.some(block => block.type === "image")) {
          const content = body.content.flatMap((block, index) => {
            if (block.type === "image") return [projectedImage(message.message?.content?.[index])];
            return block.type === "text" && typeof block.text === "string" ? [{ type:"text", text:block.text }] : [];
          });
          push({ type: "message", role: "user", id: raw.uuid, content });
        } else if (text) {
          push({ type: "user", text, id: raw.uuid });
        }
      }
      if (Array.isArray(body?.content)) {
        for (const [index, block] of body.content.entries()) {
          if (block.type !== "tool_result") continue;
          const id = block.tool_use_id;
          const tool = tools.get(id) ?? toolEvent(id, "Claude");
          const images = Array.isArray(block.content) && !privateTools.has(id)
            ? block.content.flatMap((part, offset) => part.type === "image"
              ? [projectedImage(message.message?.content?.[index]?.content?.[offset])] : [])
            : [];
          push({ ...tool, status: block.is_error ? "failed" : "completed", output: outputText(block.content),
            ...(images.length ? { images } : {}) });
          tools.delete(id);
        }
      }
    } else if (raw.type === "tool_progress") {
      const tool = tools.get(raw.tool_use_id) ?? toolEvent(raw.tool_use_id, raw.tool_name);
      push(tool);
    } else if (raw.type === "system") {
      if (raw.subtype === "compact_boundary" || body?.subtype === "compact_boundary") {
        push({ type: "compaction", text: "Claude compacted the conversation." });
      } else if (raw.status === "compacting" || raw.compact_result === "failed") {
        push({ type: "extension", title: raw.compact_result === "failed" ? "Compaction failed." : "Compacting…" });
      } else if (raw.subtype === "local_command_output" && raw.content) {
        push({ type: "text", text: raw.content, id: raw.uuid });
      } else if (raw.subtype === "task_started" || raw.subtype === "task_notification") {
        const id = `task:${raw.task_id}`;
        const task = tools.get(id) ?? toolEvent(id, raw.description || "Claude task");
        if (raw.subtype === "task_started") {
          tools.set(id, task);
          push(task);
        } else {
          tools.delete(id);
          push({ ...task, status: raw.status === "completed" ? "completed" : "failed", output: raw.summary });
        }
      } else if (raw.subtype === "session_writes_lost") {
        push({ type: "extension", title: "Claude could not save session data." });
      }
    } else if (raw.type === "result" && !failed) {
      if (!hasText && raw.result) push({ type: "text", text: raw.result, id: raw.uuid });
      if (raw.usage) {
        const usage = latestUsage ?? raw.usage;
        const used = (usage.input_tokens ?? 0) + (usage.output_tokens ?? 0)
          + (usage.cache_read_input_tokens ?? 0) + (usage.cache_creation_input_tokens ?? 0);
        push({
          type: "usage", used, total: raw.modelUsage?.[latestModel]?.contextWindow,
          input: raw.usage.input_tokens, output: raw.usage.output_tokens,
        });
      }
    }
    if (!dispatched) push({ type: "raw" });
  }
  return { project, tools, privateTools };
}

function nonempty(value) {
  return typeof value === "string" && value.trim().length > 0;
}

function privateInput(field) {
  return field?.isSecret || field?.hidden || field?.secret || field?.writeOnly
    || ["password", "secret", "token"].includes(field?.format);
}

function questionSchema(questions) {
  if (!Array.isArray(questions) || !questions.length || questions.length > 4) return;
  const properties = {};
  const seen = new Set();
  for (const [index, item] of questions.entries()) {
    if (!nonempty(item?.question) || seen.has(item.question) || !nonempty(item.header) || privateInput(item)
      || privateLabel.test(item.question) || privateLabel.test(item.header)
      || !Array.isArray(item.options) || item.options.length < 2 || item.options.length > 4
      || (item.multiSelect != null && typeof item.multiSelect !== "boolean")) return;
    seen.add(item.question);
    const choices = [];
    for (const option of item.options) {
      if (!nonempty(option?.label) || choices.some(choice => choice.const === option.label)
        || typeof option.description !== "string" || (option.preview != null && typeof option.preview !== "string")) return;
      choices.push({
        const: option.label, title: option.label,
        description: [option.description, option.preview].filter(Boolean).join("\n\n"),
      });
    }
    properties[`question_${index}`] = {
      title: item.header, description: item.question, "x-luma-custom": true,
      ...(item.multiSelect
        ? { type: "array", items: { anyOf: choices }, minItems: 1, maxItems: choices.length + 1 }
        : { type: "string", oneOf: choices }),
    };
  }
  return { type: "object", properties, required: Object.keys(properties) };
}

function mcpSchema(schema) {
  if (schema?.type !== "object" || privateLabel.test(schema.title) || privateLabel.test(schema.description)
    || !schema.properties || Array.isArray(schema.properties)
    || typeof schema.properties !== "object") return;
  const entries = [];
  for (const [name, field] of Object.entries(schema.properties)) {
    if (!nonempty(name) || privateLabel.test(name) || privateLabel.test(field?.title) || privateLabel.test(field?.description)
      || privateInput(field) || field?.["x-luma-custom"]
      || !["string", "array", "boolean", "integer", "number"].includes(field?.type)) return;
    const multiple = field.type === "array";
    const choice = multiple ? field.items : field;
    if (!choice || (multiple && !Array.isArray(choice.enum) && !Array.isArray(choice.anyOf))) return;
    let normalized = choice;
    if (choice.enumNames != null) {
      const { enumNames, enum: values, ...rest } = choice;
      if (!Array.isArray(enumNames) || !Array.isArray(values) || values.length !== enumNames.length
        || !values.every(nonempty) || !enumNames.every(nonempty) || choice.oneOf || choice.anyOf) return;
      const choices = values.map((value, index) => ({ const: value, title: enumNames[index] }));
      normalized = { ...rest, [multiple ? "anyOf" : "oneOf"]: choices };
    } else if (multiple && choice.enum && choice.type == null) {
      normalized = { ...choice, type: "string" };
    }
    entries.push([name, multiple ? { ...field, items: normalized } : normalized]);
  }
  if (!entries.length || entries.length > 64) return;
  return { ...schema, properties: Object.fromEntries(entries) };
}

function validAnswers(schema, content) {
  if (!content || typeof content !== "object" || Array.isArray(content)) return false;
  if (schema.required && (!Array.isArray(schema.required)
    || schema.required.some(key => !Object.hasOwn(content, key)))) return false;
  for (const [name, answer] of Object.entries(content)) {
    if (!Object.hasOwn(schema.properties, name)) return false;
    const field = schema.properties[name];
    if (field.type === "boolean") {
      if (typeof answer !== "boolean") return false;
    } else if (field.type === "integer" || field.type === "number") {
      if (!Number.isFinite(answer) || (field.type === "integer" && !Number.isSafeInteger(answer))
        || answer < field.minimum || answer > field.maximum) return false;
    } else {
      const multiple = field.type === "array";
      const values = multiple ? answer : [answer];
      if (!Array.isArray(values) || new Set(values).size !== values.length
        || values.length < field.minItems || values.length > field.maxItems) return false;
      const choice = multiple ? field.items : field;
      const options = choice.enum ?? (choice.oneOf ?? choice.anyOf)?.map(item => item.const);
      let custom = 0;
      for (const value of values) {
        if (typeof value !== "string") return false;
        if (field.minLength != null || field.maxLength != null) {
          const length = [...value].length;
          if (length < field.minLength || length > field.maxLength) return false;
        }
        if (options && !options.includes(value) && (!field["x-luma-custom"] || !nonempty(value) || ++custom > 1)) return false;
      }
    }
  }
  return true;
}

async function loadClaudeSession(sdk, cwd, sessionId, fork) {
  if (!fork && sessionId == null) return { sessionId: randomUUID(), history: [] };
  const dir = await realpath(cwd);
  async function verify(id) {
    if (typeof id !== "string" || !sessionPattern.test(id)) throw new Error("Invalid Claude session.");
    const info = await sdk.getSessionInfo(id, { dir });
    if (info?.sessionId !== id || !info.cwd || await realpath(info.cwd) !== dir) {
      throw new Error("Invalid Claude workspace.");
    }
  }
  await verify(sessionId);
  if (fork) {
    const branch = await sdk.forkSession(sessionId, { dir });
    if (branch.sessionId === sessionId) throw new Error("Invalid Claude branch.");
    sessionId = branch.sessionId;
    await verify(sessionId);
  }
  const messages = await sdk.getSessionMessages(sessionId, { dir, includeSystemMessages: true });
  if (!messages.length) throw new Error("Claude session unavailable.");
  const history = [];
  const projection = createProjection();
  for (const message of messages) {
    if (message.session_id !== sessionId) throw new Error("Invalid Claude history.");
    projection.project(message, true, event => history.push(event));
  }
  return { sessionId, history };
}

function claudeEnvironment() {
  const env = {};
  for (const name of [
    "HOME", "USER", "PATH", "LANG", "TMPDIR", "TEMP", "TMP", "SystemRoot", "USERPROFILE",
    "APPDATA", "LOCALAPPDATA", "PATHEXT", "ComSpec", "CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY",
  ]) {
    if (process.env[name]) env[name] = process.env[name];
  }
  if (!env.ANTHROPIC_API_KEY?.trim()) throw new Error("Claude requires ANTHROPIC_API_KEY.");
  if (!isAbsolute(env.CLAUDE_CONFIG_DIR ?? "")) throw new Error("Claude requires an isolated configuration directory.");
  return {
    ...env,
    CLAUDE_CODE_SUBPROCESS_ENV_SCRUB: "1",
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    CLAUDE_CODE_RESUME_INTERRUPTED_TURN: "0",
  };
}

function verifyClaudeAccount(account) {
  if (account?.apiKeySource !== "ANTHROPIC_API_KEY" || account.apiProvider !== "firstParty"
    || (account.tokenSource && account.tokenSource !== "none")) {
    throw new Error("Unsupported Claude account.");
  }
}

export async function diagnose({ cwd }, sdk) {
  sdk ??= await import("@anthropic-ai/claude-agent-sdk");
  // Use a stream with no user messages so initialization cannot start a turn.
  const input = new Readable({ objectMode: true, read() {} });
  let runtime;
  try {
    runtime = sdk.query({
      prompt: input,
      options: {
        cwd, env: claudeEnvironment(), persistSession: false, settingSources: [],
        tools: [], mcpServers: {}, strictMcpConfig: true, promptSuggestions: false,
      },
    });
    const init = await runtime.initializationResult();
    verifyClaudeAccount(init.account);
    const models = await runtime.supportedModels();
    return {
      version: init.claude_code_version,
      model: models.find(item => item.value === "default")?.value,
      models: models.length,
    };
  } finally {
    input.push(null);
    runtime?.close();
  }
}

export async function createDriver({ cwd, sessionId, fork, emit, approve, ask, disconnected, promptSuggestions = false }, sdk) {
  const env = claudeEnvironment();
  const resume = sessionId != null;
  try {
    sdk ??= await import("@anthropic-ai/claude-agent-sdk");
  } catch {
    throw new Error("Claude Agent SDK unavailable.");
  }
  let session;
  try {
    session = await loadClaudeSession(sdk, cwd, sessionId, fork);
    sessionId = session.sessionId;
  } catch {
    throw new Error("Cannot open this Claude session in this workspace.");
  }
  const input = new Readable({ objectMode: true, read() {} });
  let runtime;
  let active;
  let suggestionTarget;
  let closed = false;

  function decline(turn) {
    if (turn?.sent && turn === active && !turn.abort.signal.aborted) {
      emit({ type: "extension", title: "Claude · Unsupported interactive request declined", turnId: turn.id });
    }
    return { action: "decline" };
  }

  async function askForm({ id, message, schema }, options) {
    const turn = active;
    if (!turn?.sent || turn.waitingForSegment || !options?.signal || turn.abort.signal.aborted
      || options.signal.aborted || turn.forms.has(id)) return { action: "cancel" };
    if (!ask || !nonempty(id) || !schema || !nonempty(message)) return decline(turn);
    turn.forms.add(id);
    const signal = AbortSignal.any([turn.abort.signal, turn.segment.signal, options.signal]);
    let cancel;
    try {
      const cancelled = new Promise(resolve => {
        cancel = () => resolve({ action: "cancel" });
        signal.addEventListener("abort", cancel, { once: true });
      });
      const response = await Promise.race([ask({ id, message, schema }, signal), cancelled]);
      if (active !== turn || signal.aborted || response?.action === "cancel") return { action: "cancel" };
      if (response?.action === "decline") return { action: "decline" };
      if (response?.action === "accept" && validAnswers(schema, response.content)) {
        return { action: "accept", content: response.content };
      }
      return decline(turn);
    } catch {
      return decline(turn);
    } finally {
      signal.removeEventListener("abort", cancel);
    }
  }

  async function onElicitation(request, options) {
    // URL elicitation can also be echoed by the server in an error result
    // after we decline it. Mark the corresponding tool before checking mode.
    if (active && nonempty(request?.serverName)) {
      for (const [id, tool] of active.projection.tools) {
        if (tool.title.startsWith(`mcp__${request.serverName}__`)) active.projection.privateTools.add(id);
      }
    }
    if (!request || request.url != null || (request.mode != null && request.mode !== "form")
      || !nonempty(request.serverName) || !nonempty(request.message)) return decline(active);
    const schema = mcpSchema(request.requestedSchema);
    if (!schema || [request.message, request.title, request.description].some(text => privateLabel.test(text))) return decline(active);
    const message = [`MCP · ${request.serverName}`, request.title, request.message, request.description]
      .filter(nonempty).join("\n");
    return askForm({ id: options?.requestId, message, schema }, options);
  }

  async function onUserDialog(request, options) {
    if (request?.dialogKind !== "resume_return") {
      decline(active);
      return { behavior: "cancelled" };
    }
    const { sessionAgeMinutes, estimatedTokens } = request.payload ?? {};
    const details = [
      Number.isFinite(sessionAgeMinutes) && `${Math.floor(sessionAgeMinutes)} min`,
      Number.isFinite(estimatedTokens) && `${Math.floor(estimatedTokens)} tokens`,
    ].filter(Boolean).join(" · ");
    const schema = {
      type: "object", required: ["history"], properties: {
        history: { type: "string", title: "Resume session", oneOf: [
          { const: "compact", title: "Summarize the conversation" },
          { const: "continue", title: "Keep the full conversation" },
          { const: "never", title: "Keep the full conversation and do not ask again" },
        ] },
      },
    };
    const message = ["Claude · Resume session", details].filter(Boolean).join("\n");
    const answer = await askForm({ id: options?.requestId, message, schema }, options);
    return answer.action === "accept" ? { behavior: "completed", result: answer.content.history }
      : { behavior: "cancelled" };
  }

  async function canUseTool(name, args, options) {
    const denied = { behavior: "deny", message: "Permission denied." };
    const turn = active;
    const id = options?.toolUseID;
    if (!turn?.sent || !id || turn.abort.signal.aborted || !options.signal || options.signal.aborted
      || turn.requests.has(id) || turn.waitingForSegment
      || turn.projection.tools.get(id)?.title !== name) return denied;
    turn.requests.add(id);
    const signal = AbortSignal.any([turn.abort.signal, turn.segment.signal, options.signal]);
    if (name === "AskUserQuestion") {
      const schema = questionSchema(args?.questions);
      const result = await askForm({
        id: options.requestId ?? id, message: "Claude · Questions", schema,
      }, options);
      if (result.action !== "accept" || signal.aborted || turn.projection.tools.get(id)?.title !== name) {
        return { behavior: "deny", message: "Question cancelled or unavailable." };
      }
      // SDK answers are keyed by the exact question, with a comma-separated
      // string even when the renderer presented a typed multiple choice.
      const answers = Object.fromEntries(args.questions.map(({ question }, index) => {
        const value = result.content[schema.required[index]];
        return [question, Array.isArray(value) ? value.join(", ") : value];
      }));
      return { behavior: "allow", updatedInput: { questions: args.questions, answers }, toolUseID: id };
    }
    const detail = JSON.stringify(sanitize({
      input: args, description: options.description, reason: options.decisionReason, blockedPath: options.blockedPath,
      agent: options.agentID, server: options.mcpServer,
    }), null, 2);
    try {
      const allowed = await approve({ id, title: sanitize(options.title || name), detail }, signal);
      if (allowed === true && active === turn && !signal.aborted && turn.projection.tools.get(id)?.title === name) {
        return { behavior: "allow", updatedInput: args };
      }
    } catch {
      return denied;
    }
    return denied;
  }

  function settleSteer(turn, consumed) {
    const pending = turn.pending;
    if (!pending) return;
    turn.pending = undefined;
    clearTimeout(pending.timer);
    if (consumed) {
      pending.resolve();
    } else {
      turn.outstanding.delete(pending.id);
      pending.reject(new Error("Claude did not confirm reading the message."));
    }
  }

  function finish(turn, error) {
    if (turn !== active) return;
    active = undefined;
    clearTimeout(turn.timer);
    settleSteer(turn, false);
    const interrupted = turn.abort.signal.aborted;
    turn.abort.abort();
    if (error && !interrupted) turn.reject(new Error(error));
    else turn.resolve(interrupted ? "interrupted" : "completed");
  }

  function shutdown(error) {
    if (closed) return;
    closed = true;
    suggestionTarget = undefined;
    if (active) finish(active, error);
    runtime?.close();
    input.push(null);
    disconnected?.();
  }

  let init;
  let models;
  let commands;
  try {
    runtime = sdk.query({
      prompt: input,
      options: {
        cwd, env, ...(resume ? { resume: sessionId } : { sessionId }),
        systemPrompt: { type: "preset", preset: "claude_code" },
        // Only the host's dedicated config may supply settings, hooks and MCP.
        settingSources: ["user"], skills: "all", permissionMode: "default", canUseTool,
        onElicitation, onUserDialog, supportedDialogKinds: ask ? ["resume_return"] : [],
        includePartialMessages: true, forwardSubagentText: true, promptSuggestions,
        thinking: { type: "adaptive", display: "summarized" },
        settings: { showThinkingSummaries: true }, settingsDelivery: "initialize",
      },
    });
    init = await runtime.initializationResult();
    verifyClaudeAccount(init.account);
    const catalog = runtime.supportedCommands ? await runtime.supportedCommands() : init.commands ?? [];
    commands = catalog.filter(command => !["login", "logout", "setup-token"].includes(command.name))
      .map(command => ({ name: command.name, description: sanitize(command.description ?? "") }));
    models = (await runtime.supportedModels()).map(model => ({
      id: model.value, name: model.displayName, image: true,
      efforts: model.supportsEffort ? model.supportedEffortLevels ?? [] : [],
      fast: Boolean(model.supportsFastMode && !init.fast_mode_disabled_reason),
    }));
  } catch {
    shutdown();
    throw new Error("Cannot initialize Claude Agent SDK with ANTHROPIC_API_KEY.");
  }

  function handleResult(turn, message, ids) {
    const status = resultStatus(message);
    if (status === "interrupted") turn.abort.abort();
    if (turn.abort.signal.aborted) {
      // A crashed worker can send its result before the interrupt receipt.
      if (turn.interrupting) turn.interruptedResult = true;
      else if (turn.pending) shutdown();
      else finish(turn);
      return;
    }
    if (status === "failed") {
      const failure = "Claude request failed. Check API access, model and usage limits.";
      if (turn.pending || turn.outstanding.size > 1) shutdown(failure);
      else finish(turn, failure);
      return;
    }
    if (!ids.length) {
      if (turn.steered) shutdown("Claude could not identify the completed message.");
      else finish(turn);
      return;
    }
    for (const id of ids) turn.outstanding.delete(id);
    if (!turn.outstanding.size) {
      // SDK suggestions carry a session ID but no turn ID. Only a single,
      // acknowledged human input may own the next post-result message.
      if (turn.suggest && message.session_id === sessionId && ids.length === 1 && ids[0] === turn.id
        && !turn.steered && !message.queued_turn_count && !message.resume_reason && !message.local_command
        && !message.permission_denials?.length && (!message.origin || message.origin.kind === "human")) {
        suggestionTarget = { accept: turn.suggest, expires: Date.now() + 12000 };
      }
      return finish(turn);
    }

    // Even queued_turn_count=0 can precede a second native turn. A UUID in
    // user_message_uuids, not the count, proves which sends this result covers.
    turn.segment.abort();
    turn.segment = new AbortController();
    turn.projection = createProjection();
    turn.waitingForSegment = true;
    if (turn.pending && turn.outstanding.size === 1) {
      turn.pending.timer = setTimeout(() => shutdown("Claude did not confirm the next message."), 15000);
    }
  }

  async function consume() {
    for await (const message of runtime) {
      if (closed) return;
      if (message.type === "prompt_suggestion") {
        const target = suggestionTarget;
        suggestionTarget = undefined;
        if (target && Date.now() < target.expires && !active && message.session_id === sessionId && !message.parent_tool_use_id
          && !message.isReplay && nonempty(message.suggestion) && message.suggestion.length <= 2048
          && sanitize(message.suggestion) === message.suggestion) {
          target.accept(message.suggestion);
        }
        continue;
      }
      if (!active && (["user", "assistant", "stream_event", "result"].includes(message.type)
        || message.subtype === "task_notification" || message.subtype === "task_started")) {
        suggestionTarget = undefined;
      }
      if (message.session_id && message.session_id !== sessionId) {
        shutdown("Claude session changed. Reopen the original session.");
        return;
      }
      if (message.type === "system" && message.subtype === "init"
        && (message.apiKeySource !== "ANTHROPIC_API_KEY" || await realpath(message.cwd) !== await realpath(cwd))) {
        shutdown("Claude changed credentials or workspace.");
        return;
      }
      const turn = active;
      if (!turn?.sent) continue;
      if (message.type === "result" && message.parent_tool_use_id) continue;
      const lifecycle = message.type === "command_lifecycle";
      const ids = Array.isArray(message.user_message_uuids) && message.user_message_uuids.length
        ? message.user_message_uuids : message.user_message_uuid ? [message.user_message_uuid] : [];
      const rootReply = !message.parent_tool_use_id && ["stream_event", "assistant", "result"].includes(message.type);
      if (lifecycle && !turn.outstanding.has(message.command_uuid)) continue;
      if (ids.length && !ids.some(id => turn.outstanding.has(id))) {
        // Only the first frame of a streamed reply is stamped. Quarantine
        // subsequent anonymous deltas until the next matching boundary.
        if (rootReply) turn.foreignStream = message.type !== "result";
        continue;
      }
      if (message.type === "result" && !ids.length && message.origin && message.origin.kind !== "human") continue;
      const started = lifecycle && message.state === "started";
      const echoed = rootReply && ids.length > 0;
      if (lifecycle && message.command_uuid === turn.id && !turn.abort.signal.aborted
        && (rejectedStates.has(message.state) || (message.state === "completed" && !turn.started))) {
        const failure = "Claude did not start the message.";
        if (turn.outstanding.size > 1) shutdown(failure);
        else finish(turn, failure);
        continue;
      }
      if (started || echoed) {
        if (ids.includes(turn.id) || message.command_uuid === turn.id) turn.started = true;
        turn.foreignStream = false;
        turn.waitingForSegment = false;
      }
      if (rootReply && (turn.foreignStream || turn.waitingForSegment) && !turn.abort.signal.aborted) continue;
      if (turn.pending && message.session_id === sessionId && !turn.abort.signal.aborted) {
        const id = turn.pending.id;
        if ((started && message.command_uuid === id) || (echoed && ids.includes(id)
          && !message.error && (message.type !== "result" || resultStatus(message) === "completed"))) {
          settleSteer(turn, true);
          // The host must insert the acknowledged input before the first reply delta.
          await Promise.resolve();
          if (active !== turn) continue;
        } else if (lifecycle && message.command_uuid === id
          && (rejectedStates.has(message.state) || message.state === "completed")) {
          settleSteer(turn, false);
          if (!turn.outstanding.size) finish(turn);
          continue;
        }
      }
      if (turn.abort.signal.aborted && message.type !== "result") continue;
      turn.projection.project(message, false, event => emit({ ...event, turnId: turn.id }));
      if (message.type === "result") handleResult(turn, message, ids);
    }
    shutdown("Claude disconnected. Reopen the session.");
  }
  consume().catch(() => shutdown("Claude disconnected. Reopen the session."));

  async function submit(turn, blocks, settings) {
    if (promptSuggestions) {
      try {
        // null removes our temporary override and respects the user's own opt-out.
        await runtime.applyFlagSettings({ ...settings, promptSuggestionEnabled: turn.suggest ? null : false });
      } catch {
        turn.suggest = undefined;
        await runtime.applyFlagSettings(settings);
      }
    } else {
      await runtime.applyFlagSettings(settings);
    }
    if (turn.abort.signal.aborted) return finish(turn);
    turn.sent = true;
    input.push({
      type: "user", uuid: turn.id, session_id: sessionId, parent_tool_use_id: null,
      message: { role: "user", content: blocks },
    });
  }

  const model = models.find(item => item.id === "default")?.id ?? models[0]?.id;
  const capabilities = [
    "approval", "interrupt", "steer", "resume", "fork", "subagents", "mcp", "skills",
    "image", "terminal", "files", "compaction", "usage", "extensions",
  ];
  if (ask) capabilities.push("questions");
  if (promptSuggestions) capabilities.push("promptSuggestions");
  if (models.length) capabilities.push("model");
  if (models.some(item => item.efforts.length)) capabilities.push("reasoning");
  if (models.some(item => item.fast)) capabilities.push("fast");
  return {
    ...session, model, models, commands, capabilities, version: init.claude_code_version ?? "0.3.353",
    async disableSuggestions() {
      suggestionTarget = undefined;
      if (active) active.suggest = undefined;
      if (promptSuggestions && !closed) await runtime.applyFlagSettings({ promptSuggestionEnabled: false });
    },
    async prompt({ content, model: requested, effort, fast, promptSuggestions: enabled }, suggest) {
      if (closed || active) throw new Error("Claude session is unavailable or busy.");
      suggestionTarget = undefined;
      const selected = models.find(item => item.id === (requested ?? model));
      if ((requested && !selected) || (effort && !selected?.efforts.includes(effort)) || (fast && !selected?.fast)) {
        throw new Error("Unsupported Claude model or reasoning configuration.");
      }
      const blocks = claudeContent(content);
      const id = randomUUID();
      const turn = {
        id, outstanding: new Set([id]), abort: new AbortController(), segment: new AbortController(),
        suggest: promptSuggestions && enabled && typeof suggest === "function" ? suggest : undefined,
        requests: new Set(), forms: new Set(), projection: createProjection(),
      };
      active = turn;
      // Closing the CLI must settle the turn even if its settings RPC never returns.
      return new Promise((resolve, reject) => {
        Object.assign(turn, { resolve, reject });
        submit(turn, blocks, {
          model: selected?.id === "default" ? null : selected?.id,
          effortLevel: effort ?? null, fastMode: Boolean(fast),
        }).catch(() => finish(turn, "Cannot configure Claude for this message."));
      });
    },
    steer({ content }) {
      return new Promise((resolve, reject) => {
        const turn = active;
        if (!turn?.sent || turn.abort.signal.aborted || turn.pending || turn.outstanding.size >= 64) {
          throw new Error("Claude cannot accept another message now.");
        }
        const blocks = claudeContent(content);
        const id = randomUUID();
        turn.steered = true;
        turn.outstanding.add(id);
        turn.pending = { id, resolve, reject };
        // "now" can abort an in-progress tool. "next" allows the CLI to
        // fold this message into the running turn at a safe boundary.
        input.push({
          type: "user", priority: "next", uuid: id, session_id: sessionId, parent_tool_use_id: null,
          message: { role: "user", content: blocks },
        });
      });
    },
    async interrupt() {
      const turn = active;
      if (!turn || turn.abort.signal.aborted) return;
      turn.abort.abort();
      // Query.interrupt() leaves unread input queued, and the CLI can start
      // it before the host receives still_queued. Close before it can drain.
      if (turn.pending) return shutdown();
      turn.timer = setTimeout(() => shutdown(), 5000);
      if (turn.sent) {
        turn.interrupting = true;
        try {
          const receipt = await runtime.interrupt();
          turn.interrupting = false;
          if (active !== turn) return;
          if (!Array.isArray(receipt?.still_queued) || receipt.still_queued.length) shutdown();
          else if (turn.interruptedResult) finish(turn);
        } catch {
          if (active === turn) shutdown();
          throw new Error("Claude interruption failed. Reopen the session.");
        }
      }
    },
    async close() {
      active?.abort.abort();
      shutdown();
    },
  };
}
