const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

// The editor and the Mini App preview expand the "markup" layout with schedule-template-core.js; the bot expands it with
// ScheduleMarkupRenderer. These cases repeat MarkupLayoutTests (C#) with the same data and expect the same results.
const source = fs.readFileSync(path.join(__dirname, '..', 'wwwroot', 'schedule-template-core.js'), 'utf8');

function core() {
  const context = { window: {}, TextEncoder };
  vm.createContext(context);
  vm.runInContext(source, context);
  return context.window.ScheduleTemplateCore;
}

const template = markup => '<!doctype html><html><head><meta charset="utf-8"><style>.x{color:#111}</style></head>'
  + '<body data-schedule-layout="markup"><main data-schedule-container><h1>{{group}}</h1>{{schedule}}</main>'
  + '<div data-schedule-markup>' + markup + '</div></body></html>';

function halves(...runs) {
  return Array.from({ length: 24 }, (_, hour) => runs.find(([from, to]) => hour >= from && hour < to)?.[2] || 'yes')
    .flatMap(state => ({ first: ['no', 'yes'], second: ['yes', 'no'], mfirst: ['maybe', 'yes'] })[state] || [state, state]);
}

function expand(markup, groups, single = false) {
  const api = core();
  const parsed = api.markup.parse(template(markup));
  return api.markup.expand(parsed.definition, groups, single);
}

const texts = (html, pattern) => [...html.matchAll(pattern)].map(match => match[1]);

test('cards list only outages and summarise each group, as the bot does', () => {
  const html = expand(`<section data-each="group" class="card"><h2>{{group.label}}</h2>
    <p class="sum">{{group.off}} год без світла, {{group.outages}} відключ.</p>
    <ul data-if="has-outage"><li data-each="segment" data-if="outage" class="schedule-state-{{segment.state}}">{{segment.range}} · {{segment.duration}}</li></ul>
    <p data-if-not="has-outage" class="calm">Без відключень</p></section>`,
  [{ key: 'GPV2.1', name: 'Група 2.1', halves: halves([1, 3, 'no'], [8, 9, 'mfirst']), previous: null },
    { key: 'GPV2.2', name: 'Група 2.2', halves: halves(), previous: null }]);
  assert.deepEqual(texts(html, /<h2>([^<]*)<\/h2>/g), ['2.1', '2.2']);
  assert.deepEqual(texts(html, /<p class="sum">([^<]*)<\/p>/g), ['2 год без світла, 2 відключ.', '0 год без світла, 0 відключ.']);
  assert.deepEqual(texts(html, /<li class="[^"]*">([^<]*)<\/li>/g), ['01:00–03:00 · 2 год', '08:00–08:30 · 30 хв']);
  assert.match(html, /<li class="schedule-state-maybe">08:00–08:30/);
  assert.equal((html.match(/<ul>/g) || []).length, 1);
  assert.equal(texts(html, /<p class="calm">([^<]*)<\/p>/g).length, 1);
  assert.doesNotMatch(html, /data-each|data-if/);
});

test('changes against the previous schedule are marked per segment and hour, as the bot does', () => {
  const html = expand(`<div data-each="group"><span data-each="segment" class="s {{segment.state}} c-{{segment.change}}" title="{{segment.range}}">{{segment.was}}</span>
    <b class="sum">+{{group.added}} −{{group.removed}}</b><i data-each="hour" data-if="change" class="h {{hour.change}}">{{hour.number}}</i></div>`,
  [{ key: 'GPV1.1', name: 'Група 1.1', halves: halves([6, 8, 'no'], [12, 13, 'no'], [20, 21, 'maybe']),
    previous: halves([6, 9, 'no'], [20, 21, 'no']) }]);
  const changed = [...html.matchAll(/<span class="s [a-z]+ (c-[a-z]+)" title="([^"]*)">([a-z]*)<\/span>/g)].map(match => [match[2], match[1], match[3]]);
  assert.deepEqual(changed, [['08:00–09:00', 'c-removed', 'no'], ['12:00–13:00', 'c-added', 'yes'], ['20:00–21:00', 'c-changed', 'no']]);
  assert.match(html, /<b class="sum">\+1 −1<\/b>/);
  assert.deepEqual([...html.matchAll(/<i class="h ([a-z]+)">(\d+)<\/i>/g)].map(match => match[2] + ' ' + match[1]), ['08 removed', '12 added', '20 changed']);
  const runs = expand('<p data-each="group"><i data-each="run" data-if="outage" class="r c-{{run.change}}">{{run.range}}</i></p>',
    [{ key: 'GPV1.1', name: 'Група 1.1', halves: halves([6, 8, 'no'], [12, 13, 'no'], [20, 21, 'maybe']), previous: halves([6, 9, 'no'], [20, 21, 'no']) }]);
  assert.deepEqual([...runs.matchAll(/<i class="r (c-[a-z]*)">([^<]*)<\/i>/g)].map(match => match[2] + ' ' + match[1]),
    ['06:00–08:00 c-', '12:00–13:00 c-added', '20:00–21:00 c-changed']);
});

test('supplier data is escaped and cannot form a field', () => {
  const html = expand('<p data-each="group" class="n">{{group.name}}</p>', [{ key: 'GPV1.1', name: '<b>{{date}}</b>', halves: halves(), previous: null }]);
  assert.equal(html, '<p class="n">&lt;b&gt;&#123;&#123;date&#125;&#125;&lt;/b&gt;</p>');
});

test('the preview draws the author table with hour ranges and full rows, the definition block removed', () => {
  const api = core();
  const html = api.preview(template(`<table><thead><tr><th>Група</th><th data-each="hour" colspan="2">{{hour.range}}</th></tr></thead>
    <tbody><tr data-each="group"><th>{{group.name}}</th><td data-each="segment" data-split="yes" colspan="{{segment.span}}" class="schedule-state-{{segment.state}} c-{{segment.change}}">
    <span data-if="labelled">{{segment.label}}</span></td></tr></tbody></table>`), { subscriptionMeta: { isAllGroupsSubscription: true }, sampleChanges: true });
  assert.doesNotMatch(html, /data-schedule-markup|data-each/);
  assert.match(html, /<th colspan="2">00-01<\/th>/);
  const rows = [...html.matchAll(/<tr><th>Група [^<]*<\/th>([\s\S]*?)<\/tr>/g)].map(match => match[1]);
  assert.equal(rows.length, 12);
  for (const row of rows) assert.equal([...row.matchAll(/colspan="(\d+)"/g)].reduce((sum, match) => sum + Number(match[1]), 0), 48);
  assert.match(html, /c-added/);
  assert.match(html, /c-removed/);
  assert.match(html, /<h1>Усі групи<\/h1>/);
});

test('the editor reports markup mistakes while typing', () => {
  const api = core();
  assert.throws(() => api.normalize(template('<p data-each="group">{{group.colour}}</p>')), /Невідома позначка/);
  assert.throws(() => api.normalize(template('<p>x</p>').replace(' data-schedule-layout="markup"', '')), /data-schedule-layout="markup"/);
  assert.throws(() => api.normalize(template('<p>x</p>').replace('<div data-schedule-markup><p>x</p></div>', '')), /data-schedule-markup/);
  assert.throws(() => api.normalize('<!doctype html><html><head></head><body><main>{{schedule}}<p data-each="hour">x</p></main></body></html>'), /data-schedule-markup/);
  assert.doesNotThrow(() => api.normalize(template('<p data-each="group" style="grid-column:{{group.position}} / span 2">{{group.name}}</p>')));
  assert.throws(() => api.normalize(template('<p>{{group.name}}</p>')), /data-each="group"/);
  assert.throws(() => api.normalize(template('<p data-each="run">{{run.range}}</p>')), /цикли segment і run/i);
  assert.throws(() => api.normalize(template('<p data-each="group" data-if="typo">x</p>')), /умова в data-if/);
  assert.throws(() => api.normalize(template('<p data-each="group" style="grid-column:{{group.name}}">x</p>')), /недоступне в атрибуті style/);
  assert.throws(() => api.normalize(template('<p>x</p>').replace('</main>', '<p>{{group.name}}</p></main>')), /лише всередині/);
});

test('expanded markup renders legend icons and weekdays and treats an address as literal text', () => {
  const source = template('<!-- {{schedule}} --><i data-schedule-icon="no"></i><div data-schedule-weekdays></div><p>{{address}}</p>')
    .replace('<main', '<!-- {{schedule}} --><main');
  const api = core();
  const html = api.preview(api.normalize(source), { subscriptionMeta: { isAllGroupsSubscription: false, addressLabel: 'Будинок {{date}}' } });
  assert.match(html, /<svg class="schedule-legend-icon schedule-icon-no"/);
  assert.match(html, /<div class="schedule-weekdays">/);
  assert.match(html, /<p>Будинок \{\{date\}\}<\/p>/);
});

test('markup preview rejects oversized output from repeated void elements', () => {
  const markup = '<div data-each="group">' + ('<br data-each="half" title="' + 'a'.repeat(500) + '">').repeat(8) + '</div>';
  const groups = Array.from({ length: 24 }, () => ({ key: 'GPV1.1', name: 'Група 1.1', halves: halves() }));
  assert.throws(() => expand(markup, groups), /надто великий HTML/);
});
