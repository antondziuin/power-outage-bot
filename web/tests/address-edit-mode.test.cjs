const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const between = (start, end) => source.slice(source.indexOf(start), source.indexOf(end));

function form(search) {
  const sent = [], notices = [];
  const fields = Object.fromEntries([
    'modeField', 'regionField', 'confirmActions', 'cityField', 'streetField', 'houseField',
    'resolvedGroupField', 'addressReviewField', 'groupReviewField', 'groupReviewConfirmBtn',
    'groupUseManualBtn', 'groupUseAutoBtn', 'confirmBtn', 'groupHint', 'streetHint', 'houseHint'
  ].map(name => [name, {}]));
  const state = { mode: 'address', stage: 'form', regionId: 'kyiv', regions: [{ id: 'kyiv' }], city: '', requiresCity: false,
    street: 'Original street', house: '58', groupKey: 'GPV1.1', addressGroupMode: 'auto' };
  const modeSelect = { value: 'address' };
  const context = vm.createContext({
    ...fields, state, modeSelect, groupInput: { value: 'GPV1.1' }, URLSearchParams,
    window: { location: { search } },
    isGroupMode: () => state.mode === 'group', isAddressMode: () => state.mode === 'address',
    isAddressGroupManualStage: () => state.stage === 'confirmGroup' && state.addressGroupMode === 'manual',
    setFieldVisible: (field, visible) => { field.hidden = !visible; },
    setHint() {}, syncReviewActionsLayout() {}, renderAddressReview() {}, renderGroupReview() {},
    resetAddressReviewFlow: () => { state.stage = 'form'; }, hideAllDropdowns() {}, updateConfirmState() {},
    clearStreetSelection: () => { state.street = ''; }, clearHouseSelection: () => { state.house = ''; },
    clearGroupSelection() {}, normalizeManualGroupKey: value => value, formatGroupUiValue: value => value,
    setStatus: (text, error) => notices.push({ text, error }),
    sendPayloadToTelegram: async payload => sent.push(payload)
  });
  vm.runInContext(source.match(/^const addressOnlySetup = .*$/m)[0] + '\n'
    + source.match(/^const supportsAddressSelection = .*$/m)[0] + '\n'
    + between('const applyModeVisibility =', 'const updateConfirmState =')
    + between('const setMode =', 'const selectCity =')
    + between('const submitGroupModeSelection =', 'const openAddressConfirmationStep =')
    + '\nglobalThis.selectMode=setMode;globalThis.show=applyModeVisibility;globalThis.submit=submitGroupModeSelection;', context);
  return { context, state, modeSelect, fields, sent, notices };
}

test('An address edit hides group-only mode and cannot switch into it', async () => {
  const browser = form('?theme=dark&addressOnly=1');
  browser.context.selectMode('group');

  assert.equal(browser.state.mode, 'address');
  assert.equal(browser.modeSelect.value, 'address');
  assert.equal(browser.fields.modeField.hidden, true);
  assert.equal(browser.fields.streetField.hidden, false);
  assert.equal(browser.state.street, 'Original street');
  assert.equal(browser.state.house, '58');

  await browser.context.submit();
  assert.deepEqual(browser.sent, []);
  assert.equal(browser.notices.length, 1);
  assert.equal(browser.notices[0].error, true);
});

test('New subscriptions retain the group-only form and selection payload', async () => {
  const browser = form('?theme=dark');
  browser.context.selectMode('group');
  assert.equal(browser.state.mode, 'group');
  assert.equal(browser.fields.modeField.hidden, false);
  assert.equal(browser.fields.streetField.hidden, true);

  await browser.context.submit();
  assert.equal(browser.sent.length, 1);
  assert.equal(browser.sent[0].type, 'groupSelection');
  assert.equal(browser.sent[0].groupKey, 'GPV1.1');
  assert.deepEqual(browser.notices, []);
});

test('Editing an address still allows a manual group for that full address', () => {
  const browser = form('?addressOnly=1');
  browser.state.stage = 'confirmGroup';
  browser.state.addressGroupMode = 'manual';
  browser.context.show();
  assert.equal(browser.fields.modeField.hidden, true);
  assert.equal(browser.fields.resolvedGroupField.hidden, false);
  assert.equal(browser.fields.groupReviewField.hidden, false);
  assert.equal(browser.fields.groupReviewConfirmBtn.textContent, 'Підтвердити групу та надіслати');
});
