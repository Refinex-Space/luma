#!/usr/bin/env node

// Cargo and the fixture builder can both hold more memory than the symbol
// index. Build first and measure just the process exercising the editor.
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync, readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { createInterface } from "node:readline";

const cwd = fileURLToPath(new URL("../", import.meta.url));
const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
        release: { type: "boolean" },
        mixed: { type: "boolean" },
        "platform-root": { type: "string" },
        "platform-revision": { type: "string" },
        rounds: { type: "string", default: "1" },
        jumps: { type: "string", default: "5" },
        "symbols-only": { type: "boolean" },
        "index-updates": { type: "boolean" },
        "agent-symbols": { type: "boolean" },
        "project-views": { type: "boolean" },
        "desktop-only": { type: "boolean" },
        "local-runtime": { type: "boolean" },
        "fresh-executable": { type: "boolean" },
        "desktop-file": { type: "string", default: "crates/project/src/project.rs" },
    },
});
const rounds = Number(values.rounds);
const jumps = Number(values.jumps);
if (positionals.length > 1 || (positionals.length && !/^[0-9a-f]{7,40}$/i.test(positionals[0]))
    || (values["platform-root"] !== undefined) !== (values["platform-revision"] !== undefined)
    || (values["platform-root"] !== undefined && (!values["platform-root"] || !/^[0-9a-f]{40}$/.test(values["platform-revision"])))
    || ["symbols-only", "desktop-only", "index-updates", "agent-symbols", "project-views"].filter(key => values[key]).length > 1
    || (values["project-views"] && !values.mixed)
    || (values["agent-symbols"] && (!values.mixed || !values["platform-root"]))
    || ((values["local-runtime"] || values["fresh-executable"]) && !values["desktop-only"])
    || ![rounds, jumps].every(n => Number.isInteger(n) && n >= 1 && n <= 20)) {
    throw new Error("Usage: node script/bench-search.mjs [--release] [--mixed] [--platform-root DIR --platform-revision HASH] [--rounds N] [--jumps N] [--symbols-only | --index-updates | --agent-symbols | --project-views | --desktop-only [--local-runtime] [--fresh-executable]] [commit-hash]");
}
const git = (args, input) => execFileSync("git", args, { cwd, input, maxBuffer: 256 * 1024 * 1024 });
const revision = git(["rev-parse", "--verify", (positionals[0] ?? "HEAD") + "^{commit}"]).toString().trim();
const files = git(["ls-tree", "-rz", revision]).toString().split("\0").flatMap(line => {
    const entry = /^100[0-7]{3} blob ([a-f0-9]+)\t(.+\.([a-z]+))$/.exec(line);
    if (!entry || entry[3] !== "rs" && !(values.mixed && /^(java|ts|tsx|md|toml|scm|proto)$/.test(entry[3]))) return [];
    if (entry[2].split("/").some(name => name.startsWith("."))) return [];
    return [{ id: entry[1], path: entry[2] }];
});

// Only stage ordinary Java sources of platform modules. Avoid checkout
// hooks, test data, jars, user settings and uncommitted changes.
const platform = values["platform-revision"];
const sources = [{ files, git }];
if (platform) {
    const platformGit = (args, input) => git(["-C", resolve(values["platform-root"]), ...args], input);
    const entries = platformGit(["ls-tree", "-rz", platform, "--", "platform"])
        .toString().split("\0").flatMap(line => {
            const entry = /^100[0-7]{3} blob ([a-f0-9]+)\t(platform\/[a-zA-Z0-9_-][a-zA-Z0-9_.-]*\/src\/.+\.java)$/.exec(line);
            if (!entry || entry[2].split("/").some(name => name.startsWith("."))) return [];
            return [{ id: entry[1], path: "intellij-community/" + entry[2] }];
        });
    if (!entries.length) throw new Error("No platform sources at that revision");
    sources.push({ files: entries, git: platformGit });
}
const fixture = sources.flatMap(source => source.files);

function compile() {
    const packages = values["project-views"] ? ["project_panel"]
        : values["index-updates"] ? ["project"]
        : values["agent-symbols"] ? ["agent_ui"]
        : ["file_finder", "search"];
    const args = ["test", "--locked", ...packages.flatMap(name => ["-p", name]), "--lib", "--no-run", "--message-format=json-render-diagnostics"];
    if (values.release) args.push("--release");
    const result = spawnSync("cargo", args, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "inherit"], maxBuffer: 128 * 1024 * 1024 });
    if (result.error) throw result.error;
    if (result.status !== 0) throw new Error("Failed to build benchmark executables");
    const lines = result.stdout;
    const binaries = {};
    for (const line of lines.trim().split("\n")) {
        const record = JSON.parse(line);
        if (record.reason === "compiler-artifact" && record.executable && record.profile.test) {
            if (values.release && record.profile.opt_level !== "3") throw new Error("Expected release opt-level 3");
            binaries[record.target.name] = record.executable;
        }
    }
    if (packages.some(name => !binaries[name])) throw new Error("Missing benchmark executable");
    return binaries;
}

function materialize(root) {
    const digest = createHash("sha256");
    let bytes = 0;
    for (const source of sources) bytes += writeSource(root, source, digest);
    return { revision, platform, files: fixture.length, bytes, sha256: digest.digest("hex") };
}

function writeSource(root, { files, git }, digest) {
    const objects = git(["cat-file", "--batch"], files.map(({ id }) => id + "\n").join(""));
    let offset = 0;
    let total = 0;
    for (const { id, path } of files) {
        const output = resolve(root, path);
        if (!output.startsWith(root + sep)) throw new Error("Invalid source path");
        const end = objects.indexOf(10, offset);
        const [object, type, length] = objects.toString("ascii", offset, end).split(" ");
        const size = Number(length);
        if (end < 0 || object !== id || type !== "blob" || !Number.isSafeInteger(size) || size < 0) throw new Error("Invalid Git object");
        const data = objects.subarray(end + 1, end + 1 + size);
        if (data.length !== size || objects[end + 1 + size] !== 10 || data.includes(0)) throw new Error("Invalid source blob");
        offset = end + size + 2;
        total += data.length;
        digest.update(path).update("\0").update(data);
        mkdirSync(dirname(output), { recursive: true });
        writeFileSync(output, data, { flag: "wx" });
    }
    return total;
}

function verify(root, expected) {
    const digest = createHash("sha256");
    for (const { path } of fixture) digest.update(path).update("\0").update(readFileSync(join(root, path)));
    if (digest.digest("hex") !== expected) throw new Error("A benchmark modified the source snapshot");
}

async function run(binary, name, scratch, root, cache, group) {
    const home = join(scratch, "home");
    const env = {
        HOME: home, CFFIXED_USER_HOME: home, XDG_CACHE_HOME: join(home, "cache"),
        XDG_CONFIG_HOME: join(home, "config"), TMPDIR: join(scratch, "tmp"),
        LANG: "en_US.UTF-8", GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1",
        ZED_HEADLESS: "1", SEED: "0", ITERATIONS: "1", LUMA_JUMP_ROUNDS: String(jumps),
        LUMA_SYMBOL_BENCH_ROOT: root, LUMA_SYMBOL_BENCH_CACHE: cache, LUMA_SEARCH_FIXTURE: root,
    };
    if (process.platform === "win32") {
        Object.assign(env, { SystemRoot: process.env.SystemRoot, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home, TEMP: env.TMPDIR, TMP: env.TMPDIR });
    }
    const measured = process.platform === "darwin";
    const command = [binary, name, "--ignored", "--nocapture", "--test-threads=1"];
    if (measured) command.unshift("/usr/bin/time", "-l");
    const start = performance.now();
    const child = spawn(command[0], command.slice(1), { cwd: scratch, env, stdio: ["ignore", "pipe", "pipe"] });
    const result = new Promise((resolve, reject) => {
        child.once("error", reject);
        child.once("close", resolve);
    });
    let passed = false;
    let peakBytes = null;
    let stage = "start";
    const observations = {};
    const events = [];
    const jumpReceivedMs = [];
    const observe = line => {
        if (line.includes("test result: ok. 1 passed;")) passed = true;
        const peak = /([0-9]+)\s+maximum resident set size/.exec(line);
        if (peak) peakBytes = Number(peak[1]);
        if (/^STAGE init_ms/.test(line)) stage = "scan";
        if (/^SYMBOL scan=/.test(line)) stage = "workspace";
        if (/^STAGE window_ms/.test(line)) stage = "index";
        if (/^SYMBOL views_ready_ms/.test(line)) stage = "switching";
        if (/^SYMBOL view_update_ms/.test(line)) stage = "updating";
        if (/^SYMBOL view_open_ms/.test(line)) stage = "opened";
        if (/^SYMBOL first_segment_ms/.test(line)) stage = "publishing";
        if (/^STAGE ready_ms/.test(line)) stage = "queries";
        if (/^SYMBOL jump_ms/.test(line)) {
            jumpReceivedMs.push(performance.now() - start);
            stage = "editors";
        }
        if (/^scan /.test(line)) stage = "lookup";
        if (/^first "cx.notify/.test(line)) stage = "matches";
        if (/^complete "cx.notify/.test(line)) stage = "replace";
        if (/^replace /.test(line)) stage = "verify";
        if (/^STAGE checked_edit/.test(line)) stage = "undo";
        if (/^undo /.test(line)) stage = "restored";
        if (/^(SYMBOL |STAGE |scan |first |complete |replace |undo |test result:)/.test(line)) events.push(line);
        else if (/panic|FAILED|assertion|error:/i.test(line)) console.error(line);
    };
    for (const input of [child.stdout, child.stderr]) createInterface({ input }).on("line", observe);
    // Sampling runs outside the measured process. The independent high-water
    // mark from time also captures short peaks between samples.
    let pid;
    const timer = measured && setInterval(() => {
        if (!child.pid || child.exitCode !== null) return;
        try {
            if (!pid) {
                const children = spawnSync("/usr/bin/pgrep", ["-P", String(child.pid)], { encoding: "utf8" });
                if (children.status === 1) return;
                if (children.error || !/^\d+$/.test(children.stdout.trim())) throw new Error("Missing timed process");
                pid = children.stdout.trim();
            }
            const usage = spawnSync("/bin/ps", ["-p", pid, "-o", "ppid=,rss="], { encoding: "utf8" });
            if (usage.error) throw usage.error;
            const [parent, resident] = usage.stdout.trim().split(/\s+/).map(Number);
            if (parent !== child.pid || !resident) return;
            const data = observations[stage] ??= { count: 0, peakKiB: 0 };
            data.count++;
            data.peakKiB = Math.max(data.peakKiB, resident);
            data.lastKiB = resident;
        } catch (error) {
            clearInterval(timer);
            console.error("RSS sampling failed", error.message);
        }
    }, 50);
    let status;
    try { status = await result; } finally { clearInterval(timer); }
    const cacheBytes = group === "replace" ? null : readdirSync(cache).reduce((total, item) => total + statSync(join(cache, item)).size, 0);
    console.log(JSON.stringify({ group, status, wallMs: performance.now() - start, peakBytes, cacheBytes, observations, events, jumpReceivedMs }));
    if (status !== 0 || !passed) throw new Error("Failed " + name);
    if (measured && (!peakBytes || Object.keys(observations).length === 0)) throw new Error("Incomplete RSS report");
}

const binaries = values["desktop-only"] ? null : compile();
const scratch = realpathSync(mkdtempSync(join(tmpdir(), "luma-search-bench-")));
const root = join(scratch, "source");
try {
    mkdirSync(join(scratch, "home"));
    mkdirSync(join(scratch, "tmp"));
    const corpus = materialize(root);
    console.log(JSON.stringify({ ...corpus, release: !!values.release, mixed: !!values.mixed, rounds, jumps }));
    if (values["desktop-only"]) {
        if (!values.release) throw new Error("Use --release with --desktop-only");
        const binary = values["local-runtime"] ? "target/luma-runtime/zed" : "target/release/zed";
        const args = [join(cwd, "script/native-startup-probe.mjs"), join(cwd, binary), root,
            values["desktop-file"], String(rounds)];
        if (values["fresh-executable"]) args.push("2", "--fresh-executable");
        execFileSync(process.execPath, args, { cwd, stdio: "inherit" });
    } else {
        for (let round = 0; round < rounds; round++) {
            const cache = join(scratch, "symbols-" + round);
            mkdirSync(cache);
            if (values["project-views"]) {
                await run(binaries.project_panel, "benchmark_project_views", scratch, root, cache, "project-views");
                continue;
            }
            if (values["index-updates"]) {
                await run(binaries.project, "benchmark_incremental_symbol_index", scratch, root, cache, "updates");
                continue;
            }
            if (values["agent-symbols"]) {
                await run(binaries.agent_ui, "benchmark_agent_workspace_symbols", scratch, root, cache, "agent");
                continue;
            }
            await run(binaries.file_finder, "benchmark_workspace_symbols", scratch, root, cache, "cold");
            await run(binaries.file_finder, "benchmark_workspace_symbols", scratch, root, cache, "warm");
        }
        if (!values["symbols-only"] && !values["index-updates"] && !values["agent-symbols"] && !values["project-views"]) {
            for (let round = 0; round < 3; round++) {
                await run(binaries.search, "benchmark_luma_find_replace", scratch, root, "", "replace");
            }
        }
    }
    verify(root, corpus.sha256);
} finally {
    rmSync(scratch, { recursive: true, force: true });
}
