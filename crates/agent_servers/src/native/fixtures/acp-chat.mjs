// The installed ACP agent exposes MCP through its own Code Mode catalog.
// Only call the generated local fixture tool, never execute returned text.
import { createServer } from "node:http";
import { randomUUID } from "node:crypto";
const codeTool = process.argv[2] === "code";
import { readFileSync } from "node:fs";
const contract = codeTool && JSON.parse(readFileSync(new URL("./code-contract.json", import.meta.url)));
const resources = codeTool && await import("./resource-contract.mjs");
let editStep = 0, reference, stale, check = 0, probingResources = false;
const endpoint = createServer(async (request, response) => {
  if (request.url !== "/v1/chat/completions" || request.method !== "POST") return response.writeHead(404).end();
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  const { messages, tools, model, stream } = JSON.parse(Buffer.concat(chunks));
  if (!stream || model !== "test") return response.writeHead(400).end();
  const catalog = JSON.stringify(messages.filter(item => item.role === "system" || item.role === "developer"));
  // 2.6.7 advertises just the namespace, 2.4.4 also lists its methods.
  const namespace = catalog.match(/(?:tools\.|- )(luma[a-f0-9]{12})\b/)?.[1];
  const latest = messages.findLast(message => ["user", "tool"].includes(message.role));
  let method = codeTool ? "luma_code_v1" : "luma_project_overview_v1";
  let direct = tools?.find(tool => tool.function.name === namespace + "_" + method);
  const viaCatalog = namespace && tools?.some(tool => tool.function.name === "execute");
  let probe;
  const call = latest?.role === "user" && (viaCatalog || direct);
  let answer = latest?.role === "tool" ? "withheld" : "no tool";
  if (latest?.role === "tool") {
    const text = String(latest.content);
    if (!codeTool && /"indexedFiles"\s*:\s*3\b/.test(text)) answer = "count received";
    if (codeTool && !probingResources && /"reference"/.test(text)) {
      const data = JSON.parse(text);
      if (typeof data.reference === "string" && /^[0-9a-f-]{36}$/.test(data.reference)) {
        if (data.data?.applied) stale = reference;
        reference = data.reference;
        if (data.locations?.[0]?.path === "a.rs" && data.locations[0].line === 1 && data.locations[0].byteColumn === 5) {
          if (data.data?.text === "draft" && data.data.unsaved) answer = "selection received";
          if (data.data?.applied && !data.data.saved) answer = "edit received";
        }
      }
    }
  }
  if (codeTool && latest?.role === "tool" && stale && editStep === 3) {
    const expected = ["test", "build"].includes(contract[check - 1]?.action) ? "tasks_disabled" : "stale";
    if (!probingResources && check > 0 && !String(latest.content).includes(expected)) answer = "unexpected response at probe " + check;
    else if (check < contract.length) probe = { ...contract[check++], reference: stale };
    else {
      const response = resources.resourceStep(probingResources ? latest.content : undefined);
      probingResources = Boolean(response.input);
      if (response.input) {
        probe = response.input;
        method = "luma_resources_v1";
        direct = tools?.find(tool => tool.function.name === namespace + "_" + method);
      } else {
        answer = response.text === "resources verified" ? "edit received, 20 stale actions and 2 restricted tasks rejected" : response.text;
      }
    }
  }
  response.writeHead(200, { "Content-Type": "text/event-stream" });
  const id = "chatcmpl-" + randomUUID();
  const send = (delta, finish = null) => {
    const chunk = { id, object: "chat.completion.chunk", model, created: 1,
      choices: [{ index: 0, delta, finish_reason: finish }],
      usage: finish ? { prompt_tokens: 4, completion_tokens: 2, total_tokens: 6 } : undefined };
    response.write("data: " + JSON.stringify(chunk) + "\n\n");
  };
  send({ role: "assistant" });
  if (call || probe) {
    const input = probe ?? (codeTool
      ? editStep++ === 0 ? {action:"selection"} : {action:"replace", reference, value: editStep === 3 ? "fixed" : "discard"}
      : {});
    const action = direct ? { name: direct.function.name, arguments: JSON.stringify(input) }
      : { name: "execute", arguments: JSON.stringify({ code: "return await tools." + namespace + "." + method + "(" + JSON.stringify(input) + ")" }) };
    send({ tool_calls: [{ index: 0, id: "call_" + randomUUID(), type: "function", function: action }] });
  } else {
    send({content: answer});
  }
  send({}, call || probe ? "tool_calls" : "stop");
  response.end("data: [DONE]\n\n");
});
endpoint.listen(0,"127.0.0.1",()=>console.log(endpoint.address().port));
