#!/usr/bin/env node

// cargo build --locked --release -p zed --bin zed --features startup-probe
// LUMA_VERIFY_STARTUP=1 node script/bench-search.mjs --release --desktop-only --rounds 3 459f53888d
// Extra checks run after the settled sample on Luma snapshots with ProjectPanel.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { constants, copyFileSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, extname, isAbsolute, join, relative, resolve } from "node:path";
import { createInterface } from "node:readline";

const [binaryArg, rootArg, sourceArg, roundsArg = "3", settleArg = "2", mode] = process.argv.slice(2);
const rounds = Number(roundsArg);
const settleMs = Math.round(Number(settleArg) * 1000);
const phases = ["preflight", "desktop_initialized", "first_scene", "document_opened",
    "editor_ready", "scan_observed", "index_complete", "settled"];
const types = new Set([".rs", ".java", ".ts", ".tsx", ".toml", ".md", ".scm", ".proto"]);

function check(condition, message) {
    if (!condition) throw new Error(message);
}

function validateFixture(root, source) {
    const scratch = dirname(root);
    check(root === realpathSync(root) && basename(root) === "source"
        && /^luma-search-bench-[A-Za-z0-9]{6}$/.test(basename(scratch))
        && dirname(scratch) === realpathSync(tmpdir())
        && (lstatSync(scratch).mode & 0o077) === 0 && lstatSync(scratch).uid === process.getuid(),
        "Expected a private scratch/source tree from script/bench-search.mjs");
    check(!isAbsolute(source) && source === relative(root, resolve(root, source))
        && !source.split("/").some(name => name.startsWith(".")), "Invalid source path");
    let count = 0;
    let found = false;
    function visit(directory) {
        for (const name of readdirSync(directory)) {
            check(!name.startsWith("."), "Hidden file in source snapshot");
            const path = join(directory, name);
            const stat = lstatSync(path);
            if (stat.isDirectory()) {
                visit(path);
                continue;
            }
            check(stat.isFile() && stat.nlink === 1 && types.has(extname(name)),
                "Only ordinary, unlinked source files are allowed");
            count++;
            if (path === join(root, source) && stat.size > 0) found = true;
        }
    }
    visit(root);
    check(found, "Missing or empty target source file");
    return count;
}

async function measure(binary, root, source, home, verification) {
    const data = join(home, "data");
    const temporary = join(home, "tmp");
    mkdirSync(data);
    mkdirSync(temporary);
    const env = {
        HOME: home, CFFIXED_USER_HOME: home, TMPDIR: temporary,
        XDG_DATA_HOME: data, XDG_CONFIG_HOME: join(data, "config"),
        XDG_CACHE_HOME: join(home, "Library/Caches"), XDG_STATE_HOME: join(home, ".local/state"),
        LANG: "en_US.UTF-8", PATH: "/usr/bin:/bin", SHELL: "/bin/false",
        GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: "/dev/null",
        ZED_WINDOW_POSITION: "0,0", ZED_WINDOW_SIZE: "1280,800",
    };
    if (verification) env.LUMA_VERIFY_STARTUP = verification;
    const quote = JSON.stringify;
    // sandbox-exec replaces itself with this binary. No shell or other helper
    // may start, including a project-configured tool discovered during scanning.
    const policy = `(version 1)
        (allow default)
        (deny network*)
        (deny process-exec)
        (allow process-exec (literal ${quote(binary)}))
        (deny file-read* (subpath "/Users") (subpath "/private/tmp") (subpath "/private/var/folders"))
        (allow file-read-metadata (subpath "/Users") (subpath "/private/tmp") (subpath "/private/var/folders"))
        (allow file-read* (literal ${quote(binary)}) (subpath ${quote(home)}) (subpath ${quote(root)}))
        (deny file-write*)
        (allow file-write* (subpath ${quote(home)}) (literal "/dev/null"))`;
    const command = ["-p", policy, binary, "--startup-probe", String(settleMs),
        "--user-data-dir", data, root, join(root, source)];
    const start = performance.now();
    const child = spawn("/usr/bin/sandbox-exec", command, {
        cwd: home, env, stdio: ["ignore", "pipe", "pipe"],
        timeout: 120_000 + settleMs, killSignal: "SIGKILL",
    });
    const events = [];
    let failure = "";
    let recentDocumentAttempt = false;
    createInterface({ input: child.stdout }).on("line", line => {
        if (line.startsWith("LUMA_STARTUP ")) {
            events.push({ spawn_ms: performance.now() - start, text: line.slice("LUMA_STARTUP ".length) });
        }
    });
    createInterface({ input: child.stderr }).on("line", line => {
        if (/^Startup probe failed: [\w. ,'-]+$/.test(line)) failure = line;
        if (line.includes("SharedFileList")) recentDocumentAttempt = true;
        if (line.startsWith("sandbox-exec:")) failure = "macOS sandbox launch failed";
        if (line.includes("unexpected argument '--startup-probe'")) failure = "Rebuild with --features startup-probe";
        const panic = /panicked at (crates\/[\w./-]+\.rs:\d+:\d+)/.exec(line);
        if (panic) failure = "Panic at " + panic[1];
    });
    const [status, signal] = await once(child, "close");
    const wallMs = performance.now() - start;
    check(!recentDocumentAttempt, "AppKit attempted to record a recent document");
    check(status === 0, `Native probe stopped after ${events.length} events (${signal ?? status}). ${failure}`);
    check(events.length === phases.length + 1, "Incomplete startup report");
    const samples = {};
    let previous = 0;
    for (const [index, phase] of phases.entries()) {
        const event = events[index];
        const sample = JSON.parse(event.text);
        check(sample.phase === phase && Number.isFinite(sample.main_ms) && sample.main_ms >= previous
            && Number.isSafeInteger(sample.rss_bytes) && sample.rss_bytes > 0
            && Number.isSafeInteger(sample.peak_rss_bytes) && sample.peak_rss_bytes > 0,
            "Invalid startup measurement for " + phase);
        previous = sample.main_ms;
        samples[phase] = { ...sample, spawn_ms: event.spawn_ms };
    }
    const result = JSON.parse(events.at(-1).text);
    check(result.ok && result.hidden && result.restricted && result.visible_files > 0 && result.indexed_files > 0 && result.declarations > 0,
        "Hidden restricted workspace verification failed");
    return { status, wallMs, ...result, samples };
}

function summarize(values) {
    values.sort((a, b) => a - b);
    const middle = Math.floor(values.length / 2);
    return {
        median: values.length % 2 ? values[middle] : (values[middle - 1] + values[middle]) / 2,
        p95: values[Math.ceil(values.length * 0.95) - 1],
    };
}

async function main() {
    check(binaryArg && rootArg && sourceArg && process.argv.length <= 8
        && (mode === undefined || mode === "--fresh-executable")
        && Number.isInteger(rounds) && rounds > 0 && rounds <= 20
        && Number.isInteger(settleMs) && settleMs >= 0 && settleMs <= 60_000,
        "Usage: node script/native-startup-probe.mjs <binary> <isolated-root> <relative-source> [rounds=3] [settle-seconds=2] [--fresh-executable]");
    check(process.platform === "darwin", "Native startup measurement requires macOS");
    const binary = realpathSync(binaryArg);
    const root = resolve(rootArg);
    check(lstatSync(binary).isFile() && basename(binary) === "zed", "Expected the release zed binary");
    const files = validateFixture(root, sourceArg);
    const runs = [];
    for (let round = 1; round <= rounds; round++) {
        const home = mkdtempSync("/private/tmp/luma-native-");
        let staging;
        try {
            // The new inode is outside the writable profile. File copying is
            // complete before the launch clock starts.
            let executable = binary;
            if (mode) {
                staging = mkdtempSync("/private/tmp/luma-executable-");
                executable = join(staging, "zed");
                copyFileSync(binary, executable, constants.COPYFILE_EXCL);
            }
            const verification = process.env.LUMA_VERIFY_STARTUP === "1" ? (round % 2 ? "plain" : "traced") : null;
            const run = await measure(executable, root, sourceArg, home, verification);
            if (verification) {
                check(run.trace_initially_enabled === (verification === "traced")
                    && run.interaction?.undo && run.interaction?.unopened_top_result
                    && run.interaction.input_draw_ms > 0
                    && run.interaction.lookup_to_draw_ms >= run.interaction.lookup_ms,
                    "Missing editing or navigation checks");
                const phases = run.interaction.phases_ms;
                if (phases?.lookup_snapshot !== undefined) {
                    const lookup = [phases.lookup_snapshot, phases.lookup_queue, phases.lookup_match, phases.lookup_return];
                    check(lookup.every(value => Number.isFinite(value) && value >= 0)
                        && Math.abs(lookup.reduce((sum, value) => sum + value, 0) - run.interaction.lookup_ms) < 0.001,
                        "Inconsistent lookup phase timings");
                }
            }
            check(run.visible_files === files && run.skipped === 0, "Incomplete source tree or index");
            console.log(JSON.stringify({ group: "native", round, source: sourceArg, files, ...run }));
            runs.push(run);
        } finally {
            rmSync(home, { recursive: true, force: true });
            if (staging) rmSync(staging, { recursive: true, force: true });
        }
    }
    const summary = {};
    for (const phase of phases) {
        summary[phase] = {};
        for (const field of ["main_ms", "spawn_ms", "rss_bytes", "peak_rss_bytes"]) {
            summary[phase][field] = summarize(runs.map(run => run.samples[phase][field]));
        }
    }
    console.log(JSON.stringify({
        group: "native_summary", rounds, source: sourceArg, settleMs, files,
        profile: "release", channel: "dev", window: "1280x800 hidden", p95: "nearest rank",
        cache: mode ? "fresh executable, process and profile per run, OS cache retained"
            : "fresh process and profile per run, OS cache retained",
        timing: "main_ms from Rust main; spawn_ms includes sandbox launch, dynamic loading and pipe delivery",
        first_scene: "GPUI scene drawn, no display presentation",
        editor_ready: "restricted workspace, verified active source, MoveRight and redraw",
        summary,
    }));
}

main().catch(error => {
    console.error(error.code ? "Native probe I/O failure " + error.code : error.message);
    process.exitCode = 1;
});
