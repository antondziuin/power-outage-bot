const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const between = (start, end) => source.slice(source.indexOf(start), source.indexOf(end));

function streets(overrides = {}) {
  const requests = [], loading = { begun: 0, ended: 0 };
  const state = {
    mode: 'address', regionId: 'kyiv', requiresCity: false, city: '', streetReqToken: 0, streetOptions: [],
    streetCatalog: [], streetCatalogSourceKey: '', streetCatalogLoaded: false, streetCatalogLoading: null,
    streetCatalogLoadingKey: '', ...overrides
  };
  const streetInput = { value: '' };
  const context = vm.createContext({
    state, streetInput, streetDropdown: {}, streetHint: {}, apiBase: '/api', RequestRetryCount: 2,
    toQuery: value => new URLSearchParams(Object.entries(value).filter(([, item]) => item !== '')).toString(),
    setHint() {}, hideDropdown() {}, renderDropdown() {}, selectStreet() {}, setStatus() {},
    isAddressMode: () => state.mode === 'address',
    beginLoadingRequest: () => { loading.begun++; }, endLoadingRequest: () => { loading.ended++; },
    fetchJson: (url, retryCount, options) => new Promise((resolve, reject) =>
      requests.push({ url, background: options?.background === true, resolve, reject }))
  });
  vm.runInContext(between('const normalizeValue =', 'const sleep =') + '\n'
    + between('const buildStreetSourceKey =', 'const loadCities =') + '\n'
    + between('const loadStreets =', 'const loadCitiesDebounced =')
    + '\nglobalThis.loadCatalog=loadStreetCatalog;globalThis.loadStreets=loadStreets;', context);
  return { context, state, streetInput, requests, loading };
}

test('The street catalogue loads once in the background and typing filters it without new requests', async () => {
  const browser = streets();
  const first = browser.context.loadCatalog();
  const second = browser.context.loadCatalog();
  assert.equal(browser.requests.length, 1);
  assert.match(browser.requests[0].url, /prefetch=true/);
  assert.equal(browser.requests[0].background, true);

  browser.requests[0].resolve(['вул. Лісова', 'пров. Лісовий', 'вул. Хрещатик']);
  await Promise.all([first, second]);
  browser.streetInput.value = 'Ліс';
  await browser.context.loadStreets();

  assert.deepEqual([...browser.state.streetOptions], ['вул. Лісова', 'пров. Лісовий']);
  assert.equal(browser.requests.length, 1);
  assert.deepEqual(browser.loading, { begun: 0, ended: 0 });
});

test('Focusing the street while its catalogue is loading waits for it instead of searching', async () => {
  const browser = streets();
  browser.context.loadCatalog();
  const focused = browser.context.loadStreets();
  assert.equal(browser.loading.begun, 1);

  browser.requests[0].resolve(['вул. Академіка Заболотного', 'вул. Хрещатик']);
  await focused;

  assert.deepEqual([...browser.state.streetOptions], ['вул. Академіка Заболотного', 'вул. Хрещатик']);
  assert.equal(browser.requests.length, 1);
  assert.equal(browser.loading.ended, 1);
});

test('A typo without a local match still uses the server search', async () => {
  const browser = streets({ streetCatalog: ['вул. Хрещатик'], streetCatalogSourceKey: 'KYIV|', streetCatalogLoaded: true });
  browser.streetInput.value = 'Хрищатик';
  const search = browser.context.loadStreets();

  assert.equal(browser.requests.length, 1);
  assert.match(browser.requests[0].url, /q=/);
  assert.doesNotMatch(browser.requests[0].url, /prefetch/);
  browser.requests[0].resolve(['вул. Хрещатик']);
  await search;
  assert.deepEqual([...browser.state.streetOptions], ['вул. Хрещатик']);
});

test('The unnamed regional street stays first and searchable in the local catalogue', async () => {
  const browser = streets({
    regionId: 'kyiv_obl', requiresCity: true, city: 'Village',
    streetCatalog: ['', 'вул. Лісова'], streetCatalogSourceKey: 'KYIV_OBL|VILLAGE', streetCatalogLoaded: true
  });
  await browser.context.loadStreets();
  assert.deepEqual([...browser.state.streetOptions], ['', 'вул. Лісова']);

  browser.streetInput.value = 'без наз';
  await browser.context.loadStreets();
  assert.deepEqual([...browser.state.streetOptions], ['']);
  assert.equal(browser.requests.length, 0);
});

test('A catalogue that arrives after the city changed is discarded', async () => {
  const browser = streets({ regionId: 'kyiv_obl', requiresCity: true, city: 'Old city' });
  const old = browser.context.loadCatalog();
  browser.state.city = 'New city';
  browser.requests[0].resolve(['вул. Стара']);
  await old;

  assert.equal(browser.state.streetCatalogLoaded, false);
  browser.streetInput.value = 'Стара';
  browser.context.loadStreets();
  assert.equal(browser.requests.length, 2);
  assert.match(browser.requests[1].url, /city=New\+city/);
});

test('Returning to a settlement does not let its first slow prefetch replace the newer catalogue', async () => {
  const page = streets({ requiresCity: true, city: 'А' });
  const first = page.context.loadCatalog();
  page.state.city = 'Б';
  const other = page.context.loadCatalog();
  page.state.city = 'А';
  const latest = page.context.loadCatalog();
  page.requests[2].resolve(['Нова вулиця']);
  await latest;
  page.requests[0].resolve(['Стара вулиця']);
  page.requests[1].resolve(['Інше місто']);
  await Promise.all([first, other]);
  await page.context.loadStreets();
  assert.deepEqual([...page.state.streetOptions], ['Нова вулиця']);
});
