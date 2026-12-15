const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/schedule-template-core.js'), 'utf8') + '\n'
  + fs.readFileSync(path.join(__dirname, '../wwwroot/post-settings.js'), 'utf8');
const html = (name = 'Original') => '<!doctype html><html lang="uk"><head><style>body{background:#123456;color:#142536}.sheet{background:#fefefe}.schedule-state-yes{background:#ffffff}.schedule-state-no{background:#182a4a}.schedule-state-maybe{background:#d4d6db}</style></head><body data-schedule-layout="numeric"><main class="sheet"><h1>' + name + '</h1><section>{{schedule}}</section><p>{{date}}</p></main></body></html>';

function studio({ selected = 'standard', custom = null } = {}) {
  const elements = new Map(), downloads = [], editorOpens = [], timers = [], closed = [];
  const element = id => {
    if (!elements.has(id)) elements.set(id, { id, value: '', checked: true, style: {}, children: [], disabled: false,
      hidden: false, textContent: '', classList: { toggle() {} }, replaceChildren() { this.children = []; }, append(...items) { this.children.push(...items); },
      focus() { this.focused = true; }, select() { this.selected = true; }, setAttribute() {}, removeAttribute() {} });
    return elements.get(id);
  };
  const context = vm.createContext({ URLSearchParams, TextEncoder, Blob, clearTimeout() {},
    URL,
    setTimeout(callback) { timers.push(callback); return timers.length; },
    window: { location: { search: '?subscriptionId=owned' }, addEventListener() {}, TelegramWebAppRequest: {},
      TemplateEditorTransfer: { create(options) { return { prepare() {}, download(template) { downloads.push(template); },
        openEditor(template) { editorOpens.push(template || options.getTemplate()); } }; } },
      Telegram: { WebApp: { enableClosingConfirmation() {}, disableClosingConfirmation() {},
        MainButton: { hide() {} }, BackButton: { show() {} } } } },
    document: { getElementById: element, addEventListener() {}, querySelectorAll: () => [],
      body: { append() {}, classList: { add() {}, remove() {} } },
      createElement() { return { style: {}, click() { closed.push(true); }, remove() {} }; } } });
  const expose = `globalThis.studio = {initializeTemplateBuilder,openTemplateBuilder,closeTemplateBuilder,
    setTemplateBuilderDraft,setTemplateBuilderTab,travelBuilderHistory,renderTemplateBuilderPreview,updateTemplateBuilderSource,updateTemplateBuilderDesign,
    applyTemplateBuilder,importTemplateBuilderFile,downloadSelectedImageTemplate,buildImageTemplate,resetAllToDefaults,openBrowserTemplateEditor,
    chooseCustomImageTemplateFile,pasteCustomImageTemplate,dropCustomImageTemplate,uploadImageTemplate,
    selection:()=>({id:$('imageTemplateId').value,html:customImageTemplateHtml}),lock:()=>{locked=true;},
    setup:(selected,custom,templates)=>{imageTemplateCatalog=new Map(templates.map(item=>[item.id,item]));
      $('imageTemplateId').value=selected;customImageTemplateHtml=custom;
      imageTemplateIdKnown=imageTemplateHtmlKnown=true;subscriptionMeta={isAllGroupsSubscription:false,groupLabel:'Група 1.1'};}};`;
  vm.runInContext(source.replace(/\}\)\(\);\s*$/, expose + '})();'), context);
  const api = context.studio;
  api.setup(selected, custom, ['standard', 'numeric', 'minimal', 'dark', 'contrast', 'compact', 'bolt', 'timeline', 'agenda', 'radial', 'mosaic']
    .map(id => ({ id, html: html(id) })));
  api.initializeTemplateBuilder();
  return { api, window: context.window, element, downloads, editorOpens, timers, closed, change(name, value) {
    const target = element('templateBuilder' + name); target.id = 'templateBuilder' + name; target.value = value;
    api.updateTemplateBuilderDesign({ target });
  } };
}

test('The inline assistant applies a palette as one preview update and keeps changes in the draft until Finish', async () => {
  const form = studio(); let guide;
  form.window.ScheduleTemplateWizard = { create(options) { guide = options; return { refresh() {} }; } };
  await form.api.openTemplateBuilder();
  const original = form.element('templateBuilderSource').value;
  let updates = 0;
  const core = form.window.ScheduleTemplateCore;
  form.window.ScheduleTemplateCore = { ...core, updatePreview(...args) { updates++; return core.updatePreview(...args); } };
  guide.onPalette({ Background: '#edf2f7', Panel: '#ffffff', Text: '#19263b', Border: '#d5deea', On: '#ffffff', Off: '#23375d', Maybe: '#f3d996', Radius: '8' });
  assert.equal(updates, 1);
  assert.equal(guide.getState().scope, 'address');
  assert.equal(guide.getState().valid, true);
  assert.match(form.element('templateBuilderSource').value, /#23375d/);
  assert.equal(form.api.selection().id, 'standard');
  form.api.travelBuilderHistory(false);
  assert.equal(form.element('templateBuilderSource').value, original);
  assert.equal(form.element('builderUndo').disabled, true);
  form.api.travelBuilderHistory(true);
  assert.match(form.element('templateBuilderSource').value, /#23375d/);
  guide.onPreset('minimal');
  assert.equal(guide.getState().presetId, 'minimal');
  guide.onFinish();
  assert.equal(form.api.selection().id, 'minimal');
  assert.equal(form.api.selection().html, null);
});

test('Studio coalesces typing, restores the previous base and clears redo on a new edit', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  const src = form.element('templateBuilderSource');
  const original = src.value;
  form.change('Heading', 'Г');
  form.change('Heading', 'Графік');
  const changed = src.value;
  assert.match(changed, /Графік/);
  form.api.setTemplateBuilderDraft(html('dark'), 'dark');
  form.api.travelBuilderHistory(false);
  assert.equal(src.value, changed);
  form.api.travelBuilderHistory(false);
  assert.equal(src.value, original);
  assert.equal(form.element('builderUndo').disabled, true);
  form.api.travelBuilderHistory(true);
  assert.equal(src.value, changed);
  form.change('Off', '#334466');
  assert.equal(form.element('builderRedo').disabled, true);
  form.api.travelBuilderHistory(true);
  assert.match(src.value, /#334466/);
  assert.equal(form.api.selection().id, 'standard');
});

test('Studio lets an invalid HTML draft be undone but blocks applying a broken redo', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  const src = form.element('templateBuilderSource');
  const original = src.value;
  const broken = original.replace('{{schedule}}', '');
  src.value = broken;
  form.api.updateTemplateBuilderSource();
  form.api.travelBuilderHistory(false);
  assert.equal(src.value, original);
  assert.equal(form.element('applyTemplateBuilder').disabled, false);
  form.api.travelBuilderHistory(true);
  assert.equal(src.value, broken);
  assert.equal(form.element('applyTemplateBuilder').disabled, true);
  assert.equal(form.api.selection().id, 'standard');
});

test('Invalid assistant text rolls the entire batch back and preserves the usable previous design', async () => {
  const form = studio(); let guide;
  form.window.ScheduleTemplateWizard = { create(options) { guide = options; return { refresh() {} }; } };
  await form.api.openTemplateBuilder();
  const previous = form.element('templateBuilderSource').value;
  assert.throws(() => guide.onText({ Heading: '{{unknown}}', Footer: 'Підпис', Size: '15' }), /познач|placeholder/i);
  assert.equal(form.element('templateBuilderSource').value, previous);
  assert.equal(form.element('applyTemplateBuilder').disabled, false);
  assert.equal(form.api.selection().id, 'standard');
});

test('Applying an unchanged native design retains its renderer and the previous custom backup', async () => {
  const saved = html('Saved upload');
  const form = studio();
  form.api.setup('standard', saved, [
    { id: 'standard', html: html('standard') + '\r\n', previewHtml: '<html><body>Native image</body></html>', previewWidth: 860 },
    { id: 'dark', html: html('dark') }
  ]);
  await form.api.openTemplateBuilder();
  assert.match(form.element('builderTemplatePreview').srcdoc, /Native image/);
  assert.equal(form.element('builderTemplatePreview').style.width, '860px');
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().id, 'standard');
  assert.equal(form.api.selection().html, saved);
  assert.equal(form.element('templateBuilderDialog').hidden, true);
  await form.api.openTemplateBuilder();
  form.api.setTemplateBuilderDraft(html('dark'), 'dark');
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().id, 'dark');
  assert.equal(form.api.selection().html, saved);
});

test('Editing a native design switches to the edited HTML and undo restores the native preview', async () => {
  const form = studio();
  form.api.setup('standard', null, [{ id: 'standard', html: html('standard'), previewHtml: '<body>Native image</body>' }]);
  await form.api.openTemplateBuilder();
  form.change('Heading', 'Оновлений заголовок');
  assert.match(form.element('builderTemplatePreview').srcdoc, /Оновлений заголовок/);
  form.api.travelBuilderHistory(false);
  assert.match(form.element('builderTemplatePreview').srcdoc, /Native image/);
  form.api.travelBuilderHistory(true);
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().id, 'custom');
  assert.match(form.api.selection().html, /Оновлений заголовок/);
});

test('Studio opening, editing, closing and reopening keep the selected design until Apply', async () => {
  const form = studio({ selected: 'custom', custom: html('Saved upload') });
  await form.api.openTemplateBuilder();
  assert.equal(form.element('templateBuilderSource').value, html('Saved upload'));
  form.change('Off', '#445566');
  assert.equal(form.api.selection().html, html('Saved upload'));
  assert.match(form.element('templateBuilderSource').value, /linear-gradient\(90deg,#445566 0 50%,#ffffff 50% 100%\)/);
  assert.match(form.element('templateBuilderSource').value, /<h1>Saved upload<\/h1>/);
  form.api.closeTemplateBuilder();
  assert.equal(form.element('templateBuilderDialog').hidden, true);
  await form.api.openTemplateBuilder();
  assert.match(form.element('templateBuilderSource').value, /#445566/);
  form.api.applyTemplateBuilder();
  assert.match(form.api.selection().html, /#445566/);
  assert.equal(form.api.selection().id, 'custom');
  assert.equal(form.element('templateBuilderDialog').hidden, true);
});

test('A new custom design without an uploaded file can open the browser editor from a standard base', async () => {
  const form = studio({ selected: 'custom' });
  form.api.openBrowserTemplateEditor();
  assert.equal(form.editorOpens.at(-1).html, html('standard'));
  assert.equal(form.editorOpens.at(-1).presetId, 'standard');
  assert.equal(form.api.selection().id, 'custom');
  assert.equal(form.api.selection().html, null);
});

test('A quick-editor heading can recover after an intermediate unknown placeholder', async () => {
  const form = studio({ selected: 'custom', custom: html('{{group}}') });
  await form.api.openTemplateBuilder();
  form.change('Heading', '{{grou}}');
  assert.equal(form.element('applyTemplateBuilder').disabled, true);
  form.change('Heading', 'Мій графік');
  assert.equal(form.element('applyTemplateBuilder').disabled, false);
  assert.match(form.element('templateBuilderSource').value, /<h1>Мій графік<\/h1>/);
});

test('The file button opens the native picker synchronously and permits selecting the same file again', () => {
  const form = studio({ selected: 'custom' });
  const input = form.element('customImageTemplateFile');
  input.value = 'C:\\fakepath\\design.html';
  let picked = 0;
  input.showPicker = () => { assert.equal(input.value, ''); picked++; };
  form.api.chooseCustomImageTemplateFile();
  form.api.chooseCustomImageTemplateFile();
  assert.equal(picked, 2);
  assert.equal(form.api.selection().html, null);
});

test('Older and rejected native pickers use the input click fallback and explain manual import', () => {
  const form = studio({ selected: 'custom' });
  const input = form.element('customImageTemplateFile');
  let clicked = 0;
  input.click = () => { clicked++; };
  form.api.chooseCustomImageTemplateFile();
  input.showPicker = () => { throw new Error('Picker unavailable'); };
  form.api.chooseCustomImageTemplateFile();
  assert.equal(clicked, 2);
  input.click = () => { throw new Error('Desktop host refused the picker'); };
  form.api.chooseCustomImageTemplateFile();
  assert.match(form.element('customImageTemplateStatus').textContent, /Вставити HTML-код/);
});

test('Pasted HTML replaces a pending file read only after explicit application', async () => {
  const form = studio({ selected: 'custom', custom: html('Saved') });
  let release;
  const pending = form.api.uploadImageTemplate({ target: { files: [{ name: 'old.html', size: 100,
    text: () => new Promise(resolve => { release = resolve; }) }] } });
  await form.api.pasteCustomImageTemplate();
  assert.equal(form.element('templateBuilderCode').hidden, false);
  assert.equal(form.element('templateBuilderSource').focused, true);
  assert.equal(form.element('templateBuilderSource').selected, true);
  form.element('templateBuilderSource').value = html('Pasted');
  form.api.updateTemplateBuilderSource();
  assert.equal(form.api.selection().html, html('Saved'));
  form.api.applyTemplateBuilder();
  release(html('Late file')); await pending;
  assert.equal(form.api.selection().html, html('Pasted'));
});

test('Dropping an HTML file uses the same validation and clears file reads for retries', async () => {
  const form = studio({ selected: 'custom' });
  let prevented = false;
  await form.api.dropCustomImageTemplate({ preventDefault() { prevented = true; }, dataTransfer: { files: [{
    name: 'drop.html', size: 100, text: async () => html('Dropped') }] } });
  assert.equal(prevented, true);
  assert.equal(form.api.selection().html, html('Dropped'));
  const input = { value: 'C:\\fakepath\\invalid.html', files: [{ name: 'invalid.html', size: 10, text: async () => '<script>bad</script>' }] };
  await form.api.uploadImageTemplate({ target: input });
  assert.equal(input.value, '');
  assert.equal(form.api.selection().html, html('Dropped'));
  assert.match(form.element('customImageTemplateStatus').className, /error/);
});

test('Locked settings cannot open a picker, paste editor or import a dropped file', async () => {
  const form = studio({ selected: 'custom', custom: html('Saved') });
  let clicks = 0;
  form.element('customImageTemplateFile').showPicker = () => { clicks++; };
  form.api.lock();
  form.api.chooseCustomImageTemplateFile();
  await form.api.pasteCustomImageTemplate();
  await form.api.dropCustomImageTemplate({ preventDefault() {}, dataTransfer: { files: [{ name: 'new.html', size: 100, text: async () => html('New') }] } });
  assert.equal(clicks, 0);
  assert.equal(form.api.selection().html, html('Saved'));
});

test('Every built-in design downloads its editable HTML without replacing data placeholders', async () => {
  const form = studio();
  for (const id of ['standard', 'numeric', 'minimal', 'dark', 'contrast', 'compact', 'bolt', 'timeline', 'agenda', 'radial', 'mosaic']) {
    form.element('imageTemplateId').value = id;
    form.api.downloadSelectedImageTemplate();
    assert.equal(form.downloads.at(-1).html, html(id));
    assert.equal(form.downloads.at(-1).filename, 'schedule-template-' + id + '.html');
    assert.equal(form.api.selection().id, id);
    assert.equal(form.api.selection().html, null);
  }
});

test('Invalid HTML cannot replace the valid preview or become the saved template', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  const preview = form.element('builderTemplatePreview').srcdoc;
  form.element('templateBuilderSource').value = html('Unsafe').replace('</body>', '<script>alert(1)</script></body>');
  form.api.updateTemplateBuilderSource();
  form.api.renderTemplateBuilderPreview();
  assert.equal(form.element('builderTemplatePreview').srcdoc, preview);
  assert.equal(form.element('applyTemplateBuilder').disabled, true);
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().id, 'standard');
  assert.equal(form.api.selection().html, null);
});

test('Broken file import reports its error while preserving a valid, applicable studio draft', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  form.change('Heading', 'Working');
  const before = form.element('templateBuilderSource').value;
  await form.api.importTemplateBuilderFile({ target: { files: [{ size: 3, text: async () => 'bad' }] } });
  assert.match(form.element('templateBuilderStatus').className, /error/);
  assert.equal(form.element('templateBuilderSource').value, before);
  assert.equal(form.element('applyTemplateBuilder').disabled, false);
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().html, before);
});

test('Resizing or editing a different field cannot commit the previous value under an invalid size', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  form.change('Size', '62');
  form.api.renderTemplateBuilderPreview();
  assert.equal(form.element('applyTemplateBuilder').disabled, true);
  form.change('Heading', 'Next');
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().id, 'standard');
  form.change('Size', '18');
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().id, 'custom');
  assert.match(form.api.selection().html, /18px!important/);
});

for (const later of ['source', 'base', 'close']) {
  test('A slow import cannot overwrite a newer ' + later + ' action', async () => {
    const form = studio();
    await form.api.openTemplateBuilder();
    let release;
    const pending = form.api.importTemplateBuilderFile({ target: { files: [{ size: 100, text: () => new Promise(resolve => { release = resolve; }) }] } });
    form.api.applyTemplateBuilder();
    assert.equal(form.api.selection().id, 'standard');
    if (later === 'source') {
      form.element('templateBuilderSource').value = html('New code');
      form.api.updateTemplateBuilderSource();
    } else if (later === 'base') form.api.setTemplateBuilderDraft(html('New base'));
    else form.api.closeTemplateBuilder();
    release(html('Old import'));
    await pending;
    assert.doesNotMatch(form.element('templateBuilderSource').value, /Old import/);
    assert.equal(form.api.selection().id, 'standard');
  });
}

test('Generating a new grid inside the studio only changes its draft', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  form.element('templateBuilderHeading').value = 'ЖК <Сонце>';
  form.api.buildImageTemplate();
  assert.equal(form.api.selection().id, 'standard');
  assert.equal(form.api.selection().html, null);
  assert.match(form.element('templateBuilderSource').value, /ЖК &lt;Сонце&gt;/);
  form.api.applyTemplateBuilder();
  assert.equal(form.api.selection().id, 'custom');
  assert.match(form.api.selection().html, /ЖК &lt;Сонце&gt;/);
});

test('Submission lock blocks studio changes and application', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  const draft = form.element('templateBuilderSource').value;
  form.api.lock();
  form.change('Heading', 'After lock');
  form.api.applyTemplateBuilder();
  assert.equal(form.element('templateBuilderSource').value, draft);
  assert.equal(form.api.selection().id, 'standard');
});

test('Reopening an applied template restores its visual font, size, radius and palette controls', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  for (const [name, value] of [['Font', 'verdana'], ['Size', '24'], ['Radius', '0'], ['Border', '#abcdef'], ['Off', '#445566']])
    form.change(name, value);
  form.api.applyTemplateBuilder();
  await form.api.openTemplateBuilder();
  for (const [name, value] of [['Font', 'verdana'], ['Size', '24'], ['Radius', '0'], ['Border', '#abcdef'], ['Off', '#445566']])
    assert.equal(form.element('templateBuilder' + name).value, value, name);
});

test('Switching from code to design preserves palette edits made directly in HTML', async () => {
  const form = studio();
  await form.api.openTemplateBuilder();
  form.api.setTemplateBuilderTab(true);
  form.element('templateBuilderSource').value = html('Edited code').replace('#ffffff', '#abcdef').replace('#d4d6db', '#ddeeff');
  form.api.updateTemplateBuilderSource();
  form.api.setTemplateBuilderTab(false);
  assert.equal(form.element('templateBuilderOn').value, '#abcdef');
  assert.equal(form.element('templateBuilderMaybe').value, '#ddeeff');
  form.change('Off', '#445566');
  assert.match(form.element('templateBuilderSource').value, /linear-gradient\(90deg,#445566 0 50%,#abcdef 50% 100%\)/);
  assert.match(form.element('templateBuilderSource').value, /linear-gradient\(90deg,#445566 0 50%,#ddeeff 50% 100%\)/);
});

test('Changing one imported state preserves background-color and RGB colors of the other states', async () => {
  const custom = html('Imported CSS').replace('.schedule-state-yes{background:#ffffff}', '.schedule-state-yes{background-color:#22cc44}')
    .replace('.schedule-state-maybe{background:#d4d6db}', '.schedule-state-maybe{background:rgb(255,220,0)}');
  const form = studio({ selected: 'custom', custom });
  await form.api.openTemplateBuilder();
  assert.equal(form.element('templateBuilderOn').value, '#22cc44');
  assert.equal(form.element('templateBuilderMaybe').value, '#ffdc00');
  form.change('Off', '#aabbcc');
  const edited = form.element('templateBuilderSource').value;
  const overrides = /<style id="schedule-builder-palette">([\s\S]*?)<\/style>/.exec(edited)[1];
  assert.doesNotMatch(overrides, /\.schedule-state-(?:yes|maybe),/);
  assert.match(edited, /\.schedule-state-yes\{background-color:#22cc44\}/);
  assert.match(overrides, /linear-gradient\(90deg,#aabbcc 0 50%,rgb\(255,220,0\) 50% 100%\)/);
  form.change('Maybe', '#cc7700');
  assert.match(form.element('templateBuilderSource').value, /\.schedule-state-no,\.legend-no\{background:#aabbcc!important/);
});

test('CSS variables and short hex survive opening and changing a different palette state', async () => {
  const custom = html('Variables').replace('<style>', '<style>:root{--power-on:#3a5}')
    .replace('.schedule-state-yes{background:#ffffff}', '.schedule-state-yes{background:var(--power-on)}');
  const form = studio({ selected: 'custom', custom });
  await form.api.openTemplateBuilder();
  assert.equal(form.element('templateBuilderOn').value, '#33aa55');
  form.change('Off', '#aabbcc');
  assert.match(form.element('templateBuilderSource').value, /linear-gradient\(90deg,#aabbcc 0 50%,var\(--power-on\) 50% 100%\)/);
  assert.doesNotMatch(form.element('templateBuilderSource').value, /\.schedule-state-yes,\.legend-yes\{background:/);
});

for (const layout of ['agenda', 'radial']) {
  test('The ' + layout + ' layout exposes a working size control and applicable shape controls', async () => {
    const form = studio({ selected: 'custom', custom: html(layout).replace('data-schedule-layout="numeric"', 'data-schedule-layout="' + layout + '"') });
    await form.api.openTemplateBuilder();
    assert.equal(form.element('templateBuilderBorder').disabled, layout === 'radial');
    assert.equal(form.element('templateBuilderRadius').disabled, layout === 'radial');
    form.change('Size', '22');
    assert.match(form.element('templateBuilderSource').value, /\.interval-range,\.radial-hour-label\{font-size:22px!important\}/);
    assert.match(form.element('builderTemplatePreview').srcdoc, layout === 'radial' ? /class="radial-hour-label/ : /class="interval-range/);
  });
}

test('A retained draft reports its actual base after selecting a different post design', async () => {
  const form = studio({ selected: 'dark' });
  await form.api.openTemplateBuilder();
  form.change('Off', '#aabbcc');
  const draft = form.element('templateBuilderSource').value;
  form.api.closeTemplateBuilder();
  form.element('imageTemplateId').value = 'minimal';
  await form.api.openTemplateBuilder();
  assert.equal(form.element('templateBuilderSource').value, draft);
  assert.equal(form.element('templateBuilderBase').value, 'dark');
  assert.equal(form.api.selection().id, 'minimal');
  form.api.closeTemplateBuilder();
  form.api.resetAllToDefaults();
  await form.api.openTemplateBuilder();
  assert.equal(form.element('templateBuilderSource').value, html('standard'));
  assert.equal(form.element('templateBuilderBase').value, 'standard');
});

test('An imported draft identifies the imported file instead of a saved preset', async () => {
  const form = studio({ selected: 'dark' });
  await form.api.openTemplateBuilder();
  await form.api.importTemplateBuilderFile({ target: { files: [{ size: 200, text: async () => html('Imported') }] } });
  assert.equal(form.element('templateBuilderBase').value, 'imported');
  assert.equal(form.element('loadTemplateBuilderBase').disabled, true);
  form.api.closeTemplateBuilder();
  await form.api.openTemplateBuilder();
  assert.equal(form.element('templateBuilderBase').value, 'imported');
  assert.equal(form.element('templateBuilderSource').value, html('Imported'));
});

test('Timeline shape and size controls target the tracks and labels present in its rendered markup', async () => {
  const form = studio({ selected: 'custom', custom: html('Timeline').replace('data-schedule-layout="numeric"', 'data-schedule-layout="timeline"') });
  await form.api.openTemplateBuilder();
  form.change('Border', '#abcdef');
  form.change('Radius', '3');
  form.change('Size', '20');
  const preview = form.element('builderTemplatePreview').srcdoc;
  for (const className of ['timeline-track', 'hour-track', 'timeline-axis', 'hour-label'])
    assert.match(preview, new RegExp('class="' + className + '"'), className);
  assert.match(preview, /body \.timeline-track,body \.hour-track\{border-color:#abcdef!important\}/);
  assert.match(preview, /\.timeline-track,\.hour-track\{border-radius:3px!important\}/);
  assert.match(preview, /\.timeline-axis,\.interval-range,\.radial-hour-label\{font-size:20px!important\}/);
});
