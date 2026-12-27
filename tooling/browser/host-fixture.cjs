'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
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

module.exports = { runtime, serve, startHost };
