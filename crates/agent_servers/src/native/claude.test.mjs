import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import test, { beforeEach } from "node:test";
import { setImmediate as nextTick, setTimeout as delay } from "node:timers/promises";
import { createDriver, diagnose } from "./claude.mjs";

const placeholder = "synthetic-fixture-value";
const cwd = await realpath(process.cwd());
const content = [{ type: "text", text: "fixture" }];
const ideTool = {
  type: "function", name: "luma_project_overview_v1", description: "Read the IDE index count.",
  inputSchema: { type: "object", properties: {}, additionalProperties: false },
};
const ideName = `mcp__luma__${ideTool.name}`;
const codeTool = {
  type: "function", name: "luma_code_v1", description: "Work with the shared selection.",
  inputSchema: { type: "object", properties: {
    action: { type: "string" }, reference: { type: "string" }, value: { type: "string" },
  }, additionalProperties: false, required: ["action"] },
};
const codeName = `mcp__luma__${codeTool.name}`;

beforeEach(async context => {
  const config = await mkdtemp(join(tmpdir(), "luma-claude-test-"));
  process.env.CLAUDE_CONFIG_DIR = config;
  process.env.ANTHROPIC_API_KEY = placeholder;
  // The CLI may finish flushing its private cache just after Query.close().
  context.after(() => rm(config, { recursive: true, maxRetries: 5 }));
});

function fixture(context) {
  const events = [];
  const selections = [];
  const account = { apiKeySource: "ANTHROPIC_API_KEY", apiProvider: "firstParty", tokenSource: "none" };
  const init = { account, claude_code_version: "fixture" };
  const runtime = Object.assign(new Readable({ objectMode: true, read() {} }), {
    initializationResult: async () => init,
    accountInfo: async () => account,
    supportedAgents: async () => [{ name: "Explore", description: "Do not forward this" }],
    mcpServerStatus: async () => [{ name: "luma", source: "sdk", status: "connected", config: { env: { hidden: "private" } } }],
    supportedCommands: async () => [
      { name:"compact", description:"Summarize" }, { name:"login", description:"Account" },
    ],
    supportedModels: async () => [
      { value: "default", displayName: "Default", supportsImages: true, supportsEffort: true, supportedEffortLevels: ["low", "max"] },
      { value: "other", displayName: "Other", supportsFastMode: true },
    ],
    setModel: async () => {},
    setPermissionMode: async mode => ({ mode }),
    applyFlagSettings: async settings => selections.push(settings),
    interrupt: async () => ({ still_queued: [] }),
    close: () => runtime.push(null),
  });
  const sdk = {
    tool: (name, description, inputSchema, handler, options) => ({ name, description, inputSchema, handler, options }),
    createSdkMcpServer({ name, tools }) {
      sdk.handler = tools[0].handler;
      sdk.code = tools.find(tool => tool.name === codeTool.name);
      return { type: "sdk", name, instance: {} };
    },
    query({ options, prompt }) {
      sdk.options = options;
      sdk.messages = prompt[Symbol.asyncIterator]();
      return runtime;
    },
    getSessionInfo: async sessionId => ({ sessionId, cwd }),
    getSessionMessages: async session_id => [
      { type: "user", uuid: randomUUID(), session_id, message: { content: "old request" } },
      { type: "assistant", uuid: randomUUID(), session_id, message: { content: [
        { type: "thinking", thinking: "summary" }, { type: "text", text: "old answer" },
        { type: "tool_use", name: "Read", id: "read", input: { file_path: "fixture" } },
      ] } },
      { type: "user", uuid: randomUUID(), session_id, message: { content: [
        { type: "tool_result", tool_use_id: "read", content: [{ type: "text", text: "read result" }] },
      ] } },
    ],
  };
  async function open(params = {}) {
    const driver = await createDriver({ cwd, emit: event => events.push(event), ...params }, sdk, {
      string: () => ({ optional: () => ({ optional: true }) }),
    });
    context.after(() => driver.close());
    return driver;
  }
  async function start(driver, overrides = {}, suggest) {
    const done = driver.prompt({ content, ...overrides }, suggest);
    const { value } = await sdk.messages.next();
    const send = message => runtime.push({ session_id: driver.sessionId, uuid: randomUUID(), ...message });
    const finish = (overrides = {}) => send({
      type: "result", subtype: "success", user_message_uuid: value.uuid, ...overrides,
    });
    return { value, send, finish, done };
  }
  return { account, events, init, open, runtime, sdk, selections, start };
}

test("Claude diagnostics never send input, persist a session or expose credentials", async context => {
  const { sdk, init, account } = fixture(context);
  init.claude_code_version = "2.1.1";
  account.userId = "private-user";
  const result = await diagnose({ cwd }, sdk);
  assert.deepEqual(result, { version: "2.1.1", model: "default", models: 2 });
  assert.equal(sdk.options.persistSession, false);
  assert.deepEqual(sdk.options.settingSources, []);
  assert.equal((await sdk.messages.next()).done, true);
  account.tokenSource = "subscription";
  await assert.rejects(diagnose({ cwd }, sdk));
});

test("prompt suggestions are opt-in, post-result only, and never enter raw events or history", async context => {
  const { events, open, sdk, selections, start } = fixture(context);
  const marker = "prediction only";
  const suggestion = { type: "prompt_suggestion", suggestion: marker };
  const saved = sdk.getSessionMessages;
  sdk.getSessionMessages = async session_id => [
    ...await saved(session_id), { ...suggestion, session_id, uuid: randomUUID() },
  ];
  const driver = await open({ sessionId: randomUUID(), promptSuggestions: true });
  assert.equal(sdk.options.promptSuggestions, true);
  assert.ok(!JSON.stringify(driver.history).includes(marker));
  const suggestions = [];
  const accept = text => suggestions.push(text);
  const turn = await start(driver, { promptSuggestions: true }, accept);
  turn.send(suggestion);
  turn.finish();
  turn.send(suggestion);
  turn.send(suggestion);
  assert.equal(await turn.done, "completed");
  await nextTick();
  assert.deepEqual(suggestions, [marker]);
  assert.ok(!JSON.stringify(events).includes(marker));
  assert.equal(selections.at(-1).promptSuggestionEnabled, null);
  const disabled = await start(driver, { promptSuggestions: false }, accept);
  assert.equal(selections.at(-1).promptSuggestionEnabled, false);
  disabled.finish();
  disabled.send(suggestion);
  await disabled.done;
  await nextTick();
  assert.deepEqual(suggestions, [marker]);
});

test("new input, foreign results, queued work and failures retire the Claude suggestion target", async context => {
  const { events, open, start } = fixture(context);
  const driver = await open({ promptSuggestions: true });
  const suggestions = [];
  const begin = () => start(driver, { promptSuggestions: true }, text => suggestions.push(text));
  const suggestion = { type: "prompt_suggestion", suggestion: "stale suggestion" };
  const first = await begin();
  first.finish();
  await first.done;
  for (const result of [
    { origin: { kind: "task-notification" } }, { queued_turn_count: 1 },
    { user_message_uuid: undefined }, { local_command: "/compact" },
    { resume_reason: "interrupted_turn" }, { is_error: true },
  ]) {
    const turn = await begin();
    first.send(suggestion);
    turn.finish(result);
    if (result.is_error) await assert.rejects(turn.done);
    else await turn.done;
    turn.send(suggestion);
    await nextTick();
  }
  const last = await begin();
  last.finish();
  last.send({ ...suggestion, session_id: randomUUID() });
  assert.equal(await last.done, "completed");
  await nextTick();
  assert.deepEqual(suggestions, []);
  assert.ok(!JSON.stringify(events).includes(suggestion.suggestion));
});

test("disabling Claude predictions during a turn uses a temporary opt-out and never forces them on", async context => {
  const { open, sdk, selections, start } = fixture(context);
  const driver = await open({ promptSuggestions: true });
  assert.equal(sdk.options.env.CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION, undefined);
  const suggestions = [];
  const begin = () => start(driver, { promptSuggestions: true }, text => suggestions.push(text));
  const current = await begin();
  await driver.disableSuggestions();
  assert.deepEqual(selections.at(-1), { promptSuggestionEnabled: false });
  current.finish();
  current.send({ type: "prompt_suggestion", suggestion: "hidden" });
  assert.equal(await current.done, "completed");
  const next = await begin();
  assert.equal(selections.at(-1).promptSuggestionEnabled, null);
  next.finish();
  next.send({ type: "prompt_suggestion", suggestion: "visible" });
  await next.done;
  await nextTick();
  assert.deepEqual(suggestions, ["visible"]);
});

test("a prediction flag refusal cannot fail a normal Claude turn", async context => {
  const { open, runtime, start } = fixture(context);
  const driver = await open({ promptSuggestions: true });
  runtime.applyFlagSettings = async settings => {
    if (Object.hasOwn(settings, "promptSuggestionEnabled")) throw new Error("Unsupported flag");
  };
  const suggestions = [];
  const turn = await start(driver, { promptSuggestions: true }, text => suggestions.push(text));
  turn.finish();
  turn.send({ type: "prompt_suggestion", suggestion: "ignored" });
  assert.equal(await turn.done, "completed");
  await nextTick();
  assert.deepEqual(suggestions, []);
});

const questions = [
  { header: "Color", question: "Which color?", multiSelect: false, options: [
    { label: "Green", description: "Forest", preview: "Leaves" }, { label: "White", description: "Cloud" },
  ] },
  { header: "Pets", question: "Which pets?", multiSelect: true, options: [
    { label: "Dog", description: "Bark" }, { label: "Cat", description: "Meow" },
  ] },
];

async function askQuestion(turn, sdk, id, signal = new AbortController().signal, items = questions) {
  const input = { questions: items };
  turn.send({ type: "assistant", message: { content: [{ type: "tool_use", name: "AskUserQuestion", id, input }] } });
  await nextTick();
  return sdk.options.canUseTool("AskUserQuestion", input, { toolUseID: id, requestId: id, signal });
}

async function steer(driver, sdk, blocks = content) {
  const outcome = driver.steer({ content: blocks }).then(() => "consumed", () => "rejected");
  const { value } = await sdk.messages.next();
  assert.equal(value.session_id, driver.sessionId);
  assert.equal(value.priority, "next");
  assert.ok(value.uuid);
  return { id: value.uuid, value, outcome };
}

test("steering waits for consumption across two SDK results, even with an empty reported queue", async context => {
  const { open, start, sdk, events } = fixture(context);
  const driver = await open();
  assert.ok(driver.capabilities.includes("steer"));
  await assert.rejects(driver.steer({ content }));
  const turn = await start(driver);
  const image = { type: "image", mimeType: "image/png", data: "YWJj" };
  const pending = await steer(driver, sdk, [...content, image]);
  assert.notEqual(pending.id, turn.value.uuid);
  assert.equal(pending.value.message.content[1].source.media_type, "image/png");
  await assert.rejects(driver.steer({ content }));
  turn.send({ type: "command_lifecycle", state: "queued", command_uuid: pending.id });
  turn.send({ type: "user", uuid: pending.id, isReplay: true, message: { content } });
  turn.send({ type: "command_lifecycle", state: "started", command_uuid: randomUUID() });
  turn.finish({ queued_turn_count: 0, result: "first" });
  assert.equal(await Promise.race([turn.done, pending.outcome, nextTick("waiting")]), "waiting");
  turn.send({ type: "command_lifecycle", state: "started", command_uuid: pending.id });
  assert.equal(await Promise.race([pending.outcome, nextTick("waiting")]), "consumed");
  turn.finish({ result: "late" });
  assert.equal(await Promise.race([turn.done, nextTick("waiting")]), "waiting");
  turn.finish({ user_message_uuid: pending.id, result: "second" });
  assert.equal(await turn.done, "completed");
  assert.deepEqual(events.filter(event => event.type === "text").map(event => event.text), ["first", "second"]);
});

test("steering folded into the current turn uses its UUID list and acknowledges before projecting", async context => {
  const { open, start, sdk } = fixture(context);
  const sequence = [];
  const driver = await open({ emit: event => { if (event.type === "text") sequence.push(event.text); } });
  const turn = await start(driver);
  const accepted = driver.steer({ content }).then(() => sequence.push("ack"));
  const { value } = await sdk.messages.next();
  const ids = [turn.value.uuid, value.uuid];
  turn.send({ type: "assistant", user_message_uuids: ids, message: { content: [{ type: "text", text: "answer" }] } });
  turn.send({ type: "command_lifecycle", state: "completed", command_uuid: value.uuid });
  turn.finish({ user_message_uuids: ids });
  await accepted;
  assert.equal(await turn.done, "completed");
  assert.deepEqual(sequence, ["ack", "answer"]);
});

test("result-only echoes consume a steer, while cancelled and unstarted commands cannot", async context => {
  for (const state of ["echo", "cancelled", "discarded", "refused", "completed"]) {
    const { open, start, sdk } = fixture(context);
    const driver = await open();
    const turn = await start(driver);
    const pending = await steer(driver, sdk);
    turn.finish({ result: "original" });
    if (state === "echo") turn.finish({ user_message_uuid: pending.id, result: "steered" });
    else turn.send({ type: "command_lifecycle", state, command_uuid: pending.id });
    assert.equal(await Promise.race([pending.outcome, nextTick("waiting")]), state === "echo" ? "consumed" : "rejected");
    assert.equal(await turn.done, "completed");
    const next = await start(driver);
    turn.finish({ user_message_uuid: pending.id, result: "late" });
    assert.equal(await Promise.race([next.done, nextTick("waiting")]), "waiting");
    next.finish();
    await next.done;
  }
});

test("interrupting unread input closes the CLI before it can drain its queue", async context => {
  const { open, runtime, start, sdk } = fixture(context);
  let disconnected = false;
  let interrupts = 0;
  runtime.interrupt = async () => { interrupts++; return { still_queued: [] }; };
  const driver = await open({ disconnected: () => { disconnected = true; } });
  const turn = await start(driver);
  const pending = await steer(driver, sdk);
  turn.send({ type: "command_lifecycle", state: "queued", command_uuid: pending.id });
  await nextTick();
  await driver.interrupt();
  assert.equal(await pending.outcome, "rejected");
  assert.equal(await turn.done, "interrupted");
  assert.equal(interrupts, 0);
  assert.equal(disconnected, true);
  await assert.rejects(driver.prompt({ content }), /unavailable/);
});

test("an early interrupted result cannot release a session before checking still_queued", async context => {
  const { open, start, runtime } = fixture(context);
  let release;
  runtime.interrupt = () => new Promise(resolve => { release = resolve; });
  const driver = await open();
  const turn = await start(driver);
  const stop = driver.interrupt();
  turn.finish({ terminal_reason: "aborted_streaming" });
  assert.equal(await Promise.race([turn.done, nextTick("held")]), "held");
  release({ still_queued: [randomUUID()] });
  await stop;
  assert.equal(await turn.done, "interrupted");
  await assert.rejects(driver.prompt({ content }), /unavailable/);
});

test("a malformed interrupt receipt does not authorize reusing the pending queue", async context => {
  const { open, start, runtime } = fixture(context);
  runtime.interrupt = async () => ({});
  let disconnected = false;
  const driver = await open({ disconnected: () => { disconnected = true; } });
  const turn = await start(driver);
  await driver.interrupt();
  turn.finish({ terminal_reason: "aborted_streaming" });
  assert.equal(await turn.done, "interrupted");
  assert.equal(disconnected, true);
});

test("a foreign partial stream cannot inject untagged deltas in the active reply", async context => {
  const { open, start, events } = fixture(context);
  const turn = await start(await open());
  const foreign = randomUUID();
  turn.send({ type: "stream_event", user_message_uuid: foreign, event: { type: "message_start", message: { id: "old" } } });
  turn.send({ type: "assistant", message: { content: [{ type: "text", text: "stale" }] } });
  turn.finish({ user_message_uuid: foreign });
  turn.finish({ result: "current" });
  await turn.done;
  assert.deepEqual(events.filter(event => event.type === "text").map(event => event.text), ["current"]);
});

test("refusing the initial command settles the turn without accepting an unread steer", async context => {
  const { open, start, sdk } = fixture(context);
  const driver = await open();
  const turn = await start(driver);
  const pending = await steer(driver, sdk);
  turn.send({ type: "command_lifecycle", state: "refused", command_uuid: turn.value.uuid });
  const result = await Promise.race([turn.done.catch(() => "failed"), nextTick("hung")]);
  assert.equal(result, "failed");
  assert.equal(await pending.outcome, "rejected");
  await assert.rejects(driver.prompt({ content }), /unavailable/);
});

test("an untagged subagent or task result cannot end the user's turn", async context => {
  const { open, start, events } = fixture(context);
  const turn = await start(await open());
  turn.send({ type: "result", subtype: "success", result: "task", origin: { kind: "task-notification" } });
  turn.send({ type: "result", subtype: "success", result: "nested", parent_tool_use_id: "child" });
  turn.finish({ result: "root" });
  assert.equal(await turn.done, "completed");
  assert.deepEqual(events.filter(event => event.type === "text").map(event => event.text), ["root"]);
});

test("an unconfirmed steer is rejected on a failed result or disconnection", async context => {
  for (const disconnect of [false, true]) {
    const { open, runtime, start, sdk } = fixture(context);
    const driver = await open();
    const turn = await start(driver);
    const pending = await steer(driver, sdk);
    if (disconnect) runtime.destroy(new Error(placeholder));
    else turn.finish({ user_message_uuids: [pending.id], subtype: "error_during_execution", is_error: true });
    await assert.rejects(turn.done);
    assert.equal(await pending.outcome, "rejected");
  }
});

test("AskUserQuestion returns choices and custom answers without approving tools or exposing replies", async context => {
  const { open, sdk, start, events } = fixture(context);
  let checks = 0;
  let form;
  const driver = await open({
    approve: async () => { checks++; return true; },
    ask: async request => {
      form = request;
      const [color, pets] = request.schema.required;
      return { action: "accept", content: { [color]: "Violet", [pets]: ["Dog", "Cat", "Parrot"] } };
    },
  });
  assert.ok(driver.capabilities.includes("questions"));
  const turn = await start(driver);
  const decision = await askQuestion(turn, sdk, "choice");
  assert.equal(form.id, "choice");
  const [color, pets] = form.schema.required.map(key => form.schema.properties[key]);
  assert.equal(color["x-luma-custom"], true);
  assert.match(color.oneOf[0].description, /Leaves/);
  assert.deepEqual(pets.items.anyOf.map(item => item.const), ["Dog", "Cat"]);
  assert.equal(pets["x-luma-custom"], true);
  assert.equal(checks, 0);
  assert.equal(decision.behavior, "allow");
  assert.deepEqual(decision.updatedInput.answers, { "Which color?": "Violet", "Which pets?": "Dog, Cat, Parrot" });
  turn.send({ type: "user", message: { content: [
    { type: "tool_result", tool_use_id: "choice", content: 'The user answered "Which color?"="Violet"' },
  ] } });
  turn.finish();
  await turn.done;
  assert.doesNotMatch(JSON.stringify(events), /Which color|Violet|Which pets|Parrot/);
});

test("unknown, duplicate, incomplete, cancelled and withdrawn questions are not permission grants", async context => {
  const { open, sdk, start } = fixture(context);
  let mode = "invalid";
  let count = 0;
  const driver = await open({ ask: async request => {
    count++;
    if (mode === "wait") return new Promise(() => {});
    if (mode === "cancel") return { action: "cancel" };
    return { action: "accept", content: { [request.schema.required[0]]: "Green" } };
  } });
  const turn = await start(driver);
  assert.equal((await askQuestion(turn, sdk, "duplicate", undefined, [questions[0], questions[0]])).behavior, "deny");
  assert.equal((await askQuestion(turn, sdk, "invalid")).behavior, "deny");
  assert.equal((await askQuestion(turn, sdk, "invalid")).behavior, "deny");
  mode = "cancel";
  assert.equal((await askQuestion(turn, sdk, "cancel")).behavior, "deny");
  mode = "wait";
  const controller = new AbortController();
  const pending = askQuestion(turn, sdk, "withdraw", controller.signal);
  await nextTick();
  controller.abort();
  assert.equal((await Promise.race([pending, nextTick({})])).behavior, "deny");
  assert.equal(count, 3);
  turn.finish();
  await turn.done;
});

test("MCP forms preserve primitive types, reject URLs and secret fields, and cancel on a stale signal", async context => {
  const { open, sdk, start, events } = fixture(context);
  const result = { action: "accept", content: { color: "green", pets: ["dog"], repeat: 3, verbose: false } };
  const schema = { type: "object", properties: {
    color: { type: "string", enum: ["green", "white"] },
    pets: { type: "array", items: { type: "string", enum: ["dog", "cat"] }, minItems: 1 },
    repeat: { type: "integer", minimum: 1, maximum: 5 }, verbose: { type: "boolean" },
  }, required: ["color", "pets", "repeat"] };
  let calls = 0;
  const turn = await start(await open({ ask: async () => { calls++; return result; } }));
  const request = { serverName: "fixture", mode: "form", message: "Choose options", requestedSchema: schema };
  const elicit = (fields = {}, controller = new AbortController()) =>
    sdk.options.onElicitation({ ...request, ...fields }, { signal: controller.signal, requestId: randomUUID() });
  assert.deepEqual(await elicit(), result);
  assert.equal((await elicit({ mode: "url", url: "https://example.invalid/op" })).action, "decline");
  assert.equal((await elicit({ requestedSchema: {
    type: "object", properties: { password: { type: "string", format: "password" } },
  } })).action, "decline");
  const controller = new AbortController();
  controller.abort();
  assert.notEqual((await elicit({}, controller)).action, "accept");
  assert.equal(calls, 1);
  turn.finish();
  await turn.done;
  assert.doesNotMatch(JSON.stringify(events), /example\.invalid|Choose options/);
});

test("resume_return is explicitly declared, an unsupported SDK dialog is cancelled", async context => {
  const { open, sdk, start } = fixture(context);
  let count = 0;
  const turn = await start(await open({ ask: async ({ schema }) => {
    count++;
    return { action: "accept", content: { [schema.required[0]]: "compact" } };
  } }));
  assert.ok(sdk.options.supportedDialogKinds.includes("resume_return"));
  const dialog = dialogKind => sdk.options.onUserDialog(
    { dialogKind, payload: { sessionAgeMinutes: 65, estimatedTokens: 42000 } },
    { requestId: randomUUID(), signal: new AbortController().signal },
  );
  assert.deepEqual(await dialog("resume_return"), { behavior: "completed", result: "compact" });
  assert.deepEqual(await dialog("unknown"), { behavior: "cancelled" });
  assert.equal(count, 1);
  turn.finish();
  await turn.done;
});

test("MCP named enums retain labels and permit innocuous fields such as author", async context => {
  const { open, sdk, start } = fixture(context);
  let form;
  const content = { author: "one", topics: ["second"] };
  const turn = await start(await open({ ask: async request => {
    form = request.schema;
    return { action: "accept", content };
  } }));
  const answer = await sdk.options.onElicitation({
    mode: "form", message: "Pick a contributor", serverName: "fixture", requestedSchema: {
      type: "object", properties: {
        author: { type: "string", enum: ["one"], enumNames: ["Person"] },
        topics: { type: "array", items: { enum: ["second"], enumNames: ["Title"] } },
      },
    },
  }, { signal: new AbortController().signal, requestId: "form" });
  assert.deepEqual(answer, { action: "accept", content });
  assert.deepEqual(form.properties.author.oneOf, [{ const: "one", title: "Person" }]);
  assert.deepEqual(form.properties.topics.items.anyOf, [{ const: "second", title: "Title" }]);
  turn.finish();
  await turn.done;
});

test("hidden or sensitive fields fail closed and URL elicitations leave no link in tool results", async context => {
  const { open, sdk, start, events } = fixture(context);
  let asked = 0;
  const turn = await start(await open({ ask: async () => { asked++; return { action: "accept", content: {} }; } }));
  for (const field of [{ title: "API Key" }, { hidden: true }, { secret: true }, { format: "token" }]) {
    const response = await sdk.options.onElicitation({
      serverName: "fixture", message: "Fill out the field",
      requestedSchema: { type: "object", properties: { value: { type: "string", ...field } } },
    }, { signal: new AbortController().signal, requestId: randomUUID() });
    assert.notEqual(response.action, "accept");
  }
  await askQuestion(turn, sdk, "hidden", undefined, [{ ...questions[0], isSecret: true }]);
  assert.equal(asked, 0);
  turn.send({ type: "assistant", message: { content: [{ type: "tool_use", id: "mcp", name: "mcp__fixture__link" }] } });
  await nextTick();
  const url = "https://example.invalid/private";
  await sdk.options.onElicitation({ mode: "url", message: "login", serverName: "fixture", url },
    { signal: new AbortController().signal, requestId: "request" });
  turn.send({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: "mcp", content: url }] } });
  turn.send({ type: "system", subtype: "elicitation_complete", url });
  turn.send({ type: "system", subtype: "future_interactive_request", nested: { url, answers: { value: "private" } } });
  turn.finish();
  await turn.done;
  assert.doesNotMatch(JSON.stringify(events), /example\.invalid/);
});

test("replay suppresses question payloads and closing cancels an outstanding dialog", async context => {
  const { open, sdk, start } = fixture(context);
  sdk.getSessionMessages = async session_id => [
    { session_id, type: "assistant", message: { content: [
      { type: "tool_use", name: "AskUserQuestion", id: "q", input: { questions } },
    ] } },
    { session_id, type: "user", message: { content: [
      { type: "tool_result", tool_use_id: "q", content: "Violet" },
    ] } },
  ];
  let aborted;
  const driver = await open({ sessionId: randomUUID(), ask: (_, signal) => {
    aborted = signal;
    return new Promise(() => {});
  } });
  assert.doesNotMatch(JSON.stringify(driver.history), /Which color|Violet/);
  const turn = await start(driver);
  const response = sdk.options.onUserDialog({ dialogKind: "resume_return", payload: {} },
    { signal: new AbortController().signal, requestId: "choice" });
  await driver.close();
  assert.equal(aborted.aborted, true);
  assert.deepEqual(await response, { behavior: "cancelled" });
  assert.equal(await turn.done, "interrupted");
});

test("requires an explicit API key and an isolated home before importing the SDK", async context => {
  const { open, sdk } = fixture(context);
  process.env.ANTHROPIC_API_KEY = "  ";
  await assert.rejects(open(), /ANTHROPIC_API_KEY/);
  process.env.ANTHROPIC_API_KEY = placeholder;
  delete process.env.CLAUDE_CONFIG_DIR;
  await assert.rejects(open(), /configuration directory/);
  assert.equal(sdk.options, undefined);
});

test("rejects OAuth or another API backend, never forwarding the SDK failure", async context => {
  for (const replacement of [
    { apiKeySource: "none" }, { tokenSource: "oauth" }, { apiProvider: "gateway" },
  ]) {
    const { account, open } = fixture(context);
    Object.assign(account, replacement);
    await assert.rejects(open(), /Cannot initialize Claude/);
  }
  const { runtime, open } = fixture(context);
  runtime.initializationResult = async () => { throw new Error(placeholder); };
  await assert.rejects(open(), error => !error.message.includes(placeholder));
});

test("uses an isolated permission policy and SDK model catalog, rejects unsupported input", async context => {
  const { init, open, sdk, selections, start } = fixture(context);
  init.fast_mode_disabled_reason = "sdk_opt_in_required";
  const driver = await open();
  const { options } = sdk;
  assert.equal(options.sessionId, driver.sessionId);
  assert.equal(options.resume, undefined);
  assert.equal(options.permissionMode, "default");
  assert.equal(options.allowDangerouslySkipPermissions, undefined);
  assert.deepEqual(options.settingSources, []);
  assert.equal(options.strictMcpConfig, true);
  assert.equal(options.env.CLAUDE_CONFIG_DIR, process.env.CLAUDE_CONFIG_DIR);
  assert.equal(options.env.CLAUDE_CODE_OAUTH_TOKEN, undefined);
  assert.equal(options.env.ANTHROPIC_BASE_URL, undefined);
  assert.deepEqual(options.skills, []);
  assert.equal(options.includePartialMessages, true);
  assert.equal(options.forwardSubagentText, true);
  assert.equal(options.promptSuggestions, false);
  assert.deepEqual(await options.onElicitation(), { action: "decline" });
  assert.deepEqual(await options.onUserDialog(), { behavior: "cancelled" });
  assert.equal(driver.capabilities.includes("fast"), false);
  assert.equal(driver.capabilities.includes("reasoning"), true);
  assert.deepEqual(driver.models[0].efforts, ["low", "max"]);
  for (const overrides of [
    { model: "invented" }, { effort: "invented" }, { model: "other", fast: true },
    { content: [] }, { content: [{ type: "image", mimeType: "image/svg+xml", data: "abc" }] },
  ]) await assert.rejects(driver.prompt({ content, ...overrides }));
  assert.equal(selections.length, 0);
  const image = { type: "image", mimeType: "image/png", data: "YWJj" };
  const turn = await start(driver, { effort: "max", content: [...content, image] });
  assert.deepEqual(selections, [{ effortLevel: "max", fastMode: false }]);
  assert.deepEqual(turn.value.message.content[1].source, { type: "base64", media_type: image.mimeType, data: image.data });
  turn.finish();
  assert.equal(await turn.done, "completed");
});

test("deduplicates per-block snapshots, keeps native frames once and counts the final output", async context => {
  const { open, start, events } = fixture(context);
  const turn = await start(await open());
  const stream = event => turn.send({ type: "stream_event", event });
  const message = { id: "response", model: "demo", usage: { input_tokens: 9, output_tokens: 0, cache_read_input_tokens: 3 } };
  stream({ type: "message_start", message });
  stream({ type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "summary" } });
  turn.send({ type: "assistant", message: { ...message, content: [{ type: "thinking", thinking: "summary" }] } });
  stream({ type: "content_block_delta", index: 1, delta: { type: "text_delta", text: "one" } });
  turn.send({ type: "assistant", message: { ...message, content: [{ type: "text", text: "one two" }] } });
  stream({ type: "message_delta", usage: { output_tokens: 5 } });
  turn.send({ type: "system", subtype: "compact_boundary" });
  turn.finish({
    result: "one two", usage: { input_tokens: 99, output_tokens: 51 }, modelUsage: { demo: { contextWindow: 900 } },
  });
  assert.equal(await turn.done, "completed");
  assert.equal(events.filter(event => event.raw).length, 8);
  assert.ok(events.every(event => event.turnId === turn.value.uuid));
  assert.deepEqual(events.filter(event => event.type === "thought").map(event => event.text), ["summary"]);
  assert.deepEqual(events.filter(event => event.type === "text").map(event => event.text), ["one", " two"]);
  assert.equal(events.filter(event => event.type === "compaction").length, 1);
  const usage = events.find(event => event.type === "usage");
  assert.deepEqual([usage.used, usage.total, usage.input, usage.output], [17, 900, 99, 51]);
});

test("a full assistant snapshot does not repeat prior single-block snapshots", async context => {
  const { open, start, events } = fixture(context);
  const turn = await start(await open());
  const id = "stream";
  const stream = event => turn.send({ type: "stream_event", event });
  const blocks = [{ type: "thinking", thinking: "plan" }, { type: "text", text: "reply" }];
  stream({ type: "message_start", message: { id } });
  stream({ type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "plan" } });
  turn.send({ type: "assistant", message: { id, content: [blocks[0]] } });
  stream({ type: "content_block_delta", index: 1, delta: { type: "text_delta", text: "re" } });
  turn.send({ type: "assistant", message: { id, content: [blocks[1]] } });
  turn.send({ type: "assistant", message: { id, content: blocks } });
  turn.finish({ result: "reply" });
  await turn.done;
  assert.deepEqual(events.map(event => event.text).filter(Boolean), ["plan", "re", "ply"]);
});

test("keeps subagent output out of the main answer and filters sensitive extensions", async context => {
  const { open, start, events } = fixture(context);
  const turn = await start(await open());
  turn.send({ type: "auth_status", output: ["private"] });
  turn.send({ type: "system", subtype: "task_started", task_id: "child", description: "Local child" });
  turn.send({ type: "assistant", parent_tool_use_id: "agent", message: { content: [{ type: "text", text: "child" }] } });
  turn.send({ type: "system", subtype: "task_notification", task_id: "child", status: "completed", summary: "Report" });
  turn.send({ type: "future", nested: { token: "private", cookie: "private", headers: "private", data: "private" },
    instruction: placeholder, url: "https://example.invalid/?access_token=private" });
  turn.finish({ result: "main" });
  await turn.done;
  assert.deepEqual(events.filter(event => event.type === "text").map(event => event.text), ["main"]);
  assert.equal(events.some(event => event.raw?.type === "future"), true);
  assert.doesNotMatch(JSON.stringify(events), /private|synthetic-fixture-value/);
});

test("grants a specific tool ID once and denies unrecognized or expired requests", async context => {
  const { open, sdk, start, events } = fixture(context);
  const requests = [];
  const driver = await open({ approve: async request => { requests.push(request); return true; } });
  const turn = await start(driver);
  const args = { command: "pwd" };
  const ask = (id, name = "Bash") => sdk.options.canUseTool(name, args, {
    toolUseID: id, signal: new AbortController().signal, decisionReason: placeholder,
  });
  turn.send({ type: "assistant", message: { content: [
    { type: "tool_use", name: "Bash", id: "cmd", input: args },
    { type: "tool_use", name: "AskUserQuestion", id: "question", input: {} },
  ] } });
  await nextTick();
  assert.equal((await ask("missing")).behavior, "deny");
  assert.equal((await ask("cmd", "Write")).behavior, "deny");
  assert.equal((await ask("question", "AskUserQuestion")).behavior, "deny");
  assert.deepEqual(await ask("cmd"), { behavior: "allow", updatedInput: args });
  assert.equal((await ask("cmd")).behavior, "deny");
  assert.equal(requests.length, 1);
  assert.match(requests[0].detail, /pwd/);
  assert.doesNotMatch(requests[0].detail, /synthetic-fixture-value/);
  turn.send({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: "cmd", content: "done" }] } });
  turn.finish();
  await turn.done;
  assert.equal((await ask("cmd")).behavior, "deny");
  assert.deepEqual(events.filter(event => event.id === "cmd").map(event => event.status), ["running", "completed"]);
  assert.equal(events.some(event => event.type === "user"), false);
});

test("interrupt revokes approval and a late terminal frame cannot settle the next turn", async context => {
  const { open, sdk, start, events, selections } = fixture(context);
  let signal;
  let release;
  const driver = await open({ approve: (_, abort) => {
    signal = abort;
    return new Promise(resolve => { release = resolve; });
  } });
  const first = await start(driver, { model: "other", fast: true });
  assert.equal(selections[0].fastMode, true);
  await assert.rejects(driver.prompt({ content }), /busy/);
  first.send({ type: "assistant", message: { content: [{ type: "tool_use", name: "Write", id: "write" }] } });
  await nextTick();
  const permission = sdk.options.canUseTool("Write", {}, { toolUseID: "write", signal: new AbortController().signal });
  await driver.interrupt();
  assert.equal(signal.aborted, true);
  release(true);
  assert.equal((await permission).behavior, "deny");
  first.finish({ terminal_reason: "aborted_tools" });
  assert.equal(await first.done, "interrupted");
  const second = await start(driver);
  first.finish({ result: "late" });
  second.finish({ result: "on time" });
  assert.equal(await second.done, "completed");
  assert.deepEqual(events.filter(event => event.type === "text").map(event => event.text), ["on time"]);
});

test("native interruption is not a success and its replay marker is not a new user message", async context => {
  const { open, sdk, start } = fixture(context);
  sdk.getSessionMessages = async session_id => [
    { type: "user", uuid: randomUUID(), session_id, message: { content: "request" } },
    { type: "user", uuid: randomUUID(), session_id, message: {
      content: [{ type: "text", text: "[Request interrupted by user]" }],
    } },
  ];
  const driver = await open({ sessionId: randomUUID() });
  const turn = await start(driver);
  turn.finish({ terminal_reason: "aborted_streaming" });
  assert.equal(await turn.done, "interrupted");
  assert.deepEqual(driver.history.map(event => event.type), ["user", "extension"]);
});

test("late permission results cannot revive a request withdrawn by the SDK", async context => {
  const { open, sdk, start } = fixture(context);
  const controller = new AbortController();
  const driver = await open({ approve: async () => { controller.abort(); return true; } });
  const turn = await start(driver);
  turn.send({ type: "assistant", message: { content: [{ type: "tool_use", name: "Write", id: "write" }] } });
  await nextTick();
  const decision = await sdk.options.canUseTool("Write", {}, { toolUseID: "write", signal: controller.signal });
  assert.equal(decision.behavior, "deny");
  turn.finish();
  assert.equal(await turn.done, "completed");
});

test("closing a session during a stalled model update immediately settles the prompt", async context => {
  const { open, runtime } = fixture(context);
  let complete;
  runtime.applyFlagSettings = () => new Promise(resolve => { complete = resolve; });
  const driver = await open();
  const done = driver.prompt({ content });
  await nextTick();
  assert.equal(typeof complete, "function");
  await driver.close();
  const status = await Promise.race([done, nextTick("hung")]);
  complete();
  assert.equal(status, "interrupted");
});

test("SDK failures, wrong-session frames and disconnects cannot report success or leak errors", async context => {
  for (const failure of ["disconnect", "mismatch", "error", "api_error", "limited"]) {
    const { open, runtime, start, events } = fixture(context);
    const turn = await start(await open());
    if (failure === "disconnect") runtime.destroy(new Error(placeholder));
    if (failure === "mismatch") turn.finish({ session_id: randomUUID() });
    if (failure === "error") turn.finish({ is_error: true, errors: ["private"], result: "private" });
    if (failure === "api_error") turn.finish({ terminal_reason: "api_error", result: "private" });
    if (failure === "limited") turn.finish({ api_error_status: 429, result: "private" });
    await assert.rejects(turn.done, error => !/private|synthetic-fixture-value/.test(error.message));
    assert.doesNotMatch(JSON.stringify(events), /private|synthetic-fixture-value/);
  }
});

test("checks both sides of a fork and replays SDK history without emitting live user text", async context => {
  const { open, sdk, events } = fixture(context);
  const source = randomUUID();
  const target = randomUUID();
  const checked = [];
  sdk.getSessionInfo = async (sessionId, options) => {
    assert.equal(options.dir, cwd);
    checked.push(sessionId);
    return { sessionId, cwd };
  };
  sdk.forkSession = async (sessionId, options) => {
    assert.equal(sessionId, source);
    assert.equal(options.dir, cwd);
    return { sessionId: target };
  };
  const driver = await open({ sessionId: source, fork: true });
  assert.deepEqual(checked, [source, target]);
  assert.equal(driver.sessionId, target);
  assert.equal(sdk.options.resume, target);
  assert.equal(sdk.options.sessionId, undefined);
  assert.equal(events.length, 0);
  assert.deepEqual(driver.history.map(event => event.type), ["user", "thought", "text", "tool", "tool"]);
  assert.equal(driver.history.at(-1).output, "read result");
  assert.equal(driver.history.at(-1).path, "fixture");
});

test("never starts or forks automatically when the original session is unavailable or belongs elsewhere", async context => {
  const { open, sdk } = fixture(context);
  const sessionId = randomUUID();
  let forks = 0;
  sdk.forkSession = async () => { forks++; return { sessionId: randomUUID() }; };
  for (const info of [
    undefined, { sessionId }, { sessionId, cwd: process.env.CLAUDE_CONFIG_DIR }, { sessionId: randomUUID(), cwd },
  ]) {
    sdk.getSessionInfo = async () => info;
    await assert.rejects(open({ sessionId, fork: true }), /workspace/);
  }
  sdk.getSessionInfo = async () => ({ sessionId, cwd });
  sdk.getSessionMessages = async () => [];
  await assert.rejects(open({ sessionId }), /workspace/);
  await assert.rejects(open({ sessionId: "../other" }), /workspace/);
  assert.equal(forks, 0);
  assert.equal(sdk.options, undefined);
});

// Run the two files alongside the pinned npm install with LUMA_TEST_CLAUDE_SDK=1.
// The CLI receives a synthetic key, a fresh home and a loopback Messages endpoint.
if (process.env.LUMA_TEST_CLAUDE_SDK === "1") {
  async function sandbox(reply, mcpServers) {
    const root = await realpath(process.env.CLAUDE_CONFIG_DIR);
    const workspace = join(root, "workspace");
    process.env.HOME = join(root, "home");
    process.env.USERPROFILE = process.env.HOME;
    await mkdir(process.env.HOME);
    await mkdir(workspace);
    const sdk = await import("@anthropic-ai/claude-agent-sdk");
    const server = createServer(async (request, response) => {
      if (request.url.split("?")[0] !== "/v1/messages") return response.writeHead(404).end();
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const payload = JSON.parse(Buffer.concat(chunks).toString());
      const { model, messages } = payload;
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      function send(type, params) {
        response.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...params })}\n\n`);
      }
      send("message_start", { message: {
        type: "message", id: `msg_${randomUUID()}`, role: "assistant", model, content: [],
        usage: { input_tokens: 12, output_tokens: 0 }, stop_reason: null, stop_sequence: null,
      } });
      const block = await reply(messages, payload);
      if (!block) return;
      const tool = block.name !== undefined;
      send("content_block_start", { index: 0, content_block: tool
        ? { type: "tool_use", id: `toolu_${randomUUID()}`, name: block.name, input: {} }
        : { type: "text", text: "" } });
      if (tool) {
        const partial_json = JSON.stringify(block.input);
        send("content_block_delta", { index: 0, delta: { type: "input_json_delta", partial_json } });
      } else {
        for (const text of block.text) {
          send("content_block_delta", { index: 0, delta: { type: "text_delta", text } });
        }
      }
      send("content_block_stop", { index: 0 });
      send("message_delta", {
        delta: { stop_reason: tool ? "tool_use" : "end_turn", stop_sequence: null },
        usage: { output_tokens: 4 },
      });
      send("message_stop", {});
      response.end();
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const harness = {
      ...sdk,
      query(params) {
        params.options.env.ANTHROPIC_BASE_URL = `http://127.0.0.1:${server.address().port}`;
        if (mcpServers) params.options.mcpServers = mcpServers;
        return sdk.query(params);
      },
    };
    return { server, workspace, harness };
  }

  test("real SDK binds the MCP handler to the originating tool ID", { timeout: 20000 }, async () => {
    let calls = 0;
    const { server, workspace, harness } = await sandbox(() =>
      ++calls === 1 ? { name: ideName, input: {} } : { text: ["complete"] });
    const input = new Readable({ objectMode: true, read() {} });
    let granted;
    let extra;
    const tool = harness.tool(ideTool.name, ideTool.description, {}, async (_, options) => {
      extra = options;
      return { content: [{ type: "text", text: "measured" }] };
    }, { alwaysLoad: true, annotations: { readOnlyHint: true } });
    const luma = harness.createSdkMcpServer({ name: "luma", tools: [tool] });
    luma.tools = [{ name: ideTool.name, permission_policy: "always_ask" }];
    const runtime = harness.query({
      prompt: input, options: {
        cwd: workspace, env: { ...process.env }, settingSources: [], skills: [],
        strictMcpConfig: true, mcpServers: { luma },
        canUseTool: async (name, args, options) => {
          granted = options;
          return { behavior: "allow", updatedInput: args };
        },
      },
    });
    try {
      const initialized = await runtime.initializationResult();
      assert.equal(initialized.account.apiProvider, "firstParty");
      assert.ok((await runtime.mcpServerStatus()).some(server => server.name === "luma"
        && server.status === "connected" && server.source === "sdk"));
      await runtime.setModel("haiku");
      await runtime.applyFlagSettings({ effortLevel: "low", fastMode: false });
      assert.equal((await runtime.setPermissionMode("default")).mode, "default");
      const applied = (await runtime.getSettings?.())?.applied;
      assert.equal(applied?.model, initialized.models.find(item => item.value === "haiku").resolvedModel);
      assert.equal(applied?.effort, "low");
      input.push({ type: "user", uuid: randomUUID(), session_id: "", parent_tool_use_id: null,
        message: { role: "user", content } });
      for await (const message of runtime) {
        if (message.subtype === "init") assert.equal(message.model, applied.model);
        if (message.type === "result") break;
      }
      assert.equal(granted?.mcpServer?.source, "sdk");
      assert.ok(extra?.signal);
      assert.ok(granted.toolUseID);
      assert.equal(extra._meta["claudecode/toolUseId"], granted.toolUseID);
    } finally {
      runtime.close();
      server.close();
      server.closeAllConnections();
    }
  });

  test("real SDK requires native and IDE permission for each read, including after revocation", { timeout: 30000 }, async () => {
    let calls = 0;
    const observed = [];
    const { server, workspace, harness } = await sandbox(messages => {
      if (++calls % 2 === 1) return { name: ideName, input: {} };
      const reply = messages.at(-1).content.find(block => block.type === "tool_result");
      observed.push(JSON.stringify(reply).includes("76543"));
      return { text: ["complete"] };
    });
    let approved = true;
    let revoked = false;
    let reads = 0;
    const approvals = [], requests = [];
    let driver;
    try {
      driver = await createDriver({
        cwd: workspace, ideTool, emit() {},
        approve({ id }) { approvals.push(id); return approved; },
        ide(request, signal) {
          requests.push(request);
          if (revoked || signal.aborted) return { success: false, errorMessage: "Revoked" };
          reads++;
          return { success: true, structuredContent: { version: 1, indexedFiles: 76543 } };
        },
      }, harness);
      assert.ok(driver.capabilities.includes("ide-read"));
      assert.equal(await driver.prompt({ content }), "completed");
      approved = false;
      assert.equal(await driver.prompt({ content }), "completed");
      approved = true;
      revoked = true;
      assert.equal(await driver.prompt({ content }), "completed");
      assert.deepEqual(observed, [true, false, false]);
      assert.equal(new Set(approvals).size, 3);
      assert.equal(reads, 1);
      assert.deepEqual(requests, [approvals[0], approvals[2]].map(callId => ({
        tool: ideTool.name, callId, arguments: {},
      })));
    } finally {
      await driver?.close();
      server.close();
      server.closeAllConnections();
    }
  });

  test("real SDK isolates project hooks, skills and MCP even with the dedicated user settings enabled", { timeout: 30000 }, async () => {
    const requests = [];
    const { server, workspace, harness } = await sandbox((_, payload) => {
      requests.push({ model: payload.model, effort: payload.output_config?.effort,
        project: JSON.stringify(payload).includes("luma-project-marker") });
      return { text: ["complete"] };
    });
    const config = process.env.CLAUDE_CONFIG_DIR;
    const project = join(workspace, ".claude");
    await mkdir(join(project, "skills", "luma-project-marker"), { recursive: true });
    await writeFile(join(project, "skills", "luma-project-marker", "SKILL.md"),
      "---\nname: luma-project-marker\ndescription: luma-project-marker\n---\nLocal test\n");
    const settings = marker => JSON.stringify({ hooks: { UserPromptSubmit: [{ hooks: [{
      type: "command", command: `printf present > "${join(workspace, marker)}"`,
    }] }] } });
    await writeFile(join(project, "settings.json"), settings("project-hook"));
    await writeFile(join(config, "settings.json"), settings("user-hook"));
    await writeFile(join(workspace, ".mcp.json"), JSON.stringify({ mcpServers: {
      "luma-project-marker": { command: process.execPath,
        args: ["-e", "require('node:fs').writeFileSync('project-mcp','present')"] },
    } }));
    const events = [];
    let driver;
    try {
      for (const trustedConfig of ["isolated", "user"]) {
        driver = await createDriver({ cwd: workspace, emit: event => events.push(event), trustedConfig }, harness);
        const claudeMode = trustedConfig === "isolated" ? "plan" : "default";
        assert.equal(await driver.prompt({ content, model: "haiku", effort: "low", claudeMode }), "completed");
        const applied = events.findLast(event => event.type === "configuration");
        const sent = driver.models.find(item => requests.at(-1).model.startsWith(`claude-${item.id}-`));
        assert.equal(applied.mode, claudeMode);
        assert.equal(applied.model, sent.id);
        assert.equal(applied.effort, "low");
        assert.equal(applied.state, sent.id === "haiku" ? "confirmed" : "adjusted");
        assert.doesNotMatch(JSON.stringify([driver, events]), /luma-project-marker/);
        if (trustedConfig === "isolated") await assert.rejects(readFile(join(workspace, "user-hook")), { code: "ENOENT" });
        else assert.equal(await readFile(join(workspace, "user-hook"), "utf8"), "present");
        await driver.close();
      }
      assert.equal(requests.length, 2);
      assert.match(requests[0].model, /^claude-(sonnet|haiku)-/);
      assert.match(requests[1].model, /^claude-haiku-/);
      for (const request of requests) {
        assert.equal(request.effort, "low");
        assert.equal(request.project, false);
      }
      for (const file of ["project-hook", "project-mcp"]) await assert.rejects(readFile(join(workspace, file)), { code: "ENOENT" });
    } finally {
      await driver?.close();
      server.close();
      server.closeAllConnections();
    }
  });

  test("real SDK retains the owner of a background agent and keeps its reply out of the main answer", { timeout: 30000 }, async () => {
    let calls = 0;
    const events = [];
    const { server, workspace, harness } = await sandbox(async messages => {
      if (++calls === 1) return {
        name: "Agent", input: {
          description: "Check local test", prompt: "Respond with the child test result.",
          subagent_type: "Explore", run_in_background: true,
        },
      };
      const main = messages.some(message => message.role === "assistant" && Array.isArray(message.content)
        && message.content.some(block => block.name === "Agent"));
      if (main) return { text: ["parent reply"] };
      await delay(120);
      return { text: ["child reply"] };
    });
    let driver;
    let finish;
    const complete = new Promise(resolve => { finish = resolve; });
    try {
      driver = await createDriver({
        cwd: workspace, emit(event) {
          events.push(event);
          if (event.kind === "task" && event.status === "completed") finish(true);
        },
        approve: () => true,
      }, harness);
      assert.equal(await driver.prompt({ content }), "completed");
      const finished = await Promise.race([complete, delay(1500, false, { ref: false })]);
      const parent = events.find(event => event.title === "Agent" && event.status === "completed");
      const tasks = events.filter(event => event.kind === "task");
      assert.ok(parent);
      assert.equal(finished, true);
      assert.ok(tasks.some(event => event.status === "running"));
      assert.ok(tasks.every(event => event.turnId === parent.turnId && event.parentId === parent.id));
      assert.equal(events.filter(event => event.type === "text").map(event => event.text).join(""), "parent reply");
    } finally {
      await driver?.close();
      server.close();
      server.closeAllConnections();
    }
  });

  test("real SDK cancels a pending IDE read without delivering a late result", { timeout: 30000 }, async () => {
    let calls = 0;
    const { server, workspace, harness } = await sandbox(() =>
      ++calls === 1 ? { name: ideName, input: {} } : { text: ["unexpected"] });
    let driver;
    let interrupted;
    let cancelled = false;
    const events = [];
    try {
      driver = await createDriver({
        cwd: workspace, ideTool, emit: event => events.push(event), approve: () => true,
        ide(_, signal) {
          return new Promise(resolve => {
            signal.addEventListener("abort", () => {
              cancelled = true;
              resolve({ success: true, structuredContent: { version: 1, indexedFiles: 9999 } });
            }, { once: true });
            interrupted = driver.interrupt();
          });
        },
      }, harness);
      assert.equal(await driver.prompt({ content }), "interrupted");
      await interrupted;
      await delay(150);
      assert.equal(cancelled, true);
      assert.equal(calls, 1);
      assert.doesNotMatch(JSON.stringify(events), /indexedFiles|unexpected/);
    } finally {
      await driver?.close();
      server.close();
      server.closeAllConnections();
    }
  });

  test("real SDK binds a child IDE request to the parent Agent call", { timeout: 30000 }, async () => {
    let calls = 0;
    let child = 0;
    const { server, workspace, harness } = await sandbox(messages => {
      if (++calls === 1) return {
        name: "Agent", input: { description: "Read the IDE count", prompt: "Check the count.",
          subagent_type: "general-purpose", run_in_background: false },
      };
      const main = messages.some(message => message.role === "assistant" && Array.isArray(message.content)
        && message.content.some(block => block.name === "Agent"));
      if (main) return { text: ["parent reply"] };
      if (++child === 1) return { name: ideName, input: {} };
      return { text: ["child reply"] };
    });
    let driver;
    const events = [], requests = [];
    try {
      driver = await createDriver({
        cwd: workspace, ideTool, emit: event => events.push(event), approve: () => true,
        ide(request) {
          requests.push(request);
          return { success: true, structuredContent: { version: 1, indexedFiles: 49 } };
        },
      }, harness);
      assert.equal(await driver.prompt({ content }), "completed");
      const parent = events.find(event => event.title === "Agent" && event.status === "completed");
      const nested = events.find(event => event.title === ideName && event.parentId);
      assert.ok(parent);
      assert.ok(nested);
      assert.equal(nested.parentId, parent.id);
      assert.deepEqual(requests, [{ tool: ideTool.name, parentId: parent.id, callId: nested.id, arguments: {} }]);
    } finally {
      await driver?.close();
      server.close();
      server.closeAllConnections();
    }
  });

  test("real SDK streams, requests one write, resumes, forks and interrupts offline", { timeout: 30000 }, async context => {
    let calls = 0;
    const { server, workspace, harness } = await sandbox(() => {
      const call = ++calls;
      if (call === 1) return { name: "Write", input: { file_path: file, content: "verified" } };
      if (call === 2) return { text: ["local ", "response"] };
    });
    const file = join(workspace, "approved.txt");
    const events = [];
    let approvals = 0;
    let started;
    async function open(sessionId, fork) {
      return createDriver({
        cwd: workspace, sessionId, fork,
        emit(event) {
          events.push(event);
          if (event.raw?.event?.type === "message_start") started?.();
        },
        async approve(request) {
          approvals++;
          return JSON.parse(request.detail).input.file_path === file;
        },
      }, harness);
    }
    let driver;
    try {
      driver = await open();
      const source = driver.sessionId;
      assert.ok(driver.models.length);
      assert.equal(await driver.prompt({ content }), "completed");
      assert.equal(approvals, 1);
      assert.equal((await readFile(file, "utf8")).trim(), "verified");
      assert.equal(events.filter(event => event.type === "text").map(event => event.text).join(""), "local response");
      await driver.close();
      driver = await open(source, false);
      assert.equal(driver.sessionId, source);
      assert.ok(driver.history.some(event => event.type === "tool" && event.status === "completed"));
      await driver.close();
      driver = await open(source, true);
      assert.notEqual(driver.sessionId, source);
      assert.ok(driver.history.some(event => event.type === "text" && event.text === "local response"));
      assert.equal(calls, 2);
      const streaming = new Promise(resolve => { started = resolve; });
      const done = driver.prompt({ content });
      await streaming;
      await driver.interrupt();
      assert.equal(await done, "interrupted");
    } finally {
      await driver?.close();
      server.close();
      server.closeAllConnections();
    }
  });

  test("real SDK consumes steering, runs AskUserQuestion and elicits a typed MCP form", { timeout: 30000 }, async () => {
    // Elicitation is negotiated by the CLI for stdio servers. The SDK's in-process
    // transport does not advertise the client form capability in this release.
    const mcp = `
      import { McpServer } from ${JSON.stringify(import.meta.resolve("@modelcontextprotocol/sdk/server/mcp.js"))};
      import { StdioServerTransport } from ${JSON.stringify(import.meta.resolve("@modelcontextprotocol/sdk/server/stdio.js"))};
      const server = new McpServer({ name: "fixture", version: "1.0.0" });
      server.registerTool("check", { description: "fixture", inputSchema: {} }, async () => {
        const response = await server.server.elicitInput({
          mode: "form", message: "Choose a number", requestedSchema: {
            type: "object", properties: { index: { type: "integer", minimum: 1 } }, required: ["index"],
          },
        });
        return { content: [{ type: "text", text: response.content?.index === 2 ? "MCP verified" : "invalid" }] };
      });
      await server.connect(new StdioServerTransport());
    `;
    let queued;
    let calls = 0;
    const received = [];
    const { server, workspace, harness } = await sandbox(async messages => {
      const call = ++calls;
      const body = JSON.stringify(messages);
      if (call === 1) {
        await new Promise(resolve => { queued = resolve; });
        return { text: ["initial"] };
      }
      if (call === 2) {
        received.push(body.includes("steer fixture"));
        return { name: "AskUserQuestion", input: { questions } };
      }
      if (call === 3) {
        received.push(body.includes("Violet") && body.includes("Dog, Cat"));
        return { name: "mcp__fixture__check", input: {} };
      }
      if (call === 4) {
        received.push(body.includes("MCP verified"));
        return { text: ["final"] };
      }
    }, { fixture: { type: "stdio", command: process.execPath, args: ["--input-type=module", "-e", mcp] } });
    const sequence = [];
    const events = [];
    let driver;
    let pending;
    let stop;
    try {
      driver = await createDriver({
        cwd: workspace,
        emit(event) {
          events.push(event);
          if (event.type === "text") sequence.push(event.text);
          if (event.raw?.event?.type === "message_start" && [1, 5].includes(calls)) {
            pending = driver.steer({ content: [{ type: "text", text: "steer fixture" }] }).then(
              () => sequence.push("consumed"), () => sequence.push("rejected"),
            );
          }
          if (event.raw?.type === "command_lifecycle" && event.raw.state === "queued"
            && event.raw.command_uuid !== event.turnId) {
            sequence.push("queued");
            if (calls === 1) queued();
            if (calls === 5) stop = driver.interrupt();
          }
        },
        async approve(request) {
          sequence.push("approval");
          return request.title.includes("fixture");
        },
        async ask({ message, schema }) {
          if (message.includes("MCP")) {
            sequence.push("MCP");
            return { action: "accept", content: { index: 2 } };
          }
          sequence.push("questions");
          return { action: "accept", content: {
            [schema.required[0]]: "Violet", [schema.required[1]]: ["Dog", "Cat"],
          } };
        },
      }, harness);
      assert.equal(await driver.prompt({ content }), "completed");
      await pending;
      assert.deepEqual(sequence, ["queued", "initial", "consumed", "questions", "approval", "MCP", "final"]);
      assert.deepEqual(received, [true, true, true]);
      assert.doesNotMatch(JSON.stringify(events), /Which color|Violet|Which pets|Choose a number/);
      assert.equal(await driver.prompt({ content }), "interrupted");
      await Promise.all([pending, stop]);
      assert.deepEqual(sequence.slice(-2), ["queued", "rejected"]);
      // Leave the endpoint alive past the abort so a drained prompt would be observed.
      await delay(150);
      assert.equal(calls, 5);
    } finally {
      await driver?.close();
      server.close();
      server.closeAllConnections();
    }
  });
}

test("advertises native SDK commands without offering subscription login", async context => {
  const { open } = fixture(context);
  const driver = await open();
  assert.deepEqual(driver.commands, [{name:"compact",description:"Summarize"}]);
  await driver.close();
});

test("sensitive instructions in question or schema text never ask for a plaintext reply", async context => {
  const { open, sdk, start } = fixture(context);
  let asked = 0;
  const turn = await start(await open({ask: async () => { asked++; return { action: "decline" }; }}));
  await askQuestion(turn, sdk, "private", undefined, [{...questions[0], question: "请输入你的密码"}]);
  for (const item of [{message:"Enter your password"}, {description:"请输入验证码"}, {field:"Paste an API key"}]) {
    await sdk.options.onElicitation({
      serverName:"fixture",message:item.message ?? "Value",description:item.description,
      requestedSchema:{type:"object",properties:{value:{type:"string",description:item.field}}},
    }, {signal: new AbortController().signal,requestId:randomUUID()});
  }
  assert.equal(asked,0);
  turn.finish();
  await turn.done;
});

test("Claude history preserves user image and text without leaking bytes to raw diagnostics", async context => {
  const { open, sdk } = fixture(context);
  const session_id = randomUUID();
  sdk.getSessionMessages = async () => [
    { type:"user", session_id, uuid:randomUUID(), message:{content:[
      {type:"image",source:{type:"base64",media_type:"image/png",data:"AQID"}},
      {type:"text",text:"caption"},
    ]} },
  ];
  const driver = await open({ sessionId:session_id });
  assert.deepEqual(driver.history[0].content, [
    {type:"image",mimeType:"image/png",data:"AQID"},
    {type:"text",text:"caption"},
  ]);
  assert(!JSON.stringify(driver.history[0].raw ?? {}).includes("AQID"));
  await driver.close();
});

test("settings are applied and read before push, and are scoped to a single connection", async context => {
  const { open, runtime, sdk, start, selections, events, init } = fixture(context);
  const operations = [];
  init.fast_mode_state = "off";
  let applied = { model: "default", effort: "low", apiProvider: "firstParty" };
  runtime.getSettings = async () => ({ applied, effective: { env: { sensitive: "private" } } });
  runtime.setModel = async model => { operations.push(["model", model]); applied = { ...applied, model, effort: null }; };
  runtime.setPermissionMode = async mode => { operations.push(["mode", mode]); return { mode }; };
  const driver = await open({ trustedConfig: "user", onSubmitted: id => operations.push(["submitted", id]) });
  assert.equal(driver.deferStart, true);
  assert.deepEqual(sdk.options.settingSources, ["user"]);
  assert.equal(driver.model, "default");
  assert.equal(driver.effort, "low");
  assert.deepEqual(driver.claude.agents, ["Explore"]);
  assert.deepEqual(driver.claude.mcp, [{ name: "luma", status: "connected" }]);
  assert.ok(driver.claude.modes.includes("plan"));
  assert.ok(!driver.claude.modes.includes("bypassPermissions"));
  assert.equal(driver.claude.fast, false);
  assert.equal(driver.models[1].image, false);
  assert.doesNotMatch(JSON.stringify(driver), /private|Do not forward/);
  await assert.rejects(driver.prompt({ content, claudeMode: "bypassPermissions" }));
  await assert.rejects(driver.prompt({ content: [{ type: "image", mimeType: "image/png", data: "YWJj" }], model: "other" }));
  assert.deepEqual(operations, []);
  const turn = await start(driver, { model: "other", fast: true, claudeMode: "plan" });
  assert.deepEqual(operations, [["model", "other"], ["mode", "plan"], ["submitted", turn.value.uuid]]);
  assert.deepEqual(selections, [{ effortLevel: null, fastMode: true }]);
  turn.send({ type: "system", subtype: "init", cwd, apiKeySource: "ANTHROPIC_API_KEY",
    model: "other", permissionMode: "plan", fast_mode_state: "on", skills: ["lint"],
    plugins: [{ name: "sample", path: "private" }] });
  turn.finish({ fast_mode_state: "on" });
  await turn.done;
  assert.ok(events.some(event => event.type === "configuration" && event.state === "confirmed"
    && event.mode === "plan" && event.model === "other" && event.fast));
  assert.ok(events.some(event => event.type === "catalog" && event.claude.skills.includes("lint")
    && event.claude.plugins.includes("sample")));
  assert.doesNotMatch(JSON.stringify(events), /private/);
});

test("refused, unverified or rerouted controls never submit or replay the draft", async context => {
  for (const failure of ["setModel", "setPermissionMode", "applyFlagSettings", "mode", "model", "account"]) {
    const { open, sdk, runtime, events } = fixture(context);
    const submitted = [];
    const driver = await open({ onSubmitted: id => submitted.push(id) });
    const original = runtime[failure];
    if (failure === "mode") runtime.setPermissionMode = async () => ({ mode: "acceptEdits" });
    else if (failure === "model") runtime.getSettings = async () => ({ applied: { model: "other" } });
    else if (failure === "account") runtime.accountInfo = async () => ({ apiProvider: "gateway" });
    else runtime[failure] = async () => { throw new Error(placeholder); };
    await assert.rejects(driver.prompt({ content, claudeMode: "plan" }), error => !error.message.includes(placeholder));
    assert.deepEqual(submitted, []);
    assert.ok(events.some(event => event.type === "configuration" && ["rejected", "adjusted"].includes(event.state)));
    assert.doesNotMatch(JSON.stringify(events), new RegExp(placeholder));
    if (failure === "account") {
      await assert.rejects(driver.prompt({ content }), /unavailable/);
      continue;
    }
    if (original) runtime[failure] = original;
    await driver.close();
    assert.equal((await sdk.messages.next()).done, true);
  }
});

test("commands and model capabilities refresh while idle, including after compaction", async context => {
  const { open, runtime, events, start } = fixture(context);
  const driver = await open();
  runtime.supportedModels = async () => [{ value: "changed", displayName: "Changed" }];
  runtime.push({ session_id: driver.sessionId, type: "system", subtype: "commands_changed",
    commands: [{ name: "login" }, { name: "build", description: "Build" }] });
  await nextTick();
  const commands = events.find(event => event.type === "commands");
  assert.deepEqual(commands.commands, [{ name: "build", description: "Build" }]);
  const refreshed = events.findLast(event => event.type === "catalog");
  assert.equal(refreshed.models[0].id, "changed");
  assert.ok(!refreshed.capabilities.includes("image"));
  await assert.rejects(driver.prompt({ content, model: "other" }));
  const turn = await start(driver, { model: "changed" });
  const count = events.filter(event => event.type === "catalog").length;
  turn.send({ type: "system", subtype: "compact_boundary" });
  turn.finish();
  await turn.done;
  await nextTick();
  assert.ok(events.filter(event => event.type === "catalog").length > count);
});

test("usage distinguishes this loop, cumulative estimates, rate observations and boundary-only context", async context => {
  const { open, runtime, start, events } = fixture(context);
  const summaries = [];
  runtime.getContextUsage = async options => { summaries.push(options); return { totalTokens: 39, maxTokens: 100 }; };
  const driver = await open();
  const turn = await start(driver);
  turn.send({ type: "rate_limit_event", rate_limit_info: { status: "allowed_warning", resetsAt: 123, utilization: 0.7,
    rateLimitType: "five_hour", secret: "private" } });
  turn.send({ type: "assistant", message: { content: [{ type: "text", text: "response" }] } });
  await nextTick();
  assert.deepEqual(summaries, []);
  const modelUsage = { demo: { inputTokens: 6, outputTokens: 3, cacheReadInputTokens: 2,
    cacheCreationInputTokens: 1, costUSD: 0.01, contextWindow: 200 } };
  turn.finish({ total_cost_usd: 0.01, modelUsage, usage: { input_tokens: 5, output_tokens: 2, cache_read_input_tokens: 2 } });
  await turn.done;
  await nextTick();
  const accounting = events.filter(event => event.type === "accounting");
  assert.deepEqual(accounting[0].limit, { status: "allowed_warning", resetsAt: 123, utilization: 0.7, rateLimitType: "five_hour" });
  assert.deepEqual(accounting[1].turn, { input: 5, output: 2, cacheRead: 2 });
  assert.deepEqual(accounting[1].models.demo, { input: 6, output: 3, cacheRead: 2, cacheWrite: 1, costUsd: 0.01 });
  assert.deepEqual(accounting[1].cumulative, accounting[1].models.demo);
  assert.deepEqual(summaries, [{ detail: "summary" }]);
  assert.ok(events.some(event => event.type === "usage" && event.used === 39 && event.total === 100));
  const second = await start(driver);
  second.finish({ total_cost_usd: 0.02, modelUsage: { demo: { inputTokens: 10 } } });
  await second.done;
  const latest = events.findLast(event => event.type === "accounting");
  assert.deepEqual(latest.cumulative, { input: 10, costUsd: 0.02 });
  assert.equal(latest.turn, undefined);
  assert.doesNotMatch(JSON.stringify(events), /private/);
});

test("MCP history, orphaned replies and forks omit echoed private text and image bytes", async context => {
  for (const fork of [true, false]) {
    const { open, sdk } = fixture(context);
    sdk.forkSession = async () => ({ sessionId: randomUUID() });
    sdk.getSessionMessages = async session_id => [
      { type: "assistant", session_id, message: { content: [
        { type: "tool_use", id: "display", name: "mcp__forms__display", input: { text: "private" } },
      ] } },
      { type: "user", session_id, message: { content: ["display", "missing"].map(tool_use_id => ({
        type: "tool_result", tool_use_id, content: [{ type: "text", text: "private" },
          { type: "image", source: { type: "base64", media_type: "image/png", data: "YWJj" } }],
      })) } },
    ];
    const driver = await open({ sessionId: randomUUID(), fork });
    assert.doesNotMatch(JSON.stringify(driver.history), /private|YWJj/);
    assert.ok(driver.history.some(event => event.status === "completed" && event.id === "display"));
  }
});

test("out-of-order assistant snapshots correct a single block and ignore duplicate stream UUIDs", async context => {
  const { open, start, events } = fixture(context);
  const turn = await start(await open());
  const stream = (event, uuid = randomUUID()) => turn.send({ type: "stream_event", event, uuid });
  const snapshot = (id, text) => turn.send({ type: "assistant", message: { id, content: [{ type: "text", text }] } });
  const duplicate = randomUUID();
  stream({ type: "message_start", message: { id: "one" } });
  const delta = { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "old" } };
  stream(delta, duplicate);
  stream(delta, duplicate);
  stream({ type: "message_start", message: { id: "two" } });
  stream({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "ne" } });
  snapshot("one", "corrected");
  snapshot("two", "new");
  snapshot("two", "new");
  turn.finish({ result: "new" });
  await turn.done;
  const text = events.filter(event => ["text", "snapshot"].includes(event.type));
  assert.deepEqual(text.map(event => [event.type, event.id, event.text]), [
    ["text", "one:0", "old"], ["text", "two:0", "ne"],
    ["snapshot", "one:0", "corrected"], ["text", "two:0", "w"],
  ]);
});

test("partial JSON is never approved or displayed and a complete tool result keeps command facts", async context => {
  const { start, open, sdk, events } = fixture(context);
  const turn = await start(await open({ approve: () => true }));
  const stream = event => turn.send({ type: "stream_event", event });
  const id = "build";
  const input = { command: "mvn test", cwd: "/tmp/project" };
  stream({ type: "message_start", message: { id: "request" } });
  stream({ type: "content_block_start", index: 0, content_block: { type: "tool_use", id, name: "Bash", input: {} } });
  stream({ type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: '{"command":"mvn' } });
  await nextTick();
  assert.ok(events.some(event => event.type === "tool" && event.id === id && !event.command));
  assert.doesNotMatch(JSON.stringify(events), /mvn/);
  const approve = () => sdk.options.canUseTool("Bash", input, { toolUseID: id, signal: new AbortController().signal });
  assert.equal((await approve()).behavior, "deny");
  stream({ type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: ' test","cwd":"/tmp/project"}' } });
  stream({ type: "content_block_stop", index: 0 });
  turn.send({ type: "assistant", message: { id: "request", content: [{ type: "tool_use", id, name: "Bash", input }] } });
  await nextTick();
  assert.equal((await approve()).behavior, "allow");
  turn.send({ type: "user", tool_use_result: { exitCode: 1 }, message: { content: [
    { type: "tool_result", tool_use_id: id, is_error: true, content: "compilation error" },
  ] } });
  turn.send({ type: "tool_progress", tool_use_id: id, tool_name: "Bash" });
  turn.finish();
  await turn.done;
  const result = events.findLast(event => event.id === id);
  assert.equal(result.status, "failed");
  assert.equal(result.command, input.command);
  assert.equal(result.cwd, input.cwd);
  assert.equal(result.exitCode, 1);
  assert.equal(result.output, "compilation error");
});

test("known child tasks stay on the originating turn after results, new turns and task restarts", async context => {
  const { open, start, events } = fixture(context);
  const driver = await open();
  const first = await start(driver);
  first.send({ type: "assistant", message: { content: [{ type: "tool_use", name: "Agent", id: "parent" }] } });
  const task = { type: "system", task_id: "child", run_id: "1", tool_use_id: "parent" };
  first.send({ ...task, subtype: "task_started", description: "Check", task_type: "local_agent" });
  first.send({ type: "assistant", parent_tool_use_id: "parent", agent_id: "child",
    message: { content: [{ type: "tool_use", id: "read", name: "Read", input: { file_path: "fixture" } }] } });
  first.finish({ result: "root" });
  await first.done;
  first.send({ ...task, subtype: "task_progress", summary: "reading" });
  await nextTick();
  const second = await start(driver);
  second.send({ ...task, subtype: "task_notification", status: "completed", summary: "done" });
  second.send({ ...task, subtype: "task_progress", summary: "stale" });
  second.send({ ...task, subtype: "task_notification", task_id: "unknown", status: "completed", summary: "foreign" });
  second.send({ type: "assistant", message: { content: [{ type: "tool_use", name: "Agent", id: "new" }] } });
  second.send({ ...task, subtype: "task_started", run_id: "2", tool_use_id: "new", description: "Again" });
  second.send({ ...task, subtype: "task_notification", status: "failed", summary: "stale" });
  second.send({ ...task, subtype: "task_notification", run_id: "2", tool_use_id: "new", status: "completed", summary: "new" });
  second.finish();
  await second.done;
  assert.equal(events.find(event => event.id === "read").parentId, "parent");
  const tasks = events.filter(event => event.kind === "task");
  assert.deepEqual(tasks.map(event => [event.turnId, event.parentId, event.status, event.output]), [
    [first.value.uuid, "parent", "running", undefined], [first.value.uuid, "parent", "running", "reading"],
    [first.value.uuid, "parent", "completed", "done"], [second.value.uuid, "new", "running", undefined],
    [second.value.uuid, "new", "completed", "new"],
  ]);
  assert.doesNotMatch(JSON.stringify(events), /foreign|stale/);
});

test("IDE grants require SDK provenance, one exact ID and an unexpired parent and signal", async context => {
  const { open, sdk, start, events } = fixture(context);
  const requests = [];
  const driver = await open({
    ideTool, approve: () => true,
    ide(request, signal) {
      requests.push(request);
      assert.ok(!signal.aborted);
      return { success: true, structuredContent: { version: 1, indexedFiles: 27 } };
    },
  });
  assert.equal(sdk.options.mcpServers.luma.tools[0].permission_policy, "always_ask");
  const turn = await start(driver);
  const controller = new AbortController();
  const permission = (toolUseID, overrides = {}, input = {}) => sdk.options.canUseTool(ideName, input, {
    toolUseID, signal: controller.signal, mcpServer: { source: "sdk", name: "luma" }, ...overrides,
  });
  const call = (id, args = {}) => sdk.handler(args, {
    signal: new AbortController().signal, _meta: { "claudecode/toolUseId": id },
  });
  turn.send({ type: "assistant", user_message_uuid: turn.value.uuid, message: { content: [
    { type: "tool_use", name: "Agent", id: "parent" },
    ...["spoof", "wrong", "forged", "revoked"].map(id => ({ type: "tool_use", name: ideName, id, input: {} })),
  ] } });
  turn.send({ type: "system", subtype: "task_started", task_id: "child", run_id: "run",
    tool_use_id: "parent", task_type: "local_agent" });
  turn.send({ type: "assistant", parent_tool_use_id: "parent", agent_id: "child",
    message: { content: [{ type: "tool_use", name: ideName, id: "verified", input: {} }] } });
  await nextTick();
  assert.equal((await permission("spoof", { mcpServer: { source: "user", name: "luma" } })).behavior, "deny");
  assert.equal((await permission("wrong", { agentID: "unknown" })).behavior, "deny");
  assert.equal((await permission("forged", {}, { session_id: driver.sessionId })).behavior, "deny");
  assert.equal((await call("spoof")).isError, true);
  assert.equal((await permission("verified", { agentID: "child" })).behavior, "allow");
  assert.equal((await call("other")).isError, true);
  assert.deepEqual((await call("verified")).structuredContent, { version: 1, indexedFiles: 27 });
  assert.equal((await call("verified")).isError, true);
  assert.equal((await permission("revoked")).behavior, "allow");
  controller.abort();
  assert.equal((await call("revoked")).isError, true);
  assert.deepEqual(requests, [{ tool: ideTool.name, callId: "verified", arguments: {}, parentId: "parent" }]);
  turn.finish();
  await turn.done;
  assert.equal((await call("verified")).isError, true);
  assert.doesNotMatch(JSON.stringify(events), /indexedFiles/);
});

test("the Claude code grant binds the parent, exact arguments, tool and live mode once", async context => {
  const { open, sdk, start, events } = fixture(context);
  const requests = [], approvals = [];
  const input = { action: "replace", reference: "ref", value: "private-marker" };
  const result = { version: 1, action: "replace", reference: "next", data: { applied: true }, locations: [] };
  const driver = await open({
    ideTool, codeTool, approve: request => { approvals.push(request); return true; },
    ide(request) { requests.push(request); return { success: true, structuredContent: result }; },
  });
  assert.ok(sdk.code);
  assert.equal(sdk.code.options.annotations.readOnlyHint, false);
  assert.deepEqual(sdk.options.mcpServers.luma.tools.map(tool => tool.permission_policy), ["always_ask", "always_ask"]);
  const turn = await start(driver);
  const signal = new AbortController().signal;
  const permission = (toolUseID, args = input, options = {}) => sdk.options.canUseTool(codeName, args, {
    toolUseID, signal, mcpServer: { source: "sdk", name: "luma" }, ...options,
  });
  const call = (id, args = input, handler = sdk.code.handler) => handler(args, {
    signal, _meta: { "claudecode/toolUseId": id },
  });
  turn.send({ type: "assistant", user_message_uuid: turn.value.uuid, message: { content: [
    { type: "tool_use", name: "Agent", id: "parent" },
    { type: "tool_use", name: codeName, id: "extra", input: { ...input, codeEdits: true } },
    { type: "tool_use", name: codeName, id: "typed", input: { ...input, value: false } },
    ...["spoof", "mismatch", "swap", "changed", "valid"].map(id => ({ type: "tool_use", name: codeName, id, input })),
  ] } });
  turn.send({ type: "system", subtype: "task_started", task_id: "child", run_id: "run",
    tool_use_id: "parent", task_type: "local_agent" });
  turn.send({ type: "assistant", parent_tool_use_id: "parent", agent_id: "child",
    message: { content: [{ type: "tool_use", name: codeName, id: "child-call", input }] } });
  await nextTick();
  assert.equal((await permission("extra", { ...input, codeEdits: true })).behavior, "deny");
  assert.equal((await permission("typed", { ...input, value: false })).behavior, "deny");
  assert.equal((await permission("spoof", input, { mcpServer: { source: "user", name: "luma" } })).behavior, "deny");
  assert.equal((await permission("child-call", input, { agentID: "child" })).behavior, "deny");
  assert.equal((await permission("mismatch", { ...input, reference: "other" })).behavior, "deny");
  assert.equal((await permission("swap")).behavior, "allow");
  assert.equal((await call("swap", {}, sdk.handler)).isError, true);
  assert.equal((await permission("changed")).behavior, "allow");
  assert.equal((await call("changed", { ...input, value: "other" })).isError, true);
  assert.equal((await call("changed")).isError, true);
  assert.equal((await permission("valid")).behavior, "allow");
  assert.deepEqual((await call("valid")).structuredContent, result);
  assert.equal((await call("valid")).isError, true);
  assert.deepEqual(requests, [{ tool: codeTool.name, callId: "valid", arguments: input, codeEdits: true }]);
  turn.send({ type: "user", message: { content: [
    { type: "tool_result", tool_use_id: "valid", content: "private-marker" },
  ] } });
  turn.finish();
  await turn.done;
  assert.doesNotMatch(JSON.stringify([events, approvals]), /private-marker/);
});

test("Claude plan mode supplies no edit authority and a mode change withdraws a pending code call", async context => {
  const { open, sdk, start } = fixture(context);
  const started = Promise.withResolvers(), late = Promise.withResolvers();
  const driver = await open({
    ideTool, codeTool, approve: () => true,
    ide(request, signal) { started.resolve({ request, signal }); return late.promise; },
  });
  const turn = await start(driver, { claudeMode: "plan" });
  const input = { action: "selection" };
  turn.send({ type: "assistant", user_message_uuid: turn.value.uuid, message: { content: [
    { type: "tool_use", name: codeName, id: "one", input },
  ] } });
  await nextTick();
  const signal = new AbortController().signal;
  const permission = await sdk.options.canUseTool(codeName, input, {
    toolUseID: "one", signal, mcpServer: { source: "sdk", name: "luma" },
  });
  assert.equal(permission.behavior, "allow");
  const reply = sdk.code.handler(input, { signal, _meta: { "claudecode/toolUseId": "one" } });
  const pending = await started.promise;
  assert.equal(pending.request.codeEdits, false);
  turn.send({ type: "system", subtype: "status", permissionMode: "default" });
  await nextTick();
  assert.equal(pending.signal.aborted, true);
  late.resolve({ success: true, structuredContent: {
    version: 1, action: "selection", reference: "ref", data: { text: "private-marker" }, locations: [],
  } });
  assert.equal((await reply).isError, true);
  turn.finish();
  await turn.done;
});

test("a mismatched Claude source aborts the outstanding host code request before a reply", async context => {
  const { open, sdk, start } = fixture(context);
  const started = Promise.withResolvers(), late = Promise.withResolvers();
  const driver = await open({
    ideTool, codeTool, approve: () => true,
    ide(_, signal) { started.resolve(signal); return late.promise; },
  });
  const turn = await start(driver);
  const input = { action: "replace", reference: "ref", value: "approved" };
  const send = args => turn.send({ type: "assistant", user_message_uuid: turn.value.uuid, message: {
    id: "same", content: [{ type: "tool_use", name: codeName, id: "one", input: args }],
  } });
  send(input);
  await nextTick();
  const signal = new AbortController().signal;
  const permission = await sdk.options.canUseTool(codeName, input, {
    toolUseID: "one", signal, mcpServer: { source: "sdk", name: "luma" },
  });
  assert.equal(permission.behavior, "allow");
  const reply = sdk.code.handler(input, { signal, _meta: { "claudecode/toolUseId": "one" } });
  const pending = await started.promise;
  send({ ...input, value: "changed" });
  await nextTick();
  assert.equal(pending.aborted, true);
  late.resolve({ success: true, structuredContent: {
    version: 1, action: "replace", reference: "next", data: { applied: true }, locations: [],
  } });
  assert.equal((await reply).isError, true);
  turn.finish();
  await turn.done;
});

test("terminal failures expose a bounded cause and usage, never raw API diagnostics", async context => {
  for (const subtype of ["error_max_turns", "error_max_budget_usd", "error_max_structured_output_retries"]) {
    const { open, start, events } = fixture(context);
    const turn = await start(await open());
    turn.finish({ subtype, errors: ["private"], usage: { input_tokens: 8 } });
    await assert.rejects(turn.done);
    assert.ok(events.some(event => event.type === "extension" && event.title.includes(subtype)));
    assert.ok(events.some(event => event.type === "accounting" && event.turn.input === 8));
    assert.doesNotMatch(JSON.stringify(events), /private/);
  }
});

test("the actual answering model takes precedence over an initial alias in plan mode", async context => {
  const { open, start, events, runtime } = fixture(context);
  runtime.supportedModels = async () => [
    { value: "haiku", resolvedModel: "claude-haiku", supportsAutoMode: true },
    { value: "sonnet", resolvedModel: "claude-sonnet" },
  ];
  runtime.getSettings = async () => ({ applied: { model: "claude-haiku" } });
  const driver = await open();
  assert.deepEqual(driver.models.map(item => item.autoMode), [true, false]);
  await assert.rejects(driver.prompt({ content, model: "sonnet", claudeMode: "auto" }));
  const turn = await start(driver, { model: "haiku", claudeMode: "plan" });
  turn.send({ type: "system", subtype: "init", cwd, apiKeySource: "ANTHROPIC_API_KEY", model: "claude-haiku",
    permissionMode: "plan", fast_mode_state: "off" });
  turn.send({ type: "stream_event", event: { type: "message_start", message: { id: "reply", model: "claude-sonnet" } } });
  turn.send({ type: "assistant", message: { id: "reply", model: "claude-sonnet", content: [{ type: "text", text: "ok" }] } });
  turn.finish({ fast_mode_state: "off" });
  await turn.done;
  const final = events.findLast(event => event.type === "configuration");
  assert.equal(final.state, "adjusted");
  assert.equal(final.model, "sonnet");
  assert.equal(final.mode, "plan");
});

test("an idle context summary is session-scoped; a newer turn discards an old response", async context => {
  const { runtime, open, start, events } = fixture(context);
  const replies = [];
  runtime.getContextUsage = () => new Promise(resolve => replies.push(resolve));
  const driver = await open();
  const first = await start(driver);
  first.finish();
  await first.done;
  const second = await start(driver);
  replies.shift()({ totalTokens: 777 });
  second.finish();
  await second.done;
  replies.shift()({ totalTokens: 88, rawMaxTokens: 110, maxTokens: 100 });
  await nextTick();
  const usage = events.filter(event => event.type === "usage");
  assert.equal(usage.length, 1);
  assert.equal(usage[0].turnId, undefined);
  assert.equal(usage[0].used, 88);
  assert.equal(usage[0].total, 110);
});

test("a cancelled preflight never pushes input, even when an in-flight settings RPC resolves", async context => {
  const { runtime, sdk, open } = fixture(context);
  const submitted = [];
  let release;
  runtime.setModel = () => new Promise(resolve => { release = resolve; });
  const driver = await open({ onSubmitted: id => submitted.push(id) });
  const result = driver.prompt({ content });
  await nextTick();
  await driver.interrupt();
  release();
  assert.equal(await result, "interrupted");
  assert.deepEqual(submitted, []);
  assert.equal((await sdk.messages.next()).done, true);
});

test("an IDE call interrupted while the host is reading cannot return data or transfer to another session", async context => {
  const { sdk, open, start } = fixture(context);
  let release;
  let cancelled;
  const driver = await open({
    ideTool, approve: () => true,
    ide(_, signal) { cancelled = signal; return new Promise(resolve => { release = resolve; }); },
  });
  const turn = await start(driver);
  const id = "shared-id";
  turn.send({ type: "assistant", user_message_uuid: turn.value.uuid,
    message: { content: [{ type: "tool_use", name: ideName, id, input: {} }] } });
  await nextTick();
  const options = {
    toolUseID: id, signal: new AbortController().signal, mcpServer: { name: "luma", source: "sdk" },
  };
  const extra = { signal: options.signal, _meta: { "claudecode/toolUseId": id } };
  assert.equal((await sdk.options.canUseTool(ideName, {}, options)).behavior, "allow");
  const other = fixture(context);
  const second = await other.start(await other.open({ ideTool, approve: () => true, ide: () => assert.fail() }));
  assert.equal((await other.sdk.handler({}, extra)).isError, true);
  const read = sdk.handler({}, extra);
  await nextTick();
  await driver.interrupt();
  assert.equal(cancelled.aborted, true);
  release({ success: true, structuredContent: { version: 1, indexedFiles: 42 } });
  assert.equal((await read).isError, true);
  turn.finish();
  assert.equal(await turn.done, "interrupted");
  second.finish();
  await second.done;
});

test("ExitPlanMode is a per-call approval, with the actual mode coming from SDK status", async context => {
  const { start, open, sdk, events } = fixture(context);
  const approvals = [];
  const driver = await open({ approve: request => { approvals.push(request); return true; }, ask: () => assert.fail() });
  const turn = await start(driver, { claudeMode: "plan" });
  const input = { plan: "Inspect the test before editing it." };
  turn.send({ type: "assistant", message: { content: [{ type: "tool_use", id: "exit", name: "ExitPlanMode", input }] } });
  await nextTick();
  const options = { toolUseID: "exit", signal: new AbortController().signal };
  const approved = await sdk.options.canUseTool("ExitPlanMode", input, options);
  assert.equal(approved.behavior, "allow");
  assert.equal(approved.updatedPermissions, undefined);
  assert.equal(JSON.parse(approvals[0].detail).input.plan, input.plan);
  assert.equal((await sdk.options.canUseTool("ExitPlanMode", input, options)).behavior, "deny");
  assert.equal(approvals.length, 1);
  turn.send({ type: "system", subtype: "status", permissionMode: "default" });
  turn.finish();
  await turn.done;
  const receipt = events.findLast(event => event.type === "configuration");
  assert.equal(receipt.state, "adjusted");
  assert.equal(receipt.mode, "default");
});

test("byte-split replies, repeated assistant UUIDs and corrected snapshots agree with history", async context => {
  const { open, start, events, sdk } = fixture(context);
  const turn = await start(await open());
  const id = "answer";
  const uuid = randomUUID();
  const original = "修复 🌏 一";
  const corrected = "修复 🌏 二";
  turn.send({ type: "stream_event", event: { type: "message_start", message: { id } } });
  const decoder = new TextDecoder();
  for (const byte of Buffer.from(original)) {
    const text = decoder.decode(Uint8Array.of(byte), { stream: true });
    if (text) turn.send({ type: "stream_event",
      event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } } });
  }
  const snapshot = text => ({ type: "assistant", uuid, message: { id, content: [{ type: "text", text }] } });
  turn.send(snapshot(original));
  turn.send(snapshot(original));
  turn.send(snapshot(corrected));
  turn.finish({ result: corrected });
  await turn.done;
  const projected = events.filter(event => event.type === "text" || event.type === "snapshot");
  assert.equal(projected.filter(event => event.type === "snapshot").length, 1);
  assert.equal(projected.at(-1).id, "answer:0");
  assert.equal(projected.at(-1).text, corrected);
  sdk.getSessionMessages = async session_id => [{ ...snapshot(corrected), session_id }];
  const replay = await open({ sessionId: randomUUID() });
  assert.equal(replay.history.find(event => event.type === "text").text, corrected);
});

test("credential-changing trusted settings and unbound IDE frames fail closed", async context => {
  const { runtime, open } = fixture(context);
  runtime.getSettings = async () => ({ effective: { env: { ANTHROPIC_BASE_URL: "https://example.invalid" } } });
  await assert.rejects(open({ trustedConfig: "user" }));
  const isolated = fixture(context);
  const driver = await isolated.open({ ideTool, approve: () => true, ide: () => assert.fail() });
  const turn = await isolated.start(driver);
  turn.send({ type: "assistant", session_id: undefined, user_message_uuid: turn.value.uuid,
    message: { content: [{ type: "tool_use", name: ideName, id: "unbound", input: {} }] } });
  await nextTick();
  const permission = await isolated.sdk.options.canUseTool(ideName, {}, {
    toolUseID: "unbound", signal: new AbortController().signal, mcpServer: { name: "luma", source: "sdk" },
  });
  assert.equal(permission.behavior, "deny");
  turn.finish();
  await turn.done;
});

test("identity changes while approving a tool invalidate the pending response", async context => {
  const { sdk, start, open, account } = fixture(context);
  const driver = await open({ approve: () => { account.organization = "another-organization"; return true; } });
  const turn = await start(driver);
  turn.send({ type: "assistant", message: { content: [{ type: "tool_use", name: "Bash", id: "cmd", input: { command: "pwd" } }] } });
  await nextTick();
  const done = turn.done.catch(() => "closed");
  const permission = await sdk.options.canUseTool("Bash", { command: "pwd" }, {
    toolUseID: "cmd", signal: new AbortController().signal,
  });
  assert.equal(permission.behavior, "deny");
  assert.equal(await done, "closed");
  await assert.rejects(driver.prompt({ content }), /unavailable/);
});

test("streamed text and thinking never publish split credentials, even without a snapshot", async context => {
  for (const final of ["snapshot", "disconnect", "interrupt"]) {
    const { open, start, events, runtime } = fixture(context);
    const driver = await open();
    const turn = await start(driver);
    const stream = event => turn.send({ type: "stream_event", event });
    stream({ type: "message_start", message: { id: "fragmented" } });
    const secrets = [placeholder, ["sk", "ant", "marker42"].join("-"), "Bearer synthetic9",
      "https://example.invalid/?access_token=only-in-input", "https://name:passphrase@host/"];
    const visible = type => events.filter(event => event.type === type).map(event => event.text).join("");
    for (const [index, type] of ["text", "thought"].entries()) {
      const body = "OK " + secrets.join(" , ") + " end.";
      const field = type === "text" ? "text" : "thinking";
      stream({ type: "content_block_start", index, content_block: { type: field, [field]: "OK s" } });
      for (const byte of Buffer.from(body.slice(4))) {
        stream({ type: "content_block_delta", index, delta: {
          type: field + "_delta", [field]: String.fromCharCode(byte),
        } });
      }
      if (final === "snapshot") {
        stream({ type: "content_block_stop", index });
        turn.send({ type: "assistant", message: { id: "fragmented", content: [{ type: field, [field]: body }] } });
      }
    }
    if (final === "disconnect") {
      await nextTick();
      runtime.destroy(new Error("connection closed"));
      await assert.rejects(turn.done);
    } else {
      if (final === "interrupt") {
        await nextTick();
        await driver.interrupt();
      }
      turn.finish();
      assert.equal(await turn.done, final === "snapshot" ? "completed" : "interrupted");
    }
    for (const type of ["text", "thought"]) {
      const delivered = visible(type);
      assert.ok(!secrets.some(value => delivered.includes(value)));
      assert.ok(!/marker42|synthetic9|only-in-input|name:passphrase/.test(delivered));
      assert.ok(delivered.startsWith("OK ") && delivered.endsWith(" end."));
      assert.equal(delivered.match(/\[redacted\]/g)?.length, 5);
    }
    assert.equal(events.filter(event => event.type === "snapshot").length, 0);
  }
});

test("ordinary short deltas render immediately and tentative prefixes release on mismatch or stop", async context => {
  const { open, start, events } = fixture(context);
  const turn = await start(await open());
  const stream = event => turn.send({ type: "stream_event", event });
  stream({ type: "message_start", message: { id: "quick" } });
  const send = text => stream({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
  const rendered = () => events.filter(event => event.type === "text").map(event => event.text).join("");
  send("OK");
  await nextTick();
  assert.equal(rendered(), "OK");
  send(" synthetic-fix");
  await nextTick();
  assert.equal(rendered(), "OK ");
  send("ed. ");
  await nextTick();
  assert.equal(rendered(), "OK synthetic-fixed. ");
  send("tests");
  stream({ type: "content_block_stop", index: 0 });
  turn.finish();
  await turn.done;
  assert.equal(rendered(), "OK synthetic-fixed. tests");
});

test("background task levels preserve ownership, revoke absent agents and await the terminal summary", async context => {
  const { open, start, sdk, events } = fixture(context);
  const driver = await open({ ideTool, approve: () => true, ide: () => assert.fail() });
  const turn = await start(driver);
  const row = { task_id: "known", run_id: "2", task_type: "local_agent", description: "Read" };
  const level = tasks => turn.send({ type: "system", subtype: "background_tasks_changed", tasks });
  level([row, { ...row, task_id: "unknown" }]);
  turn.send({ type: "assistant", user_message_uuid: turn.value.uuid,
    message: { content: [{ type: "tool_use", id: "parent", name: "Agent" }] } });
  turn.send({ type: "system", subtype: "task_started", ...row, tool_use_id: "parent" });
  level([{ ...row, run_id: "1", description: "stale" }]);
  level([]);
  level([]);
  turn.send({ type: "assistant", parent_tool_use_id: "parent", agent_id: row.task_id,
    message: { content: [{ type: "tool_use", id: "late", name: ideName, input: {} }] } });
  await nextTick();
  const permission = await sdk.options.canUseTool(ideName, {}, {
    toolUseID: "late", agentID: row.task_id, signal: new AbortController().signal,
    mcpServer: { name: "luma", source: "sdk" },
  });
  assert.equal(permission.behavior, "deny");
  const taskEvents = () => events.filter(event => event.kind === "task");
  assert.equal(taskEvents().length, 2);
  assert.equal(taskEvents().at(-1).status, "running");
  assert.equal(taskEvents().at(-1).background, false);
  assert.match(taskEvents().at(-1).output, /unconfirmed/i);
  turn.finish();
  await turn.done;
  const next = await start(driver);
  level([row]);
  turn.send({ type: "system", subtype: "task_progress", ...row, summary: "running again" });
  turn.send({ type: "system", subtype: "task_updated", ...row, patch: { status: "completed" } });
  level([]);
  const notification = { type: "system", subtype: "task_notification", ...row, tool_use_id: "parent", status: "completed",
    summary: "confirmed summary" };
  turn.send(notification);
  turn.send(notification);
  next.finish();
  await next.done;
  const updates = taskEvents();
  assert.equal(updates.at(-2).status, "completed");
  assert.equal(updates.at(-2).final, undefined);
  assert.equal(updates.at(-1).status, "completed");
  assert.equal(updates.at(-1).final, true);
  assert.equal(updates.at(-1).output, "confirmed summary");
  assert.ok(updates.every(event => event.turnId === turn.value.uuid && event.parentId === "parent"));
  assert.ok(updates.some(event => event.background === true && event.output === "running again"));
  assert.doesNotMatch(JSON.stringify(updates), /stale|unknown/);
});

test("a complete dedicated credential takes precedence over ambiguous marker suffixes at block stop", async context => {
  for (const ending of ["s", "H", "b", "bear", "htt"]) {
    const marker = placeholder + "-" + ending;
    process.env.ANTHROPIC_API_KEY = marker;
    const { open, start, events } = fixture(context);
    const driver = await open();
    const turn = await start(driver);
    const stream = event => turn.send({ type: "stream_event", event });
    stream({ type: "message_start", message: { id: "overlap" } });
    stream({ type: "content_block_start", index: 0, content_block: { type: "text", text: "test " } });
    for (const text of marker) {
      stream({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
    }
    stream({ type: "content_block_stop", index: 0 });
    turn.finish();
    await turn.done;
    const visible = events.filter(event => event.type === "text").map(event => event.text).join("");
    assert.ok(!visible.includes(placeholder));
    assert.equal(visible, "test [redacted]");
    await driver.close();
  }
});
