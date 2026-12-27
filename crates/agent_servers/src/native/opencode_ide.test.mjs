import assert from "node:assert/strict";
import { once } from "node:events";
import { realpath } from "node:fs/promises";
import { connect } from "node:net";
import { createInterface } from "node:readline";
import test from "node:test";
import { connectOpenCodeIde } from "./opencode_ide.mjs";

const definition = { name: "luma_project_overview_v1", description: "Index count",
  inputSchema: { type: "object", properties: {}, additionalProperties: false } };
const codeTool = { name: "luma_code_v1", description: "Work with the shared selection.",
  inputSchema: { type: "object", properties: {
    action: { type: "string" }, reference: { type: "string" }, value: { type: "string" },
  }, additionalProperties: false, required: ["action"] } };
const allowed = { success: true, structuredContent: { version: 1, indexedFiles: 3, ignored: "private" } };

async function fixture(context, read = () => allowed, registration) {
  const directory = await realpath(process.cwd());
  const session = { id: "ses_test", projectID: "project", location: { directory } };
  const lifetime = new AbortController();
  const requests = [], removed = [];
  let socket, messages, registered, tools;
  const client = {
    experimental: { mcp: {
      async add({ server, location, config }) {
        assert.equal(location.directory, directory);
        assert.notEqual(server, "user-owned");
        assert.equal(config.pool, false);
        assert.equal(registered, undefined, "register only once");
        registered = server;
        const { LUMA_IDE_PORT, LUMA_IDE_LEASE } = config.environment;
        socket = connect(Number(LUMA_IDE_PORT), "127.0.0.1");
        messages = createInterface({ input: socket })[Symbol.asyncIterator]();
        await once(socket, "connect");
        socket.write(LUMA_IDE_LEASE + "\n");
        const result = await send(1, "tools/list");
        tools = result.tools;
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
        ...(registered ? [{ name: registered, status: {
          status: registration ? registration.states.shift() : "connected",
        } }] : [])] };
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
    definition, codeTool, request(request, signal) { requests.push({ request, signal }); return read(request, signal); },
  });
  context.after(async () => { await bridge?.close(); socket?.destroy(); });
  if (registration?.reject) {
    assert.equal(bridge, undefined);
    assert.deepEqual(removed, [registered]);
    assert.equal(requests.length, 0);
    return;
  }
  assert.ok(bridge);
  const begin = () => bridge.begin({ id: "msg_owner", signal: lifetime.signal });
  function observe(id, sessionID = session.id) {
    const data = { id, sessionID, assistantMessageID: "msg_assistant" };
    bridge.observe({ type: "session.tool.input.started", data: { ...data, name: bridge.name } });
    bridge.observe({ type: "session.tool.called", data: { ...data, input: {}, executed: false } });
  }
  function call(id, sessionID = session.id, args = {}) {
    return send(id, "tools/call", { name: definition.name, arguments: args, _meta: { "ai.opencode/sessionID": sessionID } });
  }
  function startCode(id, input, agent = "build", step = agent) {
    session.agent = agent;
    bridge.begin({ id: "msg_owner", signal: lifetime.signal, agent });
    const data = { id, sessionID: session.id, assistantMessageID: "msg_code" };
    bridge.observe({ type: "session.step.started", data: { ...data, agent: step } });
    bridge.observe({ type: "session.tool.input.started", data: { ...data, name: bridge.codeName } });
    bridge.observe({ type: "session.tool.called", data: { ...data, input, executed: false } });
  }
  function code(id, input, sessionID = session.id) {
    return send(id, "tools/call", { name: codeTool.name, arguments: input, _meta: { "ai.opencode/sessionID": sessionID } });
  }
  return { client, session, begin, observe, call, bridge, requests, removed, lifetime, write, tools, startCode, code };
}

test("OpenCode waits for its registration to leave pending without replaying a tool", async context => {
  const states = ["pending", "pending", "connected"];
  const state = await fixture(context, undefined, { states });
  assert.equal(states.length, 0);
  assert.equal(state.requests.length, 0);
  assert.equal(state.removed.length, 0);
  state.begin();
  state.observe("first");
  assert.equal((await state.call(2)).structuredContent.indexedFiles, 3);
  assert.equal(state.requests.length, 1);
});

test("OpenCode never retries a denied, failed or missing registration as pending", async context => {
  for (const status of ["disabled", "needs_auth", "failed", undefined]) {
    const states = [status, "connected"];
    await fixture(context, undefined, { states, reject: true });
    assert.deepEqual(states, ["connected"]);
  }
});

test("OpenCode code calls bind the live root tool, input and build agent before and after approval", async context => {
  const args = { action: "replace", reference: "ref", value: "draft" };
  const result = { version: 1, action: "replace", reference: "next", data: { applied: true }, locations: [] };
  const state = await fixture(context, () => ({ success: true, structuredContent: result }));
  assert.equal(state.tools.length, 2);
  assert.equal(state.tools[1].annotations.readOnlyHint, false);
  assert.deepEqual(state.tools[1].inputSchema, codeTool.inputSchema);
  assert.equal(state.bridge.codeName, state.bridge.name.replace(definition.name, codeTool.name));
  state.startCode("swapped", args);
  assert.equal((await state.call(2)).isError, true);
  state.startCode("modified", args);
  assert.equal((await state.code(3, { ...args, value: "other" })).isError, true);
  assert.equal((await state.code(4, args)).isError, true);
  state.startCode("valid", args);
  assert.equal((await state.code(5, args, "ses_child")).isError, true);
  assert.equal((await state.code(6, { ...args, sessionID: state.session.id })).isError, true);
  assert.equal((await state.code(7, { ...args, value: false })).isError, true);
  assert.deepEqual((await state.code(8, args)).structuredContent, result);
  assert.equal((await state.code(9, args)).isError, true);
  assert.deepEqual(state.requests.map(entry => entry.request), [{
    tool: codeTool.name, arguments: args, callId: "ses_test:msg_code:valid", codeEdits: true,
  }]);
  state.startCode("moved", args);
  state.session.parentID = "ses_other";
  assert.equal((await state.code(10, args)).isError, true);
  assert.equal(state.requests.length, 1);
});

test("OpenCode plan, unknown and redirected steps cannot confer write access, and a stale answer is hidden", async context => {
  const input = { action: "selection" };
  const state = await fixture(context, () => ({ success: false, errorMessage: "No selection" }));
  for (const [index, [agent, step]] of [["plan", "plan"], ["custom", "custom"], ["build", "plan"]].entries()) {
    state.startCode("read-" + index, input, agent, step);
    const result = await state.code(2 + index, input);
    assert.equal(result.isError, true);
    assert.equal(result.content[0].text, "No selection");
    assert.equal(state.requests[index].request.codeEdits, false);
  }
  const entered = Promise.withResolvers(), late = Promise.withResolvers();
  const second = await fixture(context, () => { entered.resolve(); return late.promise; });
  second.startCode("late", input);
  const reply = second.code(2, input);
  await entered.promise;
  second.session.agent = "plan";
  late.resolve({ success: true, structuredContent: {
    version: 1, action: "selection", reference: "ref", data: { text: "private-marker" }, locations: [],
  } });
  assert.equal((await reply).isError, true);
});

test("an overlapping OpenCode step immediately withdraws the outstanding code approval", async context => {
  const entered = Promise.withResolvers(), late = Promise.withResolvers();
  const state = await fixture(context, (_, signal) => { entered.resolve(signal); return late.promise; });
  const input = { action: "replace", reference: "ref", value: "approved" };
  state.startCode("one", input);
  const reply = state.code(2, input);
  const signal = await entered.promise;
  state.bridge.observe({ type: "session.step.started", data: {
    sessionID: state.session.id, assistantMessageID: "msg_other", agent: "plan",
  } });
  assert.equal(signal.aborted, true);
  late.resolve({ success: true, structuredContent: {
    version: 1, action: "replace", reference: "next", data: { applied: true }, locations: [],
  } });
  assert.equal((await reply).isError, true);
});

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
