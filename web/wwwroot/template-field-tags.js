(function (global) {
    'use strict';
    const TOKENS = Object.freeze([
        ['{{date}}', 'Дата'], ['{{weekday}}', 'День тижня'], ['{{region}}', 'Область'],
        ['{{group}}', 'Група'], ['{{address}}', 'Адреса'], ['{{updatedAt}}', 'Час оновлення']
    ]);
    function create(options) {
        const document = options.document || global.document, root = document.getElementById(options.rootId);
        if (!root) return null;
        const fields = (options.fields || []).map(id => document.getElementById(id)).filter(Boolean);
        if (!fields.length) return null;
        root.innerHTML = '<details class="template-field-tags"><summary>Теги для заголовка й підпису</summary>'
            + '<p class="template-tags-target"></p><div class="template-tags-list">'
            + TOKENS.map(([token, meaning]) => '<button type="button" data-template-token="' + token + '"><code>' + token + '</code><span>' + meaning + '</span></button>').join('')
            + '</div><p class="template-tags-status" role="status" aria-live="polite"></p></details>';
        const buttons = Array.from(root.querySelectorAll('button[data-template-token]'));
        const targetLabel = root.querySelector('.template-tags-target'), status = root.querySelector('.template-tags-status');
        const selections = new Map(), listeners = [];
        let target = fields[0];
        const available = field => !field.disabled && !field.readOnly;
        function capture(field) {
            target = field;
            const value = field.value || '';
            selections.set(field, { value, start: field.selectionStart ?? value.length, end: field.selectionEnd ?? value.length });
            refresh();
        }
        function refresh() {
            if (!available(target)) target = fields.find(available) || target;
            const index = fields.indexOf(target);
            targetLabel.textContent = 'Вставити в: ' + (index === 0 ? 'заголовок' : 'підпис');
            for (const button of buttons) button.disabled = !available(target);
        }
        function on(node, event, callback) {
            node.addEventListener(event, callback);
            listeners.push(() => node.removeEventListener(event, callback));
        }
        for (const field of fields) {
            for (const event of ['focus', 'select', 'keyup', 'click', 'input', 'blur']) on(field, event, () => capture(field));
        }
        for (const button of buttons) on(button, 'click', () => {
            refresh();
            if (!available(target)) return;
            const token = button.getAttribute('data-template-token'), value = target.value || '', selection = selections.get(target);
            const start = selection?.value === value ? Math.min(selection.start, value.length) : value.length;
            const end = selection?.value === value ? Math.min(Math.max(start, selection.end), value.length) : start;
            if (target.maxLength >= 0 && value.length - (end - start) + token.length > target.maxLength) {
                status.textContent = 'Для цього тега бракує місця. Скоротіть текст або виділіть частину для заміни.';
                return;
            }
            status.textContent = '';
            try { target.focus({ preventScroll: true }); } catch { target.focus(); }
            target.setRangeText(token, start, end, 'end');
            const EventType = document.defaultView?.Event || global.Event;
            target.dispatchEvent(new EventType('input', { bubbles: true }));
            capture(target);
        });
        refresh();
        return { refresh, destroy() { for (const remove of listeners) remove(); root.replaceChildren(); } };
    }
    const captions = new Map(TOKENS);
    global.TemplateFieldTags = Object.freeze({ create, caption: token => captions.get(token) });
})(window);
