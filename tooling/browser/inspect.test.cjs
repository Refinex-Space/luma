'use strict';

const assert = require('node:assert/strict');
const { EventEmitter, once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const createInspector = require('./inspect.cjs');

async function integration() {
  const { app, BrowserWindow } = require('electron');
  app.enableSandbox();
  app.dock?.hide();
  app.setPath('userData', process.argv.at(-1));
  await app.whenReady();
  const server = http.createServer((request, response) => {
    if (request.url.startsWith('/failed')) {
      response.writeHead(404).end();
      return;
    }
    response.writeHead(200, { 'Content-Type': 'text/html' });
    response.end('<!doctype html><title>Inspector</title><meta name="viewport" content="width=device-width">' +
      '<h1 data-v-inspector="src/Heading.vue:7:3">Welcome</h1>' +
      '<button id="save"><span>Save</span></button><input id="name">' +
      '<select id="size"><option>S</option><option>L</option></select>' +
      '<p id="result"></p><button id="upload">Upload</button><input hidden type="file" id="file">' +
      '<div style="height:2000px"></div><input type="password" value="hidden-value">' +
      '<input type="hidden" value="hidden-value"><button data-source="../private.ts">Outside</button>' +
      '<script>document.querySelector("#save").onclick=()=>document.querySelector("#result").textContent="saved";' +
      'document.querySelector("#file").oncancel=()=>document.body.dataset.canceled="true";' +
      'document.querySelector("#upload").onclick=()=>document.querySelector("#file").click();' +
      'document.querySelector("#size").onmousemove=e=>{if(e.buttons)document.body.dataset.dragged="true"};' +
      'console.warn("fixture warning"); console.error("Authorization: Bearer hidden-value");' +
      'window.failedRequest = fetch("/failed?param=hidden-value").then(response => response.status);</script>');
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = 'http://127.0.0.1:' + server.address().port;
  const window = new BrowserWindow({
    show: false, width: 640, height: 480,
    webPreferences: { sandbox: true, contextIsolation: true, nodeIntegration: false, offscreen: { deviceScaleFactor: 2 } },
  });
  const contents = window.webContents;
  const run = createInspector(contents);
  try {
    await contents.loadURL(url + '/?param=hidden-value');
    const snapshot = await run({ action: 'snapshot' });
    assert.equal(snapshot.url, url + '/');
    assert.ok(!JSON.stringify(snapshot).includes('hidden-value'));
    assert.ok(snapshot.accessibility.tree.some(item => item.role === 'button' && item.name === 'Save'));
    await assert.rejects(run({ action: 'inspect', selector: 'input[type=hidden]' }), /Protected/);
    assert.equal((await run({ action: 'inspect', selector: '[data-source]' })).source, undefined);
    const { ref } = snapshot.elements.find(item => item.selector === '#save');
    const target = await run({ action: 'inspect', ref });
    assert.equal(target.text, 'Save');
    assert.equal(target.accessibility.role, 'button');
    assert.equal(target.accessibility.name, 'Save');
    const heading = await run({ action: 'pick', x: 15, y: 35 });
    assert.deepEqual(heading.source, { file: 'src/Heading.vue', line: 7, column: 3 });
    await run({ action: 'highlight', ref });
    await run({ action: 'highlight' });
    const area = await run({ action: 'pick', x: 220, y: 250, width: 100, height: 40 });
    assert.equal(area.tag, 'region');
    const [outline] = await run({ action: 'markers', ref: area.ref });
    assert.deepEqual(outline.rect, area.rect);
    const png = await run({ action: 'screenshot', ref: area.ref });
    assert.equal(Buffer.from(png.data, 'base64').readUInt32BE(1) >>> 8, 0x504e47);
    const note = await run({ action: 'annotate', ref, text: 'Increase spacing' });
    await run({ action: 'style', ref, property: 'padding', value: '10px 20px' });
    assert.equal((await run({ action: 'inspect', ref })).styles.padding, '10px 20px');
    await run({ action: 'undo' });
    assert.equal((await run({ action: 'inspect', ref })).styles.padding, target.styles.padding);
    await run({ action: 'redo' });
    const notes = await run({ action: 'annotations' });
    assert.equal(notes[0].changes[0].after, '10px 20px');
    assert.equal((await run({ action: 'resolve', id: note.id })).status, 'resolved');
    await assert.rejects(run({ action: 'style', ref, property: 'background-image', value: 'url(https://example.invalid)' }));
    await run({ action: 'delete', id: note.id });
    assert.equal((await run({ action: 'inspect', ref })).styles.padding, target.styles.padding);
    await run({ action: 'hover', ref });
    contents.zoomFactor = 1.25;
    await run({ action: 'click', ref });
    contents.zoomFactor = 1;
    assert.equal((await run({ action: 'inspect', selector: '#result' })).text, 'saved');
    await contents.executeJavaScript(`
      const lower = document.createElement('button');
      lower.id = 'below-fold';
      lower.textContent = 'Lower';
      lower.onclick = () => document.body.dataset.lower = 'yes';
      document.body.append(lower);
    `);
    await run({ action: 'click', selector: '#below-fold' });
    assert.equal(await contents.executeJavaScript('document.body.dataset.lower'), 'yes');
    await run({ action: 'scroll', y: -5000 });
    const size = snapshot.elements.find(item => item.selector === '#size');
    await run({ action: 'drag', ref, to: size.ref });
    assert.equal(await contents.executeJavaScript('document.body.dataset.dragged'), 'true');
    const text = '你好");throw new Error("';
    await run({ action: 'type', selector: '#name', text });
    assert.equal(await contents.executeJavaScript('document.querySelector("#name").value'), text);
    assert.ok(!JSON.stringify(await run({ action: 'snapshot' })).includes('你好'));
    await assert.rejects(run({ action: 'screenshot' }), /sensitive/);
    await assert.rejects(run({ action: 'screenshot', copyVisible: true }), /sensitive/);
    await run({ action: 'type', selector: '#name', text: '' });
    assert.equal(await contents.executeJavaScript('document.querySelector("#name").value'), '');
    await run({ action: 'key', ref, key: 'Tab' });
    await run({ action: 'select', selector: '#size', value: 'L' });
    assert.equal(await contents.executeJavaScript('document.querySelector("#size").value'), 'L');
    // loadURL resolves at the load event, which need not wait for the fixture's fetch.
    assert.equal(await contents.executeJavaScript('window.failedRequest'), 404);
    const diagnostics = await run({ action: 'diagnostics' });
    assert.ok(diagnostics.console.some(entry => entry.message === 'fixture warning'));
    assert.ok(diagnostics.network.some(entry => entry.status === 404));
    assert.ok(!JSON.stringify(diagnostics).includes('hidden-value'));
    assert.ok((await run({ action: 'performance' })).Nodes > 0);
    assert.equal((await run({ action: 'scroll', y: 200 })).y, 200);
    await assert.rejects(run({ action: 'type', selector: 'input[type=password]', text: 'X' }));
    await run({ action: 'annotate', ref, text: 'Stale' });
    await contents.executeJavaScript('document.querySelector("#save").outerHTML="<button id=save>Replaced</button>"');
    await assert.rejects(run({ action: 'click', ref }), /Stale/);
    assert.equal((await run({ action: 'annotations' }))[0].stale, true);
    await run({ action: 'clear' });
    const replacement = await run({ action: 'inspect', selector: '#save' });
    await contents.loadURL(url);
    await assert.rejects(run({ action: 'click', ref: replacement.ref }), /Stale/);
    const picked = await run({ action: 'inspect', selector: '#save' });
    const pending = await run({ action: 'annotate', ref: picked.ref, text: 'Review after refresh' });
    run.beforeReload();
    const loaded = once(contents, 'did-finish-load');
    contents.reload();
    await loaded;
    const archived = await run({ action: 'annotations' });
    assert.equal(archived[0].stale, true);
    assert.equal(archived[0].text, pending.text);
    assert.ok(!JSON.stringify(archived).includes('#save'));
    assert.deepEqual(await run({ action: 'annotations' }, () => true), []);
    await assert.rejects(run({ action: 'resolve', id: pending.id }, () => true));
    await assert.rejects(run({ action: 'screenshot', ref: pending.ref }), /Stale/);
    const changed = new Promise(resolve => contents.session.cookies.once('changed', () => resolve()));
    await contents.executeJavaScript('document.cookie="fixture=changed;SameSite=Strict"');
    await changed;
    assert.deepEqual(await run({ action: 'annotations' }), []);
    await run({ action: 'emulate', width: 375, height: 480, mobile: true });
    const mobile = await run({ action: 'snapshot' });
    assert.equal(mobile.viewport.width, 375);
    assert.equal(mobile.viewport.touchPoints, 5);
    await run({ action: 'emulate' });
    contents.debugger.detach();
    assert.ok((await run({ action: 'snapshot' })).elements.length);
    await run({ action: 'click', selector: '#upload' });
    assert.equal(await contents.executeJavaScript('document.body.dataset.canceled'), 'true');

    await contents.executeJavaScript(`
      document.body.innerHTML =
        '<div id="closed"></div><div id="open"></div><div id="over"><iframe></iframe></div>' +
        '<div id="label"><label for="password"><span>Account</span></label></div><input id="password" type="password">' +
        '<button id="swap">Swap</button>';
      document.getElementById('swap').onmouseover = function() { this.outerHTML = '<iframe></iframe>'; };
      for (const mode of ['open', 'closed']) {
        document.getElementById(mode).attachShadow({mode}).innerHTML = '<input value="hidden-shadow">';
      }
      document.querySelector('#over').style.width = '300px';
      document.querySelector('#label').style.width = '40px';
    `);
    for (const selector of ['#open', '#closed']) {
      const item = await run({ action: 'inspect', selector });
      await assert.rejects(run({ action: 'screenshot', ref: item.ref }), /sensitive/);
    }
    for (const selector of ['#over', '#label', '#swap']) {
      await assert.rejects(run({ action: 'click', selector }));
    }
    const destination = await run({ action: 'inspect', selector: '#label' });
    await assert.rejects(run({ action: 'drag', selector: '#open', to: destination.ref }));
    await contents.executeJavaScript(`
      document.body.innerHTML =
        '<div id="edge" style="position:absolute;left:-80px;top:0;width:100px;height:30px"></div>' +
        '<input style="position:absolute;left:50px;top:0" value="hidden-value">' +
        '<button id="parent" style="position:absolute;top:60px"><span contenteditable>hidden-editable</span></button>';
      true;
    `);
    const edge = await run({ action: 'inspect', selector: '#edge' });
    const clipped = await run({ action: 'screenshot', ref: edge.ref });
    assert.equal(Buffer.from(clipped.data, 'base64').readUInt32BE(16), 20 * edge.viewport.devicePixelRatio);
    const finalSnapshot = await run({ action: 'snapshot' });
    assert.ok(!JSON.stringify(finalSnapshot).includes('hidden-editable'));
    assert.ok(!JSON.stringify(finalSnapshot).includes('hidden-value'));
    assert.ok(!JSON.stringify(await run({ action: 'inspect', selector: '#parent' })).includes('hidden-editable'));
    await contents.executeJavaScript(`
      document.body.innerHTML = '<input id="flip">';
      document.querySelector('#flip').onfocus = function () { this.type = 'password'; };
      true;
    `);
    await assert.rejects(run({ action: 'type', selector: '#flip', text: 'blocked' }));
    assert.equal(await contents.executeJavaScript('document.querySelector("#flip").value'), '');
  } finally {
    server.close();
    window.destroy();
  }
}

if (process.versions.electron) {
  const { app } = require('electron');
  integration().then(() => app.exit(0), error => {
    console.error(error);
    app.exit(1);
  });
} else {
  const { test } = require('node:test');
  test('rejects unknown actions, revoked sessions, unsupported keys and oversized devices before sending commands', async () => {
    const sent = [];
    const contents = Object.assign(new EventEmitter(), {
      isDestroyed: () => false,
      debugger: Object.assign(new EventEmitter(), {
        isAttached: () => true,
        sendCommand: async method => { sent.push(method); },
      }),
    });
    const run = createInspector(contents);
    await assert.rejects(run({ action: 'Runtime.evaluate' }), /Unknown/);
    await assert.rejects(run({ action: 'snapshot' }, () => false), /authorization/);
    await assert.rejects(run({ action: 'key', key: 'Ctrl+V' }), /Unsupported/);
    await assert.rejects(run({ action: 'emulate', width: 4097, height: 400 }), /Invalid/);
    assert.deepEqual(sent, ['Page.enable', 'Page.setInterceptFileChooserDialog', 'Network.enable']);
  });

  const runtime = process.env.LUMA_BROWSER_RUNTIME;
  const binary = { darwin: 'Electron.app/Contents/MacOS/Electron', win32: 'electron.exe' }[process.platform] || 'electron';
  test('sandboxed Electron inspector', { skip: runtime ? false : 'Set LUMA_BROWSER_RUNTIME to the Electron runtime directory' }, () => {
    const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'luma-inspector-'));
    try {
      const child = require('node:child_process').spawnSync(path.join(runtime, binary), [__filename, profile], { timeout: 30000, killSignal: 'SIGKILL', encoding: 'utf8' });
      assert.equal(child.status, 0, child.stderr || String(child.error));
    } finally {
      fs.rmSync(profile, { recursive: true, force: true });
    }
  });
}
