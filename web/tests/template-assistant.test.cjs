const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const read = file => fs.readFileSync(path.join(__dirname, '../wwwroot', file), 'utf8');
const html = name => '<!doctype html><html><head></head><body><main><h1>' + name + '</h1><section>{{schedule}}</section></main></body></html>';
const balance = { enabled: true, authenticated: true, dailyLimit: 100000, usedTokens: 500, remainingTokens: 99500, resetsAt: '2026-11-10T00:00:00+02:00' };

function assistant({ account = balance, reply, token = 'A'.repeat(43), statusReply } = {}) {
  const elements = new Map(), requests = [], applied = [], previews = [];
  const element = id => {
    if (!elements.has(id)) elements.set(id, { id, value: '', hidden: false, disabled: false, handlers: {}, style: {}, textContent: '',
      classList: { toggle() {} }, addEventListener(name, handler) { this.handlers[name] = handler; }, setAttribute() {},
      showModal() { this.open = true; }, close() { this.open = false; this.handlers.close?.(); } });
    return elements.get(id);
  };
  const document = { getElementById: element, createElement: () => element('gptProposalDialog'), body: { append() {} } };
  const window = { document, addEventListener() {} };
  const timers = new Map(); let nextTimer = 0;
  const context = vm.createContext({ window, TextEncoder, Intl, AbortController,
    setTimeout(callback, delay) { const id = ++nextTimer; timers.set(id, { callback, delay }); return id; },
    clearTimeout(id) { timers.delete(id); } });
  vm.runInContext(read('schedule-template-core.js'), context);
  vm.runInContext(read('template-assistant.js'), context);
  const state = { source: html('Original'), scope: 'address', revision: 1, valid: true, importPending: false };
  let authLost = false;
  const api = window.TemplateGptAssistant.create({ document, core: window.ScheduleTemplateCore, token,
    apiBase: () => '/api-stage', getState: () => ({ ...state }), onAuthLost: () => { authLost = true; },
    fetch: async (url, options) => {
      requests.push({ url, options });
      if (url.endsWith('/status')) return statusReply ? statusReply(url, options) : new Response(JSON.stringify(account));
      return reply ? reply(url, options) : new Response(JSON.stringify({ message: 'Новий заголовок', html: html('GPT'), usage: { ...balance, usedTokens: 900, remainingTokens: 99100 } }));
    },
    apply: source => { applied.push(source); state.source = source; state.revision++; },
    renderProposal: (_, source) => { previews.push(source); }
  });
  element('gptPrompt').value = 'Зміни заголовок';
  return { api, element, requests, applied, previews, state, authLost: () => authLost,
    expire() { const timer = timers.values().next().value; assert.ok(timer, 'A request deadline must exist.'); timer.callback(); }, timers };
}

test('GPT opens a validated design immediately and applies it only once through the editor adapter', async () => {
  const page = assistant(); await page.api.start(); await page.api.send();
  const request = page.requests.find(item => item.options.method === 'POST');
  assert.equal(request.url, '/api-stage/template-editor/assistant');
  assert.deepEqual(JSON.parse(request.options.body), { prompt: 'Зміни заголовок', html: html('Original'), scope: 'address' });
  assert.equal(request.options.headers['X-Template-Assistant-Token'], 'A'.repeat(43));
  assert.equal(request.options.credentials, 'omit');
  assert.equal(page.applied.length, 0);
  assert.equal(page.element('gptResult').hidden, false);
  assert.equal(page.element('gptProposalDialog').open, true);
  assert.equal(page.element('gptProposalMessage').textContent, 'Новий заголовок');
  assert.equal(page.element('gptApplyPreview').disabled, false);
  assert.deepEqual(page.previews, [html('GPT')]);
  page.element('gptClosePreview').handlers.click();
  assert.equal(page.element('gptProposalDialog').open, false);
  assert.equal(page.applied.length, 0);
  page.element('gptPreview').handlers.click();
  assert.equal(page.element('gptProposalDialog').open, true);
  page.element('gptApplyPreview').handlers.click(); assert.deepEqual(page.applied, [html('GPT')]);
  assert.equal(page.element('gptProposalDialog').open, false);
  page.api.apply(); assert.equal(page.applied.length, 1);
});

test('A healthy GPT account hides service details and daily quota until 80 percent has been used', async () => {
  for (const remainingTokens of [100000, 99500, 20001]) {
    const page = assistant({ account: { ...balance, remainingTokens, usedTokens: 100000 - remainingTokens } });
    await page.api.start();
    assert.equal(page.element('gptAccess').hidden, true);
    assert.equal(page.element('gptAccess').textContent, '');
    assert.equal(page.element('gptBudget').hidden, true);
    assert.equal(page.element('gptBalance').textContent, '');
    assert.equal(page.element('gptReload').hidden, true);
    assert.equal(page.element('gptSend').textContent, 'Оновити дизайн з GPT');
    assert.equal(page.element('gptSend').disabled, false);
  }
});

test('The quota warning starts exactly at 80 percent used and shows only the remaining percentage', async () => {
  for (const [remainingTokens, percent] of [[20000, 20], [10000, 10], [1, 1]]) {
    const page = assistant({ account: { ...balance, remainingTokens, usedTokens: 100000 - remainingTokens } });
    await page.api.start();
    assert.equal(page.element('gptAccess').hidden, true);
    assert.equal(page.element('gptBudget').hidden, false);
    assert.equal(page.element('gptBalance').textContent, 'Залишилось ' + percent + '% ліміту');
    assert.equal(page.element('gptMeter').max, 100);
    assert.equal(page.element('gptMeter').value, percent);
    assert.equal(page.element('gptReload').hidden, true);
    assert.doesNotMatch(page.element('gptBalance').textContent, /токен|Поновлення|2026|100000/);
  }
});

test('An exhausted quota is explained briefly without raw token counts or reset dates', async () => {
  const page = assistant({ account: { ...balance, usedTokens: 100000, remainingTokens: 0 } });
  await page.api.start();
  assert.equal(page.element('gptBudget').hidden, false);
  assert.equal(page.element('gptMeter').value, 0);
  assert.equal(page.element('gptBalance').textContent, 'Денний ліміт вичерпано. Спробуйте завтра.');
  assert.equal(page.element('gptSend').disabled, true);
  assert.equal(page.element('gptReload').hidden, false);
});

test('Concurrent clicks send once and a response cannot overwrite edits made while GPT is working', async () => {
  let release;
  const page = assistant({ reply: () => new Promise(resolve => { release = resolve; }) });
  await page.api.start();
  const sending = page.api.send(); await page.api.send();
  assert.equal(page.requests.filter(item => item.options.method === 'POST').length, 1);
  page.state.source = html('New manual edit'); page.state.revision++;
  release(new Response(JSON.stringify({ message: 'Old result', html: html('GPT') })));
  await sending;
  assert.equal(page.api.snapshot().stale, true);
  assert.equal(page.element('gptApply').disabled, true);
  assert.equal(page.element('gptApplyPreview').disabled, true);
  assert.equal(page.element('gptPreview').disabled, true);
  assert.notEqual(page.element('gptProposalDialog').open, true);
  assert.deepEqual(page.previews, []);
  page.api.preview(); assert.deepEqual(page.previews, []);
  page.api.apply(); assert.equal(page.applied.length, 0);
});

test('Scope, revision, invalid HTML and pending imports prevent a response from opening over current editing', async () => {
  for (const edit of [state => { state.scope = 'region'; }, state => { state.revision++; },
    state => { state.valid = false; }, state => { state.importPending = true; }]) {
    let release;
    const page = assistant({ reply: () => new Promise(resolve => { release = resolve; }) });
    await page.api.start();
    const sending = page.api.send();
    edit(page.state);
    release(new Response(JSON.stringify({ message: 'Old result', html: html('GPT') })));
    await sending;
    assert.notEqual(page.element('gptProposalDialog').open, true);
    assert.equal(page.element('gptApplyPreview').disabled, true);
    assert.deepEqual(page.previews, []);
    page.api.apply(); assert.equal(page.applied.length, 0);
  }
});

test('Editing after a result opens closes its outdated preview and prevents applying it', async () => {
  const page = assistant(); await page.api.start(); await page.api.send();
  page.state.source = html('New manual edit'); page.state.revision++;
  page.api.refresh();
  assert.equal(page.element('gptProposalDialog').open, false);
  assert.equal(page.element('gptApplyPreview').disabled, true);
  page.api.apply(); assert.equal(page.applied.length, 0);
});

test('Anonymous, disabled and exhausted accounts cannot start a paid request', async () => {
  for (const account of [{ ...balance, authenticated: false }, { ...balance, enabled: false }, { ...balance, remainingTokens: 0 }]) {
    const page = assistant({ account }); await page.api.start(); await page.api.send();
    assert.equal(page.element('gptSend').disabled, true);
    assert.equal(page.requests.some(item => item.options.method === 'POST'), false);
  }
});

test('Missing authentication and disabled service keep concise access guidance visible', async () => {
  for (const account of [{ ...balance, authenticated: false }, { ...balance, enabled: false }]) {
    const page = assistant({ account }); await page.api.start();
    assert.equal(page.element('gptAccess').hidden, false);
    assert.equal(page.element('gptBudget').hidden, true);
    assert.equal(page.element('gptBalance').textContent, '');
    assert.equal(page.element('gptReload').hidden, !account.authenticated);
    assert.match(page.element('gptAccess').textContent, account.authenticated ? /недоступний.*пізніше/ : /редактор.*Telegram/);
  }
});

test('A quota response updates the shared budget and preserves the original template', async () => {
  const page = assistant({ reply: async () => new Response(JSON.stringify({ error: 'Ліміт вичерпано.',
    usage: { ...balance, usedTokens: 100000, remainingTokens: 0 } }), { status: 429 }) });
  await page.api.start(); await page.api.send();
  assert.match(page.element('gptStatus').textContent, /Ліміт вичерпано/);
  assert.equal(page.state.source, html('Original'));
  assert.equal(page.api.snapshot().proposal, null);
});

test('Expired identity clears the private browser capability and does not reuse it on retry', async () => {
  const page = assistant({ reply: async () => new Response(JSON.stringify({ error: 'Увійдіть знову.' }), { status: 401 }) });
  await page.api.start(); await page.api.send();
  assert.equal(page.authLost(), true);
  const statusRequests = page.requests.filter(item => item.url.endsWith('/status'));
  assert.equal(statusRequests.at(-1).options.headers['X-Template-Assistant-Token'], undefined);
});

test('Unsafe GPT HTML is rejected before creating a preview or apply action', async () => {
  const page = assistant({ reply: async () => new Response(JSON.stringify({ message: 'Unsafe', html: html('<script>alert(1)</script>') })) });
  await page.api.start(); await page.api.send();
  assert.equal(page.api.snapshot().proposal, null);
  assert.equal(page.element('gptResult').hidden, true);
  assert.equal(page.applied.length, 0);
  assert.notEqual(page.element('gptProposalDialog').open, true);
  assert.deepEqual(page.previews, []);
});

test('Oversize HTML and invalid source cannot consume GPT quota', async () => {
  const page = assistant(); await page.api.start();
  page.state.source = html('X'.repeat(49 * 1024));
  await page.api.send();
  assert.match(page.element('gptStatus').textContent, /48 КіБ/);
  page.state.valid = false;
  await page.api.send();
  assert.equal(page.requests.some(item => item.options.method === 'POST'), false);
});

test('A stalled GPT request times out without retrying or blocking the editor controls forever', async () => {
  const page = assistant({ reply: (_, options) => new Promise((_, reject) => {
    options.signal.addEventListener('abort', () => reject(new DOMException('Timed out', 'AbortError')));
  }) });
  await page.api.start();
  const pending = page.api.send();
  assert.equal(page.api.snapshot().busy, true);
  page.expire(); await pending;
  assert.equal(page.api.snapshot().busy, false);
  assert.equal(page.element('gptReload').disabled, false);
  assert.equal(page.element('gptReload').hidden, false);
  assert.equal(page.element('gptPrompt').disabled, false);
  assert.equal(page.requests.filter(item => item.options.method === 'POST').length, 1);
  assert.match(page.element('gptStatus').textContent, /Час очікування/);
  assert.equal(page.state.source, html('Original'));
  assert.equal(page.timers.size, 0);
});

test('Status and response body reads have deadlines and leave a manual recovery action', async () => {
  let readingBody = false;
  const page = assistant({ statusReply: (_, options) => Promise.resolve({ ok: true, status: 200,
    json: () => { readingBody = true; return new Promise((_, reject) => options.signal.addEventListener('abort', () => reject(new DOMException('Timed out', 'AbortError')))); } }) });
  const pending = page.api.start();
  for (let i = 0; i < 10 && !readingBody; i++) await Promise.resolve();
  assert.equal(readingBody, true);
  page.expire(); await pending;
  assert.equal(page.element('gptSend').disabled, true);
  assert.equal(page.element('gptReload').disabled, false);
  assert.equal(page.element('gptReload').hidden, false);
  assert.equal(page.element('gptAccess').hidden, false);
  assert.match(page.element('gptAccess').textContent, /Час очікування/);
  assert.equal(page.timers.size, 0);
});

test('A connection error shows recovery and a successful manual refresh hides the service notice again', async () => {
  let offline = true;
  const page = assistant({ statusReply: async () => {
    if (offline) throw new TypeError('Failed to fetch');
    return new Response(JSON.stringify(balance));
  } });
  await page.api.start();
  assert.equal(page.element('gptAccess').hidden, false);
  assert.match(page.element('gptAccess').textContent, /Немає зв’язку.*Оновити доступ/);
  assert.equal(page.element('gptReload').hidden, false);
  assert.equal(page.element('gptSend').disabled, true);
  offline = false;
  await page.element('gptReload').handlers.click();
  assert.equal(page.element('gptAccess').hidden, true);
  assert.equal(page.element('gptAccess').textContent, '');
  assert.equal(page.element('gptReload').hidden, true);
  assert.equal(page.element('gptSend').disabled, false);
  assert.equal(page.requests.some(item => item.options.method === 'POST'), false);
});
