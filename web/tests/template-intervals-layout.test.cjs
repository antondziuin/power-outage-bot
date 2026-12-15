const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

// The editor and the Mini App preview draw the intervals layout with schedule-template-core.js; the bot draws it with
// CustomScheduleHtmlRenderer.BuildIntervals. Both must merge the same runs and label them by the same rules.
const source = fs.readFileSync(path.join(__dirname, '..', 'wwwroot', 'schedule-template-core.js'), 'utf8');
const template = '<!doctype html><html><head><style>.page{display:block}</style></head>'
  + '<body data-schedule-layout="intervals"><main class="page" data-schedule-container>{{group}}{{schedule}}</main></body></html>';

function core() {
  const context = { window: {} };
  vm.createContext(context);
  vm.runInContext(source, context);
  return context.window.ScheduleTemplateCore;
}

function rows(html) {
  return [...html.matchAll(/<tr><th scope="row"[^>]*>.*?<\/th>(.*?)<\/tr>/g)].map(match => match[1]);
}

function runs(row) {
  return [...row.matchAll(/<td colspan="(\d+)" class="schedule-interval schedule-state-(no|maybe)( is-small| is-tiny)?"[^>]*>(?:<span class="schedule-interval-time">([^<]*)<\/span>)?<\/td>/g)]
    .map(match => [match[2], Number(match[1]), (match[3] || '').trim(), match[4] || '']);
}

function halfCount(row) {
  return [...row.matchAll(/<td( colspan="(\d+)")?/g)].reduce((sum, match) => sum + Number(match[2] || 1), 0);
}

test('intervals preview merges every outage run into one labelled cell, like the bot', () => {
  const html = core().preview(template, { subscriptionMeta: { isAllGroupsSubscription: true } });
  const table = rows(html);
  assert.equal(table.length, 12);
  assert.match(html, /<th scope="col" class="schedule-hour" colspan="2">23-24<\/th>/);
  assert.match(html, /<th scope="col" class="schedule-hour" colspan="2">00-01<\/th>/);
  for (const row of table) assert.equal(halfCount(row), 48);
  assert.deepEqual(runs(table[0]), [
    ['no', 8, '', '00:00–04:00'], ['maybe', 4, 'is-small', '04:00–06:00'],
    ['no', 8, '', '10:00–14:00'], ['maybe', 4, 'is-small', '14:00–16:00'], ['no', 8, '', '20:00–24:00']]);
  assert.doesNotMatch(html, /schedule-slot|<svg/);
});

test('half-hour edges start and end runs mid-hour and shorten their labels', () => {
  const html = core().preview(template, { subscriptionMeta: { isAllGroupsSubscription: true }, sampleSplits: true });
  assert.deepEqual(runs(rows(html)[0]), [
    ['no', 7, '', '00:00–03:30'], ['maybe', 4, 'is-small', '03:30–05:30'],
    ['no', 9, '', '09:30–14:00'], ['maybe', 4, 'is-small', '14:00–16:00'], ['no', 8, '', '20:00–24:00']]);
  assert.match(html, /<td class="schedule-interval-gap schedule-state-yes is-hour-end"><\/td>/);
});

test('the change sample keeps each outage one bar with its whole time and merges cancelled hours, like the bot', () => {
  const html = core().preview(template, { subscriptionMeta: { isAllGroupsSubscription: true }, sampleChanges: true });
  const row = rows(html)[0];
  // Every outage run is still a single cell; the changed stretch is marked inside it.
  assert.equal(halfCount(row), 48);
  assert.match(row, /<td colspan="\d+" class="schedule-interval schedule-state-no"[^>]*><div class="schedule-interval-body"[^>]*><span class="schedule-interval-part schedule-change-(added|removed)"/);
  assert.match(row, /<td colspan="\d+" class="schedule-interval-gap schedule-state-yes( is-hour-end)? schedule-change-removed"><\/td>/);
  assert.match(html, /<div class="schedule-change-legend">/);
});

test('a single-group preview keeps one row of the same table', () => {
  const html = core().preview(template, { subscriptionMeta: { isAllGroupsSubscription: false, groupKey: 'GPV2.2' } });
  const table = rows(html);
  assert.equal(table.length, 1);
  assert.match(html, /<span class="schedule-group-prefix">Група <\/span>2\.2<\/th>/);
});

test('Half-hour samples agree across the timeline, clock, agenda and hour cards', () => {
  const renderer = core();
  for (const isAllGroupsSubscription of [false, true]) {
    const subscriptionMeta = { isAllGroupsSubscription, groupKeys: ['GPV1.1'] };
    for (const layout of ['timeline', 'radial', 'agenda', 'mosaic', 'splitday']) {
      const doc = template.replace('"intervals"', '"' + layout + '"');
      const plain = renderer.preview(doc, { subscriptionMeta });
      const split = renderer.preview(doc, { subscriptionMeta, sampleSplits: true });
      const marked = renderer.preview(doc, { subscriptionMeta, sampleSplits: true, sampleChanges: true });
      assert.ok(plain !== split, layout);
      if (layout === 'timeline' || layout === 'radial') {
        assert.match(plain, /03:30–04:00 · Немає світла/);
        assert.match(split, /03:30–04:00 · Можливе відключення/);
        assert.match(marked, /schedule-state-maybe schedule-change-changed/);
      } else if (layout === 'agenda') {
        assert.match(split, /00:00–03:30/);
        assert.match(split, /03:30–05:30/);
        assert.match(marked, /schedule-state-maybe schedule-change-changed"><strong class="interval-range">03:30–04:30/);
      } else {
        assert.match(marked, /schedule-state-nmfirst schedule-change-half schedule-change-second-changed" title="03:00–03:30 · Немає світла; 03:30–04:00 · Можливе відключення">/);
        if (layout === 'mosaic') assert.match(marked, /class="slot-caption">Зміна о 03:30<\/span>/);
      }
    }
  }
});

test('A regional image leaves the address token empty, like render_all_groups', () => {
  const doc = template.replace('{{group}}', '<h1>{{group}}</h1><p>{{address}}</p>');
  const html = core().preview(doc, { subscriptionMeta: { isAllGroupsSubscription: true, addressLabel: 'Private' } });
  assert.ok(html.includes('<h1>Усі групи</h1><p></p>'));
});

test('clean preview uses all 48 slots and prints changes once under the correct row', () => {
  const clean = template.replace('"intervals"', '"clean"');
  const subscriptionMeta = { groupKey: 'GPV3.2', isAllGroupsSubscription: false };
  const html = core().preview(clean, { subscriptionMeta });
  assert.equal((html.match(/class="schedule-segment /g) || []).length, 48);
  assert.match(html, /class="schedule-group-title">3\.2</);
  assert.match(html, /class="clean-times">/);
  assert.doesNotMatch(html, /class="delta-time/);
  for (const doc of [clean, template]) {
    const marked = core().preview(doc, { subscriptionMeta, sampleChanges: true });
    assert.match(marked, /class="schedule-change-legend"/);
    assert.doesNotMatch(marked, /class="delta-(?:time|row)/);
    if (doc === clean) assert.match(marked, /class="clean-times"><span class="off">/);
  }
  const updated = core().preview(clean, { subscriptionMeta, sampleChanges: true, showChangeIntervals: true });
  assert.match(updated, /class="delta-time delta-added">\+ /);
  assert.match(updated, /class="delta-time delta-removed">− /);
  assert.doesNotMatch(updated, /class="delta-row"/);
  const intervals = core().preview(template, { subscriptionMeta, sampleChanges: true, showChangeIntervals: true });
  assert.equal((intervals.match(/class="delta-row"/g) || []).length, 1);
});
