'use strict';
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const {setTimeout: delay} = require('node:timers/promises');

const [target, selector, expected, destination] = JSON.parse(fs.readFileSync(0,'utf8'));
const page = new URL(target);
if (page.protocol !== 'http:' || !['127.0.0.1', 'localhost', '[::1]'].includes(page.hostname)
    || !page.port || page.username || page.password || page.search || page.hash
    || !expected || !destination) process.exit(2);

const chrome = (process.platform === 'darwin'
    ? ['/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', '/Applications/Chromium.app/Contents/MacOS/Chromium']
    : process.platform === 'win32'
        ? [process.env.ProgramFiles, process.env['ProgramFiles(x86)']].filter(Boolean)
            .flatMap(root => ['Google/Chrome/Application/chrome.exe', 'Microsoft/Edge/Application/msedge.exe'].map(file => path.join(root, file)))
        : ['/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser']).find(file => fs.existsSync(file));
if (!chrome) process.exit(3);

const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'luma-check-'));
let browser;
let violation = false;
const proxy = http.createServer((req, res) => {
    let url;
    try { url = new URL(req.url); } catch { res.writeHead(400).end(); return; }
    if (url.origin !== page.origin || url.username || url.password || req.method !== 'GET') {
        res.writeHead(403).end();
        return;
    }
    // Connect to a literal loopback address even if the machine overrides localhost.
    const upstream = http.get({
        hostname: page.hostname === '[::1]' ? '::1' : '127.0.0.1',
        port: page.port, path: url.pathname + url.search, headers: {host: page.host},
    }, response => {
        if (response.statusCode >= 300 && response.statusCode < 400) {
            violation = true;
            response.resume();
            res.writeHead(403).end();
            return;
        }
        res.writeHead(response.statusCode, {
            'X-Content-Type-Options': 'nosniff',
            'Content-Type': response.headers['content-type'] || 'text/plain',
            'Content-Security-Policy': "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; worker-src 'none'; frame-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'; sandbox allow-scripts allow-same-origin",
        });
        response.pipe(res);
    });
    upstream.on('error', () => res.writeHead(502).end());
    res.on('close', () => upstream.destroy());
});
proxy.on('connect', (_, socket) => socket.destroy());
proxy.on('upgrade', (_, socket) => socket.destroy());

async function run() {
    proxy.listen(0, '127.0.0.1');
    await once(proxy, 'listening');
    browser = spawn(chrome, [
        // The disposable test profile has no logins and must not open the user's Keychain.
        ...(process.platform === 'darwin' ? ['--use-mock-keychain'] : []),
        '--headless=new', '--disable-background-networking', '--disable-extensions', '--disable-sync',
        '--no-first-run', '--disable-default-apps', '--disable-component-update', '--no-default-browser-check',
        '--remote-debugging-pipe', '--disable-quic', '--disable-breakpad', '--disable-crash-reporter',
        '--force-webrtc-ip-handling-policy=disable_non_proxied_udp', '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
        '--proxy-server=http://127.0.0.1:' + proxy.address().port, '--proxy-bypass-list=<-loopback>',
        '--user-data-dir=' + profile, 'about:blank',
    ], {windowsHide: true, stdio: ['ignore','ignore','ignore','pipe','pipe']});
    const pending = new Map();
    let id = 0, data = '', sessionId;
    function send(method, params = {}) {
        return new Promise((resolve, reject) => {
            pending.set(++id, {resolve, reject});
            browser.stdio[3].write(JSON.stringify({id, method, params, sessionId}) + '\0');
        });
    }
    const failed = () => { for (const call of pending.values()) call.reject(); };
    browser.on('error', failed);
    browser.on('exit', failed);
    browser.stdio[3].on('error', failed);
    let loaded = false;
    let status = 0, documentId;
    browser.stdio[4].setEncoding('utf8');
    browser.stdio[4].on('data', chunk => {
        data += chunk;
        let boundary;
        while ((boundary = data.indexOf('\0')) >= 0) {
            const event = JSON.parse(data.slice(0, boundary));
            data = data.slice(boundary+1);
            const call = pending.get(event.id);
            if (call) {
                pending.delete(event.id);
                if (event.error) call.reject();
                else call.resolve(event.result);
            } else if (event.sessionId === sessionId && event.method === 'Page.loadEventFired') loaded = true;
            else if (event.sessionId === sessionId && event.method === 'Network.responseReceived' && event.params.type === 'Document' && event.params.requestId === documentId) status = event.params.response.status;
            else if (event.sessionId === sessionId && event.method === 'Network.requestWillBeSent') {
                const {url, method} = event.params.request;
                if (event.params.type === 'Document') { documentId = event.params.requestId; status = 0; loaded = false; }
                if (!url.startsWith('data:') && (!url.startsWith(page.origin + '/') || method !== 'GET')) violation = true;
            }
        }
    });
    const {targetId} = await send('Target.createTarget', {url: 'about:blank'});
    sessionId = (await send('Target.attachToTarget', {targetId, flatten:true})).sessionId;
    await send('Page.enable');
    await send('Browser.setDownloadBehavior', {behavior:'deny'});

    await send('Network.enable');
    await send('Emulation.setDeviceMetricsOverride', {width:1280, height:800, deviceScaleFactor:1, mobile:false});
    loaded = false;
    const nav = await send('Page.navigate', {url:page.href});
    if (violation) return 5;
    if (nav.errorText) return 4;
    for (let n=0; n<100 && (!loaded || !status); n++) await delay(75);
    if (violation) return 5;
    if (!loaded || status < 200 || status >= 300) return 4;
    const evaluate = async expression => (await send('Runtime.evaluate', {expression, returnByValue:true})).result.value;
    if (selector) {
        const point = await evaluate('(() => {const el=document.querySelector(' + JSON.stringify(selector) + '); if(!el)return;el.scrollIntoView({block:"center"});const b=el.getBoundingClientRect();const x=b.x+b.width/2,y=b.y+b.height/2;if(el.contains(document.elementFromPoint(x,y)))return {x,y}})()');
        if (!point) return 6;
        for (const type of ['mousePressed','mouseReleased']) {
            await send('Input.dispatchMouseEvent', {...point,type,button:'left',clickCount:1});
        }
    }
    for (let n=0; n<40; n++) {
        await delay(100);
        if (violation || await evaluate('location.origin') !== page.origin) return 5;
        if (!loaded) continue;
        if (status < 200 || status >= 300) return 4;
        const current = documentId;
        if (await evaluate('document.body.innerText.includes(' + JSON.stringify(expected) + ')')) {
            const shot = await send('Page.captureScreenshot', {format:'png'});
            if (documentId !== current || !loaded || status < 200 || status >= 300 || await evaluate('location.origin') !== page.origin) return 4;
            if (violation || !shot.data || shot.data.length > 16*1024*1024) return 5;
            fs.writeFileSync(destination, Buffer.from(shot.data,'base64'), {flag:'wx',mode:0o600});
            return 0;
        }
    }
    return 7;
}
let finishing = false;
function finish(code) {
    if (finishing) return;
    finishing = true;
    browser?.kill();
    proxy.close();
    proxy.closeAllConnections();
    setTimeout(() => {
        if (browser && browser.exitCode === null) browser.kill('SIGKILL');
        try {fs.rmSync(profile,{recursive:true,force:true,maxRetries:2});} catch {code=8;}
        process.exit(code);
    }, 450);
}
setTimeout(() => finish(9), 45000);
process.on('SIGTERM', () => finish(10));
run().then(finish, () => finish(4));
