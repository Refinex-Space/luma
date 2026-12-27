// Node 24, tsc on PATH and LUMA_BROWSER_RUNTIME pointing to the installed Electron version.
// Add --gpui for the macOS Metal browser tab. The local compiler edits only a fresh fixture.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { isAbsolute, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { test } from "node:test";
import { runtime, serve, startHost } from "../tooling/browser/host-fixture.cjs";

const fixture = resolve(import.meta.dirname, "../crates/zed/tests/fixtures/ide-workbench/ui");
const gpui = process.argv.includes("--gpui");
const read = path => readFileSync(path, "utf8");
const stylesheet = `
  * { box-sizing: border-box }
  body { margin: 0; min-height: 100vh; display: grid; place-items: center; background: #f4f6f9;
         color: #172232; font: 16px system-ui }
  main { width: 414px; background: white; border: 1px solid #dce1e9; border-radius: 16px; padding: 28px }
  h1 { margin: 0 0 24px; font-size: 24px }
  p { margin: 0; line-height: 1.6 }
  #item, #summary { display: flex; justify-content: space-between }
  #summary { border-top: 1px solid #dce1e9; margin-top: 16px; padding-top: 16px; font-weight: 600 }
  #status { font-size: 14px; margin: 8px 0 20px; color: #12634e }
  #status[role=alert] { color: #b42929 }
  button { font: inherit; background: #0c5545; color: white; border: 0; border-radius: 8px; width: 100%; padding: 10px }
  button:disabled { background: #e3e7ec; color: #596577 }
`;
const page = `<!doctype html>
<meta charset="utf-8"><title>Checkout</title>
<link rel="stylesheet" href="/checkout.css">
<main>
  <h1>Checkout</h1>
  <p id="item">1 × Notebook <span>$12.00</span></p>
  <p id="summary">Total <span id="total" data-source="ui/Checkout.tsx:4:12">—</span></p>
  <p id="status" role="alert" data-source="ui/Checkout.tsx:4:12">Loading…</p>
  <button id="review" disabled>Review order</button>
</main>
<script type="module" src="/mount.js"></script>`;
const bootstrap = `
  import { Checkout } from "/Checkout.js";
  const status = document.getElementById("status");
  const review = document.getElementById("review");
  // The fixture's arithmetic would coerce a numeric string. Enforce the component contract at render time.
  globalThis.mount = (component, props) => {
    if (!Number.isInteger(props.cents)) throw Error("Checkout.tsx:4 expected numeric cents");
    return component(props);
  };
  try {
    document.getElementById("total").textContent = "$" + Checkout();
    status.setAttribute("role", "status");
    status.textContent = "Total verified";
    review.disabled = false;
    review.onclick = () => { status.textContent = "Order ready for review"; };
  } catch (error) {
    status.textContent = "Unable to calculate this total";
    console.error(error.message);
  }
`;

function compile(directory, before) {
    const args = ["--project", "ui", "--pretty", "false", "--jsx", "react", "--jsxFactory", "mount",
        "--outDir", "dist", "--noEmit", "false", "--noEmitOnError", "false"];
    const compiler = process.env.LUMA_TEST_TSC;
    const result = spawnSync(compiler ? process.execPath : "tsc", compiler ? [compiler, ...args] : args, {
        cwd: directory, encoding: "utf8", timeout: 30_000,
        env: { HOME: directory, PATH: process.env.PATH, SystemRoot: process.env.SystemRoot },
    });
    if (result.error) throw result.error;
    const log = result.stdout + result.stderr;
    writeFileSync(join(directory, before ? "before-tsc.log" : "after-tsc.log"), log);
    if (before) {
        assert.equal(result.status, 2, log);
        assert.match(log.trim(), /^ui[/\\]Checkout\.tsx\(4,24\): error TS2322: [^\n]+$/);
    } else {
        assert.equal(result.status, 0, log);
    }
}

async function replay(directory, origin, checkout, original) {
    assert.equal(process.platform, "darwin", "This replay requires macOS Metal");
    writeFileSync(checkout, original);
    compile(directory, true);
    const scratch = join(directory, "runtime");
    mkdirSync(scratch);
    const child = spawn("cargo", ["test", "--locked", "-p", "browser_ui", "--features", "e2e",
        "--lib", "browser_resource_visual", "--", "--ignored", "--nocapture"], {
        stdio: ["pipe", "pipe", "inherit"],
        env: { ...process.env, TMPDIR: scratch, VISUAL_TEST_OUTPUT_DIR: directory,
            LUMA_BROWSER_TEST_PORT: new URL(origin).port },
    });
    const done = once(child, "close");
    let applied = false;
    try {
        for await (const line of createInterface({ input: child.stdout })) {
            if (line.endsWith("LUMA_TEST_RECOMPILE_CHECKOUT")) {
                assert(!applied);
                const edited = read(join(directory, "edited-checkout.tsx"));
                assert.equal(edited, original.replace('"1200"', "{1200}"));
                writeFileSync(checkout, edited);
                compile(directory, false);
                applied = true;
                child.stdin.end("updated\n");
            } else {
                console.log(line);
            }
        }
    } finally {
        child.stdin.end();
    }
    assert.deepEqual(await done, [0, null]);
    assert.deepEqual(readdirSync(scratch).filter(entry => entry.startsWith("luma-browser-")), []);
    assert(applied, "The GPUI fixture must request the edit");
    for (const name of ["selection", "note", "diagnostics", "preview", "source", "edit", "fixed", "revoked"]) {
        assert(readFileSync(join(directory, "gpui-" + name + ".png")).length > 1024);
    }
}

test("Luma Browser selects, annotates and verifies the corrected Checkout.tsx component", {
    timeout: gpui ? 30 * 60_000 : 90_000,
}, async context => {
    assert(runtime && isAbsolute(runtime), "Set LUMA_BROWSER_RUNTIME to the installed absolute directory");
    const electron = read(join(runtime, "version")).trim();
    assert.equal(electron, "45.7.0");
    const proof = resolve(execFileSync("git", ["rev-parse", "--git-path", "luma-agent-rebuild"],
        { encoding: "utf8" }).trim(), process.env.LUMA_REBUILD_PHASE === "12" ? "12-release" : process.env.LUMA_REBUILD_PHASE === "11" ? "11-retire" : "10-resources");
    mkdirSync(proof, { recursive: true });
    const directory = mkdtempSync(join(proof, "browser-tsx-"));
    context.diagnostic(directory);
    mkdirSync(join(directory, "ui"));
    for (const file of ["Checkout.tsx", "OrderTotal.tsx", "tsconfig.json"]) {
        copyFileSync(join(fixture, file), join(directory, "ui", file));
    }
    writeFileSync(join(directory, "ui", "mount.d.ts"), "declare function mount(): void;\n");
    const checkout = join(directory, "ui", "Checkout.tsx");
    const original = read(checkout);
    compile(directory, true);
    const origin = await serve(context, (request, response) => {
        response.setHeader("Cache-Control", "no-store");
        response.setHeader("Content-Security-Policy", "default-src 'self'; object-src 'none'; base-uri 'none'");
        if (request.url === "/") return response.writeHead(200, { "Content-Type": "text/html" }).end(page);
        if (request.url === "/checkout.css") return response.writeHead(200, { "Content-Type": "text/css" }).end(stylesheet);
        if (request.url === "/mount.js") return response.writeHead(200, { "Content-Type": "text/javascript" }).end(bootstrap);
        if (request.url === "/Checkout.js" || request.url === "/OrderTotal") {
            const file = request.url === "/Checkout.js" ? "Checkout.js" : "OrderTotal.js";
            return response.writeHead(200, { "Content-Type": "text/javascript" }).end(read(join(directory, "dist", file)));
        }
        response.writeHead(204).end();
    });
    const other = await serve(context, (_request, response) => response.end("<title>Other page</title>"));
    const { send, command, shutdown } = startHost(context);
    const agent = (request, generation = 5) => command(1, "agent", { generation, request });
    const user = request => command(1, "run", { request });
    const capture = async (name, scope = {}) => {
        const { data } = await agent({ action: "screenshot", ...scope });
        const png = Buffer.from(data, "base64");
        assert.equal(png.readUInt32BE(0), 0x89504e47);
        writeFileSync(join(directory, name + ".png"), png);
    };
    send({ id: 1, op: "create", scale: 1 });
    await assert.rejects(agent({ action: "snapshot" }), /Not shared/);
    assert.deepEqual(await command(1, "preview", { generation: 5, url: origin }), { opened: true });
    const before = await agent({ action: "snapshot" });
    const error = before.elements.find(item => item.selector === "#status");
    assert.equal(error.text, "Unable to calculate this total");
    assert(before.elements.find(item => item.selector === "#review").disabled);
    const target = await agent({ action: "inspect", ref: error.ref });
    assert.deepEqual(target.source, { file: "ui/Checkout.tsx", line: 4, column: 12 });
    const { x, y, width, height } = target.rect;
    const area = await user({ action: "pick", x: Math.floor(x), y: Math.floor(y),
        width: Math.ceil(width), height: Math.ceil(height) });
    assert.equal(area.tag, "region");
    const comment = "Fix the order total in Checkout.tsx and verify the review button.";
    const note = await user({ action: "annotate", ref: area.ref, text: comment });
    const [annotation] = await agent({ action: "annotations" });
    assert.equal(annotation.text, comment);
    assert.deepEqual(annotation.target.rect, area.rect);
    assert.equal(annotation.status, "open");
    const diagnostics = await agent({ action: "diagnostics" });
    assert(diagnostics.console.some(row => row.message === "Checkout.tsx:4 expected numeric cents"));
    assert(!diagnostics.console.some(row => row.message.includes("Electron Security Warning")));
    await capture("before");
    await capture("selection", { ref: area.ref });
    assert.equal((await agent({ action: "resolve", id: note.id })).status, "resolved");

    writeFileSync(checkout, original.replace('"1200"', "{1200}"));
    compile(directory, false);
    await agent({ action: "navigate", url: origin });
    await assert.rejects(agent({ action: "inspect", ref: error.ref }), /Stale/);
    const after = await agent({ action: "snapshot" });
    assert.equal((await agent({ action: "inspect", selector: "#total" })).text, "$12.00");
    const button = after.elements.find(item => item.selector === "#review");
    assert.equal(button.disabled, false);
    await agent({ action: "click", ref: button.ref });
    const verified = await agent({ action: "inspect", selector: "#status" });
    assert.equal(verified.text, "Order ready for review");
    const clean = await agent({ action: "diagnostics" });
    assert.deepEqual(clean.console, []);
    await capture("after");
    await assert.rejects(agent({ action: "navigate", url: other }), /denied/i);
    await user({ action: "navigate", url: other });
    await assert.rejects(agent({ action: "snapshot" }), /Not shared/);
    await command(1, "authorize", { mode: "native", generation: 6, origin: other });
    await assert.rejects(agent({ action: "snapshot" }), /Not shared/);
    assert.equal((await agent({ action: "snapshot" }, 6)).title, "Other page");
    await command(1, "revoke");
    await assert.rejects(agent({ action: "snapshot" }, 6), /Not shared/);
    await shutdown();
    if (gpui) await replay(directory, origin, checkout, original);
    assert.equal(read(join(fixture, "Checkout.tsx")), original);
    writeFileSync(join(directory, "proof.json"), JSON.stringify({
        electron, before, target, annotation, diagnostics, after, verified, clean,
        sourceEdit: { before: original, after: read(checkout) },
        denied: ["unshared", "stale ref", "other origin", "switched origin", "previous generation", "revoked"],
    }, null, 2));
});
