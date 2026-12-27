// The Rust owner writes this module and exactly one provider into a private SDK directory.
import { createInterface as lumaLines } from "node:readline";

const lumaInput = lumaLines({ input: process.stdin, crlfDelay: Infinity });
const lumaPending = new Map();
const lumaTurns = new Map();
const lumaOpening = [];
let lumaDriver, lumaTurn, lumaCompleted, lumaSequence = 0, lumaClosing = false;
function lumaWrite(frame) {
  if (lumaClosing) return;
  // A blocked parent cannot receive cancellation either. Stop accepting work
  // before buffered output grows without limit, and never replay a write.
  if (process.stdout.writableLength > 32 * 1024 * 1024) return lumaInput.close();
  process.stdout.write(JSON.stringify(frame) + "\n");
}
function lumaWithdrawAll() {
  for (const request of lumaPending.values()) request.withdraw();
}
function lumaRequest(method, request, signal) {
  const turn = lumaTurn;
  const cancel = method === "ide/read" ? { success: false }
    : method === "approve" ? false : { action: "cancel" };
  if (!turn?.submitted || turn.stopping || signal?.aborted || lumaClosing || lumaPending.size >= 128) return Promise.resolve(cancel);
  // Approval and form IDs can collide or be reused by different SDKs and subagents.
  const id = String(++lumaSequence);
  return new Promise(resolve => {
    function withdraw() {
      lumaWrite({ method: "withdraw", params: { id, turnId: turn.id } });
      answer();
    }
    function answer(result) {
      if (!lumaPending.delete(id)) return;
      signal?.removeEventListener("abort", withdraw);
      if (!result || turn !== lumaTurn || turn.stopping || signal?.aborted || lumaClosing) return resolve(cancel);
      if (method === "ide/read") {
        if (!["luma_code_v1", "luma_resources_v1"].includes(request.tool)) return resolve(result.success === true ? result : cancel);
        if (result.success === true) {
          const { version, action, reference, data, locations } = result.structuredContent ?? {};
          if (version !== 1 || action !== request.arguments?.action || typeof reference !== "string" || !reference ||
              !data || typeof data !== "object" || Array.isArray(data) || !Array.isArray(locations)) return resolve(cancel);
          return resolve({ success: true, structuredContent: { version, action, reference, data, locations } });
        }
        const reason = result.errorMessage;
        if (result.success === false && typeof reason === "string" && reason.length > 0 && reason.length <= 512) {
          return resolve({ success: false, errorMessage: reason });
        }
        return resolve(cancel);
      }
      if (method === "approve") return resolve(result.allow === true);
      if (result.action === "decline") return resolve({ action: "decline" });
      if (result.action !== "accept" || !result.content || typeof result.content !== "object" ||
          Array.isArray(result.content)) return resolve(cancel);
      resolve({ action: "accept", content: result.content });
    }
    lumaPending.set(id, { answer, withdraw });
    signal?.addEventListener("abort", withdraw, { once: true });
    lumaWrite({ id, method, params: { ...request, sessionId: lumaDriver.sessionId, turnId: turn.id } });
  });
}
async function lumaFinish(turn, status) {
  // The SDK may echo the final input UUID on the result itself. Allow its
  // receipt to settle before the terminal frame, without waiting on unread input.
  if (!turn.submitted) {
    if (turn === lumaTurn) {
      lumaTurn = undefined;
      lumaWrite({ id: turn.request, error: { code: -32002 } });
    }
    return;
  }
  turn.finishing = true;
  if (turn.steering) await new Promise(resolve => setImmediate(resolve));
  if (turn !== lumaTurn) return;
  lumaWithdrawAll();
  lumaTurn = undefined;
  lumaWrite({ method: "turn/completed", params: { turn: { id: turn.id, status } } });
  if (status === "completed" && !turn.stopping) {
    lumaCompleted = turn;
    if (turn.suggestion) lumaSuggest(turn, turn.suggestion);
  }
}
function lumaSuggest(turn, text) {
  // An SDK result and its suggestion can already be buffered together.
  // The owner needs the completion frame before the optional suggestion.
  if (lumaTurn === turn) turn.suggestion = text;
  else if (lumaCompleted === turn) {
    lumaCompleted = undefined;
    lumaWrite({ method: "prompt_suggestion", params: { turnId: turn.id, text } });
  }
}
function lumaSubmitted(nativeId) {
  const turn = lumaTurn;
  if (!turn || turn.submitted) return;
  turn.submitted = true;
  if (nativeId) {
    lumaTurns.set(nativeId, turn.id);
    if (lumaTurns.size > 1024) lumaTurns.delete(lumaTurns.keys().next().value);
  }
  lumaWrite({ id: turn.request, result: { turn: { id: turn.id } } });
}
function lumaEvent(event) {
  if (!lumaDriver) {
    if (lumaOpening.length >= 64) throw new Error("Too many initialization events");
    lumaOpening.push(event);
    return;
  }
  const nativeTurnId = event.turnId;
  const turnId = lumaDriver.deferStart ? lumaTurns.get(nativeTurnId) : lumaTurn?.id;
  if (!turnId && !["commands", "catalog", "configuration", "accounting", "usage"].includes(event.type)) return;
  // Raw SDK messages may include private form replies and tool arguments.
  const { raw, ...payload } = event;
  lumaWrite({ method: "event", params: { ...payload, sessionId: lumaDriver.sessionId, nativeTurnId, turnId } });
}
async function lumaDispatch({ id, method, params, result }) {
  if (!method) {
    lumaPending.get(id)?.answer(result);
    return;
  }
  if (method === "diagnose" && !lumaDriver) {
    lumaWrite({ id, result: await diagnose({
      cwd: params.cwd, executable: params.executable, clientVersion: process.env.LUMA_OPENCODE_CLIENT_VERSION,
    }) });
  } else if (method === "open" && !lumaDriver) {
    lumaDriver = await createDriver({
      ...params,
      clientVersion: process.env.LUMA_OPENCODE_CLIENT_VERSION,
      connectIde: typeof connectOpenCodeIde === "function" && params.ideTool
        ? context => connectOpenCodeIde(context, {
          definition: params.ideTool, codeTool: params.codeTool, resourceTool: params.resourceTool,
          request: (request, signal) => lumaRequest("ide/read", request, signal),
        }) : undefined,
      approve: (request, signal) => lumaRequest("approve", request, signal),
      ask: (request, signal) => lumaRequest("form", request, signal),
      disconnected: () => lumaWrite({ method: "disconnected" }),
      emit: lumaEvent,
      onSubmitted: lumaSubmitted,
      ide: (request, signal) => lumaRequest("ide/read", {
        ...request, sessionId: lumaDriver?.sessionId,
      }, signal),
    });
    const { sessionId, version, capabilities, models, model, effort, commands, history, claude, openCode } = lumaDriver;
    for (const { raw, ...event } of history ?? []) lumaWrite({ method: "history", params: event });
    lumaWrite({ id, result: { sessionId, version, capabilities, models, model, effort, commands, claude, openCode } });
    for (const event of lumaOpening.splice(0)) lumaEvent(event);
  } else if (method === "turn/start" && lumaDriver && !lumaTurn) {
    const turn = { id: String(++lumaSequence), request: id };
    lumaCompleted = undefined;
    lumaTurn = turn;
    if (!lumaDriver.deferStart) lumaSubmitted();
    try {
      const status = params.promptSuggestions === true
        ? await lumaDriver.prompt(params, text => lumaSuggest(turn, text))
        : await lumaDriver.prompt(params);
      await lumaFinish(turn, ["completed", "interrupted", "unconfirmed"].includes(status) ? status : "failed");
    } catch {
      await lumaFinish(turn, "failed");
    }
  } else if (method === "disableSuggestions" && lumaDriver?.disableSuggestions) {
    lumaCompleted = undefined;
    if (lumaTurn) delete lumaTurn.suggestion;
    await lumaDriver.disableSuggestions();
    lumaWrite({ id, result: {} });
  } else if (method === "turn/cancelStart" && lumaDriver?.deferStart) {
    if (lumaTurn && !lumaTurn.submitted && params.request === lumaTurn.request) {
      lumaTurn.stopping = true;
      await lumaDriver.interrupt();
    }
    lumaWrite({ id, result: {} });
  } else if (method === "turn/interrupt" && lumaTurn && params.turnId === lumaTurn.id) {
    lumaTurn.stopping = true;
    lumaWithdrawAll();
    await lumaDriver.interrupt();
    lumaWrite({ id, result: {} });
  } else if (method === "turn/steer" && lumaTurn && !lumaTurn.stopping && !lumaTurn.steering &&
             !lumaTurn.finishing && params.expectedTurnId === lumaTurn.id && lumaDriver.steer) {
    const turn = lumaTurn;
    turn.steering = true;
    try {
      await lumaDriver.steer(params);
      if (turn !== lumaTurn || turn.stopping) throw new Error("Turn ended before steering acknowledgement");
      lumaWrite({ id, result: { turnId: turn.id } });
    } finally {
      turn.steering = false;
    }
  } else {
    lumaWrite({ id, error: { code: -32601 } });
  }
}
lumaInput.on("line", line => {
  let frame;
  try {
    frame = JSON.parse(line);
  } catch {
    lumaInput.close();
    return;
  }
  lumaDispatch(frame).catch(() => lumaWrite({ id: frame.id, error: { code: -32000 } }));
});
process.once("SIGTERM", () => lumaInput.close());
lumaInput.once("close", async () => {
  lumaClosing = true;
  lumaWithdrawAll();
  const deadline = setTimeout(() => process.exit(1), 1500);
  deadline.unref();
  try {
    await lumaDriver?.close();
  } finally {
    process.exit(0);
  }
});
