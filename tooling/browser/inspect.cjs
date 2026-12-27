'use strict';

const { createHash, randomUUID } = require('node:crypto');

// These functions are also installed in a private Chromium world. Keep them
// self-contained and pass user data only as CDP arguments, never as source.
function redact(text, limit = 256, preserveSyntax = false) {
  if (typeof text !== 'string') return '';
  const sample = text.slice(0, limit + 256).replace(/[\0-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]/g, '');
  if (/password|passwd|cookie|secret|authorization|token|api[_-]?key|bearer|private key|[a-z0-9_+-]{24,}|(?:\d[ -]?){13,}|[a-z][a-z\d+.-]*:\/\/[^\s/]*@/i.test(sample)) {
    return '[redacted]';
  }
  return (preserveSyntax ? sample : sample.replace(/[?#][^\s]*/g, '')).replace(/\s+/g, ' ').trim().slice(0, limit);
}

// User-authored notes and development paths stay intact in the IDE. Only
// project their safe fields when responding to a shared client.
function sharedResult(value, key) {
  if (Array.isArray(value)) return value.map(item => sharedResult(item));
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([name, item]) => [name, sharedResult(item, name)]));
  }
  if (typeof value !== 'string') return value;
  if (key === 'ref' && /^[0-9a-f-]{36}-\d+$/.test(value)) return value;
  if (key === 'file' && /^(?:[A-Za-z]:)?\//.test(value)) value = value.split('/').at(-1);
  return redact(value, 2048, key === 'selector');
}

function safeUrl(raw) {
  try {
    const url = new URL(raw);
    if (url.protocol === 'http:' || url.protocol === 'https:') {
      return url.origin.slice(0, 256) + redact(url.pathname, 256);
    }
  } catch {
    // An inline script need not have a URL.
  }
  return '';
}

function inspectDocument(redact, safeUrl, prefix) {
  const references = new Map();
  const elementIds = new WeakMap();
  const annotations = new Map();
  const applied = [];
  const reverted = [];
  let sequence = 0;
  const designProperties = new Set([
    'color', 'background-color', 'opacity', 'font', 'font-family', 'font-size', 'font-weight',
    'font-style', 'line-height', 'letter-spacing', 'text-align', 'text-decoration', 'white-space',
    'width', 'height', 'min-width', 'min-height', 'max-width', 'max-height', 'box-sizing',
    'margin', 'padding', 'border', 'border-color', 'border-radius', 'border-width', 'border-style',
    'box-shadow', 'display', 'flex', 'flex-wrap', 'flex-direction', 'flex-grow', 'flex-shrink',
    'flex-basis', 'align-items', 'align-content', 'align-self', 'justify-content', 'justify-items',
    'justify-self', 'gap', 'column-gap', 'row-gap', 'grid-template-columns', 'grid-template-rows',
    'grid-column', 'grid-row', 'order', 'position', 'top', 'bottom', 'left', 'right', 'z-index',
    ...['margin', 'padding'].flatMap(name => ['top', 'bottom', 'left', 'right'].map(side => name + '-' + side)),
  ]);

  function remember(element, region) {
    const ref = (!region && elementIds.get(element)) || prefix + '-' + ++sequence;
    if (!region) elementIds.set(element, ref);
    references.delete(ref);
    references.set(ref, region ? { region } : { weak: new WeakRef(element) });
    if (references.size > 1024) {
      for (const key of references.keys()) {
        if (!annotations.has(key)) {
          references.delete(key);
          break;
        }
      }
    }
    return ref;
  }

  function resolve(ref) {
    const entry = references.get(ref);
    const element = entry?.weak?.deref();
    if (entry?.region) return { region: entry.region, ref };
    if (!element?.isConnected || element.ownerDocument !== document) {
      throw new Error('Stale element reference. Take another snapshot.');
    }
    if (sensitive(element)) throw new Error('Protected form control.');
    return { element, ref };
  }

  function target(request) {
    if (request.ref !== undefined) return resolve(request.ref);
    let element;
    if (request.selector !== undefined) {
      if (typeof request.selector !== 'string' || request.selector.length > 512) throw new Error('Invalid selector.');
      try {
        element = document.querySelector(request.selector);
      } catch {
        throw new Error('Invalid selector.');
      }
    } else {
      const { x, y, width, height } = request;
      if (![x, y].every(Number.isFinite) || x < 0 || x >= innerWidth || y < 0 || y >= innerHeight) {
        throw new Error('Point outside viewport.');
      }
      if (width !== undefined || height !== undefined) {
        if (![width, height].every(Number.isFinite) || width < 1 || height < 1 || x + width > innerWidth || y + height > innerHeight) {
          throw new Error('Invalid region.');
        }
        const region = { x: x + scrollX, y: y + scrollY, width, height };
        return { ref: remember(null, region), region };
      }
      element = document.elementFromPoint(x, y);
      while (element?.shadowRoot) {
        const child = element.shadowRoot.elementFromPoint(x, y);
        if (!child || child === element) break;
        element = child;
      }
    }
    if (!element) throw new Error('No matching element.');
    if (sensitive(element)) throw new Error('Protected form control.');
    return { element, ref: request.action === 'highlight' ? undefined : remember(element) };
  }

  function bounds({ element, region }) {
    if (region) return { ...region, x: region.x - scrollX, y: region.y - scrollY };
    const { x, y, width, height } = element.getBoundingClientRect();
    return { x, y, width, height };
  }

  function selector(element) {
    const parts = [];
    for (let current = element; current && parts.length < 8; current = current.parentElement) {
      if (current.id && current.id.length < 80 && redact(current.id) === current.id) {
        parts.unshift('#' + CSS.escape(current.id));
        break;
      }
      const name = CSS.escape(current.localName.slice(0, 48));
      let index = 1;
      for (let sibling = current.previousElementSibling; sibling; sibling = sibling.previousElementSibling) {
        if (++index > 1000) return '';
      }
      parts.unshift(index === 1 && !current.nextElementSibling ? name : name + ':nth-child(' + index + ')');
    }
    return parts.join(' > ').slice(0, 512);
  }

  function sensitive(element) {
    if (!element?.matches('input,textarea,select,[contenteditable]')) return false;
    return element?.matches('input[type=password i], input[type=file i], input[type=hidden i]') ||
      /pass|secret|token|card|cc-|one-time|otp|credential|api[_-]?key/i.test(
        ['name', 'id', 'autocomplete'].map(name => element?.getAttribute(name) || '').join(' ')
      );
  }

  function description(element, ref) {
    const tag = element.localName.slice(0, 48);
    const implicit = {
      a: 'link', button: 'button', textarea: 'textbox', select: 'combobox',
      img: 'img', nav: 'navigation', header: 'banner', main: 'main', li: 'listitem',
      input: ({ checkbox: 'checkbox', radio: 'radio', submit: 'button', range: 'slider' })[element.type] || 'textbox',
    };
    const role = redact(element.getAttribute('role') || implicit[tag] || (/^h[1-6]$/.test(tag) ? 'heading' : ''), 48);
    const label = element.getAttribute('aria-label') || element.getAttribute('alt') || element.getAttribute('placeholder');
    let text = '';
    if (!sensitive(element) && !element.closest('textarea,[contenteditable],script,style,noscript')) {
      text = label || '';
      // Avoid collecting a container's whole subtree, hidden content or form values.
      for (let child = element.firstChild, count = 0; !label && child && count < 12; child = child.nextSibling, count++) {
        if (child.nodeType === Node.TEXT_NODE) text += ' ' + child.data.slice(0, 256);
      }
      if (!text.trim() && ['button', 'link', 'heading'].includes(role) && element.childElementCount <= 6 &&
          !element.querySelector('input,textarea,select,[contenteditable]')) {
        text = element.innerText;
      }
    }
    return { ref, tag, role, text: redact(text, 160), selector: selector(element), disabled: element.matches(':disabled') };
  }

  function pageInfo() {
    return {
      url: safeUrl(location.href), title: redact(document.title, 128),
      viewport: {
        width: innerWidth, height: innerHeight, scrollX, scrollY, devicePixelRatio,
        touchPoints: navigator.maxTouchPoints,
      },
    };
  }

  function snapshot() {
    const walker = document.createTreeWalker(document.body || document, NodeFilter.SHOW_ELEMENT);
    const elements = [];
    let scanned = 0;
    let element;
    while ((element = walker.nextNode())) {
      if (++scanned > 3000 || elements.length >= 120) break;
      if (!element.matches('a,button,input,select,textarea,img,summary,main,nav,h1,h2,h3,h4,h5,h6,p,li,label,[role],[contenteditable],[tabindex]') || sensitive(element) ||
          element.closest('[aria-hidden=true], [inert]') || !element.checkVisibility({ visibilityProperty: true })) continue;
      const entry = description(element, remember(element));
      if (entry.role || entry.text || element.matches('[tabindex],[contenteditable]')) elements.push(entry);
    }
    return { ...pageInfo(), elements, truncated: Boolean(element) };
  }

  function inspect(item) {
    const { element, ref } = item;
    const rect = bounds(item);
    if (!element) return { ...pageInfo(), ref, rect, selector: '', text: '', styles: {}, tag: 'region' };
    const styles = {};
    const computed = getComputedStyle(element);
    for (const name of designProperties) {
      const value = computed.getPropertyValue(name);
      if (value && !/url\(/i.test(value)) styles[name] = value.slice(0, 128);
    }
    const metadata = element.closest('[data-v-inspector],[data-source],[data-vue-inspector]');
    const sourceHint = metadata?.getAttribute('data-v-inspector') || metadata?.getAttribute('data-vue-inspector') || metadata?.getAttribute('data-source');
    const selection = getSelection();
    const selectedText = selection && !selection.isCollapsed && !document.activeElement?.matches('input,textarea,[contenteditable]') &&
      element.contains(selection.anchorNode) &&
      element.contains(selection.focusNode) && !sensitive(element) && !element.closest('input,textarea,[contenteditable]')
      ? redact(selection.toString(), 512) : '';
    return {
      ...pageInfo(), ...description(element, ref), rect, styles, selectedText,
      sourceHint: sourceHint?.slice(0, 512),
    };
  }

  function noteFor(item, request) {
    const note = annotations.get(item.ref) || reverted.find(entry => entry.note.ref === item.ref)?.note;
    if (note) return note;
    if (annotations.size >= 32) throw new Error('Annotation limit reached.');
    return {
      id: request.newId, ref: item.ref, text: '', status: 'open',
      target: { ...inspect(item), ...request.metadata }, changes: [],
    };
  }

  function summary(note) {
    const { sourceHint, ...target } = note.target;
    const current = references.get(note.ref);
    const element = current?.weak?.deref();
    const stale = !current?.region && !element?.isConnected;
    if (!stale) target.rect = bounds({ element, region: current.region });
    return { ...note, target, stale };
  }

  function changeStyle(item, request) {
    const { property, value } = request;
    const { element } = item;
    if (!element?.style || !designProperties.has(property) || typeof value !== 'string' || value.length > 128 ||
        /[;{}\\@/]|(?:url|attr|var|env|image|paint)\s*\(/i.test(value) || !CSS.supports(property, value)) {
      throw new Error('Unsupported design property or value.');
    }
    if (applied.length >= 96) throw new Error('Design history limit reached.');
    const note = noteFor(item, request);
    const original = element.getAttribute('style');
    const last = applied.findLast(entry => entry.note === note);
    if (last && last.updated !== original) throw new Error('Inline styles changed outside the inspector.');
    if (original?.length > 8192) throw new Error('Inline style is too large.');
    const before = getComputedStyle(element).getPropertyValue(property).slice(0, 128);
    element.style.setProperty(property, value, 'important');
    const updated = element.getAttribute('style');
    const change = { property, before, after: value };
    applied.push({ note, original, updated, change });
    reverted.length = 0;
    note.changes.push(change);
    note.status = 'open';
    annotations.set(note.ref, note);
    return summary(note);
  }

  function restore(entry, undo) {
    const { element } = resolve(entry.note.ref);
    const expected = undo ? entry.updated : entry.original;
    if (element.getAttribute('style') !== expected) throw new Error('Inline styles changed outside the inspector.');
    const value = undo ? entry.original : entry.updated;
    if (value === null) element.removeAttribute('style');
    else element.setAttribute('style', value);
  }

  function history(undo) {
    const from = undo ? applied : reverted;
    const entry = from.at(-1);
    if (!entry) throw new Error('No more design changes.');
    restore(entry, undo);
    from.pop();
    (undo ? reverted : applied).push(entry);
    const { note, change } = entry;
    if (undo) note.changes.pop();
    else note.changes.push(change);
    if (!note.changes.length && !note.text) annotations.delete(note.ref);
    else annotations.set(note.ref, note);
    return summary(note);
  }

  function remove(note) {
    const entries = applied.filter(entry => entry.note === note);
    if (entries.length && !summary(note).stale) {
      const { element } = resolve(note.ref);
      if (element.getAttribute('style') === entries.at(-1).updated) {
        const value = entries[0].original;
        if (value === null) element.removeAttribute('style');
        else element.setAttribute('style', value);
      }
    }
    for (const stack of [applied, reverted]) {
      for (let index = stack.length - 1; index >= 0; index--) {
        if (stack[index].note === note) stack.splice(index, 1);
      }
    }
    annotations.delete(note.ref);
  }

  function capture(request, fields) {
    const item = request.ref != null || request.width !== undefined || request.selector ? target(request) : null;
    const rect = item ? bounds(item) : { x: 0, y: 0, width: innerWidth, height: innerHeight };
    const x = Math.max(0, Math.floor(rect.x + scrollX));
    const y = Math.max(0, Math.floor(rect.y + scrollY));
    const width = Math.ceil(rect.x + rect.width + scrollX) - x;
    const height = Math.ceil(rect.y + rect.height + scrollY) - y;
    if (width < 1 || height < 1 || width > 8192 || height > 8192) throw new Error('Invalid capture size.');
    for (const field of fields) {
      if (field.ownerDocument !== document || !field.isConnected) throw new Error('Capture context changed.');
      if (!sensitive(field) && !field.isContentEditable && !field.matches('iframe,frame,object,embed') &&
          (!field.value || field.matches('[type=radio],[type=checkbox],[type=button],[type=submit],[type=reset]'))) continue;
      const box = field.getBoundingClientRect();
      if (box.width && box.height && box.right + scrollX >= x && box.left + scrollX <= x + width &&
          box.bottom + scrollY >= y && box.top + scrollY <= y + height) throw new Error('Capture would include a sensitive or filled input.');
    }
    return { x, y, width, height, scale: Math.min(1, 2048 / (Math.max(width, height) * devicePixelRatio)) };
  }

  function verifyHit({ ref, x, y }, node) {
    const { element } = resolve(ref);
    if (node.ownerDocument !== document || !node.isConnected) throw new Error('Invalid hit target.');
    let matched = false;
    let current = node.nodeType === Node.ELEMENT_NODE ? node : node.parentElement;
    for (; current; current = current.parentElement || current.getRootNode().host) {
      if (current.matches('iframe,frame,embed,object,:disabled') || sensitive(current) ||
          (current.localName === 'label' && sensitive(current.control))) throw new Error('Protected hit target.');
      if (current === element) matched = true;
    }
    if (!matched || !element.contains(element.getRootNode().elementFromPoint(x, y))) {
      throw new Error('Target is outside the viewport or obscured.');
    }
    return true;
  }

  function interact(request) {
    const { action, x = 0, y = 0 } = request;
    if (action === 'scroll') {
      if (![x, y].every(value => Number.isFinite(value) && Math.abs(value) <= 100000)) throw new Error('Invalid scroll offset.');
      const scroller = request.ref || request.selector ? target(request).element : window;
      scroller.scrollBy({ left: x, top: y, behavior: 'instant' });
      return { x: scroller.scrollX ?? scroller.scrollLeft, y: scroller.scrollY ?? scroller.scrollTop };
    }
    const { element, ref } = action === 'key' && !request.ref && !request.selector
      ? { element: document.activeElement } : target(request);
    if (!element || element.matches(':disabled, iframe, frame, embed, object') || sensitive(element) || sensitive(element.closest('label')?.control)) {
      throw new Error('Cannot interact with this target.');
    }
    if (action === 'key' || action === 'type') {
      if (action === 'type' && (!element.matches('input,textarea') || element.readOnly ||
          !['text', 'email', 'url', 'search', 'tel', 'number', 'textarea'].includes(element.type))) {
        throw new Error('Expected an editable text field.');
      }
      element.focus();
      if (document.activeElement !== element || sensitive(element)) throw new Error('Invalid focus target.');
      if (action === 'type') element.select();
      return { ref: ref || remember(element) };
    }
    if (action === 'select') {
      if (element.localName !== 'select' || !Array.from(element.options).some(option => option.value === request.value && !option.matches(':disabled'))) {
        throw new Error('Expected a select with a matching option.');
      }
      element.value = request.value;
      element.dispatchEvent(new Event('input', { bubbles: true }));
      element.dispatchEvent(new Event('change', { bubbles: true }));
      return true;
    }
    element.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'instant' });
    const rect = element.getBoundingClientRect();
    const point = {
      x: (Math.max(0, rect.left) + Math.min(rect.right, innerWidth)) / 2,
      y: (Math.max(0, rect.top) + Math.min(rect.bottom, innerHeight)) / 2,
    };
    return { ...point, ref };
  }

  return function dispatch(request, nodes) {
    const { action, id, text } = request;
    switch (action) {
      case 'snapshot': return snapshot();
      case 'inspect':
      case 'pick': return inspect(target(request));
      case 'node': return resolve(request.ref).element;
      case 'highlight': return bounds(target(request));
      case 'screenshot': return capture(request, nodes);
      case 'documentPoint': return { x: request.x + scrollX, y: request.y + scrollY };
      case 'hit': return verifyHit(request, nodes[0]);
      case 'focus':
        if (resolve(request.ref).element !== document.activeElement) throw new Error('Focus changed.');
        return true;
      case 'markers': {
        const markers = Array.from(annotations.values(), note => {
          const { id, ref, stale, target } = summary(note);
          return { id, ref, stale, rect: stale ? undefined : target.rect };
        });
        if (request.ref && !annotations.has(request.ref)) {
          const { ref, stale, target } = summary({ ref: request.ref, target: {} });
          markers.push({ ref, stale, rect: stale ? undefined : target.rect });
        }
        return markers;
      }
      case 'annotations': return Array.from(annotations.values(), summary);
      case 'annotate': {
        const item = resolve(request.ref);
        const note = noteFor(item, request);
        if (id !== undefined && note.id !== id) throw new Error('Unknown annotation.');
        note.text = text;
        note.status = 'open';
        annotations.set(note.ref, note);
        return summary(note);
      }
      case 'resolve':
      case 'delete': {
        const note = Array.from(annotations.values()).find(entry => entry.id === id);
        if (!note) throw new Error('Unknown annotation.');
        if (action === 'delete') {
          remove(note);
          return true;
        }
        note.status = request.status || 'resolved';
        return summary(note);
      }
      case 'clear':
        for (const note of annotations.values()) remove(note);
        reverted.length = 0;
        return true;
      case 'style': return changeStyle(resolve(request.ref), request);
      case 'undo': return history(true);
      case 'redo': return history(false);
      default: return interact(request);
    }
  };
}

// Framework expandos belong to the page world. Read data descriptors only,
// with Chromium's side-effect check enabled, then validate the hints in Node.
function frameworkHints() {
  function read(object, key) {
    return object && Object.getOwnPropertyDescriptor(object, key)?.value;
  }
  const components = [];
  let source;
  let framework;
  for (let element = this, level = 0; element && level < 10; element = element.parentElement, level++) {
    const vue3 = read(element, '__vueParentComponent');
    const vue2 = read(element, '__vue__');
    if (vue3 || vue2) {
      framework = vue3 ? 'Vue 3' : 'Vue 2';
      for (let instance = vue3 || vue2, index = 0; instance && index < 16; index++) {
        const type = read(instance, vue3 ? 'type' : '$options');
        const name = read(type, 'name') || read(type, '__name') || read(type, '_componentTag');
        if (typeof name === 'string') components.push(name.slice(0, 96));
        const file = read(type, '__file');
        if (!source && typeof file === 'string') source = { file: file.slice(0, 512) };
        instance = read(instance, vue3 ? 'parent' : '$parent');
      }
      break;
    }
    const key = Object.getOwnPropertyNames(element).find(name => name.startsWith('__reactFiber$') || name.startsWith('__reactInternalInstance$'));
    if (key) {
      framework = 'React';
      for (let fiber = read(element, key), index = 0; fiber && index < 32; index++) {
        const type = read(fiber, 'type');
        const name = read(type, 'displayName') || read(type, 'name');
        if (typeof name === 'string') components.push(name.slice(0, 96));
        const location = read(fiber, '_debugSource');
        const file = read(location, 'fileName');
        if (!source && typeof file === 'string') {
          const line = read(location, 'lineNumber');
          const column = read(location, 'columnNumber');
          source = {
            file: file.slice(0, 512),
            line: typeof line === 'number' ? line : undefined,
            column: typeof column === 'number' ? column : undefined,
          };
        }
        fiber = read(fiber, 'return');
      }
      break;
    }
  }
  return { framework, components, source };
}

function locationHint(input) {
  if (typeof input === 'string') {
    const match = /^(.+?):(\d+)(?::(\d+))?$/.exec(input);
    input = match ? { file: match[1], line: Number(match[2]), column: Number(match[3]) } : { file: input };
  }
  if (typeof input?.file !== 'string') return;
  const file = input.file.replaceAll('\\', '/').replace(/^webpack:\/\/\//, '').replace(/^file:\/\/\//, '/')
    .replace(/^\/@fs\//, '/').replace(/^\.\//, '');
  if (file.length > 500 || /[\x00-\x1f?#@]|^\/\/|(?:^|\/)\.\.(?:\/|$)/.test(file) ||
      file.replace(/^[A-Za-z]:\//, '').includes(':') || !/\.(?:[cm]?[jt]sx?|vue|svelte|html?|css|scss|less)$/i.test(file)) return;
  const source = { file };
  for (const key of ['line', 'column']) {
    if (Number.isSafeInteger(input[key]) && input[key] > 0 && input[key] <= 10000000) source[key] = input[key];
  }
  return source;
}

function editable(node) {
  return /^(textbox|searchbox|combobox|spinbutton)$/i.test(node.role?.value) ||
    node.properties?.some(property => property.name === 'editable' && property.value?.value);
}

async function metadata(send, nodeId, sourceHint, text) {
  const result = {};
  const hint = locationHint(sourceHint);
  if (hint) result.source = hint;
  const { node } = await send('DOM.describeNode', { objectId: nodeId, depth: 0 });
  const { backendNodeId } = node;
  const { nodes } = await send('Accessibility.getPartialAXTree', { backendNodeId, fetchRelatives: false });
  const accessible = nodes.find(entry => !entry.ignored);
  if (accessible) {
    const synthesized = accessible.name?.sources?.some(source => !source.superseded && source.type === 'contents');
    const name = editable(accessible) ? '' : synthesized ? text : redact(accessible.name?.value, 160);
    result.accessibility = { role: redact(accessible.role?.value, 48), name };
  }
  const { object } = await send('DOM.resolveNode', { backendNodeId, objectGroup: 'luma-target' });
  const { result: hints } = await send('Runtime.callFunctionOn', {
    objectId: object.objectId, functionDeclaration: frameworkHints.toString(),
    returnByValue: true, throwOnSideEffect: true, silent: true,
  });
  const { framework, components, source } = hints?.value || {};
  if (['React', 'Vue 2', 'Vue 3'].includes(framework) && Array.isArray(components)) {
    result.framework = framework;
    result.components = components.slice(0, 12).map(name => redact(name, 96)).filter(Boolean);
    if (!hint) result.source = locationHint(source);
  }
  return result;
}

// Asking for the full AX tree may materialize thousands of nodes on a list
// page. Expand a bounded prefix and never forward AX values or raw properties.
async function accessibility(send) {
  await send('Accessibility.enable');
  try {
    const { node } = await send('Accessibility.getRootAXNode');
    const queue = [{ node, parent: null }];
    const seen = new Set([node.nodeId]);
    const tree = [];
    const privateNames = new Set();
    let expanded = 0;
    let truncated = false;
    for (const { node, parent } of queue) {
      const index = tree.length;
      if (editable(node)) privateNames.add(node.ignored ? parent : index);
      if (!node.ignored) {
        const role = redact(node.role?.value, 48);
        const name = editable(node) ? '' : redact(node.name?.value, 96);
        tree.push({ role, name, parent });
      }
      if (!node.childIds?.length || editable(node) || node.role?.value === 'StaticText') continue;
      if (expanded++ >= 12 || queue.length >= 80 || node.childIds.length > 250) {
        truncated = true;
        privateNames.add(node.ignored ? parent : index);
        continue;
      }
      const { nodes } = await send('Accessibility.getChildAXNodes', { id: node.nodeId });
      for (const child of nodes) {
        if (seen.has(child.nodeId) || !node.childIds.includes(child.nodeId)) continue;
        seen.add(child.nodeId);
        if (queue.length >= 80) {
          truncated = true;
          privateNames.add(node.ignored ? parent : index);
          break;
        }
        queue.push({ node: child, parent: node.ignored ? parent : index });
      }
    }
    // A container's computed AX name may include editable descendants.
    for (let index = tree.length - 1; index >= 0; index--) {
      if (!privateNames.has(index)) continue;
      tree[index].name = '';
      privateNames.add(tree[index].parent);
    }
    return { tree, truncated };
  } finally {
    await send('Accessibility.disable');
  }
}

function diagnostics(contents) {
  const messages = [];
  const requests = new Map();
  contents.on('console-message', ({ message, level, lineNumber, sourceId, frame }) => {
    if (!frame || frame !== contents.mainFrame) return;
    messages.push({ level, message: redact(message, 300), url: safeUrl(sourceId), line: lineNumber });
    if (messages.length > 48) messages.shift();
  });
  contents.debugger.on('message', (_, method, params) => {
    const { requestId, request, response } = params;
    if (method === 'Network.requestWillBeSent') {
      const url = safeUrl(request.url);
      if (!url) return;
      requests.set(requestId, { method: request.method.slice(0, 16), url });
      if (requests.size > 64) requests.delete(requests.keys().next().value);
    } else if (requests.has(requestId)) {
      const entry = requests.get(requestId);
      if (method === 'Network.responseReceived') entry.status = response.status;
      if (method === 'Network.loadingFailed') entry.error = redact(params.errorText, 96);
    }
  });
  return {
    clear() { messages.length = 0; requests.clear(); },
    read() { return { console: messages.slice(), network: Array.from(requests.values()) }; },
  };
}

const keys = {
  Enter: 13, Escape: 27, Tab: 9, Backspace: 8, Delete: 46, ArrowLeft: 37, ArrowUp: 38,
  ArrowRight: 39, ArrowDown: 40, Home: 36, End: 35, PageUp: 33, PageDown: 34, Space: 32,
};

async function input(request, dispatch, send, checkHit) {
  const { action, text, key, to, value } = request;
  if (action === 'type' && (typeof text !== 'string' || text.length > 4096)) throw new Error('Invalid text.');
  if (action === 'select' && (typeof value !== 'string' || value.length > 512)) throw new Error('Invalid option.');
  if (action === 'key' && !Object.hasOwn(keys, key)) throw new Error('Unsupported key.');
  const point = await dispatch(request);
  if (action === 'scroll' || action === 'select') return point;
  if (action === 'type' || action === 'key') await dispatch({ action: 'focus', ref: point.ref });
  if (action === 'type' && text) {
    await send('Input.insertText', { text });
  } else if (action === 'key' || action === 'type') {
    const code = action === 'type' ? 'Backspace' : key;
    const event = { key: code === 'Space' ? ' ' : code, code, windowsVirtualKeyCode: keys[code] };
    await send('Input.dispatchKeyEvent', { ...event, type: 'keyDown', text: code === 'Enter' ? '\r' : code === 'Space' ? ' ' : '' });
    await send('Input.dispatchKeyEvent', { ...event, type: 'keyUp' });
  } else {
    const end = action === 'drag' ? await dispatch({ action: 'hover', ref: to }) : point;
    const mouse = (type, { x, y }, buttons) => send('Input.dispatchMouseEvent', {
      type, x, y, buttons, button: type === 'mouseMoved' && !buttons ? 'none' : 'left',
      clickCount: type === 'mouseMoved' ? 0 : 1,
    });
    await checkHit(point);
    if (action === 'drag') await checkHit(end);
    await mouse('mouseMoved', point, 0);
    if (action !== 'hover') {
      await checkHit(point);
      if (action === 'drag') await checkHit(end);
      await mouse('mousePressed', point, 1);
      try {
        if (action === 'drag') {
          for (let step = 1; step <= 10; step++) {
            await mouse('mouseMoved', {
              x: point.x + (end.x - point.x) * step / 10,
              y: point.y + (end.y - point.y) * step / 10,
            }, 1);
          }
        }
        await checkHit(end);
      } catch (error) {
        await mouse('mouseReleased', { x: -1, y: -1 }, 0);
        throw error;
      }
      await mouse('mouseReleased', end, 0);
    }
  }
  return true;
}

// Only the user's own words and proposed values can survive an explicit
// reload. Never restore DOM data, screenshots or a live capability.
function feedbackCache(contents, invalidate) {
  const cookies = contents.session?.cookies;
  const saved = new Map();
  const archived = new Map();
  const fingerprint = url => createHash('sha256').update(url).digest('hex');
  let address;
  let reload;
  function reset() {
    saved.clear();
    archived.clear();
    address = reload = undefined;
    cookies?.off('changed', sessionChanged);
  }
  function sessionChanged() {
    reset();
    invalidate();
  }
  contents.on('did-start-navigation', details => {
    if (details.isMainFrame && (!reload || reload !== fingerprint(details.url))) reset();
  });
  contents.on('will-redirect', reset);
  contents.on('render-process-gone', reset);
  contents.once('destroyed', reset);
  contents.on('did-navigate', () => {
    if (!reload || reload !== fingerprint(contents.getURL())) return reset();
    reload = undefined;
    for (const [id, note] of saved) archived.set(id, note);
    saved.clear();
  });
  return {
    beforeReload() {
      if (address && address === fingerprint(contents.getURL())) reload = address;
    },
    async handle(request, perform) {
      const { action, id } = request;
      const previous = archived.get(id);
      if (previous && action === 'delete') return archived.delete(id);
      if (previous && action === 'resolve') {
        if (request.status !== undefined && !['open', 'resolved'].includes(request.status)) throw new Error('Invalid status.');
        previous.status = request.status || 'resolved';
        return previous;
      }
      const result = await perform();
      if (action === 'annotations') return [...archived.values(), ...result];
      if (action === 'clear') reset();
      if (action === 'delete') saved.delete(id);
      if (['annotate', 'style', 'undo', 'redo', 'resolve'].includes(action)) {
        if (!address) {
          address = fingerprint(contents.getURL());
          cookies.once('changed', sessionChanged);
        }
        const { id, ref, text, status, changes } = result;
        if (!text && !changes.length) saved.delete(id);
        else saved.set(id, {
          id, ref, text, status, stale: true, target: {},
          changes: changes.map(({ property, after }) => ({ property, after })),
        });
        while (archived.size && saved.size + archived.size > 32) archived.delete(archived.keys().next().value);
      }
      return result;
    },
  };
}

module.exports = function createInspector(contents) {
  const client = contents.debugger;
  const logs = diagnostics(contents);
  let annotationNumber = 0;
  let handle;
  let context;
  let documentId = randomUUID();
  const feedback = feedbackCache(contents, () => {
    documentId = randomUUID();
    handle = undefined;
    logs.clear();
  });
  let network;
  let protectedInput;
  let device;
  function applyDevice() {
    if (!device) return;
    const { width, height, deviceScaleFactor } = device;
    // The offscreen mobile screen mode uses a 980px layout even with a viewport
    // meta tag. Set the responsive layout size and touch features separately.
    contents.enableDeviceEmulation({
      screenPosition: 'desktop', deviceScaleFactor,
      screenSize: { width, height }, viewSize: { width, height }, viewPosition: { x: 0, y: 0 }, scale: 1,
    });
  }
  function attach() {
    if (!client.isAttached()) client.attach('1.3');
    if (!protectedInput) {
      // Chromium accepts the interception command without enabling Page, but
      // does not actually cancel input.click() in that state.
      protectedInput = Promise.all([
        client.sendCommand('Page.enable'),
        client.sendCommand('Page.setInterceptFileChooserDialog', { enabled: true, cancel: true }),
      ]).then(() => true, () => false);
    }
    if (!network) {
      network = client.sendCommand('Network.enable', { maxPostDataSize: 0, maxTotalBufferSize: 0, maxResourceBufferSize: 0 })
        .then(() => true, () => false);
    }
  }
  client.on('detach', () => {
    handle = network = protectedInput = undefined;
    setImmediate(() => {
      if (contents.isDestroyed() || client.isAttached()) return;
      try {
        attach();
      } catch {
        console.warn('Inspector unavailable after debugger detach.');
      }
    });
  });
  contents.on('did-start-navigation', details => {
    if (details.isMainFrame && !details.isSameDocument) logs.clear();
  });
  contents.on('did-navigate', () => {
    handle = undefined;
    documentId = randomUUID();
    applyDevice();
  });
  contents.on('render-process-gone', () => {
    handle = undefined;
    documentId = randomUUID();
    logs.clear();
  });
  attach();

  async function run(request, authorized = () => true) {
    const { action, ref, selector, width, height, mobile, deviceScaleFactor = 1 } = request;
    const start = documentId;
    function check() {
      if (!authorized() || contents.isDestroyed() || documentId !== start) throw new Error('Page or authorization changed.');
    }
    check();
    attach();
    if (!await protectedInput) throw new Error('File chooser protection unavailable.');
    check();
    async function send(method, parameters = {}) {
      check();
      return client.sendCommand(method, parameters);
    }
    async function ensureWorld() {
      if (!handle) {
        const { frameTree } = await send('Page.getFrameTree');
        const { executionContextId } = await send('Page.createIsolatedWorld', {
          frameId: frameTree.frame.id, worldName: 'Luma Inspector',
        });
        const expression = '(() => {const redact = ' + redact + '; const safeUrl = ' + safeUrl +
          '; return globalThis[Symbol.for("' + start + '")] ??= (' + inspectDocument +
          ')(redact, safeUrl, "' + randomUUID() + '")})()';
        const created = await send('Runtime.evaluate', { expression, contextId: executionContextId, silent: true });
        check();
        if (created.result?.type !== 'function') throw new Error('Inspector unavailable.');
        handle = created.result.objectId;
        context = executionContextId;
      }
    }
    async function dispatch(parameters, byValue = true, nodes = []) {
      await ensureWorld();
      const { result, exceptionDetails } = await send('Runtime.callFunctionOn', {
        objectId: handle, functionDeclaration: 'function(request, ...nodes) { return this(request, nodes); }',
        arguments: [{ value: parameters }, ...nodes], returnByValue: byValue, silent: true,
        objectGroup: 'luma-target',
      });
      if (exceptionDetails) {
        const message = exceptionDetails.exception?.description?.split('\n')[0] || '';
        throw new Error(/^Error: [A-Za-z .]+$/.test(message) ? message.slice(7) : 'Page operation failed.');
      }
      return byValue ? result.value : result.objectId;
    }
    async function withNodes(parameters, identifiers) {
      await ensureWorld();
      try {
        const nodes = await Promise.all(identifiers.map(async identifier => {
          const { object } = await send('DOM.resolveNode', {
            ...identifier, executionContextId: context, objectGroup: 'luma-target',
          });
          if (!object?.objectId) throw new Error('Unable to validate page context.');
          return { objectId: object.objectId };
        }));
        return await dispatch(parameters, true, nodes);
      } finally {
        await send('Runtime.releaseObjectGroup', { objectGroup: 'luma-target' });
      }
    }
    async function checkHit(point) {
      // Chromium's DOM hit test takes document coordinates. Input.dispatchMouseEvent
      // and elementFromPoint use the viewport, even after scrollIntoView.
      const location = await dispatch({ action: 'documentPoint', x: point.x, y: point.y });
      const { backendNodeId } = await send('DOM.getNodeForLocation', {
        x: Math.floor(location.x), y: Math.floor(location.y), includeUserAgentShadowDOM: false,
      });
      await withNodes({ action: 'hit', ...point }, [{ backendNodeId }]);
    }
    async function captureClip() {
      // Chromium searches user-created closed shadow trees too. Resolve the
      // controls in the private world so their values never leave the renderer.
      await send('DOM.getDocument', { depth: 0 });
      const { searchId, resultCount } = await send('DOM.performSearch', {
        query: 'input,textarea,[contenteditable],iframe,frame,object,embed',
      });
      try {
        if (resultCount > 256) throw new Error('Too many fields to validate capture.');
        if (!resultCount) return await dispatch(request);
        const { nodeIds } = await send('DOM.getSearchResults', { searchId, fromIndex: 0, toIndex: resultCount });
        if (nodeIds.length !== resultCount) throw new Error('Capture context changed.');
        return await withNodes(request, nodeIds.map(nodeId => ({ nodeId })));
      } finally {
        await send('DOM.discardSearchResults', { searchId });
      }
    }
    async function inspect(parameters) {
      const { sourceHint, ...item } = await dispatch(parameters);
      if (item.tag === 'region') return item;
      try {
        const object = await dispatch({ action: 'node', ref: item.ref }, false);
        const hints = await metadata(send, object, sourceHint, item.text);
        return { ...item, ...hints };
      } finally {
        await send('Runtime.releaseObjectGroup', { objectGroup: 'luma-target' });
      }
    }

    switch (action) {
      case 'snapshot': {
        const snapshot = await dispatch(request);
        snapshot.accessibility = await accessibility(send);
        while (snapshot.elements.length && Buffer.byteLength(JSON.stringify(snapshot)) > 60 * 1024) {
          snapshot.elements.length = Math.floor(snapshot.elements.length * 0.8);
          snapshot.truncated = true;
        }
        return snapshot;
      }
      case 'markers':
      case 'annotations':
      case 'undo':
      case 'redo':
      case 'clear':
      case 'delete': return dispatch(request);
      case 'resolve':
        if (request.status !== undefined && !['open', 'resolved'].includes(request.status)) throw new Error('Invalid status.');
        return dispatch(request);
      case 'inspect':
      case 'pick': return inspect(request);
      case 'style':
      case 'annotate': {
        if (action === 'annotate' && (typeof request.text !== 'string' || !request.text.trim() || request.text.length > 2048)) {
          throw new Error('Invalid annotation.');
        }
        const { framework, components, source, accessibility } = await inspect({ action: 'inspect', ref });
        const note = await dispatch({ ...request, newId: String(annotationNumber + 1),
          metadata: { framework, components, source, accessibility } });
        annotationNumber = Math.max(annotationNumber, Number(note.id));
        return note;
      }
      case 'highlight':
        return ref || selector || request.x !== undefined ? dispatch(request) : null;
      case 'screenshot': {
        const clip = await captureClip();
        // Capturing a scaled CDP clip can temporarily resize the surface. For
        // the user's visible page copy the validated compositor frame instead.
        if (request.copyVisible && ref == null && !selector && request.width === undefined) {
          check();
          const image = await contents.capturePage();
          if (image.isEmpty()) throw new Error('Empty screenshot.');
          const factor = image.getScaleFactors().at(-1) || 1;
          const { width, height } = image.getSize(factor);
          const scaled = Math.max(width, height) > 2048
            ? image.resize(width > height ? { width: 2048 } : { height: 2048 })
            : image;
          const data = scaled.toPNG().toString('base64');
          if (data.length > 6 * 1024 * 1024) throw new Error('Capture too large. Choose a smaller region.');
          return { data };
        }
        const { data } = await send('Page.captureScreenshot', { format: 'png', clip, captureBeyondViewport: true });
        if (data.length > 6 * 1024 * 1024) throw new Error('Capture too large. Choose a smaller region.');
        return { data };
      }
      case 'diagnostics':
        if (!await network) throw new Error('Network instrumentation unavailable.');
        return logs.read();
      case 'performance': {
        await send('Performance.enable');
        try {
          const { metrics } = await send('Performance.getMetrics');
          const names = ['Nodes', 'Documents', 'LayoutCount', 'RecalcStyleCount', 'JSHeapUsedSize', 'JSHeapTotalSize',
            'LayoutDuration', 'ScriptDuration', 'TaskDuration', 'DomContentLoaded', 'NavigationStart', 'FirstMeaningfulPaint'];
          return Object.fromEntries(metrics.filter(metric => names.includes(metric.name)).map(({ name, value }) => [name, value]));
        } finally {
          await send('Performance.disable');
        }
      }
      case 'emulate': {
        if (width === undefined && height === undefined) {
          device = undefined;
          contents.disableDeviceEmulation();
        } else {
          if (![width, height].every(value => Number.isInteger(value) && value >= 100 && value <= 4096) ||
              !Number.isFinite(deviceScaleFactor) || deviceScaleFactor < 1 || deviceScaleFactor > 3) {
            throw new Error('Invalid emulation dimensions.');
          }
          device = { width, height, deviceScaleFactor };
          applyDevice();
        }
        const touch = Boolean(device && mobile);
        await send('Emulation.setTouchEmulationEnabled', { enabled: touch, maxTouchPoints: touch ? 5 : 1 });
        await send('Emulation.setEmulatedMedia', {
          features: device ? [{ name: 'pointer', value: touch ? 'coarse' : 'fine' }] : [],
        });
        return true;
      }
      case 'key':
      case 'scroll':
      case 'type':
      case 'select':
      case 'click':
      case 'hover':
      case 'drag': return input(request, dispatch, send, checkHit);
      default: throw new Error('Unknown inspector action.');
    }
  }
  // A DevTools object group must not be released while another caller is
  // resolving its DOM node. Collapse superseded hover messages while queued.
  let previous = Promise.resolve();
  let latestHighlight;
  function schedule(request, authorized) {
    if (request.action === 'highlight') latestHighlight = request;
    const start = documentId;
    const result = previous.then(() => {
      if (request.action === 'highlight' && request !== latestHighlight) return false;
      const perform = async () => {
        if (start !== documentId) throw new Error('Page changed.');
        const value = await run(request, authorized);
        if (start !== documentId) throw new Error('Page changed.');
        return value;
      };
      if (!authorized) return feedback.handle(request, perform);
      return request.action === 'screenshot' ? perform() : perform().then(sharedResult);
    });
    previous = result.then(() => {}, () => {});
    return result;
  }
  schedule.beforeReload = feedback.beforeReload;
  return schedule;
};
