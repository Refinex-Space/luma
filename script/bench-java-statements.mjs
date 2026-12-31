#!/usr/bin/env node
// LUMA_JAVA_TEST_GRAMMAR=/path/to/java.wasm \
// node script/bench-java-statements.mjs ../reference/intellij-community --release
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const [checkout, mode, extra] = process.argv.slice(2);
assert(
  checkout && ["--check", "--test", "--release"].includes(mode) && !extra,
  "Usage: node script/bench-java-statements.mjs <intellij-community> --check|--test|--release",
);

const reference = realpathSync(checkout);
const revision = "69f3bd2fc1129de9078ffd2540ab0cd0ef5b9e6e";
const base = "java/java-tests/testData/codeInsight/moveStatementAction";
const suite = "java/java-tests/testSrc/com/intellij/java/openapi/editor/actions/JavaMoveStatementUpDownTest.java";
function git(...args) {
  return execFileSync("git", ["-C", reference, ...args], {
    encoding: "utf8",
    env: { ...process.env, GIT_NO_LAZY_FETCH: "1", GIT_ALLOW_PROTOCOL: "file" },
  });
}
const files = new Set(git("ls-tree", "-r", "--name-only", revision, base).trim().split("\n"));
function source(path) {
  return git("cat-file", "blob", revision + ":" + path).replaceAll("\r\n", "\n");
}

function selection(input) {
  assert(!/[•ˇ«»]/.test(input));
  const offsets = new Map();
  let text = "";
  let previous = 0;
  for (const marker of input.matchAll(/<caret>|<\/?selection>/g)) {
    assert(!offsets.has(marker[0]));
    text += input.slice(previous, marker.index);
    offsets.set(marker[0], text.length);
    previous = marker.index + marker[0].length;
  }
  text += input.slice(previous);
  const caret = offsets.get("<caret>");
  const start = offsets.get("<selection>");
  const end = offsets.get("</selection>");
  const byte = (position) => Buffer.byteLength(text.slice(0, position));
  let marked = text;
  let range = null;
  if (start !== undefined || end !== undefined) {
    assert(start <= end);
    range = [byte(start), byte(end)];
    // GPUI represents a directed selection with a head at either edge.
    // Keep the reference caret separately for strict comparison.
    const reversed = caret !== undefined && Math.abs(caret - start) < Math.abs(caret - end);
    marked =
      text.slice(0, start) +
      (reversed ? "«ˇ" : "«") +
      text.slice(start, end) +
      (reversed ? "»" : "ˇ»") +
      text.slice(end);
  } else if (caret !== undefined) {
    marked = text.slice(0, caret) + "ˇ" + text.slice(caret);
  }
  return { text, marked, range, caret: caret === undefined ? null : byte(caret) };
}

const cases = new Map();
const used = new Set();
for (const [, suffix, body] of source(suite).matchAll(/void test(\w+)\(\)\s*\{([^}]*)\}/g)) {
  const name = suffix.charAt(0).toLowerCase() + suffix.slice(1);
  assert(!cases.has(name));
  const read = (label) => {
    const path = base + "/" + name + label + ".java";
    if (!files.has(path)) return null;
    used.add(path);
    return selection(source(path));
  };
  const input = read("");
  assert(input && input.caret !== null);
  const nextLine = body.includes("settings.BRACE_STYLE = CommonCodeStyleSettings.NEXT_LINE;");
  cases.set(name, {
    source: input.marked,
    editorconfig: nextLine ? "root=true\n[*]\nindent_size=4\nij_java_brace_style=next_line\n" : null,
    // MoveStatementUpDownTestUtil expects no change for a missing output.
    up: read("_afterUp") ?? input,
    down: read("_afterDown") ?? input,
  });
}
assert.equal(cases.size, 69);
assert.deepEqual(used, files);
console.log("Verified", cases.size, "Java cases from", files.size, "files at", revision);
if (mode !== "--check") {
  const grammar = process.env.LUMA_JAVA_TEST_GRAMMAR;
  assert(grammar, "Set LUMA_JAVA_TEST_GRAMMAR to the installed Java syntax grammar.");
  const directory = mkdtempSync(join(tmpdir(), "luma-java-moves-"));
  try {
    const input = join(directory, "cases.json");
    writeFileSync(input, JSON.stringify(Object.fromEntries(cases)), { flag: "wx", mode: 0o600 });
    const result = execFileSync(
      "cargo",
      [
        "test",
        "--locked",
        ...(mode === "--release" ? ["--release"] : []),
        "-p",
        "editor",
        "--lib",
        "--",
        "--ignored",
        "--nocapture",
        "move_statement_external_round_trip",
        "--test-threads=1",
      ],
      {
        cwd: fileURLToPath(new URL("../", import.meta.url)),
        stdio: ["ignore", "pipe", "inherit"],
        encoding: "utf8",
        env: {
          ...process.env,
          ZED_HEADLESS: "1",
          LUMA_JAVA_TEST_GRAMMAR: realpathSync(grammar),
          LUMA_TEST_JAVA_STATEMENTS: input,
        },
      },
    );
    process.stdout.write(result);
    assert.match(result, /test result: ok\. 1 passed; 0 failed; 0 ignored;/);
    assert.match(result, /Java statement directions: 138\b/);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}
