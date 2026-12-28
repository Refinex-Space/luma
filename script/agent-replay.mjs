// Run from the repository root with Node 24. Every recording gets a fresh directory.
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { closeSync, mkdirSync, mkdtempSync, openSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { prepareIdeSession, verifyIdeSession } from "./check-ide-session.mjs";

const git = (...args) => execFileSync("git", args, { encoding: "utf8" }).trim();
const args = process.argv.slice(2);
const workspace = args[0] === "--phase=03";
const blocks = args[0] === "--phase=04";
const release = args[0] === "--phase=12";
const retire = release || args[0] === "--phase=11";
const resources = retire || args[0] === "--phase=10";
const ide = resources || args[0] === "--phase=09";
const acp = ide || args[0] === "--phase=08";
const openCode = acp || args[0] === "--phase=07";
const claude = openCode || args[0] === "--phase=06";
const motion = claude || args[0] === "--phase=05";
const current = motion || blocks || workspace || args[0] === "--phase=02";
if (current) args.shift();
const phase = release ? "12-release" : retire ? "11-retire" : resources ? "10-resources" : ide ? "09-ide" : acp ? "08-acp" : openCode ? "07-opencode" : claude ? "06-claude" : motion ? "05-motion" : blocks ? "04-blocks"
    : workspace ? "03-workspace" : current ? "02-codex" : "01-baseline";
const root = resolve(git("rev-parse", "--git-path", "luma-agent-rebuild"), phase);
const scenarios = ["narrow-dark", "narrow-light", "wide-dark", "wide-light", "narrow-targets",
    "history", "burst", "output", "parallel", "stream", "cancel", "switch"];
if (current) scenarios.push("wide-native");
const layouts = ["420-dark", "420-light", "420-login", "320-dark", "640-dark",
    "960-light", "420-en", "320-zoom", "420-luma", "320-luma"].map(name => "layout-" + name);
if (workspace) scenarios.push(...layouts);
if (blocks || motion) scenarios.push("group-1","group-2","group-3","group-4",
    "mixed-320-zoom", "mixed-420-luma", "mixed-640-en", "mixed-960-light");
if (motion) scenarios.push("meter-normal", "meter-reduced", "motion-normal", "motion-reduced");
if (claude) scenarios.push("claude-420");
if (openCode) scenarios.push("opencode-420", "opencode-320-zoom", "opencode-640-en", "opencode-960-light");
if (acp) scenarios.push("acp-420");
if (ide) scenarios.push("ide-420");
if (retire) scenarios.push("legacy-420", ...layouts);
const available = claude ? [...scenarios, ...layouts, "claude-320-zoom", "claude-640-en", "claude-960-light"] : scenarios;
const requested = args;
assert.equal(new Set(requested).size, requested.length, "Duplicate case");
assert(requested.every(name => name === "fixtures" || (current && name === "recorded") || available.includes(name)), "Unknown replay");
mkdirSync(root, { recursive: true });
const run = mkdtempSync(join(root, "run-"));
console.log(run);
const save = (name, value) => writeFileSync(join(run, name), JSON.stringify(value, null, 2) + "\n");
const timestamp = "2024-01-01T00:00:00Z";
const database = name => join(run, name + ".db");
const threads = new DatabaseSync(database("threads"));
threads.exec(`CREATE TABLE threads (id TEXT PRIMARY KEY, summary TEXT NOT NULL,
    updated_at TEXT NOT NULL, data_type TEXT NOT NULL, data BLOB NOT NULL,
    parent_id TEXT, folder_paths TEXT, folder_paths_order TEXT, created_at TEXT)`);
const sidebar = new DatabaseSync(database("sidebar"));
sidebar.exec(`CREATE TABLE sidebar_threads (session_id TEXT PRIMARY KEY, agent_id TEXT,
    title TEXT NOT NULL, updated_at TEXT NOT NULL, created_at TEXT, folder_paths TEXT,
    folder_paths_order TEXT) STRICT`);
for (const [id, parent] of [["legacy-雪", null], ["child", "legacy-雪"]]) {
    const data = {
        version: "0.3.0", title: id, messages: [], updated_at: timestamp,
        ...(parent ? { subagent_context: { parent_thread_id: parent, depth: 1 } } : {
            draft_prompt: [{ type: "text", text: "保留草稿" }],
            sandbox_grants: { write_paths: ["/fixture/orders/build"], network_hosts: ["example.invalid"] },
        }),
    };
    threads.prepare("INSERT INTO threads VALUES (?, ?, ?, 'json', ?, ?, NULL, NULL, NULL)")
        .run(id, id, timestamp, Buffer.from(JSON.stringify(data)), parent);
    if (!parent) sidebar.prepare("INSERT INTO sidebar_threads VALUES (?, 'Zed Agent', ?, ?, NULL, NULL, NULL)")
        .run(id, id, timestamp);
}
threads.close();
sidebar.close();
const readOnly = name => new DatabaseSync(database(name), { readOnly: true });
const legacy = readOnly("threads");
const index = readOnly("sidebar");
const indexed = index.prepare("SELECT session_id FROM sidebar_threads").all();
assert.equal(indexed.length, 1);
const rows = legacy.prepare("SELECT id, parent_id, data FROM threads ORDER BY parent_id").all();
assert.equal(rows.length, 2);
assert.equal(rows[0].id, indexed[0].session_id);
assert.equal(rows[1].parent_id, rows[0].id);
const [parent, child] = rows.map(row => JSON.parse(Buffer.from(row.data).toString()));
assert.equal(child.subagent_context.parent_thread_id, rows[0].id);
assert.equal(parent.draft_prompt[0].text, "保留草稿");
assert(!child.sandbox_grants && parent.sandbox_grants.write_paths.length === 1);
legacy.close();
index.close();
save("settings.json", { agent: { default_width: 420, default_profile: "write",
    tool_permissions: { default: "confirm", tools: { terminal: { default: "deny" } } } } });
save("disconnect.json", { session: "luma.native.codex:1:sample", turn: "order",
    pending: ["order-check"], event: "disconnect", expected: { actionable: [], resubmit: false } });
console.log("Verified 2 synthetic threads and 1 sidebar entry (pre-archive schema)");
if (requested.length && !requested.some(name => name !== "fixtures")) process.exit(0);

assert.equal(process.platform, "darwin", "The Metal runner requires macOS");
const executable = resolve("target/debug/zed-visual-test-runner");
function stats(values) {
    const sorted = [...values].sort((a, b) => a - b);
    const percentile = n => sorted[Math.ceil(n * sorted.length) - 1] / 1000;
    return { count: values.length, p50Ms: percentile(0.5), p95Ms: percentile(0.95), maxMs: percentile(1) };
}

function measure(directory, scenario, log) {
    const read = name => readFileSync(join(directory, name), "utf8").trim().split("\n").map(JSON.parse);
    const frames = read("frames.jsonl");
    const created = name => statSync(join(directory, name)).birthtimeMs;
    const summary = {
        startupMs: Math.round(created("frames.jsonl") - created("runner.log")),
        frames: frames.length, readyKiB: Number(log.match(/ready rss_kib=(\d+)/)?.[1]),
        closedKiB: Number(log.match(/after-window-close rss_kib=(\d+)/)?.[1]),
        peakBytes: Number(log.match(/(\d+)\s+maximum resident set size/)?.[1]),
    };
    for (const [index, frame] of frames.entries()) {
        assert(frame.script_ms > (frames[index - 1]?.script_ms ?? 0), "Timeline is out of order");
        assert(statSync(join(directory, frame.frame + ".png")).size > 0, "Missing frame");
    }
    if (scenario === "recorded") {
        assert.equal(frames.length, 2);
        assert.equal(frames[0].state.entries, 2, "Duplicated streamed text");
        assert.equal(frames[1].state.entries, 2);
        return summary;
    }
    if (!scenario.includes("-")) {
        const samples = read("samples.jsonl");
        summary.work = stats(samples.map(sample => sample.work_us));
        summary.interval = stats(samples.map(sample => sample.interval_us));
        const first = samples.filter(sample => sample.first_chunk);
        if (first.length) summary.firstTick = stats(first.map(sample => sample.work_us));
        if (scenario === "output") summary.expandMs = Number(log.match(/expand_output_us=(\d+)/)?.[1]) / 1000;
        return summary;
    }
    const at = name => {
        const frame = frames.find(entry => entry.frame.slice(entry.frame.indexOf("-") + 1) === name);
        assert(frame, "Missing " + name);
        return frame;
    };
    if (scenario === "legacy-420") {
        for (const name of ["choose", "menu", "dismissed", "history", "search", "review", "target", "handoff"]) {
            assert.equal(at(name).state, null, "History must not open a live session");
        }
        return summary;
    }
    if (scenario === "ide-420") {
        verifyIdeSession(directory);
        for (const name of ["editor-origins", "editor-definition", "editor-impact", "editor-saved", "editor-diff", "unsaved", "tools", "share-edits", "shared", "selection", "definition",
            "definition-source", "references", "callers", "diagnostics", "modules", "unindexed",
            "failure", "failure-source", "decline", "preview", "applied", "saved", "test", "test-result",
            "spring", "recheck", "git", "diff", "unstaged", "conflict", "concurrent", "preserved",
            "component", "tsx-definition", "tsx-references", "tsx-error", "tsx-error-source",
            "tsx-preview", "tsx-applied", "tsx-saved", "tsx-clean", "ide-revoked", "revoked"]) at(name);
        const calls = read("calls.jsonl");
        assert.deepEqual(calls.filter(row => row.rejected).map(row => row.label), ["decline", "conflict", "revoked"]);
        assert.equal(calls.at(-1).reason, "revoked");
        assert.equal(at("ide-revoked").state.ide.status, "Revoked");
        assert.equal(at("revoked").state.ide.status, "Revoked");
        assert.equal(at("complete").state.entries, resources ? 6 : 4);
        if (resources) {
            const records = read("resources.jsonl");
            assert.deepEqual(records.map(row => row.label), ["sources", "catalog", "describe", "denied", "metadata", "expired"]);
            assert.deepEqual(records.map(row => row.rejected), [false, false, false, true, true, true]);
            assert.equal(records.at(-1).reason, "not_shared");
            assert.equal(at("resource-share").state.resources, 1);
            assert.equal(at("resource-grid").state.resources, 1);
            assert.equal(at("resource-stop").state.resources, 0);
            assert.equal(records.find(row => row.label === "metadata").reason, "restricted");
            summary.resourceCalls = records.length;
        }
        const before = calls.find(row => row.label === "tsx-error").data.diagnostics;
        const after = calls.find(row => row.label === "tsx-clean").data;
        assert.deepEqual(after.removed, before.map(row => row.id));
        assert.deepEqual(after.added, []);
        summary.calls = calls.length;
        summary.width = at("preview").state.width;
        assert(Math.abs(summary.width - 420) < 2);
        summary.source = "ACP v1 protocol fixture, MCP stdio, GPUI, JDT LS, Spring Tools, vtsls, Maven, tsc, Git";
        return summary;
    }
    if (scenario.startsWith("meter-")) {
        const ticks = read("ticks.jsonl");
        const draws = read("draws.jsonl");
        assert.equal(ticks.length, 500);
        assert(draws.some(d => d.draw_us > 0), "missing draw samples");
        summary.draw = stats(draws.filter(d => d.source === "tick").map(d => d.draw_us));
        const first = [];
        const caught = [];
        for (let attempt = 0; attempt < 20; attempt++) {
            const row = ticks.filter(t => t.attempt === attempt);
            assert.equal(row.length, 25);
            const rendered = t => t.visible && Number.isFinite(t.matched_draw_us);
            const start = row.slice(0, 2).find(rendered);
            assert(start, "First fragment was not drawn before the next input");
            first.push(start.matched_draw_us - row[0].arrival_us);
            const last = row.at(-1);
            assert.equal(last.parsed_bytes, last.source_bytes);
            assert.equal(last.display_bytes, last.source_bytes);
            // The final two attempts simulate a slow clock and a superseding correction.
            if (attempt < 18) {
                const full = row.slice(6).find(rendered);
                assert(full, "Missing a complete, visible revision");
                const delta = full.time_ms - row[6].time_ms + row[6].clock_step;
                assert(delta <= (scenario.endsWith("reduced") ? row[6].clock_step : 220));
                caught.push(delta * 1000);
            }
        }
        summary.firstVisible = stats(first);
        summary.catchUpClock = stats(caught);
        return summary;
    }
    if (scenario.startsWith("motion-")) {
        assert.equal(frames.at(-1).script_ms, 20000);
        assert(frames.length >= 200);
        assert(frames.every((f, i) => f.script_ms - (frames[i - 1]?.script_ms ?? 0) <= 100));
        for (const label of ["first", "expand", "scroll-up", "late-image", "bottom", "complete"]) at(label);
        assert.equal(at("complete").state.entries, 9);
        const active = at("stream").state;
        const reading = at("scroll-up").state;
        assert(active.following && (active.item !== reading.item || Math.abs(active.offset - reading.offset) > 2),
            "Scroll gesture did not actually move the viewport");
        assert(at("bottom").state.following);
        const away = frames.filter(f => f.script_ms >= at("scroll-up").script_ms && f.script_ms <= at("late-image").script_ms);
        assert(away.every(f => !f.state.following), "scroll stolen");
        const positions = away.map(f => f.state.tools.find(t => t[1] === "read-0")?.[3]);
        assert(positions.every(Number.isFinite));
        summary.anchorDriftPx = Math.max(...positions) - Math.min(...positions);
        assert(summary.anchorDriftPx <= 2, "Reader anchor moved while detached");
        summary.width = at("first").state.width;
        return summary;
    }
    if (scenario.startsWith("group-") && scenario !== "group-4") {
        const labels = {
            "group-1": ["prompt", "summary", "answer", "plan-open", "plan-updated", "long-input"],
            "group-2": ["navigation-details", "search-details", "parallel", "extension-details",
                "child-error-details", "failed-output", "hunks", "line-12", "line-21"],
            "group-3": ["draft-fence", "code", "table", "chart-source", "chart", "invalid", "image",
                "gallery", "original", "original-plus", "original-minus", "zoom", "fit", "return"],
        };
        for (const label of labels[scenario]) at(label);
        summary.width = frames.at(-1).state.width;
        assert.equal(summary.width, 420);
        return summary;
    }
    if (scenario.startsWith("layout-")) {
        const login = scenario.endsWith("login");
        const width = Number(scenario.split("-")[1]);
        for (const label of login ? ["login"] : ["empty", "menu", "chinese", "models", "selected", "permissions", "active"]) at(label);
        if (!login) {
            if (scenario === "layout-420-dark") {
                for (const label of ["queue-and-stop", "drawer", "back"]) at(label);
            }
            if (scenario === "layout-420-luma") {
                for (const label of ["snapshot", "preview", "removed", "slash"]) at(label);
            }
            if (scenario === "layout-420-en") assert(statSync(join(directory, "select-interface.png")).size > 0);
            summary.width = at("active").state.width;
            assert(Math.abs(summary.width - width) <= 5, "Unexpected dock width " + summary.width);
            assert.equal(at("selected").state.entries, 0, "Model change sent a draft");
            assert(at("active").state.entries >= 2);
        }
        return summary;
    }
    const isOpenCode = scenario.startsWith("opencode-");
    const isSdk = isOpenCode || scenario.startsWith("claude-");
    for (const label of ["input", "working", "changes", "expanded", "approval", "command",
        "stream", "scroll-up", "late-image", "bottom", "complete"]) at(label);
    const isAcp = scenario === "acp-420";
    if (isAcp) {
        summary.source = "ACP v1 stdio protocol fixture";
        for (const label of ["menu", "select-interface", "custom", "plan", "OrderService.java",
            "OrderServiceTest.java", "review", "limited", "ide-result", "ide-tools", "ide-denied"]) at(label);
        for (const label of ["speeds", "speed-requested", "speed-rejected", "models", "selected", "recipient-connected"]) {
            assert.equal(at(label).state.entries, 0, "Unexpected draft submission at " + label);
        }
        for (const label of ["handoff", "edited"]) {
            assert.deepEqual(at(label).state, { agent: "Codex", localDraft: true, connected: false });
        }
        assert.equal(at("reads").state.tools.filter(t => t[2] === "Read").length, 4);
        assert.equal(at("changes").state.tools.filter(t => t[2] === "Edit").length, 2);
        assert.equal(at("complete").state.tools.filter(t => t[2] === "Execute").length, 1);
        assert.equal(at("connected").state.agent, "Atlas");
        assert.deepEqual(at("connected").state.ide, { status: "Discovered", read: false });
        assert.equal(at("recipient-connected").state.agent, "Codex");
        assert.equal(at("unsupported").state.ide.read, false);
        assert(["NotDiscovered", "Disconnected"].includes(at("unsupported").state.ide.status));
        assert.equal(at("restored").state.agent, "Atlas");
        assert.equal(at("restored").state.entries, at("complete").state.entries);
        assert.deepEqual(at("ide-discovered").state.ide, at("connected").state.ide);
        assert.deepEqual(at("ide-approval").state.ide, { status: "AwaitingApproval", read: false });
        assert.deepEqual(at("ide-read").state.ide, { status: "Discovered", read: true });
        assert.deepEqual(at("ide-revoke").state.ide, { status: "Revoked", read: true });
        assert.deepEqual(at("ide-denied").state.ide, at("ide-revoke").state.ide);
        const before = at("stream").state;
        const away = at("scroll-up").state;
        assert(before.following && (before.item !== away.item || Math.abs(before.offset - away.offset) > 2),
            "The scroll gesture did not move the viewport");
        summary.ide = "MCP stdio discovery, approved index count, revoked and denied";
    } else if (isSdk) {
        summary.source = isOpenCode ? "OpenCode host protocol fixture" : "Claude host protocol fixture";
        const controls = isOpenCode
            ? ["agents", "agent-selected", "variants", "variant-selected", "speeds", "speed-selected"]
            : ["efforts", "effort-selected", "fast", "permissions", "mode-selected"];
        for (const label of ["models", "selected", ...controls]) {
            assert(Math.abs(at(label).state.width - Number(scenario.split("-")[1])) < 2, "Unexpected width at " + label);
            assert.equal(at(label).state.entries, 0, "Changing settings sent the draft");
        }
        at("usage");
        at("usage-limits");
        assert.equal(at("reads").state.tools.filter(t => t[2] === "Read").length, 4);
        assert.equal(at("changes").state.tools.filter(t => t[2] === "Edit").length, 2);
        if (isOpenCode) {
            assert(at("queued").script_ms < at("first").script_ms);
            assert(at("working").script_ms < at("reconciling").script_ms);
            assert(at("reconciling").script_ms < at("reads").script_ms);
            assert.equal(at("reads").state.entries, at("working").state.entries, "Duplicate recovery entries");
            const calls = at("complete").state.tools.map(tool => tool[1]);
            assert.equal(calls.length, 7);
            assert.equal(new Set(calls).size, calls.length, "Duplicate recovered tool");
            summary.recovery = "Queued, delivered, reconciled four reads and repeated snapshots";
        }
        if (scenario.endsWith("-420")) {
            for (const label of ["OrderService.java", "OrderServiceTest.java", "ide-approval", "ide-read", "ide-result",
                "ide-tools", "ide-revoke", "ide-denied"]) at(label);
            if (isOpenCode) {
                for (const label of ["form-1", "form-1-selected", "form-2", "form-2-selected"]) at(label);
            }
            summary.ide = "Native IDE project overview approved, revoked, then denied";
        }
    } else {
        for (const label of ["reopened", "error"]) at(label);
    }
    if (scenario === "wide-native") {
        for (const name of ["ide-approval", "ide-revoke", "edit-approval", "tiers", "overview", "ask-again",
            "revoke-control", "operations", "history-picker", "usage", "refreshed"]) at(name);
    }
    if (scenario === "group-4") {
        for (const label of ["review-patch", "review-maven", "compacting", "compacted", "summary",
            "diagnostic", "reconnected"]) at(label);
        assert.equal(at("reconnected").state.entries, at("reopened").state.entries);
        assert.equal(at("compacted").state.entries, at("compacting").state.entries);
    }
    const reading = frames.filter(frame => frame.script_ms >= at("scroll-up").script_ms
        && frame.script_ms <= at("late-image").script_ms);
    const positions = reading.map(frame => {
        assert.equal(frame.state.following, false, "Unexpected return to tail");
        const anchor = frame.state.tools.find(tool => tool[1] === "read-0");
        assert(Number.isFinite(anchor?.[3]), "Reading anchor disappeared");
        return anchor[3];
    });
    summary.width = at("first").state.width;
    if (scenario.startsWith("mixed-") || isSdk || isAcp) assert(Math.abs(summary.width - Number(scenario.split("-")[1])) < 2);
    if (blocks) assert.equal(at("error").state, null, "expected disconnect view");
    summary.anchorDriftPx = Math.max(...positions) - Math.min(...positions);
    if (isSdk || isAcp) assert(summary.anchorDriftPx <= 2, "Reader anchor moved while detached");
    assert(at("bottom").state.following, "Did not resume following the tail");
    return summary;
}

const metadata = { head: git("rev-parse", "HEAD"), branch: git("branch", "--show-current"),
    hardware: execFileSync("sysctl", ["machdep.cpu.brand_string", "hw.memsize", "hw.ncpu"], { encoding: "utf8" }),
    build: "dev visual-tests", seed: 1, results: {} };
for (const scenario of requested.length ? requested : scenarios) {
    if (scenario === "fixtures") continue;
    const output = join(run, scenario);
    mkdirSync(output);
    let captured;
    if (scenario === "recorded") {
        const trace = execFileSync("cargo", ["test", "--locked", "-p", "agent_servers", "--features", "e2e",
            "--lib", "codex_finishes_two_turns_with_real_stop_hooks", "--", "--nocapture"],
            { env: { ...process.env, LUMA_TEST_CAPTURE_STOP: "1" }, encoding: "utf8" });
        const lines = trace.match(/^LUMA_STOP_TRACE (.+)$/m);
        assert(lines, "No isolated Stop trace");
        const events = JSON.parse(lines[1]);
        assert(events.some(event => event.method === "hook/started"));
        assert(events.at(-1).method === "turn/completed");
        save("stop-trace.json", events);
        captured = events;
    }
    const session = scenario === "ide-420" ? prepareIdeSession(output, resources ? resolve(root, "../09-ide") : undefined) : {};
    if (resources && scenario === "ide-420") {
        const sample = new DatabaseSync(join(output, "sample.sqlite"));
        sample.exec("CREATE TABLE invoices (id INTEGER PRIMARY KEY, cents INTEGER); INSERT INTO invoices VALUES (1, 1200)");
        sample.close();
    }
    const temporary = mkdtempSync(scenario === "ide-420" ? join(output, "tmp-") : "/private/tmp/luma-replay-");
    if (captured) writeFileSync(join(temporary, "stop-trace.json"), JSON.stringify(captured));
    const log = openSync(join(output, "runner.log"), "wx");
    const start = performance.now();
    // The runner keeps its project alive until all worktree tasks exit. Never use
    // the real checkout or any of its ancestors for the fake project's Git store.
    const result = spawnSync("/usr/bin/time", ["-l", executable], {
        cwd: temporary, timeout: 300000, stdio: ["ignore", log, log],
        env: { HOME: output, TMPDIR: temporary, USER: "test", LOGNAME: "test",
            LANG: "en_US.UTF-8", PATH: "/usr/bin:/bin", SEED: "1", ZED_STATELESS: "1",
            ...session,
            LUMA_NATIVE_VISUAL: output, LUMA_NATIVE_REPLAY: scenario,
            ...(motion ? { LUMA_CAPTURE_FRAME_TIMES: "1" } : {}),
            ...(scenario.endsWith("luma") || /^(group|claude|opencode|acp|ide|legacy)-/.test(scenario) ? { LUMA_NATIVE_DARK: "1" } : {}),
            ...(scenario.endsWith("login") ? { LUMA_NATIVE_SIGNED_OUT: "1" } : {}),
            ...(scenario.endsWith("light") ? { LUMA_NATIVE_LIGHT: "1" } : {}) },
    });
    closeSync(log);
    if (!result.error) rmSync(temporary, { recursive: true, force: true });
    const logText = readFileSync(join(output, "runner.log"), "utf8");
    const runTime = Math.round(performance.now() - start);
    let ok = result.status === 0 && logText.includes("Replay finished");
    let summary;
    if (ok) {
        try {
            summary = measure(output, scenario, logText);
        } catch (error) {
            console.error(scenario, error.message);
            ok = false;
        }
    }
    metadata.results[scenario] = { ok, runTime, ...summary };
    save("run.json", metadata);
    console.log(scenario, metadata.results[scenario]);
    if (!ok) {
        console.error(result.error?.message ?? logText.split("\n").slice(-32).join("\n"));
        process.exitCode = 1;
    }
}
