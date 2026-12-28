import assert from "node:assert/strict";
import { appendFileSync, readFileSync } from "node:fs";
import { win32 } from "node:path";
import { createInterface } from "node:readline";

const scenario = process.argv[2];
const cwd = scenario === "windows-cwd" ? process.argv[3] : process.cwd();
function checkDirectory(directory) {
  if (scenario === "windows-cwd") {
    assert.equal(win32.toNamespacedPath(directory), win32.toNamespacedPath(cwd));
  } else {
    assert.equal(directory, cwd);
  }
}
const send = value => process.stdout.write(JSON.stringify(value) + "\n");
let initialized = false;
let accountReads = 0;
let quotaReads = 0;
let turn = 0;
let threadId = "thread-1";
let turnId;
let probeCount = 0;
let pendingSample;
let cancelledSample;
const recovered = ["completed", "interrupted", "failed"];
function notify(method, params, id) {
  send({ method, id, params: { threadId, turnId, ...params } });
}
for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params, result, error } = JSON.parse(line);
  const reply = result => send({ id, result });
  if (method === "initialize") {
    assert.equal(params.clientInfo.name, "luma");
    if (scenario === "stable" && params.capabilities.experimentalApi) {
      send({id,error:{code:-32602,message:"unsupported capabilities"}});
      continue;
    }
    assert.equal(params.capabilities.experimentalApi, !["login-only","stable"].includes(scenario));
    assert.equal(params.capabilities.requestAttestation, false);
    reply({ userAgent: ["recover-write","stable","plan-mode","ide-calls"].includes(scenario) ? "luma/0.179.0 fixture" : scenario === "sample-old" ? "luma/0.163.0 fixture" : scenario === "sample-legacy" ? "luma/0.164.0 fixture" : "luma/0.177.3 fixture" });
    continue;
  }
  if (method === "initialized") {
    initialized = true;
    continue;
  }
  assert(initialized);
  switch (method) {
    case "account/rateLimits/read":
      if (scenario === "catalog") {
        assert.equal(params.threadId,threadId);
        reply({ordinaryUsageAllowed:true,rateLimitsByLimitId:{
          codex:{limitId:"codex",primary:{usedPercent:30+(++quotaReads),windowDurationMins:300}},
          more:{limitId:"more",primary:{usedPercent:85,windowDurationMins:300}},
        }});
        break;
      }
      reply({});
      break;
    case "account/read":
      accountReads++;
      reply({ account: scenario === "logged-out" ? null : {
        type: scenario === "api-key" ? "apiKey" : "chatgpt", planType: scenario === "settle" && accountReads >= 3 ? "pro" : "plus"
      }, userId: scenario === "missing" ? null : (scenario === "switch" && accountReads > 1)
        || (scenario === "sample-account" && accountReads === 3) ? "second" : "first" });
      break;
    case "configRequirements/read":
      reply({requirements:null});
      break;
    case "permissionProfile/list":
      reply({data:[{id:":read-only",allowed:true},{id:":workspace",allowed:true},{id:":danger-full-access",allowed:true}],nextCursor:null});
      break;
    case "experimentalFeature/list":
      reply({data:[{name:"guardian_approval",enabled:true,stage:"stable"}],nextCursor:null});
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
      assert(Array.isArray(params.cwds) && params.cwds.length === 1);
      checkDirectory(params.cwds[0]);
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
    case "thread/items/list": {
      assert.equal(scenario, "recover-write");
      assert.equal(params.turnId, "write");
      assert.equal(params.sortDirection, "asc");
      const item = params.cursor
        ? { type:"fileChange", id:"change", status:"completed", changes:[
            {path:"Order.java",kind:{type:"update"},diff:"+Order"},
            {path:"Test.java",kind:{type:"add"},diff:"+Test"},
          ] }
        : { type:"userMessage",id:"input",content:[{type:"text",text:"question"}] };
      reply({data:[{turnId:"write", item}],nextCursor:params.cursor?null:"p2"});
      break;
    }
    case "thread/turns/list":
      if (scenario === "recover-write") {
        assert.equal(readFileSync(process.argv[3], "utf8"), "write\n");
        reply({data:[{id:"write",status:"completed",itemsView:"summary",items:[]}]});
        break;
      }
      if (scenario === "paged-media") {
        assert.equal(params.itemsView, "full");
        assert.equal(params.sortDirection, "asc");
        const item = params.cursor
          ? {type:"agentMessage",text:"next",id:"answer"}
          : {type:"userMessage",id:"first",content:[{type:"image",url:"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}]};
        reply({data:[{status:"completed",items:[item]}],nextCursor:params.cursor?null:"next"});
        break;
      }
      assert.equal(scenario, "settle");
      assert.deepEqual(params, {threadId, sortDirection:"desc", limit:1, itemsView:"notLoaded"});
      reply({data:[{id:turnId,status:recovered[turn-1],completedAt:123,items:[]}]});
      break;
    case "thread/list":
      assert.equal(params.currentAccountOnly,true);
      if (scenario === "windows-cwd") assert.equal(params.cwd, cwd);
      assert.deepEqual(params.includedThreadIds,["thread-1"]);
      reply({data:scenario==="foreign-account"?[]:[{id:"thread-1",cwd,modelProvider:"openai"}]});
      break;
    case "thread/read":
      if (scenario === "slow-read") break;
      if (scenario === "settle") {
        assert.deepEqual(params, {threadId, includeTurns:false});
        if (probeCount++ === 0) {
          send({id, error:{code:-32000, message:"temporarily unavailable"}});
          break;
        }
        const type = turn === 3 ? "systemError" : "idle";
        reply({thread:{id:threadId,status:{type}}});
        break;
      }
      if (scenario === "active") {
        reply({thread:{id:threadId,status:{type:"active",activeFlags:[]}}});
        notify("hook/completed", {run:{id:"hook",executionMode:"sync",eventName:"stop"}});
        notify("error", {willRetry:true});
        notify("item/agentMessage/delta", {itemId:"late", delta:"continued"});
        notify("turn/completed", {turn:{id:turnId,status:"completed"}});
        break;
      }
      if (scenario.startsWith("restore-")) {
        reply({thread:{id:params.threadId,cwd,modelProvider:"openai",
          model:scenario==="restore-missing"?"removed":"fixture",
          reasoningEffort:scenario==="restore-invalid"?"extra":"high",
          approvalsReviewer:"auto_review",sandbox:{type:"dangerFullAccess"},serviceTier:"fast"}});
        break;
      }
      reply({ thread: { id: params.threadId, cwd: scenario === "foreign" ? "/" : cwd, modelProvider: "openai" } });
      break;
    case "thread/start":
    case "thread/fork":
    case "thread/resume": {
      assert.equal(params.modelProvider, "openai");
      if (scenario === "stable") {
        assert.equal(params.dynamicTools, undefined);
        assert.equal(params.historyMode, undefined);
      }
      if (scenario === "recover-write" && method === "thread/resume") {
        assert.equal(params.excludeTurns, true);
        assert.equal(params.dynamicTools, undefined);
      }
      checkDirectory(params.cwd);
      assert.equal(params.approvalPolicy, "on-request");
      assert.equal(params.sandbox, "read-only");
      if (scenario.startsWith("restore-")) {
        assert.equal(params.approvalsReviewer,"user");
        assert.equal(params.model,scenario==="restore-missing"?undefined:"fixture");
        assert.deepEqual(params.config,scenario==="restore-valid"?{model_reasoning_effort:"high"}:undefined);
        assert.equal(params.serviceTier,undefined);
      }
      if (method === "thread/fork") threadId = "fork-2";
      const turns = method === "thread/start" ? [] : [{ status: "completed", items: [
        { id: "user", type: "userMessage", content: [{type:"text", text:"before"}] },
        { id: "message", type: "agentMessage", text:"after" }
      ] }];
      if (scenario === "view-history") {
        turns[0].items.splice(1,0,{type:"imageView",id:"seen",path:"/private/example.jpg"});
      }
      if (scenario === "images") {
        const data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        turns[0].items[0].content.unshift({type:"image",url:"data:image/png;base64,"+data});
        turns[0].items.push({type:"imageGeneration",status:"completed",id:"generated",result:data},
          {id:"mcp",type:"mcpToolCall",server:"test",tool:"view",status:"completed",result:{content:[
            {type:"text",text:"rendered"},{type:"image",mimeType:"image/png",data}
          ]}});
      }
      reply({ thread:{ id:threadId, cwd, modelProvider:"openai", turns }, model:"fixture", cwd,
        ...(scenario.startsWith("restore-") ? {reasoningEffort:params.config?.model_reasoning_effort ?? "medium"} : {}),
        ...(scenario === "paged-media" ? {turnsBackwardsCursor:"older"} : {}),
        modelProvider:scenario === "reroute" ? "other" : "openai", approvalPolicy: "on-request",
        sandbox: { type:"readOnly",networkAccess: false }, approvalsReviewer:"user" });
      break;
    }
    case "thread/sample": {
      assert.equal(params.threadId, threadId);
      assert.equal(params.expectedTurnId, turnId);
      assert.equal(params.disableMcp, true);
      assert.equal(params.interruptOnCancel, scenario === "sample-legacy" ? undefined : true);
      assert.equal(params.turnTrigger, "automation");
      assert.equal(params.effort, "low");
      assert.equal(params.model, undefined);
      assert.equal(params.input, undefined);
      assert.match(params.prompt, /Do not call tools/);
      assert.match(params.prompt, /fixture instruction/);
      assert.ok(!["sample-old", "sample-account", "sample-failed", "sample-limited"].includes(scenario));
      notify("thread/sample/textDelta", {requestId:id,delta:"prediction-only delta"});
      if (scenario === "sample-cancel" || scenario === "sample-next") {
        pendingSample = id;
        notify("account/rateLimits/updated", {rateLimits:{primary:{windowDurationMins:300,usedPercent:10}}});
      } else if (scenario === "sample-unsupported") {
        send({id,error:{code:-32601,message:"prediction-only failure"}});
      } else {
        reply({
          sourceTurnId:scenario === "sample-wrong" ? "unrelated" : turnId,
          text:scenario === "sample-no-text" ? null : "prediction-only response",
          inputTokens:42, cachedInputTokens:30, outputTokens:8,
        });
      }
      break;
    }
    case "thread/sample/cancel":
      assert.ok(pendingSample);
      assert.deepEqual(params, {requestId:pendingSample});
      cancelledSample = {id, request:pendingSample};
      pendingSample = undefined;
      notify("account/rateLimits/updated", {rateLimits:{primary:{windowDurationMins:300,usedPercent:20}}});
      break;
    case "turn/start": {
      assert.equal(params.threadId, threadId);
      assert.equal(params.approvalsReviewer, "user");
      if (scenario.startsWith("sample-")) {
        assert.equal(params.input[0].text, "question");
        assert.equal(params.effort, "medium");
        assert.equal(params.sandboxPolicy.type, "readOnly");
        assert.equal(params.approvalPolicy, "on-request");
        if (turn === 1 && ["sample-cancel", "sample-next"].includes(scenario)) {
          // Both late control replies arrive inside a blocking main-turn RPC.
          send({id:cancelledSample.request, result:{sourceTurnId:turnId,text:"prediction-only stale"}});
          send({id:cancelledSample.id,error:{code:-32000,message:"prediction-only cleanup"}});
        }
        turnId = "turn-" + ++turn;
        reply({turn:{id:turnId,status:"inProgress"}});
        if (scenario === "sample-limited" && turn === 1) {
          notify("account/rateLimits/updated", {rateLimits:{primary:{windowDurationMins:300,usedPercent:100}}});
        }
        notify("turn/completed",{turn:{id:turnId,status:scenario === "sample-failed" && turn === 1 ? "failed" : "completed"}});
        break;
      }
      if (scenario === "reject-once") {
        turn++;
        if (turn === 1) {
          assert.equal(params.input[0].text, "question");
          send({id,error:{code:-32600,message:"unsafe server details"}});
          break;
        }
        assert.equal(turn, 2);
        assert.equal(params.input[0].text,"corrected");
        reply({turn:{id:"second",status:"inProgress"}});
        notify("turn/completed",{turn:{id:"second",status:"completed"}});
        break;
      }
      if (scenario === "recover-write") {
        turnId="write";
        reply({turn:{id:turnId,status:"inProgress"}});
        appendFileSync(process.argv[3], "write\n");
        notify("item/commandExecution/requestApproval", {kind:"command",itemId:"after-write",command:"check",cwd}, 7);
        process.exitCode=1;
        process.stdin.destroy();
        break;
      }
      if (scenario === "plan-mode") {
        turnId = "plan-" + ++turn;
        assert.equal(params.collaborationMode.mode, turn === 1 ? "plan" : "default");
        assert.equal(params.input[0].text, "question");
        reply({turn:{id:turnId,status:"inProgress"}});
        if (turn===1) {
          notify("item/plan/delta",{ itemId:"body",delta:"start"});
          notify("item/completed",{ item:{id:"body",type:"plan",text:"start and finish"}});
          notify("turn/plan/updated",{explanation:"scope",plan:[{step:"Review",status:"completed"}]});
        }
        notify("turn/completed",{turn:{id:turnId,status:"completed"}});
        break;
      }
      if (scenario === "ide-calls") {
        turnId="read";
        reply({turn:{id:turnId,status:"inProgress"}});
        notify("item/tool/call",{tool:"luma_project_overview_v1",arguments:{},callId:"abc"},71);
        notify("item/tool/call",{tool:"luma_project_overview_v1",arguments:{},callId:"abc"},72);
        break;
      }
      if (scenario === "early-resolved") {
        turnId="early";
        notify("item/commandExecution/requestApproval", {kind:"command",itemId:"tool",command:"pwd",cwd}, 55);
        send({method:"serverRequest/resolved",params:{threadId,requestId:55}});
        reply({turn:{id:turnId,status:"inProgress"}});
        notify("turn/completed",{turn:{id:turnId,status:"completed"}});
        break;
      }
      if (scenario === "early-stop" || scenario === "slow-ui") {
        turnId = "turn-" + ++turn;
        if (scenario === "early-stop" && turn === 1) await new Promise(resolve => setTimeout(resolve, 80));
        reply({turn:{id:turnId,status:"inProgress"}});
        if (scenario === "slow-ui") {
          for (let i=0; i<800; ++i) notify("item/agentMessage/delta", { itemId: "stream", delta: "x" });
          notify("item/tool/requestUserInput", {itemId:"q",questions:[{id:"choice",header:"Mode",question:"Continue?",options:[{label:"Yes",description:"Continue"}]}]}, 55);
        } else if (turn===2) {
          await new Promise(resolve => setTimeout(resolve, 20));
          notify("turn/completed",{turn:{id:turnId,status:"completed"}});
        }
        break;
      }
      if (scenario==="move") {
        turnId="move";
        reply({turn:{id:turnId,status:"inProgress"}});
        const change=move_path=>({path:"Order.java",kind:{type:"update",move_path},diff:"+same"});
        notify("item/started",{item:{type:"fileChange",id:"patch",changes:[change("old.java")]}});
        notify("item/fileChange/requestApproval",{itemId:"patch",reason:"Move"},"preview");
        notify("item/fileChange/patchUpdated",{itemId:"patch",changes:[change("new.java")]});
        break;
      }
      if (scenario === "delayed-stop") {
        turnId = "turn-" + ++turn;
        assert.equal(params.input[0].text, turn===1 ? "question" : "followup");
        reply({turn:{id:turnId,status:"inProgress"}});
        if (turn === 2) notify("turn/completed",{turn:{id:turnId,status:"completed"}});
        break;
      }
      if (scenario === "settle" || scenario === "active") {
        assert.equal(params.input[0].type, "image");
        turnId = "turn-" + ++turn;
        reply({turn:{id:turnId,status:"inProgress"}});
        if (turn > 1) send({method:"turn/completed",params:{threadId,turn:{id:"turn-"+(turn-1),status:"failed"}}});
        notify("item/completed", {item:{id:"answer",type:"agentMessage",phase:"final_answer",text:"done"}});
        notify("thread/tokenUsage/updated", {tokenUsage:{last:{totalTokens:60}}});
        if (scenario === "settle") {
          const window = {windowDurationMins:turn === 1 ? 300 : 10080,usedPercent:10*turn};
          send({method:"account/rateLimits/updated",params:{rateLimits:{[turn === 1 ? "primary" : "secondary"]:window}}});
        }
        if (scenario === "active") {
          notify("hook/started",{run:{id:"hook",executionMode:"sync",eventName:"stop"}});
        }
        if (scenario === "settle") {
          send({method:"thread/status/changed",params:{threadId,status:{type:turn===3?"systemError":"idle"}}});
          notify("item/agentMessage/delta", {itemId:"answer",delta:"late"});
        }
        break;
      }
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
      if (scenario === "delayed-stop") await new Promise(resolve => setTimeout(resolve, 80));
      assert.equal(params.turnId, turnId);
      notify("turn/completed", {turn:{ id:turnId, status:"interrupted" }});
      reply({});
      break;
    case undefined:
      if (scenario === "ide-calls") {
        if (id===72) {assert.equal(result.success,false);break;}
        assert.equal(id,71);
        assert.equal(result.success,false);
        notify("turn/completed",{turn:{id:turnId,status:"completed"}});
        break;
      }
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
