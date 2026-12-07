const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const read = name => fs.readFileSync(path.join(__dirname, '../wwwroot', name), 'utf8');
const window = {};
vm.runInNewContext(read('template-code-editor.js'), { window });
const coreWindow = {};
vm.runInNewContext(read('schedule-template-core.js'), { window: coreWindow, TextEncoder });
const { highlight, format, formatCss } = window.TemplateCodeEditor;
const painted = markup => markup.replace(/<[^>]+>/g, '').replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');
const sample = '<!doctype html><html lang="uk"><head><meta charset="utf-8"><style>/* палітра */body{margin:0;background:#111827;font-family:"Segoe UI",Arial}'
  + '@media(max-width:600px){.sheet{padding:8px}}.schedule-state-no{background:#182a4a!important}</style></head>'
  + '<body data-schedule-layout="numeric"><main class="sheet"><!-- шапка --><h1>Графік {{group}} · <strong>{{date}}</strong> & далі</h1>'
  + '<div class="legend"><span>Є</span><span>Немає</span></div><section>{{schedule}}</section><hr><p id="schedule-builder-footer">Оновлено: {{updatedAt}}</p></main></body></html>';

test('The painted layer repeats the source character for character, so the caret always sits on its letter', () => {
  for (const source of [sample, format(sample), '', '<', '<div', '<p class="a', '<style>body{color:red', '<!-- відкритий коментар', 'a < b {{date', '<style>a{content:"}"}</style>'])
    assert.equal(painted(highlight(source)), source);
});

test('Tags, attributes, styles and template fields get their own colours', () => {
  const markup = highlight(sample);
  assert.match(markup, /<span class="tk-tag">&lt;main<\/span>/);
  assert.match(markup, /<span class="tk-attr">class<\/span><span class="tk-punc">=<\/span><span class="tk-str">"sheet"<\/span>/);
  assert.match(markup, /<span class="tk-com">\/\* палітра \*\/<\/span><span class="tk-sel">body<\/span>/);
  assert.match(markup, /<span class="tk-prop">margin<\/span><span class="tk-punc">:<\/span><span class="tk-val">0<\/span>/);
  assert.match(markup, /<span class="tk-at">@media\(max-width:600px\)<\/span>/);
  assert.match(markup, /<span class="tk-com">&lt;!-- шапка --&gt;<\/span>/);
  assert.match(markup, /<span class="tk-field">\{\{schedule\}\}<\/span>/);
  assert.doesNotMatch(markup, /tk-err/);
});

test('Tags and fields the bot rejects are marked where they are typed', () => {
  assert.match(highlight('<p>{{grou}}</p>'), /<span class="tk-err">\{\{grou\}\}<\/span>/);
  assert.match(highlight('<script>alert(1)</script>'), /<span class="tk-err">&lt;script<\/span>/);
  assert.match(highlight('<p title="{{nope}}">x</p>'), /<span class="tk-err">\{\{nope\}\}<\/span>/);
  assert.match(highlight('<img src=x onerror=alert(1)>'), /<span class="tk-err">&lt;img<\/span>/);
  assert.doesNotMatch(highlight('<p>&lt;script&gt;</p>'), /<script/);
});

test('Formatting only moves whitespace, stays valid and does not change on a second pass', () => {
  const tidy = format(sample);
  assert.equal(format(tidy), tidy);
  assert.ok(tidy.split('\n').length > 20);
  // Declarations gain a closing semicolon; nothing else but whitespace differs.
  const squeeze = text => text.replace(/\s+/g, '').replace(/;\}/g, '}');
  assert.equal(squeeze(tidy), squeeze(sample));
  // The sample also carries a comment and an @media rule to exercise the formatter; the bot accepts neither.
  const accepted = format(sample.replace(/@media[^}]*\}\}/, '').replace(/\/\*[^*]*\*\//g, ''));
  assert.equal(coreWindow.ScheduleTemplateCore.normalize(accepted), accepted);
  assert.throws(() => coreWindow.ScheduleTemplateCore.normalize(tidy), /@-правила/);
});

test('Formatting keeps text and inline tags on their line, so no visible space appears or disappears', () => {
  const tidy = format(sample);
  assert.match(tidy, /\n {6}<h1>Графік \{\{group\}\} · <strong>\{\{date\}\}<\/strong> & далі<\/h1>\n/);
  assert.match(tidy, /\n {6}<div class="legend"><span>Є<\/span><span>Немає<\/span><\/div>\n/);
  assert.match(tidy, /\n {6}<section>\{\{schedule\}\}<\/section>\n {6}<hr>\n/);
  assert.match(tidy, /^<!doctype html>\n<html lang="uk">\n {2}<head>\n {4}<meta charset="utf-8">\n {4}<style>\n/);
  assert.equal(format('<div>a  <b>b</b>\n   c</div>'), '<div>a <b>b</b> c</div>');
  assert.equal(format('<div><p>one</p><p>two</p></div>'), '<div>\n  <p>one</p>\n  <p>two</p>\n</div>');
});

test('Styles are split into readable rules without touching strings, comments or nested blocks', () => {
  assert.deepEqual(Array.from(formatCss('a{color:red}')), ['a { color: red; }']);
  assert.deepEqual(Array.from(formatCss('a:hover , b{content:"x;  {y}";margin:0 auto!important}')), ['a:hover , b { content: "x;  {y}"; margin: 0 auto!important; }']);
  assert.deepEqual(Array.from(formatCss('/* note */@media (max-width:600px){.a{b:c}.d{e:f}}')),
    ['/* note */', '@media (max-width:600px) {', '  .a { b: c; }', '  .d { e: f; }', '}']);
  const long = formatCss('.sheet{width:1120px;max-width:100%;padding:26px;background:#1f2937;border:1px solid #4b5563;border-radius:24px}');
  assert.equal(long[0], '.sheet {');
  assert.equal(long[1], '  width: 1120px;');
  assert.equal(long.at(-1), '}');
  assert.deepEqual(Array.from(formatCss('a{}')), ['a {}']);
});

test('Unfinished or mismatched markup is formatted without losing a character', () => {
  assert.equal(format('<style>a{b:c'), '<style>\n  a { b: c; }');
  for (const source of ['<div><p>text', '</div><p>x</p>', '<div>\n<span>a</span>\n</section></div>']) {
    const squeeze = text => text.replace(/\s+/g, '').replace(/;\}/g, '}').replace(/;$/, '');
    assert.equal(squeeze(format(source)), squeeze(source));
  }
});
