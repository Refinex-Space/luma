const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");

test("local agent browser checks isolate requests and require visible evidence", async (t) => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), "luma-browser-test-"));
    const script = fs.readFileSync(path.join(__dirname,
        "../crates/agent_ui/src/conversation_view/thread_view/browser_check.cjs"), "utf8");
    const server = http.createServer((request, response) => {
        if (request.url === "/redirect") {
            response.writeHead(302, { Location: "https://example.invalid/" }).end();
            return;
        }
        if (request.url === "/missing" || request.url === "/ok") {
            response.writeHead(request.url === "/missing" ? 404 : 200, { "Content-Type": "text/html" });
            response.end("Next page");
            return;
        }
        response.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
        response.end(`<button id="check" onclick="this.innerText='Verified'">Run test</button>
            <a href="/missing" id="missingPage">Broken link</a>
            <a href="/ok" id="ok">Next</a><div hidden>Hidden text</div>`);
    });
    t.after(() => {
        server.close();
        fs.rmSync(directory, { recursive: true, force: true });
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const url = "http://127.0.0.1:" + server.address().port;
    for (const [address, selector, text, expected] of [
        [url, "#check", "Verified", 0],
        [url, "#missingPage", "Next page", 4],
        [url, "#ok", "Next page", 0],
        [url, "#missing", "Verified", 6],
        [url, "", "Hidden text", 7],
        [url + "/redirect", "", "Verified", 5],
        ["https://example.invalid/", "", "Verified", 2],
    ]) {
        const output = path.join(directory, `${expected}-${selector}.png`);
        const env = {};
        for (const name of ["PATH", "HOME", "TMPDIR", "TEMP", "TMP", "SystemRoot",
            "ProgramFiles", "ProgramFiles(x86)", "USERPROFILE", "LOCALAPPDATA", "LANG"]) {
            if (process.env[name]) env[name] = process.env[name];
        }
        const child = spawn(process.execPath, ["-e", script], {
            env, cwd: directory, stdio: ["pipe", "ignore", "inherit"], timeout: 55000,
        });
        child.stdin.end(JSON.stringify([address, selector, text, output]));
        const [code] = await once(child, "exit");
        assert.equal(code, expected);
        assert.equal(fs.existsSync(output), code === 0);
        if (code === 0) assert.equal(fs.readFileSync(output).subarray(1,4).toString(), "PNG");
    }
});
