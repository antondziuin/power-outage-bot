const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/template-wizard.js'), 'utf8');
const settle = () => new Promise(resolve => setImmediate(resolve));

function guide(overrides = {}) {
  const elements = new Map(), calls = [];
  const element = name => {
    if (!elements.has(name)) elements.set(name, { value: '', hidden: false, disabled: false, textContent: '', attributes: {}, handlers: {},
      addEventListener(event, handler) { this.handlers[event] = handler; },
      setAttribute(key, value) { this.attributes[key] = value; }, classList: { toggle() {} } });
    return elements.get(name);
  };
  const document = { getElementById: element }, window = { document,
    TemplateFieldTags: overrides.tagsFactory ? { create: overrides.tagsFactory } : undefined };
  vm.runInNewContext(source, { window });
  const state = { scope: 'address', valid: true, size: 15, heading: 'My title', footer: 'My note',
    colors: { Text: '#111111', Panel: '#ffffff', On: '#ffffff', Off: '#111111', Maybe: '#e8bd65' } };
  const api = window.ScheduleTemplateWizard.create({ document, prefix: 'guide', getState: () => state,
    onPreset: (id, scope) => calls.push(['preset', id, scope]),
    onPalette: values => calls.push(['palette', values]),
    onText: values => { calls.push(['text', values]); state.heading = values.Heading; state.footer = values.Footer; state.size = values.Size; },
    onFinish: () => calls.push(['finish']), ...overrides });
  return { api, state, calls, module: window.ScheduleTemplateWizard, element: name => element('guide' + name),
    click: async name => { element('guide' + name).handlers.click(); await settle(); } };
}

test('Recommendations never replace a draft implicitly and always retain the subscription scope', async () => {
  const page = guide();
  page.element('Goal').value = 'timeline'; page.element('Goal').handlers.change();
  assert.doesNotMatch(page.element('').innerHTML, /id="guideScope/);
  page.element('Scope').value = 'region';
  assert.equal(page.calls.length, 0);
  await page.click('UseBase');
  assert.deepEqual(page.calls[0], ['preset', 'timeline', 'address']);
  assert.equal(page.api.snapshot().step, 1);
});

test('A regional wizard only suggests bases offered by the current subscription catalog', async () => {
  const available = new Set(['standard', 'compact']);
  const page = guide({ hasPreset: id => available.has(id) });
  const goal = page.element('Goal');
  goal.options = ['simple', 'dense', 'overview'].map(value => ({ value }));
  page.api.refresh();
  assert.equal(goal.options[0].hidden, true);
  assert.equal(goal.options[0].disabled, true);
  assert.equal(goal.value, 'dense');
  assert.match(page.element('Recommendation').textContent, /Компактний/);
  await page.click('UseBase');
  assert.equal(page.calls[0][1], 'compact');

  available.clear();
  page.api.refresh();
  assert.equal(page.element('UseBase').disabled, true);
  assert.equal(goal.disabled, true);
  assert.equal(page.element('Next').disabled, false);
  await page.click('UseBase');
  assert.equal(page.calls.length, 1);

  available.add('minimal');
  page.api.refresh();
  assert.equal(goal.disabled, false);
  assert.equal(goal.options[0].hidden, false);
  assert.equal(goal.value, 'simple');
  assert.equal(page.element('UseBase').disabled, false);
});

test('An inline guide keeps the subscription scope and sends a palette as one batch without changing text', async () => {
  const page = guide({ fixedScope: true });
  page.state.scope = 'region'; page.api.refresh();
  page.element('Scope').value = 'address';
  await page.click('UseBase');
  assert.equal(page.calls[0][2], 'region');
  await page.click('PaletteDark');
  const change = page.calls[1];
  assert.equal(change[0], 'palette');
  assert.equal(change[1].Panel, '#19263b');
  assert.equal(Object.hasOwn(change[1], 'Heading'), false);
  assert.equal(page.state.heading, 'My title');
});

test('Typing applies heading, footer and a valid size at once while the fields stay enabled', async () => {
  const page = guide(); page.api.open(2);
  assert.doesNotMatch(page.element('').innerHTML, /ApplyText|Застосувати текст/);
  page.element('Heading').value = 'A new title'; page.element('Heading').handlers.input();
  assert.equal(page.calls.length, 1);
  // Only the edited field: the design's own time size and footer are not rewritten by typing a heading.
  assert.deepEqual(JSON.parse(JSON.stringify(page.calls[0][1])), { Heading: 'A new title' });
  assert.equal(page.element('Heading').disabled, false);
  assert.equal(page.api.snapshot().pending, false);
  assert.equal(page.element('Status').textContent, '');
  page.element('Footer').value = 'Оновлено {{updatedAt}}'; page.element('Footer').handlers.input();
  assert.equal(page.calls[1][1].Footer, 'Оновлено {{updatedAt}}');
  await page.click('Next');
  assert.equal(page.api.snapshot().step, 3);
  assert.equal(page.calls.length, 2, 'Navigation must not repeat a change that is already applied.');
});

test('An invalid size is reported without blocking the text, and cannot be skipped by navigation', async () => {
  const page = guide(); page.api.open(2);
  page.element('Heading').value = 'Title'; page.element('Size').value = '7'; page.element('Size').handlers.input();
  assert.equal(page.calls.length, 1);
  assert.equal(page.calls[0][1].Heading, 'Title');
  assert.equal(Object.hasOwn(page.calls[0][1], 'Size'), false);
  assert.match(page.element('Status').textContent, /12 до 36/);
  page.api.refresh();
  assert.equal(page.element('Size').value, '7', 'A refresh must not overwrite the value being corrected.');
  page.element('Size').focus = () => { page.element('Size').focused = true; };
  assert.equal(page.api.validate(), false);
  assert.equal(page.element('Size').focused, true);
  await page.click('Next');
  assert.equal(page.api.snapshot().step, 2);
  assert.match(page.element('Status').textContent, /12 до 36/);
  page.element('Size').value = '18'; page.element('Size').handlers.input();
  assert.equal(page.calls.at(-1)[1].Size, '18');
  assert.equal(page.api.validate(), true);
  assert.equal(page.element('Status').textContent, '');
  await page.click('Next');
  assert.equal(page.api.snapshot().step, 3);
});

test('Correcting an invalid size cannot redo a title undone outside the wizard', () => {
  const page = guide();
  page.api.open(2);
  page.element('Heading').value = 'Змінений заголовок';
  page.element('Heading').handlers.input();
  page.element('Size').value = '5';
  page.element('Size').handlers.input();
  page.state.heading = 'Заголовок після скасування';
  page.state.footer = 'Новий підпис';
  page.api.refresh();
  assert.equal(page.element('Size').value, '5');
  assert.equal(page.element('Heading').value, page.state.heading);
  assert.equal(page.element('Footer').value, page.state.footer);
  page.element('Size').value = '18';
  page.element('Size').handlers.input();
  assert.deepEqual({ ...page.calls.at(-1)[1] }, { Size: '18' });
});

test('Text the editor rejects stays in the field with the reason shown', async () => {
  const page = guide({ onText: () => false }); page.api.open(2);
  page.element('Heading').value = '{{grou}}'; page.element('Heading').handlers.input();
  assert.match(page.element('Status').textContent, /не застосовано/);
  page.api.refresh();
  assert.equal(page.element('Heading').value, '{{grou}}');
  const failing = guide({ onText: () => { throw new Error('Невідома позначка шаблону: {{grou}}.'); } }); failing.api.open(2);
  failing.element('Heading').value = '{{grou}}'; failing.element('Heading').handlers.input();
  assert.match(failing.element('Status').textContent, /Невідома позначка/);
});

test('A failed recommendation keeps the current step and releases busy controls for retry', async () => {
  let resolve;
  const waiting = new Promise(value => { resolve = value; });
  const page = guide({ onPreset: () => waiting });
  page.element('UseBase').handlers.click();
  assert.equal(page.api.snapshot().pending, true);
  assert.equal(page.element('Next').disabled, true);
  assert.equal(page.element('PaletteLight').disabled, true);
  await page.click('Step3');
  assert.equal(page.api.snapshot().step, 0);
  resolve(false); await settle();
  assert.equal(page.api.snapshot().pending, false);
  assert.equal(page.api.snapshot().step, 0);
  assert.equal(page.element('UseBase').disabled, false);
  assert.match(page.element('Status').textContent, /Основу не змінено/);
});

test('Readability flags faint text and similar state colors, and does not invent a ratio for unsupported colors', () => {
  const page = guide();
  assert.equal(page.module.contrast('#000000', '#ffffff'), 21);
  const weak = page.module.readability({ size: 12, colors: { Text: '#eeeeee', Panel: '#ffffff', On: '#ffffff', Off: '#ffffff', Maybe: '#ffffff' } });
  assert.equal(weak.warning, true);
  assert.equal(weak.messages.length, 3);
  const good = page.module.readability(page.state);
  assert.equal(good.warning, false);
  assert.equal(good.messages.length, 0);
  assert.equal(page.element('Readability').hidden, true);
  assert.equal(page.module.readability({ colors: { Text: 'transparent', Panel: '#ffffff' } }).messages.length, 0);
  assert.equal(page.module.contrast('transparent', '#ffffff'), null);
});

test('The text step mounts shared placeholder help for heading and footer and refreshes it while busy', async () => {
  let configuration, refreshes = 0;
  const page = guide({ tagsFactory: options => { configuration = options; return { refresh() { refreshes++; } }; } });
  assert.equal(configuration.rootId, 'guideTextTags');
  assert.equal(Array.from(configuration.fields).join(','), 'guideHeading,guideFooter');
  page.state.busy = true; page.api.refresh();
  assert.equal(page.element('Heading').disabled, true);
  assert.equal(page.element('Footer').disabled, true);
  assert.ok(refreshes >= 2);
});

test('Finishing is blocked for invalid or loading HTML and never saves implicitly during navigation', async () => {
  const page = guide(); page.api.open(3);
  assert.equal(page.calls.length, 0);
  page.state.valid = false; page.api.refresh();
  assert.equal(page.element('Finish').disabled, true);
  await page.click('Finish'); assert.equal(page.calls.length, 0);
  page.state.valid = true; page.state.busy = true; page.api.refresh();
  await page.click('Finish'); assert.equal(page.calls.length, 0);
  page.state.busy = false; page.api.refresh();
  await page.click('Finish'); assert.deepEqual(page.calls, [['finish']]);
});
