import { createServer as createIdeServer } from "node:net";
import { randomBytes as ideNonce } from "node:crypto";
import { realpath as ideRealpath } from "node:fs/promises";
import { once as ideOnce } from "node:events";
import { setTimeout as waitForIdeStatus } from "node:timers/promises";
import { isDeepStrictEqual as sameIdeArguments } from "node:util";

// OpenCode starts this stdio endpoint itself. Only the per-process transport
// secret goes through the environment, never a credential in the command line.
const openCodeRelay = `
import { connect } from "node:net";
const socket = connect(Number(process.env.LUMA_IDE_PORT), "127.0.0.1");
socket.once("connect", () => {
  socket.write(process.env.LUMA_IDE_LEASE + "\\n");
  delete process.env.LUMA_IDE_LEASE;
  process.stdin.pipe(socket).pipe(process.stdout);
});
process.stdin.on("end", () => socket.destroy());
socket.once("error", () => process.exit(1));
socket.once("close", () => process.exit(0));
`;

const ideOverview = "luma_project_overview_v1";
const ideCode = "luma_code_v1";
const ideResources = "luma_resources_v1";
function validIdeArguments(tool, input) {
  if (!input || typeof input !== "object" || Array.isArray(input)) return false;
  if (tool === ideOverview) return !Object.keys(input).length;
  return (tool === ideCode || tool === ideResources) && typeof input.action === "string" && input.action.trim().length > 0
    && Object.entries(input).every(([key, value]) =>
      ["action", "reference", "value"].includes(key) && typeof value === "string");
}

export async function connectOpenCodeIde({ server, session }, { definition, codeTool, resourceTool, request }) {
  if (server.owned === false) return;
  const { client, signal } = server;
  const sessionID = session.id;
  const projectID = session.projectID;
  if (definition?.name !== ideOverview || typeof request !== "function" ||
      !client.experimental?.mcp?.add || !client.mcp?.list || !projectID || !sessionID) return;
  const directory = await ideRealpath(session.location.directory);
  const location = { directory };
  const label = "luma" + ideNonce(7).toString("hex");
  const name = label + "_" + ideOverview;
  const codeName = codeTool?.name === ideCode && session.parentID == null ? label + "_" + ideCode : undefined;
  const resourceName = resourceTool?.name === ideResources && session.parentID == null ? label + "_" + ideResources : undefined;
  const privateTools = new Map();
  if (codeName) privateTools.set(codeName, codeTool);
  if (resourceName) privateTools.set(resourceName, resourceTool);
  const lease = ideNonce(32).toString("hex");
  const listener = createIdeServer();
  const ready = Promise.withResolvers();
  const pending = new Map();
  const used = new Set();
  let channel, generation, turn, closed = false, registered = false;
  const candidates = new Set();

  function suspend() {
    generation?.abort.abort();
    generation = undefined;
    // A request that has reached the IDE is tied to this exact generation.
    // An unbound request may wait for proof from the same turn's fresh snapshot.
  }
  function end() {
    suspend();
    turn = undefined;
    for (const controller of pending.values()) controller.abort();
    pending.clear();
  }
  function stopTransport() {
    closed = true;
    end();
    ready.resolve(false);
    for (const connection of candidates) connection.destroy();
    channel?.destroy();
    if (listener.listening) listener.close();
  }
  function begin({ id, signal: lifetime, calls = [], agent }) {
    if (turn?.id === id && turn?.lifetime === lifetime) suspend();
    else {
      end();
      turn = { id, lifetime, claimed: new Set() };
    }
    if (closed || signal.aborted || lifetime.aborted) return;
    const abort = new AbortController();
    generation = { id, agent, abort, signal: AbortSignal.any([signal, lifetime, abort.signal]), calls: new Map() };
    for (const call of calls) {
      const data = { ...call, sessionID };
      // Only the still-running, unobserved tool from this turn's verified snapshot can
      // complete a pending MCP request when OpenCode renames the session on first use.
      if (privateTools.has(call.name)) observe({ type: "session.step.started", data });
      else if (call.name !== name) continue;
      observe({ type: "session.tool.input.started", data });
      observe({ type: "session.tool.called", data: { ...data, executed: false } });
    }
  }
  function observe({ type, data }) {
    const owner = generation;
    if (!owner || owner.signal.aborted || !data) return;
    if (type === "credential.switched" || type === "credential.updated" || type === "session.moved") {
      stopTransport();
      return;
    }
    // MCP metadata carries the server's session, not the provider's tool ID.
    // Reject ambiguous same-name calls instead of assigning them by arrival order.
    if (data.sessionID !== sessionID || !data.assistantMessageID) return;
    if (type === "session.step.started") {
      if ([...owner.calls.values()].some(call => call.tool !== ideOverview)) return end();
      owner.writableMessage = owner.agent === "build" && data.agent === "build" ? data.assistantMessageID : undefined;
      return;
    }
    if (type === "session.step.ended" || type === "session.step.failed") {
      if (owner.writableMessage === data.assistantMessageID) owner.writableMessage = undefined;
      for (const [key, call] of owner.calls) {
        if (call.message !== data.assistantMessageID) continue;
        call.abort.abort();
        owner.calls.delete(key);
      }
      return;
    }
    if (!data.id) return;
    const key = sessionID + ":" + data.assistantMessageID + ":" + data.id;
    if (type === "session.tool.input.started") {
      if (owner.calls.has(key)) return end();
      const tool = data.name === name ? ideOverview : privateTools.get(data.name)?.name;
      if (!tool) return;
      if (owner.calls.size >= 64 || turn.claimed.has(key)) return end();
      owner.calls.set(key, { key, tool, message: data.assistantMessageID, active: false, used: false, abort: new AbortController() });
    }
    const call = owner.calls.get(key);
    if (!call) return;
    if (type === "session.tool.called") {
      if (call.active || data.executed !== false || !validIdeArguments(call.tool, data.input)) return end();
      call.input = { ...data.input };
      call.active = true;
      if (owner.calls.size !== 1) return end();
    } else if (type === "session.tool.success" || type === "session.tool.failed") {
      call.abort.abort();
      owner.calls.delete(key);
    }
  }

  async function current(owner, call, signal) {
    if (signal.aborted || generation !== owner || owner.calls.size !== 1 || !call.active) return false;
    const [latest, inbox, active] = await Promise.all([
      client.session.get({ sessionID }, { signal }),
      client.session.inbox.list({ sessionID }, { signal }),
      client.session.active({ signal }),
    ]);
    return latest.id === sessionID && latest.projectID === projectID && !latest.revert &&
      (call.tool === ideOverview || (latest.parentID == null && latest.agent === owner.agent)) &&
      await ideRealpath(latest.location.directory) === directory && Boolean(active[sessionID]) &&
      !inbox.some(item => item.type === "move") && owner.calls.get(call.key) === call &&
      owner.calls.size === 1 && generation === owner && !signal.aborted;
  }

  async function execute(id, params) {
    const isCode = typeof params?.name === "string" && privateTools.get(label + "_" + params.name)?.name === params.name;
    const denied = { isError: true, content: [{ type: "text", text: isCode ? "IDE operation denied" : "IDE read denied" }] };
    const input = turn;
    if (!input || input.lifetime.aborted || (params?.name !== ideOverview && !isCode) ||
        params._meta?.["ai.opencode/sessionID"] !== sessionID || !validIdeArguments(params.name, params.arguments) ||
        used.has(id) || used.size >= 4096 || pending.size) return denied;
    used.add(id);
    const controller = new AbortController();
    pending.set(id, controller);
    try {
      const waiting = AbortSignal.any([signal, input.lifetime, controller.signal, AbortSignal.timeout(5000)]);
      // The MCP invocation and session.tool.called arrive on different sockets.
      while (!waiting.aborted && input === turn && (!generation || ![...generation.calls.values()].some(call => call.active))) {
        await new Promise(resolve => setTimeout(resolve, 10));
      }
      const owner = generation;
      if (waiting.aborted || input !== turn || !owner || owner.calls.size !== 1) return denied;
      const call = owner.calls.values().next().value;
      if (call.used || !call.active) return denied;
      call.used = true;
      input.claimed.add(call.key);
      if (call.tool !== params.name || !sameIdeArguments(call.input, params.arguments)) return denied;
      const receipt = AbortSignal.any([owner.signal, controller.signal, call.abort.signal, AbortSignal.timeout(90000)]);
      if (!await current(owner, call, receipt)) return denied;
      const reply = await request({
        tool: call.tool, arguments: call.input, callId: call.key,
        ...(isCode ? { codeEdits: owner.writableMessage === call.message } : {}),
      }, receipt);
      if (!await current(owner, call, receipt)) return denied;
      if (reply?.success !== true) {
        if (isCode && typeof reply?.errorMessage === "string") denied.content[0].text = reply.errorMessage;
        return denied;
      }
      const result = reply.structuredContent;
      if (result?.version !== 1) return denied;
      if (isCode ? result.action !== call.input.action || !result.reference || !Array.isArray(result.locations)
        : !Number.isSafeInteger(result.indexedFiles) || result.indexedFiles < 0) return denied;
      const output = isCode ? result : { version: 1, indexedFiles: result.indexedFiles };
      return { structuredContent: output, content: [{ type: "text", text: JSON.stringify(output) }] };
    } catch {
      return denied;
    } finally {
      pending.delete(id);
    }
  }

  async function reply({ jsonrpc, id, method, params }) {
    if (jsonrpc !== "2.0") return stopTransport();
    if (method === "notifications/cancelled") {
      pending.get(params?.requestId)?.abort();
      return;
    }
    if (!Number.isSafeInteger(id) && !(typeof id === "string" && id.length <= 256)) return;
    const response = { jsonrpc, id };
    if (method === "initialize") {
      response.result = { protocolVersion: "2025-11-25", capabilities: { tools: {} }, serverInfo: { name: label, version: "1" } };
    } else if (method === "tools/list") {
      const definitions = [definition, ...privateTools.values()];
      response.result = { tools: definitions.map(({ name, description, inputSchema, outputSchema }) => ({
        name, description, inputSchema, outputSchema,
        annotations: { readOnlyHint: name === ideOverview, destructiveHint: name !== ideOverview, openWorldHint: name !== ideOverview },
      })) };
      ready.resolve(true);
    } else if (method === "tools/call") response.result = await execute(id, params);
    else if (method === "ping") response.result = {};
    else response.error = { code: -32601, message: "Unsupported MCP method" };
    if (!closed && channel?.writable && !channel.write(JSON.stringify(response) + "\n")) stopTransport();
  }
  listener.on("connection", socket => {
    if (closed || channel || candidates.size >= 4) return socket.destroy();
    candidates.add(socket);
    socket.setTimeout(3000, () => socket.destroy());
    socket.once("error", () => socket.destroy());
    socket.once("close", () => {
      candidates.delete(socket);
      if (channel === socket) stopTransport();
    });
    let input = "";
    socket.setEncoding("utf8").on("data", text => {
      input += text;
      if (input.length > 65536) return socket.destroy();
      for (let index; (index = input.indexOf("\n")) !== -1;) {
        const line = input.slice(0, index);
        input = input.slice(index + 1);
        if (closed) return socket.destroy();
        if (channel !== socket) {
          if (closed || channel || line !== lease) return socket.destroy();
          channel = socket;
          socket.setTimeout(0);
          listener.close();
          continue;
        }
        try { reply(JSON.parse(line)).catch(stopTransport); }
        catch { stopTransport(); }
      }
    });
  });
  async function close() {
    stopTransport();
    signal.removeEventListener("abort", stopTransport);
    if (!registered || signal.aborted) return;
    registered = false;
    try {
      await client.experimental.mcp.remove({ location, server: label }, { signal: AbortSignal.timeout(1500) });
    } catch {
      // This registration only lives inside our owned process, which is
      // terminated even if the server cannot acknowledge deregistration.
    }
  }
  if (signal.aborted) return;
  signal.addEventListener("abort", stopTransport, { once: true });
  try {
    const list = async (requestSignal = signal) => {
      const result = await client.mcp.list({ location }, { signal: requestSignal });
      if (await ideRealpath(result.location.directory) !== directory) throw new Error("Wrong MCP location");
      return result.data;
    };
    if ((await list()).some(item => item.name === label)) throw new Error("Name conflict");
    listener.listen(0, "127.0.0.1");
    await ideOnce(listener, "listening", { signal });
    const config = {
      type: "local", command: [process.execPath, "--input-type=module", "-e", openCodeRelay],
      environment: { LUMA_IDE_PORT: String(listener.address().port), LUMA_IDE_LEASE: lease },
      timeout: { execution: 95000 }, pool: false, protocol: "legacy", codemode: false,
    };
    await client.experimental.mcp.add({ location, server: label, config }, { signal });
    registered = true;
    const deadline = new AbortController();
    const connecting = AbortSignal.any([signal, deadline.signal]);
    const timeout = setTimeout(() => {
      ready.resolve(false);
      deadline.abort();
    }, 6000);
    try {
      if (!await ready.promise) throw new Error("MCP did not connect");
      // OpenCode may publish the connected status after reading our tools/list
      // response. Only repeat the status read for this exact pending instance.
      for (let delay = 25; ; delay = Math.min(delay * 2, 400)) {
        connecting.throwIfAborted();
        const entry = (await list(connecting)).find(item => item.name === label);
        connecting.throwIfAborted();
        if (closed) throw new Error("MCP transport closed");
        if (entry?.status?.status === "connected") break;
        if (entry?.status?.status !== "pending") throw new Error("MCP did not connect");
        await waitForIdeStatus(delay, undefined, { signal: connecting });
      }
    } finally { clearTimeout(timeout); }
    return { name, codeName, resourceName, begin, observe, suspend, end, close };
  } catch {
    await close();
    return undefined;
  }
}
