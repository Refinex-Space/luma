#!/usr/bin/env node
import { execFileSync, spawnSync } from "node:child_process";
import { lstatSync, mkdirSync, mkdtempSync, renameSync, rmSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

function uuids(file) {
    const output = execFileSync("/usr/bin/xcrun", ["dwarfdump", "--uuid", file], { encoding: "utf8", stdio: "pipe" });
    const ids = [...output.matchAll(/^UUID: ([0-9a-f-]{36} \([^)]+\))/gim)].map(match => match[1]);
    if (!ids.length) throw new Error("Expected a Mach-O executable with a build UUID");
    return ids.sort().join("\n");
}

function verifySignature(file) {
    const display = spawnSync("/usr/bin/codesign", ["--display", "--verbose", file], { encoding: "utf8" });
    if (display.error) throw display.error;
    // Intel linker output may be unsigned until the bundle signing phase.
    if (display.status === 1 && display.stderr.endsWith(": code object is not signed at all\n")) return false;
    if (display.status || !/^CodeDirectory .*\blinker-signed\b/m.test(display.stderr)) {
        throw new Error("Expected local linker output before application signing");
    }
    execFileSync("/usr/bin/codesign", ["--verify", "--strict", file]);
    return true;
}

export function stageRuntime(sourcePath, outputPath) {
    if (process.platform !== "darwin") throw new Error("Requires macOS and Xcode command line tools");
    const source = resolve(sourcePath);
    const output = resolve(outputPath);
    const input = lstatSync(source);
    const previous = lstatSync(output, { throwIfNoEntry: false });
    if (!input.isFile() || (previous && !previous.isFile())) throw new Error("Expected a regular file");
    if (previous && previous.dev === input.dev && previous.ino === input.ino) {
        throw new Error("Source and runtime must be distinct");
    }
    const original = uuids(source);
    const signed = verifySignature(source);
    mkdirSync(dirname(output), { recursive: true });
    const directory = mkdtempSync(join(dirname(output), ".luma-stage-"));
    try {
        const copy = join(directory, "zed");
        execFileSync("/usr/bin/xcrun", ["strip", "-x", "-o", copy, source]);
        if (uuids(copy) !== original || verifySignature(copy) !== signed) {
            throw new Error("Staged executable changed UUID or signature state");
        }
        // Replacing identical bytes gives macOS another new executable to inspect.
        if (previous) {
            const comparison = spawnSync("/usr/bin/cmp", ["-s", copy, output]);
            if (comparison.error) throw comparison.error;
            if (comparison.status === 0 && previous.mode === lstatSync(copy).mode) return "unchanged";
            if (![0, 1].includes(comparison.status)) throw new Error("Could not compare the local runtime");
        }
        renameSync(copy, output);
        return "staged";
    } finally {
        rmSync(directory, { recursive: true, force: true });
    }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const paths = process.argv.slice(2);
    if (![0, 2].includes(paths.length)) throw new Error("Usage: node script/stage-mac-runtime.mjs [input output]");
    const [source = "target/release/zed", output = "target/luma-runtime/zed"] = paths;
    console.log(stageRuntime(source, output), output);
}
