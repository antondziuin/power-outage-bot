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

async function load(regions) {
  const select = { value: '', options: [], set innerHTML(value) { this.options = []; this.value = ''; },
    appendChild(option) { this.options.push(option); if (!this.value) this.value = option.value; } };
  const applied = [];
  const context = vm.createContext({
    state: { regions: [] }, apiBase: '/api', addressOnlySetup: false, regionSelect: select,
    document: { createElement: () => ({}) }, setStatus() {},
    fetchJson: async () => regions, applyRegionSelection: id => applied.push(id)
  });
  vm.runInContext(between('const DefaultRegionId =', 'const applyRegionSelection =') + '\nglobalThis.loadRegions = loadRegions;', context);
  await context.loadRegions();
  return { select, applied };
}

test('The address form opens on Kyiv, although the regions arrive in alphabetical order', async () => {
  const { select, applied } = await load([{ id: 'dnipro', name: 'Дніпро' }, { id: 'kyiv', name: 'Київ' }, { id: 'odesa', name: 'Одеса' }]);
  assert.deepEqual(select.options.map(option => option.value), ['dnipro', 'kyiv', 'odesa']);
  assert.equal(select.value, 'kyiv');
  assert.deepEqual(applied, ['kyiv']);
});

test('Without Kyiv in the list the first region is selected', async () => {
  const { select, applied } = await load([{ id: 'dnipro', name: 'Дніпро' }, { id: 'odesa', name: 'Одеса' }]);
  assert.equal(select.value, 'dnipro');
  assert.deepEqual(applied, ['dnipro']);
});

test('The region is chosen before the way to find the schedule, which depends on it', () => {
  const page = read('index.html');
  assert.ok(page.indexOf('id="regionSelect"') < page.indexOf('id="modeSelect"'));
});

test('Invalid region entries do not block valid addresses or create a blank selectable region', async () => {
  const { select, applied } = await load([null, {}, { id: '  ' }, { id: 'kyiv' }]);
  assert.deepEqual(select.options.map(option => option.textContent), ['kyiv']);
  assert.deepEqual(applied, ['kyiv']);
});
