'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const { setTimeout: delay } = require('node:timers/promises');

const runtime = process.env.LUMA_BROWSER_RUNTIME;
const binary = { darwin: 'Electron.app/Contents/MacOS/Electron', win32: 'electron.exe' }[process.platform] || 'electron';

async function serve(context, handle) {
  const server = http.createServer(handle);
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  context.after(() => {
    server.close();
    server.closeAllConnections();
  });
  return 'http://127.0.0.1:' + server.address().port;
}

// A frame header is followed by raw pixels, which can contain any number of newlines.
async function readPackets(stream, receive) {
  let buffer = Buffer.alloc(0);
  let frame;
  for await (const chunk of stream) {
    buffer = buffer.length ? Buffer.concat([buffer, chunk]) : chunk;
    while (buffer.length) {
      if (frame) {
        const size = frame.width * frame.height * 4;
        if (buffer.length < size) break;
        const center = (Math.floor(frame.height / 2) * frame.width + Math.floor(frame.width / 2)) * 4;
        receive({ ...frame, pixel: buffer.readUInt32BE(center) });
        frame = undefined;
        buffer = buffer.subarray(size);
      } else {
        const end = buffer.indexOf(10);
        if (end < 0) break;
        const message = JSON.parse(buffer.toString('utf8', 0, end));
        buffer = buffer.subarray(end + 1);
        if (message.event === 'frame') {
          assert.ok(message.width > 0 && message.height > 0 && message.width * message.height <= 16777216);
          frame = message;
        } else {
          receive(message);
        }
      }
    }
  }
  assert.equal(buffer.length, 0);
  assert.equal(frame, undefined);
}

function startHost(context) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'luma-browser-host-'));
  fs.mkdirSync(path.join(directory, 'profile'));
  for (const file of ['host.cjs', 'inspect.cjs', 'mcp.cjs']) {
    fs.copyFileSync(path.join(__dirname, file), path.join(directory, file));
  }
  const env = { ...process.env };
  for (const name of ['ELECTRON_RUN_AS_NODE', 'ELECTRON_DISABLE_SANDBOX', 'NODE_OPTIONS', 'NODE_PATH']) {
    delete env[name];
  }
  const child = spawn(path.resolve(runtime, binary), [path.join(directory, 'host.cjs')], { cwd: directory, env });
  const packets = [];
  const exited = new Promise(resolve => child.once('close', (code, signal) => resolve([code, signal])));
  let serial = 0;
  let failure;
  let stderr = '';
  child.once('error', error => { failure = error; });
  child.stderr.setEncoding('utf8').on('data', chunk => { stderr = (stderr + chunk).slice(-1024); });
  function send(message) {
    child.stdin.write(JSON.stringify(message) + '\n');
  }
  const reading = readPackets(child.stdout, message => {
    packets.push(message);
    if (message.event === 'frame' && !child.stdin.writableEnded) send({ op: 'ack', id: message.id });
  }).catch(error => { failure = error; });
  child.stdin.on('error', error => { failure = error; });
  context.after(async () => {
    if (child.exitCode === null) child.kill();
    await exited;
    fs.rmSync(directory, { recursive: true, force: true, maxRetries: 3 });
  });

  async function wait(start, description, predicate) {
    const deadline = performance.now() + 6000;
    for (;;) {
      if (failure) throw failure;
      const packet = packets.slice(start).find(predicate);
      if (packet) return packet;
      if (performance.now() > deadline || child.exitCode !== null) {
        throw new Error('Waiting for ' + description + ': ' + JSON.stringify(packets.slice(-4)).slice(0, 800) + stderr);
      }
      await delay(10);
    }
  }
  async function command(id, op, fields = {}) {
    const start = packets.length;
    const sequence = ++serial;
    send({ id, op, serial: sequence, ...fields });
    const response = await wait(start, op, packet => packet.serial === sequence);
    assert.equal(response.id, id);
    if (response.event === 'error') throw new Error(response.message);
    assert.equal(response.event, 'reply');
    return response.result;
  }
  async function shutdown() {
    child.stdin.end();
    assert.deepEqual(await exited, [0, null], stderr);
    await reading;
    if (failure) throw failure;
  }
  return { send, command, packets, wait, shutdown };
}

test('sandboxed browser host renders, handles user input and scopes tab access', {
  skip: runtime ? false : 'Set LUMA_BROWSER_RUNTIME to the Electron runtime directory',
  timeout: 35000,
}, async context => {
  const requests = [];
  let pendingNavigation = false;
  const other = await serve(context, (request, response) => {
    requests.push(request.url);
    response.end('<title>Other</title>');
  });
  const origin = await serve(context, (request, response) => {
    if (request.url === '/hold') {
      pendingNavigation = true;
      return;
    }
    if (request.url === '/redirect') return response.writeHead(302, { Location: other + '/redirected' }).end();
    response.setHeader('Content-Type', 'text/html; charset=utf-8');
    if (request.url === '/session') {
      return response.end(`<!doctype html><script>
        document.title = localStorage.theme === 'night' && !sessionStorage.tab ? 'Shared' : 'Fresh';
      </script>`);
    }
    if (request.url === '/motion') {
      return response.end(`<!doctype html><style>
        @keyframes pulse { from { background: black; } to { background: white; } }
        body { animation: pulse 1s linear infinite alternate; }
      </style>`);
    }
    response.end(`<!doctype html><title>Local</title><style>
        body { background: #00ff00; margin: 0 }
        input,button,a { display: block; box-sizing: border-box; width: 140px; height: 32px }
      </style>
      <input oninput="document.title=this.value">
      <button onclick="document.title='Clicked'">Click</button>
      <a href="/popup" target="_blank">Popup</a>
      <a id="other" href="${other}/clicked">Cross origin</a>
      <script>localStorage.theme='night';sessionStorage.tab='first';</script>`);
  });

  const { send, command, packets, wait, shutdown } = startHost(context);
  const navigate = (id, url) => command(id, 'run', { request: { action: 'navigate', url } });
  const authorize = generation => command(1, 'authorize', { mode: 'native', origin, generation });
  const agent = (generation, request, id = 1) => command(id, 'agent', { generation, request });
  const snapshot = { action: 'snapshot' };
  const frames = start => packets.slice(start).filter(packet => packet.event === 'frame' && packet.id === 1);
  async function click(y) {
    for (const type of ['mouseDown', 'mouseUp']) {
      await command(1, 'input', { event: { type, button: 'left', x: 40, y, clickCount: 1, modifiers: [] } });
    }
  }

  send({ id: 1, op: 'create', scale: 1 });
  await command(1, 'resize', { width: 360, height: 300 });
  await navigate(1, origin);
  await wait(0, 'green page pixels', packet => packet.event === 'frame' && packet.width === 360
    && packet.height === 300 && packet.pixel === 0x00ff00ff);
  await delay(200);
  const stationary = packets.length;
  await delay(1000);
  const idleCount = frames(stationary).length;
  await command(1, 'focus');
  await click(48);
  await wait(stationary, 'mouse click', packet => packet.event === 'state' && packet.title === 'Clicked');
  await click(16);
  await command(1, 'text', { text: '你好' });
  await wait(stationary, 'inserted text', packet => packet.event === 'state' && packet.title === '你好');
  await click(80);
  await wait(stationary, 'popup', packet => packet.event === 'popup' && packet.url === origin + '/popup');

  send({ id: 2, op: 'create', scale: 1 });
  await navigate(2, origin + '/session');
  assert.equal((await command(2, 'run', { request: snapshot })).title, 'Shared');
  await navigate(1, origin + '/motion');
  await wait(packets.length, 'animation', packet => packet.event === 'frame' && packet.id === 1);
  const animated = packets.length;
  await delay(1000);
  const motionFrames = frames(animated);
  assert.ok(new Set(motionFrames.map(frame => frame.pixel)).size > 1);
  assert.ok(idleCount < motionFrames.length);
  await command(1, 'hide');
  const hidden = packets.length;
  await delay(1000);
  const hiddenCount = frames(hidden).length;
  context.diagnostic(`Frames per 1 s sample at 360x300, scale 1: idle ${idleCount}, animated ${motionFrames.length}, hidden ${hiddenCount}`);
  assert.equal(hiddenCount, 0);
  await command(1, 'show');
  await wait(hidden, 'resumed painting', packet => packet.event === 'frame' && packet.id === 1);

  await navigate(1, origin);
  await assert.rejects(agent(1, snapshot), /Not shared/);
  await authorize(1);
  await assert.rejects(agent(0, snapshot), /Not shared/);
  await assert.rejects(agent(1, snapshot, 2), /Not shared/);
  await agent(1, { action: 'navigate', url: origin + '/same' });
  assert.equal((await agent(1, snapshot)).url, origin + '/same');
  await assert.rejects(agent(1, { action: 'navigate', url: other + '/direct' }), /denied/i);
  await command(1, 'revoke');
  await assert.rejects(agent(1, snapshot), /Not shared/);

  for (const [generation, request] of [
    [2, { action: 'click', selector: '#other' }],
    [3, { action: 'navigate', url: origin + '/redirect' }],
  ]) {
    await navigate(1, origin);
    await authorize(generation);
    const start = packets.length;
    // Chromium may dispatch the click reply before beginning the navigation.
    try {
      await agent(generation, request);
      assert.equal(request.action, 'click');
    } catch (error) {
      assert.match(error.message, /denied|expired|authorization|ERR_ABORTED|ERR_BLOCKED_BY_CLIENT|ERR_FAILED/i);
    }
    await wait(start, 'cross-origin revocation', packet => packet.event === 'revoked' && packet.generation === generation);
    await wait(start, 'blocked navigation', packet => packet.event === 'error' && !packet.serial && packet.message === 'Navigation denied');
    await assert.rejects(agent(generation, snapshot), /Not shared/);
    assert.deepEqual(requests, []);
  }

  await navigate(1, origin);
  await authorize(4);
  const start = packets.length;
  send({ id: 1, op: 'agent', generation: 4, serial: 9000, request: { action: 'navigate', url: origin + '/hold' } });
  await wait(start, 'pending navigation', packet => packet.event === 'activity' && pendingNavigation);
  await command(1, 'cancel', { generation: 4, call: 8999 });
  assert.ok(!packets.slice(start).some(packet => packet.event === 'revoked'));
  await command(1, 'cancel', { generation: 4, call: 9000 });
  await wait(start, 'cancelled generation', packet => packet.event === 'revoked' && packet.generation === 4);
  await wait(start, 'cancelled request', packet => packet.serial === 9000 && packet.event === 'error');
  await assert.rejects(agent(4, snapshot), /Not shared/);
  await navigate(1, origin);
  await authorize(5);
  await navigate(1, other + '/manual');
  await assert.rejects(agent(5, snapshot), /Not shared/);
  assert.deepEqual(requests.filter(url => url !== '/favicon.ico'), ['/manual']);
  await command(1, 'close');
  await assert.rejects(command(1, 'focus'), /Tab closed/);
  assert.equal((await command(2, 'run', { request: snapshot })).title, 'Shared');
  await command(2, 'close');
  await shutdown();

  const fresh = startHost(context);
  fresh.send({ id: 1, op: 'create', scale: 1 });
  await fresh.command(1, 'run', { request: { action: 'navigate', url: origin + '/session' } });
  assert.equal((await fresh.command(1, 'run', { request: snapshot })).title, 'Fresh');
  await fresh.command(1, 'close');
  await fresh.shutdown();
});

test('native previews start on a blank tab and restrict the initial navigation', {
  skip: runtime ? false : 'Set LUMA_BROWSER_RUNTIME to the Electron runtime directory',
  timeout: 20000,
}, async context => {
  const hits = [];
  const other = await serve(context, (request, response) => {
    hits.push(request.url);
    response.end('outside');
  });
  let waiting = false;
  const origin = await serve(context, (request, response) => {
    if (request.url === '/redirect') return response.writeHead(302, { Location: other }).end();
    if (request.url === '/pending') { waiting = true; return; }
    response.end('<title>Preview</title>');
  });
  const { send, command, wait, shutdown } = startHost(context);
  for (const id of [1, 2, 3]) send({ id, op: 'create', scale: 1 });
  const preview = (id, url) => command(id, 'preview', { url, generation: 1 });
  const snapshot = id => command(id, 'agent', { generation: 1, request: { action: 'snapshot' } });
  await assert.rejects(preview(1, 'https://example.org/'), /loopback/);
  assert.deepEqual(await preview(1, origin), { opened: true });
  assert.equal((await snapshot(1)).title, 'Preview');
  await assert.rejects(preview(1, origin), /new tab/);
  await command(1, 'revoke');
  await assert.rejects(snapshot(1), /Not shared/);
  await assert.rejects(preview(2, origin + '/redirect'));
  assert.deepEqual(hits, []);
  await assert.rejects(snapshot(2), /Not shared/);
  send({ id: 3, op: 'preview', url: origin + '/pending', generation: 1, serial: 999 });
  await wait(0, 'pending preview', () => waiting);
  await command(3, 'revoke');
  await wait(0, 'cancelled preview', packet => packet.serial === 999 && packet.event === 'error');
  await assert.rejects(snapshot(3), /Not shared/);
  await shutdown();
});

test('viewport, history and pointer feedback match the visible offscreen page', {
  skip: runtime ? false : 'Set LUMA_BROWSER_RUNTIME to the Electron runtime directory',
  timeout: 30000,
}, async context => {
  const origin = await serve(context, (request, response) => {
    response.setHeader('Content-Type', 'text/html');
    response.end(`<!doctype html><title>Page ${request.url}</title>
      <meta name="viewport" content="width=device-width">
      <style>body{height:2000px}button{position:absolute;left:100px;top:400px;width:100px;height:40px}</style>
      <button id="target" onclick="document.title='Hit'">Pick</button>
      <script>onresize = () => { if (innerWidth !== 1200 && location.hash === '#stable') document.title = 'Resized'; };</script>`);
  });
  const { command, packets, wait, send, shutdown } = startHost(context);
  const run = request => command(1, 'run', { request });
  send({ id: 1, op: 'create', scale: 2 });
  await command(1, 'resize', { width: 540, height: 450 });
  await run({ action: 'navigate', url: origin });
  await run({ action: 'navigate', url: origin + '/next' });
  await run({ action: 'scroll', y: 200 });
  const point = { x: 150, y: 220 };
  const hover = await run({ action: 'highlight', ...point });
  const picked = await run({ action: 'pick', ...point });
  assert.equal(picked.selector, '#target');
  assert.deepEqual(hover, picked.rect);
  assert.equal(hover.y, 200);
  const visible = await run({ action: 'screenshot', copyVisible: true });
  const png = Buffer.from(visible.data, 'base64');
  assert.equal(png.readUInt32BE(16), 1080);
  assert.equal(png.readUInt32BE(20), 900);
  const start = packets.length;
  await run({ action: 'emulate', width: 320, height: 640, mobile: true });
  await wait(start, 'portrait surface', item => item.event === 'frame' && item.width === 640 && item.height === 1280);
  assert.equal((await run({ action: 'snapshot' })).viewport.height, 640);
  const rect = (await run({ action: 'inspect', selector: '#target' })).rect;
  const location = { x: rect.x + 50, y: rect.y + 20 };
  assert.equal((await run({ action: 'pick', ...location })).selector, '#target');
  for (const type of ['mouseDown', 'mouseUp']) {
    await command(1, 'input', { event: { type, button: 'left', ...location, clickCount: 1, modifiers: [] } });
  }
  await wait(start, 'mobile hit', item => item.event === 'state' && item.title === 'Hit');
  await run({ action: 'emulate', width: 640, height: 320, mobile: true });
  await wait(start, 'landscape surface', item => item.event === 'frame' && item.width === 1280 && item.height === 640);
  const restored = packets.length;
  await run({ action: 'emulate' });
  await wait(restored, 'restored window', item => item.event === 'frame' && item.width === 1080 && item.height === 900);
  await command(1, 'history');
  const history = await wait(start, 'history', item => item.event === 'history');
  assert.equal(history.entries.at(-1).title, 'Hit');
  assert.equal(history.entries.at(-1).current, true);
  await command(1, 'visit', { index: history.entries[0].index, url: origin + '/' });
  await wait(start, 'back to first entry', item => item.event === 'state' && item.url === origin + '/' && item.forward);
  await command(1, 'resize', { width: 1200, height: 300 });
  await run({ action: 'navigate', url: origin + '/#stable' });
  const beforeCopy = packets.length;
  const large = await run({ action: 'screenshot', copyVisible: true });
  assert.equal(Buffer.from(large.data, 'base64').readUInt32BE(16), 2048);
  assert.equal((await run({ action: 'snapshot' })).viewport.width, 1200);
  assert.ok(!packets.slice(beforeCopy).some(item => item.title === 'Resized'));
  await shutdown();
});
