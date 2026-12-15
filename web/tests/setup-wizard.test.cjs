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
    firstExisting: element, document: { querySelector: () => destination, createElement: tag => ({ tag, textContent: '',
      setAttribute(name, value) { this[name] = value; }, addEventListener(name, fn) { this[name] = fn; },
      append(child) { this.child = child; } }) },
    tg: null, setupSaveBtn: element('setupSaveBtn'), groupInput: { value: '2.2' }, addressReviewNextBtn: {},
    isGroupMode: () => state.mode === 'group', isAddressMode: () => state.mode === 'address', isAddressFormReady: () => true,
    normalizeManualGroupKey: value => value ? 'GPV' + value.replace('GPV', '') : '', formatGroupUiValue: value => value,
    formatGroupDropdownLabel: value => value, buildSelectedAddressLabel: () => 'Київ, вул. Прикладна, 12',
    hideAllDropdowns() {}, applyModeVisibility() {}, updateConfirmState() {},
    setStatus: (...values) => statuses.push(values), sendPayloadToTelegram: async payload => sent.push(payload) });
  vm.runInContext(source.match(/^const addressOnlySetup = .*$/m)[0] + '\n'
    + source.match(/^const onboardingEnabled = .*$/m)[0] + '\n'
    + between('function setupCapabilities()', '// A background request')
    + between('const submitGroupModeSelection =', 'const openAddressConfirmationStep =')
    + between('const submitAddressAfterGroupConfirmation =', 'const handleConfirmButtonClick =')
    + '\nglobalThis.api={group:submitGroupModeSelection,address:submitAddressAfterGroupConfirmation,save:saveSetupWizard,preferences:collectSetupPreferences,back:goBackInSetup,summary:renderSetupSummary,show:showSetupStage};', context);
  return { state, groupInput: context.groupInput, element, destination, sent, statuses, api: context.api };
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

test('New address setup defaults to emergency-only notices and explains independent schedule delivery', async () => {
  const html = fs.readFileSync(path.join(__dirname, '../wwwroot/index.html'), 'utf8');
  const modes = html.match(/<select id="setupOutageMode">([\s\S]*?)<\/select>/)[1];
  assert.deepEqual([...modes.matchAll(/<option value="(\w+)" selected>/g)].map(m => m[1]), ['emergency']);
  assert.match(html, /Оновлені графіки надходитимуть і без цієї позначки/);
  const form = wizard();
  await form.api.address();
  form.api.show('notifications');
  form.element('setupScheduleChanges').checked = false;
  form.api.summary();
  const labels = form.element('setupSummary').children.map(child => child.textContent);
  assert.ok(labels.includes('Лише аварійні'));
  assert.ok(labels.includes('Без окремих сповіщень'));
  form.api.show('summary');
  await form.api.save();
  assert.equal(form.sent[0].setupPreferences.notifyOnScheduleChanges, false);
  assert.equal(form.sent[0].setupPreferences.notifyOnOutageInfoChanges, true);
  assert.equal(form.sent[0].setupPreferences.dtekOutageEmergencyOnly, true);
});

test('DTEK house notices offer every kind, emergency only, or none', async () => {
  for (const [choice, notify, emergencyOnly, summary] of [
    ['all', true, false, 'Усі вимкнення'],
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
    form.api.back();
    assert.equal(form.element('setupOutageMode').value, choice);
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
  assert.match(form.element('setupFinishHint').textContent, /підключити чат/);
  assert.equal(form.element('setupSaveBtn').textContent, 'Зберегти');
});

test('Group delivery hides the house by default, allows an alias and never sends it to a private setup', () => {
  const form = wizard();
  form.destination.value = 'chat';
  assert.equal(form.api.preferences().addressDisplay, 'hidden');
  form.element('addressDisplay').value = 'custom';
  form.element('setupAlias').value = '  Наш будинок ';
  assert.equal(form.api.preferences().customAddressText, 'Наш будинок');
  form.api.summary();
  assert.ok(form.element('setupSummary').children.some(item => item.textContent === 'Наш будинок'));
  form.destination.value = 'private';
  assert.equal(form.api.preferences().customAddressText, undefined);
  assert.equal(form.api.preferences().addressDisplay, undefined);
});


test('Summary edit buttons jump to the relevant step without sending or dropping preferences', async () => {
  const form = wizard();
  await form.api.address();
  form.destination.value = 'chat';
  form.api.show('summary');
  form.api.summary();
  const edits = form.element('setupSummary').children.map(item => item.child).filter(Boolean);
  assert.deepEqual(edits.map(button => button.textContent), ['Адреса', 'Група', 'Куди', 'Зміни графіка']);
  for (const [i, stage] of ['form', 'confirmGroup', 'destination', 'notifications'].entries()) {
    edits[i].click();
    assert.equal(form.state.stage, stage);
    assert.equal(form.api.preferences().destination, 'chat');
    assert.equal(form.sent.length, 0);
  }
});

test('A corrected house needs fresh consent to display a name or the full address', async () => {
  for (const choice of ['custom', 'full']) {
    const form = wizard();
    form.destination.value = 'chat';
    await form.api.address();
    form.element('addressDisplay').value = choice;
    form.element('setupAlias').value = 'Будинок 12';
    form.api.show('form');
    await form.api.address();
    assert.equal(form.api.preferences().addressDisplay, choice);
    form.api.show('form');
    form.state.house = '23';
    await form.api.address();
    assert.equal(form.api.preferences().addressDisplay, 'hidden');
    assert.equal(form.element('setupAlias').value, '');
    assert.equal(form.sent.length, 0);
  }
});

test('Switching from address review to group search cannot submit a prior hidden group', async () => {
  const page = wizard();
  await page.api.address();
  page.api.show('summary');
  page.api.show('form');
  page.state.mode = 'group';
  page.groupInput.value = '';
  await page.api.group();
  assert.equal(page.state.stage, 'form');
  assert.equal(page.sent.length, 0);
});

test('First address does not inherit a browser-restored disclosure choice', async () => {
  const page = wizard();
  page.destination.value = 'chat';
  page.element('addressDisplay').value = 'full';
  page.element('setupAlias').value = 'Минуле підключення';
  await page.api.address();
  assert.equal(page.api.preferences().addressDisplay, 'hidden');
  assert.equal(page.element('setupAlias').value, '');
});

test('Saving rejects a bad alias or a hidden summary, even via the native button', async () => {
  for (const alias of ['', 'Адреса\t1', 'a'.repeat(121)]) {
    const page = wizard();
    await page.api.address();
    await page.api.save();
    assert.equal(page.sent.length, 0);
    page.destination.value = 'chat';
    page.element('addressDisplay').value = 'custom';
    page.element('setupAlias').value = alias;
    page.api.show('summary');
    await page.api.save();
    assert.equal(page.sent.length, 0);
    assert.equal(page.state.stage, 'destination');
  }
});
