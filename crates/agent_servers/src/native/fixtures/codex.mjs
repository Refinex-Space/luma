import assert from "node:assert/strict";
import { createInterface } from "node:readline";

const scenario = process.argv[2];
const cwd = process.cwd();
const send = value => process.stdout.write(JSON.stringify(value) + "\n");
let initialized = false;
let accountReads = 0;
let turn = 0;
let threadId = "thread-1";
let turnId;
function notify(method, params, id) {
  send({ method, id, params: { threadId, turnId, ...params } });
}
for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params, result, error } = JSON.parse(line);
  const reply = result => send({ id, result });
  if (method === "initialize") {
    assert.equal(params.clientInfo.name, "luma");
    assert.equal(params.capabilities.experimentalApi, false);
    reply({ userAgent: "luma/0.177.3 fixture" });
    continue;
  }
  if (method === "initialized") {
    initialized = true;
    continue;
  }
  assert(initialized);
  switch (method) {
    case "account/read":
      accountReads++;
      reply({ account: scenario === "logged-out" ? null : {
        type: scenario === "api-key" ? "apiKey" : "chatgpt", planType: "plus"
      }, userId: scenario === "missing" ? null : scenario === "switch" && accountReads > 1 ? "second" : "first" });
      break;
    case "model/list":
      assert.equal(params.modelProvider, "openai");
      reply(params.cursor ? { data: [{ id: "text", inputModalities: ["text"], ...(scenario==="defaults" ? { defaultReasoningEffort:"low", supportedReasoningEfforts:[{reasoningEffort:"low"}] } : {}) }] } : {
        data: [{ id: "fixture", model: "fixture", inputModalities: ["text","image"],
          defaultReasoningEffort:"medium", supportedReasoningEfforts: [{ reasoningEffort: "high" }, {reasoningEffort:"medium"}], additionalSpeedTiers: ["fast"] }],
        nextCursor: "page2"
      });
      break;
    case "skills/list":
      assert.deepEqual(params.cwds, [cwd]);
      reply({ data: [{ cwd, skills:[
        { name:"review", description:"Review a diff", enabled:true, path:cwd+"/review/SKILL.md" },
        { name:"hidden", description:"Disabled", enabled:false, path:cwd+"/hidden/SKILL.md" }
      ] }] });
      break;
    case "thread/compact/start":
      turnId = "compact-1";
      notify("turn/started",{turn:{id:turnId}});
      reply({});
      notify("item/completed",{item:{type:"contextCompaction",id:"compaction"}});
      notify("turn/completed",{turn:{id:turnId,status:"completed"}});
      break;
    case "thread/read":
      reply({ thread: { id: params.threadId, cwd: scenario === "foreign" ? "/" : cwd, modelProvider: "openai" } });
      break;
    case "thread/start":
    case "thread/fork":
    case "thread/resume": {
      assert.equal(params.modelProvider, "openai");
      assert.equal(params.cwd, cwd);
      assert.equal(params.approvalPolicy, "on-request");
      assert.equal(params.sandbox, "read-only");
      if (method === "thread/fork") threadId = "fork-2";
      const turns = method === "thread/start" ? [] : [{ status: "completed", items: [
        { id: "user", type: "userMessage", content: [{type:"text", text:"before"}] },
        { id: "message", type: "agentMessage", text:"after" }
      ] }];
      reply({ thread:{ id:threadId, cwd, modelProvider:"openai", turns }, model:"fixture", cwd,
        modelProvider:scenario === "reroute" ? "other" : "openai", approvalPolicy: "on-request",
        sandbox: { type:"readOnly",networkAccess: false }, approvalsReviewer:"user" });
      break;
    }
    case "turn/start": {
      assert.equal(params.threadId, threadId);
      assert.equal(params.input[0].text, "question");
      assert.equal(params.approvalPolicy, "on-request");
      assert.equal(params.sandboxPolicy.networkAccess, false);
      turnId = "turn-" + ++turn;
      notify("item/agentMessage/delta", { itemId:"msg", delta:"before" });
      reply({ turn:{id:turnId,status:"inProgress"} });
      notify("item/agentMessage/delta", { itemId:"late", delta:"foreign", threadId:"other" });
      notify("item/agentMessage/delta", { itemId:"late", delta:"stale", turnId:"turn-0" });
      notify("item/completed", { item: { type:"agentMessage", id:"msg", text:"before and after" } });
      if (scenario === "disconnect") process.exit(1);
      if (scenario === "malformed") { process.stdout.write("invalid\n"); break; }
      if (scenario === "changed") { send({method:"account/updated",params:{authMode:"apikey"}}); break; }
      if (scenario === "patch") {
        notify("item/started", { item:{ id:"patch",type:"fileChange", changes:[{path:"file",diff:"+old"}] } });
        notify("item/fileChange/requestApproval", {itemId:"patch",reason:"Apply changes"}, "preview");
        notify("item/fileChange/patchUpdated", {itemId:"patch",changes:[{path:"file",diff:"+new"}]});
        break;
      }
      if (scenario === "interrupt") break;
      if (scenario === "failed") { notify("turn/completed",{turn:{id:turnId,status:"failed"}}); break; }
      notify("item/started", { item:{ id:"tool",type:"commandExecution", command:"pwd" } });
      notify("item/commandExecution/outputDelta", {itemId:"tool",delta:"ok"});
      notify("item/commandExecution/requestApproval", {kind:"command",itemId:"tool",command:"pwd",cwd}, 7);
      notify("item/commandExecution/requestApproval", {kind:"command",itemId:"other",command:"ls",cwd}, "7");
      notify("future/request", {}, 19);
      break;
    }
    case "turn/steer":
      assert.equal(params.expectedTurnId, turnId);
      assert.equal(params.input[0].text, "question");
      reply({turnId});
      break;
    case "turn/interrupt":
      assert.equal(params.turnId, turnId);
      notify("turn/completed", {turn:{ id:turnId, status:"interrupted" }});
      reply({});
      break;
    case undefined:
      if (id === "preview") {
        assert.equal(result.decision, "decline");
        notify("turn/completed",{turn:{id:turnId,status:"completed"}});
        break;
      }
      if (id === 19) { assert.equal(error.code,-32601); break; }
      if (id === 7) { assert.equal(result.decision, "accept"); break; }
      assert.equal(id, "7");
      assert.equal(result.decision, "decline");
      notify("item/completed", {item:{type:"commandExecution",id:"tool",command:"pwd",aggregatedOutput:"ok",exitCode:0,status:"completed"}});
      notify("item/completed", {item:{type:"fileChange",id:"patch",changes:[{path:"example",diff:"+1"}]}});
      notify("item/completed", {item:{type:"mcpToolCall",id:"mcp",server:"fixture",tool:"ping",result:{ok:true}}});
      notify("item/completed", {item:{type:"collabAgentToolCall",id:"child",tool:"spawnAgent",agentsStates:{}}});
      notify("item/completed", {item:{type:"contextCompaction",id:"compact"}});
      notify("thread/tokenUsage/updated", {tokenUsage:{modelContextWindow:8192,last:{totalTokens:42,inputTokens:40,outputTokens:2}}});
      notify("extension/future", {custom:"retained",authorization:"not retained"});
      notify("turn/completed", {turn:{ id:turnId, status:"completed" }});
      break;
    default: assert.fail(method);
  }
}
