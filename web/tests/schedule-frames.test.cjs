const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = ['../../rust/crates', '../../crates']
    .map(dir => path.join(__dirname, dir, 'dtek-render/src/schedule-frames.js')).find(fs.existsSync);
const { joinScheduleFrames } = vm.runInNewContext(fs.readFileSync(source, 'utf8') + '\n;({joinScheduleFrames})');

function cell(x, ...changes) {
    const classes = new Set(changes.map(change => 'schedule-change-' + change));
    return {
        classList: { contains: name => classes.has(name), add: name => classes.add(name) },
        style: { setProperty(key, value) { this[key] = value; } },
        getBoundingClientRect: () => ({ left: x, right: x + 40, width: 40, top: 0, bottom: 30, height: 30 }),
        querySelector: () => null
    };
}

function render(cells, { mode = '1', table = false, numeric = false } = {}) {
    const style = { getPropertyValue: () => mode, borderRightWidth: '1px', borderLeftWidth: '0px' };
    joinScheduleFrames({
        body: {}, head: { append() {} }, createElement: () => ({}),
        defaultView: { getComputedStyle: () => style },
        querySelectorAll(selector) {
            if (selector.startsWith('.schedule-grid')) return table ? [] : [{ children: cells }];
            if (!table) return [];
            const first = { tagName: numeric ? 'TD' : 'TH' };
            return [{ firstElementChild: first, cells: [first, ...cells] }];
        }
    });
    return cells.map(c => ['left', 'right'].filter(side => c.classList.contains('schedule-join-' + side)).join('+'));
}

test('a second half, full hour and first half form one frame, bridging the divider', () => {
    const cells = [cell(0, 'half', 'second-added'), cell(40, 'added'), cell(80, 'half', 'first-added')];
    assert.deepEqual(render(cells, { table: true }), ['right', 'left+right', 'left']);
    assert.equal(cells[0].style['--schedule-join-offset'], '-1px');
});

test('split changes join only the matching outer sides', () => {
    assert.deepEqual(render([cell(0, 'removed'), cell(40, 'half', 'first-removed', 'second-changed'),
        cell(80, 'changed'), cell(120, 'added')]), ['right', 'left+right', 'left', '']);
});

test('unchanged halves, empty hours and row breaks end a frame', () => {
    assert.deepEqual(render([cell(0, 'half', 'first-added'), cell(40, 'added'), cell(80),
        cell(120, 'added'), cell(0, 'added'), cell(40, 'half', 'second-added')]), ['', '', '', '', '', '']);
});

test('underlines and columns representing different groups stay independent', () => {
    const cells = [cell(0, 'added'), cell(40, 'added')];
    assert.deepEqual(render(cells, { mode: '0' }), ['', '']);
    assert.deepEqual(render(cells, { table: true, numeric: true }), ['', '']);
});
