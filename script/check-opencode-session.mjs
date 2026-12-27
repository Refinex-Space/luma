// Check the installed v2 service against the matching npm contract and a loopback model.
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, symlinkSync } from "node:fs";
import { join, resolve } from "node:path";

assert.equal(process.platform, "darwin", "The offline integration sandbox requires macOS");
const cli = realpathSync(process.env.LUMA_TEST_OPENCODE_EXECUTABLE ??
  execFileSync("/usr/bin/which", ["opencode"], { encoding: "utf8" }).trim());
const source = "crates/agent_servers/src/native";
const output = resolve(execFileSync("git", ["rev-parse", "--git-path", "luma-agent-rebuild"],
  { encoding: "utf8" }).trim(), process.env.LUMA_REBUILD_PHASE === "12" ? "12-release" : "07-opencode");
mkdirSync(output, { recursive: true });
const root = mkdtempSync(join(output, "check-"));
const installation = process.argv[2] ? realpathSync(process.argv[2]) : join(root, "install");
const cwd = join(root, "work");
const env = { HOME: join(root, "home"), TMPDIR: join(root, "tmp"), PATH: "/usr/bin:/bin:/usr/sbin:/sbin",
  LUMA_TEST_OPENCODE: "1", LUMA_TEST_OPENCODE_EXECUTABLE: cli, OPENCODE_DISABLE_MODELS_FETCH: "1",
  OPENCODE_DISABLE_AUTOUPDATE: "1", OPENCODE_DISABLE_CLAUDE_CODE: "1", OPENCODE_DISABLE_FILEWATCHER: "1",
  OPENCODE_DISABLE_PROJECT_CONFIG: "1" };
const node = realpathSync(process.execPath);
const quote = JSON.stringify;
const policy = `(version 1)
  (allow default)
  (deny network-outbound network-inbound)
  (allow network-outbound (remote ip "localhost:*"))
  (allow network-inbound (local ip "localhost:*"))
  (deny file-read* file-write* (subpath "/Users"))
  (allow file-read-metadata (subpath "/Users"))
  (allow file-read* (literal ${quote(cli)}) (literal ${quote(node)}) (subpath ${quote(root)}) (subpath ${quote(join(installation, "node_modules"))}))
  (deny file-write*)
  (allow file-write* (subpath ${quote(root)}) (literal "/dev/null"))`;

try {
  for (const folder of [cwd, env.HOME, env.TMPDIR]) mkdirSync(folder);
  const version = execFileSync("/usr/bin/sandbox-exec", ["-p", policy, cli, "--version"],
    { env, cwd, encoding: "utf8", timeout: 8000 }).trim().replace(/^opencode v/, "");
  assert(["2.4.4", "2.6.4", "2.6.7"].includes(version), "Unverified OpenCode server version");
  if (!process.argv[2]) {
    mkdirSync(installation);
    execFileSync("npm", ["install", "--prefix", installation, "--ignore-scripts", "--save-exact", "--no-audit",
      "--no-fund", "@opencode/client@" + version], {
      cwd, env: { PATH: process.env.PATH, HOME: env.HOME, TMPDIR: env.TMPDIR }, stdio: "inherit",
    });
  }
  const modules = join(installation, "node_modules");
  const pkg = join(modules, "@opencode");
  for (const name of ["client", "schema", "protocol"]) {
    assert.equal(JSON.parse(readFileSync(join(pkg, name, "package.json"), "utf8")).version, version, name);
  }
  const contract = join(pkg, "protocol", "dist", "groups");
  const paths = new Map();
  const groups = ["server", "event", "session", "message", "skill", "command", "model", "agent", "location",
    "integration", "form", "mcp", "permission", "usage", "plugin"];
  for (const file of groups) {
    const raw = readFileSync(join(contract, file + ".js"), "utf8");
    for (const [, verb, name, path] of raw.matchAll(/HttpApiEndpoint\.(get|post|put|delete)\("([^"]+)", "(\/api\/[^"]+)"/g)) {
      paths.set(name, verb.toUpperCase() + " " + path);
    }
  }
  const needed = ["server.info", "event.subscribe", "location.get", "model.list", "model.default",
    "agent.list", "command.list", "skill.list", "plugin.list", "mcp.list", "mcp.add", "mcp.remove",
    "usage.limits", "integration.get", ...["create", "get", "list", "fork", "active", "messages", "switchAgent",
      "switchModel", "prompt", "command", "compact", "interrupt", "inbox.list", "inbox.cancel", "log", "form.list",
      "form.get", "form.reply", "form.cancel", "permission.list", "permission.get", "permission.reply"]
      .map(name => "session." + name)];
  const routes = Object.fromEntries(needed.map(name => {
    assert(paths.has(name), "Missing route " + name);
    return [name, paths.get(name)];
  }));
  const models = readFileSync(join(pkg, "schema", "dist", "model.js"), "utf8");
  const speed = ["base:", "id:", "faster:"].every(field => models.includes(field));
  assert(speed);
  assert.equal(routes["usage.limits"], "GET /api/experimental/usage/limits");
  const defaultVariant = models.includes("defaultVariant:");
  console.log(JSON.stringify({ version, routes, speed, defaultVariant, identity: "local test account" }));
  const scripts = readdirSync(source).filter(name => name.startsWith("opencode") && name.endsWith(".mjs"));
  for (const script of scripts) cpSync(join(source, script), join(cwd, script));
  symlinkSync(modules, join(cwd, "node_modules"), "dir");
  const result = spawnSync("/usr/bin/sandbox-exec", ["-p", policy, node, "--test", "--test-concurrency=1",
    ...scripts.filter(name => name.endsWith(".test.mjs"))], { env, cwd, stdio: "inherit" });
  if (result.error) throw result.error;
  assert.equal(result.status, 0, "OpenCode integration failed");
} finally {
  rmSync(root, { force: true, recursive: true });
}
