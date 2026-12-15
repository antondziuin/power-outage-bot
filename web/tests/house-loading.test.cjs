const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const between = (start, end) => source.slice(source.indexOf(start), source.indexOf(end));
const flow = [
  between('const shouldRetryStatus =', 'const setStatus ='),
  between('const fetchJson =', 'const toQuery ='),
  between('const buildHouseSourceKey =', 'const buildGroupSourceKey ='),
  between('const clearHouseSelection =', 'const clearGroupSelection ='),
  between('const resetHouseRetry =', 'const selectStreet =')
].join('\n');
const pending = (seconds = 30) => new Response(JSON.stringify({ code: 'collection_pending' }), {
  status: 503, headers: { 'Retry-After': String(seconds) }
});
const success = values => new Response(JSON.stringify(values));
const flush = async () => { for (let i = 0; i < 5; i++) await new Promise(resolve => setImmediate(resolve)); };

function browser(responder) {
  let now = 1792180000000;
  let nextTimer = 0;
  const timers = new Map();
  const requests = [];
  const statuses = [];
  const button = { hidden: true, disabled: false, textContent: '' };
  const state = {
    regionId: 'kyiv', requiresCity: false, city: '', street: 'вул. Вишгородська', house: '',
    stage: 'form', mode: 'address', houseReqToken: 0,
    houseCatalog: [], houseCatalogSourceKey: '', houseCatalogLoaded: false,
    houseCatalogLoading: false, houseCatalogLoadingKey: '', houseOptions: [], houseActive: -1
  };
  const context = vm.createContext({
    AbortController, URLSearchParams,
    Date: class extends Date { static now() { return now; } },
    setTimeout(callback, delay) { const id = ++nextTimer; timers.set(id, { callback, at: now + delay }); return id; },
    clearTimeout(id) { timers.delete(id); },
    state, houseRetry: { timer: null, notBefore: 0, attempts: 0 }, HousePendingRetryLimit: 3,
    RequestRetryCount: 2, RequestRetryDelayMs: 350, RequestTimeoutMs: 15000,
    beginLoadingRequest() {}, endLoadingRequest() {}, sleep: async () => {},
    normalizeValue: value => value.trim(),
    apiBase: '/api-stage', toQuery: values => new URLSearchParams(values).toString(),
    houseInput: { value: '' }, houseHint: {}, houseDropdown: {}, houseRetryBtn: button,
    setHint() {}, hideDropdown() {},
    applyHouseFilter() { state.houseOptions = [...state.houseCatalog]; },
    setStatus(text, error = false) { statuses.push({ text, error }); },
    document: { hidden: false },
    window: { TelegramWebAppRequest: {
      authenticationRequired: false,
      async fetch(url) { requests.push(url); return await responder(requests.length, url); }
    } }
  });
  vm.runInContext(`${flow}\nglobalThis.load = loadHouseCatalog; globalThis.clear = clearHouseSelection;`, context);
  return {
    context, state, button, requests, statuses, timers,
    load: () => context.load(),
    clear: () => context.clear(),
    async advance(milliseconds) {
      now += milliseconds;
      for (const [id, timer] of [...timers]) {
        if (timer.at <= now) { timers.delete(id); timer.callback(); }
      }
      await flush();
    }
  };
}

test('A newly requested street keeps its selection, waits Retry-After, and displays the collected houses', async () => {
  const client = browser(call => call === 1 ? pending() : success(['10', '45/к.15', '9']));
  await client.load();
  assert.equal(client.requests.length, 1);
  assert.equal(client.state.street, 'вул. Вишгородська');
  assert.equal(client.state.houseCatalogLoaded, false);
  assert.equal(client.button.hidden, false);
  assert.equal(client.button.disabled, true);
  assert.equal(client.statuses.at(-1).error, false);
  assert.match(client.statuses.at(-1).text, /оновиться автоматично/);
  await client.load(); // A focus event during the wait must not repeat the lookup.
  await client.advance(29999);
  assert.equal(client.requests.length, 1);
  await client.advance(1);
  assert.equal(client.requests.length, 2);
  assert.equal(client.state.street, 'вул. Вишгородська');
  assert.deepEqual([...client.state.houseOptions], ['10', '45/к.15', '9']);
  assert.equal(client.state.houseCatalogLoaded, true);
  assert.equal(client.button.hidden, true);
  assert.equal(client.statuses.at(-1).text, '');
  assert.equal(client.timers.size, 0);
});

test('Background catalogue checks are bounded, then leave a usable manual retry', async () => {
  const client = browser(() => pending());
  await client.load();
  for (let i = 0; i < 4; i++) await client.advance(30000);
  assert.equal(client.requests.length, 4); // Initial request and three background checks.
  assert.equal(client.timers.size, 0);
  assert.equal(client.button.disabled, false);
  assert.match(client.statuses.at(-1).text, /Натисніть/);
  await client.load();
  assert.equal(client.requests.length, 5);
});

test('Changing street cancels a pending check and does not retain the old cooldown', async () => {
  const client = browser(call => call === 1 ? pending() : success(['58']));
  await client.load();
  client.clear();
  client.state.street = 'вул. Красицького';
  await client.load();
  await client.advance(30000);
  assert.equal(client.requests.length, 2);
  assert.equal(client.state.street, 'вул. Красицького');
  assert.deepEqual([...client.state.houseOptions], ['58']);
  assert.equal(client.button.hidden, true);
});

test('A catalogue revision error remains an error and is not presented as normal collection', async () => {
  const client = browser(() => new Response(JSON.stringify({ code: 'catalog_changed' }), {
    status: 503, headers: { 'Retry-After': '60' }
  }));
  await client.load();
  assert.equal(client.statuses.at(-1).error, true);
  assert.match(client.statuses.at(-1).text, /Не вдалося/);
  await client.load();
  await client.advance(59999);
  assert.equal(client.requests.length, 1);
  assert.equal(client.button.disabled, true);
  await client.advance(1);
  assert.equal(client.requests.length, 1);
  assert.equal(client.button.disabled, false);
  assert.equal(client.statuses.at(-1).error, true);
});

test('A pending check respects a longer Retry-After and does not issue a 30-second request', async () => {
  const client = browser(call => call === 1 ? pending(120) : success(['1']));
  await client.load();
  await client.advance(119999);
  assert.equal(client.requests.length, 1);
  await client.advance(1);
  assert.equal(client.requests.length, 2);
});

test('Hidden forms stop background checks and retain manual retry without changing the selected street', async () => {
  const client = browser(() => pending());
  await client.load();
  client.context.document.hidden = true;
  await client.advance(30000);
  assert.equal(client.requests.length, 1);
  assert.equal(client.timers.size, 0);
  assert.equal(client.button.disabled, false);
  assert.equal(client.state.street, 'вул. Вишгородська');
});

test('Expired Telegram authorization cancels a scheduled check and never re-enables its button', async () => {
  const client = browser(() => pending());
  await client.load();
  client.context.window.TelegramWebAppRequest.authenticationRequired = true;
  await client.advance(30000);
  assert.equal(client.requests.length, 1);
  assert.equal(client.button.hidden, true);
  assert.equal(client.timers.size, 0);
});

test('An old in-flight street response cannot display houses or schedule a check after selection changes', async () => {
  let release;
  const client = browser(call => call === 1 ? new Promise(resolve => { release = resolve; }) : success(['58']));
  const old = client.load();
  client.clear();
  client.state.street = 'вул. Красицького';
  await client.load();
  release(pending());
  await old;
  await client.advance(30000);
  assert.equal(client.requests.length, 2);
  assert.deepEqual([...client.state.houseOptions], ['58']);
  assert.equal(client.button.hidden, true);
  assert.equal(client.timers.size, 0);
});

test('A stale request for the same street cannot clear the active house-loading guard', async () => {
  const waiting = [];
  const client = browser(() => new Promise(done => waiting.push(done)));
  const oldRequest = client.load();
  client.clear();
  const active = client.load();
  waiting[0](success(['10']));
  await oldRequest;
  assert.equal(client.state.houseCatalogLoading, true);
  await client.load();
  assert.equal(client.requests.length, 2);
  waiting[1](success(['15']));
  await active;
  assert.deepEqual([...client.state.houseCatalog], ['15']);
});
