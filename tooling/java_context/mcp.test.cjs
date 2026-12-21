const assert = require('node:assert/strict');
const { test } = require('node:test');
const { spawn } = require('node:child_process');
const { randomBytes } = require('node:crypto');
const { once } = require('node:events');
const { join } = require('node:path');
const { createInterface } = require('node:readline');
const fs = require('node:fs');
const net = require('node:net');
const { tool, decoded } = require('./mcp.cjs');

async function launch(t) {
  const child = spawn(process.execPath, [join(__dirname, 'mcp.cjs')], {
    env: {}, stdio: ['pipe', 'pipe', 'inherit'],
  });
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  t.after(() => { child.stdin.end(); if (child.exitCode === null) child.kill(); });
  let id = 0;
  function send(method, params, notify = false) {
    const request = { jsonrpc: '2.0', method, params };
    if (!notify) request.id = ++id;
    child.stdin.write(JSON.stringify(request) + '\n');
    return request.id;
  }
  async function request(method, params) {
    const expected = send(method, params);
    const message = JSON.parse((await lines.next()).value);
    assert.equal(message.id, expected);
    return message;
  }
  assert.equal((await request('tools/list', {})).error.code, -32002);
  const init = await request('initialize', { protocolVersion: '2025-06-18', clientInfo: { name: 'Fixture' } });
  assert.equal(init.result.protocolVersion, '2025-06-18');
  send('notifications/initialized', {}, true);
  const list = await request('tools/list', {});
  assert.deepEqual(list.result.tools, [tool]);
  const call = args => request('tools/call', { name: tool.name, arguments: args });
  return { send, request, call };
}

test('advertises only the constrained read-only Java operations', () => {
  assert.equal(tool.inputSchema.properties.operation.enum.length, 24);
  assert.equal(tool.annotations.readOnlyHint, true);
  assert.equal(tool.inputSchema.additionalProperties, false);
  const base = { operation: 'modules', path: 'reactor' };
  for (const bad of [
    { approved: true }, { path: '/tmp/project' }, { path: 'app/../other' }, { path: 'app/.env' },
    { limit: 0 }, { limit: 51 }, { column: 4 }, { line: 2, column: -2 },
    { operation: 'apply' }, { command: 'ignored' }, { endpoint: 'other' }, { since: '../' },
  ]) assert.throws(() => decoded({ ...base, ...bad }));
});

test('initialization and discovery never grant access', { timeout: 8000 }, async t => {
  const { request, call } = await launch(t);
  assert.equal((await call({ operation: 'modules', path: 'reactor' })).result.isError, true);
  assert.equal((await request('tools/call', { name: 'rename', arguments: {} })).error.code, -32602);
  assert.equal((await request('resources/list', {})).error.code, -32601);
});

test('a private endpoint consumes one credential and cancellation closes the client', {
  skip: process.platform === 'win32', timeout: 8000,
}, async t => {
  const endpoint = 'luma-java-' + randomBytes(11).toString('hex');
  const dir = join('/tmp', endpoint);
  fs.mkdirSync(dir, { mode: 0o700 });
  const secret = randomBytes(16).toString('hex');
  fs.writeFileSync(join(dir, 'pair'), secret, { mode: 0o600, flag: 'wx' });
  const server = net.createServer();
  t.after(() => { server.close(); fs.rmSync(dir, { recursive: true, force: true }); });
  server.listen(join(dir, 'context'));
  await once(server, 'listening');
  const { send, call } = await launch(t);
  const query = { operation: 'modules', path: 'reactor' };
  fs.chmodSync(dir, 0o755);
  assert.equal((await call({ endpoint, ...query })).result.isError, true);
  fs.chmodSync(dir, 0o700);
  const connected = once(server, 'connection');
  const first = call({ endpoint, ...query });
  const [socket] = await connected;
  t.after(() => socket.destroy());
  const stream = createInterface({ input: socket })[Symbol.asyncIterator]();
  const read = async () => JSON.parse((await stream.next()).value);
  const hello = await read();
  assert(hello.secret === secret);
  assert.equal(hello.client, 'Fixture');
  assert.deepEqual(await read(), query);
  const result = { revision: 'a'.repeat(64), records: [] };
  socket.write(JSON.stringify(result) + '\n');
  assert.deepEqual((await first).result.structuredContent, result);
  const stale = call(query);
  assert.deepEqual(await read(), query);
  socket.write('{"error":"java_context_stale"}\n');
  assert.equal((await stale).result.content[0].text, 'java_context_stale');
  const id = send('tools/call', { name: tool.name, arguments: query });
  assert.deepEqual(await read(), query);
  const close = once(socket, 'close');
  send('notifications/cancelled', { requestId: id }, true);
  await close;
});
