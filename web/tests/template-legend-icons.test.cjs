const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../wwwroot/schedule-template-core.js'), 'utf8');

function core() {
  const window = {};
  vm.runInNewContext(source, { window, TextEncoder });
  return window.ScheduleTemplateCore;
}

const page = legend => '<!doctype html><html><head></head><body data-schedule-layout="standard"><main><p>' + legend
  + '</p>{{schedule}}</main></body></html>';

test('Legend markers preview as the bot\'s built-in icons', () => {
  const preview = core().preview(page('<i data-schedule-icon="no"></i> немає <i data-schedule-icon=\'maybe\'></i> '
    + '<I DATA-SCHEDULE-ICON=yes></I> є'));
  assert.match(preview, /<svg class="schedule-legend-icon schedule-icon-no" viewBox="0 0 20 20" aria-hidden="true"><path fill="currentColor" d="M18\.75/);
  assert.match(preview, /<svg class="schedule-legend-icon schedule-icon-maybe" viewBox="0 0 20 20"/);
  assert.match(preview, /<svg class="schedule-legend-icon schedule-icon-yes" viewBox="0 0 16 16"/);
  assert.doesNotMatch(preview, /data-schedule-icon/i);
});

test('The canvas editor\'s node tags do not hide legend icons', () => {
  const preview = core().preview(page('<i data-schedule-icon="no" data-template-node="0-0-0"></i>'));
  assert.match(preview, /class="schedule-legend-icon schedule-icon-no"/);
});

test('The weekday marker previews as the week strip, also with canvas node tags', () => {
  for (const marker of ['<div data-schedule-weekdays></div>', '<div data-schedule-weekdays="" data-template-node="0-0"></div>']) {
    const preview = core().preview(page('</p>' + marker + '<p>'));
    assert.equal((preview.match(/<span class="schedule-weekday/g) || []).length, 7);
    assert.match(preview, /<div class="schedule-weekdays"><span class="schedule-weekday is-active">Пн<\/span><span class="schedule-weekday">Вт</);
    assert.doesNotMatch(preview, /data-schedule-weekdays/);
  }
  assert.doesNotMatch(core().preview(page('<div data-schedule-weekdays>x</div><div class="a"></div>')), /schedule-weekday"/);
});

test('Unknown states, content and escaped text are left alone', () => {
  const preview = core().preview(page('<i data-schedule-icon="NO"></i><i data-schedule-icon="first"></i>'
    + '<i data-schedule-icon="no">x</i>&lt;i data-schedule-icon="no"&gt;&lt;/i&gt;'));
  assert.doesNotMatch(preview, /schedule-legend-icon/);
});
