import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { stageRuntime } from "./stage-mac-runtime.mjs";

function fixture(context) {
    const dir = mkdtempSync(join(tmpdir(), "luma-runtime-"));
    context.after(() => rmSync(dir, { recursive: true, force: true }));
    return { dir, source: join(dir, "zed"), output: join(dir, "runtime/zed") };
}

test("the staged executable keeps its UUID, behavior and source, including on a no-op build",
    { skip: process.platform !== "darwin" }, context => {
        const { source, output } = fixture(context);
        execFileSync("/usr/bin/xcrun", ["clang", "-g", "-x", "c", "-", "-o", source], {
            input: '#include <stdio.h>\nstatic int local(void){return 42;}\nint main(void){printf("%d", local());}\n',
        });
        const original = readFileSync(source);
        assert.equal(stageRuntime(source, output), "staged");
        assert.deepEqual(readFileSync(source), original);
        assert(statSync(output).size < original.length);
        assert.equal(execFileSync(output, { encoding: "utf8" }), "42");
        const inode = statSync(output).ino;
        assert.equal(stageRuntime(source, output), "unchanged");
        assert.equal(statSync(output).ino, inode);
        assert.throws(() => stageRuntime(source, source), /distinct/);
        assert.deepEqual(readFileSync(source), original);
        writeFileSync(source, "not an executable");
        assert.throws(() => stageRuntime(source, output));
        assert.equal(statSync(output).ino, inode);
    });

test("staging refuses to follow a linked executable", { skip: process.platform !== "darwin" }, context => {
    const { dir, source } = fixture(context);
    const original = join(dir, "original");
    writeFileSync(original, "untouched");
    symlinkSync(original, source);
    assert.throws(() => stageRuntime(source, original), /regular file/);
    assert.equal(readFileSync(original, "utf8"), "untouched");
});

test("an explicitly signed executable cannot accidentally enter the pre-signing path",
    { skip: process.platform !== "darwin" }, context => {
        const { source, output } = fixture(context);
        execFileSync("/usr/bin/xcrun", ["clang", "-x", "c", "-", "-o", source], {
            input: "int main(void) { return 0; }\n",
        });
        execFileSync("/usr/bin/codesign", ["--force", "--sign", "-", "--timestamp=none", source], { stdio: "pipe" });
        const before = readFileSync(source);
        assert.throws(() => stageRuntime(source, output), /before application signing/);
        assert.deepEqual(readFileSync(source), before);
        execFileSync("/usr/bin/codesign", ["--verify", "--strict", source]);
    });

test("local release recipe fixes the desktop target, lockfile and bundle settings", async () => {
    const { releaseArgs } = await import("./stage-mac-runtime.mjs");
    const common = ["--config", ".cargo/bundle-config.toml", "rustc", "--locked", "--release",
        "-p", "zed", "--bin", "zed", "--message-format=json-render-diagnostics"];
    const link = ["--", "-C", "link-arg=-Wl,-unexported_symbol,__R*"];
    assert.deepEqual(releaseArgs(false), [...common, ...link]);
    assert.deepEqual(releaseArgs(true), [...common, "--features", "startup-probe", ...link]);
});

test("local release rejects stray build options before invoking Cargo or touching the output", () => {
    const entry = join(import.meta.dirname, "stage-mac-runtime.mjs");
    for (const flags of [["--startup-probe"], ["--build", "--target"], ["--build", "output"]]) {
        assert.throws(() => execFileSync(process.execPath, [entry, ...flags], { stdio: "pipe" }),
            error => /Usage:/.test(error.stderr.toString()));
    }
});

test("staging takes one optimized desktop executable from Cargo, including custom target directories", async () => {
    const { releaseExecutable } = await import("./stage-mac-runtime.mjs");
    const binary = {
        reason: "compiler-artifact", executable: join(tmpdir(), "custom/release/zed"),
        target: { name: "zed", kind: ["bin"] }, profile: { test: false, opt_level: "z" },
    };
    const messages = (...items) => [...items, { reason: "build-finished", success: true }]
        .map(item => JSON.stringify(item)).join("\n") + "\n";
    const unrelated = [
        { ...binary, target: { name: "zed", kind: ["lib"] } },
        { ...binary, target: { name: "other", kind: ["bin"] } },
        { ...binary, profile: { test: true, opt_level: "z" } },
        { ...binary, profile: { test: false, opt_level: "0" } },
        { ...binary, executable: "relative/zed" },
    ];
    assert.equal(releaseExecutable(messages(...unrelated, binary)), binary.executable);
    assert.throws(() => releaseExecutable(messages(...unrelated)), /one desktop/);
    assert.throws(() => releaseExecutable(messages(binary, binary)), /one desktop/);
});
