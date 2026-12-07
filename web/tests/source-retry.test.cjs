const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../wwwroot/app.js'), 'utf8');
const telegramRequestSource = fs.readFileSync(path.join(__dirname, '../wwwroot/telegram-request.js'), 'utf8');
const helpers = source.slice(source.indexOf('const shouldRetryStatus ='), source.indexOf('const setStatus ='));
const request = source.slice(source.indexOf('const fetchJson ='), source.indexOf('const toQuery ='));

const createRequest = (status, retryAfter = null) => {
  let calls = 0;
  const context = vm.createContext({
    AbortController,
    Headers,
    URL,
    URLSearchParams,
    setTimeout,
    clearTimeout,
    RequestRetryCount: 2,
    RequestTimeoutMs: 1000,
    RequestRetryDelayMs: 350,
    beginLoadingRequest() {},
    endLoadingRequest() {},
    sleep: async () => {},
    window: { location: { href: 'https://test.invalid/', origin: 'https://test.invalid' } },
    fetch: async () => {
      calls++;
      if (status === 'network-error') throw new Error('Connection lost');
      return {
        ok: status >= 200 && status < 300,
        status,
        headers: { get: () => retryAfter },
        text: async () => 'Source temporarily unavailable',
        json: async () => ['13']
      };
    }
  });
  vm.runInContext(`${telegramRequestSource}\n${helpers}\n${request}\nglobalThis.makeRequest = fetchJson;`, context);
  return { request: () => context.makeRequest('/local-test-only'), calls: () => calls };
};

for (const status of [429, 502]) {
  test(`HTTP ${status} does not immediately repeat source lookup`, async () => {
    const client = createRequest(status);
    await assert.rejects(client.request());
    assert.equal(client.calls(), 1);
  });
}

test('Retry-After prevents immediate HTTP 503 retry', async () => {
  const client = createRequest(503, '300');
  await assert.rejects(client.request());
  assert.equal(client.calls(), 1);
});

test('Ordinary HTTP 500 and network failures retain bounded retries', async () => {
  for (const status of [500, 'network-error']) {
    const client = createRequest(status);
    await assert.rejects(client.request());
    assert.equal(client.calls(), 3);
  }
});

test('Successful catalog response is returned after one request', async () => {
  const client = createRequest(200);
  assert.deepEqual(await client.request(), ['13']);
  assert.equal(client.calls(), 1);
});
