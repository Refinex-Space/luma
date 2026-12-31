#!/usr/bin/env node
import { execFileSync, spawnSync } from "node:child_process";
import { lstatSync, mkdirSync, mkdtempSync, renameSync, rmSync } from "node:fs";
import { dirname, isAbsolute, join, resolve } from "node:path";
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

export function releaseArgs(probe) {
    return [
        "--config", ".cargo/bundle-config.toml", "rustc", "--locked", "--release",
        "-p", "zed", "--bin", "zed", "--message-format=json-render-diagnostics",
        ...(probe ? ["--features", "startup-probe"] : []),
        "--", "-C", "link-arg=-Wl,-unexported_symbol,__R*",
    ];
}

export function releaseExecutable(messages) {
    const binaries = messages.trim().split("\n").map(line => JSON.parse(line)).filter(item =>
        item.reason === "compiler-artifact" && item.target.name === "zed" && item.target.kind.includes("bin")
        && item.profile.test === false && item.profile.opt_level === "z"
        && typeof item.executable === "string" && isAbsolute(item.executable));
    if (binaries.length !== 1) throw new Error("Expected exactly one desktop release executable from Cargo");
    return binaries[0].executable;
}

function runtimePaths(args) {
    if (args[0] === "--build" && (args.length === 1 || (args.length === 2 && args[1] === "--startup-probe"))) {
        if (process.platform !== "darwin") throw new Error("Requires macOS and Xcode command line tools");
        // Custom target directories and target triples can relocate the binary.
        const source = releaseExecutable(execFileSync("cargo", releaseArgs(args.length === 2), {
            cwd: resolve(import.meta.dirname, ".."), encoding: "utf8", stdio: ["ignore", "pipe", "inherit"],
            maxBuffer: 64 * 1024 * 1024,
        }));
        return [source, join(dirname(dirname(source)), "luma-runtime", "zed")];
    }
    if (!args.length) return ["target/release/zed", "target/luma-runtime/zed"];
    if (args.length === 2 && args.every(value => !value.startsWith("-"))) return args;
    throw new Error("Usage: node script/stage-mac-runtime.mjs [input output | --build [--startup-probe]]");
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const [source, output] = runtimePaths(process.argv.slice(2));
    console.log(stageRuntime(source, output), output);
}
