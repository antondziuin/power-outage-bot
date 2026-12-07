const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const templates = [
  'templates/html/schedule-shared.js'
].map(name => ({ name, source: fs.readFileSync(path.join(__dirname, '../..', name), 'utf8') }));

class Element {
  constructor() {
    this.children = [];
    this.className = '';
    this.style = {};
    this.attributes = {};
    this.classList = {
      add: (...names) => { this.className = [...new Set([...this.className.split(/\s+/).filter(Boolean), ...names])].join(' '); },
      contains: name => this.className.split(/\s+/).includes(name)
    };
  }
  set innerHTML(value) {
    this.children = [];
    this._text = value.replace(/<[^>]+>/g, '');
  }
  set textContent(value) { this._text = value; this.children = []; }
  get textContent() { return (this._text || '') + this.children.map(child => child.textContent).join(''); }
  appendChild(child) { this.children.push(child); return child; }
  setAttribute(name, value) { this.attributes[name] = value; }
  addEventListener() {}
}

const epoch = value => Date.parse(value) / 1000;
const hourSlots = Object.fromEntries(Array.from({ length: 24 }, (_, hour) => [
  String(hour + 1), [`${hour}-${hour + 1}`, `${String(hour).padStart(2, '0')}:00`]
]));

async function render(source, scenario, selection, options = {}) {
  const elements = Object.fromEntries(['dayTabs', 'dayGrid', 'dayWeekday', 'dayLegendNowItem', 'dayTemporaryBadge']
    .map(id => [id, new Element()]));
  const dates = [scenario.yesterday, scenario.today, scenario.tomorrow].map(epoch);
  const states = ['no', 'yes', 'maybe'];
  const data = {
    preset: { time_zone: hourSlots, data: {} },
    fact: {
      today: dates[0],
      data: Object.fromEntries(dates.map((day, index) => [String(day), {
        'GPV1.1': Object.fromEntries(Object.keys(hourSlots).map(slot => [slot, states[index]]))
      }]))
    }
  };
  const now = Date.parse(scenario.now);
  class Clock extends Date {
    constructor(...args) { super(...(args.length ? args : [now])); }
    static now() { return now; }
  }
  const location = { search: '' };
  const window = { __SCHEDULE__: data, location };
  const context = vm.createContext({
    window, location, URLSearchParams, Date: Clock,
    document: {
      getElementById: id => elements[id] || null,
      querySelector: () => null,
      createElement: () => new Element()
    }
  });
  vm.runInContext(source, context);
  await window.Schedule.scheduleInit({ mode: 'day', dayEpoch: dates[selection], ...options });
  assert.equal(data.fact.today, dates[0], 'Rendering must preserve the supplier day marker');
  const slots = elements.dayGrid.children;
  assert.equal(slots.length, 24);
  assert.ok(slots.every(slot => slot.classList.contains('day-slot-state-' + states[selection])),
    'The explicitly requested dayEpoch must still select its own schedule');
  return { elements, slots, highlighted: slots.filter(slot => slot.classList.contains('is-now')) };
}

async function renderGroups(source, data, options = {}) {
  const matrix = new Element();
  const location = { search: '' };
  const window = { __SCHEDULE__: data, location };
  const context = vm.createContext({
    window, location, URLSearchParams,
    document: {
      title: 'Графік відключень',
      getElementById: id => id === 'matrix' ? matrix : null,
      querySelector: () => null,
      createElement: () => new Element()
    }
  });
  const original = JSON.stringify(data);
  vm.runInContext(source, context);
  await window.Schedule.scheduleInit({ mode: 'groups', groupsLayout: 'numeric', ...options });
  assert.equal(JSON.stringify(data), original, 'Regional rendering must preserve supplier facts');
  assert.equal(matrix.children.length, 2, 'The matrix must retain its screenshot-ready table structure');
  return { headers: matrix.children[0].children[0].children, rows: matrix.children[1].children };
}

function descendantsWithClass(element, className) {
  return element.children.flatMap(child => [
    ...(child.classList.contains(className) ? [child] : []),
    ...descendantsWithClass(child, className)
  ]);
}

function regionalSlot(cell) {
  const slots = descendantsWithClass(cell, 'day-slot');
  assert.equal(slots.length, 1, 'Each regional cell must contain one hourly tile');
  return slots[0];
}

// Explicit UTC instants avoid the machine time zone and cover 23/25-hour Kyiv days.
const scenarios = [
  { name: 'winter midnight', now: '2026-01-15T22:05:00Z', hour: 0,
    yesterday: '2026-01-14T22:00:00Z', today: '2026-01-15T22:00:00Z', tomorrow: '2026-01-16T22:00:00Z' },
  { name: 'summer midnight', now: '2026-07-15T21:05:00Z', hour: 0,
    yesterday: '2026-07-14T21:00:00Z', today: '2026-07-15T21:00:00Z', tomorrow: '2026-07-16T21:00:00Z' },
  { name: 'year rollover', now: '2025-12-31T22:05:00Z', hour: 0,
    yesterday: '2025-12-30T22:00:00Z', today: '2025-12-31T22:00:00Z', tomorrow: '2026-01-01T22:00:00Z' },
  { name: 'before spring clock change', now: '2026-03-29T00:30:00Z', hour: 2,
    yesterday: '2026-03-27T22:00:00Z', today: '2026-03-28T22:00:00Z', tomorrow: '2026-03-29T21:00:00Z' },
  { name: 'after spring clock change', now: '2026-03-29T01:30:00Z', hour: 4,
    yesterday: '2026-03-27T22:00:00Z', today: '2026-03-28T22:00:00Z', tomorrow: '2026-03-29T21:00:00Z' },
  { name: 'midnight after a 23-hour day', now: '2026-03-29T21:05:00Z', hour: 0,
    yesterday: '2026-03-28T22:00:00Z', today: '2026-03-29T21:00:00Z', tomorrow: '2026-03-30T21:00:00Z' },
  { name: 'first autumn repeated hour', now: '2026-10-25T00:30:00Z', hour: 3,
    yesterday: '2026-10-23T21:00:00Z', today: '2026-10-24T21:00:00Z', tomorrow: '2026-10-25T22:00:00Z' },
  { name: 'second autumn repeated hour', now: '2026-10-25T01:30:00Z', hour: 3,
    yesterday: '2026-10-23T21:00:00Z', today: '2026-10-24T21:00:00Z', tomorrow: '2026-10-25T22:00:00Z' },
  { name: 'midnight after a 25-hour day', now: '2026-10-25T22:05:00Z', hour: 0,
    yesterday: '2026-10-24T21:00:00Z', today: '2026-10-25T22:00:00Z', tomorrow: '2026-10-26T22:00:00Z' }
];

for (const { name, source } of templates) {
  test(`${name}: the original regional table remains the default`, async () => {
    const day = epoch('2026-11-08T22:00:00Z');
    const data = {
      preset: { time_zone: hourSlots, data: {} },
      fact: { today: day, data: { [day]: {
        'GPV1.1': Object.fromEntries(Object.keys(hourSlots).map(key => [key, 'yes'])),
        'GPV1.2': Object.fromEntries(Object.keys(hourSlots).map(key => [key, 'no']))
      } } }
    };
    for (const groupsLayout of [undefined, 'standard']) {
      const { headers, rows } = await renderGroups(source, data, { groupsLayout });
      assert.equal(headers.length, 25, 'The original table must keep its 24 time columns');
      assert.equal(rows.length, 2, 'The original table must keep groups as rows');
      assert.equal(rows[0].children[0].textContent, 'Група 1.1');
      assert.equal(rows[1].children[1].className, 'state-no');
      assert.equal(descendantsWithClass(rows[0], 'day-slot').length, 0);
    }
  });

  for (const scenario of scenarios) {
    test(`${name}: stale fact.today at ${scenario.name}`, async () => {
      for (const selection of [1, 2, 0]) {
        const rendered = await render(source, scenario, selection, { highlightCurrentTime: true });
        assert.equal(rendered.highlighted.length, selection === 1 ? 1 : 0,
          'Only the actual current Kyiv date may highlight a time slot');
        if (selection === 1)
          assert.equal(rendered.highlighted[0], rendered.slots[scenario.hour], 'The highlighted hour must use Kyiv time');
      }
    });
  }

  test(`${name}: current-time highlighting remains opt-in`, async () => {
    for (const options of [{}, { highlightCurrentTime: false }]) {
      const rendered = await render(source, scenarios[0], 1, options);
      assert.equal(rendered.highlighted.length, 0);
      assert.equal(rendered.elements.dayLegendNowItem.style.display, 'none');
      assert.equal(rendered.elements.dayTemporaryBadge.style.display, undefined);
    }
  });

  test(`${name}: regional columns keep all twelve groups and exact requested day`, async () => {
    const groups = Array.from({ length: 12 }, (_, index) => `GPV${Math.floor(index / 2) + 1}.${index % 2 + 1}`);
    const dates = ['2026-11-07T22:00:00Z', '2026-11-08T22:00:00Z', '2026-11-09T22:00:00Z'].map(epoch);
    const states = ['yes', 'no', 'maybe'];
    const data = {
      preset: {
        time_zone: hourSlots,
        sch_names: Object.fromEntries(groups.map(group => [group, `Черга ${group.slice(3)}`])),
        data: {}
      },
      fact: {
        today: dates[0],
        data: Object.fromEntries(dates.map((date, dayIndex) => [String(date), Object.fromEntries(
          [...groups].reverse().map(group => [group, Object.fromEntries(
            Object.keys(hourSlots).map((slot, hour) => [slot, states[(hour + groups.indexOf(group) + dayIndex) % states.length]])
          )])
        )]))
      }
    };

    for (const dayIndex of [2, 1]) {
      const { headers, rows } = await renderGroups(source, data, { dayEpoch: dates[dayIndex] });
      assert.deepEqual(headers.map(header => header.textContent), groups.map(group => group.slice(3)),
        'Group numbers must run left to right in numeric order, without a time header column');
      assert.equal(rows.length, 24, 'Hours must run top to bottom once each');
      rows.forEach((row, hour) => {
        assert.equal(row.children.length, groups.length, 'No group may be dropped or duplicated');
        row.children.forEach((cell, groupIndex) => {
          const slot = regionalSlot(cell);
          assert.equal(slot.textContent, `${String(hour).padStart(2, '0')}:00`, 'Each colored tile must show its own hour');
          assert.ok(slot.classList.contains('day-slot-state-' + states[(hour + groupIndex + dayIndex) % states.length]),
            'Each tile must use the selected day and its own group schedule');
        });
      });
    }
  });

  test(`${name}: regional half-hour data keeps all split states and readable hour labels`, async () => {
    const pairs = [
      ['yes', 'yes', 'yes'], ['no', 'no', 'no'], ['maybe', 'maybe', 'maybe'],
      ['no', 'yes', 'first'], ['yes', 'no', 'second'],
      ['maybe', 'yes', 'mfirst'], ['yes', 'maybe', 'msecond'],
      ['no', 'maybe', 'nmfirst'], ['maybe', 'no', 'nmsecond'],
      ['', '', 'unknown']
    ];
    const timeSlots = Object.fromEntries(Array.from({ length: 48 }, (_, index) => {
      const label = `${String(Math.floor(index / 2)).padStart(2, '0')}:${index % 2 ? '30' : '00'}`;
      return [String(index + 1), [label, label]];
    }));
    const dayEpoch = epoch('2026-11-08T22:00:00Z');
    const schedule = Object.fromEntries(Object.keys(timeSlots).map((slot, index) => [slot, pairs[Math.floor(index / 2) % pairs.length][index % 2]]));
    const data = {
      preset: { time_zone: timeSlots, data: {} },
      fact: { today: dayEpoch, data: { [String(dayEpoch)]: { 'GPV1.1': schedule } } }
    };
    const { headers, rows } = await renderGroups(source, data, { dayEpoch });
    assert.equal(headers.length, 1, 'Available groups must determine the column count');
    assert.equal(rows.length, 24, 'Forty-eight half-hours must display as twenty-four hourly tiles');
    rows.forEach((row, hour) => {
      assert.equal(row.children.length, 1);
      const slot = regionalSlot(row.children[0]);
      const state = pairs[hour % pairs.length][2];
      assert.ok(slot.classList.contains('day-slot-state-' + state), `Hour ${hour} must preserve ${state}`);
      assert.equal(slot.textContent, `${String(hour).padStart(2, '0')}:00`);
      const halves = descendantsWithClass(slot, 'day-slot-time-half');
      assert.equal(halves.length, ['first', 'second', 'mfirst', 'msecond', 'nmfirst', 'nmsecond'].includes(state) ? 2 : 0,
        'Split tiles must retain separately styled text on each half');
    });
  });

  test(`${name}: regional missing or unsupported data stays unknown`, async () => {
    const dayEpoch = epoch('2026-11-08T22:00:00Z');
    const data = {
      preset: { time_zone: hourSlots, data: {} },
      fact: { today: dayEpoch, data: { [String(dayEpoch)]: {
        'GPV10.1': { '1': 'yes', '2': 'unrecognized' },
        'GPV2.1': { '1': 'no' }
      } } }
    };
    const { headers, rows } = await renderGroups(source, data, { dayEpoch });
    assert.deepEqual(headers.map(header => header.textContent), ['2.1', '10.1'], 'Multi-digit group numbers must sort numerically');
    assert.equal(rows.length, 24);
    assert.ok(regionalSlot(rows[0].children[0]).classList.contains('day-slot-state-no'));
    assert.ok(regionalSlot(rows[0].children[1]).classList.contains('day-slot-state-yes'));
    for (const row of rows.slice(1)) {
      assert.ok(row.children.every(cell => regionalSlot(cell).classList.contains('day-slot-state-unknown')),
        'Missing or invalid states must never imply that power is available');
    }
  });
}
