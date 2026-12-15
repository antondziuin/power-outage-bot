// Used by both the trusted screenshot renderer and the parent of the sandboxed preview.
// Each half uses a separate pseudo-element. Only the halves facing across an hour
// boundary can share an edge, and only within the same physical row of one group.
function joinScheduleFrames(doc) {
    if (!doc?.body || doc.defaultView.getComputedStyle(doc.body)
        .getPropertyValue('--schedule-change-frame').trim() !== '1') return;

    const joins = [];
    const kinds = ['added', 'removed', 'changed'];
    function kind(cell, side) {
        const prefix = cell.classList.contains('schedule-change-half') ? side + '-' : '';
        return kinds.find(k => cell.classList.contains('schedule-change-' + prefix + k));
    }

    function checkRow(cells) {
        for (let i = 1; i < cells.length; i++) {
            const left = cells[i - 1], right = cells[i];
            const change = kind(left, 'second');
            if (!change || change !== kind(right, 'first')) continue;
            const a = left.getBoundingClientRect(), b = right.getBoundingClientRect();
            if (!a.height || !a.width || !b.width || a.top !== b.top || a.bottom !== b.bottom || b.left < a.right) continue;
            // Absolute pseudo-elements start inside the cell border. Bridge the vertical
            // divider as well as any grid spacing, without changing the hour labels.
            const gap = b.left - a.right + parseFloat(doc.defaultView.getComputedStyle(left).borderRightWidth)
                + parseFloat(doc.defaultView.getComputedStyle(right).borderLeftWidth);
            joins.push({ left, right, gap });
        }
    }
    for (const grid of doc.querySelectorAll('.schedule-grid, .day-grid, .schedule-mosaic, .daypart-grid, .timeline-track, .hour-track')) {
        checkRow(grid.children);
    }
    for (const row of doc.querySelectorAll('.schedule-table > tbody > tr, #matrix > tbody > tr')) {
        // Numeric tables run vertically. Their adjacent columns are different groups.
        if (row.firstElementChild?.tagName !== 'TH') continue;
        checkRow(Array.from(row.cells).slice(1).map(td => td.querySelector(':scope > .schedule-slot') || td));
    }
    if (!joins.length) return;
    const css = doc.createElement('style');
    css.textContent = [
        '.schedule-join-left::before{border-left-width:0;border-top-left-radius:0;border-bottom-left-radius:0}',
        '.schedule-join-right:not(.schedule-change-half)::before,.schedule-join-right.schedule-change-half::after',
        '{border-right-width:0;border-top-right-radius:0;border-bottom-right-radius:0;right:var(--schedule-join-offset)}'
    ].join('');
    doc.head.append(css);
    for (const { left, right, gap } of joins) {
        left.classList.add('schedule-join-right');
        left.style.setProperty('--schedule-join-offset', -gap + 'px');
        right.classList.add('schedule-join-left');
    }
}
