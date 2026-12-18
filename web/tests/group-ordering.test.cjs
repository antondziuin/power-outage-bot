const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const context = vm.createContext({ normalizeValue: value => String(value ?? '').trim() });
vm.runInContext(source.slice(source.indexOf('const extractGroupNumber ='), source.indexOf('const isGroupMode ='))
  + '\nglobalThis.suggest = suggestGroups; globalThis.normalize = normalizeManualGroupKey;', context);
const groups = ['GPV1.2', 'GPV1.10', 'GPV2.1', 'GPV10.1'];

test('The dropdown preserves numeric catalogue order and original supplier identifiers', () => {
  assert.deepEqual(Array.from(context.suggest(groups, '', 30)), groups);
  assert.deepEqual(groups, ['GPV1.2', 'GPV1.10', 'GPV2.1', 'GPV10.1']);
});

test('Subgroup suggestions retain numeric order without treating 1.10 as 1.1', () => {
  assert.deepEqual(Array.from(context.suggest(groups, '1.', 30)), ['GPV1.2', 'GPV1.10']);
  assert.deepEqual(Array.from(context.suggest(groups, '1.10', 30)), ['GPV1.10']);
});

test('Only Chernivtsi accepts whole queue numbers without a subgroup', () => {
  context.state = { regionId: 'chernivtsi' };
  assert.equal(context.normalize('Черга 12'), 'GPV12');
  assert.equal(context.normalize('GPV1'), 'GPV1');
  assert.equal(context.normalize('13'), '');
  assert.equal(context.normalize('1.1'), '');
  context.state.regionId = 'volyn';
  assert.equal(context.normalize('12'), '');
  assert.equal(context.normalize('1.1'), 'GPV1.1');
});
