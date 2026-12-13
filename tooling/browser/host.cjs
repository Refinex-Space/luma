'use strict';

const { app, BrowserWindow, session, dialog, clipboard, ClipboardItem } = require('electron');
const { createInterface } = require('node:readline');
const path = require('node:path');
const createInspector = require('./inspect.cjs');
const { share } = require('./mcp.cjs');

if (process.versions.electron !== '45.7.0') throw new Error('Expected Electron 45.7.0');
app.enableSandbox();
app.setPath('userData', path.join(__dirname, 'profile'));
app.setPath('sessionData', app.getPath('userData'));
app.setName('Luma Browser');
app.dock?.hide();

const tabs = new Map();
const allowed = new Set(['navigate', 'reload', 'snapshot', 'inspect', 'click', 'hover', 'type',
  'select', 'scroll', 'key', 'drag', 'screenshot', 'diagnostics', 'performance', 'emulate',
  'annotations', 'resolve']);

function send(message, bytes) {
  process.stdout.write(JSON.stringify(message) + '\n');
  if (bytes) process.stdout.write(bytes);
}

function web(value) {
  const url = URL.parse(value);
  if (!url || !['http:', 'https:'].includes(url.protocol) || url.username || url.password ||
      value.length > 8192) return null;
  return url;
}

function createTab(id, scale) {
  const win = new BrowserWindow({
    show: false, frame: false, width: 800, height: 600, useContentSize: true,
    webPreferences: {
      offscreen: { deviceScaleFactor: scale }, sandbox: true, nodeIntegration: false,
      contextIsolation: true, webSecurity: true, webviewTag: false,
      disableBlinkFeatures: 'FileSystemAccess', disableDialogs: true, partition: 'luma', spellcheck: false,
    }
  });
  const contents = win.webContents;
  const inspect = createInspector(contents);
  const emit = (event, fields, bytes) => send({ id, event, ...fields }, bytes);
  const current = () => web(contents.getURL());
  let grant;
  let active = true;
  let busy = false;
  let activeSerial;
  let framePending = false;
  let dirty = false;
  let statePending = false;
  let tools;
  let surface = win.getContentSize();
  let viewport;
  function resize() {
    const [width, height] = viewport ? [viewport.width, viewport.height] : surface;
    win.setContentSize(width, height);
  }
  function state() {
    if (statePending) return;
    statePending = true;
    setImmediate(() => {
      statePending = false;
      if (!contents.isDestroyed()) emit('state', {
        url: current()?.href ?? '', title: contents.getTitle().slice(0, 150),
        loading: contents.isLoadingMainFrame(), zoom: contents.zoomFactor,
        back: contents.navigationHistory.canGoBack(), forward: contents.navigationHistory.canGoForward()
      });
    });
  }
  function revoke() {
    if (!grant) return;
    const previous = grant;
    grant = undefined;
    if (busy && !contents.isDestroyed()) contents.stop();
    previous.connection?.close();
    emit('revoked', { generation: previous.generation });
  }
  async function run(request, owner) {
    if (owner && (owner !== grant || current()?.origin !== owner.origin ||
        !allowed.has(request.action))) throw new Error('Tab access denied');
    switch (request.action) {
      case 'navigate': {
        const url = web(request.url);
        if (!url || (owner && url.origin !== owner.origin)) throw new Error('Navigation denied');
        if (!owner && url.origin !== grant?.origin) revoke();
        await contents.loadURL(url.href);
        return { loaded: true };
      }
      case 'emulate': {
        if (request.width * request.height * scale * scale > 16777216) throw new Error('Viewport too large');
        const result = await inspect(request, owner ? () => owner === grant && current()?.origin === owner.origin : undefined);
        viewport = request.width ? { width: request.width, height: request.height, mobile: Boolean(request.mobile) } : null;
        resize();
        emit('viewport', { viewport });
        return result;
      }
      case 'reload': if (!owner) inspect.beforeReload?.(); contents.reload(); return { reloading: true };
      default: return inspect(request, owner ? () => owner === grant && current()?.origin === owner.origin : undefined);
    }
  }
  async function agent(request, owner) {
    if (!owner || owner !== grant || busy) throw new Error('Tab unavailable');
    busy = true;
    emit('activity', { action: request.action });
    try {
      const result = await run(request, owner);
      if (owner !== grant || current()?.origin !== owner.origin) throw new Error('Access expired');
      return result;
    } finally {
      busy = false;
      emit('activity', { action: '' });
    }
  }
  async function preview({ url, generation, serial }) {
    const target = web(url);
    if (!target || !['localhost', '127.0.0.1', '[::1]'].includes(target.hostname) ||
        target.port === '0') throw new Error('Only loopback previews are allowed');
    if (grant || busy || contents.getURL()) throw new Error('Preview requires a new tab');

    // Guard redirects from the first request, before the tab becomes controllable.
    const owner = grant = { generation, origin: target.origin, mode: 'opening' };
    activeSerial = serial;
    busy = true;
    try {
      await contents.loadURL(target.href);
      if (grant !== owner || current()?.origin !== owner.origin) throw new Error('Preview expired');
      owner.mode = 'native';
      return { opened: true };
    } catch (error) {
      if (owner === grant) revoke();
      throw new Error(error.code || 'Preview failed');
    } finally {
      activeSerial = undefined;
      busy = false;
    }
  }
  async function authorize(message) {
    revoke();
    const url = current();
    if (!url || !['localhost', '127.0.0.1', '[::1]'].includes(url.hostname) ||
        message.origin !== url.origin) throw new Error('Share a loopback page only');
    const owner = grant = { generation: message.generation, origin: url.origin, mode: message.mode };
    if (message.mode === 'mcp') {
      const connection = await share(request => agent(request, owner),
        () => { if (owner === grant) revoke(); },
        async name => {
          if (owner !== grant) return false;
          const { response } = await dialog.showMessageBox({
            type: 'warning', title: 'Luma Browser', buttons: ['Deny', 'Allow'],
            defaultId: 0, cancelId: 0, message: 'Allow MCP control of ' + owner.origin + '?',
            detail: 'Unverified client: ' + String(name).replace(/[^a-z0-9 ._-]/gi, '').slice(0,64) +
              '\nThis client can read page content and screenshots, enter text and perform actions until revoked.'
          });
          if (owner !== grant || response !== 1) return false;
          emit('connected');
          return true;
        });
      if (owner !== grant) return connection.close();
      owner.connection = connection;
      emit('endpoint', { endpoint: connection.endpoint });
    }
  }

  contents.setFrameRate(30);
  contents.on('paint', (_, _rect, image) => {
    if (!active || !current()) return;
    if (framePending) { dirty = true; return; }
    const factor = image.getScaleFactors().at(-1) || 1;
    const size = image.getSize(factor);
    const width = size.width;
    const height = size.height;
    if (!width || !height || width * height > 16777216) return;
    const pixels = image.toBitmap({ scaleFactor: factor });
    if (pixels.length !== width * height * 4) return;
    framePending = true;
    emit('frame', { width, height }, pixels);
  });
  for (const event of ['did-start-loading','did-stop-loading','page-title-updated',
    'did-navigate-in-page','did-finish-load']) contents.on(event, state);
  contents.on('did-navigate', () => {
    if (current()?.origin !== grant?.origin) revoke();
    emit('document');
    state();
  });
  function guardNavigation(event) {
    if (!event.isMainFrame) return;
    const target = web(event.url);
    if (!target || (grant && grant.origin !== target.origin)) {
      event.preventDefault();
      revoke();
      emit('error', { message: 'Navigation denied' });
    }
  }
  contents.on('will-navigate', guardNavigation);
  contents.on('will-redirect', guardNavigation);
  contents.setWindowOpenHandler(({ url }) => {
    if (!grant && web(url)) emit('popup', { url });
    return { action: 'deny' };
  });
  contents.on('did-fail-load', (_, code, description, _url, main) => {
    if (main && code !== -3) emit('error', { message: description.slice(0, 120) });
  });
  contents.on('render-process-gone', (_, { reason }) => {
    revoke();
    emit('crash', { message: reason });
  });
  contents.on('found-in-page', (_, result) => {
    if (result.finalUpdate) emit('found', { count: result.matches, index: result.activeMatchOrdinal });
  });
  contents.on('context-menu', (_, params) => emit('context', { url: web(params.linkURL)?.href }));
  contents.on('cursor-changed', (_, cursor) => emit('cursor', { cursor }));
  win.on('closed', () => {
    revoke();
    if (tools && !tools.isDestroyed()) tools.destroy();
    tabs.delete(id);
  });

  return async message => {
    const { op, request } = message;
    switch (op) {
      case 'close': win.destroy(); break;
      case 'ack':
        framePending = false;
        if (dirty && active) { dirty = false; contents.invalidate(); }
        break;
      case 'resize':
        surface = [message.width, message.height];
        if (!viewport) resize();
        break;
      case 'hide': active = false; contents.stopPainting(); break;
      case 'show': active = true; contents.startPainting(); contents.invalidate(); break;
      case 'focus': contents.focus(); break;
      case 'input': contents.sendInputEvent(message.event); break;
      case 'text': await contents.insertText(message.text); break;
      case 'copy': case 'paste': case 'cut': case 'selectAll': case 'stop':
        contents[op](); break;
      case 'find':
        if (message.text) contents.findInPage(message.text, { forward: !message.previous });
        else contents.stopFindInPage('clearSelection');
        break;
      case 'back': revoke(); contents.navigationHistory.goBack(); break;
      case 'forward': revoke(); contents.navigationHistory.goForward(); break;
      case 'zoom':
        contents.zoomFactor = message.step ? Math.min(3, Math.max(0.5, contents.zoomFactor + message.step)) : 1;
        state(); break;
      case 'devtools':
        if (tools && !tools.isDestroyed()) { tools.close(); break; }
        tools = new BrowserWindow({ width: 960, height: 720, title: 'Luma DevTools',
          webPreferences: { sandbox: true, nodeIntegration: false, contextIsolation: true } });
        tools.webContents.setWindowOpenHandler(() => ({ action: 'deny' }));
        contents.setDevToolsWebContents(tools.webContents);
        contents.openDevTools({ mode: 'detach' });
        tools.focus();
        break;
      case 'preview': return preview(message);
      case 'authorize':
        try { await authorize(message); } catch (error) {
          if (grant?.generation === message.generation) revoke();
          throw error;
        }
        break;
      case 'cancel':
        if (grant?.generation === message.generation && activeSerial === message.call) revoke();
        break;
      case 'revoke': revoke(); break;
      case 'agent':
        if (grant?.mode !== 'native' || grant.generation !== message.generation) throw new Error('Not shared');
        if (busy) throw new Error('Tab busy');
        activeSerial = message.serial;
        try { return await agent(request, grant); } finally { activeSerial = undefined; }
      case 'run': return run(request);
      case 'capture': {
        const result = await inspect({ action: 'screenshot', ref: message.ref, copyVisible: !message.ref });
        const png = new Blob([Buffer.from(result.data, 'base64')], { type: 'image/png' });
        await clipboard.write([new ClipboardItem({ 'image/png': png })]);
        emit('copied');
        break;
      }
      case 'history': {
        const history = contents.navigationHistory;
        const current = history.getActiveIndex();
        const entries = history.getAllEntries().map(({ title, url }, index) => ({
          title: title?.slice(0, 150), url: web(url)?.href, index, current: index === current,
        })).filter(entry => entry.url);
        emit('history', { entries: entries.slice(-40) });
        break;
      }
      case 'visit': {
        const history = contents.navigationHistory;
        const entry = history.getEntryAtIndex(message.index);
        if (!entry || !web(entry.url) || entry.url !== message.url) throw new Error('History changed');
        if (message.index !== history.getActiveIndex()) {
          revoke();
          history.goToIndex(message.index);
        }
        break;
      }
      default: throw new Error('Unknown command');
    }
  };
}

app.on('window-all-closed', () => {});
app.whenReady().then(() => {
  const profile = session.fromPartition('luma');
  profile.setPermissionRequestHandler((_contents, _permission, reply) => reply(false));
  profile.setPermissionCheckHandler(() => false);
  profile.setDevicePermissionHandler(() => false);
  profile.on('will-download', event => event.preventDefault());
  profile.webRequest.onBeforeRequest((details, reply) => {
    const url = URL.parse(details.url);
    reply({ cancel: details.resourceType === 'mainFrame' ? !web(details.url) :
      !['http:', 'https:', 'ws:', 'wss:', 'data:', 'blob:', 'about:'].includes(url?.protocol) });
  });
  const lines = createInterface({ input: process.stdin });
  lines.on('close', () => {
    for (const win of BrowserWindow.getAllWindows()) if (!win.isDestroyed()) win.destroy();
    app.exit();
  });
  lines.on('line', async line => {
    const message = JSON.parse(line);
    const { id, serial, op } = message;
    try {
      if (op === 'create') {
        tabs.set(id, createTab(id, message.scale));
        return;
      }
      const tab = tabs.get(id);
      if (!tab) throw new Error('Tab closed');
      const result = await tab(message);
      if (serial) send({ id, serial, event: 'reply', result });
    } catch (error) {
      if (error.code === 'ERR_ABORTED' && !serial) return;
      send({ id, serial, event: 'error', message: String(error.code || error.message).slice(0,180) });
    }
  });
});
