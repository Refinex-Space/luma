#!/usr/bin/env node

// Use one git tree for both measurements. Do not expose a working directory,
// ignored files, private configuration, or the developer's open buffers.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const cwd = fileURLToPath(new URL("../", import.meta.url));
const args = process.argv.slice(2);
if (args.length > 1 || (args.length && !/^[0-9a-f]{7,40}$/i.test(args[0]))) {
    throw new Error("Usage: node script/bench-search.mjs [commit-hash]");
}
const git = (args, input) =>
    execFileSync("git", args, { cwd, input, maxBuffer: 256 * 1024 * 1024 });
const revision = git(["rev-parse", "--verify", (args[0] ?? "HEAD") + "^{commit}"])
    .toString()
    .trim();
const files = git(["ls-tree", "-rz", revision])
    .toString()
    .split("\0")
    .flatMap((line) => {
        const entry = /^100[0-7]{3} blob ([a-f0-9]+)\t(.+\.rs)$/.exec(line);
        return entry ? [{ id: entry[1], path: entry[2] }] : [];
    });
const scratch = mkdtempSync(join(tmpdir(), "luma-search-bench-"));
const root = join(scratch, "source");
function benchmark(crate, name) {
    const args = ["test", "--locked", "-p", crate, "--lib", name, "--", "--ignored", "--nocapture", "--test-threads=1"];
    const output = execFileSync("cargo", args, {
        cwd,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "inherit"],
        env: {
            ...process.env,
            ZED_HEADLESS: "1",
            SEED: "0",
            ITERATIONS: "1",
            LUMA_SYMBOL_BENCH_ROOT: root,
            LUMA_SYMBOL_BENCH_CACHE: join(scratch, "symbols"),
            LUMA_SEARCH_FIXTURE: root,
        },
    });
    process.stdout.write(output);
    if (!output.includes("test result: ok. 1 passed;")) throw new Error(`Expected exactly one benchmark for ${name}`);
}

try {
    const objects = git(["cat-file", "--batch"], files.map(({ id }) => id + "\n").join(""));
    const digest = createHash("sha256");
    let offset = 0;
    let total = 0;
    for (const { id, path } of files) {
        const output = resolve(root, path);
        if (!output.startsWith(root + sep)) throw new Error("Invalid source path");
        const end = objects.indexOf(10, offset);
        const [object, type, length] = objects.toString("ascii", offset, end).split(" ");
        const size = Number(length);
        if (end < 0 || object !== id || type !== "blob" || !Number.isSafeInteger(size) || size < 0) {
            throw new Error("Invalid Git object");
        }
        const data = objects.subarray(end + 1, end + 1 + size);
        if (data.length !== size || objects[end + 1 + size] !== 10) throw new Error("Truncated Git object");
        offset = end + size + 2;
        total += data.length;
        digest.update(path).update("\0").update(data);
        mkdirSync(dirname(output), { recursive: true });
        writeFileSync(output, data, { flag: "wx" });
    }
    console.log({ revision, files: files.length, bytes: total, sha256: digest.digest("hex") });
    benchmark("file_finder", "benchmark_workspace_symbols");
    benchmark("file_finder", "benchmark_workspace_symbols");
    for (let round = 0; round < 3; round++) {
        benchmark("search", "benchmark_luma_find_replace");
    }
} finally {
    rmSync(scratch, { recursive: true, force: true });
}
