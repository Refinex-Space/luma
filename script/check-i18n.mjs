import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const read = (path) => readFileSync(join(root, path), "utf8");
const errors = [];

function catalog(path) {
    const entries = new Set();
    const placeholders = (text) => text.match(/\{\w*\}/g)?.sort().join() ?? "";
    for (const line of read(path).trimEnd().split(/\r?\n/)) {
        const [key, value, extra] = line.split("\t");
        if (!key.trim() || !value?.trim() || extra !== undefined) {
            errors.push(`${path}: invalid row for ${key}`);
            continue;
        }
        if (entries.has(key)) errors.push(`${path}: duplicate key ${key}`);
        if (placeholders(key) !== placeholders(value)) {
            errors.push(`${path}: placeholder mismatch for ${key}`);
        }
        entries.add(key);
    }
    return entries;
}

const labels = catalog("crates/i18n/src/zh-CN.tsv");
const commands = catalog("crates/command_palette/src/commands.zh-CN.tsv");
const actions = new Set();
for (const platform of ["macos", "windows", "linux"]) {
    const path = `assets/keymaps/default-${platform}.json`;
    for (const [, namespace, action] of read(path).matchAll(/"([a-z_]+)::([A-Z]\w+)"/g)) {
        if (!commands.has(namespace) || !commands.has(action)) {
            errors.push(`${path}: missing action ${namespace}::${action}`);
        }
        actions.add(`${namespace}::${action}`);
    }
}

// Only explicit literal calls are checked here. The settings tests walk generated pages.
let calls = 0;
function scan(directory) {
    for (const entry of readdirSync(join(root, directory), { withFileTypes: true })) {
        const path = join(directory, entry.name);
        if (entry.isDirectory()) {
            scan(path);
        } else if (entry.isFile() && path.endsWith(".rs")) {
            const literal = /\b(?:ui|crate|i18n)::t\(\s*"((?:[^"\\]|\\.)*)"/g;
            for (const [, source] of read(path).matchAll(literal)) {
                const key = source.replace(/\\(["\\])/g, "$1");
                if (!labels.has(key)) errors.push(`${path}: missing translation for ${key}`);
                calls++;
            }
        }
    }
}
for (const directory of readdirSync(join(root, "crates"), { withFileTypes: true })) {
    if (directory.isDirectory() && readdirSync(join(root, "crates", directory.name)).includes("src")) {
        scan(join("crates", directory.name, "src"));
    }
}

console.log(`${labels.size} UI entries, ${calls} literal calls, ${commands.size} command entries, ${actions.size} default actions`);
if (errors.length) {
    console.error(errors.join("\n"));
    process.exitCode = 1;
}
