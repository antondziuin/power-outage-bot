(function (global) {
    'use strict';
    const MAX_IMAGE_TEMPLATE_BYTES = 256 * 1024;
    const IMAGE_TEMPLATE_CONCEPT_IDS = ['clean', 'timeline', 'agenda', 'radial', 'mosaic'];
    // Mirrors Shared/ScheduleStateIcons.cs: the bot emits the identical, CSS-hidden icon in every slot.
    const CROSSED_BOLT_PATH = 'M18.75 17.87L2.13 1.25L1.25 2.13L5.25 6.14L4.38 9.86C4.35 9.95 4.35 10.05 4.37 10.14C4.4 10.23 4.44 10.32 4.5 10.39C4.56 10.47 4.64 10.53 4.72 10.57C4.81 10.61 4.9 10.63 5 10.63H8.02L6.88 18.03C6.85 18.17 6.88 18.31 6.95 18.43C7.02 18.55 7.12 18.65 7.25 18.7C7.33 18.73 7.41 18.75 7.5 18.75C7.6 18.75 7.69 18.73 7.78 18.69C7.86 18.64 7.94 18.58 7.99 18.51L12.17 13.05L17.87 18.75L18.75 17.87ZM14.08 10.54L16.12 7.88C16.18 7.79 16.23 7.69 16.24 7.58C16.25 7.47 16.23 7.36 16.19 7.26C16.14 7.15 16.06 7.05 15.96 6.98C15.86 6.91 15.75 6.88 15.63 6.87H12.66L13.75 2.01C13.77 1.92 13.77 1.82 13.75 1.73C13.73 1.64 13.68 1.55 13.63 1.48C13.56 1.41 13.49 1.35 13.4 1.31C13.32 1.27 13.22 1.25 13.13 1.25H6.88C6.73 1.25 6.59 1.29 6.48 1.38C6.36 1.47 6.28 1.59 6.25 1.73L6.06 2.54L14.08 10.54Z';
    const BOLT_PATH = 'M11.9 8.5L4.43 1.18L3.75 4.47L3.02 7.87C3 7.95 3 8.04 3.02 8.13C3.04 8.21 3.08 8.29 3.14 8.36C3.2 8.43 3.27 8.48 3.35 8.52C3.43 8.55 3.52 8.57 3.6 8.57H6.36L5.45 15.34C5.44 15.47 5.46 15.59 5.53 15.7C5.59 15.81 5.69 15.9 5.81 15.95C5.88 15.98 5.96 16 6.04 16C6.12 16 6.21 15.98 6.29 15.94C6.37 15.9 6.43 15.84 6.48 15.77L10.2 10.79L11.9 8.5ZM11.9 8.5L13.72 6.06C13.78 5.98 13.81 5.88 13.82 5.78C13.83 5.68 13.81 5.58 13.77 5.49C13.72 5.39 13.65 5.3 13.56 5.24C13.47 5.18 13.36 5.14 13.25 5.14H10.53L11.44 0.7C11.46 0.61 11.46 0.53 11.44 0.44C11.42 0.36 11.38 0.28 11.32 0.21C11.26 0.14 11.19 0.09 11.11 0.05C11.03 0.02 10.95 0 10.86 0H5.14C5.01 0 4.89 0.04 4.78 0.12C4.68 0.2 4.61 0.31 4.58 0.44L4.43 1.18L11.9 8.5Z';
    const SPLIT_ICON_TONES = { first: ['no', 'yes'], second: ['yes', 'no'], mfirst: ['maybe', 'yes'], msecond: ['yes', 'maybe'],
        nmfirst: ['no', 'maybe'], nmsecond: ['maybe', 'no'] };

    const ICON_MARKER_STATES = ['yes', 'no', 'maybe'];

    function wholeIcon(role, state) {
        const [viewBox, path] = state === 'yes' ? ['0 0 16 16', BOLT_PATH] : ['0 0 20 20', CROSSED_BOLT_PATH];
        return '<svg class="' + role + ' schedule-icon-' + state + '" viewBox="' + viewBox
            + '" aria-hidden="true"><path fill="currentColor" d="' + path + '"/></svg>';
    }

    // Mirrors ScheduleStateIcons.Legend/ReplaceMarkers: <i data-schedule-icon="no"></i> becomes the built-in icon.
    function replaceIconMarkers(html) {
        // Preview only: the canvas editor tags every element with data-template-node, so other attributes are
        // tolerated here; normalizeImageTemplate and the bot accept the bare marker only. The state is case-sensitive.
        return html.replace(/<i(\s[^<>]*)><\/i>/gi, (marker, attributes) => {
            const state = /\sdata-schedule-icon\s*=\s*(["']?)([a-z]+)\1(?=\s|\/?$)/i.exec(attributes)?.[2];
            return ICON_MARKER_STATES.includes(state) ? wholeIcon('schedule-legend-icon', state) : marker;
        });
    }

    // Keep the example caption and exported templates in sync with the native
    // preview catalog. Demo outages must not be presented as today's schedule.
    const sampleDay = Object.freeze({
        date: '9 листопада 2026', shortDate: '09.11.2026', weekday: 'Понеділок', time: '13:21'
    });

    // Mirrors CustomScheduleHtmlRenderer.BuildWeekdays; the sample date (9 November 2026) is a Monday.
    function replaceWeekdayMarkers(html) {
        const strip = '<div class="schedule-weekdays">' + ['Пн', 'Вт', 'Ср', 'Чт', 'Пт', 'Сб', 'Нд'].map((label, index) =>
            '<span class="schedule-weekday' + (index === 0 ? ' is-active' : '') + '">' + label + '</span>').join('') + '</div>';
        // Preview only, like replaceIconMarkers: the canvas editor's data-template-node is tolerated.
        return html.replace(/<div(\s[^<>]*)><\/div>/gi, (marker, attributes) =>
            /\sdata-schedule-weekdays(?:\s*=\s*(?:""|''))?(?=\s|$)/i.test(attributes) ? strip : marker);
    }

    // Mirrors CustomScheduleHtmlRenderer.StandardCornerHeader.
    const STANDARD_CORNER_HEADER = '<th class="schedule-corner"><span class="schedule-corner-labels">'
        + '<span class="schedule-corner-group">Група</span><span class="schedule-corner-separator"> / </span>'
        + '<span class="schedule-corner-time">час</span></span></th>';

    function stateIcon(state) {
        if (ICON_MARKER_STATES.includes(state)) return wholeIcon('schedule-icon', state);
        const tones = SPLIT_ICON_TONES[state];
        if (!tones) return '';
        return '<svg class="schedule-icon schedule-icon-split schedule-icon-' + state + '" viewBox="0 0 20 20" aria-hidden="true">'
            + '<svg class="schedule-icon-tone-' + tones[0] + '" width="10" height="20" viewBox="0 0 10 20">'
            + '<path fill="currentColor" d="' + CROSSED_BOLT_PATH + '"/></svg>'
            + '<svg class="schedule-icon-tone-' + tones[1] + '" x="10" width="10" height="20" viewBox="10 0 10 20">'
            + '<path fill="currentColor" d="' + CROSSED_BOLT_PATH + '"/></svg></svg>';
    }

    // Mirrors Shared/ScheduleHtmlTemplateValidator.cs (a C# test compares the two lists), so a style
    // the bot would refuse is reported while editing and not only on saving.
    const CSS_PROPERTIES = new Set(('background background-color color font-family font-size font-weight font-style line-height letter-spacing '
        + 'width min-width max-width height min-height max-height margin margin-top margin-right margin-bottom margin-left '
        + 'padding padding-top padding-right padding-bottom padding-left border border-color border-width border-style '
        + 'border-top border-right border-bottom border-left border-top-color border-right-color border-bottom-color border-left-color '
        + 'border-radius border-top-left-radius border-top-right-radius border-bottom-left-radius border-bottom-right-radius '
        + 'border-spacing border-collapse display grid-template-columns grid-template-rows grid-auto-flow '
        + 'gap row-gap column-gap text-align vertical-align text-transform text-decoration white-space '
        + 'box-sizing box-shadow opacity overflow overflow-x overflow-y flex flex-direction flex-wrap '
        + 'align-items align-content justify-content justify-items align-self justify-self order '
        + 'table-layout word-break overflow-wrap font-variant-numeric writing-mode text-orientation background-image '
        + 'grid-column grid-row outline outline-color outline-style outline-width outline-offset list-style list-style-type').split(' '));
    const CSS_FUNCTIONS = new Set(['repeat', 'minmax', 'calc', 'min', 'max', 'clamp', 'rgb', 'rgba', 'hsl', 'hsla', 'linear-gradient', 'repeating-linear-gradient', 'var']);

    function validateDeclarations(declarations) {
        if (declarations.length > 32768 || /[@\\{}<>]/.test(declarations) || declarations.includes('/*')) throw new Error('Недозволена конструкція CSS.');
        for (const declaration of declarations.split(';')) {
            if (!declaration.trim()) continue;
            const colon = declaration.indexOf(':');
            if (colon <= 0) throw new Error('CSS-властивість має містити назву та значення.');
            const name = declaration.slice(0, colon).trim().toLowerCase(), value = declaration.slice(colon + 1).trim();
            if (!CSS_PROPERTIES.has(name) && !/^--[a-z][a-z0-9-]{0,60}$/.test(name)) throw new Error('Недозволена CSS-властивість: ' + name + '.');
            if (!value || value.length > 512 || !/^[a-zA-Z0-9#.,%() _+*/'"!-]+$/.test(value)) throw new Error('Недозволене значення CSS-властивості: ' + name + '.');
            for (const call of value.matchAll(/([a-zA-Z-]+)\s*\(/g))
                if (!CSS_FUNCTIONS.has(call[1].toLowerCase())) throw new Error('Недозволена CSS-функція: ' + call[1] + '.');
            for (const number of value.matchAll(/(?<![a-zA-Z0-9_#])[-+]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][-+]?[0-9]+)?/g))
                if (!(Math.abs(Number(number[0])) <= 4096)) throw new Error('Числові значення CSS не можуть перевищувати 4096.');
        }
    }

    function validateStyleSheet(css) {
        if (css.length > 32768 || /[@\\]/.test(css) || css.includes('/*'))
            throw new Error('CSS не може містити @-правила, escape-послідовності або коментарі; максимум 32 КіБ.');
        const rules = css.split('}');
        if (rules.length > 257) throw new Error('CSS може містити максимум 256 правил.');
        rules.forEach((raw, index) => {
            const rule = raw.trim();
            if (!rule) return;
            if (index === rules.length - 1) throw new Error('Незакрите CSS-правило.');
            const opening = rule.indexOf('{');
            if (opening < 1 || rule.indexOf('{', opening + 1) >= 0) throw new Error('Некоректне CSS-правило.');
            const selector = rule.slice(0, opening).trim();
            if (selector.length > 512 || !/^[a-zA-Z0-9_.# ,>+*:-]+$/.test(selector)) throw new Error('У CSS дозволені прості селектори тегів, класів та id.');
            validateDeclarations(rule.slice(opening + 1));
        });
    }

    // `visible` is the document without its style blocks.
    function validateStyles(html, visible) {
        for (const sheet of html.matchAll(/<style\b[^>]*>([\s\S]*?)<\/style>/gi)) validateStyleSheet(sheet[1]);
        const decode = value => value.replace(/&(quot|#34|#x22|#39|#x27|apos|amp);/gi, (_, name) => ({ quot: '"', '#34': '"', '#x22': '"', '#39': "'", '#x27': "'", apos: "'", amp: '&' })[name.toLowerCase()]);
        for (const attribute of visible.matchAll(/\sstyle\s*=\s*(?:"([^"]*)"|'([^']*)')/gi))
            validateDeclarations(decode(attribute[1] ?? attribute[2]));
    }

    // The "markup" layout. Mirrors ScheduleHtmlTemplateValidator's vocabulary and ScheduleMarkupRenderer (C#):
    // the author's <div data-schedule-markup> is repeated over the day's data and filled in place of {{schedule}}.
    const MARKUP_FIELDS = {
        group: ['index', 'position', 'key', 'label', 'name', 'off', 'maybe', 'outages', 'added', 'removed'],
        hour: ['index', 'position', 'number', 'start', 'end', 'range', 'state', 'first', 'second', 'name', 'change'],
        half: ['index', 'position', 'start', 'end', 'range', 'state', 'name', 'change', 'was'],
        segment: ['index', 'position', 'from', 'span', 'minutes', 'start', 'end', 'range', 'state', 'name', 'label', 'size',
            'title', 'hours', 'duration', 'change', 'was'],
        run: ['index', 'position', 'from', 'span', 'minutes', 'start', 'end', 'range', 'state', 'name', 'label', 'size',
            'title', 'hours', 'duration', 'change', 'was']
    };
    const PAGE_FIELDS = ['schedule', 'date', 'weekday', 'region', 'group', 'address', 'updatedAt'];
    const MARKUP_DIRECTIVES = ['data-each', 'data-if', 'data-if-not', 'data-split'];
    const MARKUP_TESTS = new Set(['yes', 'no', 'maybe', 'unknown', 'outage', 'split', 'hour-end', 'labelled', 'first', 'last',
        'single', 'has-outage', 'added', 'removed', 'changed', 'change']);
    const MARKUP_NUMBER_FIELDS = new Set(['index', 'position', 'from', 'span', 'minutes']);
    const MARKUP_TOKEN_FIELDS = new Set([...MARKUP_NUMBER_FIELDS, 'number', 'state', 'first', 'second', 'size', 'change', 'was']);
    const MARKUP_VOID = new Set(['br', 'hr', 'col', 'meta']);
    const STATE_NAMES = { yes: 'Є світло', no: 'Немає світла', maybe: 'Можливе відключення', unknown: 'Немає даних' };
    const MARKUP_SPAN = /^[\t\n\v\f\r ]*[+-]?\d+[\t\n\v\f\r ]*$/;
    const parseMarkupSpan = value => MARKUP_SPAN.test(value) && Number(value) >= -2147483648 && Number(value) <= 2147483647
        ? Number(value) : null;
    const markupWords = value => value.split(' ').filter(Boolean);

    function checkMarkupSize(output) {
        if (output.length > 4 * 1024 * 1024) throw new Error('Розмітка графіка розгортається у надто великий HTML. Спростіть цикли шаблону.');
    }

    function layoutOf(html) {
        return /<body\b[^>]*\sdata-schedule-layout\s*=\s*(?:["']([a-z]+)["']|([a-z]+)(?=\s|>))/i.exec(html)?.slice(1).find(Boolean)?.toLowerCase() || 'numeric';
    }

    // Locate the source range for removal without rewriting the author's surrounding HTML. In the browser,
    // use its parsed tree for the content, including implied elements and decoded attribute values.
    function parseMarkup(html, document) {
        if (!/\sdata-schedule-markup(?=\s|=|>)/i.test(html)) return null;
        const pattern = /<!--[\s\S]*?-->|<![^>]*>|<\/([a-zA-Z][a-zA-Z0-9-]*)\s*>|<([a-zA-Z][a-zA-Z0-9-]*)((?:\s+[^\s"'>\/=]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'=<>`]+))?)*)\s*\/?>|[^<]+|</g;
        const root = { name: '#root', attributes: [], children: [] };
        let stack = [root], definition = null, start = -1, end = -1, match;
        while ((match = pattern.exec(html))) {
            const token = match[0];
            if (token.startsWith('<!')) continue;
            if (match[1]) {
                const name = match[1].toLowerCase(), index = stack.findLastIndex(node => node.name === name);
                if (index > 0) {
                    const closed = stack[index];
                    stack = stack.slice(0, index);
                    if (closed === definition) { end = pattern.lastIndex; break; }
                }
                continue;
            }
            if (match[2]) {
                const name = match[2].toLowerCase(), attributes = [];
                for (const attribute of match[3].matchAll(/([^\s"'>\/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g))
                    attributes.push([attribute[1].toLowerCase(), attribute[2] ?? attribute[3] ?? attribute[4] ?? '']);
                const node = { name, attributes, children: [] };
                stack.at(-1).children.push(node);
                if (name === 'style' || name === 'title') {
                    // Raw text: skip to its closing tag, which the next token pops.
                    const close = html.toLowerCase().indexOf('</' + name, pattern.lastIndex);
                    pattern.lastIndex = close < 0 ? html.length : close;
                    stack.push(node);
                    continue;
                }
                if (!definition && attributes.some(([key]) => key === 'data-schedule-markup')) { definition = node; start = match.index; }
                if (!MARKUP_VOID.has(name) && !token.endsWith('/>')) stack.push(node);
                continue;
            }
            stack.at(-1).children.push({ text: token });
        }
        if (!definition) return null;
        if (end < 0) throw new Error('Закрийте блок <div data-schedule-markup> тегом </div>.');
        if (typeof DOMParser !== 'undefined') {
            document ??= new DOMParser().parseFromString(html, 'text/html');
            const blocks = document.querySelectorAll('[data-schedule-markup]');
            if (blocks.length !== 1) throw new Error('Макет markup потребує рівно одного блоку <div data-schedule-markup>.');
            function fromDom(node, depth) {
                if (depth > 32) throw new Error('HTML-шаблон надто складний: максимум 32 рівні вкладеності.');
                if (node.nodeType === 3) return { text: encodeLiteral(node.textContent) };
                return { name: node.localName, decoded: true, attributes: [...node.attributes].map(item => [item.name, item.value]),
                    children: [...node.childNodes].filter(child => child.nodeType === 1 || child.nodeType === 3)
                        .map(child => fromDom(child, depth + 1)) };
            }
            definition = fromDom(blocks[0], 0);
        }
        return { definition, start, end };
    }

    function markupAttribute(node, name) {
        return node.attributes.find(([key]) => key === name)?.[1];
    }

    function validateMarkup(definition) {
        if (definition.name !== 'div' || markupAttribute(definition, 'data-schedule-markup') !== ''
            || MARKUP_DIRECTIVES.some(name => markupAttribute(definition, name) !== undefined))
            throw new Error('Використайте <div data-schedule-markup> без директив циклу чи умов на самому блоці.');
        function checkFields(value, loops, attribute) {
            const sampled = value.replace(/\{\{([^{}]*)\}\}/g, (match, name) => {
                if (name === 'schedule') throw new Error('Поле {{schedule}} не може стояти всередині <div data-schedule-markup>.');
                if (!attribute && PAGE_FIELDS.includes(name)) return '';
                const [loop, field, extra] = name.split('.');
                if (extra !== undefined || !Object.hasOwn(MARKUP_FIELDS, loop) || !MARKUP_FIELDS[loop].includes(field))
                    throw new Error('Невідома позначка шаблону: ' + match + '.');
                if (!loops.includes(loop)) throw new Error('Поле ' + match + ' має бути всередині data-each="' + loop + '".');
                if (!attribute || attribute === 'title') return 'x';
                if (attribute === 'class' && MARKUP_TOKEN_FIELDS.has(field)) return 'x';
                if (['style', 'colspan', 'rowspan'].includes(attribute) && MARKUP_NUMBER_FIELDS.has(field)) return '1';
                throw new Error('Поле ' + match + ' недоступне в атрибуті ' + attribute + '.');
            });
            if (sampled.includes('{{') || sampled.includes('}}')) throw new Error('Незавершена позначка шаблону. Перевірте дужки {{ }}.');
            return sampled;
        }
        function validateNode(node, loops, depth) {
            if (depth > 32) throw new Error('HTML-шаблон надто складний: максимум 32 рівні вкладеності.');
            if (node.text !== undefined) { checkFields(node.text, loops); return; }
            if (node.name === 'style') throw new Error('Тег style має бути в head.');
            if (markupAttribute(node, 'data-schedule-markup') !== undefined && node !== definition)
                throw new Error('Блок data-schedule-markup не може містити інший такий блок.');
            const each = markupAttribute(node, 'data-each');
            if (each !== undefined) {
                if (!Object.hasOwn(MARKUP_FIELDS, each)) throw new Error('data-each приймає group, hour, half, segment або run.');
                if (loops.length && (each === 'group' || loops.at(-1) !== 'group'))
                    throw new Error('Дозволено вкладати hour, half, segment або run лише в group.');
                if ((each === 'segment' || each === 'run') && !loops.includes('group'))
                    throw new Error('Цикли segment і run мають бути всередині data-each="group".');
                loops = [...loops, each];
            }
            for (const [name, value] of node.attributes) {
                if (name === 'data-split') {
                    const states = markupWords(value);
                    if (each !== 'segment' || !states.length || states.some(state => !Object.hasOwn(STATE_NAMES, state)))
                        throw new Error('data-split ставиться поруч із data-each="segment" і перелічує дозволені стани.');
                } else if (name === 'data-if' || name === 'data-if-not') {
                    const conditions = markupWords(value);
                    if (!conditions.length || conditions.some(condition => !MARKUP_TESTS.has(condition)))
                        throw new Error('Невідома або порожня умова в ' + name + '.');
                } else if (!MARKUP_DIRECTIVES.includes(name)) {
                    const sampled = checkFields(value, loops, name);
                    if (name === 'style') validateDeclarations(sampled);
                    if (name === 'colspan' || name === 'rowspan') {
                        const span = parseMarkupSpan(sampled);
                        if (span === null || span < 1 || span > 48) throw new Error('rowspan і colspan мають бути від 1 до 48.');
                    }
                }
            }
            for (const child of node.children) validateNode(child, loops, depth + 1);
        }
        validateNode(definition, [], 0);
    }

    const halfTime = half => String(Math.floor(half / 2)).padStart(2, '0') + (half % 2 ? ':30' : ':00');
    const shortHalfTime = half => half % 2 ? halfTime(half) : String(half / 2).padStart(2, '0');
    // Mirrors CustomScheduleHtmlRenderer.IntervalLabel.
    function intervalLabel(start, end) {
        const full = halfTime(start) + '–' + halfTime(end), brief = shortHalfTime(start) + '–' + shortHalfTime(end), span = end - start;
        return span >= 6 ? [full, ''] : span >= 4 ? [full, 'is-small'] : span === 3 ? [brief, 'is-small']
            : span === 2 && start % 2 === 0 ? [brief, 'is-tiny'] : ['', ''];
    }
    // Mirrors CustomScheduleHtmlRenderer.Merge: the hour code of two half-hour states.
    function mergeHalves(first, second) {
        const codes = { 'no yes': 'first', 'yes no': 'second', 'maybe yes': 'mfirst', 'yes maybe': 'msecond', 'no maybe': 'nmfirst', 'maybe no': 'nmsecond' };
        return first === second ? first : codes[first + ' ' + second] || 'unknown';
    }
    function markupChange(now, was) {
        if (was == null || now === 'unknown' || was === 'unknown' || now === was) return '';
        const outage = now === 'no' || now === 'maybe', wasOutage = was === 'no' || was === 'maybe';
        return outage === wasOutage ? 'changed' : outage ? 'added' : 'removed';
    }
    // Mirrors BuiltInScheduleHtmlRenderer.CellChangeClasses for an hour cell: whole when both halves changed alike,
    // otherwise each changed half alone. Returns the classes with a leading space, or ''.
    function hourChangeClasses(changes, hour) {
        if (!changes) return '';
        const first = changes[hour * 2] || '', second = changes[hour * 2 + 1] || '';
        if (first === second) return first ? ' schedule-change-' + first : '';
        return ' schedule-change-half' + (first ? ' schedule-change-first-' + first : '') + (second ? ' schedule-change-second-' + second : '');
    }
    // Mirrors BuiltInScheduleHtmlRenderer.ChangeLegendHtml.
    function rangeLabels(slots, diff) {
        const clock = half => String(Math.floor(half / 2)).padStart(2, '0') + (half % 2 ? ':30' : ':00');
        const names = diff ? { added: ['delta-time delta-added', '+ '], removed: ['delta-time delta-removed', '− '],
            changed: ['delta-time delta-changed', '↔ '] } : { no: ['off', ''], maybe: ['maybe', 'Можливо '], unknown: ['unknown', 'Немає даних '] };
        let html = '';
        for (let start = 0, end; start < 48; start = end) {
            const kind = slots[start];
            end = start + 1;
            while (end < 48 && slots[end] === kind) end++;
            if (!Object.hasOwn(names, kind)) continue;
            const [className, prefix] = names[kind];
            html += '<span class="' + className + '">' + prefix + clock(start) + '–' + clock(end) + '</span>';
        }
        return html;
    }
    function changeLegend(kinds) {
        const shown = [['added', '+ Нове відключення'], ['removed', '− Скасоване відключення'], ['changed', '↔ Змінено тип відключення']]
            .filter(([kind]) => kinds.has(kind));
        return shown.length ? '<div class="schedule-change-legend"><span class="schedule-change-title">Зміни в графіку:</span>'
            + shown.map(([kind, label]) => '<span class="schedule-change-key"><span class="schedule-change-swatch schedule-change-' + kind
                + '"></span>' + label + '</span>').join('') + '</div>' : '';
    }
    const markupHours = halves => Math.floor(halves / 2) + (halves % 2 ? ',5' : '');
    const markupDuration = minutes => minutes < 60 ? minutes + ' хв' : Math.floor(minutes / 60) + ' год' + (minutes % 60 ? ' ' + minutes % 60 + ' хв' : '');
    const encodeLiteral = value => value.replace(/[&<>"']/g, character =>
        ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]);
    const encodeData = value => String(value).replace(/[&<>"'{}]/g, character =>
        ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;', '{': '&#123;', '}': '&#125;' })[character]);

    // groups: [{ key, name, halves: 48 states, previous: 48 states or null }]; single: an address image.
    function expandMarkup(definition, groups, single) {
        const outageState = state => state === 'no' || state === 'maybe';
        const changesOf = group => group.changes || (group.changes = group.halves.map((state, half) => markupChange(state, group.previous?.[half])));
        const groupItem = (group, index, count) => {
            const changes = changesOf(group);
            let outages = 0;
            group.halves.forEach((state, half) => { if (outageState(state) && group.halves[half - 1] !== state) outages++; });
            return { loop: 'group', index, count, group, outage: group.halves.some(outageState), fields: {
                index, position: index + 1, key: group.key, label: group.key.replace(/^GPV/, ''), name: group.name,
                off: markupHours(group.halves.filter(state => state === 'no').length),
                maybe: markupHours(group.halves.filter(state => state === 'maybe').length), outages,
                added: markupHours(changes.filter(change => change === 'added').length),
                removed: markupHours(changes.filter(change => change === 'removed').length) } };
        };
        const hourItem = (hour, group) => {
            const first = group?.halves[hour * 2] ?? '', second = group?.halves[hour * 2 + 1] ?? '';
            const changes = group ? [changesOf(group)[hour * 2], changesOf(group)[hour * 2 + 1]].filter(Boolean) : [];
            const distinct = [...new Set(changes)];
            const change = distinct.length === 0 ? '' : distinct.length === 1 ? distinct[0] : 'changed';
            const state = group ? mergeHalves(first, second) : '';
            return { loop: 'hour', index: hour, count: 24, state, change, split: first !== second, hourEnd: true,
                outage: outageState(first) || outageState(second), fields: {
                    index: hour, position: hour + 1, number: String(hour).padStart(2, '0'), start: halfTime(hour * 2), end: halfTime(hour * 2 + 2),
                    range: String(hour).padStart(2, '0') + '-' + String(hour + 1).padStart(2, '0'), state, first, second,
                    name: group ? first === second ? STATE_NAMES[first] : 'Зміна о ' + halfTime(hour * 2 + 1) : '', change } };
        };
        const halfItem = (half, group) => {
            const state = group?.halves[half] ?? '', change = group ? changesOf(group)[half] : '';
            return { loop: 'half', index: half, count: 48, state, change, outage: outageState(state), hourEnd: half % 2 === 1, fields: {
                index: half, position: half + 1, start: halfTime(half), end: halfTime(half + 1), range: halfTime(half) + '–' + halfTime(half + 1),
                state, name: group ? STATE_NAMES[state] : '', change, was: group?.previous?.[half] ?? '' } };
        };
        // Mirrors SegmentItems: segments split on changes, runs keep one state whole.
        const segmentItems = (loop, group, split) => {
            const changes = changesOf(group), segments = [], byChange = loop === 'segment';
            for (let start = 0; start < 48;) {
                let end = start + 1;
                if (!split.has(group.halves[start]))
                    while (end < 48 && group.halves[end] === group.halves[start] && (!byChange || changes[end] === changes[start])) end++;
                segments.push([start, end]);
                start = end;
            }
            return segments.map(([start, end], index) => {
                const state = group.halves[start], [label, size] = intervalLabel(start, end), span = end - start;
                const range = halfTime(start) + '–' + halfTime(end);
                const distinct = [...new Set(changes.slice(start, end))], change = distinct.length === 1 ? distinct[0] : 'changed';
                return { loop, index, count: segments.length, state, change, outage: outageState(state),
                    hourEnd: end % 2 === 0, labelled: label !== '', fields: {
                        index, position: index + 1, from: start + 1, span, minutes: span * 30, start: halfTime(start), end: halfTime(end),
                        range, state, name: STATE_NAMES[state], label, size, title: STATE_NAMES[state] + ' ' + range,
                        hours: markupHours(span), duration: markupDuration(span * 30), change, was: group.previous?.[start] ?? '' } };
            });
        };
        const items = (loop, node, scope) => {
            const group = scope.findLast(item => item.loop === 'group')?.group;
            if (loop === 'group') return groups.map((value, index) => groupItem(value, index, groups.length));
            if (loop === 'hour') return Array.from({ length: 24 }, (_, hour) => hourItem(hour, group));
            if (loop === 'half') return Array.from({ length: 48 }, (_, half) => halfItem(half, group));
            if (loop === 'segment' && group) return segmentItems('segment', group, new Set(markupWords(markupAttribute(node, 'data-split') || '')));
            if (loop === 'run' && group) return segmentItems('run', group, new Set());
            return [];
        };
        const test = (name, scope) => {
            const item = scope.findLast(value => value.loop !== 'group'), innermost = scope.at(-1);
            switch (name) {
                case 'yes': case 'no': case 'maybe': case 'unknown': return item?.state === name;
                case 'outage': return item?.outage === true;
                case 'split': return item?.split === true;
                case 'hour-end': return item?.hourEnd === true;
                case 'labelled': return item?.labelled === true;
                case 'first': return innermost?.index === 0;
                case 'last': return !!innermost && innermost.index === innermost.count - 1;
                case 'single': return single;
                case 'has-outage': return scope.findLast(value => value.loop === 'group')?.outage === true;
                case 'added': case 'removed': case 'changed': return item?.change === name;
                case 'change': return !!item && item.change !== '';
                default: return false;
            }
        };
        const passes = (node, scope) => {
            const all = markupAttribute(node, 'data-if'), none = markupAttribute(node, 'data-if-not');
            if (all != null && !markupWords(all).some(name => test(name, scope))) return false;
            return none == null || !markupWords(none).some(name => test(name, scope));
        };
        // Literal source text is already HTML; only data is encoded (and loses its braces, so it cannot form a later field).
        const fill = (text, scope) => text.replace(/\{\{([a-z]+)\.([a-z]+)\}\}/g, (_, loop, field) => {
            const value = scope.findLast(item => item.loop === loop)?.fields[field];
            return encodeData(value ?? '');
        });
        let output = '';
        const emit = (node, scope) => {
            if (node.text !== undefined) {
                output += fill(node.text, scope);
                checkMarkupSize(output);
                return;
            }
            const each = markupAttribute(node, 'data-each');
            for (const item of each == null ? [null] : items(each, node, scope)) {
                const inner = item ? [...scope, item] : scope;
                if (!passes(node, inner)) continue;
                output += '<' + node.name;
                for (const [name, raw] of node.attributes) {
                    if (MARKUP_DIRECTIVES.includes(name)) continue;
                    let value = fill(node.decoded ? encodeLiteral(raw) : raw.replace(/"/g, '&quot;'), inner);
                    if (name === 'colspan' || name === 'rowspan') {
                        const span = parseMarkupSpan(value);
                        value = String(Math.min(48, Math.max(1, span ?? 1)));
                    }
                    output += ' ' + name + '="' + value + '"';
                }
                output += '>';
                if (!MARKUP_VOID.has(node.name)) {
                    for (const child of node.children) emit(child, inner);
                    output += '</' + node.name + '>';
                }
                checkMarkupSize(output);
            }
        };
        for (const child of definition.children) emit(child, []);
        return output;
    }

    function normalizeImageTemplate(text) {
        if (typeof text !== 'string' || !text.trim() || new TextEncoder().encode(text).length > MAX_IMAGE_TEMPLATE_BYTES)
            throw new Error('Завантажте HTML-шаблон розміром до 256 КіБ.');
        if (text.includes('\0')) throw new Error('HTML-шаблон містить некоректний нульовий символ.');
        const html = text.trim().replace(/^\uFEFF/, '').trim();
        if (!/<html(?:\s|>)/i.test(html) || !/<body(?:\s|>)/i.test(html))
            throw new Error('Потрібен повний HTML-документ із тегами <html> та <body>.');
        if (!/<!doctype\s+html\s*>/i.test(html)) throw new Error('Додайте <!doctype html> на початку документа.');
        if (!html.includes('{{schedule}}')) throw new Error('Додайте обов’язкову позначку {{schedule}} для графіка.');
        const tags = new Set('html head title meta style body main section article header footer div span table caption colgroup col thead tbody tfoot tr th td p h1 h2 h3 h4 h5 h6 small strong em b i u br hr ul ol li'.split(' '));
        for (const tag of html.matchAll(/<\/?([a-z][a-z0-9:-]*)\b/gi))
            if (!tags.has(tag[1].toLowerCase())) throw new Error('Недозволений HTML-тег: ' + tag[1] + '.');
        if (/<\/?(?:script|iframe|object|embed|form|input|button|link|base|svg|math|video|audio)\b/i.test(html)
            || /\s(?:on[a-z]+|src|href|srcdoc|action|formaction|poster|http-equiv)\s*=/i.test(html)
            || /(?:url\s*\(|@import|expression\s*\(|javascript\s*:)/i.test(html))
            throw new Error('HTML-шаблон не може містити скрипти, обробники подій або зовнішні ресурси.');
        const document = typeof DOMParser !== 'undefined' ? new DOMParser().parseFromString(html, 'text/html') : null;
        const markupLayout = (document ? document.body?.getAttribute('data-schedule-layout') : layoutOf(html)) === 'markup';
        const definition = parseMarkup(html, document);
        if (markupLayout && !definition) throw new Error('Макет markup потребує блоку <div data-schedule-markup> з розміткою графіка.');
        if (!markupLayout && definition) throw new Error('Блок data-schedule-markup працює лише з data-schedule-layout="markup" на body.');
        const outsideMarkup = (definition ? html.slice(0, definition.start) + html.slice(definition.end) : html)
            .replace(/<!--[\s\S]*?-->/g, '');
        const written = outsideMarkup.replace(/<style\b[^>]*>[\s\S]*?<\/style>/gi, '');
        if (definition && parseMarkup(outsideMarkup)) throw new Error('Дозволений рівно один блок data-schedule-markup.');
        const outerDirective = document
            ? [...document.querySelectorAll('[data-each],[data-if],[data-if-not],[data-split]')].some(element => !element.closest('[data-schedule-markup]'))
            : /<[a-z][^>]*\sdata-(?:each|if|if-not|split)(?=\s|=|>)/i.test(written);
        if (outerDirective || /\{\{[a-z]+\.[a-z]+\}\}/i.test(written))
            throw new Error('Поля {{група.поле}}, data-each і data-if працюють лише всередині <div data-schedule-markup>.');
        for (const match of written.matchAll(/\{\{([^{}]+)\}\}/g))
            if (!PAGE_FIELDS.includes(match[1])) throw new Error('Невідома позначка шаблону: ' + match[0] + '.');
        if (definition) validateMarkup(definition.definition);
        validateStyles(outsideMarkup, written);
        if ((written.match(/\{\{schedule\}\}/g) || []).length !== 1) throw new Error('Позначка {{schedule}} має бути в шаблоні рівно один раз.');
        const rest = written.replace(/\{\{(?:schedule|date|weekday|region|group|address|updatedAt)\}\}/g, '');
        if (rest.includes('{{') || rest.includes('}}')) throw new Error('Незавершена позначка шаблону. Перевірте дужки {{ }}.');
        if (document) {
            const blocks = [...document.querySelectorAll('main,div,section,article')].flatMap(element => [...element.childNodes])
                .filter(node => node.nodeType === 3 && node.textContent.trim() === '{{schedule}}');
            if (blocks.length !== 1) throw new Error('Позначка {{schedule}} має бути окремим текстом усередині main, div, section або article.');
            for (const marker of document.querySelectorAll('[data-schedule-weekdays]'))
                if (marker.localName !== 'div' || marker.attributes.length !== 1 || marker.childNodes.length !== 0
                    || marker.getAttribute('data-schedule-weekdays') !== '')
                    throw new Error('Смужка днів тижня задається лише як <div data-schedule-weekdays></div> без інших атрибутів і вмісту.');
            for (const marker of document.querySelectorAll('[data-schedule-icon]'))
                if (marker.localName !== 'i' || marker.attributes.length !== 1 || marker.childNodes.length !== 0
                    || !ICON_MARKER_STATES.includes(marker.getAttribute('data-schedule-icon')))
                    throw new Error('Іконка легенди задається лише як <i data-schedule-icon="yes|no|maybe"></i> без інших атрибутів і вмісту.');
        }
        return html;
    }

    function groupLabels(groupKeys) {
        return Array.isArray(groupKeys)
            ? groupKeys.filter(key => typeof key === 'string' && /^GPV(?:\d{1,4}\.\d{1,4}|[1-9]|1[0-2])$/.test(key)).slice(0, 240).map(key => key.slice(3)) : [];
    }

    // The native catalog contains twelve illustrative groups. Fill the protected
    // document once, before measuring it, without duplicating SVGs in srcdoc.
    function setNativeGroups(frame, keys) {
        const labels = groupLabels(keys);
        if (!labels.length) return;
        const body = frame.contentDocument?.querySelector('.day-groups-container #matrix tbody');
        const sample = body?.rows[0];
        if (!sample) return;
        if (!sample.querySelector('th[scope="row"]')) {
            // The legacy numeric preset has one column per group and one row per hour.
            const header = body.parentElement?.tHead?.rows[0];
            const title = header?.querySelector('th[scope="col"]');
            if (!title || !Array.from(body.rows).every(row => row.cells.length)) return;
            header.replaceChildren(...labels.map(label => {
                const cell = title.cloneNode(true);
                cell.textContent = label;
                return cell;
            }));
            for (const row of body.rows) {
                const hour = row.cells[0];
                row.replaceChildren(...labels.map(() => hour.cloneNode(true)));
            }
            return;
        }
        body.replaceChildren(...labels.map(label => {
            const row = sample.cloneNode(true);
            row.querySelector('th[scope="row"]').textContent = 'Група ' + label;
            return row;
        }));
    }

    function createRenderer(options = {}) {
        const subscriptionMeta = options.subscriptionMeta || {};
        const imageTemplateDefaultCss = options.defaultCss || '';
    function buildCustomTemplatePreview(html) {
        const layout = layoutOf(html);
        const numeric = layout !== 'standard';
        const singleGroup = subscriptionMeta?.isAllGroupsSubscription === false;
        // The bot draws one row or column per group of the region; a region can have sixty of them.
        const known = groupLabels(subscriptionMeta?.groupKeys);
        const labels = known.length ? known : Array.from({ length: 12 }, (_, index) => (Math.floor(index / 2) + 1) + '.' + (index % 2 + 1));
        const times = Array.from({ length: 24 }, (_, index) => String(index).padStart(2, '0') + ':00');
        const rowCount = numeric ? times.length : labels.length;
        const columnCount = numeric ? labels.length : times.length;
        const states = ['no', 'no', 'no', 'no', 'maybe', 'maybe', 'yes', 'yes', 'yes', 'yes'];
        // The editor can show the cells real days also bring: changes on the half hour.
        const sampled = options.sampleSplits
            ? { 3: 'nmfirst', 5: 'mfirst', 9: 'second' } : {};
        // The editor's change sample, like the bot's for a published change: the previous version had every outage an hour later.
        const HALF_STATES = {
            yes: ['yes', 'yes'], no: ['no', 'no'], maybe: ['maybe', 'maybe'], unknown: ['unknown', 'unknown'],
            first: ['no', 'yes'], second: ['yes', 'no'], mfirst: ['maybe', 'yes'], msecond: ['yes', 'maybe'],
            nmfirst: ['no', 'maybe'], nmsecond: ['maybe', 'no']
        };
        const sampleHours = times.map((_, hour) => sampled[hour] || states[hour % states.length]);
        const sampleHalves = sampleHours.flatMap(state => HALF_STATES[state]);
        const showChangeIntervals = options.showChangeIntervals === true;
        const showChanges = options.sampleChanges && layout !== 'markup';
        const sampleChanges = showChanges ? sampleHalves.map((state, half) => markupChange(state, sampleHalves[(half + 46) % 48])) : null;
        const slot = (hour, index, title = '', caption = '') => {
            const state = sampleHours[index];
            const split = !['yes', 'no', 'maybe', 'unknown'].includes(state);
            return '<div class="schedule-slot schedule-state-' + state + hourChangeClasses(sampleChanges, index)
                + '"' + (title ? ' title="' + title + '"' : '') + '>' + stateIcon(state) + '<span class="schedule-time">'
                + (split ? '<span class="schedule-time-half-left">' + hour.slice(0, 3)
                    + '</span><span class="schedule-time-half-right">00</span>' : hour) + '</span>'
                + (caption ? '<span class="slot-caption">' + caption + '</span>' : '') + '</div>';
        };
        let matrix;
        const changesByGroup = [];
        if (layout === 'markup') {
            const parsed = parseMarkup(html);
            if (!parsed) throw new Error('Макет markup потребує блоку <div data-schedule-markup> з розміткою графіка.');
            html = html.slice(0, parsed.start) + html.slice(parsed.end);
            const keys = singleGroup ? [subscriptionMeta?.groupKey ? subscriptionMeta.groupKey.replace(/^GPV/, '') : '1.1'] : labels;
            // Neighbouring groups get shifted samples, so a card or row design shows different days side by side.
            const groups = keys.map((label, index) => {
                const halves = Array.from({ length: 24 }, (_, hour) => sampled[hour] || states[(hour + index * 3) % states.length])
                    .flatMap(state => HALF_STATES[state]);
                // The editor's change sample: the previous version had every outage an hour later.
                const previous = options.sampleChanges ? halves.map((_, half) => halves[(half + 46) % 48]) : null;
                return { key: 'GPV' + label, name: 'Група ' + label, halves, previous };
            });
            matrix = expandMarkup(parsed.definition, groups, singleGroup);
            if (options.sampleChanges) for (const group of groups) {
                changesByGroup.push([group.key.slice(3), group.halves.map((state, half) => markupChange(state, group.previous[half]))]);
            }
        } else if (IMAGE_TEMPLATE_CONCEPT_IDS.includes(layout) || layout === 'splitday') {
            matrix = buildConceptTemplatePreview(layout, singleGroup, labels, sampleHours, sampleHalves, slot, sampleChanges, showChangeIntervals);
        } else if (layout === 'intervals') {
            const rows = singleGroup ? [subscriptionMeta?.groupKey ? subscriptionMeta.groupKey.replace(/^GPV/, '') : '1.1'] : labels;
            matrix = buildIntervalsPreview(rows, sampleHalves, sampleChanges);
        } else if (singleGroup) {
            matrix = '<div class="schedule-grid">' + Array.from({ length: 24 }, (_, index) =>
                slot(String(index).padStart(2, '0') + ':00', index)).join('') + '</div>';
        } else {
            matrix = '<table class="schedule-table"><thead><tr>';
            matrix += numeric ? labels.map(label => '<th scope="col" class="schedule-group">' + label + '</th>').join('')
                : STANDARD_CORNER_HEADER + times.map(label => '<th scope="col" class="schedule-hour">' + label + '</th>').join('');
            matrix += '</tr></thead><tbody>';
            for (let row = 0; row < rowCount; row++) {
                matrix += '<tr>' + (numeric ? '' : '<th scope="row" class="schedule-group"><span class="schedule-group-prefix">Група </span>' + labels[row] + '</th>');
                for (let column = 0; column < columnCount; column++) {
                    const hour = numeric ? row : column;
                    matrix += '<td>' + slot(times[hour], hour) + '</td>';
                }
                matrix += '</tr>';
            }
            matrix += '</tbody></table>';
        }
        if (sampleChanges) for (const label of singleGroup ? [''] : labels) changesByGroup.push([label, sampleChanges]);
        if (changesByGroup.length) {
            matrix += changeLegend(new Set(changesByGroup.flatMap(([, slots]) => slots.filter(Boolean))));
            if (showChangeIntervals && layout !== 'clean') for (const [label, slots] of changesByGroup) {
                const ranges = rangeLabels(slots, true);
                if (ranges) matrix += '<div class="delta-row">' + (singleGroup ? '' : '<strong>' + encodeLiteral(label) + '</strong>') + ranges + '</div>';
            }
        }
        const escape = text => String(text).replace(/[&<>"']/g, character =>
            ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]);
        const group = subscriptionMeta?.groupLabel || (subscriptionMeta?.groupKey ? 'Група ' + subscriptionMeta.groupKey.replace(/^GPV/, '') : 'Обрана група');
        const values = { date: sampleDay.date, weekday: sampleDay.weekday, region: 'Приклад області',
            group: singleGroup ? escape(group) : subscriptionMeta.selectedGroupsOnly ? 'Вибрані групи' : 'Усі групи',
            address: singleGroup ? escape(typeof subscriptionMeta?.addressLabel === 'string' ? subscriptionMeta.addressLabel : 'Приклад адреси')
                : '', // The all-groups renderer always receives an empty address.
            updatedAt: sampleDay.shortDate + ' ' + sampleDay.time };
        let rendered = replaceWeekdayMarkers(replaceIconMarkers(html.replace(/<!--[\s\S]*?-->/g, '').replace('{{schedule}}', () => matrix)))
            .replace(/\{\{(date|weekday|region|group|address|updatedAt)\}\}/g, (_, key) => values[key]);
        if (imageTemplateDefaultCss) {
            const style = '<style>' + imageTemplateDefaultCss + '</style>';
            rendered = /<head\b[^>]*>/i.test(rendered)
                ? rendered.replace(/<head\b[^>]*>/i, tag => tag + style)
                : rendered.replace(/<body\b/i, () => '<head>' + style + '</head><body');
        }
        return protectTemplatePreview(rendered);
    }

    // Mirrors CustomScheduleHtmlRenderer.BuildIntervals: half-hour columns under hour headers, and every run of
    // outage (or possible outage) half-hours is one merged cell with its start and end time on one line.
    function buildIntervalsPreview(rows, halves, changes = null) {
        const halfTime = half => String(Math.floor(half / 2)).padStart(2, '0') + (half % 2 ? ':30' : ':00');
        const shortTime = half => half % 2 ? halfTime(half) : String(half / 2).padStart(2, '0');
        const label = (start, end, room = end - start) => {
            const full = halfTime(start) + '–' + halfTime(end), brief = shortTime(start) + '–' + shortTime(end);
            return room >= 6 ? [full, ''] : room >= 4 ? [full, 'is-small'] : room === 3 ? [brief, 'is-small']
                : room === 2 && start % 2 === 0 && end % 2 === 0 ? [brief, 'is-tiny'] : ['', ''];
        };
        // Mirrors CustomScheduleHtmlRenderer.ChangeParts and LabelRoom.
        const changeParts = (start, end) => {
            const parts = [];
            for (let half = start; half < end;) {
                const kind = changes?.[half] || '';
                let next = half + 1;
                while (next < end && (changes?.[next] || '') === kind) next++;
                if (kind) parts.push({ from: half - start, to: next - start, change: kind });
                half = next;
            }
            return parts;
        };
        const labelRoom = (span, parts) => {
            const edges = [...new Set(parts.flatMap(part => [part.from, part.to]).filter(edge => edge > 0 && edge < span))].sort((a, b) => a - b);
            const needed = span >= 6 ? 6 : span >= 4 ? 4 : span, low = (span - needed) / 2;
            if (!edges.some(edge => edge > low && edge < low + needed)) return [0, span];
            const bounds = [0, ...edges, span];
            const pieces = bounds.slice(1).map((to, index) => ({ from: bounds[index], room: to - bounds[index],
                marked: parts.some(part => part.from <= bounds[index] && part.to >= to) }));
            pieces.sort((a, b) => b.room - a.room || Number(a.marked) - Number(b.marked) || a.from - b.from);
            return [pieces[0].from, pieces[0].room];
        };
        let html = '<table class="schedule-table schedule-interval-table"><thead><tr>' + STANDARD_CORNER_HEADER
            + Array.from({ length: 24 }, (_, hour) => '<th scope="col" class="schedule-hour" colspan="2">' + String(hour).padStart(2, '0') + '-' + String(hour + 1).padStart(2, '0') + '</th>').join('')
            + '</tr></thead><tbody>';
        for (const row of rows) {
            html += '<tr><th scope="row" class="schedule-group"><span class="schedule-group-prefix">Група </span>' + row + '</th>';
            for (let start = 0; start < 48;) {
                const state = halves[start];
                let end = start + 1;
                if (state === 'no' || state === 'maybe') {
                    while (end < 48 && halves[end] === state) end++;
                    const span = end - start, parts = changeParts(start, end);
                    const uniform = parts.length === 1 && parts[0].from === 0 && parts[0].to === span ? parts[0].change : '';
                    const [text, size] = label(start, end);
                    html += '<td colspan="' + span + '" class="schedule-interval schedule-state-' + state + (size ? ' ' + size : '')
                        + (uniform ? ' schedule-change-' + uniform : '')
                        + '" title="' + (state === 'no' ? 'Немає світла ' : 'Можливе відключення ') + halfTime(start) + '–' + halfTime(end) + '">';
                    if (!parts.length || uniform) html += text ? '<span class="schedule-interval-time">' + text + '</span>' : '';
                    else {
                        html += '<div class="schedule-interval-body" style="grid-template-columns:repeat(' + span + ',minmax(0,1fr))">'
                            + parts.map(part => '<span class="schedule-interval-part schedule-change-' + part.change + '" style="grid-column:'
                                + (part.from + 1) + ' / span ' + (part.to - part.from) + '"></span>').join('');
                        const [from, room] = labelRoom(span, parts), [placed, placedSize] = label(start, end, room);
                        if (placed) html += '<span class="schedule-interval-time' + (placedSize ? ' ' + placedSize : '') + '" style="grid-column:'
                            + (from + 1) + ' / span ' + room + '">' + placed + '</span>';
                        html += '</div>';
                    }
                    html += '</td>';
                } else {
                    const change = changes?.[start] || '';
                    if (change) while (end < 48 && halves[end] === state && (changes?.[end] || '') === change) end++;
                    html += '<td' + (end - start > 1 ? ' colspan="' + (end - start) + '"' : '') + ' class="schedule-interval-gap schedule-state-'
                        + (state === 'unknown' ? 'unknown' : 'yes') + (end % 2 === 0 ? ' is-hour-end' : '') + (change ? ' schedule-change-' + change : '') + '"></td>';
                }
                start = end;
            }
            html += '</tr>';
        }
        return html + '</tbody></table>';
    }

    function protectTemplatePreview(rendered) {
        const policy = '<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" '
            + 'content="default-src \'none\'; script-src \'none\'; style-src \'unsafe-inline\'; img-src \'none\'; '
            + 'font-src \'none\'; connect-src \'none\'; base-uri \'none\'; form-action \'none\'">';
        return policy + rendered;
    }

    function buildConceptTemplatePreview(layout, singleGroup, labels, hours, halves, slot, changes, showChangeIntervals) {
        const stateLabels = { yes: 'Є світло', no: 'Немає світла', maybe: 'Можливе відключення', unknown: 'Немає даних' };
        const time = minute => String(Math.floor(minute / 60)).padStart(2, '0') + ':' + String(minute % 60).padStart(2, '0');
        const duration = minutes => minutes === 0 ? '0 год' : minutes < 60 ? minutes + ' хв'
            : Math.floor(minutes / 60) + ' год' + (minutes % 60 ? ' ' + minutes % 60 + ' хв' : '');
        const selectedTitle = subscriptionMeta?.groupKey ? 'Група ' + subscriptionMeta.groupKey.replace(/^GPV/, '')
            : subscriptionMeta?.groupLabel || 'Обрана група';
        const safeLabel = text => String(text).replace(/[&<>"']/g, character =>
            ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]);
        const changeClass = index => changes?.[index] ? ' schedule-change-' + changes[index] : '';
        const card = label => {
            const segment = index => '<span class="schedule-segment schedule-state-' + halves[index] + changeClass(index) + '" title="'
                + time(index * 30) + '–' + time((index + 1) * 30) + ' · ' + stateLabels[halves[index]]
                + '"><span class="segment-label">' + time(index * 30) + '</span></span>';
            const conceptSlot = (hour, caption = false) => {
                const first = halves[hour * 2], second = halves[hour * 2 + 1];
                const title = time(hour * 60) + '–' + time(hour * 60 + 30) + ' · ' + stateLabels[first]
                    + '; ' + time(hour * 60 + 30) + '–' + time((hour + 1) * 60) + ' · ' + stateLabels[second];
                const text = first === second ? stateLabels[first] : 'Зміна о ' + time(hour * 60 + 30);
                return slot(time(hour * 60), hour, title, caption ? text : '');
            };
            let markup = '<section class="schedule-group-card"><h2 class="schedule-group-title">'
                + safeLabel(layout === 'clean' ? (singleGroup ? selectedTitle.replace(/^Група /, '') : label) : singleGroup ? selectedTitle : 'Група ' + label) + '</h2>';
            if (layout === 'clean') {
                markup += '<div><div class="timeline-track">' + halves.map((_, index) => segment(index)).join('')
                    + '</div><div class="clean-times">' + ((showChangeIntervals && changes && rangeLabels(changes, true)) || rangeLabels(halves, false) || 'Без відключень') + '</div></div>';
            } else if (layout === 'timeline') {
                markup += '<div class="schedule-timeline"><div class="timeline-axis">'
                    + [0, 360, 720, 1080, 1440].map(minute => '<span>' + time(minute) + '</span>').join('')
                    + '</div><div class="timeline-track">' + halves.map((_, index) => segment(index)).join('') + '</div></div>';
                if (singleGroup) markup += '<div class="timeline-hours">' + hours.map((_, hour) =>
                    '<div class="timeline-hour"><span class="hour-label">' + time(hour * 60)
                    + '</span><div class="hour-track">' + segment(hour * 2) + segment(hour * 2 + 1) + '</div></div>').join('') + '</div>';
            } else if (layout === 'agenda') {
                markup += '<div class="schedule-intervals">';
                for (let start = 0; start < halves.length;) {
                    let end = start + 1;
                    while (end < halves.length && halves[end] === halves[start] && changes?.[end] === changes?.[start]) end++;
                    markup += '<div class="schedule-interval schedule-state-' + halves[start] + changeClass(start) + '"><strong class="interval-range">'
                        + time(start * 30) + '–' + time(end * 30) + '</strong><span class="interval-label">'
                        + stateLabels[halves[start]] + '</span><span class="interval-duration">'
                        + duration((end - start) * 30) + '</span></div>';
                    start = end;
                }
                markup += '</div>';
            } else if (layout === 'radial') {
                const number = value => String(Number(value.toFixed(3)));
                const point = (radius, degrees) => ({ x: number(350 + radius * Math.cos(degrees * Math.PI / 180)),
                    y: number(350 + radius * Math.sin(degrees * Math.PI / 180)) });
                const pointText = value => value.x + ',' + value.y;
                const palettes = { yes: '#d9f1fc', no: '#a03946', maybe: '#f2cb78', unknown: '#d9e1e9' };
                markup += '<div class="schedule-radial-chart"><svg class="radial-dial" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 700 700" role="img"'
                    + ' aria-label="Доба за годинниковою стрілкою: внутрішнє кільце 00:00–12:00, зовнішнє 12:00–24:00. Кожен сектор — 30 хвилин.">';
                for (const [ring, startHalf, innerRadius, outerRadius, labelRadius] of [
                    ['inner', 0, 180, 224, 156], ['outer', 24, 260, 300, 326]
                ]) {
                    markup += '<g class="radial-ring radial-ring-' + ring + '">';
                    for (let index = 0; index < 24; index++) {
                        const state = halves[startHalf + index];
                        const start = index * 15 - 90 + 0.55, end = (index + 1) * 15 - 90 - 0.55;
                        const outerStart = point(outerRadius, start), outerEnd = point(outerRadius, end);
                        const innerEnd = point(innerRadius, end), innerStart = point(innerRadius, start);
                        const d = 'M' + pointText(outerStart) + ' A' + outerRadius + ',' + outerRadius + ' 0 0 1 '
                            + pointText(outerEnd) + ' L' + pointText(innerEnd) + ' A' + innerRadius + ',' + innerRadius
                            + ' 0 0 0 ' + pointText(innerStart) + ' Z';
                        markup += '<path class="radial-segment schedule-state-' + state + changeClass(startHalf + index) + '" d="' + d + '" fill="var(--radial-'
                            + state + ',' + palettes[state] + ')" stroke="' + (state === 'unknown' ? 'var(--radial-label,#19304c)' : 'var(--radial-panel,#ffffff)') + '" stroke-width="1.5"'
                            + (state === 'unknown' ? ' stroke-dasharray="2 2"' : '') + '><title>' + time((startHalf + index) * 30)
                            + '–' + time((startHalf + index + 1) * 30) + ' · ' + stateLabels[state] + '</title></path>';
                    }
                    for (let hour = 0; hour < 12; hour++) {
                        const angle = hour * 30 - 90;
                        const tickStart = point(outerRadius, angle), tickEnd = point(outerRadius + 8, angle), labelPoint = point(labelRadius, angle);
                        markup += '<line class="radial-hour-tick" x1="' + tickStart.x + '" y1="' + tickStart.y + '" x2="' + tickEnd.x
                            + '" y2="' + tickEnd.y + '" stroke="var(--radial-label,#19304c)" stroke-width="1.5" opacity="0.5"></line>'
                            + '<text class="radial-hour-label" x="' + labelPoint.x + '" y="' + labelPoint.y
                            + '" text-anchor="middle" dominant-baseline="central" font-family="Arial,sans-serif" font-size="24"'
                            + ' font-weight="600" fill="var(--radial-label,#19304c)">' + String(hour + startHalf / 2).padStart(2, '0') + '</text>';
                    }
                    markup += '</g>';
                }
                markup += '<text class="radial-center-value" x="350" y="335" text-anchor="middle" dominant-baseline="central"'
                    + ' font-family="Arial,sans-serif" font-size="68" font-weight="700" fill="var(--radial-label,#19304c)">24</text>'
                    + '<text class="radial-center-label" x="350" y="383" text-anchor="middle" dominant-baseline="central"'
                    + ' font-family="Arial,sans-serif" font-size="22" fill="var(--radial-label,#19304c)">години</text></svg></div>';
            } else if (layout === 'splitday') {
                markup += '<div class="schedule-halves">' + [0, 12].map(start =>
                    '<section class="schedule-daypart"><h3 class="daypart-title">' + time(start * 60) + '–' + time((start + 12) * 60)
                    + '</h3><div class="daypart-grid">' + hours.slice(start, start + 12).map((_, index) =>
                        conceptSlot(start + index)).join('') + '</div></section>').join('') + '</div>';
            } else {
                markup += '<div class="schedule-mosaic">' + hours.map((_, hour) => conceptSlot(hour, true)).join('') + '</div>';
            }
            return markup + '</section>';
        };
        const summary = singleGroup && layout !== 'clean' ? '<div class="schedule-summary">' + Object.keys(stateLabels).map(state =>
            '<div class="summary-item summary-' + state + '"><strong class="summary-value">'
            + duration(halves.filter(value => value === state).length * 30)
            + '</strong><span class="summary-label">' + stateLabels[state] + '</span></div>').join('') + '</div>' : '';
        return '<div class="schedule-concept schedule-' + layout + ' schedule-' + (singleGroup ? 'individual' : 'regional') + '">'
            + summary + '<div class="schedule-groups">' + (singleGroup ? card('', 0) : labels.map(card).join('')) + '</div></div>';
    }

        return { preview: buildCustomTemplatePreview, protect: protectTemplatePreview };
    }

    // Match the worker's native selectors and CUSTOM_DIMENSIONS_SCRIPT. The iframe
    // is a layout viewport. Only the measured capture rectangle belongs in the post.
    function captureBox(frame, crop) {
        const doc = frame.contentDocument;
        if (!doc?.body) return null;
        const target = crop === 'native'
            ? doc.querySelector('.day-groups-container, .day-container')
            : doc.querySelector('[data-schedule-container]') || doc.body;
        if (!target) return null;
        const { left, top, width, height } = target.getBoundingClientRect();
        if (![left, top, width, height].every(Number.isFinite) || width <= 0 || height <= 0
            || left + width > 32768 || top + height > 32768) return null;
        return { left, top, width, height };
    }

    function fitPreview(frame, { width, height, availableWidth, scale = 'fit', reserveSpace = true, crop }) {
        if (!Number.isFinite(width) || width <= 0 || !Number.isFinite(height) || height <= 0)
            throw new RangeError('Preview dimensions must be positive finite numbers.');
        // A fixed-width table can extend beyond the original viewport. Give it
        // room to paint before scaling, just as captureBeyondViewport does in CDP.
        let box = null;
        if (crop && reserveSpace) {
            frame.style.width = width + 'px';
            frame.style.height = height + 'px';
            box = captureBox(frame, crop);
            if (box && (box.left + box.width > width || box.top + box.height > height)) {
                width = Math.max(width, Math.ceil(box.left + box.width));
                height = Math.max(height, Math.ceil(box.top + box.height));
                frame.style.width = width + 'px';
                frame.style.height = height + 'px';
                box = captureBox(frame, crop);
            }
        }
        const capture = box || { width, height, left: 0, top: 0 };
        const available = Number.isFinite(availableWidth) && availableWidth > 0 ? availableWidth : capture.width;
        const requested = scale === 'fit' ? Math.min(1, available / capture.width) : Number(scale);
        const factor = Number.isFinite(requested) && requested > 0 ? requested : 1;
        const size = { scale: factor, width: capture.width * factor, height: capture.height * factor };
        // WebKit applies iframe zoom to its child viewport. Transform keeps the template layout
        // at the same fixed dimensions used to render the published image.
        Object.assign(frame.style, { display: 'block', position: 'absolute',
            left: capture.left ? -capture.left * factor + 'px' : '0', top: capture.top ? -capture.top * factor + 'px' : '0',
            width: width + 'px', height: height + 'px', maxWidth: 'none', flexShrink: '0',
            zoom: '1', transformOrigin: '0 0', transform: 'scale(' + factor + ')' });
        if (reserveSpace && frame.parentElement?.style) Object.assign(frame.parentElement.style, {
            position: 'relative', width: size.width + 'px', height: size.height + 'px',
            overflow: 'hidden', flexShrink: '0', minWidth: '0'
        });
        return size;
    }

    const previewStates = new WeakMap();

    function cancelPreview(frame) {
        const state = previewStates.get(frame);
        if (!state?.pending) return;
        const pending = state.pending;
        state.pending = null;
        pending.frame.removeEventListener('load', pending.loaded);
        pending.frame.removeEventListener('error', pending.failed);
        pending.frame.remove();
        previewStates.delete(pending.frame);
    }

    function updatePreview(frame, html, sizing) {
        const canvas = frame.parentElement;
        const sameOrigin = sizing.sameOrigin === true || Boolean(sizing.crop);
        const sandbox = sameOrigin ? 'allow-same-origin' : '';
        const ready = (current, options) => { if (typeof options.onReady === 'function') options.onReady(current); };
        // Only inspection and measuring protected srcdoc need DOM access.
        // Scripts remain disabled by both the sandbox and the preview CSP.
        if (!frame.cloneNode || !canvas?.append || !frame.addEventListener) {
            frame.setAttribute?.('sandbox', sandbox);
            fitPreview(frame, sizing);
            if (frame.srcdoc !== html) frame.srcdoc = html;
            ready(frame, sizing);
            return frame;
        }
        let state = previewStates.get(frame);
        if (!state) {
            state = { active: frame, html: frame.srcdoc || '', sizing, pending: null,
                sameOrigin: frame.getAttribute?.('sandbox') === 'allow-same-origin' };
            previewStates.set(frame, state);
        }
        const active = state.active;
        if (state.html === html && state.sameOrigin === sameOrigin) {
            cancelPreview(active);
            state.sizing = sizing;
            fitPreview(active, sizing);
            ready(active, sizing);
            return active;
        }
        fitPreview(active, state.html ? { ...state.sizing, availableWidth: sizing.availableWidth, scale: sizing.scale } : sizing);
        if (state.pending?.html === html && state.pending.sameOrigin === sameOrigin) {
            state.pending.sizing = sizing;
            fitPreview(state.pending.frame, { ...sizing, reserveSpace: false });
            return active;
        }
        cancelPreview(active);
        const next = active.cloneNode(false);
        next.removeAttribute('id');
        next.removeAttribute('name');
        next.removeAttribute('src');
        next.removeAttribute('srcdoc');
        next.removeAttribute('hidden');
        next.setAttribute('sandbox', sandbox);
        if (sizing.crop) next.setAttribute('scrolling', 'no');
        else next.removeAttribute('scrolling');
        next.setAttribute('referrerpolicy', 'no-referrer');
        next.setAttribute('aria-hidden', 'true');
        next.setAttribute('inert', '');
        next.setAttribute('tabindex', '-1');
        next.style.visibility = 'hidden';
        next.style.pointerEvents = 'none';
        const pending = { frame: next, html, sizing, sameOrigin, loaded: null, failed: null };
        state.pending = pending;
        previewStates.set(next, state);
        const commit = () => {
            if (state.pending !== pending || next.parentElement !== canvas) return;
            next.removeEventListener('load', pending.loaded);
            next.removeEventListener('error', pending.failed);
            next.id = active.id;
            active.removeAttribute('id');
            next.style.visibility = '';
            next.style.pointerEvents = '';
            next.removeAttribute('aria-hidden');
            next.removeAttribute('inert');
            next.removeAttribute('tabindex');
            fitPreview(next, pending.sizing);
            state.active = next;
            state.html = html;
            state.sizing = pending.sizing;
            state.sameOrigin = pending.sameOrigin;
            state.pending = null;
            active.remove();
            previewStates.delete(active);
            ready(next, pending.sizing);
        };
        pending.loaded = () => {
            if (pending.sizing.crop === 'native') setNativeGroups(next, pending.sizing.nativeGroupKeys);
            if (sameOrigin) global.joinScheduleFrames?.(next.contentDocument);
            // Wait for the loaded document to have a paint opportunity before replacing
            // the old image. Check identity again: a later edit may already have won.
            if (global.requestAnimationFrame) global.requestAnimationFrame(() => global.requestAnimationFrame(commit));
            else commit();
        };
        pending.failed = () => { if (state.pending === pending) cancelPreview(active); };
        next.addEventListener('load', pending.loaded);
        next.addEventListener('error', pending.failed);
        // Set srcdoc before insertion, so an initial about:blank load cannot win the swap.
        next.srcdoc = html;
        canvas.append(next);
        fitPreview(next, { ...sizing, reserveSpace: false });
        return active;
    }

    global.ScheduleTemplateCore = Object.freeze({
        sampleDay,
        normalize: normalizeImageTemplate,
        layoutOf,
        preview: (html, options = {}) => createRenderer(options).preview(html),
        protect: html => createRenderer().protect(html),
        fitPreview,
        updatePreview,
        cancelPreview,
        // The markup layout's parser and expander, exposed for tests that hold them to the bot's results.
        markup: Object.freeze({ parse: parseMarkup, expand: expandMarkup })
    });
})(window);
