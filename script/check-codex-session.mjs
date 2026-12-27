// Print the installed protocol matrix. Schema export never opens a user thread.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const rows = [
    ["ClientRequest", "initialize", "连接", "握手", "login_does_not_request"],
    ["ClientNotification", "initialized", "收到成功回执后", "握手", "login_does_not_request"],
    ["ClientRequest", "account/read", "就绪与发送前核验", "身份", "changing_workspace"],
    ["ClientRequest", "account/login/start account/login/cancel account/logout", "确认后修改共享身份", "登录", "login_completion"],
    ["ServerNotification", "account/login/completed account/updated", "按登录 ID 完成或失效", "登录", "cancellation_and_timeout"],
    ["ClientRequest", "model/list", "分页发现", "模型、速度", "codex_fast_mode"],
    ["ClientRequest", "account/rateLimits/read", "ChatGPT 主动读取", "用量", "codex_quota_reads_on_open"],
    ["ServerNotification", "account/rateLimits/updated thread/tokenUsage/updated", "账户窗口与轮次用量分离", "用量", "codex_quota_merges"],
    ["ClientRequest", "thread/start thread/resume thread/fork", "新实例只读起步", "打开与重开", "native_resume"],
    ["ClientRequest", "thread/list thread/read thread/turns/list thread/items/list", "按主体和工作树只读", "预览、历史", "reconnect_pages_history"],
    ["ClientRequest", "thread/name/set thread/archive thread/unarchive thread/revert", "受限写入，检查回执", "会话操作", "rename_archive"],
    ["ClientRequest", "turn/start turn/steer turn/interrupt", "提交、引导、中断", "输入区", "early_stop_and_slow_ui"],
    ["ClientRequest", "thread/compact/start review/start", "独立原生轮次", "压缩与审查", "inline_review"],
    ["ClientRequest", "skills/list mcpServerStatus/list plugin/installed", "目录只读", "命令、工具与插件", "inventory_uses_thread"],
    ["ClientRequest", "thread/goal/get thread/goal/set thread/goal/clear", "读取、暂停目标、确认清除", "会话目标", "goals_stay_paused"],
    ["ClientRequest", "thread/sample thread/sample/cancel", "仅显式启用预测", "草稿", "codex_sampling_is_private"],
    ["ServerRequest", "item/commandExecution/requestApproval item/fileChange/requestApproval item/permissions/requestApproval", "被请求的单次或本轮授权", "审批卡", "move_only_patch_revision"],
    ["ServerRequest", "item/tool/requestUserInput mcpServer/elicitation/request", "回答无授权效力", "表单", "interactive_questions"],
    ["ServerRequest", "item/tool/call", "逐次批准，定义需实验握手", "IDE 项目概览", "real_app_server_discovers"],
    ["ServerNotification", "turn/started turn/completed turn/plan/updated turn/diff/updated", "按轮归并", "进度与变更", "native_reducer"],
    ["ServerNotification", "item/started item/completed item/agentMessage/delta item/plan/delta item/reasoning/summaryTextDelta", "增量或替换", "时间线", "native_reducer"],
    ["ServerNotification", "item/commandExecution/outputDelta item/fileChange/outputDelta item/fileChange/patchUpdated item/mcpToolCall/progress", "按调用 ID 更新", "命令和变更", "isolated_turns_stream"],
    ["ServerNotification", "hook/started hook/completed error serverRequest/resolved", "独立于整轮终态", "收尾、错误和撤销", "codex_finishes_two_turns"],
    ["ServerNotification", "skills/changed thread/settings/updated model/rerouted thread/goal/updated thread/goal/cleared", "活动实例有效", "设置与目标", "codex_rejection_reroute"],
];

const home = mkdtempSync(join(tmpdir(), "luma-codex-schema-"));
try {
    const invoke = (...args) => execFileSync("codex", args, {
        cwd: home, encoding: "utf8",
        env: { HOME: home, CODEX_HOME: home, TMPDIR: home, PATH: process.env.PATH },
    });
    const version = invoke("--version").trim();
    const load = (mode, name) => JSON.parse(readFileSync(join(home, mode, name + ".json"), "utf8"));
    const modes = ["stable", "experimental"];
    const methods = new Map();
    for (const mode of modes) {
        const flags = mode === "stable" ? [] : ["--experimental"];
        invoke("app-server", "generate-json-schema", ...flags, "--out", join(home, mode));
        for (const source of new Set(rows.map(row => row[0]))) {
            for (const item of load(mode, source).oneOf) {
                for (const method of item.properties.method.enum) {
                    methods.set(source + "/" + method, methods.get(source + "/" + method) ?? mode);
                }
            }
        }
        for (const [name, fields] of [
            ["JSONRPCResponse", ["id", "result"]], ["JSONRPCError", ["id", "error"]],
            ["v2/ModelListResponse", ["data", "nextCursor"]],
            ["v2/GetAccountRateLimitsResponse", ["rateLimits", "rateLimitsByLimitId"]],
            ["v2/ThreadTurnsListResponse", ["data", "nextCursor"]],
            ["v2/TurnStartResponse", ["turn"]], ["v2/TurnSteerResponse", ["turnId"]],
        ]) {
            const schema = load(mode, name);
            for (const field of fields) assert(field in schema.properties, name + "." + field);
        }
        const { TurnStartParams: turn, ThreadStartParams: thread } = load(mode, "ClientRequest").definitions;
        for (const field of ["serviceTier", "serviceTierForTurn"]) assert(field in turn.properties, field);
        assert.equal("dynamicTools" in thread.properties, mode === "experimental");
        assert.equal("collaborationMode" in turn.properties, mode === "experimental");
    }
    console.log("# " + version + " · App Server 能力矩阵\n");
    console.log("协议可用性由本机导出判定。真实账号权益未验证，按会话的授权、模型目录和服务端回执限制操作。连接、项目或身份改变后失效。运行时测试名称为定位前缀。\n");
    console.log("| 方向 | 请求或事件 | 协议 | 作用范围 | 入口 | 回归 |\n|---|---|---|---|---|---|");
    for (const [source, names, scope, surface, test] of rows) {
        for (const name of names.split(" ")) {
            const mode = methods.get(source + "/" + name);
            assert(mode, "Missing " + source + "/" + name);
            console.log("| " + [source, name, mode, scope, surface, test].join(" | ") + " |");
        }
    }
} finally {
    rmSync(home, { recursive: true, force: true });
}
