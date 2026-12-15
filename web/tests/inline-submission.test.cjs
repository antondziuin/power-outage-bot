const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const read = name => fs.readFileSync(path.join(__dirname, '../wwwroot', name), 'utf8');
const helperSource = read('telegram-request.js');
const appSource = read('app.js');
const postSource = read('schedule-template-core.js') + '\n' + read('post-settings.js');
const launchId = 'AAECAwQFBgcICQoLDA0ODw';
const rawInitData = 'query_id=AAE&user=%7B%22id%22%3A123%7D&auth_date=1792150000&hash=abc';
const signedLaunch = subscriptionId => {
  const exp = Math.floor(Date.now() / 1000) + 900;
  return 'v1.' + Buffer.from(JSON.stringify({ u: 123, s: subscriptionId ? 'subscription' : 'catalog',
    b: subscriptionId || '', iat: exp - 900, exp, n: launchId })).toString('base64url') + '.c2lnbmF0dXJl';
};
const response = (status = 'completed', more = {}, httpStatus = 200) =>
  new Response(JSON.stringify({ submissionId: launchId, status, ...more }), { status: httpStatus });

function browser({ subscriptionId = '', initData = rawInitData, credential = true, responder = () => response() } = {}) {
  const requests = [], events = [], closes = [], legacy = [], timers = [];
  const query = subscriptionId ? '?subscriptionId=' + encodeURIComponent(subscriptionId) : '';
  const pathname = subscriptionId ? '/post-settings.html' : '/';
  const location = { href: 'https://bot.example.test' + pathname + query
    + (credential ? '#launch=' + signedLaunch(subscriptionId) : ''), origin: 'https://bot.example.test', search: query };
  const window = { location, history: { replaceState(_, __, value) { location.href = new URL(value, location.href).href; } },
    Telegram: { WebApp: { initData, ready() {}, expand() {}, close() { closes.push(true); }, sendData(value) { legacy.push(JSON.parse(value)); } } },
    addEventListener() {}, dispatchEvent(event) { events.push(event); } };
  const context = vm.createContext({ window, URL, URLSearchParams, Headers, AbortController, atob, TextEncoder,
    CustomEvent: class { constructor(type, options) { this.type = type; this.detail = options.detail; } },
    setTimeout(callback, ms) {
      if (ms === 1500) { queueMicrotask(callback); return 0; }
      if (ms === 400) { timers.push(callback); return 0; }
      return setTimeout(callback, ms);
    }, clearTimeout,
    fetch: async (url, options) => { requests.push({ url, options }); return responder(url, options, requests.length); } });
  vm.runInContext(helperSource, context);
  return { context, window, requests, events, closes, legacy, timers, helper: window.TelegramWebAppRequest };
}

test('Inline selection posts authenticated signed context and accepts only a completed worker result', async () => {
  const client = browser();
  const launchToken = client.helper.submissionContext().launchToken;
  const result = await client.helper.submit('/custom-api', { type: 'addressSelection', house: '7', userId: 999 });
  assert.equal(result.status, 'completed');
  assert.equal(client.requests.length, 1);
  const { url, options } = client.requests[0];
  assert.equal(url, 'https://bot.example.test/custom-api/submissions');
  assert.equal(options.method, 'POST');
  assert.equal(options.headers.get('X-Telegram-Init-Data'), rawInitData);
  assert.equal(options.headers.get('X-Telegram-Launch'), launchToken);
  const payload = JSON.parse(options.body);
  assert.equal(payload.launchId, launchId);
  assert.equal(payload.launchToken, launchToken);
  assert.equal(payload.house, '7');
});

test('Post appearance submission keeps exact subscription scope in POST and status requests', async () => {
  const client = browser({ subscriptionId: 'owned/exact', responder: (_, __, count) => response(count === 1 ? 'pending' : 'completed') });
  assert.equal(client.helper.submissionContext().launchId, launchId);
  const result = await client.helper.submit('/api', { type: 'postAppearanceSettings', subscriptionId: 'owned/exact', settings: {} });
  assert.equal(result.status, 'completed');
  assert.equal(client.requests[0].url, 'https://bot.example.test/api/submissions?subscriptionId=owned%2Fexact');
  assert.equal(client.requests[1].url, `https://bot.example.test/api/submissions/${launchId}?subscriptionId=owned%2Fexact`);
  assert.equal(client.requests[1].options.method, undefined);
});

test('A queued command stays pending and recheck reads the same command without reposting', async () => {
  let completed = false, pending = 0;
  const client = browser({ responder: () => response(completed ? 'completed' : 'pending') });
  const result = await client.helper.submit('/api', { type: 'groupSelection', groupKey: 'GPV1.1' }, { onPending() { pending++; } });
  assert.equal(result.status, 'pending');
  assert.equal(pending, 30);
  assert.equal(client.requests.length, 31);
  completed = true;
  assert.equal((await client.helper.submit('/api', { groupKey: 'GPV9.9' })).status, 'completed');
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 1);
  assert.equal(client.requests.length, 32);
});

test('An acknowledgement after a normal long-poll wait completes without a manual recheck', async () => {
  let pending = 0;
  const client = browser({ responder: (_, __, count) => response(count < 16 ? 'pending' : 'completed') });
  const result = await client.helper.submit('/api', { type: 'addressSelection' }, { onPending() { pending++; } });
  assert.equal(result.status, 'completed');
  assert.equal(pending, 15);
  assert.equal(client.requests.length, 16);
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 1);
});

test('A failed pending status request stops polling and recheck resumes GET without another POST', async () => {
  const client = browser({ responder: (_, __, count) => {
    if (count === 1) return response('pending');
    if (count === 2) throw new Error('network interrupted');
    return response();
  } });
  await assert.rejects(client.helper.submit('/api', { type: 'addressSelection' }), /network/);
  assert.equal(client.requests.length, 2);
  assert.equal((await client.helper.submit('/api', { type: 'addressSelection' })).status, 'completed');
  assert.equal(client.requests.length, 3);
  assert.equal(client.requests[2].options.method, undefined);
});

test('An expired session during status polling stops immediately and cannot restart the write', async () => {
  const client = browser({ responder: (_, __, count) => count === 1 ? response('pending') : new Response('', { status: 401 }) });
  await assert.rejects(client.helper.submit('/api', { type: 'addressSelection' }), error => error.status === 401);
  await assert.rejects(client.helper.submit('/api', { type: 'addressSelection' }), error => error.status === 401);
  assert.equal(client.requests.length, 2);
  assert.equal(client.events.length, 1);
});

test('A rejected result during polling ends the wait immediately', async () => {
  const client = browser({ responder: (_, __, count) => response(count === 1 ? 'pending' : 'rejected') });
  assert.equal((await client.helper.submit('/api', { type: 'addressSelection' })).status, 'rejected');
  assert.equal(client.requests.length, 2);
});

test('A lost POST reply retries the exact frozen payload with its original signed idempotency key', async () => {
  const client = browser({ responder: (_, __, count) => {
    if (count === 1) throw new Error('network response lost');
    return response();
  } });
  await assert.rejects(client.helper.submit('/api', { type: 'addressSelection', house: '7' }), /network/);
  await client.helper.submit('/api', { type: 'addressSelection', house: '8' });
  assert.equal(client.requests.length, 2);
  assert.equal(client.requests[0].options.body, client.requests[1].options.body);
  assert.equal(JSON.parse(client.requests[1].options.body).house, '7');
});

test('A rejected worker result is terminal and cannot create another command', async () => {
  const client = browser({ responder: () => response('rejected', { message: 'Адреса вже існує.' }) });
  assert.equal((await client.helper.submit('/api', { type: 'addressSelection' })).status, 'rejected');
  assert.equal((await client.helper.submit('/api', { type: 'addressSelection' })).status, 'rejected');
  assert.equal(client.requests.length, 1);
});

test('Inline writes without a signed launch are rejected locally and never use sendData', async () => {
  const client = browser({ credential: false });
  await assert.rejects(client.helper.submit('/api', { type: 'addressSelection' }), error => error.status === 401);
  assert.equal(client.requests.length, 0);
  assert.equal(client.legacy.length, 0);
});

test('A result for another launch is never treated as completion', async () => {
  const client = browser({ responder: () => response('completed', { submissionId: 'another-launch' }) });
  await assert.rejects(client.helper.submit('/api', { type: 'addressSelection' }), /перевірити результат/);
});

function addressForm(client) {
  const statuses = [], fields = [{ disabled: false }];
  const state = { mode: 'address', submitting: false, submissionLocked: false, submissionPayload: null };
  const button = { disabled: false, textContent: '' };
  Object.assign(client.context, {
    state, tg: client.window.Telegram.WebApp, apiBase: '/api',
    document: { querySelectorAll: () => fields }, confirmBtn: button, groupReviewConfirmBtn: button,
    setStatus: (text, error) => statuses.push({ text, error }), updateConfirmState() {}
  });
  vm.runInContext(appSource.slice(appSource.indexOf('const sendPayloadToTelegram ='), appSource.indexOf('const submitGroupModeSelection ='))
    + '\nglobalThis.send=sendPayloadToTelegram;', client.context);
  return { state, fields, button, statuses, send: client.context.send };
}

test('Inline address form does not close while pending and exposes an idempotent recheck', async () => {
  const client = browser({ responder: () => response('pending') });
  const form = addressForm(client);
  await form.send({ type: 'addressSelection', house: '7' });
  assert.equal(client.legacy.length, 0);
  assert.equal(client.closes.length, 0);
  assert.equal(client.timers.length, 0);
  assert.equal(form.fields[0].disabled, true);
  assert.equal(form.state.submissionLocked, true);
  assert.equal(form.button.disabled, false);
  assert.match(form.button.textContent, /Перевірити/);
  assert.match(form.statuses.at(-1).text, /ще обробляє/);
});

test('Inline address form blocks double clicks and closes only after worker acknowledgement', async () => {
  let release;
  const client = browser({ responder: () => new Promise(resolve => { release = resolve; }) });
  const form = addressForm(client);
  const save = form.send({ type: 'addressSelection', house: '7' });
  await form.send({ type: 'addressSelection', house: '8' });
  assert.equal(client.requests.length, 1);
  assert.equal(client.closes.length, 0);
  release(response());
  await save;
  assert.equal(client.legacy.length, 0);
  assert.equal(client.timers.length, 1);
  client.timers[0]();
  assert.equal(client.closes.length, 1);
});

test('A forbidden inline submission never falls back to Telegram sendData', async () => {
  const client = browser({ responder: () => new Response(JSON.stringify({ error: 'Доступ заборонено.' }), { status: 403 }) });
  const form = addressForm(client);
  await form.send({ type: 'addressSelection' });
  assert.equal(client.legacy.length, 0);
  assert.equal(client.closes.length, 0);
  assert.equal(form.fields[0].disabled, true);
  assert.match(form.statuses.at(-1).text, /Відкрийте форму/);
});

function postForm(client) {
  const elements = new Map(), dom = {};
  const element = id => {
    if (!elements.has(id)) elements.set(id, { value: '', checked: true, disabled: false, style: {}, textContent: '', className: '', children: [],
      replaceChildren() { this.children = []; }, append(...items) { this.children.push(...items); },
      classList: { toggle() {} }, handlers: {}, addEventListener(name, handler) { this.handlers[name] = handler; } });
    return elements.get(id);
  };
  client.context.document = { getElementById: element, createElement: () => ({ textContent: '', style: {} }), querySelectorAll: () => [...elements.values()],
    addEventListener(name, handler) { dom[name] = handler; } };
  vm.runInContext(postSource, client.context);
  dom.DOMContentLoaded();
  return { element, save: () => element('saveBtn').handlers.click() };
}

const preferences = { enabled: true, notifyOnScheduleChanges: true, notifyOnOutageInfoChanges: true,
  dtekOutageEmergencyOnly: false, notifyOnRestorationTimeChanges: true, reminderMinutes: 15,
  deleteOldMessageOnScheduleUpdate: false };

function settingsClient({ capabilities = { scheduleReminders: true, houseOutageNotifications: true }, status = 'completed',
  settings = { headerText: 'Наш будинок' }, imageTemplates = [], metadata = {}, legacyResponse = false } = {}) {
  return browser({ subscriptionId: 'owned', responder: url => url.endsWith('/api-prefix')
    ? new Response(JSON.stringify({ apiPrefix: 'api' }))
    : url.includes('/post-settings?') ? new Response(JSON.stringify({ addressLabel: 'Дім', destinationLabel: 'ОСББ',
      settings: legacyResponse ? settings : { imageTemplateId: 'standard', customImageTemplateHtml: null, ...settings },
      preferences, capabilities, imageTemplates, ...metadata })) : response(status) });
}

test('Caption and preference edits omit image fields unknown to an older API', async () => {
  const client = settingsClient({ legacyResponse: true, settings: { headerText: 'Старий підпис' } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  form.element('headerText').value = 'Новий підпис';
  form.element('enabled').checked = false;
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.headerText, 'Новий підпис');
  assert.equal(payload.preferences.enabled, false);
  assert.equal(Object.hasOwn(payload.settings, 'imageTemplateId'), false);
  assert.equal(Object.hasOwn(payload.settings, 'customImageTemplateHtml'), false);
  assert.equal(Object.hasOwn(payload.settings, 'showScheduleChanges'), false);
  assert.equal(Object.hasOwn(payload.settings, 'showChangeIntervals'), false);
});

test('The change toggle previews marks in native designs and saves the selected value', async () => {
  const template = '<!doctype html><html><head></head><body><main>{{schedule}}</main></body></html>';
  const preview = '<!doctype html><html><body><div class="day-slot schedule-preview-change-added"></div>'
    + '<template id="schedule-preview-change-legend"><div class="schedule-change-legend">Зміни</div></template>'
    + '<template id="schedule-preview-change-intervals"><div class="delta-row">+ 17:30–19:30</div></template></body></html>';
  const client = settingsClient({ settings: { showScheduleChanges: false, showChangeIntervals: false },
    imageTemplates: [{ id: 'standard', html: template, previewHtml: preview }] });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  const frame = form.element('customImageTemplatePreview');
  const toggle = form.element('showScheduleChanges');
  assert.equal(toggle.checked, false);
  assert.match(frame.srcdoc, /<template id="schedule-preview-change-legend">/);
  toggle.checked = true;
  toggle.handlers.change();
  assert.match(frame.srcdoc, /class="day-slot schedule-change-added"/);
  assert.match(frame.srcdoc, /<\/div><div class="schedule-change-legend">/);
  assert.doesNotMatch(frame.srcdoc, /class="delta-row"/);
  const intervals = form.element('showChangeIntervals');
  intervals.checked = true;
  intervals.handlers.change();
  assert.match(frame.srcdoc, /class="delta-row">\+ 17:30–19:30/);
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.showScheduleChanges, true);
  assert.equal(payload.settings.showChangeIntervals, true);
});

test('Quiet hours load the saved window, save a changed one and stay out of an older API payload', async () => {
  const client = settingsClient({ settings: { quietHoursEnabled: true, quietHoursStart: 23, quietHoursEnd: 6 } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(form.element('quietHoursEnabled').checked, true);
  assert.equal(form.element('quietHoursStart').value, '23');
  assert.equal(form.element('quietHoursEnd').value, '6');
  form.element('quietHoursStart').value = '21';
  form.element('quietHoursStart').handlers.change();
  await form.save();
  const settings = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings;
  assert.deepEqual([settings.quietHoursEnabled, settings.quietHoursStart, settings.quietHoursEnd], [true, 21, 6]);

  const legacy = settingsClient({ legacyResponse: true, settings: { headerText: 'Підпис' } });
  const old = postForm(legacy);
  await new Promise(resolve => setImmediate(resolve));
  old.element('headerText').value = 'Оновлено';
  await old.save();
  const omitted = JSON.parse(legacy.requests.find(item => item.options.method === 'POST').options.body).settings;
  assert.equal(Object.hasOwn(omitted, 'quietHoursEnabled'), false);
});

for (const id of ['radial', 'custom']) {
  test('An older API can retain an active ' + id + ' design without exposing its uploaded file', async () => {
    const client = settingsClient({ legacyResponse: true, settings: { imageTemplateId: id, headerText: 'Підпис' } });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    form.element('headerText').value = 'Оновлено';
    await form.save();
    const settings = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings;
    assert.equal(settings.imageTemplateId, id);
    assert.equal(settings.headerText, 'Оновлено');
    assert.equal(Object.hasOwn(settings, 'customImageTemplateHtml'), false);
  });
}

for (const id of ['standard', 'dark']) {
  test('An explicit ' + id + ' selection is sent while an unknown saved upload remains omitted', async () => {
    const client = settingsClient({ legacyResponse: true });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    form.element('imageTemplateId').value = id;
    form.element('imageTemplateId').handlers.change();
    await form.save();
    const settings = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings;
    assert.equal(settings.imageTemplateId, id);
    assert.equal(Object.hasOwn(settings, 'customImageTemplateHtml'), false);
  });
}

test('An explicit reset sends the default image settings even with an older API', async () => {
  const client = settingsClient({ legacyResponse: true });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  form.element('resetBtn').handlers.click();
  await form.save();
  const settings = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings;
  assert.equal(settings.imageTemplateId, 'standard');
  assert.equal(settings.customImageTemplateHtml, null);
  assert.equal(settings.showScheduleChanges, false);
});

test('A new upload explicitly supplies both image fields even with an older API', async () => {
  const client = settingsClient({ legacyResponse: true });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  const html = '<!doctype html><html><body><main>{{schedule}}</main></body></html>';
  await form.element('customImageTemplateFile').handlers.change({ target: { files: [{
    name: 'custom.html', size: html.length, text: async () => html
  }] } });
  await form.save();
  const settings = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings;
  assert.equal(settings.imageTemplateId, 'custom');
  assert.equal(settings.customImageTemplateHtml, html);
});

for (const [id, label] of [['minimal', 'Світлий мінімалізм'], ['dark', 'Темний'],
  ['contrast', 'Високий контраст'], ['compact', 'Компактна таблиця']]) {
  test('The built-in ' + id + ' design previews catalog HTML and saves its own identity', async () => {
    const layout = id === 'compact' ? 'standard' : 'numeric';
    const html = '<!doctype html><html><head><style>body{background:#123456}</style></head>'
      + '<body data-schedule-layout="' + layout + '"><main><h1>Catalog ' + id + '</h1>{{schedule}}</main></body></html>';
    const client = settingsClient({ settings: { imageTemplateId: id, headerText: 'Наш будинок' },
      imageTemplates: [{ id, label, description: 'Опис ' + id, html }] });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(form.element('imageTemplateId').value, id);
    assert.equal(form.element('imageTemplatePreview').hidden, true);
    assert.equal(form.element('customImageTemplatePreview').hidden, false);
    assert.equal(form.element('customImageTemplateControls').hidden, true);
    assert.equal(form.element('imageTemplateDescription').textContent, 'Опис ' + id);
    const preview = form.element('customImageTemplatePreview').srcdoc;
    assert.match(preview, new RegExp('Catalog ' + id));
    assert.match(preview, /background:#123456/);
    assert.match(preview, /script-src 'none'/);
    assert.doesNotMatch(preview, /schedule-state-(?:first|second|mfirst|msecond|nmfirst|nmsecond|unknown)/);
    const slots = [...preview.matchAll(/class="schedule-slot schedule-state-(\w+)"><span class="schedule-time">(\d{2}):00/g)];
    for (const [, state, label] of slots) {
      const cycleHour = Number(label) % 10;
      assert.equal(state, cycleHour < 4 ? 'no' : cycleHour < 6 ? 'maybe' : 'yes');
    }
    assert.equal((preview.match(/class="schedule-slot /g) || []).length, 288);
    assert.match(preview, /6\.2/);
    assert.match(preview.replace(/<[^>]*>/g, ''), /23:00/);
    assert.doesNotMatch(preview, /\{\{schedule\}\}/);
    if (id === 'compact') assert.match(preview, /<th class="schedule-corner"><span class="schedule-corner-labels"><span class="schedule-corner-group">Група<\/span><span class="schedule-corner-separator"> \/ <\/span><span class="schedule-corner-time">час<\/span><\/span><\/th><th scope="col" class="schedule-hour">00:00<\/th>/);
    else assert.doesNotMatch(preview, /<th class="schedule-corner"><span class="schedule-corner-labels"><span class="schedule-corner-group">Група<\/span><span class="schedule-corner-separator"> \/ <\/span><span class="schedule-corner-time">час<\/span><\/span><\/th><th scope="col" class="schedule-hour">00:00<\/th>/);
    form.element('presetCompact').handlers.click();
    assert.equal(form.element('imageTemplateId').value, id);
    form.element('stepNextBtn').handlers.click();
    form.element('stepNextBtn').handlers.click();
    assert.ok(form.element('settingsSummary').children.some(child => child.textContent === label));
    await form.save();
    const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
    assert.equal(payload.settings.imageTemplateId, id);
    assert.equal(payload.settings.customImageTemplateHtml, null);
    assert.equal(payload.settings.headerText, 'Наш будинок');
  });

  test('The built-in ' + id + ' design previews one group as 24 hour cells and retains uploaded HTML', async () => {
    const customImageTemplateHtml = '<!doctype html><html><body><main>{{schedule}}</main></body></html>';
    const columns = id === 'compact' ? 6 : 4;
    const html = '<!doctype html><html><head><style>.schedule-grid{display:grid;grid-template-columns:repeat(' + columns + ',minmax(0,1fr))}</style></head>'
      + '<body data-schedule-layout="numeric"><main><h1>{{group}}</h1><p>{{address}}</p>{{schedule}}</main></body></html>';
    const client = settingsClient({ settings: { imageTemplateId: id, customImageTemplateHtml },
      imageTemplates: [{ id, label, html }],
      metadata: { isAllGroupsSubscription: false, groupKey: 'GPV2.2', groupLabel: 'Група <2.2>', addressLabel: 'ЖК <Сонце>' } });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    const preview = form.element('customImageTemplatePreview').srcdoc;
    assert.equal((preview.match(/class="schedule-slot /g) || []).length, 24);
    assert.match(preview, /class="schedule-grid"/);
    assert.ok(preview.includes('grid-template-columns:repeat(' + columns + ',minmax(0,1fr))'));
    assert.doesNotMatch(preview, /class="schedule-table"/);
    assert.match(preview.replace(/<[^>]*>/g, ''), /23:00/);
    assert.match(preview, /Група &lt;2\.2&gt;/);
    assert.match(preview, /ЖК &lt;Сонце&gt;/);
    assert.equal(form.element('customImageTemplatePreview').style.height, id === 'compact' ? '720px' : '900px');
    assert.match(form.element('imageTemplateDescription').textContent,
      id === 'compact' ? /по шість в ряд/ : /по чотири в ряд/);
    await form.save();
    const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
    assert.equal(payload.settings.imageTemplateId, id);
    assert.equal(payload.settings.customImageTemplateHtml, customImageTemplateHtml);
  });
}

for (const id of ['standard', 'numeric']) {
  test('The native ' + id + ' design shows its complete production preview and retains its identity', async () => {
    const html = '<!doctype html><html><body data-schedule-layout="numeric"><main>Editable export{{schedule}}</main></body></html>';
    const previewHtml = '<!doctype html><html><body class="day-template"><main>Native ' + id + '<div class="day-grid">'
      + Array.from({ length: 24 }, (_, hour) => '<div class="day-slot">' + String(hour).padStart(2, '0') + ':00</div>').join('')
      + '</div></main></body></html>';
    const client = settingsClient({ settings: { imageTemplateId: id }, imageTemplates: [{ id, html, previewHtml,
      previewWidth: 860, previewHeight: 930, description: 'Оригінальний дизайн' }],
      metadata: { isAllGroupsSubscription: false, groupKey: 'GPV2.2' } });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    const frame = form.element('customImageTemplatePreview');
    assert.equal(frame.hidden, false);
    assert.equal(form.element('imageTemplatePreview').hidden, true);
    assert.equal(frame.style.width, '860px');
    assert.equal(frame.style.height, '930px');
    assert.match(frame.srcdoc, /Native /);
    assert.match(frame.srcdoc, /23:00/);
    assert.match(frame.srcdoc, /script-src 'none'/);
    assert.doesNotMatch(frame.srcdoc, /Editable export|class="schedule-table"/);
    assert.equal((frame.srcdoc.match(/class="day-slot"/g) || []).length, 24);
    await form.save();
    assert.equal(JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings.imageTemplateId, id);
  });
}

// The standard design is the one Kyiv Digital; the old separate variant stays only where it is already in use.
for (const [allGroups, saved, offered] of [[false, 'standard', false], [false, 'numeric', true], [true, 'standard', false], [true, 'numeric', true]]) {
  test('The old Kyiv Digital variant is ' + (offered ? 'kept' : 'hidden') + ' for ' + (allGroups ? 'a region' : 'an address')
    + ' that uses ' + saved, async () => {
    const client = settingsClient({ settings: { imageTemplateId: saved },
      metadata: { isAllGroupsSubscription: allGroups, groupKey: allGroups ? '' : 'GPV2.2' } });
    const form = postForm(client);
    const options = ['standard', 'numeric', 'minimal'].map(value => ({ value, hidden: false, disabled: false }));
    form.element('imageTemplateId').options = options;
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(form.element('imageTemplateId').value, saved);
    const numeric = options.find(option => option.value === 'numeric');
    assert.equal(numeric.hidden, !offered);
    assert.equal(numeric.disabled, !offered);
    assert.equal(options.filter(option => option.value !== 'numeric').some(option => option.hidden), false);
  });
}

for (const [id, label, expectedClass] of [
  ['timeline', 'Часові смуги', 'schedule-timeline'],
  ['agenda', 'Список інтервалів', 'schedule-intervals'],
  ['radial', 'Радіальний графік', 'schedule-radial-chart'],
  ['mosaic', 'Мозаїка годин', 'schedule-mosaic']
]) {
  for (const allGroups of [true, false]) {
    test('Concept design ' + id + ' previews and saves for ' + (allGroups ? 'region' : 'one address/group'), async () => {
      const customImageTemplateHtml = '<!doctype html><html><body><main>{{schedule}}</main></body></html>';
      const html = '<!doctype html><html><head><style>body{background:#123456}</style></head><body data-schedule-layout="'
        + id + '"><main><h1>{{group}}</h1><p>{{address}}</p>{{schedule}}</main></body></html>';
      const client = settingsClient({ settings: { imageTemplateId: id, customImageTemplateHtml },
        imageTemplates: [{ id, label, description: 'Опис ' + id, html }],
        metadata: { isAllGroupsSubscription: allGroups, groupKey: 'GPV2.2', groupLabel: 'Група <2.2>', addressLabel: 'ЖК <Сонце>' } });
      const form = postForm(client);
      await new Promise(resolve => setImmediate(resolve));
      const preview = form.element('customImageTemplatePreview').srcdoc;
      assert.equal(form.element('imageTemplateId').value, id);
      assert.equal(form.element('customImageTemplatePreview').style.width, '1120px');
      assert.equal(form.element('customImageTemplateControls').hidden, true);
      assert.match(preview, /background:#123456/);
      assert.match(preview, /script-src 'none'/);
      assert.ok(preview.includes('schedule-' + id + ' schedule-' + (allGroups ? 'regional' : 'individual')));
      assert.equal((preview.match(new RegExp('class="' + expectedClass + '"', 'g')) || []).length, allGroups ? 12 : 1);
      assert.equal((preview.match(/class="schedule-group-title"/g) || []).length, allGroups ? 12 : 1);
      assert.doesNotMatch(preview, /class="schedule-table"|class="schedule-grid"|\{\{schedule\}\}/);
      if (allGroups) {
        assert.match(preview, /Група 6\.2/);
        assert.doesNotMatch(preview, /class="schedule-summary"/);
      } else {
        assert.match(preview, /Група &lt;2\.2&gt;/);
        assert.match(preview, /ЖК &lt;Сонце&gt;/);
        assert.match(preview, /class="schedule-summary"/);
        assert.equal((preview.match(/class="summary-item summary-/g) || []).length, 4);
        assert.ok(preview.indexOf('class="schedule-summary"') < preview.indexOf('class="schedule-groups"'));
        assert.match(preview, /<strong class="summary-value">/);
      }
      const plain = preview.replace(/<[^>]*>/g, '');
      assert.match(plain, id === 'agenda' ? /20:00–24:00/ : /23:00|23:30/);
      if (id === 'timeline') {
        assert.equal((preview.match(/class="schedule-segment /g) || []).length, allGroups ? 576 : 96);
        assert.equal((preview.match(/class="timeline-hour"/g) || []).length, allGroups ? 0 : 24);
        assert.match(preview, /23:30–24:00/);
      } else if (id === 'agenda') {
        assert.doesNotMatch(preview, /class="schedule-interval schedule-state-unknown"/);
        assert.match(plain, /24:00/);
        assert.match(plain, /Можливе відключення/);
        const groupRows = [...preview.matchAll(/<div class="schedule-intervals">([\s\S]*?)<\/div><\/section>/g)];
        assert.equal(groupRows.length, allGroups ? 12 : 1);
        for (const [, rows] of groupRows) {
          const ranges = [...rows.matchAll(/class="interval-range">(\d{2}):(\d{2})–(\d{2}):(\d{2})<\/strong>/g)];
          let previousEnd = 0;
          for (const [, fromHour, fromMinute, toHour, toMinute] of ranges) {
            const start = Number(fromHour) * 60 + Number(fromMinute);
            const end = Number(toHour) * 60 + Number(toMinute);
            assert.equal(start, previousEnd);
            assert.ok(end > start);
            previousEnd = end;
          }
          assert.equal(previousEnd, 1440);
        }
        assert.doesNotMatch(preview, /0 год 30 хв/);
        assert.match(preview, /class="interval-duration">4 год<\/span>/);
        assert.match(preview, /class="interval-duration">2 год<\/span>/);
      } else if (id === 'radial') {
        assert.equal((preview.match(/class="radial-dial"/g) || []).length, allGroups ? 12 : 1);
        assert.equal((preview.match(/class="radial-ring radial-ring-inner"/g) || []).length, allGroups ? 12 : 1);
        assert.equal((preview.match(/class="radial-ring radial-ring-outer"/g) || []).length, allGroups ? 12 : 1);
        assert.equal((preview.match(/class="radial-segment /g) || []).length, allGroups ? 576 : 48);
        assert.equal((preview.match(/class="radial-hour-label"/g) || []).length, allGroups ? 288 : 24);
        assert.match(preview, /viewBox="0 0 700 700"/);
        assert.doesNotMatch(preview, /stroke-dasharray="2 2"/);
        assert.match(preview, /23:30–24:00/);
        const rings = [...preview.matchAll(/<g class="radial-ring radial-ring-(inner|outer)">([\s\S]*?)<\/g>/g)];
        for (const [, ring, contents] of rings) {
          const hourLabels = [...contents.matchAll(/class="radial-hour-label"[^>]*>(\d{2})<\/text>/g)].map(match => match[1]);
          assert.deepEqual(hourLabels, Array.from({ length: 12 }, (_, index) => String(index + (ring === 'outer' ? 12 : 0)).padStart(2, '0')));
          assert.equal((contents.match(/class="radial-segment /g) || []).length, 24);
        }
      } else {
        assert.equal((preview.match(/class="schedule-slot /g) || []).length, allGroups ? 288 : 24);
        assert.doesNotMatch(preview, /schedule-state-nmsecond|schedule-time-half-left/);
        assert.equal((preview.match(/class="slot-caption"/g) || []).length, allGroups ? 288 : 24);
        assert.match(preview, /Немає світла/);
        assert.match(preview, /Можливе відключення/);
        assert.match(preview, /Є світло/);
      }
      form.element('presetCompact').handlers.click();
      assert.equal(form.element('imageTemplateId').value, id);
      form.element('stepNextBtn').handlers.click(); form.element('stepNextBtn').handlers.click();
      assert.ok(form.element('settingsSummary').children.some(child => child.textContent === label));
      await form.save();
      const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
      assert.equal(payload.settings.imageTemplateId, id);
      assert.equal(payload.settings.customImageTemplateHtml, customImageTemplateHtml);
    });
  }
}

test('A saved splitday preset migrates to the radial choice and keeps unrelated uploaded HTML', async () => {
  const customImageTemplateHtml = '<!doctype html><html><body><main>{{schedule}}</main></body></html>';
  const client = settingsClient({ settings: { imageTemplateId: 'splitday', customImageTemplateHtml },
    imageTemplates: [{ id: 'radial', label: 'Радіальний графік',
      html: '<!doctype html><html><body data-schedule-layout="radial"><main>{{schedule}}</main></body></html>' }],
    metadata: { isAllGroupsSubscription: false, groupKey: 'GPV2.2' } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(form.element('imageTemplateId').value, 'radial');
  assert.match(form.element('customImageTemplatePreview').srcdoc, /class="radial-ring radial-ring-inner"/);
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.imageTemplateId, 'radial');
  assert.equal(payload.settings.customImageTemplateHtml, customImageTemplateHtml);
});

test('A saved custom splitday layout retains the original two-panel preview', async () => {
  const customImageTemplateHtml = '<!doctype html><html><body data-schedule-layout="splitday"><main>{{schedule}}</main></body></html>';
  const client = settingsClient({ settings: { imageTemplateId: 'custom', customImageTemplateHtml },
    metadata: { isAllGroupsSubscription: false, groupKey: 'GPV2.2' } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  const preview = form.element('customImageTemplatePreview').srcdoc;
  assert.equal(form.element('imageTemplateId').value, 'custom');
  assert.equal((preview.match(/class="schedule-daypart"/g) || []).length, 2);
  assert.equal((preview.match(/class="schedule-slot /g) || []).length, 24);
  // Only the CSS-hidden state icons of each slot; no radial rings for the two-panel layout.
  assert.doesNotMatch(preview, /<svg(?! class="schedule-icon)/);
  await form.save();
  assert.equal(JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings.customImageTemplateHtml, customImageTemplateHtml);
});

test('A custom radial document produces trusted rings without adding SVG to the uploaded source', async () => {
  const customImageTemplateHtml = '<!doctype html><html><body data-schedule-layout="radial"><main>{{schedule}}</main></body></html>';
  const client = settingsClient({ metadata: { isAllGroupsSubscription: false, groupKey: 'GPV2.2' } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  form.element('imageTemplateId').value = 'custom';
  await form.element('customImageTemplateFile').handlers.change({ target: { files: [{
    name: 'radial.html', size: customImageTemplateHtml.length, text: async () => customImageTemplateHtml
  }] } });
  assert.equal((form.element('customImageTemplatePreview').srcdoc.match(/class="radial-segment /g) || []).length, 48);
  await form.save();
  const html = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings.customImageTemplateHtml;
  assert.equal(html, customImageTemplateHtml);
  assert.doesNotMatch(html, /<svg/);
});

test('Concept previews use the known group label when no group key is available', async () => {
  for (const id of ['timeline', 'agenda', 'radial', 'mosaic']) {
    for (const [groupLabel, expectedTitle] of [['Група <5.1>', 'Група &lt;5.1&gt;'], ['', 'Обрана група']]) {
      const client = settingsClient({ settings: { imageTemplateId: id },
        imageTemplates: [{ id, html: '<!doctype html><html><body data-schedule-layout="' + id
          + '"><main><h1>{{group}}</h1>{{schedule}}</main></body></html>' }],
        metadata: { isAllGroupsSubscription: false, groupKey: '', groupLabel, addressLabel: '' } });
      const form = postForm(client);
      await new Promise(resolve => setImmediate(resolve));
      const preview = form.element('customImageTemplatePreview').srcdoc;
      assert.ok(preview.includes('<h2 class="schedule-group-title">' + expectedTitle + '</h2>'));
      assert.doesNotMatch(preview, /Група Група|Група 2\.2/);
    }
  }
});

test('Concept previews keep group-only subscriptions free of an invented address', async () => {
  for (const id of ['timeline', 'agenda', 'radial', 'mosaic']) {
    const client = settingsClient({ settings: { imageTemplateId: id },
      imageTemplates: [{ id, html: '<!doctype html><html><body data-schedule-layout="' + id
        + '"><main><h1>{{group}}</h1><p class="address">{{address}}</p>{{schedule}}</main></body></html>' }],
      metadata: { isAllGroupsSubscription: false, groupKey: 'GPV2.2', groupLabel: 'Група 2.2', addressLabel: '' } });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    const preview = form.element('customImageTemplatePreview').srcdoc;
    assert.match(preview, /<p class="address"><\/p>/);
    assert.doesNotMatch(preview, /Приклад адреси/);
    assert.match(preview, /Група 2\.2/);
  }
});

for (const [allGroups, expectedSlots] of [[true, 288], [false, 24]]) {
  test('The explicit subscription type controls image preview when the group key is missing or stale: ' + allGroups, async () => {
    const client = settingsClient({ settings: { imageTemplateId: 'dark' },
      imageTemplates: [{ id: 'dark', html: '<!doctype html><html><body><main>{{schedule}}</main></body></html>' }],
      metadata: { isAllGroupsSubscription: allGroups, groupKey: allGroups ? 'GPV2.2' : '' } });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    assert.equal((form.element('customImageTemplatePreview').srcdoc.match(/class="schedule-slot /g) || []).length, expectedSlots);
  });
}

test('A missing catalog keeps a saved built-in choice and explains the unavailable preview', async () => {
  const client = settingsClient({ settings: { imageTemplateId: 'dark' } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(form.element('imageTemplateId').value, 'dark');
  assert.equal(form.element('customImageTemplatePreview').hidden, true);
  assert.match(form.element('imageTemplatePreview').children[0].textContent, /недоступний/);
  await form.save();
  assert.equal(JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings.imageTemplateId, 'dark');
});

test('Image layout selection belongs to its own publication and caption presets preserve it', async () => {
  const client = settingsClient({ settings: { imageTemplateId: 'numeric', headerText: 'Обласний графік' },
    imageTemplates: [{ id: 'numeric', html: '<!doctype html><html><body data-schedule-layout="numeric"><main>{{schedule}}</main></body></html>' }] });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(form.element('imageTemplateId').value, 'numeric');
  const preview = form.element('customImageTemplatePreview').srcdoc;
  assert.equal((preview.match(/class="schedule-slot /g) || []).length, 288);
  assert.match(preview, /23:00/);
  form.element('presetCompact').handlers.click();
  assert.equal(form.element('imageTemplateId').value, 'numeric');
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.imageTemplateId, 'numeric');
  assert.equal(payload.settings.customImageTemplateHtml, null);
});

test('Uploading a declarative HTML file preserves its design and submits its full markup', async () => {
  const client = settingsClient();
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  const text = '<!doctype html><html><head><style>.schedule-state-no{background:#aabbcc}</style></head>'
    + '<body data-schedule-layout="numeric"><main><h1>Мій графік</h1>{{schedule}}</main></body></html>';
  await form.element('customImageTemplateFile').handlers.change({ target: {
    files: [{ name: 'мій-графік.html', size: Buffer.byteLength(text), text: async () => text }]
  } });
  assert.equal(form.element('imageTemplateId').value, 'custom');
  assert.equal(form.element('customImageTemplateControls').hidden, false);
  assert.match(form.element('customImageTemplateStatus').textContent, /мій-графік.html/);
  assert.match(form.element('customImageTemplatePreview').srcdoc, /background:#aabbcc/);
  assert.match(form.element('customImageTemplatePreview').srcdoc, /schedule-slot schedule-state-no/);
  assert.match(form.element('customImageTemplatePreview').srcdoc, /script-src 'none'/);
  form.element('presetList').handlers.click();
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.imageTemplateId, 'custom');
  assert.equal(payload.settings.multilineIntervals, true);
  assert.equal(payload.settings.customImageTemplateHtml, text);
});

test('Saved custom HTML survives reopening and editing only the caption', async () => {
  const customImageTemplateHtml = '<!doctype html><html><head><style>body{background:#111111}</style></head><body><main>{{schedule}}</main></body></html>';
  const client = settingsClient({ settings: { imageTemplateId: 'custom', customImageTemplateHtml } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  form.element('headerText').value = 'Змінений підпис';
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.imageTemplateId, 'custom');
  assert.equal(payload.settings.customImageTemplateHtml, customImageTemplateHtml);
  assert.equal(payload.settings.headerText, 'Змінений підпис');
});

test('Invalid or active HTML uploads explain the error and cannot submit an incomplete template', async () => {
  for (const [text, size] of [
    ['not html', 8], ['<html><body>missing marker</body></html>', 40],
    ['<!doctype html><html><body><main>{{schedule}}</main><script>alert(1)</script></body></html>', 110],
    ['<!doctype html><html><body onload="alert(1)"><main>{{schedule}}</main></body></html>', 100],
    ['<!doctype html><html><body><main>{{schedule}}</main><img src="https://example.org/x"></body></html>', 120],
    ['<!doctype html><html><body data-schedule-layout="radial"><main>{{schedule}}</main><svg><path d="M0 0"/></svg></body></html>', 140],
    ['<html><body>{{schedule}}</body></html>', 262145]]) {
    const client = settingsClient();
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    form.element('imageTemplateId').value = 'custom';
    await form.element('customImageTemplateFile').handlers.change({ target: {
      files: [{ name: 'bad.html', size, text: async () => text }]
    } });
    assert.match(form.element('customImageTemplateStatus').className, /error/);
    assert.ok(form.element('customImageTemplateStatus').textContent.length > 0);
    await form.save();
    assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 0);
    assert.equal(form.element('appearanceStep').hidden, false);
  }
});

test('The visual constructor creates custom HTML with escaped user text and selected colors', async () => {
  const client = settingsClient();
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  form.element('templateBuilderOff').value = '#445566';
  form.element('templateBuilderHeading').value = 'ЖК <Сонце>';
  form.element('buildImageTemplate').handlers.click();
  assert.equal(form.element('imageTemplateId').value, 'custom');
  assert.match(form.element('customImageTemplatePreview').srcdoc, /#445566/);
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.imageTemplateId, 'custom');
  assert.match(payload.settings.customImageTemplateHtml, /{{schedule}}/);
  assert.match(payload.settings.customImageTemplateHtml, /ЖК &lt;Сонце&gt;/);
  assert.doesNotMatch(payload.settings.customImageTemplateHtml, /<script/i);
});

for (const newerChoice of ['numeric', 'dark', 'reset', 'builder', 'newer file']) {
  test('A pending HTML read cannot overwrite a later ' + newerChoice + ' choice', async () => {
    const client = settingsClient();
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    const olderHtml = '<!doctype html><html><body><main><h1>Older</h1>{{schedule}}</main></body></html>';
    const newerHtml = olderHtml.replace('Older', 'Newer');
    let finishOlder;
    const pending = form.element('customImageTemplateFile').handlers.change({ target: {
      files: [{ name: 'older.html', size: olderHtml.length, text: () => new Promise(resolve => { finishOlder = resolve; }) }]
    } });
    if (newerChoice === 'numeric' || newerChoice === 'dark') {
      form.element('imageTemplateId').value = newerChoice;
      form.element('imageTemplateId').handlers.change();
    } else if (newerChoice === 'reset') {
      form.element('resetBtn').handlers.click();
    } else if (newerChoice === 'builder') {
      form.element('templateBuilderHeading').value = 'Newer constructor';
      form.element('buildImageTemplate').handlers.click();
    } else {
      await form.element('customImageTemplateFile').handlers.change({ target: {
        files: [{ name: 'newer.html', size: newerHtml.length, text: async () => newerHtml }]
      } });
    }
    finishOlder(olderHtml);
    await pending;
    await form.save();
    const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
    if (newerChoice === 'numeric' || newerChoice === 'dark' || newerChoice === 'reset') {
      assert.equal(payload.settings.imageTemplateId, newerChoice === 'reset' ? 'standard' : newerChoice);
      assert.equal(payload.settings.customImageTemplateHtml, null);
    } else {
      assert.equal(payload.settings.imageTemplateId, 'custom');
      assert.match(payload.settings.customImageTemplateHtml, /Newer/);
      assert.doesNotMatch(payload.settings.customImageTemplateHtml, /Older/);
    }
  });
}

test('A stale failed HTML read cannot invalidate a newer successful import', async () => {
  const client = settingsClient();
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  let finishOlder;
  const pending = form.element('customImageTemplateFile').handlers.change({ target: {
    files: [{ name: 'older.html', size: 8, text: () => new Promise(resolve => { finishOlder = resolve; }) }]
  } });
  const html = '<!doctype html><html><body><main>{{schedule}}</main></body></html>';
  await form.element('customImageTemplateFile').handlers.change({ target: {
    files: [{ name: 'newer.html', size: html.length, text: async () => html }]
  } });
  finishOlder('not html');
  await pending;
  assert.match(form.element('customImageTemplateStatus').className, /ok/);
  assert.match(form.element('customImageTemplateStatus').textContent, /newer.html/);
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.customImageTemplateHtml, html);
});

test('Next and Save wait for a new HTML file instead of submitting the previous saved template', async () => {
  const previous = '<!doctype html><html><body><main><h1>Previous</h1>{{schedule}}</main></body></html>';
  const next = previous.replace('Previous', 'Next');
  const client = settingsClient({ settings: { imageTemplateId: 'custom', customImageTemplateHtml: previous } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  form.element('stepNextBtn').handlers.click();
  let finishRead;
  const pending = form.element('customImageTemplateFile').handlers.change({ target: {
    files: [{ name: 'next.html', size: next.length, text: () => new Promise(resolve => { finishRead = resolve; }) }]
  } });
  form.element('stepNextBtn').handlers.click();
  assert.equal(form.element('reviewStep').hidden, true);
  assert.match(form.element('customImageTemplateStatus').textContent, /Зачекайте/);
  await form.save();
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 0);
  finishRead(next);
  await pending;
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.customImageTemplateHtml, next);
});

for (const correction of ['file', 'numeric']) {
  test('A prequeue HTML rejection restores editing and accepts a corrected ' + correction + ' choice', async () => {
    let submissions = 0;
    const client = browser({ subscriptionId: 'owned', responder: url => url.endsWith('/api-prefix')
      ? new Response(JSON.stringify({ apiPrefix: 'api' }))
      : url.includes('/post-settings?') ? new Response(JSON.stringify({ addressLabel: 'Home', settings: {}, preferences, capabilities: {} }))
        : ++submissions === 1
          ? new Response(JSON.stringify({ error: 'Недозволена CSS-властивість: position.', code: 'invalid_template' }), { status: 400 })
          : response() });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    const html = '<!doctype html><html><head><style>body{position:relative}</style></head><body><main>{{schedule}}</main></body></html>';
    await form.element('customImageTemplateFile').handlers.change({ target: {
      files: [{ name: 'unsupported.html', size: html.length, text: async () => html }]
    } });
    form.element('headerText').value = 'Keep my caption';
    form.element('showAddressLine').checked = false;
    form.element('settingsForm').handlers.change();
    await form.save();
    assert.equal(form.element('appearanceStep').hidden, false);
    assert.equal(form.element('customImageTemplateFile').disabled, false);
    assert.equal(form.element('imageTemplateId').disabled, false);
    assert.equal(form.element('saveBtn').disabled, false);
    assert.equal(form.element('addressPrefix').disabled, true, 'Dependent disabled controls must stay disabled');
    assert.equal(form.element('headerText').value, 'Keep my caption');
    assert.match(form.element('customImageTemplateStatus').textContent, /position/);
    const corrected = html.replace('position:relative', 'color:#123456');
    if (correction === 'file') {
      await form.element('customImageTemplateFile').handlers.change({ target: {
        files: [{ name: 'corrected.html', size: corrected.length, text: async () => corrected }]
      } });
    } else {
      form.element('imageTemplateId').value = 'numeric';
      form.element('imageTemplateId').handlers.change();
    }
    await form.save();
    const posts = client.requests.filter(item => item.options.method === 'POST').map(item => JSON.parse(item.options.body));
    assert.equal(posts.length, 2);
    assert.equal(posts[1].launchId, posts[0].launchId);
    assert.equal(posts[1].settings.imageTemplateId, correction === 'file' ? 'custom' : 'numeric');
    assert.equal(posts[1].settings.customImageTemplateHtml, correction === 'file' ? corrected : null);
    assert.equal(posts[1].settings.headerText, 'Keep my caption');
  });
}

test('A generic stale-form rejection stays terminal and cannot enable editing', async () => {
  const client = browser({ subscriptionId: 'owned', responder: url => url.endsWith('/api-prefix')
    ? new Response(JSON.stringify({ apiPrefix: 'api' }))
    : url.includes('/post-settings?') ? new Response(JSON.stringify({ addressLabel: 'Home', settings: {} }))
      : new Response(JSON.stringify({ error: 'Форма вже неактуальна.' }), { status: 400 }) });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  await form.save();
  assert.equal(form.element('imageTemplateId').disabled, true);
  assert.equal(form.element('saveBtn').disabled, true);
  assert.match(form.element('saveStatus').textContent, /Відкрийте форму/);
});

test('A template error after an accepted submission cannot reset its frozen delivery attempt', async () => {
  const client = browser({ subscriptionId: 'owned', responder: (_, __, count) => count === 1 ? response('pending')
    : count === 2 ? new Response(JSON.stringify({ error: 'invalid', code: 'invalid_template' }), { status: 400 }) : response() });
  await assert.rejects(client.helper.submit('/api', { settings: { imageTemplateId: 'numeric' } }),
    error => error.status === 400 && error.code === 'invalid_template');
  assert.equal((await client.helper.submit('/api', { settings: { imageTemplateId: 'standard' } })).status, 'completed');
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 1);
  assert.equal(client.requests.at(-1).options.method, undefined);
});

test('A pending accepted form stays locked even if its status response has a template error code', async () => {
  const client = browser({ subscriptionId: 'owned', responder: (url, options) => url.endsWith('/api-prefix')
    ? new Response(JSON.stringify({ apiPrefix: 'api' }))
    : url.includes('/post-settings?') ? new Response(JSON.stringify({ addressLabel: 'Home', settings: {} }))
      : options.method === 'POST' ? response('pending')
        : new Response(JSON.stringify({ error: 'invalid', code: 'invalid_template' }), { status: 400 }) });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  await form.save();
  assert.equal(form.element('imageTemplateId').disabled, true);
  assert.equal(form.element('saveBtn').disabled, true);
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 1);
});

test('Settings wizard preserves choices on back navigation and submits preferences with appearance', async () => {
  const client = settingsClient();
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(form.element('notificationsStep').hidden, false);
  assert.equal(form.element('appearanceStep').hidden, true);
  form.element('enabled').checked = false;
  form.element('reminderMinutes').value = '30';
  form.element('stepNextBtn').handlers.click();
  form.element('headerText').value = 'Мій графік';
  form.element('stepBackBtn').handlers.click();
  assert.equal(form.element('enabled').checked, false);
  assert.equal(form.element('reminderMinutes').value, '30');
  form.element('stepNextBtn').handlers.click();
  form.element('stepNextBtn').handlers.click();
  assert.equal(form.element('reviewStep').hidden, false);
  assert.equal(form.element('saveBtn').hidden, false);
  assert.ok(form.element('settingsSummary').children.some(item => item.textContent === 'На паузі'));
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.type, 'subscriptionSettings');
  assert.equal(payload.preferences.enabled, false);
  assert.equal(payload.preferences.reminderMinutes, 30);
  assert.equal(payload.settings.headerText, 'Мій графік');
});

test('Settings show DTEK house notices as one choice of every kind, emergency only, or none', async () => {
  for (const [choice, notify, emergencyOnly, restorationHidden] of [
    ['emergency', true, true, false], ['off', false, false, true], ['all', true, false, false]]) {
    const client = settingsClient();
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(form.element('dtekOutageMode').value, 'all');
    assert.equal(form.element('houseOutagesOption').hidden, false);
    form.element('dtekOutageMode').value = choice;
    form.element('settingsForm').handlers.change();
    assert.equal(form.element('restorationOption').hidden, restorationHidden, choice);
    await form.save();
    const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
    assert.equal(payload.preferences.notifyOnOutageInfoChanges, notify, choice);
    assert.equal(payload.preferences.dtekOutageEmergencyOnly, emergencyOnly, choice);
  }
});

test('Unsupported settings stay hidden and preserve existing values when saving other changes', async () => {
  const client = settingsClient({ capabilities: { scheduleReminders: false, houseOutageNotifications: false } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(form.element('houseOutagesOption').hidden, true);
  assert.equal(form.element('reminderOption').hidden, true);
  // Even a changed hidden choice cannot overwrite the saved DTEK notice settings.
  form.element('dtekOutageMode').value = 'off';
  form.element('settingsForm').handlers.change();
  assert.equal(form.element('restorationOption').hidden, true);
  form.element('reminderMinutes').value = '0';
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.preferences.notifyOnOutageInfoChanges, true);
  assert.equal(payload.preferences.dtekOutageEmergencyOnly, false);
  assert.equal(payload.preferences.notifyOnRestorationTimeChanges, true);
  assert.equal(payload.preferences.reminderMinutes, 15);
});

test('Pending general settings lock navigation and retry the same submission without duplicates', async () => {
  const client = settingsClient({ status: 'pending' });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  form.element('stepNextBtn').handlers.click();
  form.element('stepNextBtn').handlers.click();
  await form.save();
  form.element('stepBackBtn').handlers.click();
  assert.equal(form.element('reviewStep').hidden, false);
  assert.equal(client.closes.length, 0);
  await form.save();
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 1);
});

for (const status of ['pending', 'completed', 'rejected']) {
  test(`Inline post appearance keeps ${status} distinct from completed saving`, async () => {
    const client = browser({ subscriptionId: 'owned', responder: url => url.endsWith('/api-prefix')
      ? new Response(JSON.stringify({ apiPrefix: 'api' }))
      : url.includes('/post-settings?') ? new Response(JSON.stringify({ addressLabel: 'Home', settings: {} })) : response(status) });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    await form.save();
    assert.equal(client.legacy.length, 0);
    assert.equal(client.closes.length, 0);
    assert.equal(client.timers.length, status === 'completed' ? 1 : 0);
    if (status === 'pending') {
      assert.equal(form.element('saveBtn').disabled, false);
      assert.match(form.element('saveStatus').textContent, /ще обробляє/);
    } else if (status === 'rejected') {
      assert.equal(form.element('saveBtn').disabled, true);
      assert.match(form.element('saveStatus').textContent, /Відкрийте форму/);
    }
  });
}

test('An already open legacy post appearance form sends its exact signed subscription context', async () => {
  const client = browser({ subscriptionId: 'owned', initData: '', responder: url => url.endsWith('/api-prefix')
    ? new Response(JSON.stringify({ apiPrefix: 'api' })) : new Response(JSON.stringify({ addressLabel: 'Home', settings: {} })) });
  const form = postForm(client);
  const launchToken = client.helper.submissionContext().launchToken;
  await new Promise(resolve => setImmediate(resolve));
  await form.save();
  await form.save();
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 0);
  assert.equal(client.legacy.length, 1);
  assert.equal(client.legacy[0].launchId, launchId);
  assert.equal(client.legacy[0].launchToken, launchToken);
  assert.equal(client.legacy[0].subscriptionId, 'owned');
});

test('The native design keeps a group suffix unless the matching group has a row of its own', async () => {
  for (const [separate, suffix, expected] of [[true, '18.1', 'Область'], [false, '18.1', 'Область, Група 18.1'],
    [true, '18.2', 'Область, Група 18.2']]) {
    const html = '<!doctype html><html><body>{{schedule}}</body></html>';
    const previewHtml = '<!doctype html><html><body><p id="dayAddress">Приклад</p>'
      + (separate ? '<p id="dayGroup">Група 18.1</p>' : '') + '</body></html>';
    const form = postForm(settingsClient({
      metadata: { isGroupOnlySubscription: true, isAllGroupsSubscription: false,
        addressLabel: 'Область, Група ' + suffix, groupKey: 'GPV18.1', groupLabel: 'Група 18.1' },
      settings: { imageTemplateId: 'standard' }, imageTemplates: [{ id: 'standard', html, previewHtml }]
    }));
    await new Promise(resolve => setImmediate(resolve));
    assert.ok(form.element('customImageTemplatePreview').srcdoc.includes('<p id="dayAddress">' + expected + '</p>'));
  }
});

test('Group-only previews avoid a second copy only where the same group is printed separately', async () => {
  const address = 'Дніпропетровська обл., Група 18.1';
  for (const [meta, settings, separate, captionCount, imageCount] of [
    [true, {}, true, 1, 1],
    [true, { showGroupLine: false }, true, 1, 1],
    [true, {}, false, 1, 1],
    [true, { customAddressText: 'Назва, Група 18.1' }, true, 2, 2],
    [true, { showAddressLine: false }, true, 1, 1],
    [false, {}, true, 2, 2],
    [undefined, {}, true, 2, 2]
  ]) {
    const html = '<!doctype html><html><body><p>{{address}}</p>'
      + (separate ? '<p>{{group}}</p>' : '<!-- {{group}} -->') + '<main>{{schedule}}</main></body></html>';
    const form = postForm(settingsClient({
      metadata: { isGroupOnlySubscription: meta, isAllGroupsSubscription: false, addressLabel: address, groupKey: 'GPV18.1' },
      settings: { imageTemplateId: 'custom', customImageTemplateHtml: html, ...settings }
    }));
    await new Promise(resolve => setImmediate(resolve));
    const caption = form.element('previewBubble').textContent;
    const image = form.element('customImageTemplatePreview').srcdoc;
    assert.equal((caption.match(/Група 18\.1/g) || []).length, captionCount);
    assert.equal((image.match(/Група 18\.1/g) || []).length, imageCount);
    if (settings.showAddressLine === false) assert.doesNotMatch(caption + image, /Дніпропетровська/);
    if (settings.showGroupLine === false) assert.ok(caption.includes(address));
    if (!separate) assert.ok(image.includes(address));
  }
});

test('A regional caption has no single-house schedule, duplicate group or outage totals', async () => {
  const form = postForm(settingsClient({
    metadata: { isAllGroupsSubscription: true, addressLabel: 'м. Київ, всі групи' },
    settings: { showTotalOutageHours: true, showOutageDuration: true, showUpdateTimeLine: false }
  }));
  await new Promise(resolve => setImmediate(resolve));
  const caption = () => form.element('previewBubble').textContent;
  assert.match(caption(), /📊 м\. Київ, всі групи/);
  assert.doesNotMatch(caption(), /Усі групи|00:00-|Планові роботи|Можливі|Всього без світла|Оновлено/);
  form.element('tabClear').handlers.click();
  assert.match(caption(), /В опублікованих групах відключень не очікується/);
  form.element('tabNoData').handlers.click();
  assert.match(caption(), /Дані графіка для цієї доби недоступні/);
  const alias = postForm(settingsClient({
    metadata: { isAllGroupsSubscription: true, addressLabel: 'м. Київ, всі групи' },
    settings: { customAddressText: 'Київ', addressPrefix: '📌' }
  }));
  await new Promise(resolve => setImmediate(resolve));
  assert.match(alias.element('previewBubble').textContent, /📌 Київ/);
});

test('The caption example uses the same full-day 4/2/4 schedule and totals as the image', async () => {
  const form = postForm(settingsClient({ settings: { showOutageDuration: true, showTotalOutageHours: true } }));
  await new Promise(resolve => setImmediate(resolve));
  const caption = form.element('previewBubble').textContent;
  for (const interval of ['00:00-04:00 (4 год)', '10:00-14:00 (4 год)', '20:00-24:00 (4 год)',
    '04:00-06:00 (2 год)', '14:00-16:00 (2 год)']) assert.ok(caption.includes(interval), interval);
  assert.match(caption, /Всього без світла: 12 год \(\+4 год можливі\)/);
  form.element('tabClear').handlers.click();
  assert.match(form.element('previewBubble').textContent, /Відключень за графіком не очікується/);
  assert.doesNotMatch(form.element('previewBubble').textContent, /00:00-04:00/);
});

test('The demo caption matches the template day and update time without claiming the example is live', async () => {
  const html = '<!doctype html><html><body><main>{{weekday}}, {{date}} {{updatedAt}} {{schedule}}</main></body></html>';
  const form = postForm(settingsClient({ settings: { imageTemplateId: 'custom', customImageTemplateHtml: html,
    showDateLine: true, showWeekday: true, showUpdateTimeLine: true } }));
  await new Promise(resolve => setImmediate(resolve));
  assert.match(form.element('customImageTemplatePreview').srcdoc, /Понеділок, 9 листопада 2026 09\.11\.2026 13:21/);
  for (const tab of ['tabOutages', 'tabClear', 'tabNoData']) {
    form.element(tab).handlers.click();
    const caption = form.element('previewBubble').textContent;
    assert.match(caption, /09\.11\.2026 \(понеділок\)/);
    assert.match(caption, /Оновлено: 09\.11\.2026 13:21/);
    assert.doesNotMatch(caption, /сьогодні/i);
  }
  form.element('showWeekday').checked = form.element('showUpdateTimeLine').checked = false;
  form.element('tabOutages').handlers.click();
  assert.match(form.element('previewBubble').textContent, /09\.11\.2026/);
  assert.doesNotMatch(form.element('previewBubble').textContent, /понеділок|Оновлено|13:21/);
});

test('Custom previews apply the published renderer defaults before the user stylesheet', async () => {
  const defaults = ':where(.schedule-slot){height:34px;display:flex;background:#fff}';
  const html = '<!doctype html><html><head><style>.schedule-slot{height:80px;background:#223344}</style></head>'
    + '<body><main>{{schedule}}</main></body></html>';
  const form = postForm(settingsClient({ settings: { imageTemplateId: 'custom', customImageTemplateHtml: html },
    metadata: { imageTemplateDefaultCss: defaults } }));
  await new Promise(resolve => setImmediate(resolve));
  const preview = form.element('customImageTemplatePreview').srcdoc;
  assert.ok(preview.includes(defaults));
  assert.ok(preview.indexOf(defaults) < preview.indexOf('.schedule-slot{height:80px'));
  assert.match(preview, /schedule-slot schedule-state-no/);
});

test('Native previews fit narrow phone cards without forcing a 240px minimum', async () => {
  for (const id of ['standard', 'numeric']) {
    const form = postForm(settingsClient({ settings: { imageTemplateId: id }, imageTemplates: [{ id,
      html: '<!doctype html><html><body><main>{{schedule}}</main></body></html>' }] }));
    await new Promise(resolve => setImmediate(resolve));
    const frame = form.element('customImageTemplatePreview');
    const canvas = { style: {} };
    frame.parentElement = canvas;
    form.element('customImageTemplateViewport').clientWidth = 197;
    form.element('imageTemplateId').handlers.change();
    assert.equal(Number.parseFloat(canvas.style.width), 197);
    assert.equal(Number.parseInt(frame.style.width), 860);
    assert.equal(frame.style.zoom, '1');
  }
});

test('Equal quiet hours stay editable and never queue a rejected settings update', async () => {
  const client = settingsClient({ settings: { quietHoursEnabled: true, quietHoursStart: 22, quietHoursEnd: 7 } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  const end = form.element('quietHoursEnd');
  end.value = '22';
  end.handlers.change();
  await form.save();
  assert.equal(form.element('quietHoursError').hidden, false);
  assert.equal(client.requests.some(item => item.options.method === 'POST'), false);
  end.value = '8';
  end.handlers.change();
  assert.equal(form.element('quietHoursError').hidden, true);
  await form.save();
  assert.equal(client.requests.filter(item => item.options.method === 'POST').length, 1);
});

for (const showAddressLine of [false, true]) {
  test('Style choices and reset preserve address privacy and quiet hours, visible=' + showAddressLine, async () => {
    const client = settingsClient({ settings: { showAddressLine, customAddressText: 'Наш будинок',
      quietHoursEnabled: true, quietHoursStart: 23, quietHoursEnd: 8 } });
    const form = postForm(client);
    await new Promise(resolve => setImmediate(resolve));
    for (const button of ['presetStd', 'presetCompact', 'presetList', 'presetChannel', 'resetBtn']) {
      form.element(button).handlers.click();
      assert.equal(form.element('showAddressLine').checked, showAddressLine, button);
      assert.equal(form.element('customAddressText').value, 'Наш будинок', button);
    }
    await form.save();
    const settings = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body).settings;
    assert.equal(settings.showAddressLine, showAddressLine);
    assert.equal(settings.customAddressText, 'Наш будинок');
    assert.equal(settings.quietHoursEnabled, true);
    assert.equal(settings.quietHoursStart, 23);
    assert.equal(settings.quietHoursEnd, 8);
  });
}

test('Emergency sound can be muted separately from notifications and survives style reset', async () => {
  const client = settingsClient({ settings: { emergencySoundEnabled: true } });
  const form = postForm(client);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(form.element('emergencySoundOption').hidden, false);
  form.element('emergencySoundEnabled').checked = false;
  form.element('settingsForm').handlers.change();
  form.element('resetBtn').handlers.click();
  await form.save();
  const payload = JSON.parse(client.requests.find(item => item.options.method === 'POST').options.body);
  assert.equal(payload.settings.emergencySoundEnabled, false);
  assert.equal(payload.preferences.notifyOnOutageInfoChanges, true);
});
