// Run after the GPUI and runtime suites. Pass the built desktop binary for the symbol check.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { once } from "node:events";
import { resolve } from "node:path";

const output = (program, args) => execFileSync(program, args, { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });
const read = name => readFileSync(name, "utf8");
const metadata = JSON.parse(output("cargo", ["metadata", "--locked", "--format-version", "1", "--no-deps"]));
const retired = new Set(["agent", "eval_cli"]);
for (const pkg of metadata.packages) {
    assert(!retired.has(pkg.name), pkg.name);
    for (const dep of pkg.dependencies) {
        assert(!retired.has(dep.name), pkg.name + " -> " + dep.name);
    }
}
for (const directory of retired) assert(!existsSync("crates/" + directory + "/Cargo.toml"));
const tree = output("cargo", ["tree", "--locked", "-p", "zed", "-e", "normal", "--prefix", "none"]);
assert.doesNotMatch(tree, /^(agent|eval_cli) v/m);
for (const name of ["agent_servers", "agent_ui", "acp_thread", "ide_ai"]) {
    assert(tree.includes("\n" + name + " v"), name);
}

const removed = /\b(?:NativeAgentServer|NativeAgentConnection|ZED_AGENT_ID|NATIVE_AGENT_NAME|SiblingThreadHost|CreateThreadToolFeatureFlag|run_turn_internal|as_native_thread|as_native_connection|Agent::NativeAgent|NewThreadChoice::Native)\b/;
const sources = output("git", ["ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", "crates"])
    .split("\0").filter(file => file.endsWith(".rs") && existsSync(file));
const registrations = [];
for (const file of sources) {
    const source = read(file);
    assert.doesNotMatch(source, removed, file);
    if (file.startsWith("crates/ide_ai/")) {
        assert.doesNotMatch(source, /\b(?:AgentServerDelegate|AgentConnection|LanguageModelRegistry|stream_completion|new_session|submit_prompt|execute_tool|run_turn)\b/, file);
    }
    if (file.includes("/test_support.") || file.includes("/visual_test_runner.")) continue;
    for (const match of source.matchAll(/^impl(?:<[^>]+>)?\s+(?:\w+::)*AgentServer\s+for\s+(\w+)/gm)) {
        registrations.push([file, match[1]]);
    }
}
assert.deepEqual(registrations.sort(), [
    ["crates/agent_servers/src/custom.rs", "CustomAgentServer"],
    ["crates/agent_servers/src/native.rs", "NativeProvider"],
]);
const provider = read("crates/agent_servers/src/native.rs");
const providers = [...provider.matchAll(/Self::(\w+) => "luma\.native\.(\w+)"/g)].map(match => match[2]);
assert.deepEqual(providers.sort(), ["claude", "codex", "opencode"]);
const menu = read("crates/agent_ui/src/agent_panel/entry.rs");
assert.match(menu, /for provider in NativeProvider::ALL/);
assert.match(menu, /acp_provider\(id\) == Some\(provider\)/);
assert.doesNotMatch(read("crates/agent_servers/src/custom.rs"), /load_from_system_keychain|zed_credentials_provider/);
const ui = read("crates/agent_ui/src/agent_ui.rs");
assert.match(ui, /pub fn server\(&self\)[\s\S]*?Self::LegacyHistory => None,/);
assert.match(ui, /impl Default for Agent \{[^}]*Self::NativeRuntime\(agent_servers::NativeProvider::Codex\)/);
assert.doesNotMatch(read("crates/language_model/src/registry.rs"), /available_fallback_model|set_should_use_fallback/);
for (const platform of ["macos", "windows", "linux"]) {
    const keys = read("assets/keymaps/default-" + platform + ".json");
    assert.match(keys, /"agent::NewThread"/);
    assert.doesNotMatch(keys, /agent::(?:ManageProfiles|NewNativeAgentThread|ResetThreadToDefaults)/);
}
console.log(JSON.stringify({ packages: metadata.packages.length, sources: sources.length, registrations, providers }));
for (const file of process.argv.slice(2)) {
    const symbols = spawn("nm", ["-j", resolve(file)], { stdio: ["ignore", "pipe", "inherit"] });
    const closed = once(symbols, "close");
    const known = new Set(["NativeProvider", "CustomAgentServer", "ide_ai"]);
    let entries = 0;
    for await (const symbol of createInterface({ input: symbols.stdout })) {
        assert.doesNotMatch(symbol, /NativeAgentServer|NativeAgentConnection|run_turn_internal|as_native_thread|SiblingThreadHost|ZED_AGENT_ID|NATIVE_AGENT_NAME/);
        for (const name of known) if (symbol.includes(name)) known.delete(name);
        entries++;
    }
    assert.equal((await closed)[0], 0, "nm failed");
    assert.deepEqual([...known], [], "Use an unstripped local build");
    console.log(JSON.stringify({ file, entries }));
}
