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
