// Exercise the installed App Server in a fresh home. The loopback peer sees
// the provider's actual tool catalog and intentionally has no resource grant.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, mkdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";

assert.equal(process.platform, "darwin", "This probe needs the macOS process sandbox");
const binary = realpathSync(execFileSync("/usr/bin/which", ["codex"], { encoding: "utf8" }).trim());
const root = realpathSync(mkdtempSync(join(tmpdir(), "luma-resources-")));
const home = join(root, "home");
const cwd = join(root, "工作区 sample");
mkdirSync(home);
mkdirSync(cwd);
const name = "luma_resources_v1";
const api = createServer();
let round = 0;
let count = 0;
let toolCalls = 0;
let sawDenial = false;
let available = false;
api.on("request", async (request, response) => {
    if (request.url !== "/v1/responses" || request.method !== "POST" || request.headers.authorization) {
        response.writeHead(404).end();
        return;
    }
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const input = JSON.parse(Buffer.concat(chunks));
    const tools = input.tools.filter(tool => tool.name === name);
    assert(tools.length <= 1, "duplicate definition");
    available = tools.length === 1;
    const use = available && !count++;
    if (available && !use) {
        const item = input.input.findLast(entry => entry.call_id === "call_resource" + round);
        sawDenial = JSON.stringify(item ?? {}).includes("not_shared");
    }
    const item = use
        ? { type: "function_call", name, id: "fc_resource" + round, call_id: "call_resource" + round,
            arguments: JSON.stringify({action: "database.list"}) }
        : { type: "message", id: "msg_resource" + round, role: "assistant", phase: "final_answer",
            status: "completed", content: [{ type: "output_text", text: "checked" }] };
    const id = "resp_resource" + round + "-" + count;
    const body = [
        { type: "response.created", response: {id} },
        { type: "response.output_item.added", item },
        { type: "response.output_item.done", item },
        { type: "response.completed", response: {id, usage: {input_tokens: 8, output_tokens: 4, total_tokens: 12}} },
    ].map(event => "event: " + event.type + "\ndata: " + JSON.stringify(event) + "\n\n").join("");
    response.writeHead(200, {"Content-Type": "text/event-stream", Connection: "close"}).end(body);
});
api.listen(0, "127.0.0.1");
await once(api, "listening");
const port = api.address().port;
const origin = "http://127.0.0.1:" + port;
const config = [
    'model_provider = "fixture"', 'model = "gpt-5.4"', 'check_for_update_on_startup = false',
    'cli_auth_credentials_store = "file"', 'chatgpt_base_url = "' + origin + '/backend-api"',
    'openai_base_url = "' + origin + '/v1"', '[analytics]', 'enabled = false',
    '[features]', 'enable_request_compression = false', '[model_providers.fixture]',
    'name = "fixture"', 'base_url = "' + origin + '/v1"', 'wire_api = "responses"',
    'requires_openai_auth = false', 'request_max_retries = 0', 'stream_max_retries = 0',
];
writeFileSync(join(home, "config.toml"), config.join("\n") + "\n", {mode: 0o600});
const policy = [
    "(version 1)", "(allow default)", "(deny network-outbound network-inbound)",
    '(allow network-outbound (remote ip "localhost:' + port + '"))',
    '(deny file-read* file-write* (subpath "/Users"))', '(allow file-read* (literal ' + JSON.stringify(binary) + '))',
    '(deny file-write*)', '(allow file-write* (subpath ' + JSON.stringify(root) + ') (literal "/dev/null"))',
].join("\n");

async function check(method, prior) {
    round++;
    count = toolCalls = 0;
    sawDenial = available = false;
    const child = spawn("/usr/bin/sandbox-exec", ["-p", policy, binary, "app-server", "--listen", "stdio://"], {
        cwd, env: {HOME: root, CODEX_HOME: home, TMPDIR: root, SHELL: "/bin/sh", PATH: "/usr/bin:/bin:/usr/sbin:/sbin",
            NO_PROXY: "127.0.0.1,localhost", GIT_CONFIG_NOSYSTEM: "1"},
        stdio: ["pipe", "pipe", "ignore"],
    });
    const exited = once(child, "exit");
    const lines = createInterface({input: child.stdout})[Symbol.asyncIterator]();
    const timeout = setTimeout(() => child.kill("SIGKILL"), 30000);
    const send = value => child.stdin.write(JSON.stringify(value) + "\n");
    async function receive() {
        const row = await lines.next();
        assert(!row.done, "App Server stopped before completing " + method);
        return JSON.parse(row.value);
    }
    async function rpc(id, operation, params) {
        send({id, method: operation, params});
        for (;;) {
            const message = await receive();
            if (message.id !== id || message.method) continue;
            assert(!message.error, operation + " rejected with code " + message.error?.code);
            return message.result;
        }
    }
    try {
        await rpc(1, "initialize", {clientInfo:{name:"luma",version:"test"}, capabilities:{experimentalApi:true}});
        send({method:"initialized"});
        const definition = {name, description:"List shared fixture databases only", deferLoading:false,
            inputSchema:{type:"object",properties:{action:{type:"string",enum:["database.list"]}},
                required:["action"],additionalProperties:false}};
        const params = {cwd, modelProvider:"fixture", sandbox:"read-only", approvalPolicy:"on-request",
            ...(prior ? {threadId:prior} : {dynamicTools:[definition], historyMode:"paginated"})};
        const thread = (await rpc(2, method, params)).thread.id;
        if (prior) assert.equal(thread === prior, method === "thread/resume");
        await rpc(3, "turn/start", {threadId:thread, input:[{type:"text",text:"Check resource discovery " + round}]});
        for (;;) {
            const frame = await receive();
            if (frame.method === "item/tool/call") {
                assert.equal(frame.params.threadId, thread);
                assert.equal(frame.params.tool, name);
                assert.deepEqual(frame.params.arguments, {action:"database.list"});
                toolCalls++;
                send({id:frame.id,result:{success:false,contentItems:[{type:"inputText",text:"not_shared"}]}});
            }
            if (frame.method === "turn/completed") {
                assert.equal(frame.params.turn.status, "completed");
                break;
            }
        }
        console.log(JSON.stringify({method,available,toolCalls,sawDenial}));
        assert(available && toolCalls === 1 && sawDenial);
        return thread;
    } finally {
        child.stdin.end();
        await exited;
        clearTimeout(timeout);
    }
}
try {
    const thread = await check("thread/start");
    await check("thread/resume",thread);
    await check("thread/fork",thread);
} finally {
    api.close();
    await once(api,"close");
    rmSync(root,{recursive:true,force:true});
}
