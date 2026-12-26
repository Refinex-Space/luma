// The Rust owner writes this module and exactly one provider into a private SDK directory.
import { createInterface as lumaLines } from "node:readline";

const lumaInput = lumaLines({ input: process.stdin, crlfDelay: Infinity });
const lumaPending = new Map();
let lumaDriver, lumaTurn, lumaCompleted, lumaSequence = 0, lumaClosing = false;
function lumaWrite(frame) {
  if (!lumaClosing) process.stdout.write(JSON.stringify(frame) + "\n");
}
function lumaWithdrawAll() {
  for (const request of lumaPending.values()) request.withdraw();
}
function lumaRequest(method, request, signal) {
  const turn = lumaTurn;
  const cancel = method === "approve" ? false : { action: "cancel" };
  if (!turn || turn.stopping || signal?.aborted || lumaClosing) return Promise.resolve(cancel);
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
      if (method === "approve") return resolve(result.allow === true);
      if (result.action === "decline") return resolve({ action: "decline" });
      if (result.action !== "accept" || !result.content || typeof result.content !== "object" ||
          Array.isArray(result.content)) return resolve(cancel);
      resolve({ action: "accept", content: result.content });
    }
    lumaPending.set(id, { answer, withdraw });
    signal?.addEventListener("abort", withdraw, { once: true });
    lumaWrite({ id, method, params: { ...request, turnId: turn.id } });
  });
}
async function lumaFinish(turn, status) {
  // The SDK may echo the final input UUID on the result itself. Allow its
  // receipt to settle before the terminal frame, without waiting on unread input.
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
async function lumaDispatch({ id, method, params, result }) {
  if (!method) {
    lumaPending.get(id)?.answer(result);
    return;
  }
  if (method === "diagnose" && !lumaDriver) {
    lumaWrite({ id, result: await diagnose({ cwd: params.cwd, executable: params.executable }) });
  } else if (method === "open" && !lumaDriver) {
    lumaDriver = await createDriver({
      ...params,
      approve: (request, signal) => lumaRequest("approve", request, signal),
      ask: (request, signal) => lumaRequest("form", request, signal),
      disconnected: () => lumaWrite({ method: "disconnected" }),
      emit: event => {
        if (lumaTurn) lumaWrite({
          method: "event",
          params: { ...event, nativeTurnId: event.turnId, turnId: lumaTurn.id },
        });
      },
    });
    const { sessionId, version, capabilities, models, model, effort, commands, history } = lumaDriver;
    for (const event of history ?? []) lumaWrite({ method: "history", params: event });
    lumaWrite({ id, result: { sessionId, version, capabilities, models, model, effort, commands } });
  } else if (method === "turn/start" && lumaDriver && !lumaTurn) {
    const turn = { id: String(++lumaSequence) };
    lumaCompleted = undefined;
    lumaTurn = turn;
    lumaWrite({ id, result: { turn: { id: turn.id } } });
    try {
      const status = params.promptSuggestions === true
        ? await lumaDriver.prompt(params, text => lumaSuggest(turn, text))
        : await lumaDriver.prompt(params);
      await lumaFinish(turn, ["completed", "interrupted"].includes(status) ? status : "failed");
    } catch {
      await lumaFinish(turn, "failed");
    }
  } else if (method === "disableSuggestions" && lumaDriver?.disableSuggestions) {
    lumaCompleted = undefined;
    if (lumaTurn) delete lumaTurn.suggestion;
    await lumaDriver.disableSuggestions();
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
