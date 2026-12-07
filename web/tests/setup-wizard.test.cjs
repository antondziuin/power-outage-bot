const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const between = (start, end) => source.slice(source.indexOf(start), source.indexOf(end));

function wizard({ search = '?wizard=1', mode = 'address', supported = true } = {}) {
  const sent = [], statuses = [];
  const elements = new Map();
  const element = id => {
    if (!elements.has(id)) elements.set(id, { checked: true, value: '', disabled: false, textContent: '',
      children: [], append(...items) { this.children.push(...items); }, replaceChildren() { this.children = []; }, focus() {} });
    return elements.get(id);
  };
  element('setupReminderMinutes').value = '30';
  element('setupDeleteOld').checked = false;
  const destination = { value: 'private' };
  const state = { mode, regionId: 'kyiv', regions: [{ id: 'kyiv', capabilities: { scheduleReminders: supported, houseOutageNotifications: supported } }],
    city: '', requiresCity: false, street: 'вул. Прикладна', house: '12', streetSelected: true, stage: 'confirmGroup',
    groupKey: 'GPV2.2', selectedLineId: 'line-2', selectedLineLabel: 'Друга лінія',
    addressGroupMode: 'auto', autoGroupResolved: true, autoGroupKey: 'GPV2.2', addressReviewToken: 0,
    submitting: false, submissionLocked: false, pendingSelection: null };
  const context = vm.createContext({ state, URLSearchParams, window: { location: { search }, scrollTo() {}, TelegramWebAppRequest: {} },
    firstExisting: element, document: { querySelector: () => destination, createElement: tag => ({ tag, textContent: '' }) },
    tg: null, setupSaveBtn: element('setupSaveBtn'), groupInput: { value: '2.2' }, addressReviewNextBtn: {},
    isGroupMode: () => state.mode === 'group', isAddressMode: () => state.mode === 'address', isAddressFormReady: () => true,
    normalizeManualGroupKey: value => 'GPV' + value.replace('GPV', ''), formatGroupUiValue: value => value,
    formatGroupDropdownLabel: value => value, buildSelectedAddressLabel: () => 'Київ, вул. Прикладна, 12',
    hideAllDropdowns() {}, applyModeVisibility() {}, updateConfirmState() {},
    setStatus: (...values) => statuses.push(values), sendPayloadToTelegram: async payload => sent.push(payload) });
  vm.runInContext(source.match(/^const addressOnlySetup = .*$/m)[0] + '\n'
    + source.match(/^const onboardingEnabled = .*$/m)[0] + '\n'
    + between('function setupCapabilities()', '// A background request')
    + between('const submitGroupModeSelection =', 'const openAddressConfirmationStep =')
    + between('const submitAddressAfterGroupConfirmation =', 'const handleConfirmButtonClick =')
    + '\nglobalThis.api={group:submitGroupModeSelection,address:submitAddressAfterGroupConfirmation,save:saveSetupWizard,preferences:collectSetupPreferences,back:goBackInSetup,summary:renderSetupSummary,show:showSetupStage};', context);
  return { state, element, destination, sent, statuses, api: context.api };
}

for (const mode of ['address', 'group']) {
  test(`${mode} setup waits for explicit final confirmation before sending preferences`, async () => {
    const form = wizard({ mode });
    await form.api[mode]();
    assert.equal(form.state.stage, 'destination');
    assert.equal(form.sent.length, 0);
    form.destination.value = 'chat';
    form.api.show('notifications');
    form.api.show('summary');
    assert.equal(form.sent.length, 0);
    await form.api.save();
    assert.equal(form.sent.length, 1);
    assert.equal(form.sent[0].type, mode + 'Selection');
    assert.equal(form.sent[0].setupPreferences.destination, 'chat');
    assert.equal(form.sent[0].setupPreferences.reminderMinutes, 30);
    assert.equal(form.sent[0].setupPreferences.notifyOnOutageInfoChanges, mode === 'address');
    if (mode === 'address') assert.equal(form.sent[0].lineId, 'line-2');
  });
}

test('Back navigation preserves destination, notification choices and selected line', async () => {
  const form = wizard();
  await form.api.address();
  form.destination.value = 'chat';
  form.api.show('summary');
  form.api.back();
  assert.equal(form.state.stage, 'notifications');
  form.api.back();
  assert.equal(form.state.stage, 'destination');
  form.api.back();
  assert.equal(form.state.stage, 'confirmGroup');
  assert.equal(form.state.selectedLineId, 'line-2');
  assert.equal(form.api.preferences().destination, 'chat');
  assert.equal(form.api.preferences().reminderMinutes, 30);
  assert.equal(form.sent.length, 0);
});

test('Unsupported regions cannot send invisible reminder or house outage preferences', () => {
  const form = wizard({ supported: false });
  const preferences = form.api.preferences();
  assert.equal(preferences.reminderMinutes, 0);
  assert.equal(preferences.notifyOnOutageInfoChanges, false);
  assert.equal(preferences.notifyOnScheduleChanges, true);
});

test('DTEK house notices offer every kind, emergency only, or none', async () => {
  for (const [choice, notify, emergencyOnly, summary] of [
    ['all', true, false, 'Усі: аварійні, стабілізаційні та планові'],
    ['emergency', true, true, 'Лише аварійні'],
    ['off', false, false, 'Не надсилати']]) {
    const form = wizard();
    form.element('setupOutageMode').value = choice;
    const preferences = form.api.preferences();
    assert.equal(preferences.notifyOnOutageInfoChanges, notify, choice);
    assert.equal(preferences.dtekOutageEmergencyOnly, emergencyOnly, choice);
    await form.api.address();
    form.api.summary();
    assert.ok(form.element('setupSummary').children.some(item => item.textContent === summary), choice);
    form.api.show('summary');
    await form.api.save();
    assert.equal(form.sent[0].setupPreferences.dtekOutageEmergencyOnly, emergencyOnly, choice);
  }
  const unsupported = wizard({ supported: false });
  unsupported.element('setupOutageMode').value = 'emergency';
  assert.equal(unsupported.api.preferences().notifyOnOutageInfoChanges, false);
  assert.equal(unsupported.api.preferences().dtekOutageEmergencyOnly, false);
});

test('Legacy and address-only edit links keep their existing immediate selection handoff', async () => {
  for (const search of ['', '?wizard=1&addressOnly=1']) {
    const form = wizard({ search });
    await form.api.address();
    assert.equal(form.sent.length, 1);
    assert.equal(form.sent[0].setupPreferences, undefined);
  }
});

test('Retry uses the frozen submission and locked forms cannot go back', async () => {
  const form = wizard();
  await form.api.address();
  form.api.show('summary');
  const frozen = { type: 'addressSelection', setupPreferences: { destination: 'private', reminderMinutes: 15 } };
  form.state.submissionPayload = frozen;
  form.state.submissionLocked = true;
  form.destination.value = 'chat';
  form.api.back();
  assert.equal(form.state.stage, 'summary');
  await form.api.save();
  assert.equal(form.sent[0], frozen);
});

test('Summary renders address and line as text and clearly identifies external chat handoff', async () => {
  const form = wizard();
  await form.api.address();
  form.destination.value = 'chat';
  form.state.selectedLineLabel = '<b>Друга лінія</b>';
  form.api.summary();
  assert.ok(form.element('setupSummary').children.some(item => item.textContent === '<b>Друга лінія</b>'));
  assert.match(form.element('setupFinishHint').textContent, /поверніться до бота/);
  assert.match(form.element('setupSaveBtn').textContent, /підключити чат/);
});
