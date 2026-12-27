// Run at the workspace root. Test reports never include SDK transcripts or configuration.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, symlinkSync } from "node:fs";
import { join, resolve } from "node:path";

const version = "0.3.358";
const cli = "2.1.358";
const sdk = "@anthropic-ai/claude-agent-sdk";
const source = "crates/agent_servers/src/native";
const args = process.argv.slice(2);
assert.equal(process.platform, "darwin", "This isolation profile requires sandbox-exec on macOS");
assert(args.length <= 1, "Pass an existing, isolated install directory or omit it to install");
const output = resolve(execFileSync("git", ["rev-parse", "--git-path", "luma-agent-rebuild"], {
  encoding: "utf8",
}).trim(), process.env.LUMA_REBUILD_PHASE === "12" ? "12-release" : "06-claude");
mkdirSync(output, { recursive: true });
const temp = mkdtempSync(join(output, "check-"));
const installed = args[0] ? realpathSync(args[0]) : join(temp, "install");
const cwd = join(temp, "project");
const env = { HOME: join(temp, "home"), TMPDIR: join(temp, "tmp"), PATH: "/usr/bin:/bin:/usr/sbin:/sbin" };
for (const directory of [cwd, env.HOME, env.TMPDIR]) mkdirSync(directory);
const json = file => JSON.parse(readFileSync(file, "utf8"));

try {
  if (!args[0]) {
    mkdirSync(installed);
    execFileSync("npm", ["install", "--prefix", installed, "--ignore-scripts", "--save-exact",
      "--no-fund", "--no-audit", `${sdk}@${version}`], { cwd, env: { ...env, PATH: process.env.PATH }, stdio: "inherit" });
  }
  const modules = join(installed, "node_modules");
  const pkg = join(modules, sdk);
  const platform = `darwin-${process.arch}`;
  const binary = join(modules, sdk + "-" + platform, "claude");
  assert.equal(json(join(pkg, "package.json")).version, version);
  assert.equal(json(join(modules, sdk + "-" + platform, "package.json")).version, version);
  const manifest = json(join(pkg, "manifest.json"));
  assert.equal(manifest.version, cli);
  assert.equal(statSync(binary).size, manifest.platforms[platform].size);
  assert.equal(createHash("sha256").update(readFileSync(binary)).digest("hex"), manifest.platforms[platform].checksum);
  const types = readFileSync(join(pkg, "sdk.d.ts"), "utf8");
  const controls = ["query", "initializationResult", "supportedModels", "supportedCommands", "supportedAgents",
    "accountInfo", "mcpServerStatus", "setModel", "setPermissionMode", "applyFlagSettings",
    "getContextUsage", "interrupt", "getSessionInfo", "getSessionMessages", "forkSession", "createSdkMcpServer"];
  const driver = readFileSync(join(source, "claude.mjs"), "utf8");
  for (const name of controls) {
    assert(types.includes(name + "("), `Missing SDK control ${name}`);
    assert(driver.includes(name), `Unused SDK control ${name}`);
  }
  for (const event of ["commands_changed", "rate_limit_event", "stream_event", "task_started",
    "task_notification", "user_message_uuids", "command_lifecycle", "terminal_reason", "still_queued"]) {
    assert(types.includes(event) && driver.includes(event), `Missing event ${event}`);
  }
  const launcher = readFileSync(join(source, "launch.rs"), "utf8");
  assert(launcher.includes(`version: "${version}"`) && launcher.includes(`"${cli}"`));
  const node = realpathSync(process.execPath);
  const literal = JSON.stringify;
  const policy = `(version 1)
    (allow default)
    (deny network-outbound network-inbound)
    (allow network-outbound (remote ip "localhost:*"))
    (allow network-inbound (local ip "localhost:*"))
    (deny file-read* file-write* (subpath "/Users"))
    (allow file-read-metadata (subpath "/Users"))
    (allow file-read* (literal ${literal(node)}) (subpath ${literal(temp)}) (subpath ${literal(modules)}))
    (deny file-write*)
    (allow file-write* (subpath ${literal(temp)}) (literal "/dev/null"))`;
  symlinkSync(modules, join(cwd, "node_modules"), "dir");
  for (const file of ["claude.mjs", "claude.test.mjs"]) cpSync(join(source, file), join(cwd, file));
  const isolated = { cwd, env: { ...env, LUMA_TEST_CLAUDE_SDK: "1", CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1" } };
  const actual = execFileSync("/usr/bin/sandbox-exec", ["-p", policy, binary, "--version"], isolated).toString().trim();
  assert.equal(actual.split(" ")[0], cli);
  console.log(JSON.stringify({ version, actual, platform, controls, checksum: "ok" }));
  const result = spawnSync("/usr/bin/sandbox-exec", ["-p", policy, node, "--test", "claude.test.mjs"],
    { ...isolated, stdio: "inherit" });
  if (result.error) throw result.error;
  assert.equal(result.status, 0, "Claude SDK contract or loopback failure");
} finally {
  rmSync(temp, { force: true, recursive: true });
}
