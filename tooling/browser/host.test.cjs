'use strict';

const assert = require('node:assert/strict');
const { test } = require('node:test');
const { setTimeout: delay } = require('node:timers/promises');
const { runtime, serve, startHost } = require('./host-fixture.cjs');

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

test('shared results protect annotations, styles and local paths without replacing the user draft', {
  skip: runtime ? false : 'Set LUMA_BROWSER_RUNTIME to the Electron runtime directory',
  timeout: 20000,
}, async context => {
  const origin = await serve(context, (_request, response) => {
    response.setHeader('Content-Type', 'text/html; charset=utf-8');
    response.end(`<!doctype html>
      <p id="hint" data-source="/private/synthetic-local/Checkout.tsx:4:12"
         style="font-family:'private key synthetic-font'">Review total</p>
      <script>console.warn('Review\\u202e total')</script>`);
  });
  const { send, command, shutdown } = startHost(context);
  send({ id: 1, op: 'create', scale: 1 });
  const manual = request => command(1, 'run', { request });
  const agent = request => command(1, 'agent', { generation: 7, request });
  await manual({ action: 'navigate', url: origin + '/?name=synthetic-query' });
  const { ref } = await manual({ action: 'inspect', selector: '#hint' });
  const text = 'Authorization: Bearer synthetic-comment';
  const { id } = await manual({ action: 'annotate', ref, text });
  await command(1, 'authorize', { generation: 7, mode: 'native', origin });
  for (const request of [
    { action: 'annotations' }, { action: 'resolve', id }, { action: 'inspect', ref },
    { action: 'diagnostics' }, { action: 'snapshot' },
  ]) {
    const result = await agent(request);
    assert.doesNotMatch(JSON.stringify(result), /synthetic-|\u202e/);
    if (request.action === 'inspect') {
      assert.equal(result.ref, ref);
      assert.equal(result.selector, '#hint');
      assert.equal(result.source.file, 'Checkout.tsx');
    }
  }
  assert.equal((await manual({ action: 'annotations' }))[0].text, text);
  await assert.rejects(agent({ action: 'snapshot', tab: 2 }), /Invalid/);
  await assert.rejects(agent({ action: 'screenshot', copyVisible: true }), /Invalid/);
  await shutdown();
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
