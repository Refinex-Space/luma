import { createServer } from "node:http";
import { once } from "node:events";
import { randomUUID } from "node:crypto";
let calls = 0;
const endpoint = createServer(async (request, response) => {
  if (request.url.split("?")[0] !== "/v1/messages") return response.writeHead(404).end();
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  const { model, messages } = JSON.parse(Buffer.concat(chunks));
  const tool = ++calls % 2 === 1;
  const output = messages.at(-1).content;
  const result = Array.isArray(output) && output.find(part => part.type === "tool_result");
  const observed = JSON.stringify(result ?? null).includes("indexedFiles");
  response.writeHead(200, { "Content-Type": "text/event-stream" });
  function send(type, value = {}) {
    response.write(`event: ${type}\ndata: ${JSON.stringify({type, ...value})}\n\n`);
  }
  send("message_start", {message: { type:"message", id: `msg_${randomUUID()}`, role:"assistant", model,
    content:[], usage:{input_tokens:13,output_tokens:0},stop_reason:null,stop_sequence:null }});
  send("content_block_start", {index:0, content_block: tool
    ? { type:"tool_use",id:`toolu_${randomUUID()}`,name:"mcp__luma__luma_project_overview_v1",input:{} }
    : { type:"text",text:"" }});
  send("content_block_delta", {index:0, delta: tool
    ? {type:"input_json_delta",partial_json:"{}"}
    : {type:"text_delta",text:observed ? "count received" : result ? "withheld" : "missing"}});
  send("content_block_stop", {index:0});
  send("message_delta", {delta:{stop_reason:tool ? "tool_use" : "end_turn",stop_sequence:null},usage:{output_tokens:4}});
  send("message_stop");
  response.end();
});
endpoint.listen(0,"127.0.0.1");
await once(endpoint,"listening");
export const url = `http://127.0.0.1:${endpoint.address().port}`;
if (process.argv[2] === "port") console.log(endpoint.address().port);
