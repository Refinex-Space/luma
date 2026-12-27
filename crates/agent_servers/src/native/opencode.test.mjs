import assert from "node:assert/strict";
import { once } from "node:events";
import { chmod, mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { delimiter, dirname, isAbsolute, join } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { createDriver, diagnose, localFetch, openCodeSession, serveOpenCode } from "./opencode.mjs";

const cwd = process.cwd();

test("OpenCode diagnostics close the server without creating a session or sending a prompt", async () => {
  const { calls, server } = fixture();
  assert.deepEqual(await diagnose({ cwd }, server), {
    version: "2.4.4", model: "fixture/test/chat", models: 1,
  });
  assert.deepEqual(calls, []);
  assert.equal(server.signal.aborted, true);
  const failed = fixture();
  failed.client.model.list = async () => { throw new Error("fixture"); };
  await assert.rejects(diagnose({ cwd }, failed.server));
  assert.equal(failed.server.signal.aborted, true);
  assert.deepEqual(failed.calls, []);
});
const model = {
  id: "test/chat", providerID: "fixture", name: "Fixture", enabled: true,
  capabilities: { input: ["text", "image"] }, variants: [{ id: "high" }], limit: { context: 8192 },
};
const input = { content: [{ type: "text", text: "hello" }], model: "fixture/test/chat", variant: "high" };
const tokens = { input: 7, output: 5, reasoning: 3, cache: { read: 1, write: 2 } };
const sessionID = "ses_test";
const session = { id: sessionID, location: { directory: cwd }, projectID: "fixture" };
const message = { assistantMessageID: "msg_assistant", ordinal: 0 };

function fixture() {
  const events = [], calls = [], replies = [], prompts = [];
  const forms = new Map(), answers = [], cancelled = [];
  const permissions = new Map(), children = new Map(), logs = new Map(), history = [];
  const active = {}, reads = [];
  const lifetime = new AbortController();
  const submitted = Promise.withResolvers();
  const steered = Promise.withResolvers();
  const interrupted = Promise.withResolvers();
  let queue, selected, agent, sequence = 0;
  function send(type, data = {}, overrides = {}) {
    if (type === "form.created") {
      forms.set(data.form.sessionID + ":" + data.form.id, { ...data.form, state: { status: "pending" } });
    }
    const owner = data.sessionID ?? sessionID;
    if (type === "session.created") {
      children.set(owner, { ...session, ...data, id: owner });
      active[owner] = { type: "running" };
      data = { projectID: session.projectID, ...data };
    }
    if (type === "permission.asked") permissions.set(owner + ":" + data.id, { sessionID: owner, ...data });
    if (type === "permission.replied") permissions.delete(owner + ":" + data.requestID);
    if (type === "session.execution.started") active[owner] = { type: "running" };
    if (/^session\.execution\.(succeeded|failed|interrupted)$/.test(type)) delete active[owner];
    if (type === "session.inbox.delivered") history.push({ type: "user", id: data.inboxID, text: "hello" });
    const log = logs.get(owner) ?? [];
    const { missing, ...extra } = overrides;
    const durable = type.startsWith("session.") && !type.endsWith(".delta") && type !== "session.tool.progress"
      ? { aggregateID: owner, seq: log.length, version: 1 } : undefined;
    const event = { type, data: { sessionID, ...data }, id: "evt_" + ++sequence, durable, ...extra };
    if (event.durable) {
      log.push(event);
      logs.set(owner, log);
    }
    if (!missing) queue.enqueue(event);
    return event;
  }
  function start(id = prompts.at(-1).id) {
    send("session.inbox.enqueued", { inboxID: id });
    send("session.execution.started");
    send("session.inbox.delivered", { inboxID: id });
    send("session.step.started", { ...message, model: selected, credentialID: "sensitive-marker" });
  }
  function call(id, name, target = message) {
    send("session.tool.input.started", { ...target, name, id });
    send("session.tool.called", { ...target, id, input: {}, executed: false });
    return { type: "tool", messageID: target.assistantMessageID, id };
  }
  const client = {
    location: { get: async ({location}) => ({ ...location, project: { id: session.projectID } }) },
    session: {
      create: async ({ location }) => { calls.push("create"); return { ...session, location }; },
      get: async (request) => {
        calls.push("get");
        return children.get(request?.sessionID) ?? { ...session, model: selected, agent };
      },
      fork: async () => { calls.push("fork"); return { ...session, id: "ses_fork", fork: { sessionID } }; },
      active: async () => ({ ...active }),
      list: async ({ parentID }) => ({
        data: [...children.values()].filter(child => child.parentID === parentID), cursor: {},
      }),
      async *log({ sessionID, after }) {
        reads.push({ sessionID, after });
        const log = logs.get(sessionID) ?? [];
        yield* log.slice((after ?? -1) + 1);
        yield { type: "log.synced", aggregateID: sessionID, seq: log.at(-1)?.durable.seq };
      },
      inbox: { list: async () => [], cancel: async payload => { cancelled.push(payload); } },
      switchModel: async options => { selected = options.model; calls.push(options.model); },
      switchAgent: async options => { agent = options.agent; calls.push(agent); },
      prompt: async payload => {
        calls.push("prompt");
        prompts.push(payload);
        submitted.resolve();
        if (payload.delivery === "steer") steered.resolve(payload);
        return payload;
      },
      interrupt: async payload => { interrupted.resolve(payload); return { interrupted: true }; },
      form: {
        list: async ({ sessionID }) => [...forms.values()].filter(form => form.sessionID === sessionID),
        get: async ({ sessionID, formID }) => forms.get(sessionID + ":" + formID),
        reply: async payload => { answers.push(payload); },
        cancel: async payload => { calls.push(payload); },
      },
    },
    agent: { list: async () => ({ data: [{ id: "build", name: "Build", mode: "primary", hidden: false }] }) },
    command: { list: async () => ({ data: [] }) },
    mcp: { list: async () => ({ data: [] }) },
    model: {
      list: async () => ({ data: [model, { ...model, id: "disabled", enabled: false }] }),
      default: async () => ({ data: model }),
    },
    plugin: { list: async () => ({ data: ["fixture"] }) },
    skill: { list: async () => ({ data: [{ name:"review", id:"skill-review", description:"Check a diff",content:"private" }] }) },
    permission: {
      get: async ({ sessionID, requestID }) => permissions.get(sessionID + ":" + requestID),
      list: async ({ sessionID }) => [...permissions.values()].filter(request => request.sessionID === sessionID),
      reply: async payload => { replies.push(payload); },
    },
    message: { list: async () => ({ data: history.slice(), cursor: {} }) },
    event: {
      subscribe({ signal }) {
        return new ReadableStream({
          start(controller) {
            queue = controller;
            calls.push("subscribe");
            controller.enqueue({ type: "server.connected" });
            signal.addEventListener("abort", () => {
              controller.error(new Error("aborted"));
            }, { once: true });
          },
        });
      },
    },
  };
  const server = {
    version: "2.4.4", client, signal: lifetime.signal, close: async () => lifetime.abort(),
  };
  function open(options) {
    return openCodeSession({
      cwd, sessionId: null, fork: false, emit: event => events.push(event), approve: async () => false, ...options,
    }, server);
  }
  return {
    client, open, server, events, send, start, call, calls, replies, prompts, answers, cancelled,
    logs, reads, active, permissions, forms, children,
    steered: steered.promise,
    submitted: submitted.promise, interrupted: interrupted.promise, disconnect: () => queue.close(),
  };
}

test("resume and fork check ownership before paging ordered native history", async () => {
  for (const fork of [false, true]) {
    const state = fixture();
    const pages = [];
    state.client.message.list = async request => {
      pages.push(request);
      assert.equal(request.sessionID, fork ? "ses_fork" : sessionID);
      if (!request.cursor) {
        assert.equal(request.order, "asc");
        return { data: [{ type: "user", text: "hello" }], cursor: { next: "page2" } };
      }
      assert.equal(request.order, undefined);
      return {
        data: [{
          type: "assistant", id: "msg_2", model, tokens, content: [
            { type: "reasoning", text: "thinking" },
            { type: "tool", id: "call", name: "read", state: {
              status: "completed", input: { filePath: "file.txt" }, content: [{ type: "text", text: "ok" }],
            } },
            { type: "text", text: "result" },
          ],
        }, { type: "compaction", status: "completed", summary: "summary" }], cursor: {},
      };
    };
    const driver = await state.open({ sessionId: sessionID, fork });
    assert.deepEqual(state.calls, fork ? ["get", "fork"] : ["get"]);
    assert.equal(pages.length, 2);
    assert.deepEqual(driver.history.map(event => event.type), ["user", "thought", "tool", "text", "usage", "compaction"]);
    assert.equal(driver.history[2].path, "file.txt");
    assert.equal(driver.history[4].used, 18);
    assert.equal(state.events.length, 0);
    await driver.close();
  }
});

test("wrong session, directory or fork never falls back to creation", async () => {
  for (const invalid of [{ ...session, id: "ses_other" }, { ...session, location: { directory: dirname(cwd) } }]) {
    const state = fixture();
    state.client.session.get = async () => invalid;
    await assert.rejects(state.open({ sessionId: sessionID, fork: true }), /Cannot open/);
    assert.deepEqual(state.calls, []);
    assert(state.server.signal.aborted);
  }
  const state = fixture();
  state.client.session.fork = async () => ({ ...session, id: "ses_branch", fork: { sessionID: "ses_other" } });
  await assert.rejects(state.open({ sessionId: sessionID, fork: true }), /Cannot open/);
  assert(state.server.signal.aborted);
});

test("subscribe first, isolate messages, merge text snapshots, and preserve tool, usage and skill events", async () => {
  const state = fixture();
  const driver = await state.open();
  assert.equal(driver.model, input.model);
  assert.equal(driver.models.length, 1);
  assert.deepEqual(driver.models[0].efforts, []);
  assert.deepEqual(driver.models[0].variants, ["high"]);
  assert(driver.capabilities.includes("image"));
  for (const invalid of [{ effort: "low" }, { variant: "low" }, { model: "unknown" }, { fast: true }, { content: [{ type: "file" }] }]) {
    await assert.rejects(driver.prompt({ ...input, ...invalid }));
  }
  const pending = driver.prompt({ ...input, content: [...input.content, { type: "image", data: "QQ==", mimeType: "image/png" }] });
  await state.submitted;
  assert.deepEqual(state.calls.filter(call => call !== "get"),
    ["create", { id: model.id, providerID: model.providerID, variant: "high" }, "subscribe", "prompt"]);
  assert.equal(state.prompts[0].files[0].uri, "data:image/png;base64,QQ==");
  state.send("session.execution.succeeded");
  state.send("session.inbox.enqueued", { inboxID: "msg_prior" });
  state.send("session.execution.failed");
  state.start();
  state.send("session.execution.failed", { sessionID: "ses_other" });
  state.send("session.text.delta", { ...message, assistantMessageID: "msg_prior", delta: "sensitive-marker" });
  state.send("session.reasoning.delta", { ...message, delta: "check" });
  state.send("session.reasoning.ended", { ...message, text: "check" });
  for (let index = 0; index < 2; index++) {
    state.send("session.text.delta", { ...message, delta: "hello" }, { id: "evt_repeated", durable: undefined });
  }
  state.send("credential.updated", { id: "sensitive-marker" });
  state.send("session.text.ended", { ...message, text: "hello world" });
  state.send("session.tool.input.started", { ...message, name: "edit", id: "tool1" });
  state.send("session.tool.called", { ...message, id: "tool1", input: { path: "demo", key: "sensitive-marker" } });
  state.send("session.tool.success", { ...message, id: "tool1", content: [{ type: "text", text: "saved" }] });
  state.send("session.skill.activated", { name: "review", text: "sensitive-marker" });
  state.send("session.compaction.ended", { text: "short" });
  state.send("session.step.ended", { ...message, tokens });
  state.send("session.execution.succeeded");
  assert.equal(await pending, "completed");
  const byType = type => state.events.filter(event => event.type === type);
  assert.deepEqual(byType("text").map(event => event.text), ["hello", " world"]);
  assert.equal(byType("thought").length, 1);
  assert.equal(byType("user").length, 0);
  assert.equal(byType("tool").at(-1).kind, "edit");
  assert.equal(byType("tool").at(-1).path, "demo");
  assert.equal(byType("tool").at(-1).output, "saved");
  assert.equal(byType("usage")[0].total, 8192);
  assert.equal(byType("extension").length, 1);
  assert.equal(byType("compaction")[0].text, "short");
  assert(!state.events.some(event => event.raw?.type === "credential.updated"));
  assert(!JSON.stringify(state.events).includes("sensitive-marker"));
  await driver.close();
});

const flush = () => new Promise(resolve => setImmediate(resolve));

test("a changed native location or queued move cannot redirect a new prompt", async () => {
  for (const moved of [false, true]) {
    const state = fixture();
    const driver = await state.open();
    if (moved) state.client.session.get = async () => ({ ...session, location: { directory: dirname(cwd) } });
    else state.client.session.inbox.list = async () => [{ type: "move" }];
    const pending = driver.prompt(input);
    await Promise.race([state.submitted, pending.catch(error => error)]);
    if (state.prompts.length) await driver.close();
    await assert.rejects(pending);
    assert.equal(state.prompts.length, 0);
  }
});

test("child approval must reference the same child session and trusted location", async () => {
  const state = fixture();
  const approvals = [];
  const driver = await state.open({ approve: async request => { approvals.push(request); return true; } });
  const pending = driver.prompt(input);
  await state.submitted;
  state.start();
  state.send("session.created", { sessionID: "ses_child", parentID: sessionID, location: { directory: cwd } });
  state.send("session.created", { sessionID: "ses_foreign", parentID: sessionID, location: { directory: dirname(cwd) } });
  state.send("session.step.started", { sessionID: "ses_child", assistantMessageID: "msg_child", model });
  const source = state.call("call_child", "edit", { sessionID: "ses_child", assistantMessageID: "msg_child" });
  const request = { action: "edit", resources: ["fixture"], source };
  state.send("permission.asked", { ...request, id: "own", sessionID: "ses_child" });
  state.send("permission.asked", { ...request, id: "other", sessionID: "ses_foreign" });
  state.send("permission.asked", { ...request, id: "parent", sessionID });
  await flush();
  state.send("session.execution.succeeded");
  assert.equal(await pending, "completed");
  assert.deepEqual(approvals.map(request => request.id), ["ses_child:own"]);
  assert.equal(state.replies.find(reply => reply.requestID === "parent").decision, "reject");
  await driver.close();
});

test("cancelling during the event handshake does not submit the prompt", async () => {
  const state = fixture();
  const waiting = Promise.withResolvers();
  state.client.event.subscribe = ({ signal }) => new ReadableStream({
    start(controller) {
      waiting.resolve();
      signal.addEventListener("abort", () => controller.close());
    },
  });
  const driver = await state.open();
  const outcome = driver.prompt(input);
  await waiting.promise;
  await driver.interrupt();
  await flush();
  const result = await Promise.race([outcome, Promise.resolve("still waiting")]);
  await driver.close();
  await outcome;
  assert.equal(result, "interrupted");
  assert.equal(state.prompts.length, 0);
});

test("permissions are scoped to the live turn, consumed once, and withdrawn on stop", async () => {
  const state = fixture();
  const approvals = [];
  const waiting = Promise.withResolvers();
  const driver = await state.open({ approve: async (request, signal) => {
    approvals.push({ request, signal });
    if (request.title === "edit") return waiting.promise;
    return request.title === "bash";
  } });
  const pending = driver.prompt(input);
  await state.submitted;
  state.start();
  const request = { id: "p1", action: "bash", resources: ["pwd"], source: state.call("bash-1", "bash") };
  state.send("permission.asked", { ...request, sessionID: "ses_other" });
  state.send("permission.asked", request);
  state.send("permission.asked", request);
  state.send("permission.asked", { ...request, id: "p2", action: "read" });
  state.send("permission.asked", { ...request, id: "p3", action: "edit" });
  state.send("permission.asked", { ...request, id: "p4", source: { type: "unknown" } });
  state.send("form.created", { form: { sessionID, id: "frm_1", title: "Question", fields: [{ key: "a", type: "string" }] } });
  await flush();
  assert.equal(approvals.length, 3);
  assert.deepEqual(approvals[0].request, { id: "ses_test:p1", title: "bash", detail: "pwd" });
  assert.deepEqual(new Map(state.replies.map(reply => [reply.requestID, reply.decision])),
    new Map([["p1", "once"], ["p2", "reject"], ["p4", "reject"]]));
  assert(state.replies.every(reply => reply.sessionID === sessionID));
  assert.equal(state.replies.length, 3);
  assert.deepEqual(state.calls.at(-1), { sessionID, formID: "frm_1" });
  const steering = driver.steer({ content: input.content });
  const { id } = await state.steered;
  state.send("session.inbox.delivered", { inboxID: id });
  await steering;
  assert.equal(state.prompts[1].delivery, "steer");
  assert.notEqual(state.prompts[1].id, state.prompts[0].id);
  await driver.interrupt();
  assert.deepEqual(await state.interrupted, { sessionID, resume: false });
  assert(approvals[2].signal.aborted);
  await assert.rejects(driver.steer({ content: input.content }));
  state.send("permission.asked", { ...request, id: "p5" });
  state.send("session.execution.interrupted");
  assert.equal(await pending, "interrupted");
  waiting.resolve(true);
  await flush();
  assert.equal(state.replies.length, 3);
  await driver.close();
});

test("late approvals cannot authorize the same request ID in a new turn", async () => {
  const state = fixture();
  const deferred = Promise.withResolvers();
  const driver = await state.open({ approve: async () => deferred.promise });
  const first = driver.prompt(input);
  await state.submitted;
  state.start();
  state.send("permission.asked", { id: "pending", action: "bash", resources: ["pwd"] });
  state.send("session.execution.succeeded");
  assert.equal(await first, "completed");
  const submitted = Promise.withResolvers();
  const submit = state.client.session.prompt;
  state.client.session.prompt = async payload => {
    submitted.resolve();
    return submit(payload);
  };
  const next = driver.prompt(input);
  await submitted.promise;
  state.start();
  deferred.resolve(true);
  state.send("session.execution.succeeded");
  assert.equal(await next, "completed");
  assert.deepEqual(state.replies, []);
  await driver.close();
});

test("disconnection, server exit and execution errors stop the session without exposing server details or replaying", async () => {
  for (const failure of ["disconnect", "exit", "session.execution.failed", "external.requested"]) {
    const state = fixture();
    const driver = await state.open();
    const pending = driver.prompt(input);
    await state.submitted;
    state.start();
    if (failure === "disconnect") {
      delete state.active[sessionID];
      state.disconnect();
    }
    else if (failure === "exit") await driver.close();
    else state.send(failure, { error: { message: "sensitive-marker" } });
    await assert.rejects(pending, /OpenCode turn failed/);
    assert(!JSON.stringify(state.events).includes("sensitive-marker"));
    assert(state.server.signal.aborted);
    await assert.rejects(driver.prompt(input));
    assert.equal(state.prompts.length, 1);
  }
});

test("local HTTP and SSE require the same lease, reject redirects and refuse foreign origins", async context => {
  const requests = [];
  const server = createServer((req, response) => {
    requests.push({ url: req.url, authorized: req.headers.authorization ===
      "Basic " + Buffer.from("opencode:test-only").toString("base64") });
    if (req.url === "/api/redirect") response.writeHead(302, { Location: "/api/foreign" });
    if (req.url === "/api/event") response.writeHead(200, { "Content-Type": "text/event-stream" });
    response.end("ok");
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  context.after(() => server.close());
  const origin = "http://127.0.0.1:" + server.address().port;
  const fetch = localFetch(origin, "test-only", new AbortController().signal);
  for (const path of ["/api/info", "/api/event"]) {
    assert.equal(await (await fetch(new URL(path, origin), { method: "GET" })).text(), "ok");
  }
  await assert.rejects(fetch(new URL("/api/redirect", origin), {}), /redirect/);
  await assert.rejects(fetch(new URL("http://127.0.0.1:1/api/foreign"), {}));
  assert.equal(requests.length, 3);
  assert(requests.every(request => request.authorized));
});

test("stdio lease rejects invalid readiness and cleans up uncooperative children", {
  skip: process.platform === "win32" && "The fixture uses a POSIX executable script",
  timeout: 10000,
}, async context => {
  const directory = await mkdtemp(join(tmpdir(), "luma-opencode-test-"));
  context.after(() => rm(directory, { force: true, recursive: true }));
  const executable = join(directory, "opencode.mjs");
  const options = { cwd: directory, executable };
  const baseUrl = "http://127.0.0.1:43123";
  const sdk = { make: () => ({ server: { info: async () => ({ version: "2.4.4", urls: [baseUrl] }) } }) };
  async function script(body) {
    await writeFile(executable, "#!" + process.execPath + "\n" + body);
    await chmod(executable, 0o700);
  }
  for (const url of [baseUrl + "/extra", baseUrl + "?query", baseUrl + "#hash", "http://localhost:43123",
      "http://127.0.0.1:0", "http://127.0.0.1:65536", "http://user@127.0.0.1:43123", "http://10.0.0.1:8080"]) {
    await script("console.log(JSON.stringify(" + JSON.stringify({ url }) + "));process.stdin.resume()");
    await assert.rejects(serveOpenCode(options, sdk), /Cannot start/);
  }
  await script('process.stdout.write("sensitive-marker");process.exit(1)');
  await assert.rejects(serveOpenCode(options, sdk), /Cannot start/);
  await script('console.log(JSON.stringify({url:"' + baseUrl + '"}));process.stdin.resume()');
  for (const info of [{ version: "1.2.3", urls: [baseUrl] }, { version: "2.4.4", urls: [baseUrl, "http://elsewhere"] }]) {
    const invalid = { make: () => ({ server: { info: async () => info } }) };
    await assert.rejects(serveOpenCode(options, invalid), /Cannot start/);
  }
  await script(`
    if (process.argv.slice(2).join(" ") !== "serve --stdio --hostname 127.0.0.1 --port 0" ||
      process.env.OPENCODE_PASSWORD?.length !== 43) process.exit(1);
    process.on("SIGTERM", () => {});
    process.stdout.write(JSON.stringify({url: "${baseUrl}"}) + "\\n");
    setInterval(() => {},1000);
  `);
  const server = await serveOpenCode(options, sdk);
  await Promise.all([server.close(), server.close()]);
  assert(server.signal.aborted);
});

// Run alongside the pinned client with LUMA_TEST_OPENCODE=1 and LUMA_TEST_OPENCODE_EXECUTABLE=/absolute/path/to/opencode.
if (process.env.LUMA_TEST_OPENCODE === "1") {
  test("real OpenCode runs commands, compacts, reconnects, isolates peers, resumes, forks, approves, asks, steers and interrupts offline", {
    timeout: 30000,
  }, async context => {
    const environment = process.env;
    const executable = environment.LUMA_TEST_OPENCODE_EXECUTABLE;
    assert.ok(executable && isAbsolute(executable), "Set LUMA_TEST_OPENCODE_EXECUTABLE to an absolute executable path");
    const root = await realpath(await mkdtemp(join(tmpdir(), "luma-opencode-smoke-")));
    context.after(async () => {
      process.env = environment;
      await rm(root, { force: true, recursive: true });
    });
    const workspace = join(root, "workspace");
    const home = join(root, "home");
    await Promise.all([mkdir(workspace), mkdir(home)]);
    let hold = false, compacting = false;
    const paused = [], scriptedCalls = [];
    const endpoint = createServer(async (request, response) => {
      if (request.method !== "POST" || request.url !== "/v1/chat/completions") return response.writeHead(404).end();
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const { model, stream, tools } = JSON.parse(Buffer.concat(chunks).toString());
      if (model !== "test" || !stream) return response.writeHead(400).end();
      response.writeHead(200, { "content-type": "text/event-stream" });
      function send(delta, finish = null) {
        const chunk = {
          id: "chatcmpl-test", object: "chat.completion.chunk", model, created: 1,
          choices: [{ index: 0, delta, finish_reason: finish }],
          usage: finish ? { prompt_tokens: 4, completion_tokens: 2, total_tokens: 6 } : undefined,
        };
        response.write("data: " + JSON.stringify(chunk) + "\n\n");
      }
      send({ role: "assistant" });
      if (compacting) {
        const headings = ["## Objective", "## Requirements", "## Decisions", "## Work State", "### Completed",
          "### Active", "### Blocked", "## Next Move", "## Relevant Files", "## Important Context"];
        send({ content: headings.map(heading => heading + "\n- Local fixture.").join("\n\n") });
        send({}, "stop");
        return response.end("data: [DONE]\n\n");
      }
      if (tools?.length && scriptedCalls.length) {
        const { name, args } = scriptedCalls.shift();
        send({ tool_calls: [{
          index: 0, id: "call_" + name, type: "function", function: { name, arguments: JSON.stringify(args) },
        }] });
        send({}, "tool_calls");
        return response.end("data: [DONE]\n\n");
      }
      send({ content: "local " });
      function finish() {
        send({ content: "response" });
        send({}, "stop");
        response.end("data: [DONE]\n\n");
      }
      if (hold || disconnectOnText) paused.push(finish);
      else finish();
    });
    endpoint.listen(0, "127.0.0.1");
    await once(endpoint, "listening");
    context.after(() => {
      endpoint.close();
      endpoint.closeAllConnections();
    });
    // Never pass through the caller's login, provider variables or configuration search paths.
    const system = environment.SystemRoot;
    const paths = system ? [join(system, "System32")] : ["/usr/bin", "/bin"];
    process.env = {
      ...(system ? { SystemRoot: system } : {}), PATH: [dirname(process.execPath), ...paths].join(delimiter),
      HOME: home, USERPROFILE: home, TMPDIR: root, TEMP: root, TMP: root,
      APPDATA: join(root, "appdata"), LOCALAPPDATA: join(root, "local"),
      XDG_CONFIG_HOME: join(root, "config"), XDG_DATA_HOME: join(root, "data"),
      XDG_CACHE_HOME: join(root, "cache"), XDG_STATE_HOME: join(root, "state"),
      OPENCODE_TEST_HOME: home, OPENCODE_DISABLE_PROJECT_CONFIG: "1", OPENCODE_DISABLE_CLAUDE_CODE: "1",
      OPENCODE_DISABLE_MODELS_FETCH: "1", OPENCODE_DISABLE_AUTOUPDATE: "1", OPENCODE_DISABLE_FILEWATCHER: "1",
      HTTP_PROXY: "http://127.0.0.1:1", HTTPS_PROXY: "http://127.0.0.1:1", NO_PROXY: "127.0.0.1",
      OPENCODE_CONFIG_CONTENT: JSON.stringify({
        enabled_providers: ["fixture"], model: "fixture/test",
        command: { echoargs: { template: "say $ARGUMENTS" } },
        provider: { fixture: {
          name: "Fixture", npm: "@ai-sdk/openai-compatible",
          options: { baseURL: "http://127.0.0.1:" + endpoint.address().port + "/v1", apiKey: "fixture" },
          models: { test: { name: "Test" } },
        } },
      }),
    };
    const events = [], approvals = [], questions = [], toolQuestions = [], previews = [];
    const streaming = Promise.withResolvers();
    const replied = Promise.withResolvers();
    const answered = Promise.withResolvers();
    const cancelled = Promise.withResolvers();
    const outstanding = Promise.withResolvers();
    const enqueued = Promise.withResolvers();
    const stopping = Promise.withResolvers();
    const resumed = Promise.withResolvers();
    let steering = false, permissionReplies = 0, steers = 0;
    let connection, writes = 0, disconnectOnText = false;
    const rediscovered = Promise.withResolvers();
    const confirmations = [];
    const options = {
      executable, cwd: workspace, sessionId: null, fork: false,
      emit(event) {
        events.push(event);
        if (disconnectOnText && event.type === "text") {
          disconnectOnText = false;
          connection.abort();
          for (const finish of paused.splice(0)) finish();
        }
        if (hold && event.type === "text") streaming.resolve("streaming");
        if (hold && event.raw?.type === "permission.replied" && ++permissionReplies === 2) replied.resolve("replied");
        if (hold && event.raw?.type === "form.replied") answered.resolve("answered");
        if (event.raw?.type === "form.cancelled") cancelled.resolve("cancelled");
        if (steering && event.raw?.type === "session.inbox.enqueued") {
          (++steers === 1 ? enqueued : stopping).resolve("enqueued");
        }
        if (steering && event.type === "text" && event.text.startsWith("local")) resumed.resolve("resumed");
      },
      async approve(request, signal) {
        if (request.title === "fixture_reconnect") {
          confirmations.push(signal);
          if (confirmations.length === 1) {
            connection.abort();
            await once(signal, "abort");
            return true;
          }
          rediscovered.resolve("recovered");
          return false;
        }
        if (request.title === "edit") {
          previews.push(request.detail);
          return request.detail.includes("approved.txt");
        }
        approvals.push(request.title);
        return request.title === "fixture_allow";
      },
      async ask({ message, schema }, signal) {
        if (message === "Await interruption") {
          outstanding.resolve(signal);
          await once(signal, "abort");
          return accepted({ choice: "late" });
        }
        if (schema.properties.q0) {
          toolQuestions.push(schema.properties.q0);
          return accepted({ q0: "Rust" });
        }
        questions.push(Object.keys(schema.properties));
        if (message === "Cancel this form") return { action: "cancel" };
        return accepted(schema.properties.language ? contactAnswers : { email: "local@example.org", address: "local" });
      },
    };
    const prompt = { model: "fixture/test", content: [{ type: "text", text: "fixture" }] };
    const timeout = () => delay(6000, "timeout", { ref: false });
    let driver;
    try {
      driver = await createDriver(options);
      assert.deepEqual(driver.models.map(item => item.id), [prompt.model]);
      assert.equal(driver.model, prompt.model);
      const source = driver.sessionId;
      assert.equal(await Promise.race([driver.prompt(prompt), timeout()]), "completed");
      assert.equal(events.filter(item => item.type === "text").map(item => item.text).join(""), "local response");
      assert(events.some(item => item.type === "usage" && item.used === 6));
      await driver.close();
      driver = await createDriver({ ...options, sessionId: source });
      assert.equal(driver.sessionId, source);
      assert(driver.history.some(item => item.type === "user" && item.text === "fixture"));
      await driver.close();

      const { OpenCode } = await import("@opencode/client");
      const service = await serveOpenCode(options, {
        make({ fetch, ...options }) {
          return OpenCode.make({ ...options, fetch: async (url, init) => {
            if (url.pathname === "/api/event") {
              connection = new AbortController();
              return fetch(url, { ...init, signal: AbortSignal.any([init.signal, connection.signal]) });
            }
            if (url.pathname.endsWith("/prompt") && init.method === "POST") writes++;
            return fetch(url, init);
          } });
        },
      });
      driver = await openCodeSession({ ...options, sessionId: source, fork: true }, service);
      const sessionID = driver.sessionId;
      assert.notEqual(sessionID, source);
      assert(driver.history.some(item => item.type === "text" && item.text === "local response"));
      assert.deepEqual(driver.openCode.agents.map(agent => agent.id).sort(), ["build", "plan"]);
      assert(driver.commands.some(item => item.name === "echoargs"));
      assert.equal(driver.openCode.variant, null);
      assert.equal(driver.openCode.limitScope, "thirdParty");
      const send = (text, agent) => driver.prompt({ ...prompt, agent, content: [{ type: "text", text }] });
      assert.equal(await Promise.race([send("/echoargs native", "plan"), timeout()]), "completed");
      assert.equal((await service.client.session.get({ sessionID })).agent, "plan");
      const commandHistory = (await service.client.message.list({ sessionID, order: "asc" })).data;
      assert(commandHistory.some(item => item.type === "user" && item.text === "say native"));
      compacting = true;
      assert.equal(await Promise.race([send("/compact", "build"), timeout()]), "completed");
      compacting = false;
      assert(events.some(event => event.type === "compaction"));
      assert.equal(writes, 0);
      await service.client.session.update({
        sessionID, permissions: [
          { action: "fixture_*", resource: "*", effect: "ask" },
          { action: "question", resource: "*", effect: "allow" },
          { action: "edit", resource: "*", effect: "ask" },
        ],
      });
      scriptedCalls.push(
        { name: "question", args: { questions: [{
          header: "Language", question: "Which language?", options: [{ label: "Rust", description: "Rust language" }],
        }] } },
        { name: "write", args: { path: "approved.txt", content: "verified\n" } },
      );
      assert.equal(await Promise.race([driver.prompt(prompt), timeout()]), "completed");
      assert.equal(scriptedCalls.length, 0);
      assert.equal(toolQuestions.length, 1);
      assert.equal(toolQuestions[0].oneOf[0].const, "Rust");
      assert.equal(toolQuestions[0]["x-luma-custom"], true);
      assert.equal(previews.length, 1);
      assert.match(previews[0], /approved\.txt/);
      assert.match(previews[0], /\+verified/);
      assert.equal((await readFile(join(workspace, "approved.txt"), "utf8")).trim(), "verified");
      const beforeDisconnect = events.length;
      const beforeWrites = writes;
      disconnectOnText = true;
      assert.equal(await Promise.race([driver.prompt(prompt), timeout()]), "completed");
      const recovered = events.slice(beforeDisconnect);
      assert.equal(writes, beforeWrites + 1);
      assert(recovered.some(event => event.type === "delivery" && event.state === "reconciling"));
      assert.equal(recovered.filter(event => event.type === "text").map(event => event.text).join(""), "local response");
      assert.equal(recovered.filter(event => event.type === "usage").length, 1);
      hold = true;
      const outcome = driver.prompt(prompt);
      assert.equal(await Promise.race([streaming.promise, outcome, timeout()]), "streaming");
      for (const action of ["fixture_allow", "fixture_deny"]) {
        const result = await service.client.permission.create({ sessionID, action, resources: ["fixture"] });
        assert.equal(result.effect, "ask");
      }
      assert.equal(await Promise.race([replied.promise, outcome, timeout()]), "replied");
      assert.deepEqual(approvals, ["fixture_allow", "fixture_deny"]);
      const otherDirectory = join(root, "other");
      await mkdir(otherDirectory);
      for (const directory of [workspace, otherDirectory]) {
        const peer = await service.client.session.create({
          location: { directory }, permissions: [{ action: "fixture_*", resource: "*", effect: "ask" }],
        });
        if (directory === workspace) assert.equal(peer.projectID, (await service.client.session.get({ sessionID })).projectID);
        const approval = await service.client.permission.create({
          sessionID: peer.id, action: "fixture_peer", resources: ["peer_marker"],
        });
        assert.equal(approval.effect, "ask");
        await service.client.session.form.create({
          sessionID: peer.id, title: "peer_marker", fields: [{ type: "string", key: "peer" }],
        });
        assert.equal((await service.client.permission.list({ sessionID: peer.id })).length, 1);
        assert.equal((await service.client.session.form.list({ sessionID: peer.id })).length, 1);
      }
      const pending = await service.client.permission.create({
        sessionID, action: "fixture_reconnect", resources: ["test"],
      });
      assert.equal(pending.effect, "ask");
      assert.equal(await Promise.race([rediscovered.promise, outcome, timeout()]), "recovered");
      assert.equal(confirmations.length, 2);
      assert(confirmations[0].aborted);
      assert(!approvals.includes("fixture_peer"));
      assert(!JSON.stringify(events).includes("peer_marker"));
      const forms = service.client.session.form;
      const created = await forms.create({ sessionID, title: contactForm.title, fields: contactForm.fields });
      assert.equal(await Promise.race([answered.promise, outcome, timeout()]), "answered");
      const detail = await forms.get({ sessionID, formID: created.id });
      assert.deepEqual(detail.state, {
        status: "answered", answer: { ...contactAnswers, email: "local@example.org", address: "local" },
      });
      assert.deepEqual(questions, [["language", "regions", "copies", "scale", "daily", "optional"], ["email", "address"]]);
      assert(!JSON.stringify(events).includes("local@example.org"));
      const dismissed = await forms.create({
        sessionID, title: "Cancel this form", fields: [{ type: "string", key: "answer" }],
      });
      assert.equal(await Promise.race([cancelled.promise, outcome, timeout()]), "cancelled");
      assert.equal((await forms.get({ sessionID, formID: dismissed.id })).state.status, "cancelled");
      steering = true;
      let delivered = false;
      const delivery = driver.steer({ content: [{ type: "text", text: "change direction" }] })
        .then(() => { delivered = true; return "delivered"; });
      assert.equal(await Promise.race([enqueued.promise, delivery, outcome, timeout()]), "enqueued");
      assert(!delivered);
      for (const finish of paused.splice(0)) finish();
      assert.equal(await Promise.race([delivery, outcome, timeout()]), "delivered");
      assert.equal(await Promise.race([resumed.promise, outcome, timeout()]), "resumed");
      const pendingForm = await forms.create({
        sessionID, title: "Await interruption", fields: [{ key: "choice", type: "string" }],
      });
      const pendingSignal = await Promise.race([outstanding.promise, outcome, timeout()]);
      assert.equal(pendingSignal.aborted, false);
      const unread = driver.steer({ content: [{ type: "text", text: "unread" }] })
        .then(() => "delivered", () => "withdrawn");
      assert.equal(await Promise.race([stopping.promise, unread, outcome, timeout()]), "enqueued");
      await driver.interrupt();
      assert(pendingSignal.aborted);
      assert.equal(await unread, "withdrawn");
      assert.equal(await Promise.race([outcome, timeout()]), "interrupted");
      assert.equal((await forms.get({ sessionID, formID: pendingForm.id })).state.status, "cancelled");
      assert(!(await service.client.session.inbox.list({ sessionID })).some(item => item.type === "user"));
    } finally {
      await driver?.close();
    }
  });
}

test("a slow first plugin scan does not consume the model activation window", async context => {
  const state = fixture();
  let clock = 0;
  let requests = 0;
  context.mock.method(Date, "now", () => clock);
  state.client.plugin.list = async () => {
    clock += 7000;
    return { data: ["fixture"] };
  };
  state.client.model.list = async () => ({ data: ++requests === 1 ? [] : [model] });
  const driver = await state.open({});
  assert.deepEqual(driver.models.map(item => item.id), [input.model]);
  await driver.close();
});

test("skill completion sends the provider skill ID without embedding its contents", async () => {
  const state = fixture();
  const driver = await state.open({});
  assert(driver.commands.some(item => item.name === "review" && item.description === "Check a diff"));
  const pending = driver.prompt({ ...input, content: [{type:"text",text:"/review staged"}] });
  await state.submitted;
  assert.deepEqual(state.prompts[0].skills, [{id:"skill-review"}]);
  state.start();
  state.send("session.execution.succeeded");
  assert.equal(await pending, "completed");
  await driver.close();
});

async function activeFixture(context, options) {
  const state = fixture();
  const driver = await state.open(options);
  const running = driver.prompt(input);
  context.after(async () => {
    await driver.close();
    await Promise.allSettled([running]);
  });
  await state.submitted;
  state.start();
  await flush();
  return { ...state, driver, running };
}

const contactForm = {
  sessionID, id: "frm_contact", title: "Select a region",
  fields: [
    { key: "language", type: "string", required: true, title: "Language", custom: true, default: "fr",
      options: [{ label: "Français", value: "fr", description: "France" }] },
    { key: "regions", type: "multiselect", required: true, minItems: 1, maxItems: 2, custom: true,
      options: [{ label: "Europe", value: "eu" }, { label: "Canada", value: "ca" }] },
    { key: "copies", type: "integer", minimum: 1, maximum: 4, default: 2 },
    { key: "scale", type: "number", minimum: 0, maximum: 1, default: 0 },
    { key: "daily", type: "boolean", default: false, required: true },
    { key: "optional", type: "string" },
    { key: "email", type: "string", format: "email", maxLength: 128, minLength: 3, pattern: "^[a-z]+@",
      when: [{ key: "regions", op: "eq", value: "eu" }, { key: "daily", op: "eq", value: false }], required: true },
    { key: "absent", type: "string", required: true, when: [{ key: "optional", op: "neq", value: "empty" }] },
    { key: "nested", type: "string", when: [{ key: "absent", op: "neq", value: "" }] },
    { key: "address", type: "string", when: [{ key: "regions", op: "neq", value: "ca" }] },
  ],
};
const contactAnswers = { language: "custom", regions: ["eu", "custom"], copies: 1, scale: 0.5, daily: false };
const accepted = content => ({ action: "accept", content });

test("typed OpenCode forms keep distinct labels, defaults, constraints, custom values and conditional visibility", async context => {
  const steps = [];
  const state = await activeFixture(context, { ask: async request => {
    steps.push(request);
    return accepted(Object.fromEntries(Object.keys(request.schema.properties).map(key =>
      [key, { ...contactAnswers, email: "test@example.org", address: "sensitive-marker" }[key]]
    ).filter(([, value]) => value !== undefined)));
  } });
  state.send("form.created", { form: contactForm });
  state.send("form.created", { form: contactForm });
  await flush();
  assert(state.driver.capabilities.includes("questions"));
  assert.equal(steps.length, 2);
  assert.notEqual(steps[0].id, steps[1].id);
  const [first, second] = steps.map(step => step.schema);
  assert.deepEqual(first.required, ["language", "regions", "daily"]);
  assert.equal(first.type, "object");
  assert.equal(first.properties.language.default, "fr");
  assert.deepEqual(first.properties.language.oneOf, [{ const: "fr", title: "Français", description: "France" }]);
  assert.equal(first.properties.language["x-luma-custom"], true);
  assert.equal(first.properties.regions["x-luma-custom"], true);
  assert.equal(first.properties.regions.type, "array");
  assert.equal(first.properties.regions.items.anyOf[1].const, "ca");
  assert.equal(first.properties.regions.maxItems, 2);
  assert.equal(first.properties.copies.maximum, 4);
  assert.equal(first.properties.scale.default, 0);
  assert.equal(first.properties.daily.default, false);
  assert.deepEqual(Object.keys(second.properties), ["email", "address"]);
  assert.deepEqual(second.required, ["email"]);
  assert.equal(second.properties.email.format, "email");
  assert.equal(second.properties.email.pattern, "^[a-z]+@");
  assert.equal(second.properties.email.when, undefined);
  const answer = { ...contactAnswers, email: "test@example.org", address: "sensitive-marker" };
  assert.deepEqual(state.answers, [{ sessionID, formID: contactForm.id, answer }]);
  state.send("form.replied", { id: contactForm.id, answer });
  state.send("session.execution.succeeded");
  assert.equal(await state.running, "completed");
  assert(!/sensitive-marker|Select a region|test@example/.test(JSON.stringify(state.events)));
});

test("conditional forms send no partial answers on decline or invalid user values", async context => {
  const state = await activeFixture(context, { ask: async ({ message, schema }) => {
    if (message === "decline") return schema.properties.email ? { action: "decline" } : accepted(contactAnswers);
    if (message === "cancel") return { action: "cancel", content: contactAnswers };
    if (message === "type") return accepted({ ...contactAnswers, copies: 1.25 });
    if (message === "scope") return accepted({ ...contactAnswers, extra: "forbidden" });
    if (message === "minimum") return accepted({ ...contactAnswers, regions: [] });
    if (message === "maximum") return accepted({ ...contactAnswers, scale: 2 });
    if (message === "required") return accepted({});
    if (message === "options") return accepted({ ...contactAnswers, language: "unknown" });
    if (message === "pattern") return accepted({ email: "123@example.com" });
    return accepted({ email: "a".repeat(300000) });
  } });
  const names = ["decline", "cancel", "type", "scope", "minimum", "maximum", "required", "options", "pattern", "size"];
  for (const name of names) {
    const form = structuredClone(contactForm);
    form.id = "frm_" + name;
    form.title = name;
    if (name === "options") form.fields[0].custom = false;
    if (name === "pattern") form.fields = [{ key: "email", type: "string", pattern: "^[a-z]+@" }];
    if (name === "size") form.fields = [{ key: "email", type: "string" }];
    state.send("form.created", { form });
  }
  await flush();
  assert.deepEqual(state.answers, []);
  const cancellations = state.calls.filter(call => call.formID);
  assert.deepEqual(cancellations.map(request => request.formID).sort(), names.map(name => "frm_" + name).sort());
  assert(cancellations.every(request => request.answer === undefined && request.sessionID === sessionID));
});

test("forms reject secrets, unsupported metadata, external links, unsafe keys, invalid conditions and excessive sizes before prompting", async context => {
  const asked = [];
  const state = await activeFixture(context, { ask: async request => { asked.push(request); return accepted({}); } });
  const plain = { key: "choice", type: "string" };
  const unsafe = [
    { fields: [{ ...plain, hidden: true, default: "sensitive-marker" }] },
    { fields: [{ ...plain, key: "apiKey" }] },
    { fields: [{ ...plain, title: "Password" }] },
    { fields: [{ ...plain, key: "__proto__" }] },
    { fields: [{ ...plain, key: "constructor" }] },
    { fields: [{ ...plain, key: "x".repeat(257) }] },
    { fields: [{ ...plain, key: "x\n" }] },
    { fields: [{ ...plain, key: "other", type: "external", url: "https://example.invalid/private" }] },
    { fields: [{ ...plain, type: "unknown" }] },
    { fields: [plain, plain] },
    { fields: [{ ...plain, options: Array(2).fill({ label: "same", value: "same" }) }] },
    { fields: [{ ...plain, when: [{ key: "later", op: "eq", value: "yes" }] }] },
    { fields: [plain, { ...plain, key: "later", when: [{ key: "choice", op: "eq", value: false }] }] },
    { fields: [{ ...plain, description: "x".repeat(270000) }] },
    { fields: [plain], metadata: { kind: "env-secret" } },
    { fields: [plain], metadata: { kind: "authentication" } },
    { fields: [plain], metadata: { tool: { messageID: message.assistantMessageID, id: "missing" } } },
  ];
  for (const [index, spec] of unsafe.entries()) {
    state.send("form.created", { form: { sessionID, title: "Form", id: "frm_" + index, ...spec } });
  }
  await flush();
  assert.equal(asked.length, 0);
  assert.equal(state.calls.filter(call => call.formID).length, unsafe.length);
  assert(state.events.some(event => event.type === "extension"));
  assert(!/sensitive-marker|example.invalid/.test(JSON.stringify(state.events)));
});

test("simultaneous questions and permissions withdraw independently, excluding foreign and global forms", async context => {
  const waiting = Promise.withResolvers();
  const asked = [];
  let permissionSignal;
  const state = await activeFixture(context, {
    ask: async (request, signal) => { asked.push({ ...request, signal }); return waiting.promise; },
    approve: async (_, signal) => { permissionSignal = signal; return true; },
  });
  const form = { title: "Question", id: "frm_same", sessionID, fields: [{ key: "choice", type: "string" }] };
  state.send("form.created", { form: { ...form, sessionID: "global" } });
  state.send("form.created", { form: { ...form, sessionID: "ses_foreign" } });
  state.send("form.created", { form });
  state.send("form.created", { form });
  state.send("form.created", { form: { ...form, id: "frm_next" } });
  state.send("permission.asked", { id: form.id, action: "read", resources: ["file"] });
  await flush();
  assert.equal(asked.length, 2);
  assert.notEqual(asked[0].id, asked[1].id);
  assert.equal(state.replies[0].decision, "once");
  state.send("form.replied", { sessionID: "ses_other", id: form.id, answer: { choice: "sensitive-marker" } });
  state.send("form.cancelled", { id: form.id });
  await flush();
  assert(asked[0].signal.aborted);
  assert(!asked[1].signal.aborted);
  assert(!permissionSignal.aborted);
  await state.driver.interrupt();
  assert(asked[1].signal.aborted);
  waiting.resolve(accepted({ choice: "sensitive-marker" }));
  state.send("session.execution.interrupted");
  assert.equal(await state.running, "interrupted");
  assert(!state.answers.length);
  assert(!state.calls.some(call => call.formID === form.id || call.sessionID === "global"));
  assert(!JSON.stringify(state.events).includes("sensitive-marker"));
});

test("tool approval requires an active matching call, nonempty targets and a verifiable edit preview", async context => {
  const approvals = [];
  const state = await activeFixture(context, { approve: async request => { approvals.push(request); return true; } });
  const source = state.call("active", "edit");
  const request = { action: "edit", resources: ["example.txt"], source };
  const files = [{ file: "example.txt", status: "modified", additions: 2, deletions: 1, patch: "+checked" }];
  state.send("permission.asked", { ...request, id: "good", metadata: { files, private: "sensitive-marker" } });
  state.send("permission.asked", { ...request, id: "wrong", source: { ...source, id: "other" } });
  state.send("permission.asked", { ...request, id: "empty", resources: [] });
  state.send("permission.asked", { ...request, id: "blank", resources: [" "] });
  await flush();
  state.send("session.tool.success", { ...message, id: source.id, content: [] });
  state.send("permission.asked", { ...request, id: "late" });
  await flush();
  assert.equal(approvals.length, 1);
  assert.match(approvals[0].detail, /example.txt/);
  assert.match(approvals[0].detail, /\+2.*-1/);
  assert.match(approvals[0].detail, /\+checked/);
  assert(!JSON.stringify(approvals).includes("sensitive-marker"));
  assert.deepEqual(state.replies.filter(reply => reply.decision === "once").map(reply => reply.requestID), ["good"]);
  assert.equal(state.replies.filter(reply => reply.decision === "reject").length, 4);
});

test("model and variant drift cannot redirect a prompt or steer after selection", async context => {
  for (const variant of [true, false]) {
    const state = await activeFixture(context);
    const replacement = { ...model, ...(variant ? { variant: "other" } : { providerID: "another" }) };
    state.client.session.get = async () => ({ ...session, model: replacement });
    const steering = state.driver.steer(input);
    await assert.rejects(steering);
    assert.equal(state.prompts.length, 1);
  }
});

test("a switch must be confirmed by reading back the actual model on every new turn", async context => {
  const state = await activeFixture(context);
  state.send("session.execution.succeeded");
  await state.running;
  state.client.session.get = async () => ({ ...session, model: { ...model, providerID: "other" } });
  const second = state.driver.prompt(input);
  await Promise.race([second.catch(error => error), delay(100)]);
  if (state.prompts.length > 1) await state.driver.close();
  await assert.rejects(second);
  assert.equal(state.prompts.length, 1);
  assert.equal(state.calls.filter(call => call.providerID === model.providerID).length, 2);
});

test("steering needs the matching delivered event even while the server awaits a form", async context => {
  const confirm = Promise.withResolvers();
  const state = await activeFixture(context, { ask: () => confirm.promise });
  let status = "pending";
  const steering = state.driver.steer(input).then(() => status = "delivered", () => status = "rejected");
  const { id } = await state.steered;
  state.send("session.inbox.enqueued", { inboxID: id });
  state.send("session.inbox.delivered", { sessionID: "ses_other", inboxID: id });
  state.send("session.inbox.delivered", { inboxID: "msg_prior" });
  state.send("form.created", { form: {
    sessionID, id: "frm_wait", title: "Choice", fields: [{ key: "value", type: "boolean" }],
  } });
  await flush();
  assert.equal(status, "pending");
  await assert.rejects(state.driver.steer(input));
  confirm.resolve(accepted({ value: false }));
  await flush();
  assert.equal(state.answers[0].answer.value, false);
  state.send("session.inbox.delivered", { inboxID: id });
  assert.equal(await steering, "delivered");
});

test("cancelled, superseded or unconfirmed steering cannot escape into the next turn", async context => {
  for (const action of ["cancel", "interrupt", "end", "end-before-ack"]) {
    const state = await activeFixture(context);
    const ack = Promise.withResolvers();
    if (action === "end-before-ack") {
      const submit = state.client.session.prompt;
      state.client.session.prompt = async request => { await submit(request); return ack.promise; };
    }
    const steering = state.driver.steer(input);
    const { id } = await state.steered;
    const rejected = assert.rejects(steering);
    if (action === "cancel") state.send("session.inbox.cancelled", { inboxID: id });
    if (action === "interrupt") await state.driver.interrupt();
    state.send(action === "interrupt" ? "session.execution.interrupted" : "session.execution.succeeded");
    if (action === "end-before-ack") {
      await flush();
      ack.resolve({ sessionID, id, delivery: "steer" });
    }
    await rejected;
    await Promise.allSettled([state.running]);
    if (action === "end" || action === "interrupt") {
      assert.deepEqual(state.cancelled, [{ sessionID, inboxID: id }]);
    }
    assert.equal(state.prompts.length, 2);
  }
});

test("a delivery immediately followed by a successful terminal event is acknowledged", async context => {
  const state = await activeFixture(context);
  const delivered = state.driver.steer(input);
  const { id } = await state.steered;
  await flush();
  state.send("session.inbox.delivered", { inboxID: id });
  state.send("session.execution.succeeded");
  await delivered;
  assert.equal(await state.running, "completed");
  assert(!state.cancelled.length);
});

test("a delivery without an HTTP acknowledgement cannot wait past the terminal event", async context => {
  const state = await activeFixture(context);
  const deferred = Promise.withResolvers();
  const submit = state.client.session.prompt;
  state.client.session.prompt = async payload => { await submit(payload); return deferred.promise; };
  const delivery = state.driver.steer(input).then(() => "accepted", () => "rejected");
  const { id } = await state.steered;
  state.send("session.inbox.delivered", { inboxID: id });
  state.send("session.execution.succeeded");
  await state.running;
  await flush();
  const result = await Promise.race([delivery, Promise.resolve("still waiting")]);
  deferred.resolve({ sessionID, id, delivery: "steer" });
  assert.equal(result, "rejected");
});

test("tool completion and external replies withdraw their own question without reusing a stale answer", async context => {
  const waiting = Promise.withResolvers();
  const signals = [];
  const state = await activeFixture(context, {
    ask: async (_, signal) => { signals.push(signal); return waiting.promise; },
  });
  const source = state.call("call-q1", "question");
  const form = {
    sessionID, id: "frm_one", title: "Question", fields: [{ key: "q0", type: "string" }],
  };
  state.send("form.created", { form: { ...form, metadata: { kind: "question", tool: source } } });
  state.send("form.created", { form: { ...form, id: "frm_two" } });
  state.send("form.created", { form: { ...form, id: "frm_three" } });
  await flush();
  assert.equal(signals.length, 3);
  state.send("session.tool.failed", { ...message, id: source.id });
  state.send("form.replied", { id: "frm_two", answer: { q0: "sensitive-marker" } });
  await flush();
  assert(signals[0].aborted && signals[1].aborted && !signals[2].aborted);
  await state.driver.interrupt();
  state.send("session.execution.interrupted");
  assert.equal(await state.running, "interrupted");
  waiting.resolve(accepted({ q0: "late" }));
  await flush();
  assert(!state.answers.length);
  assert.deepEqual(state.calls.filter(call => call.formID).map(call => call.formID).sort(), ["frm_one", "frm_three"]);
  assert(!JSON.stringify(state.events).includes("sensitive-marker"));
});

test("an approval is invalid after its native step ends even without a tool result", async context => {
  const waiting = Promise.withResolvers();
  let pending;
  const state = await activeFixture(context, {
    approve: async (_, signal) => { pending = signal; return waiting.promise; },
  });
  const source = state.call("call-stale", "edit");
  const request = { action: "edit", resources: ["path"], source };
  state.send("permission.asked", { id: "valid", ...request });
  await flush();
  state.send("session.step.ended", { ...message, tokens });
  await flush();
  assert(pending.aborted);
  waiting.resolve(true);
  state.send("permission.asked", { id: "stale", ...request });
  await flush();
  assert.deepEqual(state.replies, [{ sessionID, requestID: "stale", decision: "reject" }]);
});

test("same message and tool IDs in parent and child cannot cross-authorize or overwrite each other", async context => {
  const state = await activeFixture(context, { approve: async () => true });
  state.send("session.created", { sessionID: "ses_child", parentID: sessionID, location: { directory: cwd } });
  const parent = state.call("tool", "edit");
  const childMessage = { ...message, sessionID: "ses_child", model };
  state.send("session.step.started", childMessage);
  const child = state.call("tool", "read", childMessage);
  state.send("permission.asked", { sessionID, id: "same", source: parent, action: "edit", resources: ["parent"] });
  state.send("permission.asked", {
    sessionID: "ses_child", id: "same", source: child, action: "read", resources: ["child"],
  });
  await until(() => state.replies.length >= 2);
  assert.equal(state.replies.length, 2);
  assert(state.replies.every(reply => reply.decision === "once"));
  const tools = state.events.filter(event => event.type === "tool");
  assert.equal(new Set(tools.map(tool => tool.id)).size, 2);
});

test("a previously settled interaction never reopens on a late creation event", async context => {
  const decisions = [];
  const state = await activeFixture(context, {
    approve: async request => { decisions.push(request); return true; },
    ask: async request => { decisions.push(request); return accepted({}); },
  });
  state.send("permission.replied", { requestID: "per_stale" });
  state.send("form.cancelled", { id: "frm_stale" });
  state.send("permission.asked", { id: "per_stale", action: "edit", resources: ["fixture"] });
  state.send("form.created", { form: {
    sessionID, id: "frm_stale", title: "Question", fields: [{ key: "stale", type: "string" }],
  } });
  await flush();
  assert.equal(decisions.length, 0);
  assert.equal(state.replies.length, 0);
  assert.equal(state.answers.length, 0);
});

test("interrupting a plugin form during the first read still cancels it exactly once", async context => {
  const state = await activeFixture(context,{ask: async () => assert.fail("withdrawn form was shown")});
  const received = Promise.withResolvers();
  const late = Promise.withResolvers();
  state.client.session.form.get = async () => {
    received.resolve();
    return late.promise;
  };
  const form = { sessionID, id: "frm_slow", title: "Question", fields: [{ type: "boolean", key: "option" }] };
  state.send("form.created", { form });
  await received.promise;
  await state.driver.interrupt();
  late.resolve({ ...form, state: { status: "pending" } });
  state.send("session.execution.interrupted");
  assert.equal(await state.running, "interrupted");
  await flush();
  assert.deepEqual(state.calls.filter(call => call.formID), [{ sessionID, formID: form.id }]);
  assert.equal(state.answers.length, 0);
});

test("resumed OpenCode variant is visible and choosing default clears the prior override", async context => {
  const state = fixture();
  const high = { providerID: model.providerID, id: model.id, variant: "high" };
  await state.client.session.switchModel({ model: high });
  const driver = await state.open({ sessionId: sessionID });
  context.after(() => driver.close());
  assert.equal(driver.openCode.variant, "high");
  assert.equal(driver.effort, null);
  const result = driver.prompt({ ...input, variant: null });
  await state.submitted;
  const selected = await state.client.session.get();
  state.start();
  state.send("session.execution.succeeded");
  assert.equal(await result, "completed");
  assert.equal(selected.model.variant, undefined);
});

test("OpenCode replays native inline file bytes without dereferencing paths", async () => {
  const state = fixture();
  state.client.message.list = async () => ({data:[{
    id:"msg_with_media",type:"user",text:"caption",files:[
      {mime:"image/png",data:"AQID",source:{type:"inline"}},
      {mime:"image/jpeg",uri:"file:///not-allowed.jpg"},
    ],
  }],cursor:{}});
  const driver = await state.open({sessionId:sessionID});
  assert.deepEqual(driver.history[0].content[0], {type:"image",mimeType:"image/png",data:"AQID"});
  assert.equal(driver.history[0].content.at(-1).text,"caption");
  assert(!JSON.stringify(driver.history).includes("not-allowed"));
  await driver.close();
});

test("corrected final text and reasoning replace the exact streamed part", async context => {
  const state = fixture();
  const driver = await state.open();
  context.after(() => driver.close());
  const pending = driver.prompt(input);
  await state.submitted;
  state.start();
  for (const kind of ["text", "reasoning"]) {
    state.send("session." + kind + ".delta", { ...message, delta: "draft" });
    state.send("session." + kind + ".ended", { ...message, text: kind === "text" ? "fixed" : "" });
  }
  state.send("session.execution.succeeded");
  assert.equal(await pending, "completed");
  const corrections = state.events.filter(event => event.type === "snapshot");
  assert.deepEqual(corrections.map(({ id, text, thought }) => [id, text, thought]), [
    ["msg_assistant:text:0", "fixed", false],
    ["msg_assistant:thought:0", "", true],
  ]);
});

test("long tool previews bound the payload and retain the result at the end", async context => {
  const state = fixture();
  const driver = await state.open();
  context.after(() => driver.close());
  const pending = driver.prompt(input);
  await state.submitted;
  state.start();
  state.call("tool1", "bash");
  state.send("session.tool.success", { ...message, id: "tool1",
    content: [{ type: "text", text: "START" + "🧪".repeat(35000) + "TEST PASS" }] });
  state.send("session.execution.succeeded");
  assert.equal(await pending, "completed");
  const preview = state.events.filter(event => event.type === "tool").at(-1).output;
  assert(preview.length <= 65536 && preview.isWellFormed());
  assert(preview.startsWith("START") && preview.includes("…") && preview.endsWith("TEST PASS"));
});

test("OpenCode distinguishes literal default, provider-specific speeds and resetting a variant", async context => {
  const state = fixture();
  state.server.version = "2.6.7";
  const speed = { base: model.id, id: "long-batch", faster: false };
  const primary = { ...model, modelID: "upstream", variants: [{ id: "default" }, { id: "unknown" }],
    experimental: { defaultVariant: "unknown" } };
  state.client.model.list = async () => ({ data: [
    primary,
    { ...model, id: "slow", experimental: { speed } },
    { ...model, id: "fast", providerID: "other", experimental: { speed } },
    { ...model, id: "unused", type: "video" },
  ] });
  state.client.agent.list = async () => ({ data: [
    { id: "plan", name: "Plan", mode: "primary", hidden: false },
    { id: "private", name: "Private", mode: "all", hidden: true },
    { id: "child", name: "Child", mode: "subagent", hidden: false },
  ] });
  const submitted = [];
  const driver = await state.open({ onSubmitted: id => submitted.push(id) });
  context.after(() => driver.close());
  assert.equal(driver.deferStart, true);
  assert.equal(driver.models[0].modelID, "upstream");
  assert.equal(driver.models[0].defaultVariant, "unknown");
  assert.equal(driver.models[0].contextWindow, 8192);
  assert.deepEqual(driver.models[1].speed, speed);
  assert.equal(driver.models[2].speed, undefined);
  assert.deepEqual(driver.openCode.agents, [{ id: "plan", name: "Plan" }]);
  assert.equal(driver.models.length, 3);
  for (const agent of ["private", "child", "missing"]) {
    await assert.rejects(driver.prompt({ ...input, variant: "default", agent }));
  }
  assert.deepEqual(submitted, []);
  const running = driver.prompt({ ...input, variant: "default", agent: "plan" });
  await state.submitted;
  assert.deepEqual(submitted, [state.prompts[0].id]);
  assert.deepEqual(await state.client.session.get(), { ...session, agent: "plan", model: {
    id: model.id, providerID: model.providerID, variant: "default",
  } });
  const confirmed = state.events.filter(event => event.type === "configuration").at(-1);
  assert.equal(confirmed.variant, "default");
  assert.equal(confirmed.state, "confirmed");
  state.start();
  state.send("session.execution.succeeded");
  assert.equal(await running, "completed");
});

test("a partial Agent switch cannot submit the draft after a rejected model write", async context => {
  const state = fixture();
  const submitted = [];
  state.client.session.switchModel = async () => { throw new Error("private"); };
  const driver = await state.open({ onSubmitted: id => submitted.push(id) });
  context.after(() => driver.close());
  await assert.rejects(driver.prompt({ ...input, agent: "build" }));
  assert.equal(state.prompts.length, 0);
  assert.equal(submitted.length, 0);
  const result = state.events.filter(event => event.type === "configuration").at(-1);
  assert.equal(result.agent, "build");
  assert.equal(result.variant, null);
  assert.equal(result.state, "rejected");
  assert(!state.server.signal.aborted);
});

test("a replaced patch or resource cannot reuse the user's decision", async context => {
  for (const replacement of ["patch", "resource"]) {
    const decision = Promise.withResolvers();
    const state = await activeFixture(context, { approve: () => decision.promise });
    const request = { sessionID, id: "replace", action: "edit", resources: ["file"],
      metadata: { files: [{ file: "file", additions: 1, deletions: 0, patch: "+ok" }] } };
    state.send("permission.asked", request);
    await flush();
    const changed = structuredClone(request);
    if (replacement === "patch") changed.metadata.files[0].patch = "+different";
    else changed.resources = ["another"];
    state.permissions.set(sessionID + ":replace", changed);
    decision.resolve(true);
    await flush();
    assert(!state.replies.some(reply => reply.decision === "once"));
  }
});

test("a parent id alone does not admit another project's or an older child's activity", async context => {
  const state = await activeFixture(context, { approve: () => assert.fail("foreign approval") });
  for (const target of ["ses_foreign", "ses_old"]) {
    state.send("session.created", { sessionID: target, parentID: sessionID, location: { directory: cwd } });
    if (target === "ses_old") state.children.get(target).parentID = "ses_other";
    else state.children.get(target).projectID = "elsewhere";
    const child = { sessionID: target, assistantMessageID: "msg_child", model };
    state.send("session.step.started", child);
    const source = state.call("foreign", "read", child);
    state.send("permission.asked", { sessionID: target, id: "permission", action: "read", resources: ["file"], source });
  }
  await flush();
  assert(!state.events.some(event => event.type === "tool"));
  assert.deepEqual(state.replies, []);
});

async function until(condition) {
  for (let count = 0; count < 200; count++) {
    if (condition()) return;
    await delay(5);
  }
  assert.fail("Timed out waiting for OpenCode state");
}

test("gaps, duplicate connections and overflow catch up exactly once from the owned log", async context => {
  for (const fault of ["gap", "reconnect", "overflow", "close"]) {
    const notices = [], order = [];
    const state = fixture();
    const ide = {
      name: "fixture_ide",
      begin: ({ id }) => notices.push(["begin", id]),
      suspend: () => notices.push(["suspend"]),
      end: () => notices.push(["end"]),
      close: async () => notices.push(["close"]),
      observe: event => order.push("observe " + event.type),
    };
    const driver = await state.open({
      connectIde: async () => ide, emit: event => {
        state.events.push(event);
        if (event.type === "tool") order.push("project " + event.raw.type);
      },
    });
    context.after(() => driver.close());
    assert(driver.capabilities.includes("ide-read"));
    assert.equal(driver.openCode.ideToolName, ide.name);
    const running = driver.prompt(input);
    const outcome = Promise.allSettled([running]);
    await state.submitted;
    state.start();
    state.call("visible", "fixture_ide");
    state.send("session.tool.success", { ...message, id: "visible", content: [] });
    state.send("session.text.delta", { ...message, delta: "initial" });
    await flush();
    const call = order.indexOf("observe session.tool.called");
    assert(call > 0 && order[call - 1] === "project session.tool.called");
    const hidden = { missing: true };
    state.send("session.tool.input.started", { ...message, name: "fixture_ide", id: "missed" }, hidden);
    state.send("session.tool.called", { ...message, id: "missed", input: {}, executed: false }, hidden);
    state.send("session.tool.success", { ...message, id: "missed", content: [{ type: "text", text: "found" }] }, hidden);
    state.send("session.text.ended", { ...message, text: "complete" }, hidden);
    state.send("session.step.ended", { ...message, tokens, cost: 0.5 }, hidden);
    if (fault === "close") state.disconnect();
    else if (fault === "gap") state.send("session.renamed");
    else state.send(fault === "reconnect" ? "server.connected" : "server.overflow");
    await until(() => notices.filter(([name]) => name === "begin").length === 2);
    state.send("session.execution.succeeded");
    assert.equal((await outcome)[0].value, "completed");
    assert.deepEqual(state.events.filter(event => event.type === "snapshot").map(event => event.text), ["complete"]);
    assert.equal(state.events.filter(event => event.output === "found").length, 1);
    assert.equal(order.filter(item => item === "observe session.tool.called").length, 1);
    assert.deepEqual(notices.map(([name]) => name), ["begin", "suspend", "begin", "end"]);
    assert.equal(state.prompts.length, 1);
    assert(state.events.some(event => event.type === "delivery" && event.state === "reconciling"));
    assert.equal(state.events.filter(event => event.type === "accounting" && event.costUsd === 0.5).length, 1);
    await driver.close();
    assert.deepEqual(notices.at(-1), ["close"]);
  }
});

test("an HTTP acknowledgement is neither admission to the inbox nor proof of delivery", async context => {
  const state = fixture();
  const driver = await state.open();
  context.after(() => driver.close());
  const running = driver.prompt(input);
  const status = () => state.events.filter(event => event.type === "delivery").map(event => event.state);
  await state.submitted;
  await flush();
  const before = status();
  const { id } = state.prompts[0];
  state.send("session.inbox.enqueued", { inboxID: id });
  state.send("session.execution.started");
  await flush();
  const queued = status();
  state.send("session.inbox.delivered", { inboxID: id });
  state.send("session.execution.succeeded");
  assert.equal(await running, "completed");
  assert.deepEqual(before, ["submitted"]);
  assert.deepEqual(queued, ["submitted", "queued"]);
  assert.deepEqual(status(), ["submitted", "queued", "delivered"]);
});

test("an undeclared default sentinel from OpenCode restores an empty variant", async context => {
  const state = fixture();
  await state.client.session.switchModel({ model: { providerID: model.providerID, id: model.id, variant: "default" } });
  const driver = await state.open({ sessionId: sessionID });
  context.after(() => driver.close());
  assert.equal(driver.openCode.variant, null);
  const running = driver.prompt({ ...input, variant: null });
  await state.submitted;
  state.start();
  state.send("session.execution.succeeded");
  assert.equal(await running, "completed");
  assert.equal(state.calls.filter(call => call.providerID).length, 1);
});

test("a title gap restores only the unobserved, running root IDE call verified by history", async context => {
  const begins = [];
  const ide = {
    name: "fixture_ide", begin: value => begins.push(value), suspend() {}, end() {}, observe() {}, async close() {},
  };
  const state = await activeFixture(context, { connectIde: async () => ide });
  state.call("seen", ide.name);
  await flush();
  const id = state.prompts[0].id;
  state.client.message.list = async () => ({ data: [
    { type: "user", id, text: "fixture" },
    { type: "assistant", id: message.assistantMessageID, model, content: [
      { type: "tool", id: "seen", name: ide.name, state: { status: "completed", input: {}, content: [] } },
      { type: "tool", id: "waiting", name: ide.name, executed: false, state: { status: "running", input: {} } },
    ] },
  ], cursor: {} });
  const log = state.logs.get(sessionID);
  state.client.session.log = async function* () {
    yield { type: "log.synced", aggregateID: sessionID, seq: log.length - 1 };
  };
  state.send("session.usage.recorded", { tokens }, { missing: true });
  state.send("session.renamed");
  await until(() => begins.length === 2);
  assert.deepEqual(begins[1].calls, [{ id: "waiting", name: ide.name, assistantMessageID: message.assistantMessageID, input: {} }]);
  assert.equal(state.calls.filter(call => call === "subscribe").length, 1);
  state.send("session.execution.succeeded");
  assert.equal(await state.running, "completed");
});

test("an OpenCode title gap preserves a running code call's agent and input once without exposing results", async context => {
  const begins = [];
  const ide = {
    name: "luma0123456789abcd_luma_project_overview_v1", codeName: "luma0123456789abcd_luma_code_v1",
    begin: value => begins.push(value), suspend() {}, end() {}, observe() {}, async close() {},
  };
  const state = fixture();
  const driver = await state.open({ connectIde: async () => ide });
  const running = driver.prompt({ ...input, agent: "build" });
  context.after(async () => {
    await driver.close();
    await Promise.allSettled([running]);
  });
  await state.submitted;
  state.start();
  const args = { action: "selection" };
  const id = state.prompts[0].id;
  state.client.message.list = async () => ({ data: [
    { type: "user", id, text: "fixture" },
    { type: "assistant", id: message.assistantMessageID, model, agent: "build", content: [
      { type: "tool", id: "waiting", name: ide.codeName, executed: false, state: { status: "running", input: args } },
    ] },
  ], cursor: {} });
  const log = state.logs.get(sessionID);
  state.client.session.log = async function* () {
    yield { type: "log.synced", aggregateID: sessionID, seq: log.length - 1 };
  };
  for (const count of [2, 3]) {
    state.send("session.usage.recorded", { tokens }, { missing: true });
    state.send("session.renamed");
    await until(() => begins.length === count);
  }
  assert.equal(begins[1].agent, "build");
  assert.deepEqual(begins[1].calls, [{
    id: "waiting", name: ide.codeName, assistantMessageID: message.assistantMessageID, input: args, agent: "build",
  }]);
  assert.deepEqual(begins[2].calls, []);
  state.send("session.tool.success", { ...message, id: "waiting", content: [{ type: "text", text: "private-marker" }] });
  state.send("session.execution.succeeded");
  assert.equal(await running, "completed");
  assert.doesNotMatch(JSON.stringify(state.events), /private-marker/);
});

test("workspace limits require a supported, signed-in OpenCode integration and stable identity", async context => {
  const meter = { percent: 45.5, resetsAt: 1770000000000, limited: false };
  const budget = { limit: 24.5, spent: 6.25, per: "set", scope: "combined", coverage: "models", shared: true,
    resetsAt: 1780000000000 };
  for (const scenario of ["available", "thirdParty", "null", "unauthorized", "unsupported", "switched", "malformed"]) {
    const state = fixture();
    const providerID = scenario === "thirdParty" ? "fixture" : "opencode-go";
    const selected = { ...model, providerID };
    const location = { directory: cwd };
    if (scenario === "unsupported") state.server.version = "2.5.0";
    state.client.model.list = async () => ({ location, data: [selected] });
    state.client.model.default = async () => ({ location, data: selected });
    let identity = "sensitive-marker";
    state.client.integration = { get: async () => ({ location, data: { id: providerID, connections:
      scenario === "unauthorized" ? [] : [{ type: "credential", id: identity, method: "oauth" }] } }) };
    let reads = 0;
    state.client.usage = { limits: async () => {
      reads++;
      if (scenario === "switched") identity += "changed";
      return { location, data: scenario === "null" ? null : {
        workspace: { id: "sensitive-marker", usageURL: "sensitive-marker" },
        go: { rolling: meter, weekly: meter, monthly: scenario === "malformed" ? { ...meter, percent: -1 } : meter },
        budgets: [{ ...budget, id: "sensitive-marker", models: [{ name: "sensitive-marker" }] }],
      } };
    } };
    const driver = await state.open();
    context.after(() => driver.close());
    const { limitScope, limits } = driver.openCode;
    assert(!JSON.stringify(driver.openCode).includes("sensitive-marker"));
    if (["thirdParty", "unsupported", "unauthorized"].includes(scenario)) {
      assert.equal(limitScope, scenario);
      assert.equal(reads, 0);
    } else {
      assert.equal(reads, 1);
    }
    if (scenario === "available") {
      assert.equal(limitScope, "workspace");
      assert.deepEqual(limits, { go: { rolling: meter, weekly: meter, monthly: meter }, budgets: [budget] });
      const running = driver.prompt({ ...input, model: driver.model });
      await state.submitted;
      state.start();
      state.send("session.step.ended", { ...message, tokens, cost: 0.01 });
      state.send("session.execution.succeeded");
      assert.equal(await running, "completed");
      const accounting = state.events.filter(event => event.type === "accounting");
      assert.equal(accounting[0].costUsd, 0.01);
      assert.equal(accounting[0].cacheRead, 1);
      assert.equal(accounting[0].cacheWrite, 2);
      assert.equal(accounting[0].reasoning, 3);
      assert.deepEqual(accounting.at(-1).limits, limits);
      assert.equal(reads, 3);
    } else {
      assert.equal(limits, null);
    }
  }
});

test("slash collisions require an explicit command or skill, never fall through to free text", async context => {
  const state = fixture();
  state.client.command.list = async () => ({ data: [{ name: "review", description: "Native review" }] });
  const command = Promise.withResolvers();
  state.client.session.command = async payload => { command.resolve(payload); };
  const driver = await state.open();
  context.after(() => driver.close());
  const send = text => driver.prompt({ ...input, content: [{ type: "text", text }] });
  assert.deepEqual(driver.commands.map(item => item.name).sort(), ["command:review", "compact", "skill:review"]);
  await assert.rejects(send("/review files"));
  assert.equal(state.prompts.length, 0);
  const running = send("/command:review   files");
  assert.deepEqual(await command.promise, { sessionID, name: "review", text: "files", files: [] });
  state.send("session.inbox.enqueued", { inboxID: "msg_command", item: { type: "user" } });
  state.send("session.execution.started");
  state.send("session.inbox.delivered", { inboxID: "msg_command" });
  state.send("session.execution.succeeded");
  assert.equal(await running, "completed");
  const skill = send("/skill:review files");
  await state.submitted;
  assert.deepEqual(state.prompts[0].skills, [{ id: "skill-review" }]);
  state.start();
  state.send("session.execution.succeeded");
  assert.equal(await skill, "completed");
});

test("disconnect suspends forms without cancelling them, stale answers cannot race rediscovery", async context => {
  const confirmations = [];
  const state = await activeFixture(context, {
    async ask(_, signal) {
      const result = Promise.withResolvers();
      confirmations.push({ signal, ...result });
      return result.promise;
    },
  });
  const form = { sessionID, id: "frm_disconnect", title: "Question", fields: [{ key: "choice", type: "boolean" }] };
  state.send("form.created", { form });
  await until(() => confirmations.length === 1);
  state.disconnect();
  await until(() => confirmations.length === 2);
  assert(confirmations[0].signal.aborted);
  assert(!state.calls.some(call => call.formID === form.id));
  confirmations[0].resolve(accepted({ choice: false }));
  confirmations[1].resolve(accepted({ choice: true }));
  await until(() => state.answers.length > 0);
  assert.deepEqual(state.answers, [{ sessionID, formID: form.id, answer: { choice: true } }]);
  state.send("session.execution.succeeded");
  assert.equal(await state.running, "completed");
});

test("wrong location, project or aggregate never supplies text or authority, a real move invalidates the driver", async context => {
  const state = await activeFixture(context);
  const outcome = Promise.allSettled([state.running]);
  for (const event of [
    { location: { directory: dirname(cwd) } },
    { durable: { aggregateID: "ses_elsewhere", seq: 1 } },
  ]) {
    state.send("session.text.delta", { ...message, delta: "sensitive-marker" }, event);
  }
  state.send("session.text.delta", { ...message, projectID: "elsewhere", delta: "sensitive-marker" });
  state.send("session.moved", { location: { directory: dirname(cwd) }, projectID: "other" });
  await flush();
  const moved = state.server.signal.aborted;
  if (!moved) await state.driver.close();
  await outcome;
  assert.equal(moved, true);
  assert(!JSON.stringify(state.events).includes("sensitive-marker"));
});

test("an expired or changed identity revokes IDE capability and never repeats a write", async context => {
  const notices = [];
  const state = await activeFixture(context, {
    connectIde: async () => ({
      name: "fixture_ide", begin() {}, observe() {}, suspend: () => notices.push("suspend"),
      end: () => notices.push("end"), close: async () => notices.push("close"),
    }),
  });
  state.send("credential.switched", { integrationID: model.providerID, credentialID: "sensitive-marker" });
  await assert.rejects(state.running);
  assert.deepEqual(notices, ["suspend", "end", "close"]);
  assert.equal(state.events.filter(event => event.type === "accounting").at(-1).limits, null);
  assert.equal(state.prompts.length, 1);
  assert(!JSON.stringify(state.events).includes("sensitive-marker"));
});

test("a delivered message can reach the terminal state while disconnected even if log only has a watermark", async context => {
  const state = await activeFixture(context);
  const id = state.prompts[0].id;
  const assistant = { type: "assistant", id: message.assistantMessageID, model,
    content: [{ type: "text", text: "restored text" }] };
  const history = [{ type: "user", id, text: "hello" }, assistant];
  state.client.message.list = async () => ({ data: history, cursor: {} });
  state.client.session.log = async function* () {
    yield { type: "log.synced", aggregateID: sessionID, seq: state.logs.get(sessionID).length - 1 };
  };
  state.send("session.text.ended", { ...message, text: "restored text" }, { missing: true });
  state.send("session.renamed");
  await until(() => state.events.filter(event => event.state === "delivered").length > 1);
  state.send("session.step.ended", { ...message, tokens });
  state.send("session.execution.succeeded");
  assert.equal(await state.running, "completed");
  assert.equal(state.events.filter(event => event.type === "text").map(event => event.text).join(""), "restored text");
});

test("unexpected log markers cannot complete a task and no prompt is replayed", async context => {
  const state = await activeFixture(context);
  state.client.session.log = async function* () {
    yield { type: "log.synced", aggregateID: "ses_other", seq: 123 };
  };
  state.send("session.step.ended", { ...message, tokens }, { missing: true });
  state.send("session.execution.succeeded");
  await assert.rejects(state.running);
  assert.equal(state.prompts.length, 1);
  assert.equal(state.events.filter(event => event.type === "delivery").at(-1).state, "unconfirmed");
});

test("slow event cleanup cannot leave approvals, forms or IDE reads live after a gap, terminal or identity error", async context => {
  for (const fault of ["close", "server.connected", "server.overflow", "session.execution.succeeded",
    "credential.switched", "session.moved"]) {
    const state = fixture();
    const returning = Promise.withResolvers();
    const release = Promise.withResolvers();
    const decision = Promise.withResolvers();
    const answer = Promise.withResolvers();
    const signals = [], notices = [];
    const subscribe = state.client.event.subscribe;
    state.client.event.subscribe = options => {
      const iterator = subscribe(options)[Symbol.asyncIterator]();
      return {
        [Symbol.asyncIterator]() { return this; },
        next: () => iterator.next(),
        async return() {
          returning.resolve();
          await release.promise;
          return iterator.return();
        },
      };
    };
    const driver = await state.open({
      approve: (_, signal) => { signals.push(signal); return decision.promise; },
      ask: (_, signal) => { signals.push(signal); return answer.promise; },
      connectIde: async () => ({
        name: "fixture_ide", begin: () => notices.push("begin"), observe() {},
        suspend: () => notices.push("suspend"), end: () => notices.push("end"), async close() {},
      }),
    });
    const result = Promise.allSettled([driver.prompt(input)]);
    context.after(async () => {
      release.resolve();
      await driver.close();
      await result;
    });
    await state.submitted;
    state.start();
    state.send("permission.asked", { id: "slow", action: "read", resources: ["fixture"] });
    state.send("form.created", { form: {
      id: "frm_slow", sessionID, title: "Question", fields: [{ type: "boolean", key: "choice" }],
    } });
    await until(() => signals.length === 2);
    if (fault === "close") state.disconnect();
    else state.send(fault, { integrationID: model.providerID });
    await returning.promise;
    decision.resolve(true);
    answer.resolve(accepted({ choice: true }));
    await flush();
    assert(signals.every(signal => signal.aborted), fault);
    assert.equal(notices.at(-1), fault === "session.execution.succeeded" ? "end" : "suspend", fault);
    assert.deepEqual(state.answers, []);
    assert.deepEqual(state.replies, []);
    assert(!state.calls.some(call => call.formID === "frm_slow"));
    state.forms.clear();
    state.permissions.clear();
    release.resolve();
    if (["credential.switched", "session.moved"].includes(fault)) {
      assert.equal((await result)[0].status, "rejected");
      assert.equal(state.calls.filter(call => call === "subscribe").length, 1);
    } else {
      if (fault !== "session.execution.succeeded") {
        await until(() => notices.filter(item => item === "begin").length === 2);
        state.send("session.execution.succeeded");
      }
      assert.equal((await result)[0].value, "completed");
    }
  }
});

test("a live root step ending without a tool result deactivates the IDE call immediately", async context => {
  for (const type of ["session.step.ended", "session.step.failed"]) {
    const observed = [];
    const state = await activeFixture(context, {
      connectIde: async () => ({
        name: "fixture_ide", begin() {}, suspend() {}, end() {}, async close() {},
        observe: event => observed.push(event),
      }),
    });
    state.call("fixture_ide_call", "fixture_ide");
    state.send(type, { ...message, sessionID: "ses_other" });
    const terminal = state.send(type, { ...message });
    await flush();
    assert.deepEqual(observed.filter(event => event.type === type), [terminal]);
    state.send("session.execution.succeeded");
    assert.equal(await state.running, "completed");
  }
});

test("public identity changes before submission and on both sides of a disconnected snapshot cannot inherit a turn", async context => {
  for (const change of ["before", "disconnected", "during", "removed", "expired"]) {
    const state = fixture();
    const notices = [], submissions = [];
    let connection = { type: "credential", method: "oauth", id: "private-id", experimental: { identity: "private-account" } };
    state.client.integration = { get: async ({ location, integrationID }) => ({
      location, data: { id: integrationID, connections: connection ? [connection] : [] },
    }) };
    state.client.credential = { list: () => assert.fail("credential values must never be requested") };
    const driver = await state.open({
      onSubmitted: id => submissions.push(id),
      connectIde: async () => ({
        name: "fixture_ide", begin: () => notices.push("begin"), observe() {},
        suspend: () => notices.push("suspend"), end() {}, async close() {},
      }),
    });
    if (change === "before") connection = { ...connection, id: "new-id" };
    const outcome = Promise.allSettled([driver.prompt(input)]);
    context.after(async () => { await driver.close(); await outcome; });
    await Promise.race([state.submitted, outcome]);
    if (change === "before") {
      assert.deepEqual(submissions, []);
    } else {
      state.start();
      await flush();
      if (change === "disconnected") connection = { ...connection, id: "new-id" };
      if (change === "removed") connection = undefined;
      if (change === "expired") connection = { ...connection, status: { status: "needs_auth" } };
      if (change === "during") state.client.permission.list = async () => {
        connection = { ...connection, experimental: { identity: "new-account" } };
        return [];
      };
      state.disconnect();
      await until(() => state.server.signal.aborted || notices.filter(value => value === "begin").length > 1);
      assert.equal(notices.filter(value => value === "begin").length, 1);
      assert.equal(state.calls.filter(call => call === "subscribe").length, 2);
      assert.equal(submissions.length, 1);
    }
    assert.equal((await outcome)[0].status, "rejected");
    assert.equal(state.server.signal.aborted, true);
    assert.equal(state.events.filter(event => event.type === "accounting").at(-1).limitScope, "unauthorized");
    assert(!/private-id|private-account|new-account|new-id/.test(JSON.stringify(state.events)));
  }
});

test("a refused submission or subscription cannot be retried as a network gap", async context => {
  for (const error of [{ _tag: "UnauthorizedError" }, { _tag: "ForbiddenError" }]) {
    for (const channel of ["submit", "subscribe"]) {
      const state = fixture();
      let requests = 0;
      if (channel === "submit") {
        state.client.session.prompt = async () => { requests++; throw error; };
      } else {
        state.client.event.subscribe = () => ({
          async *[Symbol.asyncIterator]() { requests++; throw error; },
        });
      }
      const driver = await state.open();
      context.after(() => driver.close());
      await assert.rejects(driver.prompt(input));
      assert.equal(requests, 1);
      assert.equal(state.calls.filter(call => call === "subscribe").length, channel === "submit" ? 1 : 0);
      assert.equal(state.server.signal.aborted, true);
      assert.equal(state.events.filter(event => event.type === "accounting").at(-1).limits, null);
    }
  }
});

test("borrowed OpenCode services are never stopped or given a temporary MCP registration", async () => {
  const state = fixture();
  state.server.owned = false;
  let registrations = 0;
  const driver = await state.open({ connectIde() { registrations++; } });
  await driver.close();
  assert.equal(registrations, 0);
  assert.equal(state.server.signal.aborted, false);
  await diagnose({ cwd }, state.server);
  assert.equal(state.server.signal.aborted, false);
  await assert.rejects(state.open({ sessionId: "invalid" }));
  assert.equal(state.server.signal.aborted, false);
  await state.server.close();
});
