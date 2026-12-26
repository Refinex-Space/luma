// The installed ACP agent exposes MCP through its own Code Mode catalog.
// Only call the generated local fixture tool, never execute returned text.
import { createServer } from "node:http";
import { randomUUID } from "node:crypto";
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
  const direct = tools?.find(tool => /^luma[a-f0-9]{12}_luma_project_overview_v1$/.test(tool.function.name));
  const viaCatalog = namespace && tools?.some(tool => tool.function.name === "execute");
  const call = latest?.role === "user" && (viaCatalog || direct);
  const received = latest?.role === "tool" && /"indexedFiles"\s*:\s*3\b/.test(String(latest.content));
  response.writeHead(200, { "Content-Type": "text/event-stream" });
  const id = "chatcmpl-" + randomUUID();
  const send = (delta, finish = null) => {
    const chunk = { id, object: "chat.completion.chunk", model, created: 1,
      choices: [{ index: 0, delta, finish_reason: finish }],
      usage: finish ? { prompt_tokens: 4, completion_tokens: 2, total_tokens: 6 } : undefined };
    response.write("data: " + JSON.stringify(chunk) + "\n\n");
  };
  send({ role: "assistant" });
  if (call) {
    const action = direct ? { name: direct.function.name, arguments: "{}" }
      : { name: "execute", arguments: JSON.stringify({ code: "return await tools." + namespace + ".luma_project_overview_v1({})" }) };
    send({ tool_calls: [{ index: 0, id: "call_" + randomUUID(), type: "function", function: action }] });
  } else {
    send({content: received ? "count received" : latest?.role === "tool" ? "withheld" : "no tool"});
  }
  send({}, call ? "tool_calls" : "stop");
  response.end("data: [DONE]\n\n");
});
endpoint.listen(0,"127.0.0.1",()=>console.log(endpoint.address().port));
