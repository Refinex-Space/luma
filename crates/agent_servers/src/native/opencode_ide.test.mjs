import assert from "node:assert/strict";
import { once } from "node:events";
import { realpath } from "node:fs/promises";
import { connect } from "node:net";
import { createInterface } from "node:readline";
import test from "node:test";
import { connectOpenCodeIde } from "./opencode_ide.mjs";

const definition = { name: "luma_project_overview_v1", description: "Index count",
  inputSchema: { type: "object", properties: {}, additionalProperties: false } };
const allowed = { success: true, structuredContent: { version: 1, indexedFiles: 3, ignored: "private" } };

async function fixture(context, read = () => allowed) {
  const directory = await realpath(process.cwd());
  const session = { id: "ses_test", projectID: "project", location: { directory } };
  const lifetime = new AbortController();
  const requests = [], removed = [];
  let socket, messages, registered;
  const client = {
    experimental: { mcp: {
      async add({ server, location, config }) {
        assert.equal(location.directory, directory);
        assert.notEqual(server, "user-owned");
        assert.equal(config.pool, false);
        registered = server;
        const { LUMA_IDE_PORT, LUMA_IDE_LEASE } = config.environment;
        socket = connect(Number(LUMA_IDE_PORT), "127.0.0.1");
        messages = createInterface({ input: socket })[Symbol.asyncIterator]();
        await once(socket, "connect");
        socket.write(LUMA_IDE_LEASE + "\n");
        const result = await send(1, "tools/list");
        assert.equal(result.tools[0].name, definition.name);
        assert.equal(requests.length, 0);
      },
      async remove({ server }) {
        assert.equal(server, registered);
        removed.push(server);
      },
    } },
    mcp: { async list({ location }) {
      return { location, data: [{ name: "user-owned" },
        ...(registered ? [{ name: registered, status: { status: "connected" } }] : [])] };
    } },
    session: {
      get: async () => session,
      active: async () => ({ [session.id]: {} }),
      inbox: { list: async () => [] },
    },
  };
  function write(id, method, params) {
    socket.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
  }
  async function send(id, method, params) {
    write(id, method, params);
    const { value } = await messages.next();
    const response = JSON.parse(value);
    assert.equal(response.id, id);
    return response.result;
  }
  const bridge = await connectOpenCodeIde({ server: { client, signal: lifetime.signal }, session }, {
    definition, request(request, signal) { requests.push({ request, signal }); return read(request, signal); },
  });
  assert.ok(bridge);
  context.after(async () => { await bridge.close(); socket.destroy(); });
  const begin = () => bridge.begin({ id: "msg_owner", signal: lifetime.signal });
  function observe(id, sessionID = session.id) {
    const data = { id, sessionID, assistantMessageID: "msg_assistant" };
    bridge.observe({ type: "session.tool.input.started", data: { ...data, name: bridge.name } });
    bridge.observe({ type: "session.tool.called", data: { ...data, input: {}, executed: false } });
  }
  function call(id, sessionID = session.id, args = {}) {
    return send(id, "tools/call", { name: definition.name, arguments: args, _meta: { "ai.opencode/sessionID": sessionID } });
  }
  return { client, session, begin, observe, call, bridge, requests, removed, lifetime, write };
}

test("isolated OpenCode MCP checks session metadata, empty arguments and the current call once", async context => {
  const first = await fixture(context);
  const second = await fixture(context);
  assert.notEqual(first.bridge.name, second.bridge.name);
  assert.equal((await first.call(2)).isError, true);
  first.begin();
  first.observe("call");
  assert.equal((await first.call(3, "ses_child")).isError, true);
  assert.equal((await first.call(4, "ses_test", { sessionID: "ses_test" })).isError, true);
  const response = await first.call(5);
  assert.deepEqual(response.structuredContent, { version: 1, indexedFiles: 3 });
  assert(!JSON.stringify(response).includes("private"));
  assert.equal((await first.call(5)).isError, true);
  assert.equal((await first.call(6)).isError, true);
  assert.equal(first.requests.length, 1);
  assert.equal(first.requests[0].request.callId, "ses_test:msg_assistant:call");
  assert.equal(second.requests.length, 0);
  await first.bridge.close();
  await first.bridge.close();
  assert.equal(first.removed.length, 1);
  assert.equal(second.removed.length, 0);
});

test("a different project, a move or overlapping IDE calls never issue an approval", async context => {
  const state = await fixture(context);
  state.begin();
  state.observe("one");
  state.client.session.get = async () => ({ ...state.session, projectID: "other" });
  assert.equal((await state.call(2)).isError, true);
  state.client.session.get = async () => state.session;
  state.begin();
  state.observe("two");
  state.client.session.inbox.list = async () => [{ type: "move" }];
  assert.equal((await state.call(3)).isError, true);
  state.client.session.inbox.list = async () => [];
  state.begin();
  state.observe("three");
  state.observe("four");
  assert.equal((await state.call(4)).isError, true);
  assert.equal(state.requests.length, 0);
});

test("a delayed approval cannot cross suspension or MCP withdrawal", async context => {
  for (const action of ["suspend", "cancel", "end"]) {
    const result = Promise.withResolvers();
    const started = Promise.withResolvers();
    const state = await fixture(context, (_, signal) => { started.resolve(signal); return result.promise; });
    state.begin();
    state.observe("call");
    const reply = state.call(2);
    const signal = await started.promise;
    if (action === "cancel") state.write(undefined, "notifications/cancelled", { requestId: 2 });
    else state.bridge[action]();
    if (!signal.aborted) await once(signal, "abort");
    state.begin();
    result.resolve(allowed);
    assert.equal((await reply).isError, true);
  }
});

test("the end of the owning step withdraws an IDE request even without a tool result", async context => {
  const entered = Promise.withResolvers();
  const late = Promise.withResolvers();
  const state = await fixture(context, (_, signal) => { entered.resolve(signal); return late.promise; });
  state.begin();
  state.observe("one");
  const reply = state.call(4);
  const signal = await entered.promise;
  const finish = (assistantMessageID) => state.bridge.observe({
    type: "session.step.ended", data: { sessionID: state.session.id, assistantMessageID },
  });
  finish("unrelated");
  assert.equal(signal.aborted, false);
  finish("msg_assistant");
  const withdrawn = signal.aborted;
  late.resolve(allowed);
  assert.equal(withdrawn, true);
  assert.equal((await reply).isError, true);
});

test("restoring an unobserved call requires the exact turn, no previous ticket and matching session", async context => {
  const state = await fixture(context);
  state.begin();
  state.bridge.suspend();
  const request = state.call(2);
  const resume = () => state.bridge.begin({ id: "msg_owner", signal: state.lifetime.signal,
    calls: [{ name: state.bridge.name, id: "one", assistantMessageID: "msg_live", input: {} }] });
  resume();
  assert.equal((await request).structuredContent.indexedFiles, 3);
  assert.equal(state.requests[0].request.callId, "ses_test:msg_live:one");
  state.bridge.suspend();
  resume();
  assert.equal((await state.call(3)).isError, true);
  assert.equal(state.requests.length, 1);
});
