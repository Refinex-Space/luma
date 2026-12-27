// Only the sandboxed test host imports this loopback Chat Completions service.
import { createServer } from "node:http";
import { once } from "node:events";
import { randomUUID } from "node:crypto";
const code = process.env.LUMA_TEST_CODE === "1" && await import("./claude-opencode-code.mjs");

const endpoint = createServer(async (request, response) => {
  if (request.url !== "/v1/chat/completions" || request.method !== "POST") {
    return response.writeHead(404).end();
  }
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  const { model, messages, tools, stream } = JSON.parse(Buffer.concat(chunks));
  if (!stream || model !== "test") return response.writeHead(400).end();
  const target = code ? /^luma[a-f0-9]+_luma_code_v1$/ : /^luma[a-f0-9]+_luma_project_overview_v1$/;
  const definition = tools?.find(item => target.test(item.function.name))?.function;
  let name = definition?.name;
  const latest = messages.findLast(message => ["user", "tool"].includes(message.role));
  const received = latest?.role === "tool" && JSON.stringify(latest).includes("indexedFiles");
  const answer = code ? code.reply(definition?.parameters, latest?.role === "tool" ? latest.content : undefined)
    : name && latest?.role === "user" ? { input: {} } : { text: received ? "count received" : name ? "withheld" : "missing" };
  if (answer.resource) {
    name = name.replace(/luma_code_v1$/, "luma_resources_v1");
    if (!tools.some(tool => tool.function.name === name)) throw new Error("Missing resource tool");
  }
  const tool = answer.input !== undefined;
  response.writeHead(200, { "Content-Type": "text/event-stream" });
  const id = "chatcmpl-" + randomUUID();
  const send = (delta, finish = null) => {
    const chunk = { id, object: "chat.completion.chunk", model, created: 1,
      choices: [{ index: 0, delta, finish_reason: finish }],
      usage: finish ? { prompt_tokens: 4, completion_tokens: 2, total_tokens: 6 } : undefined };
    response.write("data: " + JSON.stringify(chunk) + "\n\n");
  };
  send({ role: "assistant" });
  if (tool) {
    send({ tool_calls: [{ index: 0, id: "call_" + randomUUID(), type: "function",
      function: { name, arguments: JSON.stringify(answer.input) } }] });
  } else {
    send({ content: answer.text });
  }
  send({}, tool ? "tool_calls" : "stop");
  response.end("data: [DONE]\n\n");
});
endpoint.listen(0, "127.0.0.1");
await once(endpoint, "listening");
const port = endpoint.address().port;
if (process.argv[2] === "port") {
  console.log(port);
} else {
  process.env.OPENCODE_CONFIG_CONTENT = JSON.stringify({
    enabled_providers: ["fixture"], model: "fixture/test",
    provider: { fixture: { name: "Fixture", npm: "@ai-sdk/openai-compatible",
      options: { baseURL: "http://127.0.0.1:" + port + "/v1", apiKey: "fixture" },
      models: { test: { name: "Test" } } } },
  });
}
