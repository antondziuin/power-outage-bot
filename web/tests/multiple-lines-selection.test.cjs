const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const between = (start, end) => source.slice(source.indexOf(start), source.indexOf(end));

function createMultiLineContext(linesResponse) {
  const sentPayloads = [];
  const requests = [];
  let currentLinesResponse = linesResponse;
  const state = {
    regionId: 'kyiv',
    city: '',
    requiresCity: false,
    street: 'вул. Березнева',
    house: '12',
    houseOptions: ['12', '14'],
    stage: 'confirmAddress',
    addressReviewToken: 0,
    addressGroupMode: 'auto',
    autoGroupResolved: false,
    autoGroupKey: '',
    autoGroupLabel: '',
    autoGroupError: '',
    groupKey: '',
    lines: [],
    selectedLineId: '',
    selectedLineLabel: ''
  };

  const linesWrap = {
    hidden: true,
    children: [],
    set innerHTML(value) {
      this.children = [];
    },
    appendChild(element) {
      this.children.push(element);
    }
  };

  const detectedText = {
    textContent: '',
    replaceChildren(...parts) {
      this.children = parts;
      this.textContent = parts.map(part => typeof part === 'string' ? part : part.textContent).join('');
    }
  };
  const addressText = { textContent: '' };
  const confirmBtn = { textContent: '', disabled: false };

  const context = vm.createContext({
    state,
    apiBase: '/api',
    toQuery: value => new URLSearchParams(value).toString(),
    normalizeManualGroupKey: value => String(value || '').trim(),
    normalizeValue: value => String(value || '').trim(),
    formatGroupDropdownLabel: value => `Група ${value}`,
    formatGroupUiValue: value => value.replace(/^GPV/, ''),
    isAddressFormReady: () => true,
    fetchJson: async (url) => {
      requests.push(url);
      return currentLinesResponse;
    },
    sendPayloadToTelegram: async (payload) => {
      sentPayloads.push(payload);
    },
    addressReviewNextBtn: {},
    groupReviewAddressText: addressText,
    groupReviewDetectedText: detectedText,
    groupReviewLinesWrap: linesWrap,
    groupReviewConfirmBtn: confirmBtn,
    groupInput: { value: '' },
    groupDropdown: {},
    houseInput: { value: '12' },
    houseDropdown: {},
    hideDropdown() {},
    hideAllDropdowns() {},
    setStatus() {},
    applyModeVisibility() {},
    updateConfirmState() {},
    buildSelectedAddressLabel: () => 'м. Київ, вул. Березнева, 12',
    tryReadErrorMessage: error => error.message,
    clearGroupSelection() {
      state.lines = [];
      state.selectedLineId = '';
      state.selectedLineLabel = '';
    },
    loadGroups: async () => {},
    document: {
      createElement: (tag) => {
        const el = {
          tagName: tag,
          className: '',
          hidden: false,
          textContent: '',
          children: [],
          attributes: {},
          listeners: {},
          setAttribute(k, v) { this.attributes[k] = v; },
          appendChild(child) { this.children.push(child); },
          addEventListener(event, fn) { this.listeners[event] = fn; },
          click() { if (this.listeners['click']) this.listeners['click'](); }
        };
        return el;
      }
    },
    window: { TelegramWebAppRequest: { authenticationRequired: false } }
  });

  const code = between('const resetAddressReviewFlow =', 'const renderAddressReview =')
    + '\n' + between('const renderLinesSelector =', 'const applyReviewActionsLayout =')
    + '\n' + between('const selectHouse =', 'const selectGroup =')
    + '\n' + between('const openAddressConfirmationStep =', 'const handleConfirmButtonClick =')
    + '\nglobalThis.selectHouse = selectHouse;'
    + '\nglobalThis.openAddress = openAddressConfirmationStep;'
    + '\nglobalThis.open = openGroupConfirmationStep;'
    + '\nglobalThis.renderReview = renderGroupReview;'
    + '\nglobalThis.renderSelector = renderLinesSelector;'
    + '\nglobalThis.manual = enableAddressManualGroupMode;'
    + '\nglobalThis.auto = enableAddressAutoGroupMode;'
    + '\nglobalThis.submit = submitAddressAfterGroupConfirmation;';

  vm.runInContext(code, context);

  return {
    state, context, linesWrap, detectedText, confirmBtn, sentPayloads, requests,
    setResponse(response) { currentLinesResponse = response; }
  };
}

test('A house asks for its line once after address confirmation and sends the selected line', async () => {
  const fixture = createMultiLineContext({
    resolved: true,
    groupKey: 'GPV3.1',
    groupLabel: 'Черга 3.1',
    lines: [
      { id: '1', label: 'Лінія 1', groupKey: 'GPV3.1', groupLabel: 'Черга 3.1' },
      { id: '2', label: 'Лінія 2', groupKey: 'GPV3.2', groupLabel: 'Черга 3.2' }
    ],
    error: ''
  });

  fixture.state.stage = 'form';
  fixture.state.house = '';
  fixture.context.selectHouse(0);
  assert.equal(fixture.state.house, '12');
  assert.equal(fixture.requests.length, 0);
  assert.equal(fixture.linesWrap.hidden, true);

  fixture.context.openAddress();
  assert.equal(fixture.state.stage, 'confirmAddress');
  assert.equal(fixture.requests.length, 0);

  await fixture.context.open();

  assert.equal(fixture.requests.length, 1);
  assert.match(fixture.requests[0], /\/address-group\?/);
  assert.equal(new URL(fixture.requests[0], 'https://example.test').searchParams.get('house'), '12');
  assert.equal(fixture.state.stage, 'confirmGroup');
  assert.equal(fixture.state.autoGroupResolved, true);
  assert.equal(fixture.state.addressGroupMode, 'auto');
  assert.equal(fixture.state.lines.length, 2);
  assert.equal(fixture.state.selectedLineId, '');
  assert.equal(fixture.state.autoGroupKey, '');
  await fixture.context.submit();
  assert.equal(fixture.sentPayloads.length, 0);

  fixture.context.renderReview();
  assert.match(fixture.detectedText.textContent, /Оберіть свою лінію/);
  assert.equal(fixture.linesWrap.hidden, false);
  assert.equal(fixture.linesWrap.children.length, 2);

  // User clicks the second line
  fixture.linesWrap.children[1].click();

  assert.equal(fixture.state.selectedLineId, '2');
  assert.equal(fixture.state.autoGroupKey, 'GPV3.2');
  assert.equal(fixture.state.groupKey, 'GPV3.2');

  // Submit
  await fixture.context.submit();

  assert.equal(fixture.sentPayloads.length, 1);
  const sent = fixture.sentPayloads[0];
  assert.equal(sent.type, 'addressSelection');
  assert.equal(sent.groupKey, 'GPV3.2');
  assert.equal(sent.groupSelectionMode, 'auto');
  assert.equal(sent.lineId, '2');
  assert.equal(sent.lineLabel, 'Лінія 2');
  assert.equal(sent.addressConfirmed, true);
  assert.equal(sent.groupConfirmed, true);
});

test('Rechecking the same address preserves the selected line and refreshes its details', async () => {
  const fixture = createMultiLineContext({
    lines: [
      { id: '1', label: 'Лінія 1', groupKey: 'GPV3.1', groupLabel: 'Група 3.1' },
      { id: '2', label: 'Лінія 2', groupKey: 'GPV3.2', groupLabel: 'Група 3.2' }
    ]
  });

  await fixture.context.open();
  fixture.context.renderReview();
  fixture.linesWrap.children[1].click();

  fixture.context.openAddress();
  fixture.setResponse({
    lines: [
      { id: '1', label: 'Лінія 1', groupKey: 'GPV3.1', groupLabel: 'Група 3.1' },
      { id: '2', label: 'Ввід Б', groupKey: 'GPV4.2', groupLabel: 'Група 4.2' }
    ]
  });
  await fixture.context.open();
  fixture.context.renderReview();

  assert.equal(fixture.state.selectedLineId, '2');
  assert.equal(fixture.state.selectedLineLabel, 'Ввід Б');
  assert.equal(fixture.state.autoGroupKey, 'GPV4.2');
  assert.equal(fixture.state.autoGroupLabel, 'Група 4.2');
  assert.equal(fixture.state.groupKey, 'GPV4.2');
  assert.equal(fixture.linesWrap.children.length, 2);
  assert.equal(fixture.linesWrap.children[1].attributes['aria-pressed'], 'true');

  await fixture.context.submit();
  assert.equal(fixture.sentPayloads[0].lineId, '2');
  assert.equal(fixture.sentPayloads[0].lineLabel, 'Ввід Б');
  assert.equal(fixture.sentPayloads[0].groupKey, 'GPV4.2');
});

test('Selecting another house clears the previous line even when its ID exists at the new address', async () => {
  const fixture = createMultiLineContext({
    lines: [
      { id: '1', label: 'Лінія 1', groupKey: 'GPV3.1', groupLabel: 'Група 3.1' },
      { id: '2', label: 'Лінія 2', groupKey: 'GPV3.2', groupLabel: 'Група 3.2' }
    ]
  });

  await fixture.context.open();
  fixture.context.renderReview();
  fixture.linesWrap.children[1].click();

  fixture.state.stage = 'form';
  fixture.context.selectHouse(1);
  assert.equal(fixture.state.house, '14');
  assert.equal(fixture.state.selectedLineId, '');
  assert.equal(fixture.state.selectedLineLabel, '');
  assert.equal(fixture.state.lines.length, 0);
  assert.equal(fixture.requests.length, 1);

  fixture.setResponse({
    lines: [
      { id: '1', label: 'Новий ввід А', groupKey: 'GPV1.1', groupLabel: 'Група 1.1' },
      { id: '2', label: 'Новий ввід Б', groupKey: 'GPV1.2', groupLabel: 'Група 1.2' }
    ]
  });
  fixture.context.openAddress();
  await fixture.context.open();

  assert.equal(fixture.requests.length, 2);
  assert.equal(fixture.state.selectedLineId, '');
  assert.equal(fixture.state.selectedLineLabel, '');
  assert.equal(fixture.state.autoGroupKey, '');
});

test('A previously automatic single line must be chosen explicitly if another line appears', async () => {
  const first = { id: '1', label: 'Лінія 1', groupKey: 'GPV1.1' };
  const form = createMultiLineContext({ lines: [first] });
  await form.context.open();
  assert.equal(form.state.selectedLineId, '1');

  form.context.openAddress();
  form.setResponse({ lines: [first, { id: '2', label: 'Лінія 2', groupKey: 'GPV2.1' }] });
  await form.context.open();
  form.context.renderReview();
  await form.context.submit();
  assert.equal(form.state.selectedLineId, '');
  assert.equal(form.sentPayloads.length, 0);
  form.linesWrap.children[1].click();
  await form.context.submit();
  assert.equal(form.sentPayloads[0].groupKey, 'GPV2.1');
});

test('Single line resolves directly without showing multiple options', async () => {
  const fixture = createMultiLineContext({
    resolved: true,
    groupKey: 'GPV1.1',
    groupLabel: 'Група 1.1',
    lines: [
      { id: '1', label: 'Лінія 1', groupKey: 'GPV1.1', groupLabel: 'Група 1.1' }
    ],
    error: ''
  });

  await fixture.context.open();

  assert.equal(fixture.state.autoGroupResolved, true);
  assert.equal(fixture.state.lines.length, 1);
  assert.equal(fixture.state.autoGroupKey, 'GPV1.1');

  fixture.context.renderReview();
  assert.equal(fixture.detectedText.textContent, 'Група 1.1');
  assert.equal(fixture.detectedText.children[1].tagName, 'strong');
  assert.equal(fixture.detectedText.children[1].textContent, '1.1');
  assert.equal(fixture.linesWrap.hidden, true);
});

test('Single group review emphasizes only the number and preserves untrusted operator notes as text', async () => {
  const label = 'Черга 18.1 (потребує підтвердження ДТЕК) <em>примітка</em>';
  const form = createMultiLineContext({ resolved: true, groupKey: 'GPV18.1', groupLabel: label, lines: [] });
  await form.context.open();
  form.context.renderReview();
  assert.equal(form.detectedText.textContent, label);
  const [prefix, number, suffix] = form.detectedText.children;
  assert.equal(prefix, 'Черга ');
  assert.equal(number.tagName, 'strong');
  assert.equal(number.textContent, '18.1');
  assert.equal(suffix, ' (потребує підтвердження ДТЕК) <em>примітка</em>');
});

test('Manual group selection never submits or displays the previous line', async () => {
  const form = createMultiLineContext({lines: [
    {id: '1', label: 'Лінія 1', groupKey: 'GPV1.1'},
    {id: '2', label: 'Лінія 2', groupKey: 'GPV1.2'}
  ]});
  await form.context.open();
  form.context.renderReview();
  form.linesWrap.children[1].click();
  await form.context.manual();
  form.context.groupInput.value = 'GPV3.2';
  form.context.renderReview();
  assert.doesNotMatch(form.detectedText.textContent, /Лінія 2/);
  await form.context.submit();
  const [payload] = form.sentPayloads;
  assert.equal(payload.groupSelectionMode, 'manual');
  assert.equal(payload.groupKey, 'GPV3.2');
  assert.equal(payload.lineId, undefined);
  assert.equal(payload.lineLabel, undefined);
});

test('Going back after a manual override never restores a superseded line', async () => {
  const form = createMultiLineContext({lines: [
    {id: '1', label: 'Лінія 1', groupKey: 'GPV1.1'},
    {id: '2', label: 'Лінія 2', groupKey: 'GPV1.2'}
  ]});
  await form.context.open();
  form.context.renderReview();
  form.linesWrap.children[1].click();
  await form.context.manual();
  assert.equal(form.state.selectedLineId, '');
  assert.equal(form.state.selectedLineLabel, '');
  form.context.auto();
  assert.equal(form.state.autoGroupKey, '');
  form.context.openAddress();
  await form.context.open();
  form.context.renderReview();
  assert.equal(form.state.selectedLineId, '');
  assert.match(form.detectedText.textContent, /Оберіть свою лінію/);
  await form.context.submit();
  assert.equal(form.sentPayloads.length, 0);
});

test('Line comparison includes text for the rail, and gives no assurance when a slot is unknown', async () => {
  const fixture = createMultiLineContext({ lines: [
    { id: '1', label: 'Перший ввід', groupKey: 'GPV1.1' },
    { id: '2', label: 'Другий ввід', groupKey: 'GPV2.1' }
  ], comparison: { day: '12.12', slots: {
    'GPV1.1': '0'.repeat(22) + '1122' + '0'.repeat(22),
    'GPV2.1': '0'.repeat(47) + '3'
  } } });
  await fixture.context.open();
  fixture.context.renderReview();
  const [first, second] = fixture.linesWrap.children.map(button => button.children.at(-1));
  assert.match(first.textContent, /12\.12.*Планові 11:00–12:00.*Можливі 12:00–13:00/);
  assert.equal(first.children[0].children.length, 48);
  assert.match(second.textContent, /графіка для порівняння немає/);
  assert.equal(fixture.state.selectedLineId, '');
});

test('Incomplete or ambiguous line data never resolves automatically to the one remaining group', async () => {
  const line = { id: 'a', label: 'Ввід А', groupKey: 'GPV1.1' };
  for (const response of [
    { resolved: false, groupKey: line.groupKey, lines: [line] },
    { resolved: true, groupKey: line.groupKey, lines: [line, { id: 'b', groupKey: '' }] },
    { resolved: true, groupKey: line.groupKey, lines: [line, { id: 'a', groupKey: 'GPV2.1' }] },
    { resolved: true, groupKey: line.groupKey, lines: [line, { groupKey: 'GPV2.1' }] },
    { resolved: true, groupKey: line.groupKey, lines: 'invalid' }
  ]) {
    const form = createMultiLineContext(response);
    await form.context.open();
    assert.equal(form.state.addressGroupMode, 'manual');
    assert.equal(form.state.autoGroupResolved, false);
    await form.context.submit();
    assert.equal(form.sentPayloads.length, 0);
  }
});

test('A result arriving after Back does not focus the old step or change the new address', async () => {
  let resolve;
  const form = createMultiLineContext(new Promise(done => { resolve = done; }));
  const pending = form.context.open();
  form.state.stage = 'form';
  form.state.addressReviewToken++;
  form.context.selectHouse(1);
  resolve({ resolved: true, groupKey: 'GPV1.1' });
  assert.equal(await pending, undefined);
  assert.equal(form.state.stage, 'form');
  assert.equal(form.state.house, '14');
  assert.equal(form.state.autoGroupResolved, false);
});

test('Malformed slot arrays cannot be interpreted as a day without outages', async () => {
  const page = createMultiLineContext({
    lines: [{ id: '1', groupKey: 'GPV1.1' }, { id: '2', groupKey: 'GPV1.2' }],
    comparison: { day: '05.12', slots: { 'GPV1.1': ['1'.repeat(48)] } }
  });
  await page.context.open();
  page.context.renderReview();
  assert.match(page.linesWrap.children[0].children.at(-1).textContent, /графіка для порівняння немає/);
});
