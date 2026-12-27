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

export async function serveOpenCode({ executable, cwd, clientVersion }, OpenCode) {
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
    requireOpenCode(/^2\.\d+\.\d+$/.test(info.version) && (!clientVersion || clientVersion === info.version) &&
      info.urls.length > 0 && info.urls.every(url => endpoint(url) === baseUrl));
    return { client, version: info.version, signal: lifetime.signal, close, owned: true };
  } catch {
    await close();
    throw new Error("Cannot start a local OpenCode v2 server");
  }
}

function modelId(model) {
  return model && model.providerID + "/" + model.id;
}

function selectedVariant(model, choice) {
  // 2.4.4 and 2.6.7 can echo "default" for an omitted override. A variant
  // actually listed under this name remains a distinct user selection.
  if (model?.variant === "default" && choice && !choice.variants.includes("default")) return null;
  return model?.variant ?? null;
}

function matchesModel(actual, turn) {
  return actual?.providerID === turn.model.providerID && actual.id === turn.model.id &&
    selectedVariant(actual, turn.choice) === (turn.model.variant ?? null);
}

async function checkDestination(client, turn, signal) {
  const { sessionID, cwd, projectID } = turn;
  const [latest, pending, active] = await Promise.all([
    client.session.get({ sessionID }, { signal }),
    client.session.inbox.list({ sessionID }, { signal }),
    client.session.active({ signal }),
  ]);
  await verifySession(latest, cwd, sessionID);
  requireOpenCode(latest.projectID === projectID && latest.parentID === turn.parentID &&
    (turn.submitted || !active[sessionID]) &&
    !pending.some(item => ["user", "move", "compaction"].includes(item.type)));
  return latest;
}

function scoped(response, location) {
  requireOpenCode(!response.location || response.location.directory === location.directory);
  return response.data;
}

function validName(value) {
  return typeof value === "string" && value.trim().length && Buffer.byteLength(value) <= 512 &&
    !/[\x00-\x1f\x7f]/.test(value);
}

async function catalog(client, location, signal) {
  // A cold location returns an empty snapshot until provider plugins finish activating.
  const activation = Date.now() + 5000;
  let plugins;
  do {
    plugins = scoped(await client.plugin.list({ location }, { signal }), location);
    if (plugins.length || Date.now() >= activation) break;
    await delay(100, null, { signal });
  } while (true);
  const deadline = Date.now() + 10000;
  for (;;) {
    const data = scoped(await client.model.list({ location }, { signal }), location);
    const enabled = data.filter(model => model.enabled && (!model.type || model.type === "chat") &&
      validName(model.id) && validName(model.providerID) && !model.providerID.includes("/"));
    const preferred = scoped(await client.model.default({ location }, { signal }), location);
    if ((enabled.length && (!preferred || enabled.some(model => modelId(model) === modelId(preferred)))) ||
        Date.now() >= deadline) {
      requireOpenCode(enabled.length && new Set(enabled.map(modelId)).size === enabled.length);
      return { enabled, preferred, plugins };
    }
    await delay(100, null, { signal });
  }
}

function describeModel(item, enabled) {
  const variants = [...new Set(item.variants.map(variant => variant.id).filter(validName))];
  const { speed, defaultVariant } = item.experimental ?? {};
  const input = item.capabilities.input.filter(validName);
  const output = (item.capabilities.output ?? []).filter(validName);
  const model = {
    id: modelId(item), providerID: item.providerID, modelID: item.modelID ?? item.id,
    name: item.name + " · " + item.providerID,
    input, output, image: input.includes("image"), efforts: [], variants,
    contextWindow: item.limit.context > 0 ? item.limit.context : undefined,
    defaultVariant: variants.includes(defaultVariant) ? defaultVariant : undefined,
  };
  if (validName(speed?.id) && typeof speed.faster === "boolean" &&
      enabled.some(base => base.providerID === item.providerID && base.id === speed.base && !base.experimental?.speed)) {
    model.speed = { base: speed.base, id: speed.id, faster: speed.faster };
  }
  return model;
}

function slashCommands(commands, skills) {
  const actions = new Map();
  const register = (name, action) => {
    if (!validName(name) || Buffer.byteLength(name) > 128 || !/^[\p{L}\p{N}_:.-]+$/u.test(name) ||
        ["login", "logout"].includes(name)) return;
    actions.set(name, actions.has(name) ? null : action);
  };
  register("compact", { type: "compact" });
  for (const { name, description } of commands) register(name, { type: "command", name, description });
  for (const { name, description, id } of skills) register(name, { type: "skill", description, id });
  // A command and a skill with the same name can do very different things.
  for (const { name, description } of commands) {
    if (actions.get(name) === null) register("command:" + name, { type: "command", name, description });
  }
  for (const { name, description, id } of skills) {
    if (actions.get(name) === null) register("skill:" + name, { type: "skill", description, id });
  }
  if (!actions.get("compact")) register("session:compact", { type: "compact" });
  return actions;
}

function workspaceLimits(data) {
  if (!data) return null;
  const amount = value => Number.isFinite(value) && value >= 0;
  const meter = ({ percent, limited, resetsAt }) => {
    requireOpenCode(amount(percent) && percent <= 100 && typeof limited === "boolean" && amount(resetsAt));
    return { percent, limited, resetsAt };
  };
  const budgets = data.budgets.map(({ limit, spent, scope, per, coverage, shared, resetsAt }) => {
    requireOpenCode(amount(limit) && amount(spent) && amount(resetsAt) && typeof shared === "boolean" &&
      ["each", "combined"].includes(scope) && ["set", "model"].includes(per) && ["all", "models"].includes(coverage));
    return { limit, spent, scope, per, coverage, shared, resetsAt };
  });
  const { go } = data;
  return { budgets, ...(go ? { go: {
    rolling: meter(go.rolling), weekly: meter(go.weekly), monthly: meter(go.monthly),
  } } : {}) };
}

async function publicIdentity(client, location, providerID, signal) {
  if (!client.integration?.get || !providerID) return null;
  let result;
  try {
    result = await client.integration.get({ integrationID: providerID, location }, { signal });
  } catch (error) {
    // Custom providers need not register an integration. Never look up
    // credential values or evaluate the provider's environment variables.
    if (error?._tag === "IntegrationNotFoundError") return null;
    throw error;
  }
  const info = scoped(result, location);
  requireOpenCode(info.id === providerID && Array.isArray(info.connections));
  return {
    status: info.experimental?.status?.status,
    connections: info.connections.map(connection => {
      const status = connection.status?.status;
      if (connection.type === "env") return { type: "env", name: connection.name, status };
      requireOpenCode(connection.type === "credential" && validName(connection.id));
      return { type: "credential", id: connection.id, method: connection.method, status,
        identity: connection.experimental?.identity };
    }),
  };
}

function accessRefused(error) {
  return error?._tag === "UnauthorizedError" || error?._tag === "ForbiddenError" ||
    (error?.reason === "UnexpectedStatus" && [401, 403].includes(error.cause?.status));
}

function invalidateIdentity(turn) {
  turn.identityChanged = true;
  turn.emit({ type: "accounting", limitScope: "unauthorized", limits: null, turnId: turn.id });
  if (turn.submitted) suspend(turn);
  throw new Error("OpenCode sign-in changed");
}

async function verifyIdentity(turn, client, signal) {
  const { providerID } = turn.model;
  const actual = await publicIdentity(client, { directory: turn.cwd }, providerID, signal);
  signal.throwIfAborted();
  if (!turn.identities.has(providerID)) turn.identities.set(providerID, actual);
  if (!isDeepStrictEqual(turn.identities.get(providerID), actual)) invalidateIdentity(turn);
}

async function allowances(server, location, providerID, signal) {
  const { client, version } = server;
  if (!["opencode", "opencode-go"].includes(providerID)) return { limits: null, limitScope: "thirdParty" };
  if (!["2.4.4", "2.6.4", "2.6.7"].includes(version) || !client.usage?.limits) {
    return { limits: null, limitScope: "unsupported" };
  }
  const unknown = { limits: null, limitScope: "unauthorized" };
  signal = AbortSignal.any([signal, AbortSignal.timeout(3000)]);
  try {
    const identity = await publicIdentity(client, location, providerID, signal);
    if (!identity || identity.status || !identity.connections.some(item => item.type === "credential" && !item.status)) {
      return unknown;
    }
    const result = scoped(await client.usage.limits({ location }, { signal }), location);
    if (!isDeepStrictEqual(identity, await publicIdentity(client, location, providerID, signal)) || signal.aborted) return unknown;
    return { limits: workspaceLimits(result), limitScope: "workspace" };
  } catch {
    return unknown;
  }
}

async function inventory(server, location, session, ide, ask, signal) {
  const { client } = server;
  const { enabled, preferred, plugins } = await catalog(client, location, signal);
  const [agents, commands, skills, mcp] = await Promise.all([client.agent, client.command, client.skill, client.mcp]
    .map(async api => scoped(await api.list({ location }, { signal }), location)));
  const models = enabled.map(item => describeModel(item, enabled));
  const model = modelId(session.model ?? preferred) ?? models[0]?.id;
  const actions = slashCommands(commands, skills);
  const capabilities = ["approval", "interrupt", "resume", "fork", "subagents", "mcp", "skills",
    "terminal", "files", "compaction", "usage", "extensions", "steer", "model"];
  if (ide) capabilities.push("ide-read");
  if (ask) capabilities.push("questions");
  if (models.some(item => item.image)) capabilities.push("image");
  const openCode = {
    agent: session.agent ?? null, confirmed: !!session.model,
    skills: [...actions].filter(([, action]) => action?.type === "skill").map(([name]) => name),
    agents: agents.filter(agent => !agent.hidden && ["primary", "all"].includes(agent.mode) &&
      validName(agent.id) && validName(agent.name)).map(({ id, name }) => ({ id, name })),
    variant: selectedVariant(session.model, models.find(item => item.id === model)),
    plugins: plugins.map(plugin => plugin.id).filter(validName),
    mcp: mcp.filter(item => validName(item.name) &&
      ["connected", "pending", "disabled", "failed", "needs_auth"].includes(item.status?.status))
      .map(({ name, status }) => ({ name, status: status.status })),
    ...(ide ? { ideToolName: ide.name } : {}),
  };
  requireOpenCode(new Set(openCode.agents.map(agent => agent.id)).size === openCode.agents.length);
  return {
    actions,
    limits: new Map(models.map(item => [item.id, item.contextWindow])),
    info: {
      models, model, openCode, capabilities, effort: null,
      commands: [...actions].flatMap(([name, action]) => action ? [{ name, description: action.description ?? "" }] : []),
    },
  };
}

function accounting({ tokens, cost }) {
  const { input, output, reasoning, cache } = tokens;
  return { type: "accounting", input, output, reasoning, cacheRead: cache.read, cacheWrite: cache.write,
    costUsd: Number.isFinite(cost) && cost >= 0 ? cost : undefined };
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

function tool(id, name, status, input, content, metadata, cwd) {
  const privateCode = /^luma[a-f0-9]{14}_luma_(?:code|resources)_v1$/.test(name);
  const kind = /^(bash|shell|terminal|exec_command|codemode)$/.test(name) ? "execute"
    : /^(edit|write|apply_patch|multiedit)$/.test(name) ? "edit"
    : /^(task|agent|subagent)$/.test(name) ? "task"
    : /^(read|view)$/.test(name) ? "read"
    : /^(grep|glob|websearch|search|list)$/.test(name) ? "search" : "other";
  const changes = kind === "edit" && status === "completed" && Array.isArray(metadata?.files)
    ? metadata.files.filter(file => validName(file?.file)).map(file => ({
      path: file.file,
      patch: typeof file.patch === "string" && Buffer.byteLength(file.patch) <= 128 * 1024 ? file.patch : undefined,
      operation: file.status === "added" ? "add" : file.status === "deleted" ? "delete" : "update",
    })) : [];
  const path = privateCode ? undefined : changes[0]?.path ?? input?.filePath ?? input?.path;
  const output = privateCode || name === "question" || name === "env-secret" ? undefined :
    content?.filter(item => item.type === "text").map(item => item.text).join("\n");
  const images = output === undefined ? [] : content.filter(item => item.mime?.startsWith("image/")).map(historyImage);
  return {
    type: "tool", id, title: name, kind, status,
    ...(images.length ? { images } : {}),
    ...(changes.length ? { changes, patch: changes[0].patch, operation: changes[0].operation } : {}),
    ...(kind === "execute" ? {
      command: typeof input?.command === "string" ? input.command : undefined,
      cwd: typeof input?.cwd === "string" ? input.cwd : cwd,
      exitCode: Number.isSafeInteger(metadata?.exit) ? metadata.exit : undefined,
    } : {}),
    output: outputPreview(output),
    path: typeof path === "string" ? path : undefined,
  };
}

function* replay(message, limits, sessionID) {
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
        yield tool(sessionID + ":" + id, item.name, status === "completed" ? "completed" :
          status === "error" ? "failed" : "running", input, content, item.state.metadata);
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

async function listPages(read, first) {
  const items = [];
  const cursors = new Set();
  let cursor;
  do {
    // The cursor embeds order and filters. V2 rejects requests that repeat them.
    const page = await read({ limit: 100, ...(cursor ? { cursor } : first) });
    items.push(...page.data);
    cursor = page.cursor.next;
    requireOpenCode(!cursor || !cursors.has(cursor));
    cursors.add(cursor);
  } while (cursor);
  return items;
}

function readMessages(client, sessionID, signal) {
  return listPages(page => client.message.list({ sessionID, ...page }, { signal }), { order: "asc" });
}

function listChildren(client, parentID, signal) {
  return listPages(page => client.session.list(page, { signal }), { parentID });
}

function promptBody(content, model, actions) {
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
  const action = match && actions.get(match[1]);
  if (match) requireOpenCode(action !== null && !["login", "logout"].includes(match[1]));
  if (action?.type === "compact") {
    requireOpenCode(!files.length && !text.slice(match[0].length).trim());
    return { method: "compact", body: {} };
  }
  if (action?.type === "command") {
    return { method: "command", body: { name: action.name, text: text.slice(match[0].length).trimStart(), files } };
  }
  return { method: "prompt", body: { text, files, ...(action ? { skills: [{ id: action.id }] } : {}) } };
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
    if (data.sessionID === turn.sessionID && data.tokens && !turn.accounted.has(stepId)) {
      turn.accounted.add(stepId);
      turn.emit({ ...accounting(data), turnId: turn.id });
      return usage(data.tokens, step?.limit);
    }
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
      call.input = { path: data.input?.filePath ?? data.input?.path, command: data.input?.command, cwd: data.input?.cwd };
    }
    const status = type === "session.tool.success" ? "completed" : type === "session.tool.failed" ? "failed"
      : ["session.tool.called", "session.tool.input.started", "session.tool.progress"].includes(type) ? "running" : null;
    if (status === "completed" || status === "failed") {
      turn.tools.delete(id);
      withdraw(turn, data.sessionID, call);
    }
    if (status) {
      const event = tool(id, call.name, status, call.input, data.content,
        { exit: data.metadata?.exit, files: data.metadata?.files ?? call.files }, turn.cwd);
      if (data.sessionID !== turn.sessionID) event.parentId = turn.sessions.get(data.sessionID)?.parentTool;
      if (status !== "running") turn.finishedTools.add(id);
      return event;
    }
  } else if (type === "session.compaction.ended") {
    if (turn.method === "compact") turn.compacted = true;
    if (data.tokens) turn.emit({ ...accounting(data), turnId: turn.id });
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

function ticket(turn, pool, sessionID, id, call, detail) {
  requireOpenCode(typeof id === "string" && id.length && Buffer.byteLength(id) <= 512 && !/[\x00-\x1f\x7f]/.test(id));
  const key = sessionID + ":" + id;
  const previous = pool.get(key);
  if (previous) {
    if (!previous.signal.aborted && !isDeepStrictEqual(previous.detail, detail)) previous.controller.abort();
    return;
  }
  const controller = new AbortController();
  const entry = { key, sessionID, call, detail, controller, signal: AbortSignal.any([turn.signal, controller.signal]) };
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
      if (entry.cancel && !turn.suspended && !turn.signal.aborted) {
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
  const entry = ticket(turn, turn.permissions, sessionID, id, call, request);
  if (!entry) return;
  const { key, signal } = entry;
  const detail = permissionDetail(request);
  const known = typeof action === "string" && action.trim() && detail &&
    (source === undefined || (source?.type === "tool" && call));
  const allowed = known && await approve({ id: key, title: action, detail }, signal);
  if (signal.aborted || turn.stopping) return;
  try {
    const latest = await client.permission.get({ sessionID, requestID: id }, { signal });
    if (signal.aborted || turn.stopping || turn.suspended || !isDeepStrictEqual(latest, request)) return;
    if (allowed === true && call && activeCall(turn, sessionID, source) !== call) return;
    if (allowed === true && call && Array.isArray(request.metadata?.files)) call.files = request.metadata.files;
    entry.sent = true;
    await client.permission.reply({ sessionID, requestID: id, decision: allowed === true ? "once" : "reject" }, { signal });
  } catch (error) {
    if (!signal.aborted && error?._tag !== "PermissionNotFoundError") throw error;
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
  const entry = ticket(turn, turn.forms, sessionID, id, call, form);
  if (!entry) return;
  const { signal } = entry;
  const target = { sessionID, formID: id };
  const api = client.session.form;
  const notice = () => emit({ type: "extension", title: "OpenCode · Unsupported interactive form cancelled", turnId: turn.id });
  // Register cancellation before the first await. Aborting a pending HTTP read
  // cannot dismiss a form retained independently by a provider plugin.
  let cancellation;
  entry.cancel = () => {
    entry.sent = true;
    return cancellation ??= api.cancel(target);
  };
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
    entry.sent = true;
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
  requireOpenCode(!turn.suspended && turn.started && turn.delivered && !turn.stopping && !turn.ending && !turn.signal.aborted && !turn.steer);
  const id = "msg_luma_" + randomUUID();
  const controller = new AbortController();
  const signal = AbortSignal.any([controller.signal, turn.signal]);
  const receipt = Promise.withResolvers();
  const pending = { id, controller, receipt };
  turn.steer = pending;
  signal.addEventListener("abort", () => receipt.resolve(false), { once: true });
  async function submit() {
    const actual = await checkDestination(client, turn, signal);
    await verifyIdentity(turn, client, signal);
    requireOpenCode(matchesModel(actual.model, turn) && actual.agent === turn.agent &&
      !signal.aborted && !turn.suspended && !turn.stopping && !turn.ending);
    pending.sent = true;
    turn.steered.add(id);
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
    if (turn.identityChanged || (pending.sent && !pending.settled && !signal.aborted)) turn.abort.abort();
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
  if (!pending.sent || pending.settled || turn.signal.aborted || turn.suspended) return;
  // If admission is still in flight, the server may have accepted the message without our seeing its reply.
  pending.cancelling ??= client.session.inbox.cancel({ sessionID: turn.sessionID, inboxID: pending.id });
  await pending.cancelling;
}

function delivery(turn, state) {
  if (turn.delivery === state) return;
  turn.delivery = state;
  turn.emit({ type: "delivery", state, turnId: turn.id });
}

function configuration(turn, state, actual) {
  turn.emit({ type: "configuration", state, turnId: turn.id, model: modelId(actual?.model) ?? null,
    agent: actual?.agent ?? null, variant: selectedVariant(actual?.model, turn.choice) });
}

function markDelivered(turn) {
  turn.enqueued = turn.delivered = true;
  delivery(turn, "delivered");
  clearTimeout(turn.startTimeout);
}

function settleSteer(turn, id, delivered) {
  const pending = turn.steer;
  if (!pending?.sent || pending.settled || pending.id !== id) return;
  pending.settled = true;
  pending.delivered = delivered;
  if (!delivered || pending.accepted) pending.receipt.resolve(delivered);
}

function inScope(turn, event) {
  const directory = event.location?.directory;
  return (!directory || directory === turn.cwd) &&
    (!event.data?.location || event.data.location.directory === turn.cwd) &&
    (!event.data?.projectID || event.data.projectID === turn.projectID);
}

async function admitChild(turn, child, client) {
  const { parentID, id } = child;
  if (!turn.started || !turn.delivered || !validId(id) || turn.sessions.has(id) || turn.older.has(id) ||
      !turn.sessions.has(parentID) || child.projectID !== turn.projectID || child.location?.directory !== turn.cwd ||
      (turn.startedAt && child.time?.created < turn.startedAt)) return;
  const actual = await client.session.get({ sessionID: id }, { signal: turn.signal });
  if (actual.id !== id || actual.parentID !== parentID || actual.projectID !== turn.projectID ||
      actual.location?.directory !== turn.cwd || (turn.startedAt && actual.time?.created < turn.startedAt)) return;
  await verifySession(actual, turn.cwd, id);
  const tasks = [...turn.tools].filter(([, call]) => call.sessionID === parentID && call.active &&
    ["task", "agent", "subagent"].includes(call.name));
  turn.sessions.set(id, { parentID, parentTool: tasks.length === 1 ? tasks[0][0] : undefined });
}

function retireChild(turn, sessionID) {
  withdraw(turn, sessionID);
  turn.sessions.delete(sessionID);
  turn.older.add(sessionID);
  for (const [childID, child] of turn.sessions) {
    if (child.parentID === sessionID) retireChild(turn, childID);
  }
}

function respond(turn, client, type, data) {
  const { sessionID } = data;
  if (type === "permission.asked") {
    if (!turn.stopping) permission(turn, client, turn.approve, data).catch(() => turn.abort.abort());
  } else if (type === "permission.replied") {
    settle(turn, turn.permissions, sessionID, data.requestID);
  } else if (type === "form.created") {
    if (!turn.stopping) interact(turn, client, turn.emit, data.form).catch(() => turn.abort.abort());
  } else if (type === "form.replied" || type === "form.cancelled") {
    settle(turn, turn.forms, sessionID, data.id);
  } else if (type.endsWith(".asked") || type.endsWith(".requested")) {
    throw new Error("Unsupported OpenCode request");
  }
}

async function consume(turn, event, client, replaying = false) {
  const { type, data, durable } = event;
  if (!data) return;
  // A move carries the destination, which is necessarily outside the old
  // location filter. Revoke before discarding messages from that location.
  if (type === "session.moved" && durable?.aggregateID === data.sessionID && turn.sessions.has(data.sessionID) &&
      durable.seq > (turn.sessions.get(data.sessionID).seq ?? -1)) {
    throw new Error("OpenCode session moved");
  }
  if (!inScope(turn, event)) return;
  if (/^(credential\.switched|credential\.updated|integration\.updated)$/.test(type) &&
      (!data.integrationID || data.integrationID === turn.model.providerID) &&
      (data.integrationID || type === "integration.updated")) {
    invalidateIdentity(turn);
  }
  if (/^(?:auth|credential|integration|env_secret)\./.test(type)) return;
  const sessionID = type === "form.created" ? data.form.sessionID : data.sessionID;
  if (type === "form.created" && sessionID === "global" && turn.started) {
    turn.emit({ type: "extension", title: "OpenCode · Global form cannot be answered in this session", turnId: turn.id });
    return;
  }
  const root = sessionID === turn.sessionID;
  if (type.startsWith("session.") && !durable && turn.sessions.has(sessionID) &&
      /^session\.(inbox\.|execution\.|tool\.(called|success|failed|input\.started)|step\.(started|ended|failed)|(?:text|reasoning)\.ended)/.test(type)) {
    return "gap";
  }
  if (durable && (durable.aggregateID !== sessionID || !Number.isSafeInteger(durable.seq) || durable.seq < 0)) return;
  if (!root && type === "session.created" && durable) await admitChild(turn, { ...data, id: sessionID }, client);
  if (!root && turn.sessions.has(sessionID) && type === "session.step.started" &&
      !(await client.session.active({ signal: turn.signal }))[sessionID]) return retireChild(turn, sessionID);
  const owner = turn.sessions.get(sessionID);
  if (!owner) return;
  if (durable) {
    if (durable.seq <= owner.seq) return;
    if (owner.seq != null && durable.seq !== owner.seq + 1) return "gap";
    owner.seq = durable.seq;
  }
  if (event.id) {
    const key = sessionID + ":" + event.id;
    if (turn.recent.has(key)) return;
    turn.recent.add(key);
    if (turn.recent.size > 4096) turn.recent.delete(turn.recent.values().next().value);
  }
  requireOpenCode(!["session.moved", "session.deleted", "session.revert.staged"].includes(type) &&
    !(type === "session.inbox.enqueued" && data.item?.type === "move"));
  if (root && type === "session.model.selected") requireOpenCode(matchesModel(data.model, turn));
  if (root && type === "session.agent.selected") requireOpenCode(data.agent === turn.agent);
  if (root && type === "session.inbox.enqueued") {
    // command() has no caller-supplied ID. Bind the single new user input after
    // the idle session's pre-submit watermark, never its HTTP 204 response.
    if (turn.method === "command" && data.item?.type === "user" && !turn.inboxID && durable) {
      requireOpenCode(validName(data.inboxID) && data.inboxID.startsWith("msg_"));
      turn.inboxID = data.inboxID;
    }
    if (data.inboxID === turn.inboxID && !turn.enqueued) {
      turn.enqueued = true;
      delivery(turn, "queued");
    } else if (data.item?.type === "user" && data.inboxID !== turn.steer?.id && data.inboxID !== turn.inboxID) {
      throw new Error("Unexpected concurrent input");
    }
  }
  if (!turn.enqueued) return;
  if (root && type === "session.execution.started") {
    turn.started = true;
    turn.startedAt = event.created;
  }
  if (root && type === "session.inbox.delivered" && data.inboxID === turn.inboxID) markDelivered(turn);
  if (root && (type === "session.inbox.delivered" || type === "session.inbox.cancelled")) {
    settleSteer(turn, data.inboxID, type === "session.inbox.delivered");
  }
  if (root && type === "session.step.started" && data.model) {
    const changed = !matchesModel(data.model, turn) || (turn.agent != null && turn.agent !== data.agent);
    if (changed || (!turn.agent && data.agent)) configuration(turn, changed ? "redirected" : "confirmed", data);
  }
  const projected = turn.started ? projectEvent(turn, type, data) : undefined;
  // Never attach provider fields, task payloads, form replies or credentials to diagnostics.
  const raw = { type, seq: durable?.seq, sessionID, turnId: turn.id };
  turn.emit({ ...(projected ?? { type: "raw" }), raw, turnId: turn.id });
  if (root && type === "session.inbox.cancelled" && data.inboxID === turn.inboxID) return "interrupted";
  if (!turn.started) return;
  if (!replaying && !turn.suspended) {
    if (root && durable && (type === "session.step.started" || type === "session.step.ended" || type === "session.step.failed")) {
      turn.ide?.observe(event);
    }
    if (root && turn.delivered && !turn.stopping && durable && type.startsWith("session.tool.") && projected &&
        (type !== "session.tool.called" || data.executed === false)) {
      if (type === "session.tool.called") turn.observedCalls.add(projected.id);
      turn.ide?.observe(event);
    }
    respond(turn, client, type, data);
  }
  if (!root) {
    if (["session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"].includes(type)) {
      retireChild(turn, sessionID);
    }
    return;
  }
  if (type === "session.execution.succeeded") {
    if (!turn.delivered || (turn.method === "compact" && !turn.compacted)) return "gap";
    return "completed";
  }
  if (type === "session.execution.interrupted") return "interrupted";
  if (type === "session.execution.failed" || (type === "session.compaction.failed" && turn.method === "compact")) {
    throw new Error("OpenCode execution failed");
  }
}

async function readLog(turn, client, sessionID, after, signal) {
  const events = [];
  const query = { sessionID, follow: false };
  if (after != null && after >= 0) query.after = after;
  let previous = after;
  for await (const event of client.session.log(query, { signal })) {
    if (event.type === "log.synced") {
      const seq = event.seq ?? -1;
      requireOpenCode(event.aggregateID === sessionID && Number.isSafeInteger(seq) && seq >= (previous ?? -1) &&
        (!events.length || previous === seq));
      return { seq, events };
    }
    requireOpenCode(event.durable?.aggregateID === sessionID && event.data?.sessionID === sessionID &&
      inScope(turn, event) && Number.isSafeInteger(event.durable.seq) && event.durable.seq >= 0 &&
      (previous == null || event.durable.seq === previous + 1));
    previous = event.durable.seq;
    if (after != null) events.push(event);
  }
  throw new Error("Missing log watermark");
}

function revokeInteractions(turn) {
  // Losing the subscription or seeing the execution end revokes local
  // authority. Neither is a user request to cancel a server-side form.
  for (const pool of [turn.permissions, turn.forms]) {
    for (const entry of pool.values()) {
      if (entry.signal.aborted) continue;
      entry.controller.abort();
      if (!entry.sent) pool.delete(entry.key);
    }
  }
}

function suspend(turn) {
  if (turn.suspended || turn.ending) return;
  turn.suspended = true;
  turn.ide?.suspend();
  revokeInteractions(turn);
  delivery(turn, "reconciling");
}

function finishInteractions(turn) {
  if (turn.ending) return;
  turn.ending = true;
  if (turn.submitted) turn.ide?.end();
  revokeInteractions(turn);
}

async function snapshot(turn, client, sessionID, signal) {
  const owner = turn.sessions.get(sessionID);
  const query = { sessionID };
  for (let attempt = 0; attempt < 3; attempt++) {
    // Both installed versions can return only log.synced even with after.
    // Bracket the other projections with watermarks so a moving snapshot
    // cannot advance the cursor past an unseen write.
    const log = await readLog(turn, client, sessionID, owner.seq, signal);
    const [session, active, history, inbox, permissions, forms] = await Promise.all([
      client.session.get(query, { signal }),
      client.session.active({ signal }),
      readMessages(client, sessionID, signal),
      client.session.inbox.list(query, { signal }),
      client.permission.list(query, { signal }),
      client.session.form.list(query, { signal }),
    ]);
    await verifySession(session, turn.cwd, sessionID);
    requireOpenCode(session.projectID === turn.projectID && session.parentID === owner.parentID &&
      inbox.every(item => item.sessionID === sessionID && item.type !== "move"));
    if (sessionID === turn.sessionID) {
      requireOpenCode(matchesModel(session.model, turn) && session.agent === turn.agent);
    }
    const boundary = await readLog(turn, client, sessionID, log.seq, signal);
    if (boundary.seq === log.seq) {
      return { ...log, session, running: !!active[sessionID], history, inbox, permissions, forms };
    }
  }
  throw new Error("Unstable OpenCode snapshot");
}

function recoverMessage(turn, sessionID, message) {
  const publish = (type, data) => {
    const projected = projectEvent(turn, type, { sessionID, assistantMessageID: message.id, ...data });
    if (projected) turn.emit({ ...projected, turnId: turn.id });
  };
  if (message.type === "assistant") {
    const stepID = sessionID + ":" + message.id;
    const complete = message.time?.completed != null || !!message.finish || !!message.error;
    if (!turn.messages.has(stepID)) publish("session.step.started", { model: message.model });
    const ordinals = { text: 0, reasoning: 0 };
    for (const item of message.content) {
      if (item.type === "tool") {
        const id = stepID + ":" + item.id;
        if (turn.finishedTools.has(id)) continue;
        const { status, input, content, metadata } = item.state;
        if (!turn.tools.has(id)) publish("session.tool.input.started", { id: item.id, name: item.name });
        if (status !== "streaming" && !turn.tools.get(id)?.active) {
          publish("session.tool.called", { id: item.id, input, executed: item.executed });
        }
        if (status === "completed" || status === "error") {
          publish(status === "completed" ? "session.tool.success" : "session.tool.failed", {
            id: item.id, content, metadata,
          });
        }
      } else if (item.type === "text" || item.type === "reasoning") {
        const ordinal = ordinals[item.type]++;
        // A text part can finish while a tool is still running. History is
        // authoritative for that part even before the step has ended.
        publish("session." + item.type + ".ended", { ordinal, text: item.text });
      }
    }
    if (complete) publish(message.error ? "session.step.failed" : "session.step.ended", message);
  } else if (sessionID === turn.sessionID && message.type === "compaction" && message.status === "completed" &&
             !turn.compacted) {
    publish("session.compaction.ended", { assistantMessageID: undefined, ...message, text: message.summary });
  }
}

function reconcileHistory(turn, sessionID, state) {
  const root = sessionID === turn.sessionID;
  const { history, running, session, inbox } = state;
  let start = 0;
  if (root) {
    start = history.findIndex(message => message.id === turn.inboxID &&
      message.type === (turn.method === "compact" ? "compaction" : "user"));
    if (start < 0) {
      const pending = inbox.find(item => item.id === turn.inboxID);
      if (pending && !turn.delivered) {
        turn.enqueued = true;
        delivery(turn, "queued");
        return;
      }
      throw new Error("OpenCode delivery not proven");
    }
    turn.started = true;
    markDelivered(turn);
  }
  for (const message of history.slice(start)) {
    if (message.type === "idle") {
      if (!root) return retireChild(turn, sessionID);
      requireOpenCode(!running && (!session.outcome || session.outcome === message.outcome));
      if (message.outcome === "interrupted") return "interrupted";
      requireOpenCode(message.outcome === "succeeded" && (turn.method !== "compact" || turn.compacted));
      return "completed";
    }
    if (root && message.type === "user") {
      requireOpenCode(message.id === turn.inboxID || turn.steered.has(message.id));
      settleSteer(turn, message.id, true);
    }
    recoverMessage(turn, sessionID, message);
  }
  requireOpenCode(running);
}

function pendingIdeCalls(turn, state) {
  if (!turn.ide || !state.running || !turn.delivered || !state.session || state.session.id !== turn.sessionID) return [];
  const start = state.history.findIndex(item => item.id === turn.inboxID && item.type === "user");
  if (start < 0) return [];
  const candidates = [];
  for (const message of state.history.slice(start + 1)) {
    if (message.type === "idle") return [];
    if (message.type !== "assistant" || message.time?.completed || message.finish || message.error) continue;
    for (const item of message.content) {
      const code = (turn.ide.codeName && item.name === turn.ide.codeName) || (turn.ide.resourceName && item.name === turn.ide.resourceName);
      if (item.type !== "tool" || (!code && item.name !== turn.ide.name) || item.state.status !== "running") continue;
      const key = turn.sessionID + ":" + message.id + ":" + item.id;
      const input = item.state.input;
      const call = activeCall(turn, turn.sessionID, { id: item.id, messageID: message.id });
      if (turn.observedCalls.has(key) || item.executed === true || !input || typeof input !== "object" ||
          Array.isArray(input) || call?.name !== item.name || (code ? item.executed !== false : Object.keys(input).length)) return [];
      candidates.push({ name: item.name, id: item.id, assistantMessageID: message.id, input,
        ...(code ? { agent: message.agent } : {}) });
    }
  }
  if (candidates.length !== 1) return [];
  const [candidate] = candidates;
  turn.observedCalls.add(turn.sessionID + ":" + candidate.assistantMessageID + ":" + candidate.id);
  return candidates;
}

async function reconcile(turn, client, signal, gap) {
  await verifyIdentity(turn, client, signal);
  const pending = [];
  let rootSnapshot;
  let result;
  for (const [sessionID, owner] of turn.sessions) {
    const state = await snapshot(turn, client, sessionID, signal);
    if (gap?.aggregateID === sessionID) requireOpenCode(state.seq >= gap.seq);
    if (sessionID === turn.sessionID) rootSnapshot = state;
    signal.throwIfAborted();
    let terminal;
    for (const event of state.events) {
      terminal = await consume(turn, event, client, true);
      if (terminal || !turn.sessions.has(sessionID)) break;
    }
    if (!turn.sessions.has(sessionID)) continue;
    if (terminal === "gap" || !state.events.length) {
      terminal = reconcileHistory(turn, sessionID, state);
    }
    if (terminal) {
      requireOpenCode(!state.running && (!state.session.outcome ||
        state.session.outcome === (terminal === "completed" ? "succeeded" : "interrupted")));
    }
    owner.seq = state.seq;
    if (sessionID === turn.sessionID) {
      result = terminal;
      const children = await listChildren(client, sessionID, signal);
      for (const child of children) await admitChild(turn, child, client);
    }
    if (!state.running) continue;
    for (const request of state.permissions) {
      if (request.sessionID !== sessionID || (request.source && !activeCall(turn, sessionID, request.source))) continue;
      const detail = await client.permission.get({ sessionID, requestID: request.id }, { signal });
      if (isDeepStrictEqual(detail, request)) pending.push(["permission.asked", detail]);
    }
    for (const form of state.forms) {
      if (form.sessionID !== sessionID || (form.metadata?.tool && !activeCall(turn, sessionID, form.metadata.tool))) continue;
      pending.push(["form.created", { form }]);
    }
  }
  await verifyIdentity(turn, client, signal);
  if (result) return result;
  requireOpenCode(turn.enqueued);
  turn.suspended = false;
  delivery(turn, turn.delivered ? "delivered" : "queued");
  if (!turn.stopping) {
    turn.ide?.begin({ id: turn.id, signal: turn.signal, agent: turn.agent, calls: pendingIdeCalls(turn, rootSnapshot) });
    if (turn.started) for (const [type, data] of pending) respond(turn, client, type, data);
  }
}

async function submit(turn, client, input, signal) {
  const { sessionID, id } = turn;
  const [baseline, children] = await Promise.all([
    readLog(turn, client, sessionID, undefined, signal),
    listChildren(client, sessionID, signal),
  ]);
  turn.sessions.get(sessionID).seq = baseline.seq;
  turn.older = new Set(children.map(child => child.id));
  const actual = await checkDestination(client, turn, signal);
  requireOpenCode(matchesModel(actual.model, turn) && actual.agent === turn.agent);
  await verifyIdentity(turn, client, signal);
  if (turn.stopping) return "interrupted";
  turn.ide?.begin({ id, signal: turn.signal, agent: turn.agent });
  const operation = input.method === "command" ? { sessionID, ...input.body } : { sessionID, id, ...input.body };
  turn.inboxID = operation.id;
  turn.submitted = true;
  turn.onSubmitted?.(id);
  delivery(turn, "submitted");
  try {
    const ack = await client.session[input.method](operation, { signal });
    if (input.method !== "command") requireOpenCode(ack.sessionID === sessionID && ack.id === id);
    turn.accepted.resolve(true);
  } catch (error) {
    if (accessRefused(error)) throw error;
    // A transport failure may follow admission. Only the read side can retry.
    return "gap";
  }
}

async function observeStream(turn, client, input) {
  const connection = new AbortController();
  const signal = AbortSignal.any([turn.signal, connection.signal]);
  const watchdog = setTimeout(() => connection.abort(), 45000);
  const ready = setTimeout(() => connection.abort(), 12000);
  turn.connection = connection;
  let events;
  function leave(outcome) {
    if (outcome !== "gap") finishInteractions(turn);
    return outcome;
  }
  try {
    events = client.event.subscribe({ signal, onActivity: () => watchdog.refresh() })[Symbol.asyncIterator]();
    let connected = false;
    for (;;) {
      let next;
      try {
        next = await events.next();
      } catch (error) {
        if (accessRefused(error)) throw error;
        return "gap";
      }
      if (next.done || signal.aborted) return "gap";
      const event = next.value;
      if (!connected) {
        if (event?.type !== "server.connected") return "gap";
        connected = true;
        clearTimeout(ready);
        if (turn.submitted) {
          const outcome = await reconcile(turn, client, signal);
          turn.accepted.resolve(true);
          if (outcome) return leave(outcome);
        } else {
          const outcome = await submit(turn, client, input, signal);
          if (outcome) return leave(outcome);
        }
        if (!turn.delivered) turn.startTimeout = setTimeout(() => connection.abort(), 30000);
        continue;
      }
      if (typeof event?.type !== "string" || !event.data ||
          ["server.connected", "server.overflow", "event.overflow", "stream.overflow"].includes(event.type)) return "gap";
      const outcome = await consume(turn, event, client);
      if (outcome === "gap" && event.durable) {
        // Title accounting advances the durable cursor without a public
        // event. Keep this subscription buffering while we check the gap.
        suspend(turn);
        const recovered = await reconcile(turn, client, signal, event.durable);
        if (recovered) return leave(recovered);
      } else if (outcome) return leave(outcome);
    }
  } catch (error) {
    if (accessRefused(error)) invalidateIdentity(turn);
    if (turn.suspended && !turn.identityChanged && !turn.signal.aborted &&
        (error?.reason === "Transport" || error?._tag === "ServiceUnavailableError")) return "gap";
    throw error;
  } finally {
    // Iterator cleanup may wait on the transport. Stop approvals and IDE
    // access synchronously, including on a rejected read or duplicate handshake.
    if (turn.submitted && !turn.ending) suspend(turn);
    clearTimeout(turn.startTimeout);
    clearTimeout(ready);
    clearTimeout(watchdog);
    try {
      await events?.return?.();
    } finally {
      connection.abort();
    }
  }
}

async function stream(turn, client, input) {
  try {
    for (let attempt = 0; attempt < 4; attempt++) {
      if (attempt) await delay(50 * 2 ** (attempt - 1), null, { signal: turn.signal });
      const outcome = await observeStream(turn, client, input);
      turn.signal.throwIfAborted();
      if (outcome !== "gap") return outcome;
    }
    throw new Error("OpenCode reconciliation failed");
  } catch (error) {
    if (turn.submitted) {
      suspend(turn);
      delivery(turn, "unconfirmed");
    }
    throw error;
  } finally {
    finishInteractions(turn);
    await Promise.all([retractSteer(turn, client), ...turn.cancellations]);
    requireOpenCode(!turn.withdrawFailed);
  }
}

function driverForSession(server, options, session, initial, history, ide) {
  const { client, signal, version } = server;
  const { emit, approve, ask, cwd, disconnected, onSubmitted } = options;
  if (disconnected) signal.addEventListener("abort", disconnected, { once: true });
  const sessionID = session.id;
  const location = { directory: cwd };
  let current, closing;
  let selected = session;
  async function shutdown() {
    if (disconnected && server.owned === false) signal.removeEventListener("abort", disconnected);
    current?.abort.abort();
    try {
      await ide?.close();
    } finally {
      if (server.owned !== false) await server.close();
    }
  }
  const close = () => closing ??= shutdown();
  const driver = {
    sessionId: sessionID, version, history, close, deferStart: true, ...initial.info,
    async prompt(input) {
      requireOpenCode(!current && !signal.aborted && !closing);
      const abort = new AbortController();
      const turn = {
        sessionID, cwd, projectID: session.projectID, parentID: session.parentID, id: "msg_luma_" + randomUUID(),
        emit, approve, ask, onSubmitted, ide, abort, identities: initial.identities,
        signal: AbortSignal.any([abort.signal, signal]), accepted: Promise.withResolvers(),
        sessions: new Map([[sessionID, { parentID: session.parentID }]]), permissions: new Map(), forms: new Map(),
        cancellations: [], messages: new Map(), parts: new Map(), tools: new Map(), recent: new Set(),
        accounted: new Set(), finishedTools: new Set(), steered: new Set(), observedCalls: new Set(),
      };
      current = turn;
      try {
        const actual = await checkDestination(client, turn, turn.signal);
        const { info, actions, limits } = await inventory(server, location, actual, ide, ask, turn.signal);
        const choice = info.models.find(item => item.id === (input.model || modelId(selected.model) || driver.model));
        const agent = input.agent ?? selected.agent;
        const variant = input.variant === undefined && modelId(selected.model) === choice?.id
          ? selectedVariant(selected.model, choice) : input.variant ?? undefined;
        requireOpenCode(!input.fast && input.effort == null && choice &&
          (variant == null || choice.variants.includes(variant)) && (!agent || info.openCode.agents.some(item => item.id === agent)));
        const request = promptBody(input.content, choice, actions);
        const previous = promptBody(input.content, choice, initial.actions);
        requireOpenCode(isDeepStrictEqual(request, previous));
        const model = {
          id: choice.id.slice(choice.providerID.length + 1), providerID: choice.providerID,
          ...(variant == null ? {} : { variant }),
        };
        Object.assign(turn, { choice, actions, limits, agent, model, method: request.method });
        await verifyIdentity(turn, client, turn.signal);
        configuration(turn, "requested", turn);
        if (agent && actual.agent !== agent) {
          await client.session.switchAgent({ sessionID, agent }, { signal: turn.signal });
        }
        if (!matchesModel(actual.model, turn) || actual.agent !== agent) {
          await client.session.switchModel({ sessionID, model }, { signal: turn.signal });
        }
        selected = await checkDestination(client, turn, turn.signal);
        if (!matchesModel(selected.model, turn) || selected.agent !== agent) {
          turn.confirmation = !selected.model || (agent && !selected.agent) ? "unconfirmed" : "redirected";
          throw new Error("OpenCode configuration changed");
        }
        const allowance = await allowances(server, location, model.providerID, turn.signal);
        turn.signal.throwIfAborted();
        Object.assign(info.openCode, allowance, { agent: agent ?? null, variant: variant ?? null, confirmed: true });
        info.model = choice.id;
        initial.actions = actions;
        Object.assign(driver, info);
        emit({ type: "catalog", ...info, turnId: turn.id });
        configuration(turn, "confirmed", selected);
        const outcome = await stream(turn, client, request);
        if (current === turn && !turn.signal.aborted && !turn.stopping && allowance.limitScope === "workspace") {
          const refreshed = await allowances(server, location, model.providerID, turn.signal);
          if (current === turn && !turn.signal.aborted) {
            Object.assign(driver.openCode, refreshed);
            emit({ type: "accounting", ...refreshed, turnId: turn.id });
          }
        }
        return outcome;
      } catch {
        if (!turn.submitted) {
          if (turn.identityChanged) {
            configuration(turn, "unconfirmed");
            await close();
            throw new Error("OpenCode sign-in changed before submission");
          }
          if (turn.stopping && !signal.aborted) return "interrupted";
          try {
            selected = await checkDestination(client, turn, turn.signal);
            configuration(turn, turn.confirmation ?? "rejected", selected);
          } catch {
            configuration(turn, "unconfirmed");
            await close();
          }
        } else {
          await close();
        }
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
      const input = promptBody(content, turn.choice, turn.actions);
      requireOpenCode(input.method === "prompt");
      return steer(turn, client, input.body);
    },
    async interrupt() {
      const turn = current;
      if (!turn || turn.stopping || turn.ending) return;
      turn.stopping = true;
      turn.ide?.suspend();
      withdraw(turn);
      if (!turn.submitted) return turn.abort.abort();
      if (!(await turn.accepted.promise) || current !== turn || turn.ending) return;
      turn.stopTimeout = setTimeout(() => turn.abort.abort(), 10000);
      try {
        const cancellations = [retractSteer(turn, client)];
        if (!turn.delivered && turn.inboxID) {
          cancellations.push(client.session.inbox.cancel({ sessionID, inboxID: turn.inboxID }));
        }
        cancellations.push(client.session.interrupt({ sessionID, resume: false }));
        await Promise.all(cancellations);
      } catch {
        turn.abort.abort();
        throw new Error("OpenCode interrupt failed");
      }
    },
  };
  return driver;
}

export async function openCodeSession(options, server) {
  const { cwd, sessionId, fork } = options;
  const { client, signal } = server;
  let ide;
  try {
    const location = { directory: cwd };
    requireOpenCode(sessionId == null ? !fork : validId(sessionId));
    let session = sessionId == null ? await client.session.create({ location })
      : await client.session.get({ sessionID: sessionId });
    await verifySession(session, cwd, sessionId);
    const destination = await client.location.get({ location }, { signal });
    requireOpenCode(destination.directory === cwd && destination.project.id === session.projectID);
    if (fork) {
      const branch = await client.session.fork({ sessionID: sessionId });
      await verifySession(branch, cwd);
      requireOpenCode(branch.id !== sessionId && branch.fork?.sessionID === sessionId &&
        branch.projectID === session.projectID);
      session = branch;
    }
    requireOpenCode(!(await client.session.active())[session.id]);
    if (server.owned !== false) ide = await options.connectIde?.({ server, session });
    const initial = await inventory(server, location, session, ide, options.ask, signal);
    const providerID = initial.info.models.find(item => item.id === initial.info.model)?.providerID;
    initial.identities = new Map([[providerID, await publicIdentity(client, location, providerID, signal)]]);
    Object.assign(initial.info.openCode, await allowances(server, location, providerID, signal));
    const history = [];
    if (sessionId != null) {
      for (const message of await readMessages(client, session.id, signal)) {
        for (const event of replay(message, initial.limits, session.id)) history.push(event);
      }
    }
    signal.throwIfAborted();
    return driverForSession(server, options, session, initial, history, ide);
  } catch {
    try {
      await ide?.close();
    } finally {
      if (server.owned !== false) await server.close();
    }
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
    if (server.owned !== false) await server.close();
  }
}

export async function createDriver(options) {
  return openCodeSession(options, await startServer(options));
}
