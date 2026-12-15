const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const scripts = ['schedule-template-core.js', 'post-settings.js']
  .map(file => fs.readFileSync(path.join(__dirname, '..', 'wwwroot', file), 'utf8')).join('\n');
const template = '<!doctype html><html><head></head><body><main><h1>Графік</h1><p>{{address}}</p>{{schedule}}</main></body></html>';

async function form({ settings = {}, extra = {}, editorGrant = false, preferences = { enabled: true }, onSubmit,
  server = true, quietControls = 'multiple', builder = false, status = 200 } = {}) {
  const fields = new Map();
  const sent = [];
  let active, ready, prepared = 0;
  function field(id) {
    if (!fields.has(id)) fields.set(id, {
      id, handlers: {}, value: '', checked: false, style: {}, classList: { add() {}, toggle() {}, remove() {} },
      textContent: '', hidden: false, disabled: false, children: [],
      appendChild(child) { this.children.push(child); }, replaceChildren(...children) { this.children = children; }, append(...children) { this.children.push(...children); },
      focus() { active = id; }, addEventListener(type, f) { this.handlers[type] = f; }
    });
    return fields.get(id);
  }
  function quietRow(index = '') {
    const row = field('quietHoursRow' + index);
    const start = field('quietHoursStart' + index), end = field('quietHoursEnd' + index);
    const remove = field('quietHoursRemove' + index);
    for (const control of [start, end, remove]) {
      control.setAttribute = (key, value) => { control[key] = value; };
      control.options = [];
      control.add = option => control.options.push(option);
    }
    row.querySelectorAll = () => [start, end];
    row.querySelector = () => remove;
    row.cloneNode = () => quietRow(field('quietHoursRows').children.length + 1);
    return row;
  }
  if (quietControls === 'multiple') quietRow();
  const data = {
    addressLabel: 'Приватна адреса', groupKey: 'GPV2.1', destinationLabel: 'Мій чат',
    imageTemplates: [
      { id: 'standard', html: template, previewHtml: '<html><body><p id="dayAddress">Приватна адреса</p></body></html>' },
      { id: 'dark', html: template }
    ],
    settings: { imageTemplateId: 'standard', customImageTemplateHtml: null, showAddressLine: false,
      quietHoursEnabled: false, quietHoursStart: 22, quietHoursEnd: 7, ...settings }, preferences, ...extra
  };
  const url = new URL('https://offline.test/post-settings.html?subscriptionId=fixture');
  if (builder) url.searchParams.set('builder', '1');
  if (editorGrant) url.hash = 'editor=' + 'E'.repeat(43);
  const context = vm.createContext({
    Option: function (text, value) { return { text, value }; },
    URL, URLSearchParams, TextEncoder, clearTimeout, setTimeout(callback, ms) { if (ms !== 400) callback(); },
    document: {
      getElementById(id) {
        if (quietControls === 'none' && id.startsWith('quietHours')) return null;
        if (quietControls === 'single' && /^quietHours(Row|Add|Remove)/.test(id)) return null;
        return field(id);
      },
      createElement: () => ({
        style: {}, handlers: {}, addEventListener(k, f) { this.handlers[k] = f; },
        setAttribute(k, v) { this[k] = v; }, getAttribute(k) { return this[k]; }
      }),
      addEventListener(name, callback) { if (name === 'DOMContentLoaded') ready = callback; },
      querySelectorAll: selector => selector === '.emoji-chips' ? [] : [...fields.values()]
    },
    window: {
      location: url, history: { replaceState() {} }, addEventListener() {},
      Telegram: { WebApp: { ready() {}, expand() {}, sendData(text) { sent.push(JSON.parse(text)); } } },
      TelegramWebAppRequest: {
        usesServerSubmission: server,
        fetch: async route => route === '/api-prefix'
          ? { ok: true, json: async () => ({ apiPrefix: 'api' }) }
          : { ok: status === 200, status, json: async () => data },
        submit: async (_prefix, payload) => { sent.push(payload); return onSubmit ? onSubmit(sent.length) : { status: 'completed' }; }
      },
      TemplateEditorTransfer: { create: () => ({
        prepare() { prepared++; }, openEditor: () => ({ opened: true }), download: () => ({ opened: true })
      }) }
    }
  });
  vm.runInContext(scripts, context);
  ready();
  await new Promise(resolve => setImmediate(resolve));
  if (status === 200) assert.equal(field('settingsForm').style.display, '', field('errorState').textContent);
  else assert.ok(field('errorState').textContent);
  return {
    field, sent, active: () => active, prepared: () => prepared,
    click: id => field(id).handlers.click({ preventDefault() {} }),
    change(id, value) {
      if (typeof value === 'boolean') field(id).checked = value;
      else field(id).value = String(value);
      field(id).handlers.change();
    },
    select(value) { field('imageTemplateId').value = value; field('imageTemplateId').handlers.change(); }
  };
}

test('Only a builder launch opens the loaded template directly and leaves preferences accessible', async () => {
  const settings = await form({ editorGrant: true });
  assert.equal(settings.field('notificationsStep').hidden, false);
  assert.notEqual(settings.active(), 'templateBuilderTitle');

  for (const server of [true, false]) {
    const page = await form({ builder: true, editorGrant: true, server });
    assert.equal(page.active(), 'templateBuilderTitle');
    assert.equal(page.field('appearanceStep').hidden, false);
    assert.equal(page.field('templateBuilderSource').value, template);
    page.click('closeTemplateBuilder');
    assert.equal(page.field('templateBuilderDialog').hidden, true);
    page.click('stepBackBtn');
    assert.equal(page.field('notificationsStep').hidden, false);
    assert.deepEqual(page.sent, []);
  }
});

test('A builder link cannot open a template when settings access fails', async () => {
  for (const status of [401, 404]) {
    const page = await form({ builder: true, status });
    assert.notEqual(page.active(), 'templateBuilderTitle');
    assert.equal(page.field('templateBuilderSource').value, '');
    assert.deepEqual(page.sent, []);
  }
});

test('Direct review validates quiet hours and legacy forms skip the missing preferences step', async () => {
  const page = await form();
  page.field('quietHoursEnabled').checked = true;
  page.field('quietHoursEnd').value = '22';
  page.click('goReview');
  assert.equal(page.active(), 'quietHoursEnd');
  assert.equal(page.field('reviewStep').hidden, true);
  page.field('quietHoursEnd').value = '7';
  page.click('goReview');
  assert.equal(page.active(), 'reviewTitle');
  const legacy = await form({ preferences: null });
  assert.equal(legacy.field('progressNotifications').hidden, true);
  assert.equal(legacy.field('appearanceStep').hidden, false);
});

const quietRanges = [{ start: 22, end: 7 }, { start: 13, end: 15 }];
const withQuietRanges = { quietHoursEnabled: true, quietHoursRanges: quietRanges };
const submittedRanges = page => JSON.parse(JSON.stringify(page.sent[0].settings.quietHoursRanges));

test('Quiet hours load the old pair, add a second range, review and submit after a style reset', async () => {
  for (const quietHoursRanges of [undefined, []]) {
    const page = await form({ settings: { quietHoursEnabled: true, quietHoursRanges } });
    assert.equal(page.field('quietHoursRemove').hidden, true);
    page.click('quietHoursAdd');
    assert.equal(page.active(), 'quietHoursStart2');
    for (const suffix of ['', '2']) {
      assert.equal(page.field('quietHoursRemove' + suffix).hidden, false);
      for (const key of ['Start', 'End']) {
        const select = page.field('quietHours' + key + suffix);
        assert.equal(select.options.length, 24);
        assert.equal(select.options[0].text, '00:00');
        assert.equal(select.options[23].text, '23:00');
        assert.match(select['aria-label'], /діапазон [12]/);
      }
    }
    page.click('goAppearance');
    page.click('presetCompact');
    page.click('resetBtn');
    page.click('goReview');
    assert.ok(page.field('settingsSummary').children.some(node => node.textContent === '22:00–07:00, 13:00–15:00 · весь чат'));
    await page.click('saveBtn');
    assert.deepEqual(submittedRanges(page), quietRanges);
    const s = page.sent[0].settings;
    assert.deepEqual([s.quietHoursEnabled, s.quietHoursStart, s.quietHoursEnd], [true, 22, 7]);
  }
});

test('Quiet hours remove any range and promote the new first pair without reordering', async () => {
  const page = await form({ settings: {
    quietHoursEnabled: true, quietHoursStart: 0, quietHoursEnd: 1,
    quietHoursRanges: [...quietRanges, { start: 23, end: 0 }, { start: 0, end: 1 }]
  } });
  assert.equal(page.field('quietHoursStart').value, '22');
  page.click('quietHoursRemove3');
  assert.equal(page.field('quietHoursStart3').value, '0');
  page.click('quietHoursRemove');
  assert.equal(page.active(), 'quietHoursStart');
  assert.equal(page.field('quietHoursStart').value, '13');
  page.click('quietHoursRemove2');
  assert.equal(page.field('quietHoursRemove').hidden, true);
  assert.equal(page.field('quietHoursRows').children.length, 1);
  await page.click('saveBtn');
  assert.deepEqual(submittedRanges(page), [quietRanges[1]]);
  const s = page.sent[0].settings;
  assert.deepEqual([s.quietHoursStart, s.quietHoursEnd], [13, 15]);
});

test('Quiet hours reject equal and invalid hours, allow overlaps and preserve ranges across the switch', async () => {
  const page = await form({ settings: withQuietRanges });
  for (const bad of [13, 24, '', -1, 4.5]) {
    page.change('quietHoursEnd2', bad);
    await page.click('saveBtn');
    assert.equal(page.sent.length, 0);
    assert.equal(page.active(), 'quietHoursEnd2');
    assert.equal(page.field('quietHoursEnd2')['aria-invalid'], 'true');
  }
  page.change('quietHoursEnabled', false);
  assert.equal(page.field('quietHoursEnd2').disabled, true);
  assert.equal(page.field('quietHoursError').hidden, true);
  page.change('quietHoursEnabled', true);
  assert.equal(page.field('quietHoursEnd2').value, '15');
  page.change('quietHoursStart2', 6);
  page.change('quietHoursEnd2', 9);
  page.change('quietHoursEnabled', false);
  assert.equal(page.field('quietHoursRange').hidden, true);
  await page.click('saveBtn');
  assert.equal(page.sent[0].settings.quietHoursEnabled, false);
  assert.deepEqual(submittedRanges(page), [quietRanges[0], { start: 6, end: 9 }]);
});

test('Quiet hours cap the editor at 12 and preserve every range in a legacy Telegram sendData payload', async () => {
  const page = await form({ server: false, settings: { quietHoursEnabled: true } });
  for (let i = 1; i <= 12; i++) page.click('quietHoursAdd');
  assert.equal(page.field('quietHoursRows').children.length, 12);
  assert.equal(page.field('quietHoursAdd').hidden, true);
  assert.equal(page.field('quietHoursLimit').hidden, false);
  page.click('quietHoursRemove12');
  assert.equal(page.field('quietHoursAdd').hidden, false);
  assert.equal(page.field('quietHoursLimit').hidden, true);
  page.click('quietHoursAdd');
  await page.click('saveBtn');
  assert.equal(submittedRanges(page).length, 12);
  assert.ok(Buffer.byteLength(JSON.stringify(page.sent[0])) <= 4096);
});

test('Quiet hours preserve the cached single-row form and never inject settings into older forms without controls', async () => {
  const cached = await form({ settings: withQuietRanges, quietControls: 'single' });
  cached.change('quietHoursStart', 21);
  await cached.click('saveBtn');
  assert.deepEqual(submittedRanges(cached), [{ start: 21, end: 7 }, quietRanges[1]]);
  const older = await form({ settings: withQuietRanges, preferences: null, quietControls: 'none' });
  await older.click('saveBtn');
  assert.equal(Object.keys(older.sent[0].settings).some(key => key.startsWith('quietHours')), false);
});

test('Quiet hours guard the full UTF-8 sendData payload but keep server submission intact', async () => {
  for (const server of [true, false]) {
    const page = await form({ server, settings: withQuietRanges });
    page.field('headerText').value = 'ї'.repeat(1800);
    await page.click('saveBtn');
    if (!server) {
      assert.equal(page.sent.length, 0);
      assert.match(page.field('saveStatus').textContent, /4 КБ/);
      page.field('headerText').value = '';
      await page.click('saveBtn');
    }
    assert.deepEqual(submittedRanges(page), quietRanges);
  }
});

test('Hidden and renamed addresses are respected in native and custom image examples', async () => {
  const page = await form({ settings: { customImageTemplateHtml: template } });
  page.click('goAppearance');
  const rendered = () => page.field('customImageTemplatePreview').srcdoc;
  for (const id of ['standard', 'custom']) {
    page.field('showAddressLine').checked = false;
    page.select(id);
    assert.doesNotMatch(rendered(), /Приватна адреса|Назва/);
    page.field('showAddressLine').checked = true;
    page.field('customAddressText').value = 'Назва <ЖК>';
    page.field('settingsForm').handlers.input();
    assert.match(rendered(), /Назва &lt;ЖК&gt;/);
    assert.doesNotMatch(rendered(), /Приватна адреса|<ЖК>/);
  }
  page.click('tabClear');
  assert.equal(page.field('sampleImage').hidden, true);
  page.click('tabOutages');
  assert.equal(page.field('sampleImage').hidden, false);
});

test('Browser tools prepare only on demand and a caption edit preserves the externally saved design', async () => {
  for (const open of ['openBrowserTemplateEditor', 'templateBrowserLink', 'downloadSelectedImageTemplate']) {
    const page = await form({ settings: { imageTemplateId: 'custom', customImageTemplateHtml: template } });
    page.click('goAppearance');
    assert.equal(page.prepared(), 0);
    page.field('browserTools').open = true;
    page.field('browserTools').handlers.toggle();
    assert.equal(page.prepared(), 1);
    page.click(open);
    page.field('headerText').value = 'Зміна підпису';
    page.click('goReview');
    await page.click('saveBtn');
    const settings = page.sent[0].settings;
    assert.equal(settings.headerText, 'Зміна підпису');
    assert.equal(Object.hasOwn(settings, 'imageTemplateId'), false);
    assert.equal(Object.hasOwn(settings, 'customImageTemplateHtml'), false);
  }
});

test('A bound form preserves concurrent external updates unless a design was deliberately selected', async () => {
  const untouched = await form({ editorGrant: true });
  await untouched.click('saveBtn');
  assert.equal(Object.hasOwn(untouched.sent[0].settings, 'imageTemplateId'), false);
  assert.equal(Object.hasOwn(untouched.sent[0].settings, 'customImageTemplateHtml'), false);

  const edited = await form({ editorGrant: true });
  edited.click('goAppearance');
  edited.click('openBrowserTemplateEditor');
  edited.select('dark');
  edited.click('goReview');
  await edited.click('saveBtn');
  assert.equal(edited.sent[0].settings.imageTemplateId, 'dark');
});

test('A local design chosen before opening the external editor requires an explicit choice', async () => {
  for (const action of ['keepBotTemplate', 'keepFormTemplate']) {
    const page = await form();
    page.click('goAppearance');
    page.select('dark');
    page.click('openBrowserTemplateEditor');
    page.click('stepNextBtn');
    assert.equal(page.active(), 'editorHint');
    await page.click('saveBtn');
    assert.equal(page.sent.length, 0);
    page.click(action);
    page.click('goReview');
    await page.click('saveBtn');
    assert.equal(page.sent[0].settings.imageTemplateId, action === 'keepBotTemplate' ? undefined : 'dark');
  }
});

test('Closing the constructor keeps a draft and blocks review and submission until applied or discarded', async () => {
  for (const action of ['apply', 'discard']) {
    const page = await form();
    page.click('goAppearance');
    await page.click('openTemplateBuilder');
    page.field('templateBuilderSource').value = template.replace('Графік', 'Чернетка');
    page.field('templateBuilderSource').handlers.input();
    page.click('closeTemplateBuilder');
    page.click('goReview');
    assert.equal(page.active(), 'draftHint');
    await page.click('saveBtn');
    assert.equal(page.sent.length, 0);
    if (action === 'apply') {
      await page.click('openTemplateBuilder');
      assert.match(page.field('templateBuilderSource').value, /Чернетка/);
      page.click('applyTemplateBuilder');
    } else {
      page.click('discardDraft');
    }
    page.click('goReview');
    assert.equal(page.active(), 'reviewTitle');
    await page.click('saveBtn');
    assert.equal(page.sent.length, 1);
    assert.equal(page.sent[0].settings.imageTemplateId, action === 'apply' ? 'custom' : 'standard');
    if (action === 'apply') assert.match(page.sent[0].settings.customImageTemplateHtml, /Чернетка/);
  }
});

test('Keep the bot design works even if the form still has an incomplete custom selection', async () => {
  const page = await form({ editorGrant: true });
  page.click('goAppearance');
  page.select('custom');
  page.click('openBrowserTemplateEditor');
  page.click('keepBotTemplate');
  page.click('goReview');
  assert.equal(page.active(), 'reviewTitle');
  await page.click('saveBtn');
  assert.equal(Object.hasOwn(page.sent[0].settings, 'customImageTemplateHtml'), false);
  assert.equal(Object.hasOwn(page.sent[0].settings, 'imageTemplateId'), false);
});

test('Reopening after choosing the bot design does not reinstate the discarded form choice', async () => {
  const page = await form({ editorGrant: true });
  page.click('goAppearance');
  page.select('dark');
  page.click('openBrowserTemplateEditor');
  page.click('keepBotTemplate');
  page.click('openBrowserTemplateEditor');
  page.click('goReview');
  assert.equal(page.active(), 'reviewTitle');
  await page.click('saveBtn');
  assert.equal(Object.hasOwn(page.sent[0].settings, 'imageTemplateId'), false);
});

test('A late file read cannot undo a subsequent decision to keep the bot design', async () => {
  const page = await form({ editorGrant: true });
  page.click('goAppearance');
  page.select('custom');
  page.click('openBrowserTemplateEditor');
  let release;
  const upload = page.field('customImageTemplateFile').handlers.change({ target: { files: [
    { size: 100, name: 'old.html', text: () => new Promise(resolve => { release = resolve; }) }
  ] } });
  page.click('keepBotTemplate');
  release(template);
  await upload;
  page.click('goReview');
  await page.click('saveBtn');
  assert.equal(Object.hasOwn(page.sent[0].settings, 'imageTemplateId'), false);
});

test('An explicit preset choice after leaving for the editor preserves the bot’s new custom HTML', async () => {
  const page = await form({ editorGrant: true, settings: { imageTemplateId: 'custom', customImageTemplateHtml: template } });
  page.click('goAppearance');
  page.click('openBrowserTemplateEditor');
  page.select('dark');
  page.click('goReview');
  await page.click('saveBtn');
  assert.equal(page.sent[0].settings.imageTemplateId, 'dark');
  assert.equal(Object.hasOwn(page.sent[0].settings, 'customImageTemplateHtml'), false);
});

test('A delayed close event does not tear down the reopened studio', async () => {
  const page = await form();
  page.click('goAppearance');
  await page.click('openTemplateBuilder');
  page.click('closeTemplateBuilder');
  await page.click('openTemplateBuilder');
  const dialog = page.field('templateBuilderDialog');
  dialog.open = true;
  dialog.handlers.close();
  assert.equal(dialog.hidden, false);
});

test('Template validation after a network retry restores the original enabled controls', async () => {
  const page = await form({
    settings: { imageTemplateId: 'custom', customImageTemplateHtml: template },
    onSubmit(attempt) {
      if (attempt === 1) throw new Error('offline');
      if (attempt === 2) throw Object.assign(new Error('Unsupported CSS'), {
        status: 400, code: 'invalid_template', templateNotQueued: true
      });
      return { status: 'completed' };
    }
  });
  page.click('goReview');
  await page.click('saveBtn');
  assert.equal(page.field('imageTemplateId').disabled, true);
  await page.click('saveBtn');
  assert.equal(page.active(), 'appearanceTitle');
  assert.equal(page.field('imageTemplateId').disabled, false);
  assert.equal(page.field('stepNextBtn').disabled, false);
  assert.equal(page.field('saveBtn').textContent, 'Зберегти');
  page.select('standard');
  page.click('goReview');
  await page.click('saveBtn');
  assert.equal(page.sent[2].settings.imageTemplateId, 'standard');
});

test('A failed file import keeps the previous valid custom template usable', async () => {
  const page = await form({ settings: { imageTemplateId: 'custom', customImageTemplateHtml: template } });
  page.click('goAppearance');
  await page.field('customImageTemplateFile').handlers.change({ target: { files: [
    { name: 'broken.html', size: 3, text: async () => 'bad' }
  ] } });
  assert.match(page.field('customImageTemplateStatus').className, /error/);
  page.click('goReview');
  assert.equal(page.active(), 'reviewTitle');
  await page.click('saveBtn');
  assert.equal(page.sent[0].settings.customImageTemplateHtml, template);
});

test('Regional picker saves 12 of 18, protects against an empty selection and resets to all', async () => {
  const keys = Array.from({ length: 18 }, (_, i) => 'GPV' + (i + 1) + '.1');
  const extra = { groupKeys: keys, isAllGroupsSubscription: true, groupKey: '' };
  const page = await form({ settings: { selectedGroupKeys: [] }, extra });
  page.click('goAppearance');
  page.click('pickNone');
  page.click('goReview');
  assert.equal(page.field('groupSelectionError').hidden, false);
  assert.equal(page.field('reviewStep').hidden, true);
  for (const b of page.field('regionalGroups').children.slice(0, 12)) b.handlers.click();
  assert.equal(page.field('selectedCount').textContent, '12 з 18');
  page.click('resetBtn');
  page.click('goReview');
  await page.click('saveBtn');
  assert.deepEqual(Array.from(page.sent[0].settings.selectedGroupKeys), keys.slice(0, 12));
  const next = await form({ settings: page.sent[0].settings, extra });
  assert.equal(next.field('selectedCount').textContent, '12 з 18');
  next.click('goAppearance');
  next.click('pickAll');
  next.click('goReview');
  await next.click('saveBtn');
  assert.equal(next.sent[0].settings.selectedGroupKeys.length, 0);
});

test('Emergency expiry follows the address setting, independent of style resets', async () => {
  const page = await form({ settings: { emergencyDeleteMinutes: 0 },
    preferences: { enabled: true, notifyOnOutageInfoChanges: true },
    extra: { capabilities: { houseOutageNotifications: true } } });
  assert.equal(page.field('emergencyExpiry').hidden, false);
  page.field('emergencyDeleteMinutes').value = '30';
  page.click('goAppearance');
  page.click('resetBtn');
  page.click('goReview');
  await page.click('saveBtn');
  assert.equal(page.sent[0].settings.emergencyDeleteMinutes, 30);
});

test('DTEK highlight shape follows the toggle, saves and reopens without overriding custom defaults', async () => {
  for (const [shape, value] of [['frame', true], ['line', false], ['template', null]]) {
    const page = await form({settings: { imageTemplateId: 'bolt', showScheduleChanges: false, changeFrame: null }});
    page.click('goAppearance');
    assert.equal(page.field('changeShapeOption').hidden, true);
    page.change('showScheduleChanges', true);
    assert.equal(page.field('changeShapeOption').hidden, false);
    if (shape === 'template') page.select('custom');
    page.change('changeShape', shape);
    page.select('bolt');
    page.click('goReview');
    await page.click('saveBtn');
    assert.equal(page.sent[0].settings.changeFrame, value);
    const again = await form({settings: page.sent[0].settings});
    assert.equal(again.field('changeShape').value, value ? 'frame' : 'line');
  }
});

test('change intervals are opt-in, independent of the marker and retained between edits', async () => {
  const page = await form({ settings: { imageTemplateId: 'bolt', showScheduleChanges: false, changeFrame: true, showChangeIntervals: false } });
  page.click('goAppearance');
  assert.equal(page.field('changeIntervalsOption').hidden, true);
  page.change('showScheduleChanges', true);
  assert.equal(page.field('changeIntervalsOption').hidden, false);
  assert.equal(page.field('showChangeIntervals').checked, false);
  page.change('showChangeIntervals', true);
  page.select('radial');
  assert.equal(page.field('changeShapeOption').hidden, true);
  assert.equal(page.field('changeIntervalsOption').hidden, false);
  page.click('goReview');
  await page.click('saveBtn');
  assert.equal(page.sent[0].settings.showChangeIntervals, true);
  const again = await form({ settings: page.sent[0].settings });
  again.click('goAppearance');
  assert.equal(again.field('showChangeIntervals').checked, true);
  again.change('showChangeIntervals', false);
  again.click('goReview');
  await again.click('saveBtn');
  assert.equal(again.sent[0].settings.showChangeIntervals, false);
  assert.equal(again.sent[0].settings.showScheduleChanges, true);
  assert.equal(again.sent[0].settings.changeFrame, true);
});
