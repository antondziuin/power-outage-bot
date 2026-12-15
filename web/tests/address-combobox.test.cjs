const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const read = name => fs.readFileSync(path.join(__dirname, '../wwwroot', name), 'utf8');
const source = read('app.js');
const between = (start, end) => {
  const from = source.indexOf(start), to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from, 'app.js no longer contains ' + start);
  return source.slice(from, to);
};
const code = [
  between('const wireCombobox =', 'wireCombobox(cityInput'),
  between('const hideDropdown =', 'const hideAllDropdowns ='),
  between('const highlightActiveItem =', 'const renderDropdown ='),
  between('const renderDropdown =', 'const clearCitySelection ='),
  between('const handleArrowNavigation =', 'const isAddressFormReady =')
].join('\n');

function element(id = '') {
  const classes = new Set();
  return {
    id, attributes: {}, children: [], hidden: true, handlers: {},
    classList: { toggle(name, on) { if (on) classes.add(name); else classes.delete(name); }, contains: name => classes.has(name) },
    setAttribute(name, value) { this.attributes[name] = String(value); },
    removeAttribute(name) { delete this.attributes[name]; },
    getAttribute(name) { return this.attributes[name] ?? null; },
    addEventListener(name, handler) { this.handlers[name] = handler; },
    appendChild(child) { this.children.push(child); },
    set innerHTML(value) { this.children = []; },
    scrollIntoView(options) { this.scrolledInto = options; }
  };
}

function combobox() {
  const context = vm.createContext({ document: { createElement: () => element() } });
  vm.runInContext(code + '\nglobalThis.api = { wireCombobox, hideDropdown, renderDropdown, handleArrowNavigation };', context);
  const input = element('streetInput'), dropdown = element('streetDropdown');
  context.api.wireCombobox(input, dropdown, 'Знайдені вулиці');
  const selected = [];
  let active = -1;
  const show = items => { active = -1; context.api.renderDropdown(dropdown, items, index => selected.push(index)); };
  const key = (key, extra = {}) => {
    let prevented = false;
    const handled = context.api.handleArrowNavigation({ key, preventDefault() { prevented = true; }, ...extra },
      ['a', 'b', 'c'], active, value => { active = value; }, dropdown, index => selected.push(index));
    return { handled, prevented };
  };
  return { input, dropdown, selected, show, key, api: context.api };
}

test('An address field is an ARIA combobox whose list is a listbox of options reached with arrows, not Tab', () => {
  const { input, dropdown, show, key } = combobox();
  assert.equal(input.getAttribute('role'), 'combobox');
  assert.equal(input.getAttribute('aria-autocomplete'), 'list');
  assert.equal(input.getAttribute('aria-controls'), 'streetDropdown');
  assert.equal(input.getAttribute('aria-expanded'), 'false');
  assert.equal(dropdown.getAttribute('role'), 'listbox');
  assert.equal(dropdown.getAttribute('aria-label'), 'Знайдені вулиці');

  show(['вул. Перша', 'вул. Друга', 'вул. Третя']);
  assert.equal(dropdown.hidden, false);
  assert.equal(input.getAttribute('aria-expanded'), 'true');
  for (const [index, item] of dropdown.children.entries()) {
    assert.equal(item.getAttribute('role'), 'option');
    assert.equal(item.tabIndex, -1);
    assert.equal(item.id, 'streetDropdown-option-' + index);
  }
  assert.equal(input.getAttribute('aria-activedescendant'), null);

  key('ArrowDown'); key('ArrowDown');
  assert.equal(input.getAttribute('aria-activedescendant'), 'streetDropdown-option-1');
  assert.deepEqual(dropdown.children.map(item => item.getAttribute('aria-selected')), ['false', 'true', 'false']);
  assert.equal(dropdown.children[1].scrolledInto.block, 'nearest');
});

test('Enter that confirms an IME or predictive-keyboard composition never picks the highlighted option', () => {
  const { selected, show, key } = combobox();
  show(['a', 'b', 'c']);
  key('ArrowDown');
  assert.deepEqual(key('Enter', { isComposing: true }), { handled: false, prevented: false });
  assert.deepEqual(key('Enter', { keyCode: 229 }), { handled: false, prevented: false });
  assert.deepEqual(selected, []);
  assert.deepEqual(key('Enter', { keyCode: 13 }), { handled: true, prevented: true });
  assert.deepEqual(selected, [0]);
});

test('Leaving the field closes its list, and picking an option keeps focus in the field', () => {
  const { input, dropdown, show, key } = combobox();
  show(['a', 'b']);
  key('ArrowDown');
  input.handlers.focusout();
  assert.equal(dropdown.hidden, true);
  assert.equal(input.getAttribute('aria-expanded'), 'false');
  assert.equal(input.getAttribute('aria-activedescendant'), null);
  let prevented = false;
  dropdown.handlers.pointerdown({ preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
});

test('Editing the search immediately retires a highlighted result before the next request', () => {
  const { input, dropdown, show, key, selected } = combobox();
  show(['12', '23']);
  key('ArrowDown');
  input.handlers.input();
  assert.equal(dropdown.hidden, true);
  assert.equal(input.getAttribute('aria-activedescendant'), null);
  assert.equal(key('Enter').handled, false);
  assert.deepEqual(selected, []);
});

test('Review panels title their content with text, not with a label that names no control', () => {
  const page = read('index.html');
  for (const match of page.matchAll(/<label\b[^>]*>/g)) {
    const tag = match[0];
    const wrapsControl = /<label class="choice-card">/.test(tag);
    assert.ok(/\bfor="[^"]+"/.test(tag) || wrapsControl, 'Unassociated label: ' + tag);
  }
});

test('The settings page names every field, presses its preview buttons and opens the builder as a native modal dialog', () => {
  const page = read('post-settings.html');
  // Every prefix field and every line switch has a name.
  const prefixes = [...page.matchAll(/<input type="text" class="line-prefix-input" id="(\w+)"([^>]*)>/g)];
  assert.equal(prefixes.length, 10);
  for (const [, id, rest] of prefixes) assert.match(rest, /aria-label="Свій емодзі для рядка «[^»]+»"/, id);
  for (const [, id] of page.matchAll(/<label class="toggle"><input type="checkbox" id="(\w+)"/g))
    assert.match(page, new RegExp('<label class="line-name" for="' + id + '">'), id);
  for (const id of ['customAddressText', 'headerText', 'footerText']) assert.match(page, new RegExp('<label class="section-title" for="' + id + '">'));
  // The preview state buttons own no panels: pressed buttons in a group, not tabs.
  assert.doesNotMatch(page, /class="preview-tabs" role="tablist"/);
  assert.match(page, /id="tabOutages" aria-pressed="true"/);
  assert.match(page, /id="tabClear" aria-pressed="false"/);
  // The visible label is the select's name.
  assert.doesNotMatch(page, /id="templateBuilderBase"[^>]*aria-label/);
  assert.match(page, /<dialog class="template-studio" id="templateBuilderDialog" aria-labelledby="templateBuilderTitle" hidden>/);
  assert.doesNotMatch(page, /aria-modal/);

  const script = read('post-settings.js');
  assert.match(script, /dialog\.showModal\?\.\(\)/);
  assert.doesNotMatch(script, /mainCard'\)\.inert/);
  assert.match(script, /addEventListener\('cancel'/);
  assert.match(script, /setAttribute\?\.\('aria-pressed'/);
});

test('Escape also retires results that arrive after the list was dismissed', () => {
  const { input, dropdown, show, key } = combobox();
  show(['А']);
  key('Escape');
  show(['А', 'Б']);
  assert.equal(dropdown.hidden, true);
  input.handlers.input();
  show(['Б']);
  assert.equal(dropdown.hidden, false);
});
