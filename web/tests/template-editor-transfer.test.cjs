const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/template-editor-transfer.js'), 'utf8');
const token = 'A'.repeat(43);
const html = '<!doctype html><html><body><main>{{schedule}}</main></body></html>';

function client({ platform = 'android', version = true, https = true, request, presetId = 'custom', grant, preferBotTemplate } = {}) {
  const requests = [], statuses = [], opened = [], native = [];
  let template = { html, scope: 'address', filename: 'my-template.html', presetId };
  const tg = { platform, openLink(url, options) { opened.push({ url, options, native: true }); },
    isVersionAtLeast: () => version, downloadFile(params, callback) { native.push({ params, callback }); } };
  const window = { location: { href: (https ? 'https:' : 'http:') + '//bot.example.test/post-settings.html?subscriptionId=private#launch=secret-launch' },
    Telegram: { WebApp: tg }, open(url, target, features) { opened.push({ url, target, features }); } };
  const context = vm.createContext({ window, URL, TextEncoder, AbortController });
  vm.runInContext(source, context);
  const transfer = window.TemplateEditorTransfer.create({
    apiBase: '/api-stage', subscriptionId: 'owner/exact', getTemplate: () => template, grant, preferBotTemplate,
    request: async (url, options) => {
      requests.push({ url, options });
      return request ? request(url, options, requests.length)
        : new Response(JSON.stringify({ token, expiresAt: new Date(Date.now() + 3600000).toISOString(), fileName: 'chosen.html' }), { status: 201 });
    },
    onStatus: (message, detail) => statuses.push({ message, detail })
  });
  return { transfer, requests, statuses, opened, native, tg, setTemplate(value) { template = { ...template, ...value }; } };
}

test('Transfer prepares a scoped draft and exports no Telegram credentials into browser URLs', async () => {
  const form = client();
  const ready = await form.transfer.prepare();
  assert.equal(ready.ready, true);
  assert.equal(form.requests[0].url, 'https://bot.example.test/api-stage/template-editor-sessions?subscriptionId=owner%2Fexact');
  assert.deepEqual(JSON.parse(form.requests[0].options.body), { html, scope: 'address', filename: 'my-template.html' });
  assert.equal(ready.editorUrl, 'https://bot.example.test/template-editor.html?scope=address#draft=' + token);
  assert.equal(ready.downloadUrl, 'https://bot.example.test/api-stage/template-editor/download/' + token);
  assert.doesNotMatch(ready.editorUrl, /launch|private|owner|subscriptionId/);
  form.transfer.openEditor();
  assert.equal(form.opened.length, 1);
  assert.equal(form.opened[0].native, true);
  assert.equal(form.opened[0].options.try_instant_view, false);
});

test('The GPT capability is transferred separately in the editor fragment and never in the download URL', async () => {
  const assistantToken = 'B'.repeat(43);
  const form = client({ request: async () => new Response(JSON.stringify({ token, assistantToken,
    expiresAt: new Date(Date.now() + 3600000).toISOString() }), { status: 201 }) });
  const ready = await form.transfer.prepare();
  const url = new URL(ready.editorUrl);
  assert.equal(url.hash, '#draft=' + token + '&assistant=' + assistantToken);
  assert.equal(url.searchParams.has('assistant'), false);
  assert.doesNotMatch(ready.downloadUrl, new RegExp(assistantToken));
  assert.equal(form.requests[0].options.body.includes(assistantToken), false);
});

test('Reopening the current bot design bypasses cached HTML without losing a deliberate draft transfer', async () => {
  let current = true;
  const grant = 'G'.repeat(43);
  const form = client({ grant: () => grant, presetId: 'standard', preferBotTemplate: () => current });
  const prepared = await form.transfer.prepare();
  const direct = form.transfer.openEditor();
  assert.equal(direct.editorUrl, 'https://bot.example.test/template-editor.html?scope=address#grant=' + grant);
  assert.equal(form.statuses.at(-1).detail.editorUrl, direct.editorUrl);
  current = false;
  assert.equal(form.transfer.openEditor().editorUrl, prepared.editorUrl);
  assert.match(prepared.editorUrl, /#draft=/);
  assert.equal(form.requests.length, 1);
});

test('A slow preparation cannot replace the link for the current bot design', async () => {
  let release;
  const form = client({ grant: 'G'.repeat(43), preferBotTemplate: () => true,
    request: () => new Promise(resolve => { release = resolve; }) });
  const pending = form.transfer.prepare();
  const opened = form.transfer.openEditor();
  release(new Response(JSON.stringify({ token, expiresAt: new Date(Date.now() + 3600000).toISOString() })));
  assert.equal((await pending).stale, true);
  assert.equal(form.statuses.at(-1).detail.editorUrl, opened.editorUrl);
  assert.equal(form.opened.length, 1);
});

test('Fresh preparation is reused only for the exact HTML, scope and file name', async () => {
  const form = client();
  await form.transfer.prepare();
  await form.transfer.prepare();
  assert.equal(form.requests.length, 1);
  await form.transfer.prepare({ html, scope: 'region', filename: 'regional.html' });
  assert.equal(form.requests.length, 2);
  assert.equal(JSON.parse(form.requests[1].options.body).scope, 'region');
  form.transfer.invalidate();
  await form.transfer.prepare();
  assert.equal(form.requests.length, 3);
});

test('Native download uses an HTTPS attachment and reports acceptance separately from saved files', async () => {
  const form = client();
  await form.transfer.prepare();
  const result = form.transfer.download();
  assert.equal(result.requested, true);
  assert.equal(form.native[0].params.url, 'https://bot.example.test/api-stage/template-editor/download/' + token);
  assert.equal(form.native[0].params.file_name, 'chosen.html');
  form.native[0].callback(true);
  assert.match(form.statuses.at(-1).message, /прийняв запит/);
  assert.doesNotMatch(form.statuses.at(-1).message, /HTML завантажено|успішно збережено/);
  form.native[0].callback(false);
  assert.match(form.statuses.at(-1).message, /скасовано/);
});

for (const variant of [{ version: false }, { https: false }, { platform: 'unknown' }]) {
  test('Unsupported download opens the browser editor: ' + JSON.stringify(variant), async () => {
    const form = client(variant);
    await form.transfer.prepare();
    const result = form.transfer.download();
    assert.equal(result.opened, true);
    assert.equal(form.native.length, 0);
    assert.equal(form.opened.length, 1);
    assert.match(form.opened[0].url, /template-editor\.html\?scope=address#draft=/);
    if (variant.platform === 'unknown') assert.equal(form.opened[0].features, 'noopener,noreferrer');
    assert.match(form.statuses.at(-1).message, /редактор у браузері/);
  });
}

test('A cold custom click prepares but never tries to open a window after asynchronous work', async () => {
  let release;
  const form = client({ request: () => new Promise(resolve => { release = resolve; }) });
  const action = form.transfer.openEditor();
  assert.equal(action.preparing, true);
  const preparation = form.transfer.prepare();
  assert.equal(form.requests.length, 1);
  assert.equal(form.opened.length, 0);
  release(new Response(JSON.stringify({ token, expiresAt: new Date(Date.now() + 3600000).toISOString() }), { status: 201 }));
  await preparation;
  assert.equal(form.opened.length, 0);
  form.transfer.openEditor();
  assert.equal(form.opened.length, 1);
});

test('Built-in designs prepare the exact selected HTML instead of silently falling back to a public base', async () => {
  const form = client({ presetId: 'dark' });
  assert.equal(form.transfer.openEditor().preparing, true);
  assert.equal(form.requests.length, 1);
  assert.equal(form.opened.length, 0);
  await form.transfer.prepare();
  form.transfer.openEditor();
  assert.equal(form.opened[0].url, 'https://bot.example.test/template-editor.html?scope=address&preset=dark#draft=' + token);
});

test('A failed built-in handoff explicitly identifies its public fallback as a base without transferred changes', async () => {
  const form = client({ presetId: 'standard', request: () => { throw new Error('Preparation failed'); } });
  const result = await form.transfer.prepare();
  assert.equal(result.ready, false);
  assert.equal(result.fallbackBase, true);
  assert.equal(form.statuses.at(-1).detail.fallbackBase, true);
  assert.match(form.statuses.at(-1).message, /базовий шаблон без перенесення змін/);
  assert.equal(result.editorUrl, 'https://bot.example.test/template-editor.html?scope=address&preset=standard');
  assert.equal(form.opened.length, 0);
});

test('A slow previous preparation cannot replace the current selection or its URL', async () => {
  let release;
  const form = client({ request: (_, __, count) => count === 1 ? new Promise(resolve => { release = resolve; })
    : new Response(JSON.stringify({ token: 'B'.repeat(43), expiresAt: new Date(Date.now() + 3600000).toISOString() }), { status: 201 }) });
  const first = form.transfer.prepare();
  form.setTemplate({ html: html.replace('<main>', '<main class="new">') });
  await form.transfer.prepare();
  release(new Response(JSON.stringify({ token, expiresAt: new Date(Date.now() + 3600000).toISOString() }), { status: 201 }));
  assert.equal((await first).stale, true);
  form.transfer.openEditor();
  assert.ok(form.opened[0].url.endsWith('draft=' + 'B'.repeat(43)));
});

test('A late native download callback cannot replace a newer template handoff', async () => {
  const form = client({ request: (_, __, count) => new Response(JSON.stringify({ token: (count === 1 ? 'A' : 'B').repeat(43),
    expiresAt: new Date(Date.now() + 3600000).toISOString() }), { status: 201 }) });
  await form.transfer.prepare();
  form.transfer.download();
  form.setTemplate({ html: html.replace('<main>', '<main class="new">') });
  const next = await form.transfer.prepare();
  const statusCount = form.statuses.length;
  form.native[0].callback(true);
  assert.equal(form.statuses.length, statusCount);
  assert.equal(form.statuses.at(-1).detail.editorUrl, next.editorUrl);
});

test('Returning to a cached template cancels a pending handoff for another template', async () => {
  let release;
  const form = client({ request: (_, __, count) => count === 1
    ? new Response(JSON.stringify({ token, expiresAt: new Date(Date.now() + 3600000).toISOString() }), { status: 201 })
    : new Promise(resolve => { release = resolve; }) });
  const first = await form.transfer.prepare();
  form.setTemplate({ html: html.replace('<main>', '<main class="second">') });
  const pending = form.transfer.prepare();
  form.setTemplate({ html });
  assert.equal((await form.transfer.prepare()).editorUrl, first.editorUrl);
  assert.equal(form.requests[1].options.signal.aborted, true);
  release(new Response(JSON.stringify({ token: 'B'.repeat(43), expiresAt: new Date(Date.now() + 3600000).toISOString() }), { status: 201 }));
  assert.equal((await pending).stale, true);
  assert.equal(form.statuses.at(-1).detail.kind, 'ready');
  assert.equal(form.statuses.at(-1).detail.editorUrl, first.editorUrl);
});

test('A native download of an explicit draft override reports its own file despite the saved selection', async () => {
  const form = client();
  const draft = { html: html.replace('<main>', '<main class="draft">'), scope: 'region', filename: 'draft.html' };
  const prepared = await form.transfer.prepare(draft);
  form.transfer.download(draft);
  form.native[0].callback(true);
  assert.equal(form.statuses.at(-1).detail.editorUrl, prepared.editorUrl);
  assert.match(form.statuses.at(-1).message, /прийняв запит/);
});

test('Failed preparations can retry and server-provided external download paths are never used', async () => {
  const form = client({ request: (_, __, count) => {
    if (count === 1) throw new Error('network interrupted');
    return new Response(JSON.stringify({ token, expiresAt: new Date(Date.now() + 3600000).toISOString(),
      downloadPath: 'https://external.invalid/steal', fileName: '../../escape.html' }), { status: 201 });
  } });
  assert.equal((await form.transfer.prepare()).ready, false);
  const ready = await form.transfer.prepare();
  assert.equal(ready.ready, true);
  assert.equal(ready.fileName, 'schedule-template.html');
  assert.equal(new URL(ready.downloadUrl).origin, 'https://bot.example.test');
  assert.equal(form.requests.length, 2);
});

test('Malformed and expired capabilities never open or download any private content', async () => {
  for (const response of [{ token: 'bad', expiresAt: new Date(Date.now() + 3600000).toISOString() },
    { token: 'A'.repeat(44), expiresAt: new Date(Date.now() + 3600000).toISOString() },
    { token, expiresAt: new Date(Date.now() - 1000).toISOString() }]) {
    const form = client({ request: () => new Response(JSON.stringify(response), { status: 201 }) });
    assert.equal((await form.transfer.prepare()).ready, false);
    assert.equal(form.opened.length, 0);
    assert.equal(form.native.length, 0);
    assert.equal(form.statuses.at(-1).detail.kind, 'error');
  }
});
