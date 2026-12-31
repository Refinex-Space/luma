#!/usr/bin/env node
// LUMA_JAVA_TEST_GRAMMAR=/path/to/tree-sitter-java_orchard.wasm \
// node script/bench-linked-java.mjs ../reference/intellij-community --release
import { strict as assert } from "node:assert";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const cwd = fileURLToPath(new URL("../", import.meta.url));
const [reference, mode, extra] = process.argv.slice(2);
assert(reference && ["--release", "--check"].includes(mode) && !extra,
    "Usage: node script/bench-linked-java.mjs <local-intellij-community> --check|--release");

const replay = JSON.parse(readFileSync(join(cwd, "crates/project/src/symbol_trace/java_flow_replay.json")));
const files = replay.files.map((file, index) => {
    const bytes = execFileSync("git", ["-C", realpathSync(reference), "cat-file", "blob", replay.revision + ":" + file], {
        env: { ...process.env, GIT_ALLOW_PROTOCOL: "file", GIT_NO_LAZY_FETCH: "1" },
    });
    assert.equal(createHash("sha256").update(bytes).digest("hex"), replay.sha256[index], file);
    return bytes;
});

for (const { caller, callee, reference, declaration, name, back } of replay.bindings) {
    assert.equal(back, 1);
    for (const [document, start] of [[caller, reference], [callee, declaration]]) {
        assert.equal(files[document].subarray(start, start + Buffer.byteLength(name)).toString(), name);
    }
}
console.log("Verified", files.length, "sources and", replay.bindings.length, "JDT bindings", replay.revision);
if (mode === "--release") {
    assert(process.platform !== "win32", "The captured project uses POSIX source roots");
    assert(process.env.LUMA_JAVA_TEST_GRAMMAR, "Set LUMA_JAVA_TEST_GRAMMAR to the local Java syntax grammar");
    const grammar = realpathSync(process.env.LUMA_JAVA_TEST_GRAMMAR);
    const directory = mkdtempSync(join(tmpdir(), "luma-java-trace-"));
    const file = join(directory, "trace.json");
    try {
        writeFileSync(file, JSON.stringify({ ...replay, texts: files.map(bytes => bytes.toString("utf8")) }), { flag: "wx" });
        for (const [name, test] of [["language", "benchmark_linked_java_sources"], ["project", "benchmark_jdt_module_value_flow"]]) {
            const output = execFileSync("cargo", ["test", "--locked", "--release", "-p", name, "--lib", "--",
                "--ignored", "--nocapture", test], {
                cwd, stdio: ["ignore", "pipe", "inherit"], encoding: "utf8",
                env: { ...process.env, LUMA_JAVA_TEST_GRAMMAR: grammar, LUMA_REAL_FLOW_FIXTURE: file, ZED_HEADLESS: "1" },
            });
            process.stdout.write(output);
            assert.match(output, /test result: ok\. 1 passed; 0 failed; 0 ignored;/);
        }
    } finally {
        rmSync(directory, { force: true, recursive: true });
    }
}
