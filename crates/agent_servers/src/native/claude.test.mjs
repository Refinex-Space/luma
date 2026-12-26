import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, realpath, rm } from "node:fs/promises";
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

beforeEach(async context => {
  const config = await mkdtemp(join(tmpdir(), "luma-claude-test-"));
  process.env.CLAUDE_CONFIG_DIR = config;
  process.env.ANTHROPIC_API_KEY = placeholder;
  context.after(() => rm(config, { recursive: true }));
});

function fixture(context) {
  const events = [];
  const selections = [];
  const account = { apiKeySource: "ANTHROPIC_API_KEY", apiProvider: "firstParty", tokenSource: "none" };
  const init = { account, claude_code_version: "fixture" };
  const runtime = Object.assign(new Readable({ objectMode: true, read() {} }), {
    initializationResult: async () => init,
    supportedCommands: async () => [
      { name:"compact", description:"Summarize" }, { name:"login", description:"Account" },
    ],
    supportedModels: async () => [
      { value: "default", displayName: "Default", supportsEffort: true, supportedEffortLevels: ["low", "max"] },
      { value: "other", displayName: "Other", supportsFastMode: true },
    ],
    applyFlagSettings: async settings => selections.push(settings),
    interrupt: async () => ({ still_queued: [] }),
    close: () => runtime.push(null),
  });
  const sdk = {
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
    const driver = await createDriver({ cwd, emit: event => events.push(event), ...params }, sdk);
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
  assert.deepEqual(options.settingSources, ["user"]);
  assert.equal(options.env.CLAUDE_CONFIG_DIR, process.env.CLAUDE_CONFIG_DIR);
  assert.equal(options.env.CLAUDE_CODE_OAUTH_TOKEN, undefined);
  assert.equal(options.env.ANTHROPIC_BASE_URL, undefined);
  assert.equal(options.skills, "all");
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
  assert.deepEqual(selections, [{ model: null, effortLevel: "max", fastMode: false }]);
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
      const { model, messages } = JSON.parse(Buffer.concat(chunks).toString());
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      function send(type, params) {
        response.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...params })}\n\n`);
      }
      send("message_start", { message: {
        type: "message", id: `msg_${randomUUID()}`, role: "assistant", model, content: [],
        usage: { input_tokens: 12, output_tokens: 0 }, stop_reason: null, stop_sequence: null,
      } });
      const block = await reply(messages);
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
