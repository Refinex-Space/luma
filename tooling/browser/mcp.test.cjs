'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { createInterface } = require('node:readline');
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const { share } = require('./mcp.cjs');

async function client(context, endpoint = '') {
  const processHandle = spawn(process.execPath, [require.resolve('./mcp.cjs')], {
    env: { ...process.env, LUMA_BROWSER_ENDPOINT: endpoint },
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  context.after(() => processHandle.kill());
  const output = createInterface({ input: processHandle.stdout })[Symbol.asyncIterator]();
  let sequence = 0;
  function send(method, params, id) {
    processHandle.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
  }
  async function receive() {
    const response = JSON.parse((await output.next()).value);
    assert.equal(response.jsonrpc, '2.0');
    return response;
  }
  async function call(method, params) {
    const id = ++sequence;
    send(method, params, id);
    const response = await receive();
    assert.equal(response.id, id);
    return response;
  }
  async function browser(parameters) {
    const response = await call('tools/call', { name: 'luma_browser', arguments: parameters });
    assert.equal(response.error, undefined);
    return response.result;
  }
  assert.equal((await call('tools/list')).error.code, -32600);
  const { result } = await call('initialize', {
    protocolVersion: '2025-06-18', capabilities: {},
    clientInfo: { name: 'Luma-Test\n', version: '1.0' },
  });
  assert.equal(result.protocolVersion, '2025-06-18');
  send('notifications/initialized');
  return { browser, call, send, receive, stop: () => processHandle.stdin.end() };
}

test('discovery works offline and invalid requests cannot choose a path or execute scripts', { timeout: 5000 }, async context => {
  const { browser, call } = await client(context);
  const { tools } = (await call('tools/list')).result;
  assert.deepEqual(tools.map(tool => tool.name), ['luma_browser']);
  assert.deepEqual((await call('ping')).result, {});
  assert.equal((await call('tools/call', { name: 'unknown', arguments: {} })).error.code, -32602);
  assert.equal((await call('other')).error.code, -32601);
  for (const request of [
    { action: 'snapshot' }, { action: 'reload', endpoint: '../outside' },
    { action: 'snapshot', endpoint: { path: 'ipc' } }, { action: 'eval' }, { action: 'constructor' },
    { action: 'type', text: 'abc' }, { action: 'screenshot', x: 20 },
    { action: 'emulate', width: 40, height: 100 },
    { action: 'navigate', url: 'file:///etc' }, { action: 'click', ref: 'e1', selector: 'button' },
  ]) assert.equal((await browser(request)).isError, true);
});

test('denied or cancelled approval expires the endpoint before execution', { timeout: 5000 }, async context => {
  const first = await client(context);
  for (const cancel of [false, true]) {
    const disconnected = Promise.withResolvers();
    const prompted = Promise.withResolvers();
    const decision = Promise.withResolvers();
    let count = 0;
    const { endpoint, close } = await share(() => { count++; }, disconnected.resolve, async name => {
      prompted.resolve(name);
      return decision.promise;
    });
    context.after(close);
    first.send('tools/call', { name: 'luma_browser', arguments: { action: 'snapshot', endpoint } }, 50);
    assert.equal(await prompted.promise, 'Luma-Test');
    if (cancel) first.send('notifications/cancelled', { requestId: 50 });
    else decision.resolve(false);
    assert.equal((await first.receive()).result.isError, true);
    await disconnected.promise;
    decision.resolve(true);
    assert.equal((await first.browser({ action: 'snapshot', endpoint })).isError, true);
    assert.equal(count, 0);
  }
});

test('one approved client owns the connection until revoked and cannot change endpoints', { timeout: 5000 }, async context => {
  const requests = [];
  const approvals = [];
  const { endpoint, close } = await share(async request => {
    requests.push(request);
    if (request.action === 'screenshot') return { data: 'aW1hZ2U=' };
    if (request.action === 'click') throw new Error('Stale reference');
    return { title: '测试' };
  }, () => assert.fail('Explicit close is not a remote disconnect'), name => {
    approvals.push(name);
    return true;
  });
  context.after(close);
  const first = await client(context, endpoint);
  const second = await client(context);
  assert.equal((await first.browser({ action: 'eval' })).isError, true);
  assert.equal((await first.browser({ action: 'type', ref: 'a', text: 'x'.repeat(4097) })).isError, true);
  assert.equal((await first.browser({ action: 'click', ref: 'a', url: 'https://example.org' })).isError, true);
  assert.deepEqual(approvals, []);
  assert.deepEqual(JSON.parse((await first.browser({ action: 'snapshot' })).content[0].text), { title: '测试' });
  assert.equal((await second.browser({ action: 'snapshot', endpoint })).isError, true);
  assert.equal((await first.browser({ action: 'snapshot', endpoint: '0'.repeat(32) })).isError, true);
  assert.match((await first.browser({ action: 'click', ref: 'a' })).content[0].text, /Stale/);
  assert.deepEqual((await first.browser({ action: 'screenshot', ref: 'b' })).content,
    [{ type: 'image', mimeType: 'image/png', data: 'aW1hZ2U=' }]);
  close();
  assert.equal((await first.browser({ action: 'snapshot' })).isError, true);
  assert.deepEqual(approvals, ['Luma-Test']);
  assert.deepEqual(requests, [{ action: 'snapshot' }, { action: 'click', ref: 'a' }, { action: 'screenshot', ref: 'b' }]);
});

test('stdio shutdown revokes the share and removes private files', { timeout: 5000 }, async context => {
  const disconnected = Promise.withResolvers();
  const { endpoint, close } = await share(() => ({}), disconnected.resolve, () => true);
  context.after(close);
  const adapter = await client(context);
  assert.equal((await adapter.browser({ action: 'snapshot', endpoint })).isError, undefined);
  adapter.stop();
  await disconnected.promise;
  if (process.getuid) assert.equal(fs.existsSync(path.join('/tmp', 'luma-browser-' + endpoint)), false);
});

test('unauthenticated local socket cannot reach the confirmation dialog', {
  skip: process.platform === 'win32', timeout: 5000,
}, async context => {
  const disconnected = Promise.withResolvers();
  let reached = false;
  const { endpoint, close } = await share(() => { reached = true; }, disconnected.resolve, () => { reached = true; });
  context.after(close);
  const directory = path.join('/tmp', 'luma-browser-' + endpoint);
  assert.equal(fs.statSync(directory).mode & 0o777, 0o700);
  assert.equal(fs.statSync(path.join(directory, 'key')).mode & 0o777, 0o600);
  const socket = net.createConnection(path.join(directory, 'socket'));
  context.after(() => socket.destroy());
  await once(socket, 'data');
  socket.write(JSON.stringify({ name: 'unknown', challenge: 'a'.repeat(32), signature: 'invalid' }) + '\n');
  await disconnected.promise;
  assert.equal(reached, false);
});

test('revocation suppresses an in-flight reply and closes concurrent calls', { timeout: 5000 }, async context => {
  const entered = Promise.withResolvers();
  const operation = Promise.withResolvers();
  const { endpoint, close } = await share(() => {
    entered.resolve();
    return operation.promise;
  }, () => assert.fail('Unexpected disconnect'), () => true);
  context.after(close);
  const adapter = await client(context);
  adapter.send('tools/call', { name: 'luma_browser', arguments: { action: 'snapshot', endpoint } }, 70);
  await entered.promise;
  assert.equal((await adapter.browser({ action: 'reload' })).isError, true);
  close();
  operation.resolve({ title: 'late result' });
  const response = await adapter.receive();
  assert.equal(response.id, 70);
  assert.equal(response.result.isError, true);
  assert.doesNotMatch(response.result.content[0].text, /late result/);
});
