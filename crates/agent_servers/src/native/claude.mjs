import { randomUUID } from "node:crypto";
import { realpath } from "node:fs/promises";
import { isAbsolute } from "node:path";
import { Readable } from "node:stream";
import { isDeepStrictEqual } from "node:util";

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

function pendingPrefix(text, marker) {
  if (!marker) return 0;
  let index = text.indexOf(marker[0], Math.max(0, text.length - marker.length));
  while (index !== -1) {
    if (marker.startsWith(text.slice(index))) return text.length - index;
    index = text.indexOf(marker[0], index + 1);
  }
  return 0;
}

// A block may never get a snapshot, so even the first visible delta must be safe.
// Keep only an ambiguous suffix. Once a value is recognized, discard its continuation.
function streamFragment(block, fragment, final = false) {
  let text = (block.pending ?? "") + fragment;
  block.pending = undefined;
  if (block.hidden) {
    text = text.replace(block.hidden, "");
    if (!text) return "";
    block.hidden = undefined;
  }
  if (!text || final) return sanitize(text);
  // Otherwise a full credential ending in e.g. "s" could lose its last byte
  // to the look-ahead for "sk-ant-" before the full match is redacted.
  const key = process.env.ANTHROPIC_API_KEY;
  if (key) text = text.replaceAll(key, "[redacted]");
  const authority = /https?:\/\/[^/\s]*$/i.exec(text);
  const parameter = /[?&](?:[^=&\s]*(?:token|key|secret|password|signature)|code)=[^&#\s]*$/i;
  if (!authority && parameter.test(text)) {
    block.hidden = /^[^&#\s]*/;
  } else if (!authority && /\b(?:Bearer\s+|sk-ant-)[\w.+/=-]+$/i.test(text)) {
    block.hidden = /^[\w.+/=-]*/;
  } else {
    const tail = text.slice(-8).toLowerCase();
    const open = authority ?? /(?:\bBearer\s+|[?&][^=&\s]*)$/i.exec(text);
    const length = Math.max(open?.[0].length ?? 0, pendingPrefix(text, key),
      ...["bearer", "sk-ant-", "http://", "https://"].map(marker => pendingPrefix(tail, marker)));
    if (length) {
      if (length > Math.max(2048, key?.length ?? 0)) {
        block.hidden = authority ? /^[^/\s]*/ : /^[^&#\s]*/;
        return sanitize(text.slice(0, -length)) + "[redacted]";
      }
      block.pending = text.slice(-length);
      text = text.slice(0, -length);
    }
  }
  return sanitize(text);
}

const overview = "luma_project_overview_v1";
const ideName = `mcp__luma__${overview}`;
const resources = "luma_resources_v1";
const resourceName = "mcp__luma__" + resources;
const code = "luma_code_v1";
const codeName = `mcp__luma__${code}`;

function toolEvent(id, title, input, parentId) {
  const path = input?.file_path ?? input?.notebook_path ?? input?.path;
  return {
    type: "tool", id, title, kind: toolKinds.get(title) ?? "other", status: "running",
    ...(parentId ? { parentId } : {}),
    ...(typeof path === "string" ? { path } : {}),
    ...(typeof input?.command === "string" ? { command: input.command } : {}),
    ...(typeof input?.cwd === "string" ? { cwd: input.cwd } : {}),
  };
}

function toolFacts(result) {
  if (!result || typeof result !== "object") return {};
  const { exitCode, cwd, structuredPatch } = result;
  const facts = {};
  if (Number.isSafeInteger(exitCode)) facts.exitCode = exitCode;
  if (nonempty(cwd)) facts.cwd = sanitize(cwd);
  if (Array.isArray(structuredPatch) && structuredPatch.length && structuredPatch.every(hunk =>
    [hunk?.oldStart, hunk?.oldLines, hunk?.newStart, hunk?.newLines].every(Number.isSafeInteger)
    && Array.isArray(hunk.lines) && hunk.lines.every(line => typeof line === "string"))) {
    facts.patch = sanitize(structuredPatch.map(hunk =>
      `@@ -${hunk.oldStart},${hunk.oldLines} +${hunk.newStart},${hunk.newLines} @@\n${hunk.lines.join("\n")}`
    ).join("\n"));
  }
  return facts;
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

function count(value) {
  return Number.isSafeInteger(value) && value >= 0;
}

function metrics(source) {
  const fields = {
    input: source?.input_tokens ?? source?.inputTokens,
    output: source?.output_tokens ?? source?.outputTokens,
    cacheRead: source?.cache_read_input_tokens ?? source?.cacheReadInputTokens,
    cacheWrite: source?.cache_creation_input_tokens ?? source?.cacheCreationInputTokens,
  };
  const result = Object.fromEntries(Object.entries(fields).filter(([, value]) => count(value)));
  if (Number.isFinite(source?.costUSD) && source.costUSD >= 0) result.costUsd = source.costUSD;
  return result;
}

function accounting(message) {
  if (message.type === "rate_limit_event") {
    const info = message.rate_limit_info;
    if (!info || !["allowed", "allowed_warning", "rejected"].includes(info.status)) return;
    const limit = { status: info.status };
    if (count(info.resetsAt)) limit.resetsAt = info.resetsAt;
    if (nonempty(info.rateLimitType)) limit.rateLimitType = sanitize(info.rateLimitType);
    if (Number.isFinite(info.utilization) && info.utilization >= 0) limit.utilization = info.utilization;
    return { type: "accounting", limit };
  }
  const event = { type: "accounting" };
  const turn = metrics(message.usage);
  if (Object.keys(turn).length) event.turn = turn;
  const cumulative = {};
  const models = Object.entries(message.modelUsage ?? {}).map(([name, usage]) => [sanitize(name), metrics(usage)]);
  if (models.length) {
    event.models = Object.fromEntries(models);
    for (const metric of ["input", "output", "cacheRead", "cacheWrite"]) {
      if (!models.every(([, usage]) => count(usage[metric]))) continue;
      const total = models.reduce((sum, [, usage]) => sum + usage[metric], 0);
      if (count(total)) cumulative[metric] = total;
    }
  }
  if (Number.isFinite(message.total_cost_usd) && message.total_cost_usd >= 0) cumulative.costUsd = message.total_cost_usd;
  if (Object.keys(cumulative).length) event.cumulative = cumulative;
  if (event.turn || event.cumulative || event.models) return event;
}

function failureReason(message) {
  const reason = message.terminal_reason ?? message.error ?? message.subtype;
  if (message.api_error_status === 429) return "rate_limit";
  if (message.api_error_status === 401 || message.api_error_status === 403) return "authentication_failed";
  if (message.api_error_status >= 500) return "server_error";
  return typeof reason === "string" && reason !== "success" && /^[a-z_]{1,64}$/.test(reason)
    ? reason : "request_failed";
}

// Never retain a second copy of tool inputs, form answers or a raw API error in the event envelope.
function frameMetadata(message) {
  const raw = { type: message.type, subtype: message.subtype, uuid: message.uuid };
  if (message.type === "stream_event") raw.event = { type: message.event?.type };
  if (message.type === "command_lifecycle") Object.assign(raw, { command_uuid: message.command_uuid, state: message.state });
  if (message.error || message.is_error) raw.is_error = true;
  return sanitize(raw);
}

function createProjection() {
  const tools = new Map();
  const sources = new Map();
  const privateTools = new Set();
  const complete = new Map();
  const streams = new Map();
  const current = new Map();
  const snapshots = new Map();
  const seen = new Set();
  let latestModel;
  let latestUsage;
  let hasText = false;

  function streamFor(parent, id) {
    const key = JSON.stringify([parent, id]);
    if (!streams.has(key)) streams.set(key, { id, blocks: new Map() });
    return streams.get(key);
  }

  function project(message, replay, send) {
    if (["auth_status", "prompt_suggestion"].includes(message.type)) return;
    if (message.type !== "assistant" && message.uuid && seen.has(message.uuid)) return;
    if (message.uuid) seen.add(message.uuid);
    const raw = frameMetadata(message);
    let dispatched = false;
    function push(event) {
      send(dispatched ? event : { ...event, raw });
      dispatched = true;
      if (event.type === "text") hasText = true;
    }
    function append(stream, block, fragment, final = false) {
      const text = streamFragment(block, fragment, final);
      if (!text) return;
      block.text += text;
      push({ type: block.type, text, id: `${stream.id}:${block.index}` });
    }

    const parent = message.parent_tool_use_id ?? "";
    const body = message.message;
    if (message.type === "stream_event") {
      const event = message.event;
      if (event.type === "message_start") {
        current.set(parent, streamFor(parent, event.message.id));
        if (!parent) {
          latestModel = event.message.model;
          latestUsage = event.message.usage;
        }
      } else if (!parent && event.type === "message_delta" && event.usage) {
        latestUsage = { ...latestUsage, ...event.usage };
      }
      const stream = current.get(parent);
      const index = event.index;
      const part = stream?.blocks.get(index);
      if (stream && event.type === "content_block_start" && !part) {
        const block = event.content_block;
        if (block.type === "tool_use" && nonempty(block.id) && nonempty(block.name)) {
          stream.blocks.set(index, { index, type: "tool_use", id: block.id, title: block.name, json: "" });
          push(toolEvent(block.id, sanitize(block.name), undefined, parent));
        } else if (!parent && (block.type === "text" || block.type === "thinking")) {
          const type = block.type === "text" ? "text" : "thought";
          const start = { index, type, text: "" };
          stream.blocks.set(index, start);
          append(stream, start, block.text ?? block.thinking ?? "");
        }
      } else if (stream && event.type === "content_block_delta" && !part?.done) {
        const delta = event.delta;
        if (delta.type === "input_json_delta" && part?.type === "tool_use" && typeof part.json === "string") {
          // Partial JSON can contain unclosed strings, secrets and even truncated escape sequences.
          part.json = typeof delta.partial_json === "string" && part.json.length + delta.partial_json.length <= 1024 * 1024
            ? part.json + delta.partial_json : undefined;
        } else if (!parent && ["text_delta", "thinking_delta"].includes(delta.type)) {
          const type = delta.type === "text_delta" ? "text" : "thought";
          const text = type === "text" ? delta.text : delta.thinking;
          if (typeof text === "string" && text && (!part || part.type === type)) {
            const block = part ?? { index, type, text: "" };
            stream.blocks.set(index, block);
            append(stream, block, text);
          }
        }
      } else if (event.type === "content_block_stop" && part?.pending && !part.done) {
        append(stream, part, "", true);
      } else if (event.type === "content_block_stop" && part?.json && !part.done) {
        // Only the SDK's assistant snapshot can authorize a callback. A closed JSON block is display-only.
        let input;
        try {
          input = JSON.parse(part.json);
        } catch {
          part.json = undefined;
        }
        if (input && toolKinds.has(part.title)) push(toolEvent(part.id, part.title, sanitize(input), parent));
      }
    } else if (message.type === "assistant" && message.error) {
      push({ type: "extension", title: `Claude · ${failureReason(message)}` });
    } else if (message.type === "assistant" && Array.isArray(body?.content)) {
      const stream = streamFor(parent, body.id ?? message.uuid ?? randomUUID());
      if (!parent && body.usage && (!latestUsage || current.get(parent) !== stream)) {
        latestModel = body.model;
        latestUsage = body.usage;
      }
      const keys = [];
      for (const [index, block] of body.content.entries()) {
        if (block.type === "tool_use") {
          if (!nonempty(block.id) || !nonempty(block.name)) continue;
          const toolId = block.id;
          const previous = sources.get(toolId);
          if (previous) {
            if (previous.parent !== parent || previous.name !== block.name || previous.stream !== stream
              || (previous.codeCall && (previous.agent !== message.agent_id || message.aborted || message.isReplay))
              || !isDeepStrictEqual(previous.input, block.input)) {
              previous.ambiguous = true;
              previous.codeCall?.abort();
              privateTools.add(toolId);
            }
            continue;
          }
          const part = [...stream.blocks.values()].find(block => block.id === toolId);
          if (part) {
            part.done = true;
            part.json = undefined;
          }
          const title = sanitize(block.name);
          const tool = toolEvent(toolId, title, toolKinds.has(title) ? sanitize(block.input) : undefined, parent);
          if (title === "AskUserQuestion" || (title === codeName || title === resourceName) || (replay && title.startsWith("mcp__"))) privateTools.add(toolId);
          sources.set(toolId, { name: block.name, input: block.input, parent, agent: message.agent_id,
            codeCall: !replay && (title === codeName || title === resourceName) ? new AbortController() : undefined,
            stream, ambiguous: Boolean((part && part.title !== block.name) || message.aborted || message.isReplay) });
          if (!complete.has(toolId)) {
            tools.set(toolId, tool);
            push(tool);
          }
        } else if (!parent && block.type === "image") {
          const key = `${stream.id}:image:${index}`;
          if (!complete.has(key)) {
            complete.set(key, true);
            push({ type: "message", role: "assistant", id: key, content: [projectedImage(block)] });
          }
        } else if (!parent && (block.type === "text" || block.type === "thinking")) {
          const type = block.type === "text" ? "text" : "thought";
          const text = sanitize(block.text ?? block.thinking);
          if (typeof text !== "string") continue;
          // A single-block snapshot's array offset is always zero even after earlier blocks.
          const candidates = [...stream.blocks.values()].filter(part => part.type === type);
          const previous = snapshots.get(message.uuid)?.find(part => part.thought === (type === "thought"));
          let part = body.content.length > 1 ? stream.blocks.get(index)
            : candidates.find(part => previous?.id === `${stream.id}:${part.index}`)
              ?? candidates.find(part => !part.done && text.startsWith(part.text))
              ?? candidates.find(part => !part.done) ?? candidates.find(part => part.text === text);
          if (part && part.type !== type) continue;
          if (!part) {
            let offset = index;
            while (stream.blocks.has(offset)) offset++;
            part = { index: offset, type, text: "" };
            stream.blocks.set(offset, part);
          }
          const id = `${stream.id}:${part.index}`;
          keys.push({ id, thought: type === "thought" });
          if (part.text !== text) {
            if (text.startsWith(part.text)) push({ type, text: text.slice(part.text.length), id });
            else push({ type: "snapshot", text, id, thought: type === "thought" });
          }
          part.done = true;
          part.pending = undefined;
          part.text = text;
        }
      }
      if (message.uuid) snapshots.set(message.uuid, keys);
      if (!parent && count(message.context_usage?.total_tokens)) {
        push({ type: "usage", used: message.context_usage.total_tokens, total: message.context_usage.raw_max_tokens });
      }
    } else if (message.type === "user") {
      if (replay && !parent && !message.isSynthetic) {
        const text = sanitize(outputText(body?.content));
        if (text === "[Request interrupted by user]" || text === "[Request interrupted by user for tool use]") {
          push({ type: "extension", title: text });
        } else if (Array.isArray(body?.content) && body.content.some(block => block.type === "image")) {
          const content = body.content.flatMap(block => {
            if (block.type === "image") return [projectedImage(block)];
            return block.type === "text" && typeof block.text === "string" ? [{ type: "text", text: sanitize(block.text) }] : [];
          });
          push({ type: "message", role: "user", id: raw.uuid, content });
        } else if (text) {
          push({ type: "user", text, id: raw.uuid });
        }
      }
      if (Array.isArray(body?.content)) {
        for (const block of body.content) {
          if (block.type !== "tool_result") continue;
          const id = block.tool_use_id;
          const source = sources.get(id);
          if (source && source.parent !== parent) continue;
          source?.codeCall?.abort();
          const tool = tools.get(id) ?? complete.get(id) ?? toolEvent(id, "Claude", undefined, parent);
          const hidden = !source || source.ambiguous || privateTools.has(id);
          const images = !hidden && Array.isArray(block.content)
            ? block.content.filter(part => part.type === "image").map(projectedImage) : [];
          const result = {
            ...tool, status: block.is_error ? "failed" : "completed",
            ...(!hidden && body.content.length === 1 ? toolFacts(message.tool_use_result) : {}),
            output: hidden ? "" : sanitize(outputText(block.content)), ...(images.length ? { images } : {}),
          };
          if (!isDeepStrictEqual(complete.get(id), result)) push(result);
          tools.delete(id);
          complete.set(id, result);
        }
      }
    } else if (message.type === "tool_progress") {
      const tool = tools.get(message.tool_use_id);
      if (tool && (tool.parentId ?? "") === parent) {
        const description = !privateTools.has(tool.id) && nonempty(message.description) && sanitize(message.description);
        push(description ? { ...tool, output: description } : tool);
      }
    } else if (message.type === "system") {
      if (message.subtype === "compact_boundary" || body?.subtype === "compact_boundary") {
        push({ type: "compaction", text: "Claude compacted the conversation." });
      } else if (message.status === "compacting" || message.compact_result === "failed") {
        push({ type: "extension", title: message.compact_result === "failed" ? "Compaction failed." : "Compacting…" });
      } else if (message.subtype === "local_command_output" && message.content) {
        push({ type: "text", text: sanitize(message.content), id: raw.uuid });
      } else if (message.subtype === "session_writes_lost") {
        push({ type: "extension", title: "Claude could not save session data." });
      } else if (message.subtype === "api_retry") {
        push({ type: "extension", title: `Claude · ${failureReason(message)} · ${message.attempt}/${message.max_retries}` });
      }
    } else if (message.type === "result") {
      const status = resultStatus(message);
      if (status === "failed") push({ type: "extension", title: `Claude · ${failureReason(message)}` });
      if (status === "completed") {
        const stream = current.get("");
        for (const block of stream?.blocks.values() ?? []) {
          if (block.pending && !block.done) append(stream, block, "", true);
        }
      }
      if (status === "completed" && !hasText && message.result) push({ type: "text", text: sanitize(message.result), id: raw.uuid });
      if (latestUsage && count(latestUsage.input_tokens)) {
        const fields = metrics(latestUsage);
        const used = fields.input + (fields.output ?? 0) + (fields.cacheRead ?? 0) + (fields.cacheWrite ?? 0);
        push({
          type: "usage", used, total: message.modelUsage?.[latestModel]?.contextWindow,
          input: message.usage?.input_tokens, output: message.usage?.output_tokens,
        });
      }
      const costs = accounting(message);
      if (costs) push(costs);
    }
    for (const uuid of message.supersedes ?? message.retracted_message_uuids ?? []) {
      for (const block of snapshots.get(uuid) ?? []) push({ type: "snapshot", ...block, text: "" });
      snapshots.delete(uuid);
    }
    if (!dispatched) push({ type: "raw" });
  }
  return { project, tools, privateTools, sources };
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

async function bounded(request, milliseconds = 10000) {
  let timer;
  try {
    const timeout = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error("Claude did not respond.")), milliseconds);
    });
    return await Promise.race([request, timeout]);
  } finally {
    clearTimeout(timer);
  }
}

function commandsFor(commands) {
  if (!Array.isArray(commands)) return [];
  return commands.filter(command => nonempty(command?.name) && !["login", "logout", "setup-token"].includes(command.name))
    .map(command => ({ name: sanitize(command.name), description: sanitize(command.description ?? "") }));
}

function mcpFor(servers) {
  return servers.filter(server => nonempty(server?.name) && nonempty(server.status))
    .map(server => ({ name: sanitize(server.name), status: sanitize(server.status) }));
}

function knownNames(items) {
  return items.map(item => item?.name ?? item).filter(nonempty).map(name => sanitize(name));
}

function emptyArguments(input) {
  return Boolean(input && typeof input === "object" && !Array.isArray(input) && Object.keys(input).length === 0);
}

function fastStatus(message) {
  if (message.fast_mode_state === "on") return true;
  if (message.fast_mode_state === "off" || message.fast_mode_state === "cooldown") return false;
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
    verifyClaudeAccount(await runtime.accountInfo());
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

export async function createDriver({
  cwd, sessionId, fork, emit, approve, ask, disconnected, onSubmitted, ideTool, codeTool, resourceTool, ide,
  trustedConfig = "isolated", promptSuggestions = false,
}, sdk, zod) {
  const env = claudeEnvironment();
  if (!["isolated", "user"].includes(trustedConfig)) throw new Error("Invalid Claude settings source.");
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
  let revision = 0;
  const tasks = new Map();
  let background = new Map();
  const owners = new Map();
  const ideEnabled = ideTool?.name === overview && ideTool.inputSchema?.type === "object"
    && ideTool.inputSchema.additionalProperties === false && emptyArguments(ideTool.inputSchema.properties)
    && typeof ide === "function" && typeof approve === "function";
  const codeEnabled = ideEnabled && codeTool?.name === code;
  const privateToolsByName = new Map();
  if (codeEnabled) privateToolsByName.set(codeName, codeTool);
  if (ideEnabled && resourceTool?.name === resources) privateToolsByName.set(resourceName, resourceTool);
  if (privateToolsByName.size) zod ??= await import("zod");

  function decline(turn) {
    if (turn?.sent && turn === active && !turn.abort.signal.aborted) {
      emit({ type: "extension", title: "Claude · Use the official CLI for this private or unsupported request.", turnId: turn.id });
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
        await verifyIdentity();
        if (active !== turn || signal.aborted) return { action: "cancel" };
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

  function currentTool(turn, name, id, signal) {
    const source = turn.projection.sources.get(id);
    return !closed && turn === active && turn.sent && !turn.waitingForSegment && !signal?.aborted
      && !turn.abort.signal.aborted && !source?.ambiguous && turn.projection.tools.get(id)?.title === name;
  }

  function ideSource(turn, id, agent, name, args) {
    const source = turn.projection.sources.get(id);
    if (!source || source.name !== name || !turn.started || owners.get(id) !== turn.id) return false;
    if (name === codeName || name === resourceName) {
      // SDK argument parsing may strip extra fields. Check the original model call as well.
      return privateToolsByName.has(name) && source.codeCall && agent == null && !source.parent && source.agent == null && !Array.isArray(args)
        && nonempty(args?.action) && Object.entries(args).every(([key, value]) =>
          ["action", "reference", "value"].includes(key) && typeof value === "string")
        && isDeepStrictEqual(args, source.input);
    }
    if (!emptyArguments(source.input) || !emptyArguments(args)) return false;
    if (!source.parent) return !agent && !source.agent;
    const task = tasks.get(agent);
    return Boolean(agent && agent === source.agent && task?.turnId === turn.id && !task.lifetime.signal.aborted
      && task.toolId === source.parent && owners.get(source.parent) === turn.id);
  }

  async function callIde(name, args, extra) {
    const isCode = privateToolsByName.has(name);
    const denied = { isError: true, content: [{ type: "text", text: isCode ? "IDE operation denied." : "IDE read not authorized." }] };
    // The SDK puts the CLI's ID in MCP metadata. The MCP request number is unrelated.
    const id = extra?._meta?.["claudecode/toolUseId"];
    const turn = active;
    const grant = turn?.grants.get(id);
    if (!grant) return denied;
    turn.grants.delete(id);
    if (grant.name !== name || !isDeepStrictEqual(grant.input, args) || !extra.signal) return denied;
    const signal = AbortSignal.any([extra.signal, grant.signal, AbortSignal.timeout(90000)]);
    const valid = () => currentTool(turn, name, id, signal) && ideSource(turn, id, grant.agent, name, args);
    if (!valid()) return denied;
    try {
      await verifyIdentity();
      if (!valid()) return denied;
      const parentId = turn.projection.sources.get(id).parent;
      const response = await ide({
        tool: isCode ? privateToolsByName.get(name).name : overview, callId: id, arguments: grant.input, ...(parentId ? { parentId } : {}),
        ...(isCode ? { codeEdits: turn.settings.mode === turn.requested.mode
          && ["default", "acceptEdits"].includes(turn.settings.mode) } : {}),
      }, signal);
      if (!valid()) return denied;
      await verifyIdentity();
      if (!valid()) return denied;
      if (response?.success !== true) {
        if (isCode && nonempty(response?.errorMessage)) denied.content[0].text = response.errorMessage;
        return denied;
      }
      const data = response.structuredContent;
      if (data?.version !== 1) return denied;
      if (isCode ? data.action !== args.action || !nonempty(data.reference) || !Array.isArray(data.locations)
        : !count(data.indexedFiles)) return denied;
      const structuredContent = isCode ? data : { version: 1, indexedFiles: data.indexedFiles };
      return { structuredContent, content: [{ type: "text", text: JSON.stringify(structuredContent) }] };
    } catch {
      return denied;
    }
  }

  function ideServers() {
    if (!ideEnabled) return {};
    const tools = [sdk.tool(overview, ideTool.description, {}, callIde.bind(null, ideName), {
      alwaysLoad: true, annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: false },
    })];
    for (const [endpoint, definition] of privateToolsByName) {
      const { action, reference, value } = definition.inputSchema.properties;
      const optional = ({ maxLength }) => (maxLength ? zod.string().max(maxLength) : zod.string()).optional();
      tools.push(sdk.tool(definition.name, definition.description, {
        action: action.enum ? zod.enum(action.enum) : zod.string(),
        reference: optional(reference), value: optional(value),
      }, callIde.bind(null, endpoint), {
        alwaysLoad: true, annotations: { readOnlyHint: false, destructiveHint: true, openWorldHint: true },
      }));
    }
    const luma = sdk.createSdkMcpServer({ name: "luma", version: "1.0.0", tools });
    luma.tools = tools.map(({ name }) => ({ name, permission_policy: "always_ask" }));
    return { luma };
  }

  async function canUseTool(name, args, options) {
    const denied = { behavior: "deny", message: "Permission denied." };
    const turn = active;
    const id = options?.toolUseID;
    if (!turn || !nonempty(id) || !options.signal || turn.requests.has(id)
      || !currentTool(turn, name, id, options.signal)) return denied;
    const isCode = privateToolsByName.has(name);
    const isIde = name === ideName || isCode;
    if (isIde && (!ideEnabled || id.length > 256 || options.mcpServer?.source !== "sdk" || options.mcpServer.name !== "luma"
      || !ideSource(turn, id, options.agentID, name, args))) return denied;
    const input = isIde ? { ...args } : undefined;
    turn.requests.add(id);
    const task = tasks.get(options.agentID);
    const signal = AbortSignal.any([turn.abort.signal, turn.segment.signal, options.signal,
      ...(isCode ? [turn.codeMode.signal, turn.projection.sources.get(id).codeCall.signal] : []),
      ...(task ? [task.lifetime.signal] : [])]);
    if (signal.aborted) return denied;
    if (name === "AskUserQuestion") {
      const schema = questionSchema(args?.questions);
      const result = await askForm({
        id: options.requestId ?? id, message: "Claude · Questions", schema,
      }, { ...options, signal });
      if (result.action !== "accept" || !currentTool(turn, name, id, signal)) {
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
    const knownAction = isCode && privateToolsByName.get(name).inputSchema.properties.action.enum?.includes(input.action);
    const detail = isCode ? (knownAction ? input.action : privateToolsByName.get(name).name) : JSON.stringify(sanitize({
      input: args, description: options.description, reason: options.decisionReason, blockedPath: options.blockedPath,
      agent: options.agentID, server: options.mcpServer,
    }), null, 2);
    try {
      const allowed = await approve({ id, title: isCode ? "Luma IDE" : sanitize(options.title || name), detail }, signal);
      if (allowed === true && currentTool(turn, name, id, signal)) {
        await verifyIdentity();
        if (!currentTool(turn, name, id, signal)) return denied;
        if (isIde) turn.grants.set(id, { signal, agent: options.agentID, name, input });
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
  let identity;
  let commands = [];
  let modelInfo = [];
  let model;
  let effort;
  let autoDisabled = false;
  let metadata = { mode: "default", agents: [], skills: [], plugins: [], mcp: [] };

  function checkAccount(account) {
    verifyClaudeAccount(account);
    const current = [account.email, account.organization, account.userId, account.subscriptionType];
    if (identity && !isDeepStrictEqual(current, identity)) throw new Error("Claude account changed.");
    identity = current;
  }

  async function verifyIdentity() {
    try {
      if (env.ANTHROPIC_API_KEY !== process.env.ANTHROPIC_API_KEY
        || env.CLAUDE_CONFIG_DIR !== process.env.CLAUDE_CONFIG_DIR) throw new Error("Claude identity changed.");
      checkAccount(await bounded(runtime.accountInfo()));
    } catch {
      if (active && !active.sent) emit({ type: "configuration", state: "rejected", turnId: active.id });
      shutdown("Claude identity changed. Reopen the session.");
      throw new Error("Claude identity unavailable.");
    }
  }

  async function readSettings() {
    // These pinned CLI transports implement getSettings(), though not every SDK surface declares it.
    if (typeof runtime.getSettings !== "function") return {};
    const { applied, effective } = await bounded(runtime.getSettings());
    const changesIdentity = Object.keys(effective?.env ?? {}).some(name =>
      /^(?:ANTHROPIC_(?:API_KEY|AUTH_TOKEN|BASE_URL)|CLAUDE_CONFIG_DIR|CLAUDE_CODE_(?:OAUTH_TOKEN|USE_.*))$/i.test(name));
    if (changesIdentity || (applied?.apiProvider && applied.apiProvider !== "firstParty")) {
      shutdown("Claude API provider changed.");
      throw new Error("Unsupported Claude provider.");
    }
    autoDisabled = effective?.permissions?.disableAutoMode === "disable" || effective?.disableAutoMode === "disable";
    return { model: applied?.model, effort: applied?.effort };
  }

  function alias(value, preferred) {
    if (!nonempty(value)) return;
    const matches = item => item.value === value || item.resolvedModel === value;
    return modelInfo.find(item => item.value === preferred && matches(item))?.value
      ?? modelInfo.find(matches)?.value ?? sanitize(value);
  }

  function catalog() {
    const models = modelInfo.map(item => ({
      id: item.value, name: sanitize(item.displayName ?? item.value), image: item.supportsImages === true,
      efforts: item.supportsEffort ? (item.supportedEffortLevels ?? []).filter(nonempty) : [],
      fast: Boolean(item.supportsFastMode && !metadata.fastDisabled),
      autoMode: Boolean(!autoDisabled && item.supportsAutoMode),
    }));
    const modes = ["default", "plan", "acceptEdits", "dontAsk"];
    if (models.some(item => item.autoMode)) modes.push("auto");
    const capabilities = [
      "approval", "interrupt", "steer", "resume", "fork", "subagents", "mcp",
      "terminal", "files", "compaction", "usage", "extensions",
    ];
    if (ask) capabilities.push("questions");
    if (trustedConfig === "user" || metadata.skills.length) capabilities.push("skills");
    if (promptSuggestions) capabilities.push("promptSuggestions");
    if (models.length) capabilities.push("model");
    if (models.some(item => item.efforts.length)) capabilities.push("reasoning");
    if (models.some(item => item.fast)) capabilities.push("fast");
    if (models.some(item => item.image)) capabilities.push("image");
    if (ideEnabled) capabilities.push("ide-read");
    return { models, model, effort, commands, capabilities, claude: { ...metadata, modes } };
  }

  let refreshId = 0;
  async function refreshCatalog(message) {
    const request = ++refreshId;
    const turnId = active?.id;
    const [models, agents, mcp] = await bounded(Promise.all([
      runtime.supportedModels(), runtime.supportedAgents(), runtime.mcpServerStatus(),
    ]));
    if (closed || request !== refreshId) return;
    modelInfo = models.filter(item => nonempty(item.value) && sanitize(item.value) === item.value);
    if (!modelInfo.some(item => item.value === model)) {
      model = modelInfo.find(item => item.value === "default")?.value ?? modelInfo[0]?.value;
      effort = undefined;
    }
    metadata = { ...metadata, agents: knownNames(message?.agents ?? agents), mcp: mcpFor(message?.mcp_servers ?? mcp) };
    if (message) emit({ type: "catalog", ...catalog(), turnId });
  }

  function refreshAfter(message) {
    const turnId = active?.id;
    refreshCatalog(message).catch(() => {
      if (!closed) emit({ type: "catalog", ...catalog(), turnId });
    });
  }

  function publishControls(turn, message) {
    const reported = message.subtype === "model_refusal_fallback"
      ? (message.direction === "revert" ? message.original_model : message.fallback_model) : message.model;
    if (reported) turn.settings.model = alias(reported, turn.requested.model);
    if (message.effort !== undefined) turn.settings.effort = message.effort;
    if (message.permissionMode && turn.settings.mode !== message.permissionMode) {
      turn.codeMode.abort();
      turn.codeMode = new AbortController();
      turn.settings.mode = message.permissionMode;
    }
    const fast = fastStatus(message);
    if (fast !== undefined) turn.settings.fast = fast;
    const actual = turn.settings;
    const keys = ["model", "mode", "fast"];
    if (turn.requested.effort != null) keys.push("effort");
    const changed = keys.some(key => actual[key] !== undefined && actual[key] !== turn.requested[key]);
    // In plan mode the CLI can report Haiku in both getSettings() and system/init,
    // then route the actual Messages request to Sonnet.
    const confirmed = turn.answerObserved && keys.every(key => actual[key] !== undefined);
    const state = changed ? "adjusted" : confirmed ? "confirmed" : "unconfirmed";
    const event = { type: "configuration", turnId: turn.id, state, ...actual };
    if (!isDeepStrictEqual(turn.reported, event)) {
      emit(event);
      turn.reported = event;
    }
    if (actual.model) model = actual.model;
    effort = actual.effort ?? undefined;
    if (actual.mode) metadata.mode = actual.mode;
    if (actual.fast !== undefined) metadata.fast = actual.fast;
  }

  function checkControls(turn, message) {
    if (message.scope === "local" || message.parent_tool_use_id) return;
    if (message.type === "assistant" || message.type === "stream_event") {
      const answer = message.type === "assistant" ? message.message : message.event?.message;
      if (nonempty(answer?.model) && !message.error) {
        turn.answerObserved = true;
        publishControls(turn, { model: answer.model });
      }
      return;
    }
    if (message.type === "result" && resultStatus(message) === "completed") turn.answerObserved = true;
    const initialization = message.type === "system" && message.subtype === "init";
    const disabled = message.fast_mode_state === "cooldown" ? "cooldown" : message.fast_mode_disabled_reason;
    const before = metadata.fastDisabled;
    if (initialization || message.fast_mode_state || disabled) metadata.fastDisabled = disabled;
    if (initialization) {
      metadata.skills = knownNames(message.skills ?? []);
      metadata.plugins = knownNames(message.plugins ?? []);
    }
    if (initialization || message.permissionMode || message.fast_mode_state || message.subtype === "model_refusal_fallback"
      || message.type === "result") {
      publishControls(turn, message);
    }
    if (before !== metadata.fastDisabled || initialization || message.subtype === "model_refusal_fallback") {
      refreshAfter(message);
    }
  }

  async function contextSummary() {
    if (!runtime.getContextUsage) return;
    const boundary = revision;
    try {
      const summary = await bounded(runtime.getContextUsage({ detail: "summary" }));
      if (closed || boundary !== revision || !count(summary.totalTokens)) return;
      const total = summary.rawMaxTokens ?? summary.maxTokens;
      emit({ type: "usage", used: summary.totalTokens, total: count(total) && total > 0 ? total : undefined });
    } catch {
      // The SDK's optional summary must never turn a completed request into an error or invent usage.
    }
  }

  try {
    const userSettings = trustedConfig === "user";
    runtime = sdk.query({
      prompt: input,
      options: {
        cwd, env, ...(resume ? { resume: sessionId } : { sessionId }),
        systemPrompt: { type: "preset", preset: "claude_code" },
        settingSources: userSettings ? ["user"] : [], skills: userSettings ? "all" : [],
        mcpServers: ideServers(), strictMcpConfig: !userSettings,
        permissionMode: "default", canUseTool,
        onElicitation, onUserDialog, supportedDialogKinds: ask ? ["resume_return"] : [],
        includePartialMessages: true, forwardSubagentText: true, promptSuggestions,
        thinking: { type: "adaptive", display: "summarized" },
        settings: { showThinkingSummaries: true, permissions: { disableBypassPermissionsMode: "disable" } },
        settingsDelivery: "initialize",
      },
    });
    init = await bounded(runtime.initializationResult(), 30000);
    if (!nonempty(init.claude_code_version) || init.settings_applied === false || init.resumes_deferred_tool) {
      throw new Error("Unsupported Claude session.");
    }
    checkAccount(init.account);
    await verifyIdentity();
    commands = commandsFor(await bounded(runtime.supportedCommands()));
    metadata.fast = fastStatus(init);
    metadata.fastDisabled = init.fast_mode_state === "cooldown" ? "cooldown" : init.fast_mode_disabled_reason;
    await refreshCatalog();
    const settings = await readSettings();
    model = alias(settings.model, model) ?? model;
    effort = settings.effort ?? undefined;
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
    turn.grants.clear();
    turn.segment = new AbortController();
    turn.projection = createProjection();
    turn.waitingForSegment = true;
    if (turn.pending && turn.outstanding.size === 1) {
      turn.pending.timer = setTimeout(() => shutdown("Claude did not confirm the next message."), 15000);
    }
  }

  function recordOwner(id, turnId) {
    // Duplicate tool IDs must not rebind a callback or move a late task into a new turn.
    if (owners.has(id) && owners.get(id) !== turnId) owners.set(id, null);
    else owners.set(id, turnId);
    if (owners.size > 4096) owners.delete(owners.keys().next().value);
  }

  function backgroundChanged(entries) {
    if (!Array.isArray(entries) || entries.length > 1024) return;
    const next = new Map();
    for (const entry of entries) {
      if (!nonempty(entry?.task_id) || next.has(entry.task_id)) return;
      if (!entry.ambient) next.set(entry.task_id, entry.run_id);
    }
    // Membership and task_started can arrive in either order. A missing member may
    // be paused, so withdraw its authority without inventing a terminal result.
    background = next;
    for (const [id, task] of tasks) {
      if (task.finished) continue;
      const present = next.has(id);
      if (present && next.get(id) !== task.run) continue;
      if (present && task.event.background !== true) {
        if (task.lifetime.signal.aborted) task.lifetime = new AbortController();
        task.event = { ...task.event, background: true, output: task.output };
      } else if (!present && task.event.background === true) {
        task.lifetime.abort();
        task.event = { ...task.event, background: false,
          output: [task.output, "Claude · Background task outcome unconfirmed."].filter(Boolean).join("\n") };
      } else {
        continue;
      }
      emit(task.event);
    }
  }

  function taskEvent(message) {
    if (!nonempty(message.task_id) || message.ambient || message.skip_transcript) return;
    const id = message.task_id;
    const run = message.run_id;
    let task = tasks.get(id);
    if (message.subtype === "task_started") {
      if (task && (!run || task.run >= run)) return;
      const toolId = message.tool_use_id;
      const parent = tasks.get(message.parent_task_id);
      const turnId = toolId ? owners.get(toolId) : parent?.turnId;
      if (!turnId || (parent && parent.turnId !== turnId)) return;
      task?.lifetime.abort();
      const listed = background.has(id) && background.get(id) === run;
      task = { turnId, run, toolId, type: message.task_type, lifetime: new AbortController(), event: {
        type: "tool", id: `task:${id}${run ? ":" + run : ""}`, kind: "task", turnId,
        title: sanitize(message.description || message.subagent_type || "Claude task"),
        parentId: toolId ?? parent?.event.id, status: "running",
        ...(listed || message.is_backgrounded ? { background: true } : {}),
      } };
      tasks.set(id, task);
      if (tasks.size > 1024) {
        const oldest = tasks.keys().next().value;
        tasks.get(oldest).lifetime.abort();
        tasks.delete(oldest);
      }
    } else if (!task || run !== task.run || (message.tool_use_id && message.tool_use_id !== task.toolId)
      || task.event.final || (task.finished && message.subtype !== "task_notification")
      || (task.event.background === false && message.subtype === "task_progress")) {
      return;
    }
    const status = message.patch?.status ?? message.status;
    const event = { ...task.event };
    if (message.patch?.is_backgrounded === true && !task.lifetime.signal.aborted) event.background = true;
    if (["completed", "failed", "killed", "stopped"].includes(status)) {
      task.finished = true;
      task.lifetime.abort();
      event.status = status === "stopped" || status === "killed" ? "cancelled" : status;
      if (message.subtype === "task_notification") event.final = true;
      if (event.background === false) event.output = task.output;
    }
    if (nonempty(message.patch?.description)) event.title = sanitize(message.patch.description);
    if (nonempty(message.summary) && task.type !== "mcp_task" && message.task_type !== "mcp_task") {
      task.output = sanitize(message.summary);
      event.output = task.output;
    }
    if (message.subtype !== "task_started" && isDeepStrictEqual(task.event, event)) return;
    task.event = event;
    emit(event);
  }

  let lastResult = -1;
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
      if (!message.session_id) {
        if (message.type === "result" && message.is_error) return shutdown("Claude session unavailable.");
        continue;
      }
      if (message.type === "system" && message.subtype === "init") {
        if (message.apiKeySource !== "ANTHROPIC_API_KEY" || await realpath(message.cwd) !== await realpath(cwd)
          || (message.claude_code_version && message.claude_code_version !== init.claude_code_version)
          || message.permissionMode === "bypassPermissions") {
          shutdown("Claude changed credentials, version or workspace.");
          return;
        }
        await verifyIdentity();
      }
      if (message.session_id === sessionId && message.type === "system" && !message.parent_tool_use_id) {
        if (message.subtype === "commands_changed") {
          commands = commandsFor(message.commands);
          emit({ type: "commands", commands, turnId: active?.id });
          refreshAfter(message);
          continue;
        }
        if (message.subtype === "compact_boundary") refreshAfter(message);
        if (message.subtype === "background_tasks_changed") {
          backgroundChanged(message.tasks);
          continue;
        }
        if (["task_started", "task_updated", "task_progress", "task_notification"].includes(message.subtype)) {
          taskEvent(message);
          continue;
        }
      }
      if (message.type === "rate_limit_event" && message.session_id === sessionId) {
        const update = accounting(message);
        if (update) emit({ ...update, turnId: active?.id });
        continue;
      }
      if (message.type === "result" && count(message.result_index)) {
        if (message.result_index <= lastResult) continue;
        lastResult = message.result_index;
      }
      const turn = active;
      if (!turn?.sent) continue;
      if (message.type === "result" && message.parent_tool_use_id) continue;
      if (message.parent_tool_use_id && owners.get(message.parent_tool_use_id) !== turn.id) continue;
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
      if (message.type === "system" || rootReply) checkControls(turn, message);
      turn.projection.project(message, false, event => {
        if (event.type === "tool" && turn.projection.sources.has(event.id)) recordOwner(event.id, turn.id);
        emit({ ...event, turnId: turn.id });
      });
      if (message.type === "result") {
        const interrupted = turn.abort.signal.aborted || resultStatus(message) === "interrupted";
        handleResult(turn, message, ids);
        if (!active && !closed && !interrupted) contextSummary();
      }
    }
    shutdown("Claude disconnected. Reopen the session.");
  }
  consume().catch(() => shutdown("Claude disconnected. Reopen the session."));

  async function submit(turn, blocks) {
    const requested = turn.requested;
    const current = () => active === turn && !closed && !turn.abort.signal.aborted;
    await verifyIdentity();
    if (!current()) return;
    await bounded(runtime.setModel(requested.model === "default" ? undefined : requested.model));
    if (!current()) return;
    const permission = await bounded(runtime.setPermissionMode(requested.mode));
    if (!current()) return;
    if (permission?.mode !== requested.mode) {
      emit({ type: "configuration", turnId: turn.id, state: permission?.mode ? "adjusted" : "unconfirmed",
        mode: permission?.mode });
      return finish(turn, "Claude could not confirm the requested permission mode.");
    }
    await bounded(runtime.applyFlagSettings({ effortLevel: requested.effort ?? null, fastMode: requested.fast }));
    if (!current()) return;
    if (promptSuggestions) {
      try {
        // Isolate the optional prediction flag so its rejection cannot replay a settings write.
        await bounded(runtime.applyFlagSettings({ promptSuggestionEnabled: turn.suggest ? null : false }));
      } catch {
        turn.suggest = undefined;
      }
    }
    if (!current()) return;
    const settings = await readSettings();
    if (!current()) return;
    await verifyIdentity();
    if (!current()) return;
    turn.settings = {
      mode: permission.mode, model: alias(settings.model, requested.model), effort: settings.effort,
    };
    if ((settings.model && turn.settings.model !== requested.model)
      || (requested.effort != null && settings.effort !== undefined && requested.effort !== settings.effort)) {
      emit({ type: "configuration", state: "adjusted", turnId: turn.id, ...turn.settings });
      return finish(turn, "Claude adjusted the requested settings. Review the draft.");
    }
    turn.sent = true;
    input.push({
      type: "user", uuid: turn.id, session_id: sessionId, parent_tool_use_id: null,
      message: { role: "user", content: blocks },
    });
    onSubmitted?.(turn.id);
    publishControls(turn, {});
  }

  return {
    ...session, ...catalog(), version: init.claude_code_version, deferStart: true,
    async disableSuggestions() {
      suggestionTarget = undefined;
      if (active) active.suggest = undefined;
      if (promptSuggestions && !closed) await runtime.applyFlagSettings({ promptSuggestionEnabled: false });
    },
    async prompt({ content, model: requested, effort, fast, claudeMode, promptSuggestions: enabled }, suggest) {
      if (closed || active) throw new Error("Claude session is unavailable or busy.");
      suggestionTarget = undefined;
      const available = catalog();
      const mode = claudeMode ?? available.claude.mode;
      const selected = available.models.find(item => item.id === (requested ?? model));
      if (!selected || (effort != null && !selected.efforts.includes(effort)) || (fast && !selected.fast)
        || !available.claude.modes.includes(mode)
        || (mode === "auto" && !selected.autoMode)) {
        emit({ type: "configuration", state: "rejected" });
        throw new Error("Unsupported Claude model, mode or reasoning configuration.");
      }
      const blocks = claudeContent(content);
      if (!selected.image && blocks.some(block => block.type === "image")) throw new Error("Claude image support unknown.");
      const id = randomUUID();
      const turn = {
        id, outstanding: new Set([id]), abort: new AbortController(), segment: new AbortController(),
        requested: { model: selected.id, effort, fast: Boolean(fast), mode }, image: selected.image,
        suggest: promptSuggestions && enabled && typeof suggest === "function" ? suggest : undefined,
        requests: new Set(), forms: new Set(), projection: createProjection(), grants: new Map(), codeMode: new AbortController(),
      };
      revision++;
      active = turn;
      // Closing the CLI must settle the turn even if its settings RPC never returns.
      return new Promise((resolve, reject) => {
        Object.assign(turn, { resolve, reject });
        submit(turn, blocks).catch(() => {
          if (turn !== active) return;
          if (turn.sent) return shutdown("Claude submission acknowledgement failed.");
          emit({ type: "configuration", state: "rejected", turnId: turn.id });
          finish(turn, "Cannot configure Claude for this message.");
        });
      });
    },
    steer({ content }) {
      return new Promise((resolve, reject) => {
        const turn = active;
        if (!turn?.sent || turn.abort.signal.aborted || turn.pending || turn.outstanding.size >= 64) {
          throw new Error("Claude cannot accept another message now.");
        }
        const blocks = claudeContent(content);
        if (!turn.image && blocks.some(block => block.type === "image")) throw new Error("Claude image support unknown.");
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
      if (!turn.sent) return shutdown();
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
