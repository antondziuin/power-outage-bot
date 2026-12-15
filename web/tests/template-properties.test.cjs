const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/template-properties.js'), 'utf8');

function setup(options = {}) {
  const nodes = new Map(), changes = [], document = { activeElement: null, dialog: null };
  class Node {
    constructor(id) { this.id = id; this.handlers = new Map(); this.attributes = new Map(); this.value = ''; this.hidden = false; this.disabled = false; this.options = []; this.children = []; this.classes = new Set(); this.classList = { add: value => this.classes.add(value), remove: value => this.classes.delete(value), contains: value => this.classes.has(value) }; }
    addEventListener(name, callback) { const handlers = this.handlers.get(name) || []; handlers.push(callback); this.handlers.set(name, handlers); }
    removeEventListener(name, callback) { this.handlers.set(name, (this.handlers.get(name) || []).filter(value => value !== callback)); }
    setAttribute(name, value) { this.attributes.set(name, value); }
    getAttribute(name) { return this.attributes.get(name); }
    appendChild(node) { this.options.push(node); this.children.push(node); node.parentElement = this; if (node.id) nodes.set(node.id, node); }
    setCustomValidity(message) { this.validationMessage = message; }
    focus() { document.activeElement = this; }
    dispatch(name, values = {}) { const event = { type: name, target: this, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; }, ...values }; for (const callback of this.handlers.get(name) || []) callback(event); return event; }
    replaceChildren() { this.markup = ''; this.children = []; }
    set innerHTML(markup) {
      this.markup = markup;
      for (const match of markup.matchAll(/\bid="([^"]+)"/g)) nodes.set(match[1], new Node(match[1]));
      for (const match of markup.matchAll(/<select id="([^"]+)"[^>]*>([\s\S]*?)<\/select>/g)) {
        nodes.get(match[1]).options = [...match[2].matchAll(/<option value="([^"]+)"[^>]*>([^<]*)<\/option>/g)].map(option => ({ value: option[1], textContent: option[2], disabled: false }));
      }
    }
  }
  const eventTarget = new Node('document');
  document.addEventListener = eventTarget.addEventListener.bind(eventTarget);
  document.removeEventListener = eventTarget.removeEventListener.bind(eventTarget);
  document.getElementById = id => nodes.get(id);
  document.createElement = name => { const node = new Node(''); node.localName = name; return node; };
  document.querySelector = () => document.dialog;
  const root = new Node('templateProperties'); nodes.set(root.id, root);
  const window = { document }; vm.runInNewContext(source, { window });
  let closed = 0;
  const api = window.ScheduleTemplateProperties.create({ document, onChange: patch => { changes.push(JSON.parse(JSON.stringify(patch))); return options.onChange?.(patch); }, onClear: () => closed++ });
  const field = id => nodes.get(id), input = (id, value, event = 'input') => { field(id).value = value; return field(id).dispatch(event); };
  return { api, root, document, field, input, changes, window, key: values => eventTarget.dispatch('keydown', values), get closed() { return closed; }, eventTarget };
}
const text = (patch = {}) => ({ kind: 'text', key: '0-1', label: 'Графік відключень', text: 'Графік для {{group}}', canEditText: true,
  properties: { fontFamily: 'arial', fontSize: 26, fontWeight: '700', fontStyle: 'normal', textDecoration: 'none', textAlign: 'left', lineHeight: 1.2, letterSpacing: 0, color: 'rgb(16, 32, 36)' }, ...patch });

test('Picking a label shows its own font and original placeholders without moving focus or opening the keyboard', () => {
  const page = setup();
  assert.equal(page.root.classList.contains('has-selection'), false);
  page.api.select(text());
  assert.equal(page.root.classList.contains('has-selection'), true);
  assert.equal(page.field('propertiesTitle').textContent, 'Графік відключень');
  assert.equal(page.field('propertyFontFamily').value, 'arial');
  assert.equal(page.field('propertyText').value, 'Графік для {{group}}');
  assert.equal(page.field('propertyColorHex').value, '#102024');
  assert.equal(page.field('propertyScopeRow').hidden, true);
  assert.equal(page.field('propertySlotFields').hidden, false);
  assert.equal(page.field('propertyGapRow').hidden, true);
  assert.equal(page.field('propertyBoxSpacing').hidden, false);
  assert.equal(page.document.activeElement, null);
  assert.deepEqual(page.changes, []);
  page.input('propertyText', 'Світло: {{date}} · {{group}}');
  page.input('propertyFontFamily', 'georgia', 'change');
  page.field('propertyItalic').dispatch('click');
  page.field('propertyAlignCenter').dispatch('click');
  assert.deepEqual(page.changes, [{ text: 'Світло: {{date}} · {{group}}' }, { fontFamily: 'georgia' }, { fontStyle: 'italic' }, { textAlign: 'center' }]);
});

test('Slot scope, dimensions and colors emit edits for the selected class of slots and never replace sample hour text', () => {
  const page = setup();
  page.api.select({ kind: 'slot', key: 'slots:no', label: 'Немає світла', state: 'no', scope: 'state', canEditText: false,
    properties: { fontFamily: 'system', fontSize: 15, width: 120, height: 60, borderRadius: 8, gap: 6, backgroundColor: '#182a4a' } });
  assert.equal(page.field('propertyScopeRow').hidden, false);
  assert.equal(page.field('propertyScope').value, 'state');
  assert.match(page.field('propertyScope').options[1].textContent, /Немає світла/);
  assert.equal(page.field('propertyTextRow').hidden, true);
  page.input('propertyScope', 'all', 'change');
  page.input('propertyHeight', '90');
  page.input('propertyWidthMode', 'auto', 'change');
  page.input('propertyBackgroundColorHex', '#fa3');
  page.input('propertyText', '18:00');
  assert.deepEqual(page.changes, [{ scope: 'all' }, { height: '90' }, { width: 'auto' }, { backgroundColor: '#ffaa33' }]);
  assert.equal(page.field('propertyBackgroundColor').value, '#ffaa33');
  page.api.select({ kind: 'slot', key: 'radial:no', canEditText: false, canEditDimensions: false, canEditBackground: true, properties: {} });
  assert.equal(page.field('propertySlotDimensions').hidden, true);
  assert.equal(page.field('propertyBackgroundRow').hidden, false);
  page.api.select({ kind: 'slot', key: 'axis', canEditText: false, canEditDimensions: false, canEditBackground: false, properties: {} });
  assert.equal(page.field('propertySlotFields').hidden, true);
  assert.equal(page.field('propertyScope').options[1].disabled, true);
});

test('Live preview refresh preserves the focused field and invalid intermediate input does not trigger edits', () => {
  const page = setup(); page.api.select(text());
  const field = page.field('propertyText'); field.focus(); field.value = 'Новий {{group}}';
  page.api.refresh(text({ text: 'Застаріле значення', properties: { fontSize: 44 } }));
  assert.equal(field.value, 'Новий {{group}}');
  assert.equal(page.field('propertyFontSize').value, '44');
  for (const value of ['', '0', '-2', '121', 'Infinity', 'oops']) page.input('propertyFontSize', value);
  page.input('propertyColorHex', '#ggg');
  assert.equal(page.field('propertyColorHex').getAttribute('aria-invalid'), 'false', 'Do not announce partial input while typing');
  page.field('propertyColorHex').dispatch('blur');
  assert.equal(page.field('propertyColorHex').getAttribute('aria-invalid'), 'true');
  assert.deepEqual(page.changes, []);
  page.input('propertyFontSize', '36'); page.input('propertyColorHex', '#123abc');
  assert.deepEqual(page.changes, [{ fontSize: '36' }, { color: '#123abc' }]);
  assert.equal(page.field('propertyColorHex').getAttribute('aria-invalid'), 'false');
  page.api.select(text({ key: 'different', text: 'Інший напис' }));
  assert.equal(field.value, 'Інший напис');
});

test('Escape dismisses the nonmodal inspector, respects open dialogs and removes listeners on destroy', () => {
  const page = setup(); page.api.select(text());
  page.document.dialog = {};
  assert.equal(page.key({ key: 'Escape' }).defaultPrevented, false);
  assert.equal(page.closed, 0);
  page.document.dialog = null;
  assert.equal(page.key({ key: 'Escape' }).defaultPrevented, true);
  assert.equal(page.closed, 1);
  assert.equal(page.root.classList.contains('has-selection'), false);
  page.input('propertyFontSize', '32');
  assert.deepEqual(page.changes, []);
  page.api.select(text()); page.field('closeProperties').dispatch('click');
  assert.equal(page.closed, 2);
  page.api.destroy();
  assert.ok([...page.eventTarget.handlers.values()].every(values => values.length === 0));
  assert.equal(page.root.markup, '');
});

test('Color conversion accepts opaque RGB and HEX while preserving transparency as an unspecified color', () => {
  const { window } = setup(), convert = window.ScheduleTemplateProperties.colorHex;
  assert.equal(convert('#aBc'), '#aabbcc');
  assert.equal(convert('rgba(255, 0, 16, 1)'), '#ff0010');
  assert.equal(convert('rgb(10 20 30)'), '#0a141e');
  assert.equal(convert('rgba(0,0,0,0)'), '');
  assert.equal(convert('transparent'), '');
});

test('A picked label or block can be moved, duplicated and deleted; generated cells explain why they cannot', () => {
  const nodes = setup(), actions = [];
  const window = nodes.window, document = nodes.document;
  nodes.api.destroy();
  const api = window.ScheduleTemplateProperties.create({ document, onChange() {}, onAction: action => actions.push(action) });
  api.select(text({ canDelete: true, canDuplicate: true, canMoveUp: false, canMoveDown: true }));
  assert.equal(nodes.field('propertyActions').hidden, false);
  assert.equal(nodes.field('propertyMoveUp').disabled, true);
  assert.equal(nodes.field('propertyNote').hidden, true);
  for (const id of ['propertyMoveUp', 'propertyMoveDown', 'propertyDuplicate', 'propertyDelete']) nodes.field(id).dispatch('click');
  assert.deepEqual(actions, ['down', 'duplicate', 'remove']);
  api.select({ kind: 'block', key: 'block:0', label: 'Блок із графіком', text: '', canEditText: false, canEditDimensions: false, canEditBackground: true,
    canDelete: false, canDuplicate: false, canMoveUp: true, canMoveDown: true, properties: { backgroundColor: 'rgb(31, 41, 55)' } });
  assert.equal(nodes.field('propertiesKind').textContent, 'Блок');
  assert.equal(nodes.field('propertyDelete').disabled, true);
  assert.match(nodes.field('propertyNote').textContent, /розміщено графік/);
  assert.equal(nodes.field('propertyNote').hidden, false);
  assert.equal(nodes.field('propertySlotFields').hidden, false);
  assert.equal(nodes.field('propertySlotDimensions').hidden, true);
  assert.equal(nodes.field('propertyBackgroundLabel').textContent, 'Колір тла блока');
  assert.equal(nodes.field('propertyBackgroundColorHex').value, '#1f2937');
  assert.equal(nodes.field('propertyTextRow').hidden, true);
  nodes.field('propertyDelete').dispatch('click');
  assert.equal(actions.length, 3);
  api.select({ kind: 'slot', key: 'slot:schedule-slot:no', label: 'Погодинні слоти', state: 'no', scope: 'all', properties: {} });
  assert.equal(nodes.field('propertyActions').hidden, true);
  assert.match(nodes.field('propertyNote').textContent, /Клітинки заповнює бот.*лише вигляд/);
  assert.equal(nodes.field('propertySlotLegend').textContent, 'Клітинки');
});

test('The schedule block offers only the font family; its parts keep their own size, colour and style', () => {
  const page = setup(), { api, changes } = page, nodes = { get: page.field };
  api.select({ kind: 'block', key: 'block:0-1', label: 'Блок із графіком', text: '', canEditText: false, canEditDimensions: true,
    canEditBackground: true, canEditTypography: false, canDelete: false, properties: {} });
  for (const id of ['propertyTypeGrid', 'propertyFormatRow', 'propertyColorRow', 'propertyTextSpacing']) assert.equal(nodes.get(id).hidden, true, id);
  assert.equal(nodes.get('propertyFontNote').hidden, false);
  assert.equal(nodes.get('propertySlotFields').hidden, false);
  page.input('propertyFontFamily', 'georgia'); page.input('propertyFontFamily', 'georgia', 'change');
  assert.ok(changes.some(change => change.fontFamily === 'georgia'), JSON.stringify(changes));

  // An ordinary block or caption keeps the whole text section.
  api.select({ kind: 'block', key: 'block:0-0', label: 'Блок', text: '', canEditText: false, canEditDimensions: true, canEditBackground: true,
    canEditTypography: true, properties: {} });
  for (const id of ['propertyTypeGrid', 'propertyFormatRow', 'propertyColorRow', 'propertyTextSpacing']) assert.equal(nodes.get(id).hidden, false, id);
  assert.equal(nodes.get('propertyFontNote').hidden, true);
  api.select({ kind: 'text', key: 'text:0-0-0', label: 'Напис', text: 'x', canEditText: true, properties: {} });
  assert.equal(nodes.get('propertyTypeGrid').hidden, false);
});

test('Auto dimensions show their computed size as a hint and Fixed is an explicit safe edit', () => {
  const page = setup(), selected = text({ dimensionModes: { width: 'auto', height: 'fixed' }, properties: { width: 640, height: 90 } });
  page.api.select(selected);
  assert.equal(page.field('propertyWidthMode').value, 'auto');
  assert.equal(page.field('propertyWidth').value, '');
  assert.equal(page.field('propertyWidth').disabled, true);
  assert.match(page.field('propertyWidthHint').textContent, /640 px/);
  assert.equal(page.document.activeElement, null);
  page.input('propertyWidth', '800');
  assert.deepEqual(page.changes, [], 'Disabled automatic dimensions never emit a numeric edit');
  page.input('propertyWidthMode', 'fixed', 'change');
  assert.equal(page.field('propertyWidth').disabled, false);
  assert.equal(page.field('propertyWidth').value, '640');
  assert.deepEqual(page.changes, [{ width: '640' }]);
  page.api.refresh({ ...selected, dimensionModes: { width: 'fixed', height: 'fixed' } });
  page.input('propertyWidth', '4097'); page.field('propertyWidth').dispatch('blur');
  assert.equal(page.api.validate(), false);
  page.input('propertyWidthMode', 'auto', 'change');
  assert.equal(page.api.validate(), true);
  assert.equal(page.field('propertyWidthError').hidden, true);
  assert.deepEqual(page.changes, [{ width: '640' }, { width: 'auto' }]);
});

test('Invalid numeric and HEX drafts survive repaint and only blur or Apply reports errors', () => {
  const page = setup(); page.api.select(text());
  page.input('propertyFontSize', '-'); page.input('propertyColorHex', '#12');
  assert.equal(page.field('propertyFontSizeError').hidden, true);
  assert.equal(page.field('propertyColorHexError').hidden, true);
  assert.deepEqual(page.changes, []);
  page.api.refresh(text({ properties: { fontSize: 44, color: '#102024' } }));
  assert.equal(page.field('propertyFontSize').value, '-');
  assert.equal(page.field('propertyColorHex').value, '#12');
  page.field('propertyFontSize').dispatch('blur');
  assert.match(page.field('propertyFontSizeError').textContent, /від 8 до 120/);
  assert.equal(page.field('propertyFontSize').validationMessage, page.field('propertyFontSizeError').textContent);
  assert.equal(page.api.validate(), false);
  assert.equal(page.document.activeElement, page.field('propertyFontSize'));
  assert.equal(page.field('propertiesAnnouncement').textContent, page.field('propertyFontSizeError').textContent);
  assert.match(page.field('propertyColorHexError').textContent, /HEX/);
  page.input('propertyFontSize', '32');
  assert.equal(page.field('propertyFontSizeError').hidden, true);
  assert.equal(page.field('propertyFontSize').getAttribute('aria-invalid'), 'false');
  assert.equal(page.api.validate(), false);
  assert.equal(page.document.activeElement, page.field('propertyColorHex'));
  page.input('propertyColorHex', '#abc');
  assert.equal(page.api.validate(), true);
  assert.deepEqual(page.changes, [{ fontSize: '32' }, { color: '#aabbcc' }]);
});

test('Apply can validate an inactive inspector without focus and then reveal the first error', () => {
  const page = setup(); page.api.select(text());
  const details = { localName: 'details', open: false, parentElement: null };
  page.field('propertyLineHeight').parentElement = details;
  page.input('propertyLineHeight', '9');
  assert.equal(page.api.validate({ focus: false }), false);
  assert.equal(page.document.activeElement, null);
  assert.equal(details.open, false);
  assert.equal(page.field('propertyLineHeightError').hidden, false);
  assert.equal(page.api.validate(), false);
  assert.equal(details.open, true);
  assert.equal(page.document.activeElement, page.field('propertyLineHeight'));
});

test('Reset emits only a baseline-reset request authorized by the current target metadata', () => {
  const page = setup(); page.api.select(text({ resettableProperties: ['fontSize', 'color'] }));
  assert.equal(page.field('propertyResetFontSize').hidden, false);
  assert.equal(page.field('propertyResetColor').hidden, false);
  assert.equal(page.field('propertyResetWidth').hidden, true);
  page.input('propertyFontSize', '900'); page.field('propertyFontSize').dispatch('blur');
  page.field('propertyResetFontSize').dispatch('click');
  assert.equal(page.field('propertyFontSizeError').hidden, true);
  page.field('propertyResetWidth').dispatch('click');
  page.field('propertyResetColor').dispatch('click');
  assert.deepEqual(page.changes, [{ reset: 'fontSize' }, { reset: 'color' }]);
  page.api.select(text({ key: 'other', resettableProperties: [] }));
  assert.equal(page.field('propertyResetFontSize').hidden, true);
  page.field('propertyResetFontSize').dispatch('click');
  assert.equal(page.changes.length, 2);
});

test('Rich captions expose exact text-node fragments without concatenating across inline elements', () => {
  const page = setup(), selected = text({ id: 'caption', canEditText: false, textFragments: [{ index: 0, text: 'До ' }, { index: 2, text: ' після {{date}}' }] });
  page.api.select(selected);
  const first = page.field('propertyTextFragment-0'), second = page.field('propertyTextFragment-2');
  assert.equal(page.field('propertyTextRow').hidden, true);
  assert.equal(page.field('propertyTextFragments').hidden, false);
  assert.equal(first.value, 'До '); assert.equal(second.value, ' після {{date}}');
  assert.equal(first.getAttribute('aria-describedby'), 'propertyTextFragment-0Error');
  assert.equal(page.document.activeElement, null);
  page.input('propertyTextFragment-2', ' після {{group}} ');
  assert.deepEqual(page.changes, [{ textFragment: { index: 2, text: ' після {{group}} ' } }]);
  second.focus();
  page.api.refresh({ ...selected, key: 'path-changed-after-move', textFragments: [{ index: 0, text: 'До ' }, { index: 2, text: 'stale render' }] });
  assert.equal(page.field('propertyTextFragment-2'), second);
  assert.equal(second.value, ' після {{group}} ');
  page.input('propertyTextFragment-0', '{{schedule}}');
  first.dispatch('blur'); assert.equal(page.api.validate(), false);
  assert.equal(page.document.activeElement, first);
  assert.equal(page.changes.length, 1);
  page.api.select(text({ key: 'new-caption' }));
  assert.equal(page.field('propertyTextFragments').hidden, true);
  assert.ok([...first.handlers.values()].every(handlers => handlers.length === 0));
  assert.equal(page.api.validate(), true);
});

test('A rejected text fragment remains visible and blocks Apply until corrected', () => {
  let saved = 'original';
  const page = setup({ onChange: patch => { if (patch.textFragment.text.includes('{{unknown}}')) return false; saved = patch.textFragment.text; } });
  page.api.select(text({ canEditText: false, textFragments: [{ index: 3, text: 'original' }] }));
  page.input('propertyTextFragment-3', '{{unknown}}');
  page.field('propertyTextFragment-3').dispatch('blur');
  assert.equal(saved, 'original');
  assert.equal(page.api.validate(), false);
  assert.match(page.field('propertyTextFragment-3Error').textContent, /не застосовано/);
  page.input('propertyTextFragment-3', 'corrected {{date}}');
  assert.equal(saved, 'corrected {{date}}');
  assert.equal(page.api.validate(), true);
});

test('Rejected legacy text blocks Apply and preserves the visible draft until an accepted correction', () => {
  let saved = 'original {{date}}';
  const page = setup({ onChange: patch => { if (patch.text.includes('{{unknown}}')) return false; saved = patch.text; } });
  page.api.select(text({ text: saved }));
  page.input('propertyText', 'bad {{unknown}}');
  assert.equal(saved, 'original {{date}}');
  page.field('propertyText').dispatch('blur');
  assert.equal(page.api.validate({ focus: false }), false);
  assert.equal(page.field('propertyText').getAttribute('aria-invalid'), 'true');
  assert.equal(page.field('propertyTextError').hidden, false);
  page.api.refresh(text({ text: saved }));
  assert.equal(page.field('propertyText').value, 'bad {{unknown}}');
  page.input('propertyText', 'corrected {{group}}');
  assert.equal(saved, 'corrected {{group}}');
  assert.equal(page.api.validate(), true);
  assert.equal(page.field('propertyText').getAttribute('aria-invalid'), 'false');
  assert.equal(page.field('propertyTextError').hidden, true);
});

test('Text limits and control characters never replace the last valid source', () => {
  const page = setup(); page.api.select(text());
  for (const value of ['x'.repeat(2001), 'bad\u0000text', '{{schedule}}']) {
    page.input('propertyText', value);
    page.field('propertyText').dispatch('blur');
    assert.equal(page.api.validate({ focus: false }), false);
    assert.match(page.field('propertyTextError').textContent, /2000/);
  }
  assert.deepEqual(page.changes, []);
  page.input('propertyText', 'good {{date}}');
  assert.equal(page.api.validate(), true);
  assert.deepEqual(page.changes, [{ text: 'good {{date}}' }]);
});

test('Transparent and composed backgrounds are described honestly and disabled flat controls do not emit', () => {
  const page = setup();
  page.api.select(text({ properties: { backgroundColor: 'rgba(0,0,0,0)' }, backgroundInfo: { kind: 'transparent' } }));
  assert.equal(page.field('propertyBackgroundColorHex').value, '');
  assert.match(page.field('propertyBackgroundInfo').textContent, /прозоре/);
  assert.equal(page.field('propertyBackgroundColorHex').disabled, false);
  assert.equal(page.api.validate(), true, 'An untouched transparent background is not invalid');
  page.input('propertyBackgroundColorHex', '#ffaa00');
  assert.deepEqual(page.changes, [{ backgroundColor: '#ffaa00' }]);
  page.api.select(text({ key: 'composed', canEditBackground: false, backgroundInfo: { kind: 'complex' }, resettableProperties: ['backgroundColor'], properties: { backgroundColor: '#ffffff' } }));
  assert.equal(page.field('propertyBackgroundRow').hidden, false);
  assert.equal(page.field('propertyBackgroundColorHex').value, '');
  assert.equal(page.field('propertyBackgroundColorHex').disabled, true);
  assert.match(page.field('propertyBackgroundInfo').textContent, /градієнт/);
  page.input('propertyBackgroundColorHex', '#123456'); page.input('propertyBackgroundColor', '#123456');
  assert.equal(page.changes.length, 1);
  page.field('propertyResetBackgroundColor').dispatch('click');
  assert.deepEqual(page.changes[1], { reset: 'backgroundColor' });
  page.api.select({ kind: 'slot', key: 'all', scope: 'all', mixedBackground: true, canEditBackground: false, backgroundInfo: { kind: 'mixed' }, properties: {} });
  assert.match(page.field('propertyBackgroundInfo').textContent, /різне тло/);
  assert.equal(page.field('propertyBackgroundColor').disabled, true);
  assert.equal(page.api.validate(), true);
});
