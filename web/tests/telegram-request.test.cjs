const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const read = name => fs.readFileSync(path.join(__dirname, '../wwwroot', name), 'utf8');
const helperSource = read('telegram-request.js');
const appSource = read('app.js');
const postSource = read('schedule-template-core.js') + '\n' + read('post-settings.js');
const rawInitData = 'query_id=AAE&user=%7B%22id%22%3A123%7D&auth_date=1792150000&hash=abc';
const launch = 'v1.eyJvd25lciI6MTIzfQ.c2lnbmVkLWNyZWRlbnRpYWw';

function client({ initData = rawInitData, hash = '', query = '', pathname = '/', storage = new Map(), responder } = {}) {
  const requests = [];
  const events = [];
  const listeners = new Map();
  const historyChanges = [];
  const location = { href: `https://bot.example.test${pathname}${query}${hash}`, origin: 'https://bot.example.test' };
  const window = {
    location,
    sessionStorage: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value), removeItem: key => storage.delete(key) },
    history: {
      state: { retained: true },
      replaceState(state, _, url) {
        historyChanges.push({ state, url });
        location.href = new URL(url, location.href).href;
      }
    },
    Telegram: { WebApp: {
      initData, initDataUnsafe: { user: { id: 999999 }, start_param: 'unchanged' },
      ready() {}, expand() {}, sendData() {}
    } },
    addEventListener(name, listener) {
      const handlers = listeners.get(name) || [];
      handlers.push(listener);
      listeners.set(name, handlers);
    },
    dispatchEvent(event) {
      events.push(event);
      for (const listener of listeners.get(event.type) || []) listener(event);
    }
  };
  const context = vm.createContext({
    window, URL, URLSearchParams, Headers, AbortController, setTimeout, clearTimeout, atob,
    CustomEvent: class { constructor(type, options) { this.type = type; this.detail = options.detail; } },
    fetch: async (url, options) => {
      requests.push({ url, options });
      return responder ? responder(url, options) : new Response('{}');
    }
  });
  vm.runInContext(helperSource, context);
  return { context, window, requests, events, historyChanges, fetch: window.TelegramWebAppRequest.fetch };
}

const cacheableLaunch = ({ scope = 'catalog', subscriptionId = '', expiry = Math.floor(Date.now() / 1000) + 900, nonce = 'AAECAwQFBgcICQoLDA0ODw' } = {}) =>
  'v1.' + Buffer.from(JSON.stringify({ u: 123, s: scope, b: subscriptionId, iat: expiry - 900, exp: expiry, n: nonce })).toString('base64url') + '.c2lnbmF0dXJl';

test('Reloading a keyboard form preserves its original signed capability in this tab only', async () => {
  const storage = new Map();
  const credential = cacheableLaunch();
  const first = client({ initData: '', hash: '#launch=' + credential, storage });
  await first.fetch('/api/regions');
  assert.equal(new URL(first.window.location.href).hash, '');
  assert.equal(storage.size, 1);
  const reloaded = client({ initData: '', storage });
  await reloaded.fetch('/api/regions');
  assert.equal(reloaded.requests[0].options.headers.get('X-Telegram-Launch'), credential);
  assert.equal(reloaded.requests[0].options.headers.get('X-Telegram-Init-Data'), null);
  assert.equal(reloaded.window.TelegramWebAppRequest.submissionContext().launchId, 'AAECAwQFBgcICQoLDA0ODw');
  assert.equal(reloaded.window.TelegramWebAppRequest.submissionContext().launchToken, credential);
  const anotherTab = client({ initData: '' });
  await anotherTab.fetch('/api/regions');
  assert.equal(anotherTab.requests[0].options.headers.get('X-Telegram-Launch'), null);
});

test('A saved launch cannot be reused for another page or subscription', async () => {
  const storage = new Map();
  const credential = cacheableLaunch({ scope: 'subscription', subscriptionId: 'owned' });
  client({ initData: '', pathname: '/post-settings.html', query: '?subscriptionId=owned', hash: '#launch=' + credential, storage });
  const another = client({ initData: '', pathname: '/post-settings.html', query: '?subscriptionId=other', storage });
  await another.fetch('/api/post-settings?subscriptionId=other');
  assert.equal(another.requests[0].options.headers.get('X-Telegram-Launch'), null);
  const catalog = client({ initData: '', storage });
  await catalog.fetch('/api/regions');
  assert.equal(catalog.requests[0].options.headers.get('X-Telegram-Launch'), null);
});

test('An expired saved launch is removed and reopening never extends its expiration', async () => {
  const storage = new Map([['dtek-webapp-launch-v1:/:', cacheableLaunch({ expiry: Math.floor(Date.now() / 1000) - 1 })]]);
  const browser = client({ initData: '', storage });
  await browser.fetch('/api/regions');
  assert.equal(browser.requests[0].options.headers.get('X-Telegram-Launch'), null);
  assert.equal(storage.size, 0);
});

test('A rejected launch is erased from tab storage and cannot be restored by reload', async () => {
  const storage = new Map();
  const browser = client({ initData: '', storage, hash: '#launch=' + cacheableLaunch(), responder: () => new Response('', { status: 401 }) });
  assert.equal(storage.size, 1);
  await assert.rejects(browser.fetch('/api/regions'), error => error.status === 401);
  assert.equal(storage.size, 0);
  const reloaded = client({ initData: '', storage });
  await reloaded.fetch('/api/regions');
  assert.equal(reloaded.requests[0].options.headers.get('X-Telegram-Launch'), null);
});

test('A fresh launch replaces a previous tab credential and submission uses the fresh signed nonce', () => {
  const storage = new Map();
  client({ initData: '', hash: '#launch=' + cacheableLaunch(), storage });
  const next = cacheableLaunch({ nonce: 'AQECAwQFBgcICQoLDA0ODw' });
  const browser = client({ initData: '', hash: '#launch=' + next, storage });
  assert.equal(browser.window.TelegramWebAppRequest.submissionContext().launchToken, next);
  assert.equal(storage.get('dtek-webapp-launch-v1:/:'), next);
});

test('Every request sends raw Telegram initData in a header, without using unsigned identity', async () => {
  const browser = client({ query: '?userId=999999&initData=forged' });
  const controller = new AbortController();
  await browser.fetch('/api/post-settings?subscriptionId=owned', {
    signal: controller.signal,
    headers: { Accept: 'application/json', 'X-Telegram-Init-Data': 'forged', 'X-Telegram-Launch': 'forged' },
    credentials: 'include', redirect: 'follow'
  });
  const { url, options } = browser.requests[0];
  assert.equal(url, 'https://bot.example.test/api/post-settings?subscriptionId=owned');
  assert.equal(options.headers.get('X-Telegram-Init-Data'), rawInitData);
  assert.equal(options.headers.get('X-Telegram-Launch'), null);
  assert.equal(options.headers.get('Accept'), 'application/json');
  assert.equal(options.signal, controller.signal);
  assert.equal(options.credentials, 'same-origin');
  assert.equal(options.redirect, 'error');
  assert.equal(options.cache, 'no-store');
});

test('Keyboard launch credential is removed from history and retained only in request headers', async () => {
  const browser = client({ initData: '', query: '?subscriptionId=owned', hash: `#tgWebAppVersion=8.0&launch=${launch}&tgWebAppData=user%3D123` });
  assert.equal(browser.historyChanges.length, 1);
  const updatedUrl = new URL(browser.window.location.href);
  assert.equal(updatedUrl.searchParams.get('subscriptionId'), 'owned');
  const retainedFragment = new URLSearchParams(updatedUrl.hash.slice(1));
  assert.equal(retainedFragment.get('launch'), null);
  assert.equal(retainedFragment.get('tgWebAppVersion'), '8.0');
  assert.equal(retainedFragment.get('tgWebAppData'), 'user=123');
  assert.deepEqual(browser.historyChanges[0].state, { retained: true });
  await browser.fetch('/api/regions');
  browser.window.location.href = 'https://bot.example.test/#launch=v1.forged.forged';
  await browser.fetch('/api/houses?street=Street');
  for (const { url, options } of browser.requests) {
    assert.equal(url.includes(launch), false);
    assert.equal(options.headers.get('X-Telegram-Launch'), launch);
    assert.equal(options.headers.get('X-Telegram-Init-Data'), null);
  }
});

test('Signed launch and initData are both sent when Telegram supplies both', async () => {
  const browser = client({ hash: `#launch=${launch}` });
  await browser.fetch('/api/regions');
  assert.equal(browser.requests[0].options.headers.get('X-Telegram-Init-Data'), rawInitData);
  assert.equal(browser.requests[0].options.headers.get('X-Telegram-Launch'), launch);
});

for (const invalidHash of [
  '#launch=unsigned-user-id',
  '#launch=v1.bad.%0D%0Aheader',
  `#launch=${launch}&launch=${launch}`,
  `#launch=v1.${'a'.repeat(2048)}.sig`
]) {
  test(`Malformed or repeated launch credentials are removed and omitted (${invalidHash.length} chars)`, async () => {
    const browser = client({ initData: '', hash: invalidHash });
    await browser.fetch('/api/regions');
    assert.equal(browser.requests[0].options.headers.get('X-Telegram-Launch'), null);
    assert.equal(new URL(browser.window.location.href).hash, '');
    assert.equal(browser.historyChanges.length, 1);
  });
}

test('Plain browser does not invent credentials from query, unsafe Telegram data, or storage', async () => {
  const browser = client({ initData: '', query: `?launch=${launch}&userId=999999&initData=forged` });
  Object.defineProperty(browser.window, 'localStorage', { get() { throw new Error('must not read storage'); } });
  await browser.fetch('/api/regions');
  const headers = browser.requests[0].options.headers;
  assert.equal(headers.get('X-Telegram-Init-Data'), null);
  assert.equal(headers.get('X-Telegram-Launch'), null);
});

test('Credential headers never reach another origin or follow a redirect', async () => {
  const browser = client({ hash: `#launch=${launch}` });
  for (const target of ['https://external.example/api', '//external.example/api', 'data:text/plain,hello', 'blob:https://bot.example.test/test']) {
    await assert.rejects(browser.fetch(target), /зовнішнього сервісу/);
  }
  assert.equal(browser.requests.length, 0);
});

test('401 is terminal for this launch, emits reopen instruction once, and never retries', async () => {
  const browser = client({ responder: () => new Response('private server diagnostic', { status: 401 }) });
  await assert.rejects(browser.fetch('/api/post-settings?subscriptionId=owned'), error => error.status === 401 && /меню бота.*нову кнопку/.test(error.message));
  await assert.rejects(browser.fetch('/api/regions'), error => error.status === 401);
  assert.equal(browser.requests.length, 1);
  assert.equal(browser.events.length, 1);
  assert.equal(browser.events[0].type, 'telegram-webapp-auth-required');
  assert.equal(browser.window.TelegramWebAppRequest.authenticationRequired, true);
  assert.equal(JSON.stringify(browser.events).includes('private server diagnostic'), false);
});

test('Authenticated binary responses can be read without putting credentials in image URLs', async () => {
  const browser = client({ responder: () => new Response(new Uint8Array([137, 80, 78, 71]), { headers: { 'Content-Type': 'image/png' } }) });
  const response = await browser.fetch('/api/subscriptions/owned/schedule.png');
  assert.deepEqual([...new Uint8Array(await response.arrayBuffer())], [137, 80, 78, 71]);
  assert.equal(browser.requests[0].options.headers.get('X-Telegram-Init-Data'), rawInitData);
});

test('Concurrent unauthorized responses produce one terminal authorization event', async () => {
  const releases = [];
  const browser = client({ responder: () => new Promise(resolve => releases.push(resolve)) });
  const first = browser.fetch('/api/cities');
  const second = browser.fetch('/api/streets');
  const results = Promise.allSettled([first, second]);
  for (const release of releases) release(new Response('', { status: 401 }));
  const settled = await results;
  assert.ok(settled.every(result => result.status === 'rejected' && result.reason.status === 401));
  assert.equal(browser.events.length, 1);
});

test('Address request wrapper sends auth and does not retry unauthorized responses', async () => {
  const browser = client({ responder: () => new Response('', { status: 401 }) });
  Object.assign(browser.context, {
    RequestRetryCount: 2, RequestTimeoutMs: 1000, RequestRetryDelayMs: 1,
    beginLoadingRequest() {}, endLoadingRequest() {}, sleep: async () => {}
  });
  const helpers = appSource.slice(appSource.indexOf('const shouldRetryStatus ='), appSource.indexOf('const setStatus ='));
  const request = appSource.slice(appSource.indexOf('const fetchJson ='), appSource.indexOf('const toQuery ='));
  vm.runInContext(`${helpers}\n${request}\nglobalThis.request = fetchJson;`, browser.context);
  await assert.rejects(browser.context.request('/api/regions'), error => error.status === 401);
  assert.equal(browser.requests.length, 1);
  assert.equal(browser.requests[0].options.headers.get('X-Telegram-Init-Data'), rawInitData);
});

test('Unauthorized prefix discovery stops address initialization without falling back to public API', async () => {
  const browser = client({ responder: () => new Response('', { status: 401 }) });
  const elements = new Map();
  browser.context.console = { error() {} };
  browser.context.document = {
    documentElement: { dataset: {} },
    getElementById(id) {
      if (!elements.has(id)) elements.set(id, {
        id, style: {}, parentElement: null, disabled: false, textContent: '',
        classList: { add() {}, toggle() {} },
        closest: () => null, querySelector: () => null, addEventListener() {}
      });
      return elements.get(id);
    },
    addEventListener() {}, querySelectorAll: () => [...elements.values()]
  };
  vm.runInContext(appSource, browser.context);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(browser.requests.length, 1);
  assert.equal(browser.requests[0].url, 'https://bot.example.test/api-prefix');
  assert.equal(browser.requests[0].options.headers.get('X-Telegram-Init-Data'), rawInitData);
  assert.match(elements.get('statusText').textContent, /меню бота.*нову кнопку/);
  assert.equal(elements.get('confirmBtn').disabled, true);
});

function settingsClient({ unauthorized = false } = {}) {
  const elements = new Map();
  const getElement = id => {
    if (!elements.has(id)) elements.set(id, {
      value: '', checked: true, disabled: false, style: {}, textContent: '', className: '',
      classList: { toggle() {} }, handlers: {},
      addEventListener(name, handler) { this.handlers[name] = handler; }
    });
    return elements.get(id);
  };
  const browser = client({
    initData: '', // Old reply-keyboard forms retain sendData compatibility.
    query: '?subscriptionId=subscription-owned',
    responder: url => url.endsWith('/api-prefix')
      ? new Response(JSON.stringify({ apiPrefix: 'custom-api' }))
      : unauthorized ? new Response('', { status: 401 })
        : new Response(JSON.stringify({ addressLabel: 'Saved address', groupKey: 'GPV1.1', settings: {} }))
  });
  const dom = {};
  let sent = 0;
  browser.window.Telegram.WebApp.sendData = () => { sent++; };
  browser.window.location.search = '?subscriptionId=subscription-owned';
  browser.context.document = {
    getElementById: getElement,
    querySelectorAll: () => [...elements.values()],
    addEventListener: (name, handler) => { dom[name] = handler; }
  };
  vm.runInContext(postSource, browser.context);
  dom.DOMContentLoaded();
  return { ...browser, elements, sent: () => sent, getElement };
}

test('Legacy post settings keeps sendData while using the authenticated request wrapper', async () => {
  const browser = settingsClient();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(browser.requests.length, 2);
  assert.equal(browser.requests[1].url, 'https://bot.example.test/custom-api/post-settings?subscriptionId=subscription-owned');
  for (const request of browser.requests) assert.equal(request.options.headers.get('X-Telegram-Init-Data'), null);
  assert.equal(browser.getElement('addressInfo').textContent, 'Saved address');
  browser.getElement('saveBtn').handlers.click();
  assert.equal(browser.sent(), 1);
});

test('Unauthorized post settings hides private form, explains reopening, and prevents sendData', async () => {
  const browser = settingsClient({ unauthorized: true });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(browser.requests.length, 2);
  assert.equal(browser.getElement('settingsForm').style.display, 'none');
  assert.match(browser.getElement('errorState').textContent, /меню бота.*нову кнопку/);
  assert.equal(browser.getElement('saveBtn').disabled, true);
  browser.getElement('saveBtn').handlers.click();
  assert.equal(browser.sent(), 0);
});

test('Unauthorized group lookup does not reopen manual fallback or enable confirmation', async () => {
  const browser = client();
  const button = { disabled: false };
  let groupLookups = 0;
  Object.assign(browser.context, {
    state: { addressReviewToken: 0, stage: 'confirmAddress' },
    addressReviewNextBtn: button,
    isAddressFormReady: () => true,
    hideAllDropdowns() {}, setStatus() {}, applyModeVisibility() {}, updateConfirmState() {},
    clearGroupSelection() {}, loadGroups: async () => { groupLookups++; },
    resolveAddressGroupForCurrentAddress: async () => {
      browser.window.TelegramWebAppRequest = { authenticationRequired: true };
    }
  });
  const flow = appSource.slice(appSource.indexOf('const openGroupConfirmationStep ='), appSource.indexOf('const enableAddressManualGroupMode ='));
  vm.runInContext(`${flow}\nglobalThis.openGroup = openGroupConfirmationStep;`, browser.context);
  await browser.context.openGroup();
  assert.equal(groupLookups, 0);
  assert.equal(button.disabled, true);
  assert.equal(browser.context.state.stage, 'confirmAddress');
});

test('Both pages load authenticated helper before their client and all backend fetch paths use it', () => {
  for (const [html, clientFile] of [['index.html', 'app.js'], ['post-settings.html', 'post-settings.js']]) {
    const source = read(html);
    const scripts = [...source.matchAll(/<script\s+src="\/?([^"?]+)\?v=[^"]+"/g)].map(match => match[1]);
    assert.ok(scripts.indexOf('telegram-request.js') >= 0);
    assert.ok(scripts.indexOf('telegram-request.js') < scripts.indexOf(clientFile));
  }
  for (const source of [appSource, postSource]) {
    assert.equal(/(?<!\.)\bfetch\(/.test(source), false, 'No uncredentialed fetch should remain');
    assert.equal(source.includes('initDataUnsafe'), false);
    assert.equal(source.includes('localStorage'), false);
  }
});
