const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/template-field-tags.js'), 'utf8');

function help() {
  const listeners = () => ({
    handlers: new Map(),
    addEventListener(name, callback) { const handlers = this.handlers.get(name) || []; handlers.push(callback); this.handlers.set(name, handlers); },
    removeEventListener(name, callback) { this.handlers.set(name, (this.handlers.get(name) || []).filter(value => value !== callback)); },
    dispatchEvent(event) { event.target = this; for (const callback of this.handlers.get(event.type) || []) callback(event); return true; }
  });
  class Event { constructor(type, options) { this.type = type; this.bubbles = Boolean(options?.bubbles); } }
  const document = { defaultView: { Event }, activeElement: null };
  const field = (id, maxLength) => ({ id, value: '', maxLength, selectionStart: 0, selectionEnd: 0, disabled: false, readOnly: false, ...listeners(),
    focus() { if (document.activeElement && document.activeElement !== this) document.activeElement.dispatchEvent(new Event('blur')); document.activeElement = this; this.dispatchEvent(new Event('focus')); },
    select(start, end = start) { this.selectionStart = start; this.selectionEnd = end; this.dispatchEvent(new Event('select')); },
    setRangeText(value, start, end) { this.value = this.value.slice(0, start) + value + this.value.slice(end); this.selectionStart = this.selectionEnd = start + value.length; }
  });
  const heading = field('heading', 120), footer = field('footer', 200), target = {}, status = {};
  const root = { buttons: [], markup: '',
    set innerHTML(html) { this.markup = html; this.buttons = [...html.matchAll(/data-template-token="([^"]+)"/g)].map(match => ({ ...listeners(), token: match[1], disabled: false, getAttribute() { return this.token; } })); },
    querySelectorAll() { return this.buttons; },
    querySelector(selector) { return selector === '.template-tags-target' ? target : status; },
    replaceChildren() { this.buttons = []; this.markup = ''; }
  };
  document.getElementById = id => ({ help: root, heading, footer })[id];
  const window = { document, Event };
  vm.runInNewContext(source, { window });
  const api = window.TemplateFieldTags.create({ document, rootId: 'help', fields: ['heading', 'footer'] });
  const click = token => root.buttons.find(button => button.token === token).dispatchEvent(new Event('click'));
  return { api, window, heading, footer, root, target, status, document, click, Event };
}

test('Placeholder help lists all six text tags without inserting content or moving focus until requested', () => {
  const page = help();
  assert.deepEqual(page.root.buttons.map(button => button.token), ['{{date}}', '{{weekday}}', '{{region}}', '{{group}}', '{{address}}', '{{updatedAt}}']);
  assert.doesNotMatch(page.root.markup, /\{\{schedule\}\}/);
  assert.equal(page.heading.value, '');
  assert.equal(page.document.activeElement, null);
  assert.match(page.target.textContent, /заголовок/);
  page.heading.value = 'Графік: ';
  page.click('{{date}}');
  assert.equal(page.heading.value, 'Графік: {{date}}');
  assert.equal(page.document.activeElement, page.heading);
});

test('A tag replaces the selection in the last focused text field and emits a bubbling input event for editor history', () => {
  const page = help(), events = [];
  page.heading.value = 'Unchanged';
  page.footer.value = 'Дата: старе значення.';
  page.footer.focus(); page.footer.select(6, page.footer.value.length - 1);
  page.footer.addEventListener('input', event => events.push(event));
  assert.match(page.target.textContent, /підпис/);
  page.click('{{date}}');
  assert.equal(page.footer.value, 'Дата: {{date}}.');
  assert.equal(page.heading.value, 'Unchanged');
  assert.equal(page.footer.selectionStart, 14);
  assert.equal(page.footer.selectionEnd, 14);
  assert.equal(events.length, 1);
  assert.equal(events[0].bubbles, true);
  page.click('{{updatedAt}}');
  assert.equal(page.footer.value, 'Дата: {{date}}{{updatedAt}}.');
});

test('A placeholder is never truncated by maxlength and replacing a selection can free the required space', () => {
  const page = help();
  page.heading.value = 'x'.repeat(118); page.heading.focus(); page.heading.select(118);
  let events = 0;
  page.heading.addEventListener('input', () => events++);
  page.click('{{group}}');
  assert.equal(page.heading.value.length, 118);
  assert.equal(events, 0);
  assert.match(page.status.textContent, /бракує місця/);
  page.heading.select(108, 118); page.click('{{group}}');
  assert.equal(page.heading.value, 'x'.repeat(108) + '{{group}}');
  assert.equal(events, 1);
  assert.equal(page.status.textContent, '');
});

test('Busy or read-only fields cannot be modified and refreshed content does not reuse an obsolete selection', () => {
  const page = help();
  page.heading.value = 'Old heading'; page.heading.focus(); page.heading.select(1, 3);
  page.heading.value = 'New title';
  page.click('{{region}}');
  assert.equal(page.heading.value, 'New title{{region}}');
  page.heading.disabled = true; page.footer.readOnly = true; page.api.refresh();
  assert.ok(page.root.buttons.every(button => button.disabled));
  page.click('{{date}}');
  assert.equal(page.heading.value, 'New title{{region}}');
  assert.equal(page.footer.value, '');
  page.footer.readOnly = false; page.api.refresh(); page.click('{{date}}');
  assert.equal(page.footer.value, '{{date}}');
});

test('Destroy removes field listeners and supports remounting without duplicate insertions', () => {
  const page = help();
  page.api.destroy();
  assert.equal(page.root.markup, '');
  assert.ok([...page.heading.handlers.values()].every(values => values.length === 0));
  page.window.TemplateFieldTags.create({ document: page.document, rootId: 'help', fields: ['heading', 'footer'] });
  page.click('{{weekday}}');
  assert.equal(page.heading.value, '{{weekday}}');
});
