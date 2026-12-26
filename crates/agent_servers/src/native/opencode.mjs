import { spawn } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { realpath } from "node:fs/promises";
import { request } from "node:http";
import { isAbsolute } from "node:path";
import { Readable } from "node:stream";
import { setTimeout as delay } from "node:timers/promises";
import { isDeepStrictEqual } from "node:util";
import { runInNewContext } from "node:vm";

function requireOpenCode(condition) {
  if (!condition) throw new Error("Unexpected OpenCode response");
}

function validId(id) {
  return typeof id === "string" && /^ses_[\w-]{1,252}$/.test(id);
}

async function verifySession(session, cwd, id) {
  requireOpenCode(validId(session.id) && (id == null || session.id === id) && !session.revert &&
    isAbsolute(session.location.directory) && await realpath(session.location.directory) === cwd);
}

function endpoint(url) {
  const port = typeof url === "string" && /^http:\/\/127\.0\.0\.1:([1-9]\d{0,4})\/?$/.exec(url);
  requireOpenCode(port && Number(port[1]) <= 65535);
  return new URL(url).origin;
}

// A direct socket avoids environment proxies and never follows a redirect carrying the lease.
export function localFetch(baseUrl, password, lifetime) {
  return async (url, init) => {
    requireOpenCode(url instanceof URL && url.origin === baseUrl && !url.username && !url.password &&
      url.pathname.startsWith("/api/"));
    const headers = new Headers(init.headers);
    headers.set("authorization", "Basic " + Buffer.from("opencode:" + password).toString("base64"));
    const signals = [lifetime, init.signal].filter(Boolean);
    if (url.pathname !== "/api/event") signals.push(AbortSignal.timeout(20000));
    const signal = AbortSignal.any(signals);
    return new Promise((resolve, reject) => {
      const req = request(url, {
        method: init.method, agent: false, headers: Object.fromEntries(headers), signal,
      }, response => {
        const status = response.statusCode;
        if (status >= 300 && status < 400) {
          response.destroy();
          reject(new Error("OpenCode redirect refused"));
          return;
        }
        if (status === 204) response.resume();
        resolve(new Response(status === 204 ? null : Readable.toWeb(response), {
          status, headers: response.headers,
        }));
      });
      req.on("error", reject);
      req.end(init.body);
    });
  };
}

function readiness(child, signal) {
  return new Promise((resolve, reject) => {
    let line = "";
    const timeout = setTimeout(fail, 12000);
    function finish() {
      clearTimeout(timeout);
      signal.removeEventListener("abort", fail);
      child.stdout.off("data", read);
      child.stdout.resume();
    }
    function fail() {
      finish();
      reject(new Error("OpenCode v2 did not report a local server"));
    }
    function read(chunk) {
      const newline = chunk.indexOf("\n");
      line += newline < 0 ? chunk : chunk.slice(0, newline);
      if (line.length > 1024) return fail();
      if (newline < 0) return;
      try {
        const ready = JSON.parse(line);
        requireOpenCode(Object.keys(ready).length === 1);
        resolve(endpoint(ready.url));
        finish();
      } catch {
        fail();
      }
    }
    signal.addEventListener("abort", fail, { once: true });
    child.stdout.setEncoding("utf8").on("data", read);
  });
}

export async function serveOpenCode({ executable, cwd }, OpenCode) {
  requireOpenCode(isAbsolute(executable) && isAbsolute(cwd));
  const password = randomBytes(32).toString("base64url");
  const lifetime = new AbortController();
  const child = spawn(executable, ["serve", "--stdio", "--hostname", "127.0.0.1", "--port", "0"], {
    cwd, stdio: ["pipe", "pipe", "ignore"], windowsHide: true,
    env: { ...process.env, OPENCODE_PASSWORD: password },
  });
  const stopped = new Promise(resolve => {
    child.once("close", resolve);
    child.once("exit", () => lifetime.abort());
    child.on("error", () => lifetime.abort());
    child.stdout.on("error", () => lifetime.abort());
    child.stdin.on("error", () => lifetime.abort());
  });
  let closing;
  async function shutdown() {
    lifetime.abort();
    child.stdin.end();
    const terminate = setTimeout(() => child.kill("SIGTERM"), 450);
    const kill = setTimeout(() => child.kill("SIGKILL"), 950);
    await stopped;
    clearTimeout(terminate);
    clearTimeout(kill);
  }
  const close = () => closing ??= shutdown();
  try {
    const baseUrl = await readiness(child, lifetime.signal);
    const client = OpenCode.make({ baseUrl, fetch: localFetch(baseUrl, password, lifetime.signal) });
    const info = await client.server.info();
    requireOpenCode(/^2\.\d+\.\d+(?:[-+][\w.+-]+)?$/.test(info.version) &&
      info.urls.every(url => endpoint(url) === baseUrl));
    return { client, version: info.version, signal: lifetime.signal, close };
  } catch {
    await close();
    throw new Error("Cannot start a local OpenCode v2 server");
  }
}

function modelId(model) {
  return model && model.providerID + "/" + model.id;
}

function matchesModel(actual, expected) {
  return actual?.providerID === expected.providerID && actual.id === expected.id &&
    (actual.variant ?? "default") === (expected.variant ?? "default");
}

async function checkDestination(client, turn, signal) {
  const { sessionID, cwd, projectID } = turn;
  const [latest, pending] = await Promise.all([
    client.session.get({ sessionID }, { signal }),
    client.session.inbox.list({ sessionID }, { signal }),
  ]);
  await verifySession(latest, cwd, sessionID);
  requireOpenCode(latest.projectID === projectID && !pending.some(item => item.type === "user" || item.type === "move"));
  return latest.model;
}

async function catalog(client, location, signal) {
  // A cold location returns an empty snapshot until provider plugins finish activating.
  const activation = Date.now() + 5000;
  while (!(await client.plugin.list({ location })).data.length && Date.now() < activation) {
    await delay(100, null, { signal });
  }
  const deadline = Date.now() + 10000;
  for (;;) {
    const { data } = await client.model.list({ location });
    const enabled = data.filter(model => model.enabled && (!model.type || model.type === "chat"));
    const preferred = (await client.model.default({ location })).data;
    if ((enabled.length && (!preferred || enabled.some(model => modelId(model) === modelId(preferred)))) ||
        Date.now() >= deadline) {
      requireOpenCode(enabled.length > 0);
      return { enabled, preferred };
    }
    await delay(100, null, { signal });
  }
}

function usage(tokens, total) {
  const { input, output, reasoning, cache } = tokens;
  const used = input + output + reasoning + cache.read + cache.write;
  return { type: "usage", used, total, input, output };
}

function historyImage(file) {
  const inline = typeof file.uri === "string" && file.uri.startsWith("data:image/")
    ? /^data:(image\/(?:png|jpeg|webp|gif));base64,(.+)$/i.exec(file.uri) : undefined;
  const mimeType = file.mime ?? inline?.[1];
  const data = file.data ?? inline?.[2];
  return /^image\/(png|jpeg|webp|gif)$/.test(mimeType) && typeof data === "string" &&
    data.length <= 16 * 1024 * 1024 ? { type: "image", mimeType, data } : { type:"unavailableImage" };
}

function outputPreview(output) {
  if (output == null || output.length <= 65536) return output;
  // Preserve the command header and final test summary within the existing limit.
  // Cutting a surrogate pair would also make the Rust JSON decoder reject the frame.
  return (output.slice(0, 32766) + "\n…\n" + output.slice(-32767)).toWellFormed();
}

function tool(id, name, status, input, content) {
  const kind = /^(bash|shell|terminal|exec_command|codemode)$/.test(name) ? "execute"
    : /^(edit|write|apply_patch|multiedit)$/.test(name) ? "edit"
    : /^(read|view)$/.test(name) ? "read"
    : /^(grep|glob|websearch|search|list)$/.test(name) ? "search" : "other";
  const path = input?.filePath ?? input?.path;
  const output = name === "question" || name === "env-secret" ? undefined :
    content?.filter(item => item.type === "text").map(item => item.text).join("\n");
  const images = output === undefined ? [] : content.filter(item => item.mime?.startsWith("image/")).map(historyImage);
  return {
    type: "tool", id, title: name, kind, status,
    ...(images.length ? { images } : {}),
    output: outputPreview(output),
    path: typeof path === "string" ? path : undefined,
  };
}

function* replay(message, limits) {
  if (message.type === "user") {
    if (message.files?.length) {
      const content = message.files.map(file => file.mime?.startsWith("image/") || file.uri?.startsWith("data:image/")
        ? historyImage(file) : { type: "unavailableFile" });
      if (message.text) content.push({ type: "text", text: message.text });
      yield { type: "message", id: message.id, role: "user", content };
    } else {
      yield { type: "user", text: message.text ?? "", id: message.id };
    }
  } else if (message.type === "assistant") {
    for (const [index, item] of message.content.entries()) {
      const id = message.id + ":" + (item.id ?? index);
      if (item.type === "text" || item.type === "reasoning") {
        yield { type: item.type === "text" ? "text" : "thought", text: item.text, id };
      } else if (item.type === "tool") {
        const { status, input, content } = item.state;
        yield tool(id, item.name, status === "completed" ? "completed" : "failed", input, content);
      }
    }
    if (message.tokens) yield usage(message.tokens, limits.get(modelId(message.model)));
  } else if (message.type === "compaction" && message.status === "completed") {
    yield { type: "compaction", text: message.summary };
  } else if (message.type === "shell") {
    const status = message.status === "exited" && message.exit === 0 ? "completed" : "failed";
    yield { ...tool(message.shellID, "shell", status), output: outputPreview(message.output?.output) };
  } else if (message.type === "skill") {
    yield { type: "extension", title: "Skill · " + message.name };
  }
}

async function readHistory(client, sessionID, limits) {
  const history = [];
  const cursors = new Set();
  let cursor;
  do {
    // The cursor embeds order. V2 rejects a request containing both.
    const page = await client.message.list({ sessionID, limit: 100, ...(cursor ? { cursor } : { order: "asc" }) });
    for (const message of page.data) {
      for (const event of replay(message, limits)) history.push(event);
    }
    cursor = page.cursor.next;
    requireOpenCode(!cursor || !cursors.has(cursor));
    cursors.add(cursor);
  } while (cursor);
  return history;
}

function promptBody(content, model, skills) {
  const files = [];
  let text = "";
  for (const item of content) {
    if (item.type === "text" && typeof item.text === "string") text += item.text;
    else {
      requireOpenCode(item.type === "image" && model?.image &&
        /^image\/(png|jpeg|webp|gif)$/.test(item.mimeType) && /^[\w+/]+={0,2}$/.test(item.data));
      files.push({ uri: "data:" + item.mimeType + ";base64," + item.data, source: { type: "inline" } });
    }
  }
  requireOpenCode(text || files.length);
  const match = /^\/([^\s]+)/.exec(text);
  const skill = match && skills.find(item => item.name === match[1]);
  return { text, files, ...(skill ? { skills: [{ id: skill.id }] } : {}) };
}

function projectEvent(turn, type, data) {
  const message = data.assistantMessageID;
  const stepId = data.sessionID + ":" + message;
  if (type === "session.step.started") {
    turn.messages.set(stepId, { limit: turn.limits.get(modelId(data.model)) });
  }
  const step = turn.messages.get(stepId);
  if (message && !step) return;
  if (type === "session.step.ended" || type === "session.step.failed") {
    turn.messages.delete(stepId);
    for (const [key, call] of turn.tools) {
      if (call.messageID === message && call.sessionID === data.sessionID) {
        turn.tools.delete(key);
        withdraw(turn, data.sessionID, call);
      }
    }
    if (data.sessionID === turn.sessionID && data.tokens) return usage(data.tokens, step?.limit);
    return;
  }
  if (data.sessionID !== turn.sessionID && !type.startsWith("session.tool.")) {
    if (type === "session.created") return { type: "extension", title: "OpenCode · Subagent" };
    return;
  }
  if (/^session\.(text|reasoning)\.(delta|ended)$/.test(type)) {
    const kind = type.startsWith("session.text.") ? "text" : "thought";
    const id = message + ":" + kind + ":" + data.ordinal;
    const previous = turn.parts.get(id);
    if (previous === false) return;
    if (type.endsWith(".delta")) {
      // A large part can be reconciled from the final snapshot without retaining a second copy.
      const prefix = previous ?? "";
      turn.parts.set(id, previous === null || prefix.length + data.delta.length > 1048576
        ? null : prefix + data.delta);
      if (data.delta) return { type: kind, text: data.delta, id };
      return;
    }
    turn.parts.set(id, false);
    if (previous === null || (previous && !data.text.startsWith(previous))) {
      return { type: "snapshot", text: data.text, thought: kind === "thought", id };
    }
    const text = data.text.slice(previous?.length ?? 0);
    if (text) return { type: kind, text, id };
  } else if (type.startsWith("session.tool.")) {
    const id = stepId + ":" + data.id;
    if (type === "session.tool.input.started") {
      turn.tools.set(id, { name: data.name, sessionID: data.sessionID, messageID: message, id: data.id });
    }
    const call = turn.tools.get(id);
    if (!call) return;
    if (type === "session.tool.called") {
      call.active = !data.executed;
      call.input = { path: data.input?.filePath ?? data.input?.path };
    }
    const status = type === "session.tool.success" ? "completed" : type === "session.tool.failed" ? "failed"
      : ["session.tool.called", "session.tool.input.started", "session.tool.progress"].includes(type) ? "running" : null;
    if (status === "completed" || status === "failed") {
      turn.tools.delete(id);
      withdraw(turn, data.sessionID, call);
    }
    if (status) return tool(id, call.name, status, call.input, data.content);
  } else if (type === "session.compaction.ended") {
    return { type: "compaction", text: data.text };
  } else if (type === "session.skill.activated") {
    return { type: "extension", title: "Skill · " + data.name };
  } else if (type === "session.shell.started" || type === "session.shell.ended") {
    const status = type.endsWith(".started") ? "running" : data.shell.exit === 0 ? "completed" : "failed";
    return { ...tool(data.shell.id, "shell", status), output: outputPreview(data.output?.output) };
  }
}

function activeCall(turn, sessionID, source) {
  if (!source || typeof source.id !== "string" || !source.id || typeof source.messageID !== "string" || !source.messageID) return;
  const call = turn.tools.get(sessionID + ":" + source.messageID + ":" + source.id);
  if (call?.active && call.sessionID === sessionID && call.id === source.id && call.messageID === source.messageID) {
    return call;
  }
}

function ticket(turn, pool, sessionID, id, call) {
  requireOpenCode(typeof id === "string" && id.length && Buffer.byteLength(id) <= 512 && !/[\x00-\x1f\x7f]/.test(id));
  const key = sessionID + ":" + id;
  if (pool.has(key)) return;
  const controller = new AbortController();
  const entry = { key, sessionID, call, controller, signal: AbortSignal.any([turn.signal, controller.signal]) };
  pool.set(key, entry);
  return entry;
}

function settle(turn, pool, sessionID, id) {
  // Keep the ID consumed even when a settlement precedes its creation on the event stream.
  const entry = pool.get(sessionID + ":" + id) ?? ticket(turn, pool, sessionID, id);
  entry.controller.abort();
}

function withdraw(turn, owner, call) {
  for (const pool of [turn.permissions, turn.forms]) {
    for (const entry of pool.values()) {
      if (entry.signal.aborted || (owner && entry.sessionID !== owner) || (call && entry.call !== call)) continue;
      entry.controller.abort();
      if (entry.cancel) {
        // A form created directly by a plugin can outlive an interrupted model execution.
        turn.cancellations.push(entry.cancel().catch(error => {
          if (!formSettled(error)) {
            turn.withdrawFailed = true;
            turn.abort.abort();
          }
        }));
      }
    }
  }
}

function permissionDetail({ resources, metadata }) {
  if (!Array.isArray(resources) || !resources.length ||
      !resources.every(value => typeof value === "string" && value.trim())) return;
  let detail = resources.join("\n");
  if (Array.isArray(metadata?.files)) {
    for (const file of metadata.files) {
      if (!file || typeof file.file !== "string" || !Number.isSafeInteger(file.additions) ||
          !Number.isSafeInteger(file.deletions)) return;
      detail += "\n\n" + file.file + "  +" + file.additions + " -" + file.deletions;
      if (typeof file.patch === "string") detail += "\n" + file.patch;
      if (file.more) detail += "\n…";
    }
  }
  if (Buffer.byteLength(detail) <= 128 * 1024) return detail;
}

async function permission(turn, client, approve, request) {
  const { sessionID, id, action, source } = request;
  const call = activeCall(turn, sessionID, source);
  const entry = ticket(turn, turn.permissions, sessionID, id, call);
  if (!entry) return;
  const { key, signal } = entry;
  const detail = permissionDetail(request);
  const known = typeof action === "string" && action.trim() && detail &&
    (source === undefined || (source?.type === "tool" && call));
  const allowed = known && await approve({ id: key, title: action, detail }, signal);
  if (signal.aborted || turn.stopping) return;
  try {
    await client.permission.reply({ sessionID, requestID: id, decision: allowed === true ? "once" : "reject" }, { signal });
  } catch (error) {
    if (!signal.aborted) throw error;
  }
}

const formSizeLimit = 256 * 1024;
const privateLabel = /password|passphrase|api[ _-]?key|secret|credential|private[ _-]?key|access[ _-]?token|refresh[ _-]?token|oauth|\b(?:otp|token|auth|pin)\b|密码|口令|密钥|令牌|验证码/i;
const constraints = {
  string: ["minLength", "maxLength", "format", "pattern"],
  multiselect: ["minItems", "maxItems"],
  boolean: [],
  integer: ["minimum", "maximum"],
  number: ["minimum", "maximum"],
};

function validValue(field, value) {
  const validOption = option => typeof option === "string" &&
    (!field.options || field.custom || field.options.some(item => item.value === option));
  switch (field.type) {
    case "string": {
      if (!validOption(value) || (field.required && !value.length) ||
          value.length < field.minLength || value.length > field.maxLength) return false;
      // Match the server's ECMAScript patterns without letting backtracking block delivery or cancellation.
      if (field.pattern && !runInNewContext("new RegExp(pattern).test(value)",
        { pattern: field.pattern, value }, { timeout: 100 })) return false;
      if (field.format === "email") return /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(value);
      if (field.format === "uri") return URL.canParse(value);
      if (field.format === "date-time") return Number.isFinite(Date.parse(value));
      if (field.format === "date") {
        return /^\d{4}-\d{2}-\d{2}$/.test(value) && Number.isFinite(Date.parse(value)) &&
          new Date(value).toISOString().startsWith(value);
      }
      return true;
    }
    case "multiselect":
      return Array.isArray(value) && value.every(validOption) && new Set(value).size === value.length &&
        (!field.required || value.length > 0) && !(value.length < field.minItems || value.length > field.maxItems);
    case "boolean":
      return typeof value === "boolean";
    case "integer":
    case "number":
      return Number.isFinite(value) && (field.type !== "integer" || Number.isSafeInteger(value)) &&
        !(value < field.minimum || value > field.maximum);
    default:
      return false;
  }
}

function formProperty(field, earlier) {
  const { type, key, title, description, placeholder, options, when } = field;
  requireOpenCode(typeof key === "string" && key.trim() && Buffer.byteLength(key) <= 256 &&
    !/[\x00-\x1f\x7f-\x9f]/.test(key) && !Object.hasOwn(Object.prototype, key) &&
    key !== "prototype" && !earlier.has(key) && Object.hasOwn(constraints, type));
  requireOpenCode(!field.hidden && !field.isSecret && !field.secret && !field.writeOnly && !field.url &&
    [key, title, description, placeholder].every(label =>
      label === undefined || (typeof label === "string" && !privateLabel.test(label))));
  for (const flag of [field.required, field.custom, field.hidden]) {
    requireOpenCode(flag === undefined || typeof flag === "boolean");
  }
  requireOpenCode(when === undefined || Array.isArray(when));
  for (const condition of when ?? []) {
    const target = earlier.get(condition.key);
    requireOpenCode(target && ["eq", "neq"].includes(condition.op));
    const valueType = target.type === "multiselect" ? "string" : target.type === "integer" ? "number" : target.type;
    requireOpenCode(typeof condition.value === valueType && (!target.options || target.custom ||
      target.options.some(option => option.value === condition.value)));
  }
  const property = { type: type === "multiselect" ? "array" : type };
  if (title) property.title = title;
  if (description || placeholder) property.description = [description, placeholder].filter(Boolean).join("\n");
  for (const name of constraints[type]) {
    const value = field[name];
    if (value === undefined) continue;
    if (name === "format") requireOpenCode(["email", "uri", "date", "date-time"].includes(value));
    else if (name === "pattern") {
      requireOpenCode(typeof value === "string" && Buffer.byteLength(value) <= 16384);
      new RegExp(value);
    } else if (name === "minimum" || name === "maximum") requireOpenCode(Number.isFinite(value));
    else requireOpenCode(Number.isSafeInteger(value) && value >= 0);
    property[name] = value;
  }
  requireOpenCode(!(field.minimum > field.maximum || field.minLength > field.maxLength || field.minItems > field.maxItems));
  if (options !== undefined || type === "multiselect") {
    requireOpenCode((type === "multiselect" || type === "string") &&
      Array.isArray(options) && options.length && options.length <= 256);
    const values = new Set();
    const choices = options.map(option => {
      requireOpenCode(typeof option.value === "string" && !values.has(option.value) &&
        typeof option.label === "string" && option.label.trim() &&
        (option.description === undefined || typeof option.description === "string"));
      values.add(option.value);
      const choice = { const: option.value, title: option.label };
      if (option.description) choice.description = option.description;
      return choice;
    });
    if (type === "multiselect") property.items = { anyOf: choices };
    else property.oneOf = choices;
    if (field.custom) property["x-luma-custom"] = true;
  }
  if (field.default !== undefined) {
    requireOpenCode(validValue(field, field.default));
    property.default = field.default;
  }
  return property;
}

function conditionMatches({ key, op, value }, answer) {
  if (!Object.hasOwn(answer, key)) return false;
  const actual = answer[key];
  const equal = Array.isArray(actual) ? actual.includes(value) : actual === value;
  return op === "eq" ? equal : !equal;
}

async function collectAnswer(form, ask, entry) {
  const { fields, metadata, title } = form;
  requireOpenCode(ask && Array.isArray(fields) && fields.length && fields.length <= 64 &&
    Buffer.byteLength(JSON.stringify(fields)) <= formSizeLimit &&
    (!metadata?.tool || entry.call) && !metadata?.url && !metadata?.secret &&
    (!metadata?.kind || ["question", "websearch.provider", "mcp-elicitation"].includes(metadata.kind)));
  const message = [title, metadata?.message].filter(Boolean).join("\n");
  requireOpenCode(typeof title === "string" && message.trim() && Buffer.byteLength(message) <= 16384 &&
    !privateLabel.test(message));
  const earlier = new Map();
  const properties = new Map();
  for (const field of fields) {
    properties.set(field.key, formProperty(field, earlier));
    earlier.set(field.key, field);
  }
  const answer = {};
  const processed = new Set();
  while (processed.size < fields.length) {
    // An unanswered dependency disables both eq and neq, including through inactive fields.
    const ready = fields.filter(field => !processed.has(field.key) &&
      (field.when ?? []).every(condition => processed.has(condition.key)));
    const visible = ready.filter(field => (field.when ?? []).every(condition => conditionMatches(condition, answer)));
    for (const field of ready) processed.add(field.key);
    if (!visible.length) continue;
    const schema = {
      type: "object",
      properties: Object.fromEntries(visible.map(field => [field.key, properties.get(field.key)])),
      required: visible.filter(field => field.required).map(field => field.key),
    };
    requireOpenCode(Buffer.byteLength(JSON.stringify(schema)) <= formSizeLimit);
    entry.signal.throwIfAborted();
    const result = await ask({ id: "form_" + randomUUID(), message, schema }, entry.signal);
    entry.signal.throwIfAborted();
    if (result?.action === "decline" || result?.action === "cancel") return;
    const values = result?.content;
    requireOpenCode(result?.action === "accept" && values && typeof values === "object" && !Array.isArray(values) &&
      Buffer.byteLength(JSON.stringify(values)) <= formSizeLimit &&
      Object.keys(values).every(key => Object.hasOwn(schema.properties, key)));
    for (const field of visible) {
      if (!Object.hasOwn(values, field.key)) {
        requireOpenCode(!field.required);
        continue;
      }
      const value = values[field.key];
      requireOpenCode(validValue(field, value));
      answer[field.key] = value;
    }
  }
  requireOpenCode(Buffer.byteLength(JSON.stringify(answer)) <= formSizeLimit);
  return answer;
}

function formSettled(error) {
  return ["FormNotFoundError", "FormAlreadySettledError"].includes(error?._tag);
}

async function interact(turn, client, emit, form) {
  const { sessionID, id } = form;
  const call = activeCall(turn, sessionID, form.metadata?.tool);
  const entry = ticket(turn, turn.forms, sessionID, id, call);
  if (!entry) return;
  const { signal } = entry;
  const target = { sessionID, formID: id };
  const api = client.session.form;
  const notice = () => emit({ type: "extension", title: "OpenCode · Unsupported interactive form cancelled", turnId: turn.id });
  // Register cancellation before the first await. Aborting a pending HTTP read
  // cannot dismiss a form retained independently by a provider plugin.
  let cancellation;
  entry.cancel = () => cancellation ??= api.cancel(target);
  try {
    const detail = await api.get(target, { signal });
    if (signal.aborted || detail.state.status !== "pending") return;
    requireOpenCode(detail.sessionID === sessionID && detail.id === id);
    let answer;
    try {
      requireOpenCode(isDeepStrictEqual(detail.metadata?.tool, form.metadata?.tool));
      answer = await collectAnswer(detail, turn.ask, entry);
    } catch {
      if (signal.aborted) return;
      notice();
    }
    if (signal.aborted || turn.stopping) return;
    if (!answer) return await entry.cancel();
    const latest = await api.get(target, { signal });
    if (signal.aborted || latest.state.status !== "pending") return;
    requireOpenCode(isDeepStrictEqual(latest, detail));
    await api.reply({ ...target, answer }, { signal });
  } catch (error) {
    if (signal.aborted || formSettled(error)) return;
    if (error?._tag !== "FormInvalidAnswerError") throw error;
    notice();
    await entry.cancel();
  } finally {
    entry.cancel = undefined;
  }
}

// The HTTP response only confirms admission. Delivery and the response can arrive in either order.
async function steer(turn, client, body) {
  requireOpenCode(turn.started && turn.delivered && !turn.stopping && !turn.ending && !turn.signal.aborted && !turn.steer);
  const id = "msg_luma_" + randomUUID();
  const controller = new AbortController();
  const signal = AbortSignal.any([controller.signal, turn.signal]);
  const receipt = Promise.withResolvers();
  const pending = { id, controller, receipt };
  turn.steer = pending;
  signal.addEventListener("abort", () => receipt.resolve(false), { once: true });
  async function submit() {
    const actual = await checkDestination(client, turn, signal);
    requireOpenCode(matchesModel(actual, turn.model) && !signal.aborted);
    pending.sent = true;
    const payload = { sessionID: turn.sessionID, id, ...body, delivery: "steer" };
    const ack = await client.session.prompt(payload, { signal });
    requireOpenCode(ack.sessionID === turn.sessionID && ack.id === id && ack.delivery === "steer");
    pending.accepted = true;
    if (pending.delivered) receipt.resolve(true);
  }
  try {
    submit().catch(receipt.reject);
    requireOpenCode(await receipt.promise && !signal.aborted && !turn.stopping && !turn.ending);
  } catch {
    if (pending.sent && !pending.settled && !signal.aborted) turn.abort.abort();
    throw new Error("OpenCode did not confirm delivery");
  } finally {
    controller.abort();
    turn.steer = undefined;
  }
}

async function retractSteer(turn, client) {
  const pending = turn.steer;
  if (!pending) return;
  pending.controller.abort();
  if (!pending.sent || pending.settled || turn.signal.aborted) return;
  // If admission is still in flight, the server may have accepted the message without our seeing its reply.
  pending.cancelling ??= client.session.inbox.cancel({ sessionID: turn.sessionID, inboxID: pending.id });
  await pending.cancelling;
}

function consume(turn, event, client, emit, approve) {
  const { type, data, durable } = event;
  if (!data || /^(?:auth|credential|integration|env_secret)\./.test(type)) return;
  const sessionID = type === "form.created" ? data.form.sessionID : data.sessionID;
  if (type === "form.created" && sessionID === "global" && turn.started) {
    emit({ type: "extension", title: "OpenCode · Global form cannot be answered in this session", turnId: turn.id });
    return;
  }
  const root = sessionID === turn.sessionID;
  if (!root && type === "session.created" && turn.started && validId(sessionID) && turn.sessions.has(data.parentID) &&
      data.location?.directory === turn.cwd) turn.sessions.add(sessionID);
  if (!turn.sessions.has(sessionID)) return;
  requireOpenCode(type !== "session.moved" && !(type === "session.inbox.enqueued" && data.item?.type === "move"));
  if (root && type === "session.model.selected") requireOpenCode(matchesModel(data.model, turn.model));
  if (root && type === "session.inbox.enqueued" && data.inboxID === turn.id) turn.enqueued = true;
  if (!turn.enqueued) return;
  if (event.id) {
    if (turn.recent.has(event.id)) return;
    turn.recent.add(event.id);
    if (turn.recent.size > 4096) turn.recent.delete(turn.recent.values().next().value);
  }
  if (root && durable) {
    if (durable.seq <= turn.sequence) return;
    turn.sequence = durable.seq;
  }
  if (root && type === "session.execution.started") turn.started = true;
  if (root && type === "session.inbox.delivered" && data.inboxID === turn.id) turn.delivered = true;
  if (root && turn.steer?.sent && !turn.steer.settled && data.inboxID === turn.steer.id &&
      (type === "session.inbox.delivered" || type === "session.inbox.cancelled")) {
    turn.steer.settled = true;
    turn.steer.delivered = type === "session.inbox.delivered";
    if (!turn.steer.delivered || turn.steer.accepted) turn.steer.receipt.resolve(turn.steer.delivered);
  }
  const projected = turn.started ? projectEvent(turn, type, data) : undefined;
  // Native metadata, provider payloads and tool inputs can contain secrets.
  const raw = { type, id: event.id, created: event.created, seq: durable?.seq, sessionID, turnId: turn.id };
  emit({ ...(projected ?? { type: "raw" }), raw, turnId: turn.id });
  if (root && type === "session.inbox.cancelled" && data.inboxID === turn.id) return "interrupted";
  if (!turn.started) return;
  if (type === "permission.asked") {
    if (!turn.stopping) permission(turn, client, approve, data).catch(() => turn.abort.abort());
  } else if (type === "permission.replied") {
    settle(turn, turn.permissions, sessionID, data.requestID);
  } else if (type === "form.created") {
    if (!turn.stopping) interact(turn, client, emit, data.form).catch(() => turn.abort.abort());
  } else if (type === "form.replied" || type === "form.cancelled") {
    settle(turn, turn.forms, sessionID, data.id);
  } else if (type.endsWith(".asked") || type.endsWith(".requested")) {
    throw new Error("Unsupported OpenCode request");
  }
  if (!root) {
    if (["session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"].includes(type)) {
      withdraw(turn, sessionID);
      turn.sessions.delete(sessionID);
    }
    return;
  }
  if (type === "session.execution.succeeded" && turn.delivered) return "completed";
  if (type === "session.execution.interrupted") return "interrupted";
  if (type === "session.execution.failed") throw new Error("OpenCode execution failed");
}

async function stream(turn, client, input, emit, approve) {
  const { signal, sessionID, id } = turn;
  const watchdog = setTimeout(() => turn.abort.abort(), 45000);
  const ready = setTimeout(() => turn.abort.abort(), 12000);
  const events = client.event.subscribe({ signal, onActivity: () => watchdog.refresh() });
  try {
    for await (const event of events) {
      if (!turn.submitted) {
        requireOpenCode(event.type === "server.connected");
        clearTimeout(ready);
        const actual = await checkDestination(client, turn, signal);
        requireOpenCode(matchesModel(actual, turn.model));
        if (turn.stopping) return "interrupted";
        turn.submitted = true;
        const ack = await client.session.prompt({ sessionID, id, ...input });
        requireOpenCode(ack.sessionID === sessionID && ack.id === id);
        turn.accepted.resolve(true);
        turn.startTimeout = setTimeout(() => turn.abort.abort(), 30000);
        continue;
      }
      requireOpenCode(event.type !== "server.connected");
      const outcome = consume(turn, event, client, emit, approve);
      if (turn.started) clearTimeout(turn.startTimeout);
      if (outcome) return outcome;
    }
    throw new Error("OpenCode event stream disconnected");
  } finally {
    turn.ending = true;
    withdraw(turn);
    clearTimeout(ready);
    clearTimeout(watchdog);
    clearTimeout(turn.startTimeout);
    await Promise.all([retractSteer(turn, client), ...turn.cancellations]);
    requireOpenCode(!turn.withdrawFailed);
  }
}

function driverForSession(server, options, session, models, model, limits, history, skills) {
  const { client, signal, version, close } = server;
  const { emit, approve, ask, cwd, disconnected } = options;
  if (disconnected) signal.addEventListener("abort", disconnected, { once: true });
  const sessionID = session.id;
  let current;
  let selected = session.model;
  const capabilities = ["approval", "interrupt", "resume", "fork", "subagents", "mcp", "skills",
    "terminal", "files", "compaction", "usage", "extensions", "steer"];
  if (models.length) capabilities.push("model");
  if (ask) capabilities.push("questions");
  if (models.some(item => item.efforts.length)) capabilities.push("reasoning");
  if (models.some(item => item.image)) capabilities.push("image");
  return {
    sessionId: sessionID, version, capabilities, models, model, history, close,
    effort: models.find(item => item.id === model)?.efforts.includes(selected?.variant) ? selected.variant : null,
    commands: skills.map(({name, description}) => ({name, description: description ?? ""})),
    async prompt(input) {
      requireOpenCode(!current && !signal.aborted && !input.fast);
      const choice = models.find(item => item.id === (input.model || modelId(selected) || model));
      requireOpenCode(choice && (!input.effort || choice.efforts.includes(input.effort)));
      const body = promptBody(input.content, choice, skills);
      const abort = new AbortController();
      const turn = {
        sessionID, cwd, projectID: session.projectID, id: "msg_luma_" + randomUUID(), choice, limits, abort, ask,
        signal: AbortSignal.any([abort.signal, signal]), accepted: Promise.withResolvers(),
        sessions: new Set([sessionID]), sequence: -1, permissions: new Map(), forms: new Map(), cancellations: [],
        messages: new Map(), parts: new Map(), tools: new Map(), recent: new Set(),
      };
      current = turn;
      try {
        const actual = await checkDestination(client, turn, turn.signal);
        if (turn.stopping) return "interrupted";
        const separator = choice.id.indexOf("/");
        const next = {
          providerID: choice.id.slice(0, separator), id: choice.id.slice(separator + 1),
          // Luma sends null when the user explicitly resets the variant.
          variant: input.effort === undefined && modelId(selected) === choice.id
            ? selected.variant : input.effort ?? undefined,
        };
        if (!matchesModel(actual, next)) {
          await client.session.switchModel({ sessionID, model: next });
        }
        selected = turn.model = next;
        if (turn.stopping) return "interrupted";
        return await stream(turn, client, body, emit, approve);
      } catch {
        if (turn.stopping && !turn.submitted && !signal.aborted) return "interrupted";
        await close();
        throw new Error("OpenCode turn failed. Reopen the session to inspect its history.");
      } finally {
        turn.accepted.resolve(false);
        abort.abort();
        clearTimeout(turn.stopTimeout);
        current = undefined;
      }
    },
    async steer({ content }) {
      const turn = current;
      requireOpenCode(turn);
      return steer(turn, client, promptBody(content, turn.choice, skills));
    },
    async interrupt() {
      const turn = current;
      if (!turn || turn.stopping) return;
      turn.stopping = true;
      withdraw(turn);
      if (!turn.submitted) return turn.abort.abort();
      if (!(await turn.accepted.promise) || current !== turn) return;
      turn.stopTimeout = setTimeout(() => turn.abort.abort(), 10000);
      try {
        await Promise.all([retractSteer(turn, client), client.session.interrupt({ sessionID, resume: false })]);
      } catch {
        turn.abort.abort();
        throw new Error("OpenCode interrupt failed");
      }
    },
  };
}

export async function openCodeSession(options, server) {
  const { cwd, sessionId, fork } = options;
  const { client, signal } = server;
  try {
    const location = { directory: cwd };
    requireOpenCode(sessionId == null ? !fork : validId(sessionId));
    let session = sessionId == null ? await client.session.create({ location })
      : await client.session.get({ sessionID: sessionId });
    await verifySession(session, cwd, sessionId);
    if (fork) {
      const branch = await client.session.fork({ sessionID: sessionId });
      await verifySession(branch, cwd);
      requireOpenCode(branch.id !== sessionId && branch.fork?.sessionID === sessionId &&
        branch.projectID === session.projectID);
      session = branch;
    }
    requireOpenCode(!(await client.session.active())[session.id]);
    const { enabled, preferred } = await catalog(client, location, signal);
    const models = enabled.map(item => ({
      id: modelId(item), name: item.name + " · " + item.providerID,
      image: item.capabilities.input.includes("image"), efforts: item.variants.map(variant => variant.id),
    }));
    const limits = new Map(enabled.map(item => [modelId(item), item.limit.context]));
    const model = modelId(session.model ?? preferred) ?? models[0]?.id;
    const history = sessionId == null ? [] : await readHistory(client, session.id, limits);
    requireOpenCode(!signal.aborted);
    const { data: skills } = await client.skill.list({ location });
    return driverForSession(server, options, session, models, model, limits, history, skills);
  } catch {
    await server.close();
    throw new Error("Cannot open this OpenCode session in the current project");
  }
}

async function startServer(options) {
  if (!Promise.withResolvers) throw new Error("OpenCode requires Node.js 22 or newer");
  const { OpenCode } = await import("@opencode/client").catch(() => {
    throw new Error("Cannot load the OpenCode client");
  });
  return serveOpenCode(options, OpenCode);
}

export async function diagnose(options, server) {
  server ??= await startServer(options);
  try {
    const { enabled, preferred } = await catalog(server.client, { directory: options.cwd }, server.signal);
    return { version: server.version, models: enabled.length, model: modelId(preferred) };
  } finally {
    await server.close();
  }
}

export async function createDriver(options) {
  return openCodeSession(options, await startServer(options));
}
