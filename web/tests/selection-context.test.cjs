const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const between = (start, end) => source.slice(source.indexOf(start), source.indexOf(end));

function review() {
  const pending = [];
  const state = { regionId: 'kyiv', city: '', requiresCity: false, street: 'A', house: '1', stage: 'confirmAddress', addressReviewToken: 0 };
  const context = vm.createContext({
    state, apiBase: '/api', toQuery: value => new URLSearchParams(value).toString(),
    normalizeManualGroupKey: value => value, normalizeValue: value => String(value).trim(),
    formatGroupDropdownLabel: value => value, isAddressFormReady: () => true,
    fetchJson: url => new Promise((resolve, reject) => pending.push({ url, resolve, reject })),
    addressReviewNextBtn: {}, hideAllDropdowns() {}, setStatus() {}, applyModeVisibility() {}, updateConfirmState() {},
    tryReadErrorMessage: error => error.message, clearGroupSelection() {}, loadGroups: async () => {},
    window: { TelegramWebAppRequest: { authenticationRequired: false } }
  });
  vm.runInContext(between('const resolveAddressGroupForCurrentAddress =', 'const enableAddressManualGroupMode =')
    + '\nglobalThis.open = openGroupConfirmationStep;', context);
  return { state, pending, open: context.open };
}

for (const lateFailure of [false, true]) {
  test(`A late ${lateFailure ? 'failed' : 'successful'} group lookup cannot overwrite another address`, async () => {
    const browser = review();
    const old = browser.open();
    browser.state.addressReviewToken++;
    browser.state.street = 'B'; browser.state.house = '2'; browser.state.stage = 'confirmAddress';
    const current = browser.open();
    browser.pending[1].resolve({ groupKey: 'GPV2.2', groupLabel: 'Group B' });
    await current;
    if (lateFailure) browser.pending[0].reject(new Error('Old lookup failed'));
    else browser.pending[0].resolve({ groupKey: 'GPV1.1', groupLabel: 'Group A' });
    await old;
    assert.equal(browser.state.street, 'B');
    assert.equal(browser.state.stage, 'confirmGroup');
    assert.equal(browser.state.autoGroupKey, 'GPV2.2');
    assert.equal(browser.state.autoGroupLabel, 'Group B');
    assert.equal(browser.state.autoGroupError, '');
  });
}

function catalogue() {
  const requests = [], statuses = [];
  const state = { regionId: 'kyiv_obl', city: 'Old city', requiresCity: true, street: '', cityReqToken: 0, streetReqToken: 0 };
  const cityInput = { value: 'old' }, streetInput = { value: 'old' };
  const context = vm.createContext({
    state, cityInput, streetInput, cityDropdown: {}, streetDropdown: {}, streetHint: {}, apiBase: '/api',
    normalizeValue: value => String(value).trim(), toQuery: value => new URLSearchParams(value).toString(),
    setHint() {}, hideDropdown() {}, renderDropdown() {}, selectCity() {}, selectStreet() {},
    setStatus: text => statuses.push(text),
    fetchJson: url => new Promise((resolve, reject) => requests.push({ url, resolve, reject }))
  });
  vm.runInContext(between('const clearCitySelection =', 'const clearHouseSelection =') + '\n'
    + between('const loadCities =', 'const loadCitiesDebounced =')
    + '\nglobalThis.loadCities=loadCities;globalThis.loadStreets=loadStreets;globalThis.clearCity=clearCitySelection;globalThis.clearStreet=clearStreetSelection;', context);
  return { context, state, requests, statuses, cityInput, streetInput };
}

for (const kind of ['Cities', 'Streets']) {
  for (const lateFailure of [false, true]) {
    test(`Changing the region invalidates late ${kind.toLowerCase()} ${lateFailure ? 'errors' : 'suggestions'}`, async () => {
      const browser = catalogue();
      const old = browser.context['load' + kind]();
      browser.context.clearCity(); browser.context.clearStreet();
      browser.state.regionId = 'odesa'; browser.state.city = 'New city';
      if (lateFailure) browser.requests[0].reject(new Error('Old error'));
      else browser.requests[0].resolve(['Old suggestion']);
      await old;
      assert.deepEqual([...browser.state[kind === 'Cities' ? 'cityOptions' : 'streetOptions']], []);
      assert.deepEqual(browser.statuses, []);
    });
  }
}

test('Clearing a query while its request is pending does not restore obsolete suggestions', async () => {
  const browser = catalogue();
  const old = browser.context.loadStreets();
  browser.streetInput.value = 'x';
  await browser.context.loadStreets();
  browser.requests[0].resolve(['Old street']);
  await old;
  assert.deepEqual([...browser.state.streetOptions], []);
  assert.equal(browser.requests.length, 1);
});

test('A selected unnamed regional street remains an exact empty key through confirmation', () => {
  const state = { regionId: 'kyiv_obl', requiresCity: true, city: 'Village', street: '', streetSelected: true, house: '7' };
  const context = vm.createContext({state, URLSearchParams});
  vm.runInContext(between('const toQuery =', 'const hideDropdown =') + '\n'
    + between('const isAddressFormReady =', 'const tryReadErrorMessage =')
    + '\nglobalThis.ready=isAddressFormReady;globalThis.query=toQuery;', context);
  assert.equal(context.ready(), true);
  assert.equal(new URLSearchParams(context.query({ regionId: state.regionId, city: state.city, street: state.street })).get('street'), '');
  state.streetSelected = false;
  assert.equal(context.ready(), false);
});

test('Telegram submission carries the signed launch once and ignores double clicks', async () => {
  const sent = [];
  const state = { submitting: false };
  const context = vm.createContext({
    state, tg: { sendData: payload => sent.push(JSON.parse(payload)), close() {} },
    window: { TelegramWebAppRequest: { authenticationRequired: false,
      submissionContext: () => ({ launchId: 'current-launch', launchToken: 'signed-token' }) } },
    setStatus() {}, setTimeout() {}, updateConfirmState() {}
  });
  vm.runInContext(between('const sendPayloadToTelegram =', 'const submitGroupModeSelection =') + '\nglobalThis.send=sendPayloadToTelegram;', context);
  await context.send({ type: 'addressSelection', house: '7' });
  await context.send({ type: 'addressSelection', house: '8' });
  assert.equal(sent.length, 1);
  assert.equal(sent[0].launchId, 'current-launch');
  assert.equal(sent[0].launchToken, 'signed-token');
  assert.equal(sent[0].house, '7');
});
