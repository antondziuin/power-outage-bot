const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/schedule-template-core.js'), 'utf8');

function preview() {
  const paints = [];
  const window = { requestAnimationFrame(callback) { paints.push(callback); } };
  vm.runInNewContext(source, { window, TextEncoder });
  const node = (attributes = {}) => ({
    attributes: { ...attributes }, id: attributes.id || '', style: {}, srcdoc: '', handlers: new Map(), parentElement: null,
    addEventListener(name, handler) { this.handlers.set(name, handler); },
    removeEventListener(name, handler) { if (this.handlers.get(name) === handler) this.handlers.delete(name); },
    setAttribute(name, value) { this.attributes[name] = value; if (name === 'id') this.id = value; },
    getAttribute(name) { return this.attributes[name] ?? null; },
    removeAttribute(name) { delete this.attributes[name]; if (name === 'id') this.id = ''; },
    cloneNode() { const clone = node(this.attributes); clone.style = { ...this.style }; clone.srcdoc = this.srcdoc; return clone; },
    remove() { const parent = this.parentElement; if (parent) parent.children.splice(parent.children.indexOf(this), 1); this.parentElement = null; }
  });
  const canvas = { style: {}, children: [], append(frame) { frame.parentElement = this; this.children.push(frame); } };
  const original = node({ id: 'preview', sandbox: '', title: 'Preview' });
  original.srcdoc = 'A'; canvas.append(original);
  const core = window.ScheduleTemplateCore;
  const sizing = { width: 860, height: 900, availableWidth: 300 };
  const current = () => canvas.children.find(frame => frame.id === 'preview');
  core.updatePreview(original, 'A', sizing);
  return { core, canvas, original, sizing, current,
    paint() { const pending = paints.splice(0); pending.forEach(callback => callback()); },
    ready(frame) { frame.handlers.get('load')(); this.paint(); this.paint(); }
  };
}

test('A changed preview keeps the previous document visible until the replacement has loaded and can paint', () => {
  const page = preview(), previousHeight = page.canvas.style.height;
  page.core.updatePreview(page.current(), 'B', { ...page.sizing, height: 1500 });
  const next = page.canvas.children[1];
  assert.equal(page.current(), page.original);
  assert.equal(page.original.srcdoc, 'A');
  assert.equal(page.canvas.style.height, previousHeight);
  assert.equal(next.attributes.sandbox, '');
  assert.equal(next.attributes['aria-hidden'], 'true');
  assert.equal(next.style.visibility, 'hidden');
  next.handlers.get('load')(); page.paint();
  assert.equal(page.current(), page.original);
  page.paint();
  assert.equal(page.current(), next);
  assert.equal(next.srcdoc, 'B');
  assert.equal(next.style.visibility, '');
  assert.equal(next.attributes['aria-hidden'], undefined);
  assert.equal(page.canvas.children.length, 1);
  assert.equal(parseFloat(page.canvas.style.height), 1500 * 300 / 860);
});

test('Rapid edits discard superseded buffers and an old queued load cannot overwrite the newest preview', () => {
  const page = preview();
  page.core.updatePreview(page.current(), 'B', page.sizing);
  const stale = page.canvas.children[1], staleLoaded = stale.handlers.get('load');
  staleLoaded();
  page.core.updatePreview(page.current(), 'C', page.sizing);
  const newest = page.canvas.children[1];
  assert.equal(stale.parentElement, null);
  staleLoaded(); page.paint(); page.paint();
  assert.equal(page.current(), page.original);
  page.ready(newest);
  assert.equal(page.current().srcdoc, 'C');
  assert.equal(page.canvas.children.length, 1);
});

test('Resizing a pending preview keeps its document and applies the latest fit settings when ready', () => {
  const page = preview();
  page.core.updatePreview(page.current(), 'B', page.sizing);
  const next = page.canvas.children[1];
  page.core.updatePreview(page.current(), 'B', { ...page.sizing, availableWidth: 600 });
  assert.equal(page.canvas.children[1], next);
  assert.equal(page.canvas.children.length, 2);
  page.ready(next);
  assert.equal(parseFloat(page.canvas.style.width), 600);
  assert.equal(page.current().style.width, '860px');
});

test('Cancelling a pending edit preserves the last valid document even after its load callback was queued', () => {
  const page = preview();
  page.core.updatePreview(page.current(), 'B', page.sizing);
  const next = page.canvas.children[1];
  next.handlers.get('load')();
  page.core.cancelPreview(page.current()); page.paint(); page.paint();
  assert.equal(page.current(), page.original);
  assert.equal(page.current().srcdoc, 'A');
  assert.equal(page.canvas.children.length, 1);
});

test('Returning to the visible design cancels a pending change, and zoom or resize never navigates it', () => {
  const page = preview();
  page.core.updatePreview(page.current(), 'B', page.sizing);
  page.core.updatePreview(page.current(), 'A', { ...page.sizing, scale: 1 });
  assert.equal(page.current(), page.original);
  assert.equal(page.current().srcdoc, 'A');
  assert.equal(page.canvas.children.length, 1);
  assert.equal(parseFloat(page.canvas.style.width), 860);
});

test('Only an explicit editor request grants DOM inspection, while scripts remain disabled', () => {
  const page = preview();
  page.core.updatePreview(page.current(), 'B', { ...page.sizing, sameOrigin: true });
  const inspectable = page.canvas.children[1];
  assert.equal(inspectable.attributes.sandbox, 'allow-same-origin');
  assert.ok(!inspectable.attributes.sandbox.includes('allow-scripts'));
  page.ready(inspectable);
  // The same document must be reloaded into an opaque origin when inspection ends.
  page.core.updatePreview(page.current(), 'B', page.sizing);
  const opaque = page.canvas.children[1];
  assert.equal(opaque.attributes.sandbox, '');
  page.ready(opaque);
  assert.equal(page.current(), opaque);
});

test('A painted buffer invokes only the latest ready callback with the committed frame', () => {
  const page = preview(), callbacks = [];
  page.core.updatePreview(page.current(), 'B', { ...page.sizing, onReady: () => callbacks.push('stale') });
  const stale = page.canvas.children[1], staleLoaded = stale.handlers.get('load');
  staleLoaded();
  page.core.updatePreview(page.current(), 'C', { ...page.sizing, onReady: frame => callbacks.push(frame) });
  const current = page.canvas.children[1];
  page.paint(); page.paint();
  assert.deepEqual(callbacks, []);
  page.ready(current);
  assert.deepEqual(callbacks, [current]);
});

test('Resizing an unchanged inspectable document notifies the editor without navigating', () => {
  const page = preview();
  page.core.updatePreview(page.current(), 'A', { ...page.sizing, sameOrigin: true });
  const current = page.canvas.children[1]; page.ready(current);
  let ready;
  page.core.updatePreview(page.current(), 'A', { ...page.sizing, sameOrigin: true, availableWidth: 450, onReady: frame => { ready = frame; } });
  assert.equal(ready, current);
  assert.equal(page.canvas.children.length, 1);
  assert.equal(page.current().srcdoc, 'A');
});

test('Post preview fits the worker capture bounds without the viewport background or a clipped last column', () => {
  const page = preview();
  const sizing = { ...page.sizing, height: 2400, crop: 'native' };
  page.core.updatePreview(page.current(), 'table', sizing);
  const next = page.canvas.children[1];
  const rect = { left: 22, top: 22, width: 1200, height: 1400 };
  next.contentDocument = { body: {}, querySelector(selector) {
    assert.equal(selector, '.day-groups-container, .day-container');
    return { getBoundingClientRect: () => rect };
  } };
  page.ready(next);
  assert.equal(next.attributes.sandbox, 'allow-same-origin');
  assert.equal(next.attributes.scrolling, 'no');
  assert.equal(next.style.width, '1222px');
  assert.equal(next.style.left, '-5.5px');
  assert.equal(next.style.top, '-5.5px');
  assert.equal(page.canvas.style.width, '300px');
  assert.equal(page.canvas.style.height, '350px');
  page.core.updatePreview(page.current(), 'table', { ...sizing, availableWidth: 600 });
  assert.equal(page.canvas.style.height, '700px');
  assert.equal(page.canvas.children.length, 1);
});

test('Custom preview crops to the marked element or the body and keeps tall content at full zoom', () => {
  const page = preview();
  const sizing = { ...page.sizing, crop: 'custom', scale: 1 };
  page.core.updatePreview(page.current(), 'card', sizing);
  const next = page.canvas.children[1];
  const element = (width, height) => ({ getBoundingClientRect: () => ({ left: 0, top: 0, width, height }) });
  let target = element(750, 380);
  next.contentDocument = { body: element(860, 3100), querySelector(selector) {
    assert.equal(selector, '[data-schedule-container]');
    return target;
  } };
  page.ready(next);
  assert.equal(page.canvas.style.width, '750px');
  assert.equal(page.canvas.style.height, '380px');
  target = null;
  page.core.updatePreview(page.current(), 'card', sizing);
  assert.equal(next.style.height, '3100px');
  assert.equal(page.canvas.style.height, '3100px');
  next.contentDocument = null;
  page.core.updatePreview(page.current(), 'card', sizing);
  assert.equal(page.canvas.style.height, '900px');
});

test('A saved numeric template uses one column per published group and keeps each hour intact', () => {
  for (const count of [6, 18]) {
    const page = preview();
    const keys = Array.from({ length: count }, (_, i) => 'GPV' + (i + 1) + '.1');
    page.core.updatePreview(page.current(), 'numeric', { ...page.sizing, crop: 'native', nativeGroupKeys: keys });
    const next = page.canvas.children[1];
    const makeRow = hour => ({
      cells: Array.from({ length: 12 }, () => ({ hour, cloneNode() { return { hour }; } })),
      querySelector(selector) { return selector === 'th[scope="col"]' ? this.cells[0] : null; },
      replaceChildren(...cells) { this.cells = cells; }
    });
    const header = makeRow();
    const body = { parentElement: { tHead: { rows: [header] } },
      rows: Array.from({ length: 24 }, (_, hour) => makeRow(hour)) };
    next.contentDocument = { body, querySelector(selector) {
      if (selector.endsWith('tbody')) return body;
      return { getBoundingClientRect: () => ({ left: 0, top: 0, width: header.cells.length * 100, height: 1200 }) };
    } };
    page.ready(next);
    assert.deepEqual(header.cells.map(cell => cell.textContent), keys.map(key => key.slice(3)));
    assert.equal(body.rows.length, 24);
    body.rows.forEach((row, hour) => {
      assert.equal(row.cells.length, count);
      assert.ok(row.cells.every(cell => cell.hour === hour));
    });
    assert.equal(parseFloat(page.canvas.style.height), 1200 * 300 / (count * 100));
  }
});

test('Native regional preview uses the region groups before calculating its capture height', () => {
  const page = preview();
  const keys = Array.from({ length: 60 }, (_, i) => 'GPV' + (i + 1) + '.1');
  page.core.updatePreview(page.current(), 'region', { ...page.sizing, crop: 'native', nativeGroupKeys: [...keys, 'bad'] });
  const next = page.canvas.children[1];
  const makeRow = () => ({ label: {}, querySelector() { return this.label; }, cloneNode: makeRow });
  const body = { rows: [makeRow()], replaceChildren(...rows) { this.rows = rows; } };
  next.contentDocument = { body, querySelector(selector) {
    if (selector.endsWith('tbody')) return body;
    return { getBoundingClientRect: () => ({ left: 0, top: 0, width: 600, height: body.rows.length * 40 }) };
  } };
  page.ready(next);
  assert.equal(body.rows.length, 60);
  assert.equal(body.rows[59].label.textContent, 'Група 60.1');
  assert.equal(page.canvas.style.height, '1200px');
});
