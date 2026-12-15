const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const read = name => fs.readFileSync(path.join(__dirname, '../wwwroot', name), 'utf8');
const core = read('schedule-template-core.js');
const source = read('template-editor.js');
const html = (name = 'Original') => '<!doctype html><html><head><style>body{background:#eeeeee;color:#123456}'
  + '.schedule-state-yes{background-color:#22cc44}.schedule-state-no{background:#182a4a}.schedule-state-maybe{background:rgb(255,220,0)}</style></head>'
  + '<body data-schedule-layout="numeric"><main><h1>' + name + '</h1><section>{{schedule}}</section><p>{{date}}</p></main></body></html>';
const storage = initial => {
  const values = new Map(Object.entries(initial || {}));
  return { getItem: key => values.get(key) || null, setItem: (key, value) => values.set(key, value), removeItem: key => values.delete(key), values };
};

function editor({ fragment = '', query = '?preset=dark', saved = null, draftResponse, responder, gptFactory, wizardFactory, canvasFactory, propertiesFactory } = {}) {
  const elements = new Map(), requests = [], forms = [], frames = [];
  const element = id => {
    if (!elements.has(id)) elements.set(id, { id, value: '', hidden: false, disabled: false, style: {}, textContent: '', className: '', children: [], handlers: {}, clientWidth: 720,
      addEventListener(name, handler) { this.handlers[name] = handler; }, replaceChildren() { this.children = []; }, append(...values) { this.children.push(...values); },
      setAttribute() {}, classList: { toggle() {} }, focus() {}, select() { this.selected = true; } });
    return elements.get(id);
  };
  const document = { getElementById: element, events: {}, addEventListener(name, callback) { this.events[name] = callback; }, body: { append() {} },
    createElement(type) {
      const node = { tag: type, children: [], style: {}, handlers: {}, append(value) { this.children.push(value); }, remove() { this.removed = true; },
        getContext() { return null; }, addEventListener(name, handler) { this.handlers[name] = handler; }, setAttribute() {} };
      if (type === 'form') node.submit = () => forms.push(node);
      if (type === 'iframe') frames.push(node);
      return node;
    } };
  const window = { document, location: { href: 'https://bot.example.test/template-editor.html' + query + fragment },
    history: { state: {}, replaceState(_, __, url) { window.location.href = new URL(url, window.location.href).href; } },
    localStorage: storage(saved ? { 'dtek-template-editor-draft-v1': JSON.stringify(saved) } : {}), sessionStorage: storage(), events: {},
    addEventListener(name, handler) { this.events[name] = handler; },
    navigator: { clipboard: { writeText: async text => { window.copied = text; } } }, TemplateGptAssistant: gptFactory ? { create: gptFactory } : undefined,
    ScheduleTemplateWizard: wizardFactory ? { create: wizardFactory } : undefined,
    TemplateCanvasEditor: canvasFactory ? { create: canvasFactory } : undefined,
    ScheduleTemplateProperties: propertiesFactory ? { create: propertiesFactory } : undefined };
  window.fetch = async (url, options = {}) => {
    requests.push({ url, options });
    if (responder) { const response = await responder(url, options); if (response) return response; }
    if (url === '/api-prefix') return new Response(JSON.stringify({ apiPrefix: 'custom-api' }));
    if (url.includes('/catalog?')) return new Response(JSON.stringify({ scope: url.endsWith('region') ? 'region' : 'address',
      imageTemplateDefaultCss: ':where(.schedule-slot){height:34px}', imageTemplates: ['standard', 'dark', 'agenda', 'radial', 'timeline'].map(id => ({ id, label: id,
        html: html(id).replace('data-schedule-layout="numeric"', 'data-schedule-layout="' + (['agenda', 'radial', 'timeline'].includes(id) ? id : 'numeric') + '"') })) }));
    if (url.endsWith('/draft')) return draftResponse || new Response(JSON.stringify({ html: html('From Telegram'), scope: 'region' }));
    return new Response('{}', { status: 404 });
  };
  const context = vm.createContext({ window, document, TextEncoder, URL, URLSearchParams,
    setTimeout: (callback, delay) => delay === 30000 ? 0 : setTimeout(callback, delay), clearTimeout });
  vm.runInContext(core, context); vm.runInContext(source, context);
  const api = window.ScheduleTemplateEditor.create();
  return { api, window, document, requests, forms, frames, element, context };
}

test('A palette state replaces stronger inspector fills without discarding other states or typography', () => {
  const page = editor();
  const styles = ['schedule-slot', 'schedule-interval', 'schedule-segment', 'radial-segment']
    .map(variant => '<style id="schedule-canvas-' + variant + '-no-backgroundcolor">.' + variant + '.schedule-state-no{background:#ff0000!important}</style>').join('')
    + '<style id="schedule-canvas-radial-palette-radial-segment-no">body{--radial-no:#ff0000}</style>'
    + '<style id="schedule-canvas-schedule-slot-maybe-backgroundcolor">.schedule-slot.schedule-state-maybe{background:#eecc00!important}</style>'
    + '<style id="schedule-canvas-schedule-slot-no-fontsize">.schedule-slot.schedule-state-no{font-size:18px!important}</style>';
  const result = page.window.ScheduleTemplateEditor.alterDesign(html().replace('</head>', styles + '</head>'), 'Off', '#123456');
  assert.doesNotMatch(result, /id="schedule-canvas-(?:schedule-slot|schedule-interval|schedule-segment|radial-segment)-no-backgroundcolor"/);
  assert.doesNotMatch(result, /id="schedule-canvas-radial-palette-radial-segment-no"/);
  assert.match(result, /id="schedule-canvas-schedule-slot-maybe-backgroundcolor"/);
  assert.match(result, /id="schedule-canvas-schedule-slot-no-fontsize"/);
  assert.match(result, /schedule-state-first\{background:linear-gradient\(90deg,#123456 0 50%,#22cc44 50% 100%\)!important/);
});

test('The standalone editor loads public presets and renders a complete day without Telegram credentials', async () => {
  const page = editor(); await page.api.start();
  assert.equal(page.element('editorWorkspace').hidden, false);
  assert.equal(page.api.snapshot().source, html('dark'));
  assert.equal((page.element('templatePreview').srcdoc.match(/class="schedule-slot /g) || []).length, 24);
  assert.match(page.element('templatePreview').srcdoc, /script-src 'none'/);
  for (const request of page.requests) {
    assert.equal(request.options.credentials, 'omit');
    assert.equal(request.options.headers?.['X-Telegram-Init-Data'], undefined);
    assert.equal(request.options.headers?.['X-Telegram-Launch'], undefined);
  }
});

test('Read-only handoff tokens leave browser history and never overwrite a previous local draft', async () => {
  const token = 'A'.repeat(43);
  const saved = { version: 1, html: html('Old browser draft'), baseline: html('Old base'), scope: 'region', presetId: 'dark' };
  const page = editor({ fragment: '#draft=' + token, saved }); await page.api.start();
  assert.equal(page.api.snapshot().source, html('From Telegram'));
  assert.equal(page.api.snapshot().scope, 'region');
  assert.equal(page.window.location.href.includes(token), false);
  assert.equal(page.requests.find(item => item.url.endsWith('/draft')).options.headers['X-Template-Editor-Token'], token);
  assert.equal(JSON.parse(page.window.localStorage.getItem('dtek-template-editor-draft-v1')).html, saved.html);
  assert.equal(page.element('restoreBanner').hidden, false);
  await page.api.restoreDraft();
  assert.equal(page.api.snapshot().source, saved.html);
});

test('Expired handoff still leaves a usable public editor and explains reopening or importing', async () => {
  const page = editor({ fragment: '#draft=' + 'B'.repeat(43), draftResponse: new Response('{}', { status: 404 }) });
  await page.api.start();
  assert.equal(page.element('editorWorkspace').hidden, false);
  assert.equal(page.api.snapshot().valid, true);
  assert.match(page.element('errorState').textContent, /Посилання.*недоступне/);
  assert.equal(page.window.sessionStorage.getItem('dtek-template-editor-handoff-v1'), null);
});

test('Malformed handoff links explain the failure instead of silently impersonating the selected template', async () => {
  const page = editor({ fragment: '#draft=broken-link' }); await page.api.start();
  assert.equal(page.element('editorWorkspace').hidden, false);
  assert.match(page.element('errorState').textContent, /Посилання.*пошкоджене/);
  assert.equal(page.window.location.href.includes('broken-link'), false);
  assert.equal(page.requests.some(request => request.url.endsWith('/draft')), false);
});

test('Downloads submit the original placeholders in a real HTTP attachment form', async () => {
  const page = editor(); await page.api.start(); page.api.download();
  assert.equal(page.forms.length, 1);
  const form = page.forms[0];
  assert.equal(form.method, 'POST'); assert.equal(form.action, '/custom-api/template-editor/download');
  assert.equal(form.target, page.frames[0].name);
  assert.equal(form.children.find(input => input.name === 'html').value, html('dark'));
  assert.equal(form.children.find(input => input.name === 'filename').value, 'schedule-template-dark.html');
  assert.match(page.element('editorStatus').textContent, /Запит на збереження передано браузеру/);
  assert.doesNotMatch(page.element('editorStatus').textContent, /HTML завантажено|Файл збережено/);
});

test('Server validation failures appear in the editor and allow correcting the HTML', async () => {
  const page = editor(); await page.api.start();
  // A rule only the server knows (the editor itself now reports unsupported CSS while typing).
  page.api.setSource(html('Server only'));
  page.api.download();
  const frame = page.frames[0];
  frame.contentDocument = { body: { textContent: '' } }; frame.handlers.load();
  assert.doesNotMatch(page.element('editorStatus').className, /error/);
  frame.contentDocument.body.textContent = JSON.stringify({ error: 'Забагато атрибутів HTML-елемента.' });
  frame.handlers.load();
  assert.match(page.element('editorStatus').textContent, /Файл не збережено:.*Забагато атрибутів/);
  assert.match(page.element('editorStatus').className, /error/);
  assert.equal(frame.removed, true);
  assert.equal(page.api.snapshot().source.includes('Server only'), true);
  page.api.setSource(html('Corrected'));
  page.api.download();
  assert.equal(page.forms.length, 2);
  assert.doesNotMatch(page.element('editorStatus').className, /error/);
});

test('A late download validation error cannot replace the status of a more recent edit', async () => {
  const page = editor(); await page.api.start(); page.api.download();
  page.api.design('Off', '#aa3344');
  const status = page.element('editorStatus').textContent;
  const frame = page.frames[0];
  frame.contentDocument = { body: { textContent: JSON.stringify({ error: 'Old request failed.' }) } };
  frame.handlers.load();
  assert.equal(page.element('editorStatus').textContent, status);
  assert.equal(frame.removed, true);
});

test('A temporarily invalid heading placeholder can be corrected using the same visual field', async () => {
  const page = editor(); await page.api.start();
  page.api.setSource(html('{{group}}'));
  page.api.design('Heading', '{{grou}}');
  assert.equal(page.api.snapshot().valid, false);
  page.api.design('Heading', 'Мій графік');
  assert.equal(page.api.snapshot().valid, true);
  assert.match(page.api.snapshot().source, /<h1>Мій графік<\/h1>/);
});

test('Invalid source keeps the last valid preview and cannot download', async () => {
  const page = editor(); await page.api.start();
  const previous = page.element('templatePreview').srcdoc;
  page.api.setSource(html('Unsafe').replace('</body>', '<script>alert(1)</script></body>'));
  assert.equal(page.element('templatePreview').srcdoc, previous);
  assert.equal(page.element('downloadHtml').disabled, true);
  page.api.download(); assert.equal(page.forms.length, 0);
  assert.match(page.element('editorStatus').className, /error/);
});

test('A late file read cannot overwrite a newer edit', async () => {
  const page = editor(); await page.api.start();
  let release;
  const pending = page.api.importFile({ size: 100, text: () => new Promise(resolve => { release = resolve; }) });
  page.api.setSource(html('New edit'));
  release(html('Old import')); await pending;
  assert.equal(page.api.snapshot().source, html('New edit'));
  assert.equal(page.api.snapshot().importPending, false);
});

test('A slow catalog refresh cannot erase a file imported while it loads', async () => {
  let release, delayed = false;
  const page = editor({ responder: url => {
    if (delayed && url.endsWith('scope=address')) return new Promise(resolve => { release = resolve; });
  } });
  await page.api.start(); delayed = true;
  const changing = page.api.catalog('address', { preserve: true });
  await page.api.importFile({ size: 100, text: async () => html('Imported during scope change') });
  release(new Response(JSON.stringify({ scope: 'address', imageTemplates: [{ id: 'dark', html: html('Refreshed base') }] })));
  await changing;
  assert.equal(page.api.snapshot().source, html('Imported during scope change'));
  assert.equal(page.api.snapshot().scope, 'address');
});

test('A preset opened during a catalog refresh renders its refreshed editable HTML', async () => {
  let release, delayed = false;
  const page = editor({ query: '?preset=standard', responder: url => {
    if (delayed && url.endsWith('scope=address')) return new Promise(resolve => { release = resolve; });
    if (url.endsWith('scope=address')) return new Response(JSON.stringify({ scope: 'address', imageTemplates: [
      { id: 'standard', html: html('Address standard'), previewHtml: '<html><body>ADDRESS_NATIVE</body></html>' }
    ] }));
  } });
  await page.api.start(); delayed = true;
  const changing = page.api.catalog('address', { preserve: true });
  page.api.loadPreset('standard');
  release(new Response(JSON.stringify({ scope: 'address', imageTemplates: [
    { id: 'standard', html: html('Refreshed standard'), previewHtml: '<html><body>REFRESHED_NATIVE</body></html>' }
  ] })));
  await changing;
  assert.equal(page.api.snapshot().scope, 'address');
  assert.equal(page.api.snapshot().source, html('Refreshed standard'));
  assert.match(page.element('templatePreview').srcdoc, /<h1>Refreshed standard<\/h1>/);
  assert.equal((page.element('templatePreview').srcdoc.match(/class="schedule-slot /g) || []).length, 24);
  assert.doesNotMatch(page.element('templatePreview').srcdoc, /ADDRESS_NATIVE/);
});

test('A catalog response cannot cancel a file import that is still being read', async () => {
  let releaseCatalog, releaseFile, delayed = false;
  const page = editor({ responder: url => {
    if (delayed && url.endsWith('scope=address')) return new Promise(resolve => { releaseCatalog = resolve; });
  } });
  await page.api.start(); delayed = true;
  const changing = page.api.catalog('address', { preserve: true });
  const importing = page.api.importFile({ size: 100, text: () => new Promise(resolve => { releaseFile = resolve; }) });
  releaseCatalog(new Response(JSON.stringify({ scope: 'address', imageTemplates: [{ id: 'dark', html: html('Refreshed base') }] })));
  await changing;
  assert.equal(page.api.snapshot().importPending, true);
  releaseFile(html('Pending imported file')); await importing;
  assert.equal(page.api.snapshot().source, html('Pending imported file'));
  assert.equal(page.api.snapshot().scope, 'address');
  assert.equal(page.api.snapshot().importPending, false);
});

test('Restoring an old draft cannot overwrite an edit made while its catalog loads', async () => {
  let release, delayed = false;
  const saved = { version: 1, html: html('Old browser draft'), baseline: html('Old base'), scope: 'address', presetId: 'dark' };
  const page = editor({ saved, responder: url => {
    if (delayed && url.endsWith('scope=address')) return new Promise(resolve => { release = resolve; });
  } });
  await page.api.start(); delayed = true;
  const restoring = page.api.restoreDraft();
  page.api.setSource(html('More recent edit'));
  release(new Response(JSON.stringify({ scope: 'address', imageTemplates: [{ id: 'dark', html: html('Refreshed base') }] })));
  await restoring;
  assert.equal(page.api.snapshot().source, html('More recent edit'));
  assert.equal(page.api.snapshot().scope, 'address');
});

test('Changing one palette state preserves imported RGB and background-color for other states', async () => {
  const page = editor(); await page.api.start();
  page.api.design('Off', '#aa3344');
  const edited = page.api.snapshot().source;
  assert.match(edited, /\.schedule-state-yes\{background-color:#22cc44\}/);
  assert.match(edited, /\.schedule-state-maybe\{background:rgb\(255,220,0\)\}/);
  assert.match(edited, /linear-gradient\(90deg,#aa3344 0 50%,rgb\(255,220,0\) 50% 100%\)/);
  assert.doesNotMatch(edited, /\.schedule-state-yes,\.legend-yes\{background:/);
  assert.equal(page.element('designOn').value, '#22cc44');
  assert.equal(page.element('designMaybe').value, '#ffdc00');
});

test('Concept size controls target the actual interval and radial classes', async () => {
  const page = editor(); await page.api.start();
  for (const preset of ['agenda', 'radial', 'timeline']) {
    page.api.loadPreset(preset); page.api.design('Size', '24');
    const preview = page.element('templatePreview').srcdoc;
    assert.match(page.api.snapshot().source, /\.interval-range,\.radial-hour-label,\.timeline-axis\{font-size:24px!important\}/);
    assert.match(preview, preset === 'agenda' ? /class="interval-range/ : preset === 'radial' ? /class="radial-hour-label/ : /class="timeline-axis/);
    assert.equal(page.element('designRadius').disabled, preset === 'radial');
  }
});

test('Changing the radial font also styles the generated SVG text', async () => {
  const page = editor(); await page.api.start();
  page.api.loadPreset('radial'); page.api.design('Font', 'verdana');
  assert.equal(page.element('designFont').value, 'verdana');
  assert.match(page.api.snapshot().source, /body,body \*\{font-family:Verdana,sans-serif!important\}/);
  assert.match(page.element('templatePreview').srcdoc, /class="radial-dial"/);
});

test('Reset restores the current base and removes the local browser draft', async () => {
  const page = editor(); await page.api.start();
  page.api.design('Heading', 'ЖК <Сонце>');
  assert.match(page.api.snapshot().source, /ЖК &lt;Сонце&gt;/);
  assert.ok(page.window.localStorage.getItem('dtek-template-editor-draft-v1'));
  page.api.reset();
  assert.equal(page.api.snapshot().source, html('dark'));
  assert.equal(page.window.localStorage.getItem('dtek-template-editor-draft-v1'), null);
});

test('Clipboard failure reveals and selects editable source as a recoverable fallback', async () => {
  const page = editor(); await page.api.start();
  page.window.navigator.clipboard.writeText = async () => { throw new Error('denied'); };
  await page.api.copy();
  assert.equal(page.element('codePanel').hidden, false);
  assert.equal(page.element('htmlSource').selected, true);
  assert.match(page.element('editorStatus').textContent, /Ctrl\+C/);
});

test('A complete palette is one undoable change and redo restores its exported source', async () => {
  const page = editor(); await page.api.start();
  const original = page.api.snapshot().source;
  assert.equal(page.api.designBatch({ Background: '#101820', Panel: '#182a4a', Text: '#ffffff', Off: '#dd3344', Radius: 12 }), true);
  const changed = page.api.snapshot().source;
  assert.match(changed, /background:#101820/);
  assert.match(changed, /border-radius:12px/);
  page.api.undo();
  assert.equal(page.api.snapshot().source, original);
  assert.equal(page.element('undoEdit').disabled, true);
  page.api.redo();
  assert.equal(page.api.snapshot().source, changed);
  page.api.download();
  assert.equal(page.forms[0].children.find(input => input.name === 'html').value, changed);
});

test('An invalid explicit batch preserves source, undo history and the last valid design', async () => {
  const page = editor(); await page.api.start();
  const original = page.api.snapshot().source;
  assert.equal(page.api.designBatch({ Heading: '{{unknown}}' }), false);
  assert.equal(page.api.snapshot().source, original);
  assert.equal(page.api.snapshot().valid, true);
  assert.equal(page.element('undoEdit').disabled, true);
  assert.equal(page.element('downloadHtml').disabled, false);
});

test('Rapid edits in the same field undo together and a new edit clears redo', async () => {
  const page = editor(); await page.api.start();
  const original = page.api.snapshot().source;
  page.api.design('Heading', 'Р'); page.api.design('Heading', 'Рай'); page.api.design('Heading', 'Район');
  page.api.undo();
  assert.equal(page.api.snapshot().source, original);
  page.api.design('Footer', 'Інша правка');
  const changed = page.api.snapshot().source;
  assert.equal(page.element('redoEdit').disabled, true);
  page.api.redo();
  assert.equal(page.api.snapshot().source, changed);
});

test('Table choices restyle the schedule, read back into their controls and can be reset', async () => {
  const page = editor({ query: '?scope=region' }); await page.api.start();
  const original = page.api.snapshot().source;
  for (const [name, value, expected] of [['Corner', 'diagonal', /schedule-editor-table-corner">[^<]*flex-direction:column-reverse/],
    ['HourLabels', 'vertical', /\.schedule-hour\{writing-mode:vertical-rl!important/], ['HeaderPosition', 'bottom', /thead\{display:table-footer-group!important\}/],
    ['GroupNames', 'short', /\.schedule-group-prefix\{display:none!important\}/], ['CellContent', 'outage', /\.schedule-icon-yes,\.schedule-grid \.schedule-icon-yes\{display:none!important\}/]]) {
    page.api.design(name, value);
    assert.match(page.api.snapshot().source, expected, name);
    assert.equal(page.api.snapshot().valid, true, name);
  }
  // Choosing again replaces the rule instead of stacking a second one.
  page.api.design('Corner', 'empty');
  assert.equal((page.api.snapshot().source.match(/schedule-editor-table-corner/g) || []).length, 1);
  page.api.undo(); page.api.redo();
  assert.equal(page.element('designCorner').value, 'empty');
  assert.equal(page.element('designHeaderPosition').value, 'bottom');
  for (const name of ['Corner', 'HourLabels', 'HeaderPosition', 'GroupNames', 'CellContent']) page.api.design(name, '');
  assert.doesNotMatch(page.api.snapshot().source, /schedule-editor-table-/);
  assert.equal(page.api.snapshot().source.length, original.length);
});

test('Turning the table keeps the hours visible and enables only the choices that apply', async () => {
  const page = editor({ query: '?scope=region' }); await page.api.start();
  const standard = '<!doctype html><html><head><style>.schedule-table .schedule-time{display:none}</style></head>'
    + '<body data-schedule-layout="standard"><main>{{schedule}}</main></body></html>';
  page.element('htmlSource').value = standard; page.element('htmlSource').handlers.input?.();
  page.api.design('TableLayout', 'numeric');
  const turned = page.api.snapshot().source;
  assert.match(turned, /<body data-schedule-layout="numeric">/);
  assert.match(turned, /schedule-editor-table-autotime">\.schedule-table \.schedule-time,\.schedule-grid \.schedule-time\{display:flex!important/);
  assert.equal(page.element('designTableLayout').value, 'numeric');
  assert.equal(page.element('designCellContent').value, 'both');
  assert.equal(page.element('designCorner').disabled, true);
  assert.equal(page.element('designHeaderPosition').disabled, false);
  assert.equal(page.element('designGridColumns').disabled, true);
  page.api.design('TableLayout', 'standard');
  assert.equal(page.element('designCorner').disabled, false);
  // Turning back leaves no trace: the design hides the time again, as it did before.
  assert.doesNotMatch(page.api.snapshot().source, /schedule-editor-table-/);
  assert.equal(page.element('designCellContent').value, '');
  // An explicit cell choice survives the round trip.
  page.api.design('CellContent', 'icons'); page.api.design('TableLayout', 'numeric'); page.api.design('TableLayout', 'standard');
  assert.equal(page.element('designCellContent').value, 'icons');
  assert.doesNotMatch(page.api.snapshot().source, /table-autotime/);
  assert.throws(() => page.window.ScheduleTemplateEditor.alterDesign('<!doctype html><html><body data-schedule-layout="radial"><main>{{schedule}}</main></body></html>', 'TableLayout', 'numeric'), /табличному/);
});

test('Tidied code still reads back into the table controls, and emptied numeric fields return to the design', async () => {
  const page = editor({ query: '?scope=region' }); await page.api.start();
  page.api.design('HourLabels', 'vertical');
  const spaced = page.api.snapshot().source.replace(/(schedule-editor-table-hourlabels">)([^<]*)/, (_, tag, css) =>
    tag + css.replace(/\{/g, ' {\n  ').replace(/;/g, ';\n  ').replace(/\}/g, ';\n}\n'));
  page.api.setSource(spaced);
  assert.equal(page.element('designHourLabels').value, 'vertical');

  const before = page.api.snapshot().source;
  page.api.design('Gap', '9'); page.api.design('SlotHeight', '40'); page.api.design('Radius', '12');
  page.api.design('Gap', ''); page.api.design('SlotHeight', ''); page.api.design('Radius', '');
  assert.equal(page.api.snapshot().source, before);
  assert.doesNotMatch(page.api.snapshot().source, /border-radius:px/);
});

test('State colours also recolour the legends of the built-in designs and keep outage icons readable', () => {
  const alter = editor().window.ScheduleTemplateEditor.alterDesign;
  const base = '<!doctype html><html><head><style>.panel{background:#fff}</style></head><body data-schedule-layout="standard">'
    + '<main class="container"><section class="panel">{{schedule}}</section></main></body></html>';
  const dark = alter(base, 'Off', '#111111');
  assert.match(dark, /\.schedule-state-no,\.legend-no,\.legend-box-no,\.day-legend-dot\.is-no\{background:#111111!important;color:#ffffff!important/);
  assert.match(dark, /\.schedule-state-no \.schedule-icon,\.legend-box-no \.schedule-legend-icon\{color:#ffffff!important\}/);
  assert.doesNotMatch(alter(base, 'On', '#ffffff'), /schedule-state-yes \.schedule-icon/);
  // Separate cards keep the page colour between them; a single sheet is still painted as a whole.
  assert.match(alter(base, 'Panel', '#abcdef'), /schedule-editor-panel">\.sheet,\.page,\.panel\{/);
  assert.match(alter(base.replace(' class="panel"', ''), 'Panel', '#abcdef'), /schedule-editor-panel">main,\.sheet,\.page,\.panel\{/);
  assert.match(alter(base, 'Align', 'center'), /\.schedule-time-half-left\{text-align:right!important\}\.schedule-time-half-right\{text-align:left!important\}/);
  assert.match(alter(base, 'Border', '#123456'), /body \.schedule-table th,body \.schedule-table td\{border-color:#123456!important\}/);
});

test('Change mark settings write the variables the bot reads, reject bad values and reset to the default look', () => {
  const page = editor();
  const { alterDesign: alter, resetDesign: reset } = page.window.ScheduleTemplateEditor;
  const base = '<!doctype html><html><head><style>.panel{background:#fff}</style></head><body data-schedule-layout="standard">'
    + '<main class="container"><section class="panel">{{schedule}}</section></main></body></html>';
  let html = base;
  for (const [name, value] of [['ChangeLine', 'solid'], ['ChangeWidth', '3'], ['ChangeFill', 'solid'], ['ChangeAdded', '#E11D48'],
    ['ChangeAddedOpacity', '55'], ['ChangeRemoved', '#0ea5e9'], ['ChangeRemovedOpacity', '0'], ['ChangeChanged', '#a855f7'], ['ChangeChangedOpacity', '100']])
    html = alter(html, name, value);
  for (const declaration of ['--schedule-change-line-style:solid;--schedule-change-radial-dasharray:none', '--schedule-change-line-width:3px', '--schedule-change-stripe:8px',
    '--schedule-change-added:#e11d48', '--schedule-change-added-opacity:55%', '--schedule-change-removed:#0ea5e9',
    '--schedule-change-removed-opacity:0%', '--schedule-change-changed:#a855f7', '--schedule-change-changed-opacity:100%'])
    assert.ok(html.includes('body{' + declaration + '}'), declaration);
  // The result is still a template the bot accepts.
  assert.equal(page.window.ScheduleTemplateCore.normalize(html), html);
  assert.match(alter(html, 'ChangeFill', 'none'), /--schedule-change-stripe:0px/);
  assert.match(alter(html, 'ChangeLine', 'none'), /--schedule-change-line-style:none;--schedule-change-radial-dasharray:none;--schedule-change-radial-line-width:0px/);
  for (const [name, value] of [['ChangeLine', 'wavy'], ['ChangeWidth', '9'], ['ChangeFill', 'dots'], ['ChangeAdded', 'red'], ['ChangeAddedOpacity', '101']])
    assert.throws(() => alter(base, name, value), /позначок змін/);
  const back = reset(html, 'ChangeAdded');
  assert.doesNotMatch(back, /--schedule-change-added:/);
  assert.match(back, /--schedule-change-added-opacity:55%/);
});

test('A zero change opacity remains zero when the editor reloads the template', async () => {
  const page = editor();
  await page.api.start();
  const source = page.window.ScheduleTemplateEditor.alterDesign(html(), 'ChangeRemovedOpacity', '0');
  page.api.setSource(source);
  assert.equal(page.element('designChangeRemovedOpacity').value, '0');
});

test('An unquoted radial layout uses radial change controls', async () => {
  const page = editor();
  await page.api.start();
  page.api.setSource(html().replace('data-schedule-layout="numeric"', 'data-schedule-layout=radial'));
  assert.equal(page.element('designChangeShape').disabled, true);
  assert.equal(page.element('designChangeFill').disabled, true);
  assert.equal(page.element('radialChangeHint').hidden, false);
  assert.match(page.element('templatePreview').srcdoc, /class="radial-dial"/);
});

test('Every concept sample puts change marks on its actual schedule elements', () => {
  const api = editor().window.ScheduleTemplateCore;
  for (const [layout, element] of [['timeline', 'schedule-segment'], ['agenda', 'schedule-interval'],
    ['radial', 'radial-segment'], ['mosaic', 'schedule-slot'], ['splitday', 'schedule-slot']]) {
    const template = html().replace('data-schedule-layout="numeric"', 'data-schedule-layout="' + layout + '"');
    const options = { subscriptionMeta: { isAllGroupsSubscription: false } };
    assert.doesNotMatch(api.preview(template, options), /class="schedule-change-legend"/);
    const preview = api.preview(template, { ...options, sampleChanges: true });
    assert.match(preview, /class="schedule-change-legend"/);
    for (const kind of ['added', 'removed', 'changed'])
      assert.match(preview, new RegExp('class="' + element + ' [^"]*schedule-change-' + kind), layout);
  }
});

test('Controls read the rules of the schedule their scope draws', async () => {
  const page = editor({ query: '?scope=region' }); await page.api.start();
  page.api.setSource('<!doctype html><html><head><style>.schedule-table{border-spacing:5px}.schedule-slot{height:34px}.schedule-time{font-size:15px}'
    + '.schedule-grid{gap:12px}.schedule-grid .schedule-slot{height:76px}.schedule-grid .schedule-time{font-size:26px}'
    + 'body{background:#f6f8fb}body.day-groups-template{background:#e5e5e7}</style></head>'
    + '<body class="day-groups-template" data-schedule-layout="standard"><main>{{schedule}}</main></body></html>');
  assert.equal(page.element('designSize').value, '15');
  assert.equal(page.element('designSlotHeight').value, '34');
  assert.equal(page.element('designGap').value, '5');
  assert.equal(page.element('designBackground').value, '#e5e5e7');
});

test('Placeholder mistakes the bot would reject are reported while editing', async () => {
  const page = editor(); await page.api.start();
  const normalize = page.window.ScheduleTemplateCore.normalize;
  const html = heading => '<!doctype html><html><head><style>p{color:red}</style></head><body><main><h1>' + heading + '</h1>{{schedule}}</main></body></html>';
  assert.equal(typeof normalize(html('Графік {{date}}')), 'string');
  assert.throws(() => normalize(html('{{schedule}}')), /рівно один раз/);
  assert.throws(() => normalize(html('Графік {{date')), /Незавершена/);
  assert.throws(() => normalize(html('Графік date}}')), /Незавершена/);
  assert.equal(typeof normalize(html('Графік<!-- {{schedule}} нижче, {{date -->')), 'string');
});

test('Styles the bot refuses are reported while editing, in a style block and in a style attribute', async () => {
  const page = editor(); await page.api.start();
  const normalize = page.window.ScheduleTemplateCore.normalize;
  const doc = (css, attribute = '') => '<!doctype html><html><head><style>' + css + '</style></head><body><main' + attribute + '>{{schedule}}</main></body></html>';
  for (const css of ['', 'body{color:#fff;--x:1px}', '.schedule-slot,.a > b{background:linear-gradient(90deg,#fff 0 50%,rgba(0,0,0,0.5) 50% 100%)!important}',
    '.schedule-hour{writing-mode:vertical-rl}\nbody {\n  margin: 0;\n}\n'])
    assert.equal(typeof normalize(doc(css)), 'string', css);
  for (const [css, message] of [['body{position:fixed}', /властивість: position/], ['body{background:url(x)}', /зовнішні ресурси/], ['body{width:expression(1)}', /зовнішні ресурси|функція/], ['body{color:attr(x)}', /функція: attr/], ['@media print{body{color:red}}', /@-правила/],
    ['body{color:red', /Незакрите/], ['a[href]{color:red}', /прості селектори/], ['body{width:5000px}', /4096/], ['body{color:red;/* x */}', /коментарі/], ['body{color}', /назву та значення/]])
    assert.throws(() => normalize(doc(css)), message, css);
  assert.equal(typeof normalize(doc('', ' style="padding:4px;color:#123456"')), 'string');
  assert.throws(() => normalize(doc('', ' style="float:left"')), /властивість: float/);
  // The source stays editable and the error is shown instead of a preview that could never be saved.
  page.api.setSource(doc('body{position:fixed}'));
  assert.equal(page.api.snapshot().valid, false);
  assert.match(page.element('editorStatus').textContent, /position/);
});

test('The preview can include half-hour cells; every hour, the last one too, has an ordinary state', async () => {
  const core = editor().window.ScheduleTemplateCore;
  const doc = '<!doctype html><html><head></head><body data-schedule-layout="standard"><main>{{schedule}}</main></body></html>';
  const plain = core.preview(doc, { subscriptionMeta: { isAllGroupsSubscription: false } });
  assert.doesNotMatch(plain, /schedule-state-(nmfirst|mfirst|second|unknown)/);
  const sampled = core.preview(doc, { subscriptionMeta: { isAllGroupsSubscription: false }, sampleSplits: true });
  for (const state of ['nmfirst', 'mfirst', 'second']) assert.equal((sampled.match(new RegExp('schedule-slot schedule-state-' + state + '"', 'g')) || []).length, 1, state);
  // 23:00 is drawn like any other hour: no "no data" cell appears in the example.
  assert.doesNotMatch(sampled, /schedule-slot schedule-state-unknown/);
  assert.match(sampled, /schedule-slot schedule-state-(yes|no|maybe)">(?:(?!schedule-slot).)*23:00/);
  assert.equal((sampled.match(/class="schedule-slot /g) || []).length, 24);
  assert.match(sampled, /schedule-icon-split schedule-icon-mfirst/);
  assert.match(sampled, /<span class="schedule-time-half-left">09:<\/span><span class="schedule-time-half-right">00<\/span>/);
});

test('Each design field can return to the design, state colours rebuild the half-hour cells', async () => {
  const page = editor({ query: '?scope=region' }); await page.api.start();
  const original = page.api.snapshot().source;
  page.api.design('Background', '#101820'); page.api.design('Off', '#aa0000'); page.api.design('On', '#00aa00');
  page.api.design('HeaderSize', '14');
  assert.match(page.api.snapshot().source, /schedule-editor-headersize">\.schedule-table\.schedule-table th,\.schedule-table\.schedule-table th \*\{font-size:14px!important\}/);
  assert.equal(page.element('designHeaderSize').value, '14');
  assert.equal(page.api.resetField('Off'), true);
  const partly = page.api.snapshot().source;
  assert.doesNotMatch(partly, /schedule-editor-state-no/);
  assert.match(partly, /schedule-editor-state-yes/);
  assert.doesNotMatch(/schedule-editor-splits">([^<]*)/.exec(partly)[1], /#aa0000/);
  page.api.undo();
  assert.match(page.api.snapshot().source, /schedule-editor-state-no/);
  page.api.redo();
  for (const name of ['On', 'Background', 'HeaderSize']) page.api.resetField(name);
  assert.doesNotMatch(page.api.snapshot().source, /schedule-editor-/);
  assert.equal(page.api.snapshot().source.length, original.length);
  assert.equal(page.api.resetField('Background'), false);
  assert.match(page.element('editorStatus').textContent, /вже таке/);
  page.api.design('HeaderSize', '5');
  assert.match(page.element('editorStatus').textContent, /6–60/);
});

test('Undo reaches back through a long editing session', async () => {
  const page = editor(); await page.api.start();
  const original = page.api.snapshot().source;
  // Separate batches are separate steps; 150 is far beyond the former limit of 20.
  for (let step = 1; step <= 150; step++) assert.equal(page.api.designBatch({ Heading: 'Крок ' + step }), true);
  for (let step = 0; step < 150; step++) page.api.undo();
  assert.equal(page.api.snapshot().source, original);
  assert.equal(page.element('undoEdit').disabled, true);
  for (let step = 0; step < 150; step++) page.api.redo();
  assert.match(page.api.snapshot().source, /Крок 150/);
  assert.equal(page.element('redoEdit').disabled, true);
});

test('Undo recovers invalid HTML and redo keeps invalid source blocked from export', async () => {
  const page = editor(); await page.api.start();
  page.element('htmlSource').value = html('Invalid').replace('{{schedule}}', '');
  page.element('htmlSource').handlers.input();
  page.api.undo();
  assert.equal(page.api.snapshot().source, html('dark'));
  assert.equal(page.api.snapshot().valid, true);
  page.api.redo();
  assert.equal(page.api.snapshot().valid, false);
  assert.equal(page.element('downloadHtml').disabled, true);
});

test('An input edit does not rewrite unrelated live controls while typing or dragging', async () => {
  const page = editor(); await page.api.start();
  let writes = 0;
  Object.defineProperty(page.element('designSize'), 'value', { get: () => '19', set: () => { writes++; } });
  page.api.design('Off', '#ab3344');
  page.api.design('Off', '#ac4455');
  assert.equal(writes, 0);
  assert.equal(page.element('designOff').value, '#ac4455');
});

test('A subscription scope stays fixed when another catalog is requested, preserving Undo history', async () => {
  const page = editor(); await page.api.start();
  const original = page.api.snapshot().source;
  page.api.design('Heading', 'Адресний заголовок');
  assert.equal(page.element('undoEdit').disabled, false);
  assert.equal(await page.api.catalog('region'), false);
  assert.equal(page.requests.some(item => item.url.endsWith('scope=region')), false);
  page.api.undo();
  assert.equal(page.api.snapshot().source, original);
  assert.equal(page.api.snapshot().scope, 'address');
});

test('The wizard changes design within the subscription scope and cannot switch it using a preset argument', async () => {
  let wizard;
  const page = editor({ query: '?preset=standard',
    wizardFactory: options => { wizard = options; return { refresh() {} }; },
    responder: url => {
      if (!url.includes('/catalog?')) return;
      const scope = url.endsWith('region') ? 'region' : 'address';
      return new Response(JSON.stringify({ scope, imageTemplates: ['standard', 'dark'].map(id => ({ id,
        html: html(scope + '-' + id), previewHtml: '<html><body>NATIVE_' + scope + '_' + id + '</body></html>' })) }));
    } });
  await page.api.start();
  assert.match(page.element('templatePreview').srcdoc, /<h1>address-standard<\/h1>/);
  await wizard.onPreset('dark', 'region');
  assert.equal(wizard.fixedScope, true);
  assert.equal(page.api.snapshot().scope, 'address');
  assert.equal(page.api.snapshot().source, html('address-dark'));
  page.api.undo();
  assert.equal(page.api.snapshot().source, html('address-standard'));
  assert.match(page.element('templatePreview').srcdoc, /<h1>address-standard<\/h1>/);
  page.api.redo();
  page.api.design('Heading', 'Адресний заголовок'); page.api.undo();
  assert.equal(page.api.snapshot().source, html('address-dark'));
});

test('A draft for another scope cannot replace the current subscription template', async () => {
  const saved = { version: 1, html: html('Regional saved'), baseline: html('Regional base'), scope: 'region', presetId: 'dark' };
  const page = editor({ query: '?scope=address&preset=dark', saved }); await page.api.start();
  assert.equal(page.api.snapshot().scope, 'address');
  assert.equal(page.element('restoreBanner').hidden, true);
  const original = page.api.snapshot().source;
  assert.equal(await page.api.restoreDraft(), false);
  assert.equal(page.api.snapshot().scope, 'address');
  page.api.undo();
  assert.equal(page.api.snapshot().source, original);
  assert.equal(JSON.parse(page.window.localStorage.getItem('dtek-template-editor-draft-v1')).html, saved.html);
});

test('A handed regional subscription overrides conflicting address URL and local draft scopes', async () => {
  const saved = { version: 1, html: html('Address saved'), baseline: html('Address base'), scope: 'address', presetId: 'dark' };
  const page = editor({ fragment: '#draft=' + 'A'.repeat(43), query: '?scope=address', saved });
  await page.api.start();
  assert.equal(page.api.snapshot().source, html('From Telegram'));
  assert.equal(page.api.snapshot().scope, 'region');
  assert.equal(page.element('restoreBanner').hidden, true);
  assert.equal(page.requests.filter(item => item.url.includes('/catalog?')).every(item => item.url.endsWith('scope=region')), true);
  page.api.design('Heading', 'Графік області'); page.api.undo();
  assert.equal(page.api.snapshot().source, html('From Telegram'));
  assert.equal(page.api.snapshot().scope, 'region');
});

test('Direct opening restores the saved template type without asking for a scope', async () => {
  const saved = { version: 1, html: html('Regional saved'), baseline: html('Regional base'), scope: 'region', presetId: 'dark' };
  const page = editor({ query: '', saved }); await page.api.start();
  assert.equal(page.api.snapshot().scope, 'region');
  assert.equal(page.api.snapshot().source, saved.html);
  assert.equal(page.element('scope').handlers.change, undefined);
});

test('GPT handoff strips both capabilities from history, stores only a tab session, and applies one Undo/Redo action', async () => {
  const assistantToken = 'B'.repeat(43), draftToken = 'A'.repeat(43);
  let adapter;
  const page = editor({ fragment: '#draft=' + draftToken + '&assistant=' + assistantToken,
    gptFactory: options => { adapter = options; return { start() {}, refresh() {} }; } });
  await page.api.start();
  assert.equal(adapter.token, assistantToken);
  assert.equal(page.window.location.href.includes(assistantToken), false);
  assert.equal(page.window.location.href.includes(draftToken), false);
  assert.equal(page.window.sessionStorage.getItem('dtek-template-assistant-session-v1'), assistantToken);
  const before = page.api.snapshot().source;
  adapter.apply(html('GPT proposal'));
  assert.equal(page.api.snapshot().source, html('GPT proposal'));
  page.api.undo(); assert.equal(page.api.snapshot().source, before);
  page.api.redo(); assert.equal(page.api.snapshot().source, html('GPT proposal'));
  assert.equal(page.window.localStorage.getItem('dtek-template-editor-draft-v1').includes(assistantToken), false);
  adapter.onAuthLost();
  assert.equal(page.window.sessionStorage.getItem('dtek-template-assistant-session-v1'), null);
});

test('A new read-only handoff cannot retain the previous Telegram GPT identity', async () => {
  let adapter;
  const page = editor({ fragment: '#draft=' + 'A'.repeat(43),
    gptFactory: options => { adapter = options; return { start() {}, refresh() {} }; } });
  page.window.sessionStorage.setItem('dtek-template-assistant-session-v1', 'B'.repeat(43));
  await page.api.start();
  assert.equal(adapter.token, '');
  assert.equal(page.window.sessionStorage.getItem('dtek-template-assistant-session-v1'), null);
});

test('A new credential fragment reloads an existing editor tab while ordinary section links retain its session', async () => {
  const page = editor(); await page.api.start();
  let reloads = 0;
  page.window.location.reload = () => { reloads++; };
  for (const fragment of ['assistant=' + 'B'.repeat(43), 'draft=' + 'A'.repeat(43)]) {
    page.window.location.href = 'https://bot.example.test/template-editor.html#' + fragment;
    page.window.events.hashchange();
  }
  assert.equal(reloads, 2);
  page.window.location.href = 'https://bot.example.test/template-editor.html#editorGuide';
  page.window.events.hashchange();
  assert.equal(reloads, 2);
});

test('An incoming handoff during initial catalogue loading reloads before the old identity can finish opening', async () => {
  for (const aborted of [false, true]) {
    let release, entered, startedAssistant = 0;
    const catalogStarted = new Promise(resolve => { entered = resolve; });
    const page = editor({ fragment: '#assistant=' + 'A'.repeat(43),
      gptFactory: () => { startedAssistant++; return { start() {}, refresh() {} }; },
      responder: url => {
        if (!url.includes('/catalog?')) return;
        entered();
        return new Promise((resolve, reject) => { release = () => aborted ? reject(new Error('Navigation aborted'))
          : resolve(new Response(JSON.stringify({ scope: 'address', imageTemplates: [{ id: 'dark', html: html('dark') }] }))); });
      } });
    let reloads = 0;
    page.window.location.reload = () => { reloads++; };
    const starting = page.api.start();
    await catalogStarted;
    try {
      page.window.location.href = 'https://bot.example.test/template-editor.html#assistant=' + 'B'.repeat(43);
      assert.equal(typeof page.window.events.hashchange, 'function');
      page.window.events.hashchange();
      assert.equal(reloads, 1);
      page.window.location.href = 'https://bot.example.test/template-editor.html#draft=' + 'C'.repeat(43);
      page.window.events.hashchange();
      assert.equal(reloads, 2);
    } finally {
      release(); await starting;
    }
    assert.equal(startedAssistant, 0, 'The outgoing page must not start GPT using the previous identity.');
  }
});

test('The browser editor has no Telegram SDK or credentials helper and unique control IDs', () => {
  const document = read('template-editor.html');
  assert.doesNotMatch(document, /telegram-web-app\.js|telegram-request\.js|post-settings\.js/);
  const ids = [...document.matchAll(/\bid="([^"]+)"/g)].map(match => match[1]);
  assert.equal(new Set(ids).size, ids.length);
  assert.match(document, /sandbox=""/);
  assert.doesNotMatch(document, /id="scope"|Приклад графіка<\/label>/);
  assert.ok(document.indexOf('schedule-template-core.js') < document.indexOf('template-editor.js'));
  assert.ok(document.indexOf('template-canvas-editor.js') < document.indexOf('template-editor.js'));
});

test('General typography edits are validated, exported and undoable as one change', async () => {
  const page = editor(); await page.api.start();
  const before = page.api.snapshot().source;
  assert.equal(page.api.designBatch({ Font: 'georgia', BodySize: '32', Weight: '700', LineHeight: '1.8',
    LetterSpacing: '1.5', FontStyle: 'italic', TextDecoration: 'underline', Align: 'center' }), true);
  const edited = page.api.snapshot().source;
  assert.match(edited, /body,body \*\{font-family:Georgia,serif!important\}/);
  assert.match(edited, /font-size:32px!important/);
  assert.match(edited, /font-weight:700!important/);
  assert.match(edited, /letter-spacing:1.5px!important/);
  assert.equal(page.element('designBodySize').value, '32');
  assert.equal(page.element('designFont').value, 'georgia');
  assert.equal(page.api.designBatch({ FontStyle: 'italic;color:red' }), false);
  assert.equal(page.api.snapshot().source, edited);
  page.api.undo(); assert.equal(page.api.snapshot().source, before);
  page.api.redo(); assert.equal(page.api.snapshot().source, edited);
  page.api.download();
  assert.equal(page.forms[0].children.find(input => input.name === 'html').value, edited);
});

test('Canvas edits keep the selection during live updates and share the main Undo/Redo history', async () => {
  let canvas, inspector, clears = 0;
  const page = editor({
    canvasFactory: options => { canvas = options; return { prepare: source => source, refresh() {}, clear() { clears++; }, change() { throw new Error('Перевірте напис.'); } }; },
    propertiesFactory: options => { inspector = options; return { select() {}, clear() {} }; }
  });
  await page.api.start();
  const before = page.api.snapshot().source, clearBefore = clears;
  for (const name of ['Canvas A', 'Canvas B', 'Canvas C'])
    assert.equal(canvas.onChange(html(name), { historyGroup: 'canvas:heading:fontSize', canvasEdit: true }), true);
  assert.equal(clears, clearBefore);
  assert.equal(page.api.snapshot().source, html('Canvas C'));
  assert.equal(inspector.onChange({ text: '{{unknown}}' }), false);
  assert.match(page.element('editorStatus').textContent, /Перевірте напис/);
  page.api.undo(); assert.equal(page.api.snapshot().source, before);
  assert.ok(clears > clearBefore);
  page.api.redo(); assert.equal(page.api.snapshot().source, html('Canvas C'));
});

test('Classic editor shortcuts work on the canvas and color controls while text fields keep native Undo', async () => {
  const page = editor(); await page.api.start();
  const before = page.api.snapshot().source;
  page.api.design('Heading', 'Нова назва');
  const edited = page.api.snapshot().source;
  const press = (key, target = { tagName: 'DIV' }, extra = {}) => {
    let prevented = false;
    page.document.events.keydown({ key, ctrlKey: true, target, preventDefault() { prevented = true; }, ...extra });
    return prevented;
  };
  assert.equal(press('z'), true); assert.equal(page.api.snapshot().source, before);
  assert.equal(press('y'), true); assert.equal(page.api.snapshot().source, edited);
  assert.equal(press('z', undefined, { ctrlKey: false, metaKey: true }), true);
  assert.equal(page.api.snapshot().source, before);
  assert.equal(press('z', undefined, { ctrlKey: false, metaKey: true, shiftKey: true }), true);
  assert.equal(page.api.snapshot().source, edited);
  for (const target of [{ tagName: 'TEXTAREA' }, { tagName: 'INPUT', type: 'text' }, { isContentEditable: true }])
    assert.equal(press('z', target), false);
  assert.equal(page.api.snapshot().source, edited);
  assert.equal(press('z', { tagName: 'INPUT', type: 'color' }), true);
  assert.equal(page.api.snapshot().source, before);
});

test('A repeated global edit takes precedence after changing the same property in the inspector', async () => {
  const page = editor(); await page.api.start();
  page.api.design('Font', 'arial');
  const mixed = page.api.snapshot().source.replace('</head>', '<style id="schedule-canvas-global-fontfamily">body,body *{font-family:Georgia,serif!important}</style></head>');
  page.api.setSource(mixed);
  page.api.design('Font', 'verdana');
  const result = page.api.snapshot().source;
  assert.ok(result.indexOf('font-family:Verdana,sans-serif') > result.indexOf('font-family:Georgia,serif'));
  assert.equal((result.match(/id="schedule-editor-font"/g) || []).length, 1);
  page.api.undo(); assert.equal(page.api.snapshot().source, mixed);
  page.api.setSource(mixed.replace('</head>', '<style id="schedule-canvas-global-color">body,body *{color:#ff0000!important;--radial-label:#ff0000!important}</style></head>'));
  page.api.design('Text', '#112233');
  assert.doesNotMatch(page.api.snapshot().source, /schedule-canvas-global-color/);
  assert.match(page.api.snapshot().source, /--radial-label:#112233/);
  assert.doesNotMatch(page.api.snapshot().source, /body \*\{color:/);
});

test('Opening an assistant or code editing dismisses the canvas inspector so mobile forms stay visible', async () => {
  let clears = 0;
  const page = editor({
    canvasFactory: () => ({ prepare: source => source, refresh() {}, clear() { clears++; } }),
    propertiesFactory: () => ({ select() {}, clear() {} })
  });
  await page.api.start();
  let previous = clears;
  for (const [button, panel, other] of [['showGptAssistant', 'gptAssistant', 'editorGuide'], ['showEditorGuide', 'editorGuide', 'gptAssistant']]) {
    page.element(button).handlers.click();
    assert.equal(clears, ++previous);
    assert.equal(page.element(panel).open, true);
    // One helper at a time, in the drawer beside the example.
    assert.equal(page.element('helperDrawer').hidden, false);
    assert.equal(page.element(panel).hidden, false);
    assert.equal(page.element(other).hidden, true);
  }
  page.element('closeHelper').handlers.click();
  assert.equal(page.element('helperDrawer').hidden, true);
  page.element('codeTab').handlers.click();
  assert.equal(clears, ++previous);
  assert.equal(page.element('codePanel').hidden, false);
});

test('A bound preview never replaces a hidden public address with a sample', async () => {
  const template = html('Графік {{address}}');
  const page = editor({ fragment: '#grant=' + 'G'.repeat(43), responder: url => url.includes('/template-editor/subscription')
    ? new Response(JSON.stringify({ scope: 'address', presetId: 'dark', html: template,
      imageTemplates: [{ id: 'dark', label: 'dark', html: template }],
      subscription: { addressLabel: '', groupLabel: 'Група 2.1', destinationLabel: 'Канал' } }))
    : null });
  await page.api.start();
  assert.equal(page.element('botBindingLabel').textContent, 'Група 2.1 · Канал');
  assert.match(page.element('templatePreview').srcdoc, /<h1>Графік\s*<\/h1>/);
  assert.doesNotMatch(page.element('templatePreview').srcdoc, /Приклад адреси/);
});

test('Save sits beside Undo: the bot link saves into the bot, a standalone page saves the file, Ctrl+S does the same', async () => {
  const standalone = editor(); await standalone.api.start();
  assert.equal(standalone.element('saveFile').hidden, false);
  assert.equal(standalone.element('saveFile').disabled, false);
  standalone.element('saveFile').handlers.click();
  assert.equal(standalone.forms.length, 1);
  let prevented = false;
  // A Ukrainian layout reports "і" for the S key; the physical key still saves, even inside the code editor.
  standalone.document.events.keydown({ key: 'і', code: 'KeyS', ctrlKey: true, target: { tagName: 'TEXTAREA' }, preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(standalone.forms.length, 2);
  standalone.api.setSource(html('Broken').replace('{{schedule}}', ''));
  assert.equal(standalone.element('saveFile').disabled, true);
  assert.equal(standalone.element('downloadHtml').disabled, true);
  assert.equal(standalone.element('copyHtml').disabled, true);
  standalone.document.events.keydown({ key: 's', ctrlKey: true, target: { tagName: 'DIV' }, preventDefault() {} });
  assert.equal(standalone.forms.length, 2);

  const grant = 'G'.repeat(43);
  const bound = editor({ fragment: '#grant=' + grant, responder: url => url.includes('/template-editor/subscription')
    ? new Response(JSON.stringify({ scope: 'address', presetId: 'dark', html: html('dark'), imageTemplates: [{ id: 'dark', label: 'dark', html: html('dark') }],
      subscription: { addressLabel: 'Вулиця', destinationLabel: 'Канал' } }))
    : url.endsWith('/template-editor/apply') ? new Response(JSON.stringify({ submissionId: 'one' })) : null });
  await bound.api.start();
  assert.equal(bound.element('saveFile').hidden, true);
  assert.equal(bound.element('applyToBot').hidden, false);
  const applied = () => bound.requests.some(request => request.url.endsWith('/template-editor/apply') && request.options.method === 'POST');
  // The bot already has this very design: saving it again would only re-announce it in the chat.
  assert.equal(bound.element('applyToBot').disabled, true);
  bound.document.events.keydown({ key: 's', metaKey: true, target: { tagName: 'DIV' }, preventDefault() {} });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(applied(), false);
  assert.match(bound.element('botStatus').textContent, /Змін немає/);
  bound.api.design('Text', '#123456');
  assert.equal(bound.element('applyToBot').disabled, false);
  bound.document.events.keydown({ key: 's', metaKey: true, target: { tagName: 'DIV' }, preventDefault() {} });
  await new Promise(resolve => setImmediate(resolve));
  assert.ok(applied());
  assert.equal(bound.forms.length, 0);
});

test('A save never reports in the chat; one checkbox decides whether the published pictures are edited', async () => {
  const grant = 'G'.repeat(43);
  const open = async saved => {
    const bound = editor({ fragment: '#grant=' + grant, responder: url => url.includes('/template-editor/subscription')
      ? new Response(JSON.stringify({ scope: 'address', presetId: 'dark', html: html('dark'), imageTemplates: [{ id: 'dark', label: 'dark', html: html('dark') }],
        subscription: { addressLabel: 'Вулиця', destinationLabel: 'Канал' } }))
      : url.endsWith('/template-editor/apply') ? new Response(JSON.stringify({ submissionId: 'one' })) : null });
    if (saved) bound.window.localStorage.setItem('dtek-template-editor-save-mode-v1', saved);
    await bound.api.start();
    bound.api.design('Text', '#123456');
    bound.element('applyToBot').handlers.click();
    await new Promise(resolve => setImmediate(resolve));
    const sent = bound.requests.find(request => request.url.endsWith('/template-editor/apply'));
    return { bound, delivery: JSON.parse(sent.options.body).delivery };
  };
  const plain = await open(null);
  assert.equal(plain.delivery, 'quiet-refresh', 'By default the published posts are updated in place.');
  assert.equal(plain.bound.element('refreshPosts').checked, true);
  assert.match(plain.bound.element('applyToBot').textContent, /^Зберегти( •)?$/);

  // A choice remembered by the earlier two-checkbox editor still opens as "update the posts".
  for (const earlier of ['announce', 'quiet-refresh']) assert.equal((await open(earlier)).delivery, 'quiet-refresh');

  const untouched = await open('quiet');
  assert.equal(untouched.delivery, 'quiet');
  assert.equal(untouched.bound.element('refreshPosts').checked, false);
  // The choice is remembered when the user changes it.
  untouched.bound.element('refreshPosts').checked = true;
  untouched.bound.element('refreshPosts').handlers.change();
  assert.equal(untouched.bound.window.localStorage.getItem('dtek-template-editor-save-mode-v1'), 'quiet-refresh');
});

test('The More menu is a popup menu: a command closes it and returns focus, Escape closes the topmost layer first', async () => {
  const page = editor({ saved: null });
  let triggerFocus = null;
  page.element('moreTrigger').focus = options => { triggerFocus = options || {}; };
  await page.api.start();
  page.api.endTour();
  const click = (id, detail = 1) => page.element(id).handlers.click({ detail, preventDefault() {} });
  click('moreTrigger');
  assert.equal(page.api.menuOpen(), true);
  click('downloadHtml');
  assert.equal(page.api.menuOpen(), false);
  assert.equal(page.forms.length, 1);
  // A pointer command returns focus to the trigger without a keyboard ring; a keyboard one keeps the ring.
  assert.equal(triggerFocus.focusVisible, false);
  click('moreTrigger', 0);
  click('resetEdits', 0);
  assert.equal(page.api.menuOpen(), false);
  assert.equal(triggerFocus.focusVisible, undefined);
  // "Open HTML file" hands the click to the hidden file input.
  let picked = 0;
  page.element('importHtml').click = () => { picked++; };
  click('moreTrigger');
  click('openHtmlFile');
  assert.equal(picked, 1);
  assert.equal(page.api.menuOpen(), false);
  const escape = () => page.document.events.keydown({ key: 'Escape', target: { tagName: 'DIV' }, preventDefault() {} });
  page.api.openHelper('editorGuide');
  click('moreTrigger');
  escape();
  assert.equal(page.api.menuOpen(), false);
  assert.equal(page.element('helperDrawer').hidden, false);
  escape();
  assert.equal(page.element('helperDrawer').hidden, true);
});

test('First visit leaves the editor usable and help is opt-in, keyboard accessible and replayable', async () => {
  const page = editor();
  let focused = 0;
  page.element('tourNext').focus = () => { focused++; };
  await page.api.start();
  assert.equal(page.element('tourCount').textContent, '', 'A new session never launches the tour on its own.');
  assert.equal(focused, 0, 'The tour must not take focus on page load.');
  assert.match(read('template-editor.html'), /id="tourCard"[^>]+hidden/);
  page.element('startTour').handlers.click();
  assert.equal(page.element('tourCard').hidden, false);
  assert.equal(focused, 1);
  assert.equal(page.element('tourCount').textContent, 'Крок 1 з 5');
  assert.equal(page.element('tourBack').hidden, true);
  for (let step = 0; step < 4; step++) page.element('tourNext').handlers.click();
  assert.equal(focused, 5, 'Once the user steps through it, focus follows the card.');
  assert.equal(page.element('tourCount').textContent, 'Крок 5 з 5');
  assert.match(page.element('tourText').textContent, /Зберегти файл/);
  assert.equal(page.element('tourNext').textContent, 'Зрозуміло');
  page.element('tourBack').handlers.click();
  assert.equal(page.element('tourCount').textContent, 'Крок 4 з 5');
  page.document.events.keydown({ key: 'Escape', target: { tagName: 'DIV' }, preventDefault() {} });
  assert.equal(page.element('tourCard').hidden, true);
  assert.equal(page.window.localStorage.getItem('dtek-template-editor-tour-v1'), '1');

  const again = editor(); again.window.localStorage.setItem('dtek-template-editor-tour-v1', '1');
  let replayFocus = 0;
  again.element('tourNext').focus = () => { replayFocus++; };
  await again.api.start();
  assert.equal(again.element('tourCount').textContent, '', 'A seen tour does not start by itself.');
  again.element('startTour').handlers.click();
  assert.equal(again.element('tourCard').hidden, false);
  assert.equal(replayFocus, 1, 'A tour the user asked for takes focus.');
  again.element('tourSkip').handlers.click();
  assert.equal(again.element('tourCard').hidden, true);
});

test('The page keeps file actions in one popup menu, uses top-layer panels and no second "how to apply" block', () => {
  const page = read('template-editor.html');
  for (const id of ['applyToBot', 'saveFile', 'undoEdit', 'redoEdit']) assert.match(page, new RegExp('id="' + id + '"'));
  // Save comes first in the same group as Undo/Redo.
  assert.ok(page.indexOf('id="applyToBot"') < page.indexOf('id="undoEdit"'));
  // The trigger is a native popover invoker announced as a menu button, and the menu directly follows it.
  assert.match(page, /id="moreTrigger"[^>]*aria-haspopup="menu"[^>]*aria-expanded="false"[^>]*commandfor="moreMenu"[^>]*command="toggle-popover"/);
  assert.match(page, /<\/button>\s*(<!--[^>]*-->\s*)?<div class="more-menu" id="moreMenu" popover="auto">/);
  const menu = page.slice(page.indexOf('id="moreMenu"'), page.indexOf('id="importHtml"'));
  assert.match(menu, /focusgroup="menu nomemory"/);
  for (const id of ['openHtmlFile', 'downloadHtml', 'copyHtml', 'resetEdits']) assert.match(menu, new RegExp('<button type="button" class="menu-item[^"]*" id="' + id + '"'));
  assert.doesNotMatch(menu, /role="menu|<label|<p\b/);
  assert.match(page, /<dialog class="helper-drawer" id="helperDrawer" popover="manual" aria-labelledby="helperTitle"/);
  assert.match(page, /<section class="tour-card" id="tourCard" role="dialog" popover="manual" aria-labelledby="tourTitle"/);
  // The command row is a plain group: role="toolbar" promises one tab stop and arrow keys it does not have.
  assert.doesNotMatch(page, /role="toolbar"/);
  // One live region for editor messages; the copy beside the code is not announced a second time.
  assert.doesNotMatch(page, /id="codeStatus"[^>]*(role|aria-live)=/);
  assert.doesNotMatch(page, /id="applyHelp"|id="showApplyHelp"|id="showCodeEditor"|app-footer/);
});

test('Delete removes the element picked on the canvas, but never while typing or for a protected block', async () => {
  const acts = []; let selection = { kind: 'text', canDelete: true };
  const page = editor({
    canvasFactory: () => ({ prepare: source => source, refresh() {}, clear() {}, getSelection: () => selection, act: action => { acts.push(action); return true; } }),
    propertiesFactory: () => ({ select() {}, clear() {} })
  });
  await page.api.start();
  const press = (key, target = { tagName: 'DIV' }) => {
    let prevented = false;
    page.document.events.keydown({ key, target, preventDefault() { prevented = true; } });
    return prevented;
  };
  assert.equal(press('Delete'), true);
  assert.equal(press('Backspace', { tagName: 'BUTTON' }), true);
  assert.deepEqual(acts, ['remove', 'remove']);
  for (const target of [{ tagName: 'TEXTAREA' }, { tagName: 'INPUT', type: 'text' }, { tagName: 'INPUT', type: 'number' }, { tagName: 'SELECT' }, { isContentEditable: true }])
    assert.equal(press('Delete', target), false);
  selection = { kind: 'block', canDelete: false };
  assert.equal(press('Delete'), false);
  selection = null;
  assert.equal(press('Delete'), false);
  assert.equal(acts.length, 2);
});

test('Canvas actions come from the inspector and the toolbar button, and failures are explained', async () => {
  const acts = []; let canvas, inspector;
  const page = editor({
    canvasFactory: options => { canvas = options; return { prepare: source => source, refresh() {}, clear() {}, getSelection: () => null, act: action => { acts.push(action); return action === 'text'; } }; },
    propertiesFactory: options => { inspector = options; return { select() {}, clear() {} }; }
  });
  await page.api.start();
  inspector.onAction('duplicate'); inspector.onAction('up');
  page.element('addCanvasText').handlers.click();
  assert.deepEqual(acts, ['duplicate', 'up', 'text']);
  assert.match(page.element('editorStatus').textContent, /Напис додано/);
  canvas.onError(new Error('Цей блок містить графік, тому його не можна видалити.'));
  assert.match(page.element('editorStatus').textContent, /містить графік/);
  assert.match(page.element('editorStatus').className, /error/);
  assert.equal(page.element('codeStatus').textContent, page.element('editorStatus').textContent);
});

test('Typing in the wizard updates the template at once and undoes as a single step', async () => {
  let wizard;
  const page = editor({ wizardFactory: options => { wizard = options; return { refresh() {} }; } });
  await page.api.start();
  const original = page.api.snapshot().source;
  for (const Heading of ['С', 'Св', 'Світло {{address}}']) assert.equal(wizard.onText({ Heading, Footer: '' }), true);
  assert.match(page.api.snapshot().source, /<h1>Світло \{\{address\}\}<\/h1>/);
  assert.match(page.element('templatePreview').srcdoc, /<h1>Світло Приклад адреси<\/h1>/);
  assert.equal(wizard.onText({ Heading: '{{addres}}' }), false);
  assert.match(page.api.snapshot().source, /<h1>Світло \{\{address\}\}<\/h1>/);
  page.api.undo();
  assert.equal(page.api.snapshot().source, original);
  assert.equal(page.element('undoEdit').disabled, true);
});

test('Tidying the code is one valid, undoable change and switches the page to the wide code layout', async () => {
  const page = editor();
  vm.runInContext(read('template-code-editor.js'), page.context);
  const toggles = [];
  page.element('editorWorkspace').classList.toggle = (name, value) => toggles.push([name, value]);
  await page.api.start();
  const original = page.api.snapshot().source;
  page.element('codeTab').handlers.click();
  assert.deepEqual(toggles.at(-1), ['code-mode', true]);
  page.element('formatSource').handlers.click();
  const tidy = page.api.snapshot().source;
  assert.ok(tidy.split('\n').length > 8);
  assert.equal(page.api.snapshot().valid, true);
  assert.equal(page.element('htmlSource').value, tidy);
  assert.match(page.element('codeStatus').textContent, /упорядковано/);
  page.element('formatSource').handlers.click();
  assert.equal(page.api.snapshot().source, tidy);
  assert.match(page.element('codeStatus').textContent, /уже впорядковано/);
  page.api.undo();
  assert.equal(page.api.snapshot().source, original);
  page.element('designTab').handlers.click();
  assert.deepEqual(toggles.at(-1), ['code-mode', false]);
});

test('The editor page loads the code editor before the main script and offers element and code tools', () => {
  const document = read('template-editor.html');
  assert.ok(document.indexOf('template-code-editor.js') < document.indexOf('template-editor.js?'));
  for (const id of ['addCanvasText', 'formatSource', 'codeStatus', 'htmlSource']) assert.match(document, new RegExp('id="' + id + '"'));
  assert.equal((document.match(/data-code-insert="\{\{[a-zA-Z]+\}\}"/g) || []).length, 6);
  assert.doesNotMatch(document, /data-code-insert="\{\{schedule\}\}"/);
});

test('Cell spacing and height are general settings that tolerate an emptied field', async () => {
  const page = editor(); await page.api.start();
  const original = page.api.snapshot().source;
  page.api.design('Gap', '');
  assert.equal(page.api.snapshot().source, original);
  page.api.design('Gap', '14'); page.api.design('SlotHeight', '60');
  const edited = page.api.snapshot().source;
  assert.match(edited, /\.schedule-grid,[^{]*\{gap:14px!important\}\.schedule-table\{border-spacing:14px!important;border-collapse:separate!important\}/);
  assert.match(edited, /\.schedule-slot,\.schedule-interval\{height:60px!important;min-height:0!important\}/);
  assert.equal(page.api.snapshot().valid, true);
  page.api.setSource(edited);
  assert.equal(page.element('designGap').value, '14');
  assert.equal(page.element('designSlotHeight').value, '60');
  for (const [name, value] of [['Gap', '101'], ['Gap', '1.5'], ['SlotHeight', '5'], ['Gap', '4px;color:red']]) {
    page.api.design(name, value);
    assert.equal(page.api.snapshot().source, edited);
    assert.match(page.element('editorStatus').className, /error/);
  }
});

test('The General button leaves the code view, explains an invalid template and otherwise always selects', async () => {
  let selections = 0;
  const page = editor({
    canvasFactory: () => ({ prepare: source => source, refresh() {}, clear() {}, getSelection: () => null, selectGlobal() { selections++; } }),
    propertiesFactory: () => ({ select() {}, clear() {} })
  });
  await page.api.start();
  page.element('codeTab').handlers.click();
  page.element('selectCanvasGlobal').handlers.click();
  assert.equal(page.element('codePanel').hidden, true);
  assert.equal(selections, 1);
  page.api.setSource(html('Broken').replace('{{schedule}}', ''));
  page.element('selectCanvasGlobal').handlers.click();
  assert.equal(selections, 1);
  assert.match(page.element('editorStatus').textContent, /виправте помилку/);
});

test('A regional preview draws the groups the region really has, and the toolbar can try another number', async () => {
  const core = editor().window.ScheduleTemplateCore;
  const doc = layout => '<!doctype html><html><head></head><body data-schedule-layout="' + layout + '"><main>{{schedule}}</main></body></html>';
  const rows = rendered => (rendered.match(/<th scope="row" class="schedule-group">/g) || []).length;
  const kyiv = Array.from({ length: 60 }, (_, index) => 'GPV' + (Math.floor(index / 2) + 1) + '.' + (index % 2 + 1));
  assert.equal(rows(core.preview(doc('standard'), { subscriptionMeta: { isAllGroupsSubscription: true } })), 12);
  const wide = core.preview(doc('standard'), { subscriptionMeta: { isAllGroupsSubscription: true, groupKeys: kyiv } });
  assert.equal(rows(wide), 60);
  assert.match(wide, /<\/span>30\.2<\/th>/);
  const columns = core.preview(doc('numeric'), { subscriptionMeta: { isAllGroupsSubscription: true, groupKeys: kyiv } });
  assert.equal((columns.match(/<th scope="col" class="schedule-group">/g) || []).length, 60);
  // Anything that is not a group key is ignored, never written into the page.
  const odd = core.preview(doc('standard'), { subscriptionMeta: { isAllGroupsSubscription: true, groupKeys: ['<b>', 7, 'GPV3.1'] } });
  assert.equal(rows(odd), 1);
  assert.doesNotMatch(odd, /<b>/);
  // One address still shows its single day.
  const single = core.preview(doc('standard'), { subscriptionMeta: { isAllGroupsSubscription: false, groupKeys: kyiv } });
  assert.equal((single.match(/class="schedule-slot /g) || []).length, 24);

  const grant = 'G'.repeat(43);
  const bound = groupKeys => editor({ fragment: '#grant=' + grant, responder: url => url.includes('/template-editor/subscription')
    ? new Response(JSON.stringify({ scope: 'region', presetId: null, html: doc('standard'), imageTemplateDefaultCss: '', imageTemplates: [],
      subscription: { addressLabel: 'Київ', destinationLabel: 'Канал', regionId: 'kyiv', isAllGroupsSubscription: true, groupKeys } })) : null });
  const page = bound(kyiv); await page.api.start();
  assert.equal(rows(page.element('templatePreview').srcdoc), 60);
  assert.match(page.element('botBindingLabel').textContent, /У прикладі 60 груп/);
  assert.equal(page.element('previewGroupsAuto').textContent, 'Як у регіоні (60)');
  assert.equal(page.element('previewGroups').disabled, false);
  page.element('previewGroups').value = '24'; page.element('previewGroups').handlers.change();
  assert.equal(rows(page.element('templatePreview').srcdoc), 24);
  page.element('previewGroups').value = ''; page.element('previewGroups').handlers.change();
  assert.equal(rows(page.element('templatePreview').srcdoc), 60);

  const unknown = bound(null); await unknown.api.start();
  assert.equal(rows(unknown.element('templatePreview').srcdoc), 12);
  assert.match(unknown.element('botBindingLabel').textContent, /дізнатися не вдалося/);
  assert.equal(unknown.element('previewGroupsAuto').textContent, 'Типово (12)');
});

function bindingFixture({ grant = 'Q'.repeat(43), responder, shared, reload = false } = {}) {
  const page = editor({ fragment: reload ? '' : '#grant=' + grant, responder: async (url, options) => {
    const response = await responder?.(url, options);
    if (response) return response;
    if (url.includes('/template-editor/subscription')) return Response.json({
      scope: 'address', html: html('In bot'), subscription: { destinationLabel: 'Channel' },
      imageTemplates: [{ id: 'dark', label: 'dark', html: html('dark') }]
    });
    if (url.endsWith('/apply')) return Response.json({ submissionId: 'submission1' }, { status: 202 });
    if (url.endsWith('/apply/submission1')) return Response.json({ status: 'completed' });
  } });
  page.window.crypto = require('node:crypto').webcrypto;
  page.context.setTimeout = callback => callback();
  if (shared) page.window.localStorage = shared.window.localStorage;
  if (reload) page.window.sessionStorage = shared.window.sessionStorage;
  page.posts = () => page.requests.filter(r => r.options.method === 'POST').length;
  return page;
}

test('A grant cannot expose a standalone or different subscription draft, including on reset', async () => {
  const a = bindingFixture();
  const standalone = { version: 1, html: html('Standalone'), baseline: html('Base'), scope: 'address' };
  a.window.localStorage.setItem('dtek-template-editor-draft-v1', JSON.stringify(standalone));
  await a.api.start();
  assert.equal(a.element('restoreBanner').hidden, true);
  a.api.setSource(html('Draft A'));
  const b = bindingFixture({ grant: 'B'.repeat(43), shared: a });
  await b.api.start();
  assert.equal(b.element('restoreBanner').hidden, true);
  await b.api.restoreDraft();
  assert.equal(b.api.snapshot().source, html('In bot'));
  b.api.setSource(html('Draft B'));
  b.api.reset();
  const again = bindingFixture({ shared: a });
  await again.api.start();
  assert.equal(again.element('restoreBanner').hidden, false);
  await again.api.restoreDraft();
  assert.equal(again.api.snapshot().source, html('Draft A'));
  assert.equal(again.requests.some(req => req.url.includes('/catalog?')), false);
  assert.equal(again.window.localStorage.getItem('dtek-template-editor-draft-v1'), JSON.stringify(standalone));
  assert.equal(JSON.stringify([...again.window.localStorage.values]).includes('Q'.repeat(43)), false);
});

test('A temporary binding failure offers retry and never applies a local file to an unverified target', async () => {
  for (const failure of ['network', 'busy']) {
    const page = bindingFixture({ responder(url) {
      if (!url.includes('/subscription')) return;
      if (failure === 'network') throw new Error('offline');
      return new Response('{}', { status: 503 });
    } });
    let reloads = 0;
    page.window.location.reload = () => reloads++;
    await page.api.start();
    assert.equal(page.element('editorWorkspace').hidden, true);
    assert.equal(page.element('retryLoad').hidden, false);
    assert.equal(await page.api.save(), false);
    assert.equal(page.posts(), 0);
    page.element('retryLoad').handlers.click();
    assert.equal(reloads, 1);
    assert.ok(page.window.sessionStorage.getItem('dtek-template-editor-grant-v1'));
  }
});

test('Saving is locked throughout import and unlocks after an invalid file', async () => {
  const page = bindingFixture();
  await page.api.start();
  page.api.setSource(html('Unsaved'));
  let resolveFile;
  const reading = page.api.importFile({ size: 40, text: () => new Promise(resolve => { resolveFile = resolve; }) });
  assert.equal(page.element('applyToBot').disabled, true);
  assert.equal(await page.api.applyToBot(), false);
  assert.equal(page.posts(), 0);
  resolveFile('invalid');
  await reading;
  assert.equal(page.api.snapshot().source, html('Unsaved'));
  assert.equal(page.element('applyToBot').disabled, false);
});

test('An interrupted acknowledgment survives reload and GET recheck never resubmits or discards later edits', async () => {
  const page = bindingFixture({ responder(url) {
    if (url.endsWith('/apply/submission1')) throw new Error('offline');
  } });
  await page.api.start();
  page.api.setSource(html('Submitted'));
  assert.equal(await page.api.save(), false);
  assert.equal(page.element('applyToBot').textContent, 'Перевірити');
  assert.equal(page.posts(), 1);
  page.api.setSource(html('Newer'));
  const again = bindingFixture({ shared: page, reload: true });
  await again.api.start();
  assert.equal(again.api.snapshot().source, html('Newer'));
  assert.equal(await again.api.save(), true);
  assert.equal(again.posts(), 0);
  assert.equal(again.api.unsaved(), true);
  assert.match(again.element('botStatus').textContent, /нові зміни/);
  again.api.reset();
  assert.equal(again.api.snapshot().source, html('Submitted'));
  assert.equal(again.api.unsaved(), false);
});

test('A pending timeout can be checked repeatedly without creating a second submission', async () => {
  let status = 'pending';
  const page = bindingFixture({ responder(url) {
    if (url.endsWith('/apply/submission1')) return Response.json({ status });
  } });
  await page.api.start();
  page.api.setSource(html('First'));
  assert.equal(await page.api.save(), false);
  assert.match(page.element('botStatus').textContent, /Перевірити/);
  status = 'rejected';
  assert.equal(await page.api.save(), false);
  assert.equal(page.posts(), 1);
  assert.equal(page.api.unsaved(), true);
  status = 'completed';
  assert.equal(await page.api.save(), true);
  assert.equal(page.posts(), 2);
  assert.equal(page.api.unsaved(), false);
});

test('Losing access during a save leaves the working design available for file export', async () => {
  const page = bindingFixture({ responder(url) {
    if (url.endsWith('/apply')) return new Response('{}', { status: 401 });
  } });
  await page.api.start();
  page.api.setSource(html('My work'));
  assert.equal(await page.api.save(), false);
  assert.equal(page.element('saveFile').hidden, false);
  assert.equal(page.element('applyToBot').hidden, true);
  assert.equal(page.api.snapshot().source, html('My work'));
  assert.equal(page.window.sessionStorage.getItem('dtek-template-editor-grant-v1'), null);
  page.api.save();
  assert.equal(page.forms.length, 1);
  assert.equal(page.posts(), 1);
});

test('Standalone drafts retain each scope when the other is edited or reset', async () => {
  const a = editor({ query: '?scope=address' });
  await a.api.start();
  a.api.setSource(html('Address'));
  const b = editor({ query: '?scope=region' });
  b.window.localStorage = a.window.localStorage;
  await b.api.start();
  b.api.setSource(html('Region'));
  b.api.reset();
  const again = editor({ query: '?scope=address' });
  again.window.localStorage = a.window.localStorage;
  await again.api.start();
  assert.equal(again.api.snapshot().source, html('Address'));
});

test('A handed template from another scope cannot replace the bound design', async () => {
  const page = bindingFixture();
  page.window.location.href += '&draft=' + 'D'.repeat(43);
  await page.api.start();
  assert.equal(page.api.snapshot().scope, 'address');
  assert.equal(page.api.snapshot().source, html('In bot'));
  assert.equal(page.api.unsaved(), false);
  assert.equal(page.element('applyToBot').disabled, true);
  assert.equal(page.window.sessionStorage.getItem('dtek-template-editor-handoff-v1'), null);
});

test('Ctrl+S flushes a valid HTML edit immediately, before preview debounce', async () => {
  const page = editor();
  await page.api.start();
  const field = page.element('htmlSource');
  field.value = html('Latest');
  field.handlers.input();
  page.document.events.keydown({ key: 's', ctrlKey: true, target: field, preventDefault() {} });
  assert.equal(page.forms.length, 1);
  assert.equal(page.forms[0].children.find(input => input.name === 'html').value, html('Latest'));
});

test('A save splits typing history before the reply so Undo and Reset return to what the bot accepted', async () => {
  let complete;
  const page = bindingFixture({ responder(url) {
    if (url.endsWith('/apply/submission1')) return new Promise(resolve => { complete = resolve; });
  } });
  await page.api.start();
  const field = page.element('htmlSource');
  field.value = html('Sent'); field.handlers.input();
  const saving = page.api.save();
  await new Promise(resolve => setImmediate(resolve));
  field.value = html('Typed while saving'); field.handlers.input();
  complete(Response.json({ status: 'completed' }));
  assert.equal(await saving, true);
  assert.equal(page.api.snapshot().source, html('Typed while saving'));
  page.api.undo();
  assert.equal(page.api.snapshot().source, html('Sent'));
  assert.equal(page.api.unsaved(), false);
  page.api.undo();
  assert.equal(page.api.snapshot().source, html('In bot'));
  page.api.reset();
  assert.equal(page.api.snapshot().source, html('Sent'));
  assert.equal(page.api.unsaved(), false);
});

test('Reset while awaiting acknowledgment survives reload and recheck without another POST', async () => {
  const page = bindingFixture({ responder(url) {
    if (url.endsWith('/apply/submission1')) throw new Error('offline');
  } });
  await page.api.start();
  page.api.setSource(html('Queued'));
  assert.equal(await page.api.save(), false);
  page.api.reset();
  assert.equal(page.api.snapshot().source, html('In bot'));
  const again = bindingFixture({ shared: page, reload: true });
  await again.api.start();
  assert.equal(again.api.snapshot().source, html('In bot'));
  assert.equal(await again.api.save(), true);
  assert.equal(again.api.snapshot().source, html('In bot'));
  assert.equal(again.api.unsaved(), true);
  assert.equal(again.posts(), 0);
});

test('Undo after clearing code and opening a design restores the empty source in the code tab', async () => {
  const page = editor();
  await page.api.start();
  const field = page.element('htmlSource');
  field.value = ''; field.handlers.input();
  page.api.loadPreset('standard');
  page.api.setTab(false);
  page.api.undo();
  assert.equal(page.api.snapshot().source, '');
  assert.equal(page.element('codePanel').hidden, false);
  assert.equal(page.element('saveFile').disabled, true);
  page.api.undo();
  assert.equal(page.api.snapshot().source, html('dark'));
  assert.equal(page.element('preset').value, 'dark');
  page.api.redo(); page.api.redo();
  assert.equal(page.api.snapshot().source, html('standard'));
  assert.equal(page.element('preset').value, 'standard');
});

test('Whitespace normalization cannot mark a successful save dirty after Reset', async () => {
  const page = bindingFixture();
  await page.api.start();
  page.api.setSource(' \n' + html('Normalized') + '\n');
  assert.equal(await page.api.save(), true);
  page.api.reset();
  assert.equal(page.api.snapshot().source, html('Normalized'));
  assert.equal(page.api.unsaved(), false);
  assert.equal(page.element('applyToBot').disabled, true);
});

test('Already consumed, repeating and composing save shortcuts do not submit a file', async () => {
  const page = editor();
  await page.api.start();
  for (const extra of [{ defaultPrevented: true }, { repeat: true }, { isComposing: true }, { keyCode: 229 }]) {
    page.document.events.keydown({ key: 's', ctrlKey: true, target: { tagName: 'DIV' }, preventDefault() {}, ...extra });
  }
  assert.equal(page.forms.length, 0);
});

test('The initial standalone draft opens with one catalog even when a second request would fail', async () => {
  const saved = { version: 1, html: html('Draft'), baseline: html('Base'), scope: 'address', presetId: 'dark' };
  let catalogs = 0;
  const page = editor({ query: '?scope=address', saved, responder(url) {
    if (url.includes('/catalog?') && ++catalogs > 1) throw new Error('offline');
  } });
  await page.api.start();
  assert.equal(page.api.snapshot().source, saved.html);
  assert.equal(catalogs, 1);
  assert.equal(page.element('undoEdit').disabled, true);
});

test('Manually restored draft is the next local working copy, retaining the replaced edit in Undo', async () => {
  const saved = { version: 1, html: html('Recovered'), baseline: html('Base'), scope: 'address', presetId: 'dark' };
  const page = editor({ saved });
  await page.api.start();
  page.api.setSource(html('Replaced'));
  await page.api.restoreDraft();
  const draft = JSON.parse(page.window.localStorage.getItem('dtek-template-editor-draft-v1'));
  assert.equal(draft.html, saved.html);
  assert.equal(draft.baseline, saved.baseline);
  page.api.undo();
  assert.equal(page.api.snapshot().source, html('Replaced'));
});

test('Opening Elements while code is invalid keeps the user at the source that needs fixing', async () => {
  const page = editor({
    canvasFactory: () => ({ prepare: source => source, refresh() {}, clear() {}, getSelection: () => null }),
    propertiesFactory: () => ({ select() {}, clear() {} })
  });
  await page.api.start();
  page.api.setTab(true);
  page.api.setSource('invalid');
  let focused;
  page.element('htmlSource').focus = () => { focused = 'source'; };
  page.element('elementsPanelTab').focus = () => { focused = 'elements'; };
  page.element('showElements').handlers.click();
  assert.equal(page.element('codePanel').hidden, false);
  assert.equal(focused, 'source');
});

test('An invalid numeric design field blocks export and bot submission until corrected', async () => {
  const page = bindingFixture();
  await page.api.start();
  const input = page.element('designSize');
  input.type = 'number';
  input.value = '7';
  input.focus = () => { input.focused = true; };
  input.handlers.input({ target: input });
  page.api.design('Heading', 'Змінений текст');
  page.api.download();
  assert.equal(page.forms.length, 0);
  assert.equal(input.focused, true);
  assert.equal(await page.api.save(), false);
  assert.equal(page.posts(), 0);
  input.value = '20';
  input.handlers.input({ target: input });
  assert.equal(await page.api.save(), true);
  assert.equal(page.posts(), 1);
});

test('Change shape round-trips separately from stroke and fill', async () => {
  const page = editor();
  await page.api.start();
  const alter = page.window.ScheduleTemplateEditor.alterDesign;
  let source = alter(html(), 'ChangeLine', 'dashed');
  source = alter(source, 'ChangeShape', 'frame');
  page.api.setSource(source);
  assert.equal(page.element('designChangeShape').value, 'frame');
  assert.match(source, /--schedule-change-frame:1/);
  const line = alter(source, 'ChangeShape', 'line');
  assert.match(line, /--schedule-change-frame:0/);
  assert.doesNotMatch(line, /--schedule-change-frame:1/);
  assert.match(line, /--schedule-change-line-style:dashed/);
  assert.throws(() => alter(html(), 'ChangeShape', 'url(bad)'), /позначок змін/);
});
