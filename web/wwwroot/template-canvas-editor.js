(function (global) {
    'use strict';

    const MARKER = 'data-template-node';
    const TEXT_TAGS = /^(h[1-6]|p|span|small|strong|em|b|i|u|li|th|td|caption)$/;
    const SLOT_CLASSES = ['schedule-slot', 'schedule-interval', 'schedule-segment', 'radial-segment'];
    const GENERATED_TEXT = ['schedule-group-title', 'schedule-group', 'hour-label', 'timeline-axis', 'radial-hour-label',
        'radial-center-value', 'radial-center-label', 'summary-value', 'summary-label', 'daypart-title',
        // What the bot draws in place of the weekday and legend-icon markers.
        'schedule-weekday', 'schedule-weekdays', 'schedule-legend-icon'];
    const GENERATED_LABELS = { 'schedule-weekday': ['Дні тижня', false, true], 'schedule-weekdays': ['Смужка днів тижня', true, true],
        'schedule-legend-icon': ['Іконки легенди', true, false] };
    const MIXED_STATES = ['first', 'second', 'mfirst', 'msecond', 'nmfirst', 'nmsecond'];
    const LABELS = { no: 'Світла немає', maybe: 'Можливе відключення', yes: 'Світло є', unknown: 'Немає даних',
        first: 'Перехід: немає / є', second: 'Перехід: є / немає', mfirst: 'Перехід: можливе / є',
        msecond: 'Перехід: є / можливе', nmfirst: 'Перехід: немає / можливе', nmsecond: 'Перехід: можливе / немає' };
    const FONTS = Object.freeze({
        system: 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif',
        arial: 'Arial, sans-serif', verdana: 'Verdana, sans-serif',
        georgia: 'Georgia, serif', courier: '"Courier New", monospace', monospace: 'monospace'
    });
    const CSS_NAMES = Object.freeze({ fontFamily: 'font-family', fontSize: 'font-size', fontWeight: 'font-weight',
        fontStyle: 'font-style', textDecoration: 'text-decoration', textAlign: 'text-align', lineHeight: 'line-height',
        letterSpacing: 'letter-spacing', color: 'color', backgroundColor: 'background-color', width: 'width',
        height: 'height', borderRadius: 'border-radius', gap: 'gap', padding: 'padding',
        marginTop: 'margin-top', marginBottom: 'margin-bottom' });
    const RANGES = Object.freeze({ fontSize: [8, 120], width: [8, 4096], height: [8, 4096],
        borderRadius: [0, 128], gap: [0, 100], letterSpacing: [-5, 30], lineHeight: [0.5, 4],
        padding: [0, 300], marginTop: [0, 300], marginBottom: [0, 300] });

    function normalizePatch(patch) {
        if (!patch || typeof patch !== 'object' || Array.isArray(patch)) throw new Error('Некоректні властивості елемента.');
        const result = {};
        for (const [name, raw] of Object.entries(patch)) {
            if (name === 'scope') {
                if (!['all', 'state'].includes(raw)) throw new Error('Оберіть область застосування.');
                result.scope = raw;
            } else if (name === 'reset') {
                if (typeof raw !== 'string' || !Object.hasOwn(CSS_NAMES, raw)) throw new Error('Невідома властивість для скидання.');
                result.reset = raw;
            } else if (name === 'textFragment' || name === 'textFragments') {
                const fragments = name === 'textFragment' ? [raw] : raw;
                if (!Array.isArray(fragments) || !fragments.length || fragments.length > 2000)
                    throw new Error('Оберіть текстовий фрагмент.');
                const indexes = new Set();
                const values = fragments.map(fragment => {
                    const index = fragment?.index ?? fragment?.textNodeIndex;
                    if (!Number.isInteger(index) || index < 0 || indexes.has(index)) throw new Error('Некоректний текстовий фрагмент.');
                    indexes.add(index);
                    const { text } = normalizePatch({ text: fragment.text });
                    return { index, text };
                });
                result[name] = name === 'textFragment' ? values[0] : values;
            } else if (name === 'text') {
                if (typeof raw !== 'string' || raw.length > 2000 || /\{\{\s*schedule\s*\}\}/i.test(raw)
                    || /[\u0000-\u0008\u000B\u000C\u000E-\u001F]/.test(raw))
                    throw new Error('Текст має бути до 2000 символів без поля {{schedule}}.');
                result.text = raw;
            } else if (Object.hasOwn(RANGES, name)) {
                if ((name === 'width' || name === 'height') && (raw === 'auto' || raw === '')) {
                    result[name] = 'auto'; continue;
                }
                const value = typeof raw === 'number' ? raw : typeof raw === 'string' && raw.trim() ? Number(raw) : NaN;
                const [minimum, maximum] = RANGES[name];
                if (!Number.isFinite(value) || value < minimum || value > maximum) throw new Error('Значення властивості поза допустимим діапазоном.');
                result[name] = String(value) + (name === 'lineHeight' ? '' : 'px');
            } else if (name === 'color' || name === 'backgroundColor') {
                if (typeof raw !== 'string' || !/^#[0-9a-f]{6}$/i.test(raw)) throw new Error('Оберіть колір у форматі #RRGGBB.');
                result[name] = raw.toLowerCase();
            } else if (name === 'fontFamily') {
                if (Object.hasOwn(FONTS, raw)) result[name] = FONTS[raw];
                else if (Object.values(FONTS).includes(raw)) result[name] = raw;
                else throw new Error('Оберіть шрифт зі списку.');
            } else {
                const choices = { fontWeight: ['100', '200', '300', '400', '500', '600', '700', '800', '900', 'normal', 'bold'],
                    fontStyle: ['normal', 'italic'], textDecoration: ['none', 'underline'], textAlign: ['left', 'center', 'right', 'justify'] }[name];
                if (!choices || !choices.includes(String(raw))) throw new Error('Невідома властивість елемента.');
                result[name] = String(raw);
            }
        }
        if (result.reset && Object.keys(result).some(name => name !== 'reset' && name !== 'scope'))
            throw new Error('Скидайте одну властивість за раз.');
        if (['text', 'textFragment', 'textFragments'].filter(name => Object.hasOwn(result, name)).length > 1)
            throw new Error('Змінюйте текст або його фрагмент окремо.');
        return result;
    }

    function parse(source) {
        if (typeof source !== 'string' || !source.trim()) throw new Error('Спочатку відкрийте HTML-шаблон.');
        return new global.DOMParser().parseFromString(source, 'text/html');
    }
    function serialize(document) { return '<!doctype html>\n' + document.documentElement.outerHTML; }
    function pathOf(element, body) {
        if (element === body) return 'body';
        const path = [];
        for (let current = element; current && current !== body; current = current.parentElement) {
            if (!current.parentElement) return null;
            path.unshift([...current.parentElement.children].indexOf(current));
        }
        return path.join('-');
    }
    function nodeAt(document, path) {
        if (path === 'body') return document.body;
        if (typeof path !== 'string' || !/^\d+(?:-\d+)*$/.test(path)) return null;
        return path.split('-').reduce((node, index) => node?.children[Number(index)] || null, document.body);
    }
    function prepare(source) {
        const document = parse(source);
        for (const element of [document.body, ...document.body.querySelectorAll('*')])
            element.setAttribute(MARKER, pathOf(element, document.body));
        return serialize(document);
    }
    // A caption may hold elements next to its words (a legend swatch, an icon marker, a styled span).
    // Its editable text is then only its own words; the elements are never touched.
    function ownTextNodes(element) {
        return [...element.childNodes].filter(node => node.nodeType === 3 && node.textContent.trim());
    }
    // Words wrapped whole in one element (<p><strong>Увага</strong></p>) belong to that element;
    // an empty swatch or icon next to an emptied caption is never such a wrapper.
    function captionHost(element) {
        while (element.children.length === 1 && !ownTextNodes(element).length && element.children[0].textContent.trim()
            && !element.children[0].hasAttribute('data-schedule-icon') && !element.children[0].hasAttribute('data-schedule-weekdays'))
            element = element.children[0];
        return element;
    }
    function captionText(element) {
        element = captionHost(element);
        return element.children.length ? ownTextNodes(element).map(node => node.textContent.trim()).join(' ') : element.textContent;
    }
    function setCaptionText(element, text) {
        element = captionHost(element);
        if (!element.children.length) { element.textContent = text; return; }
        const own = ownTextNodes(element);
        if (own.length > 1) throw new Error('Цей напис містить оформлені частини. Змініть окремий текстовий фрагмент.');
        // An emptied caption leaves at most a blank text node; typing again must not replace the elements.
        const node = own[0] || [...element.childNodes].find(child => child.nodeType === 3)
            || element.appendChild(element.ownerDocument.createTextNode(''));
        // Keep the space that separates the words from a preceding swatch or icon.
        node.textContent = (node.previousSibling && /^\s/.test(node.textContent) ? ' ' : '') + text;
    }
    // Sets one declaration in a style attribute as text. The CSSOM would re-serialize the whole
    // attribute and can expand shorthands into properties the bot does not accept (border-image).
    function patchStyle(style, name, value) {
        const kept = String(style || '').split(';').map(part => part.trim())
            .filter(part => part && part.slice(0, part.indexOf(':')).trim().toLowerCase() !== name);
        return [...kept, name + ': ' + value + ' !important'].join('; ') + ';';
    }
    function editableText(element, allowEmpty = false) {
        if (!element || /^(body|style|main|section|article|table|thead|tbody|tfoot|tr)$/.test(element.localName)) return false;
        if (element.textContent.includes('{{schedule}}') || !allowEmpty && !element.textContent.trim()) return false;
        return TEXT_TAGS.test(element.localName) || [...element.childNodes].some(node => node.nodeType === 3 && node.textContent.trim());
    }
    function slotSelector(target, scope = target.scope) {
        if (!SLOT_CLASSES.includes(target.variant) && !GENERATED_TEXT.includes(target.variant)) throw new Error('Цей елемент більше недоступний.');
        const state = scope === 'state' && Object.hasOwn(LABELS, target.state) ? '.schedule-state-' + target.state : '';
        return '.' + target.variant + state;
    }
    function appendRule(document, id, selector, declarations) {
        let style = document.getElementById(id);
        if (!style || style.localName !== 'style') {
            style = document.createElement('style'); style.id = id; document.head.append(style);
        }
        style.textContent = selector + '{' + declarations.join(';') + '}';
        // Global controls and the inspector may edit the same selector. Keep the most
        // recent explicit rule last while preserving stronger individual overrides.
        document.head.append(style);
    }
    function removeRule(document, id) {
        const element = document.getElementById(id);
        if (element?.localName === 'style') element.remove();
    }
    function apply(source, target, patch, existingDocument) {
        const changes = normalizePatch(patch);
        if (!target || !['text', 'block', 'slot', 'global'].includes(target.kind)) throw new Error('Спочатку виберіть елемент на макеті.');
        const document = existingDocument || parse(source);
        const entries = Object.entries(changes).filter(([name]) => Object.hasOwn(CSS_NAMES, name));
        if (target.kind === 'text' || target.kind === 'block') {
            // A generated schedule can add siblings before an authored footer in the
            // preview. Its source path remains the trusted marker, not the expanded index.
            const element = document.body.hasAttribute('data-template-revision')
                ? document.querySelector('[' + MARKER + '="' + target.path + '"]') : nodeAt(document, target.path);
            if (!element || element === document.body || element.localName !== target.tag
                || target.kind === 'text' && !editableText(element, true)) throw new Error('Цей елемент змінився. Виберіть його ще раз.');
            if (Object.hasOwn(changes, 'text')) {
                if (target.kind !== 'text') throw new Error('У цьому блоці немає власного тексту.');
                setCaptionText(element, changes.text);
            }
            if (changes.textFragment || changes.textFragments) {
                if (target.kind !== 'text') throw new Error('У цьому блоці немає власного тексту.');
                const fragments = changes.textFragments || [changes.textFragment];
                // Validate all references before changing any node. Element siblings and their
                // template fields stay in exactly the same order, including whitespace.
                for (const fragment of fragments)
                    if (element.childNodes[fragment.index]?.nodeType !== 3)
                        throw new Error('Текстовий фрагмент змінився. Виберіть напис ще раз.');
                for (const fragment of fragments) element.childNodes[fragment.index].textContent = fragment.text;
            }
            for (const [name, value] of entries) element.setAttribute('style', patchStyle(element.getAttribute('style'), CSS_NAMES[name], value));
        } else {
            if (['text', 'textFragment', 'textFragments'].some(name => Object.hasOwn(changes, name))) throw new Error('Години та статуси підставляються з графіка автоматично.');
            const scope = changes.scope || target.scope || 'all';
            if (target.kind === 'slot' && Object.hasOwn(changes, 'backgroundColor') &&
                (scope === 'all' || MIXED_STATES.includes(target.state) || target.canEditBackground === false))
                throw new Error('Складений фон змінюється через базову палітру графіка.');
            const selector = target.kind === 'global' ? 'body,body *' : slotSelector(target, scope);
            const key = target.kind === 'global' ? 'global' : target.variant + '-' + (scope === 'state' && target.state ? target.state : 'all');
            // Keep one small rule per property so subsequent edits preserve other properties.
            for (const [name, value] of entries) {
                if (target.kind === 'global' && name === 'color') removeRule(document, 'schedule-editor-text');
                if (target.kind === 'slot' && scope === 'all') {
                    // An explicit edit of all slots replaces earlier exceptions for this
                    // property, rather than leaving the selected state visibly unchanged.
                    for (const state of Object.keys(LABELS)) {
                        const stateKey = target.variant + '-' + state;
                        removeRule(document, 'schedule-canvas-' + stateKey + '-' + name.toLowerCase());
                        if (name === 'textAlign') removeRule(document, 'schedule-canvas-' + stateKey + '-alignment');
                        if (name === 'backgroundColor') removeRule(document, 'schedule-canvas-radial-palette-' + stateKey);
                    }
                }
                const declarations = [(target.kind === 'slot' && name === 'backgroundColor' ? 'background' : CSS_NAMES[name]) + ':' + value + '!important'];
                if (name === 'height') declarations.push('min-height:0!important');
                if (name === 'width') declarations.push('min-width:0!important', 'max-width:none!important');
                let selectors = target.kind === 'global' && name === 'backgroundColor' ? 'body'
                    : target.kind === 'global' && name === 'color' ? 'body,h1,h2,h3,.schedule-table th,body *' : selector;
                if (target.kind === 'slot' && name === 'backgroundColor') {
                    const states = scope === 'state' && target.state ? [target.state] : Object.keys(LABELS);
                    selectors += states.map(state => ',.legend-' + state + ',.day-legend-dot.is-' + state).join('');
                }
                if (target.kind === 'slot' && name === 'gap') {
                    selectors = '.schedule-grid,.schedule-mosaic,.daypart-grid,.schedule-intervals,.timeline-hours';
                    appendRule(document, 'schedule-canvas-table-gap', '.schedule-table',
                        ['border-spacing:' + value + '!important', 'border-collapse:separate!important']);
                }
                if (target.kind === 'slot' && ['fontFamily', 'fontSize', 'fontWeight', 'fontStyle', 'textDecoration', 'textAlign', 'lineHeight', 'letterSpacing', 'color'].includes(name))
                    selectors += ',' + selector + ' *';
                if (target.kind === 'slot' && name === 'textAlign') {
                    const alignment = { left: 'flex-start', center: 'center', right: 'flex-end', justify: 'space-between' }[value];
                    appendRule(document, 'schedule-canvas-' + key + '-alignment', selector + ' .schedule-time',
                        ['justify-content:' + alignment + '!important']);
                }
                if (name === 'color' && (target.kind === 'global' || target.variant?.startsWith('radial-')))
                    declarations.push('--radial-label:' + value + '!important');
                appendRule(document, 'schedule-canvas-' + key + '-' + name.toLowerCase(), selectors, declarations);
                if (target.kind === 'slot' && target.variant === 'radial-segment' && name === 'backgroundColor') {
                    const states = scope === 'state' && target.state ? [target.state] : Object.keys(LABELS);
                    appendRule(document, 'schedule-canvas-radial-palette-' + key, 'body', states.map(state => '--radial-' + state + ':' + value));
                }
            }
        }
        return serialize(document);
    }

    const ACTIONS = ['remove', 'duplicate', 'up', 'down', 'text'];
    // Structural edits of the author's own markup. The generated schedule and every
    // element around its {{schedule}} field stay in place, so the result remains valid.
    function edit(source, target, action, existingDocument) {
        if (!ACTIONS.includes(action)) throw new Error('Невідома дія.');
        const document = existingDocument || parse(source);
        let element = null;
        if (target) {
            element = ['text', 'block'].includes(target.kind) ? nodeAt(document, target.path) : null;
            if (!element || element === document.body || element.localName !== target.tag)
                throw new Error('Цей елемент змінився. Виберіть його ще раз.');
        } else if (action !== 'text') throw new Error('Спочатку виберіть елемент на макеті.');
        const fixed = Boolean(element?.textContent.includes('{{schedule}}'));
        let result = null;
        if (action === 'remove') {
            if (fixed) throw new Error('Цей блок містить графік, тому його не можна видалити.');
            element.remove();
        } else if (action === 'duplicate') {
            if (fixed) throw new Error('Блок із графіком може бути лише один.');
            result = element.cloneNode(true);
            for (const node of [result, ...result.querySelectorAll('[id]')]) node.removeAttribute('id');
            element.after(result);
        } else if (action === 'up' || action === 'down') {
            if (!canReorder(element)) throw new Error('Цей елемент не можна переміщувати окремо.');
            const sibling = action === 'up' ? element.previousElementSibling : element.nextElementSibling;
            if (!sibling || !canReorder(sibling)) throw new Error('Елемент уже на краю свого блока.');
            if (action === 'up') sibling.before(element); else sibling.after(element);
            result = element;
        } else {
            result = document.createElement('p');
            result.textContent = 'Новий напис';
            // A paragraph cannot sit inside another paragraph, a heading or between table cells:
            // climb to the nearest place where it is valid HTML, so the bot can read the template.
            let anchor = element;
            while (anchor?.parentElement && anchor.parentElement !== document.documentElement
                && (/^(td|th|tr|thead|tbody|tfoot|colgroup|col|caption|li)$/.test(anchor.localName)
                    || !/^(body|main|section|article|div|header|footer|td|th|li)$/.test(anchor.parentElement.localName)))
                anchor = anchor.parentElement;
            if (anchor) anchor.after(result);
            else (document.querySelector('main') || document.body).append(result);
        }
        return { html: serialize(document), path: result ? pathOf(result, document.body) : null, tag: result?.localName || null };
    }

    // Finds the element's own markup in the source text. Serialized and written HTML can
    // differ in details, so fall back from the whole element to just its opening tag.
    function sourceRange(source, target) {
        const document = parse(source), element = nodeAt(document, target?.path);
        if (!element || element === document.body) return null;
        const peers = [...document.body.querySelectorAll(element.localName)];
        const opening = node => { const html = node.cloneNode(false).outerHTML, end = html.lastIndexOf('</'); return end > 0 ? html.slice(0, end) : html; };
        for (const markup of [node => node.outerHTML, opening]) {
            const html = markup(element);
            let index = -1, found = true;
            for (let count = peers.filter(node => markup(node) === html).indexOf(element); count >= 0 && found; count--) {
                index = source.indexOf(html, index + 1);
                found = index >= 0;
            }
            if (found) return { start: index, end: index + html.length };
        }
        return null;
    }

    function colorHex(value, fallback) {
        const rgb = /^rgba?\(\s*(\d+)[,\s]+(\d+)[,\s]+(\d+)(?:\s*[,/]\s*([\d.]+))?\s*\)/i.exec(value || '');
        if (rgb) return rgb[4] === '0' ? fallback : '#' + rgb.slice(1, 4).map(number => Number(number).toString(16).padStart(2, '0')).join('');
        return /^#[0-9a-f]{6}$/i.test(value || '') ? value : fallback;
    }
    function fontName(value) {
        if (/verdana/i.test(value)) return 'verdana';
        if (/georgia/i.test(value)) return 'georgia';
        if (/courier/i.test(value)) return 'courier';
        if (/monospace/i.test(value)) return 'monospace';
        return /^"?arial"?(?:[,\s]|$)/i.test(value) ? 'arial' : 'system';
    }
    function properties(element, frame, target) {
        const style = frame.contentWindow.getComputedStyle(element);
        const isSlot = (!target || target.kind === 'slot') && SLOT_CLASSES.some(name => element.classList.contains(name));
        const label = (isSlot ? element.querySelector?.('.schedule-time,.interval-range,.segment-label,.hour-label') : null) || element;
        const textStyle = frame.contentWindow.getComputedStyle(label);
        const size = parseFloat(textStyle.fontSize) || 16;
        const svg = element.namespaceURI === 'http://www.w3.org/2000/svg';
        const layout = element.closest?.('.schedule-grid,.schedule-mosaic,.daypart-grid,.schedule-intervals,.timeline-hours,.schedule-table');
        const layoutStyle = layout ? frame.contentWindow.getComputedStyle(layout) : style;
        return { fontFamily: fontName(textStyle.fontFamily), fontSize: size,
            fontWeight: textStyle.fontWeight === 'normal' ? '400' : textStyle.fontWeight === 'bold' ? '700' : textStyle.fontWeight,
            fontStyle: textStyle.fontStyle === 'italic' ? 'italic' : 'normal',
            textDecoration: (textStyle.textDecorationLine || textStyle.textDecoration || '').includes('underline') ? 'underline' : 'none',
            textAlign: ['left', 'center', 'right', 'justify'].includes(textStyle.textAlign) ? textStyle.textAlign : 'left',
            lineHeight: textStyle.lineHeight === 'normal' ? 1.2 : Math.round(parseFloat(textStyle.lineHeight) / size * 100) / 100,
            letterSpacing: parseFloat(textStyle.letterSpacing) || 0, color: colorHex(svg ? textStyle.fill : textStyle.color, '#18293f'),
            backgroundColor: colorHex(svg ? style.fill : style.backgroundColor, '#ffffff'), width: Math.round(parseFloat(style.width) || element.getBoundingClientRect().width),
            height: Math.round(parseFloat(style.height) || element.getBoundingClientRect().height),
            borderRadius: parseFloat(style.borderTopLeftRadius) || 0, padding: parseFloat(style.paddingTop) || 0,
            marginTop: parseFloat(style.marginTop) || 0, marginBottom: parseFloat(style.marginBottom) || 0,
            gap: parseFloat(layout?.classList.contains('schedule-table') ? layoutStyle.borderSpacing : layoutStyle.gap) || 0 };
    }

    const BLOCK_LABELS = { header: 'Шапка', footer: 'Нижній блок', hr: 'Лінія', table: 'Таблиця', ul: 'Список', ol: 'Список', br: 'Перенос рядка' };
    const FLOW_TAGS = /^(main|section|article|div|header|footer|aside|nav|p|h[1-6]|ul|ol|hr|blockquote|figure)$/;
    const FLOW_PARENTS = /^(body|main|section|article|div|header|footer|aside|nav|li|td|th|blockquote|figure)$/;
    const IDENTITY = '__templateCanvasIdentity'; // A JS property, never an attribute in saved HTML.
    function canReorder(element) {
        if (!element?.parentElement) return false;
        if (element.localName === 'li') return /^(ul|ol)$/.test(element.parentElement.localName);
        return FLOW_TAGS.test(element.localName) && FLOW_PARENTS.test(element.parentElement.localName);
    }
    function declarations(style) {
        return String(style || '').split(';').map(part => part.trim()).filter(Boolean);
    }
    function declarationName(part) { return part.slice(0, part.indexOf(':')).trim().toLowerCase(); }
    function restoreDeclaration(current, original, name) {
        const before = declarations(original), after = declarations(current).filter(part => declarationName(part) !== name);
        // Keep duplicate author declarations on their original side of a shorthand.
        // Other edited properties keep their new values and are never restored wholesale.
        before.forEach((part, index) => {
            if (declarationName(part) !== name) return;
            const nextNames = before.slice(index + 1).filter(value => declarationName(value) !== name).map(declarationName);
            const next = nextNames.map(nextName => after.findIndex(value => declarationName(value) === nextName)).find(position => position >= 0);
            after.splice(next ?? after.length, 0, part);
        });
        return after.length ? after.join('; ') + ';' : '';
    }
    function textFragments(element) {
        return [...element.childNodes].flatMap((node, index) => node.nodeType === 3 && (node.textContent.trim() || !element.children.length)
            ? [{ index, text: node.textContent }] : []);
    }
    function backgroundKind(style, mixed = false) {
        if (mixed) return 'mixed';
        if (style?.backgroundImage && style.backgroundImage !== 'none') return 'complex';
        const color = style?.backgroundColor || '';
        if (/url\(/i.test(color)) return 'complex';
        const alpha = /^rgba\([^)]*[,/]\s*([\d.]+)(%)?\s*\)$/i.exec(color);
        const opacity = alpha ? Number(alpha[1]) / (alpha[2] ? 100 : 1) : null;
        if (!color || color === 'transparent' || opacity === 0) return 'transparent';
        return opacity !== null && opacity < 1 ? 'complex' : 'solid';
    }
    const HANDLES = [['e', 'ew-resize'], ['s', 'ns-resize'], ['se', 'nwse-resize']];
    const TOOLBAR = [['up', '↑', 'Перемістити вище'], ['down', '↓', 'Перемістити нижче'], ['duplicate', '⧉', 'Дублювати'], ['remove', '🗑', 'Видалити (Delete)']];

    function create({ document = global.document, getFrame, getSource, getRevision = () => getSource(), onChange,
        onSelect = () => {}, onClear = () => {}, onError = () => {}, onStructureChange = () => {} }) {
        let selected = null, surface = null, outline = null, hover = null, toolbar = null, canvas = null, bounds = null, destroyed = false;
        let prepared = null, nextRevision = 0, parsedSource = null, hoverFrame = 0, handles = [], drag = null, draggedAt = 0, wantGlobal = false;
        const preparedSources = new Map();
        let model = null, identitySequence = 0, lineage = 1, journal = {}, selectionOrigin = 'refresh';
        const copy = value => value == null ? value : JSON.parse(JSON.stringify(value));
        function indexDocument(child, previous = []) {
            const byPath = new Map(previous.map(entry => [entry.path, entry]));
            return [child.body, ...child.body.querySelectorAll('*')].map(element => {
                const path = pathOf(element, child.body), old = byPath.get(path);
                const id = element[IDENTITY] || (old?.tag === element.localName ? old.id : null) || 'node-' + lineage + '-' + (++identitySequence);
                element[IDENTITY] = id;
                return { id, path, tag: element.localName };
            });
        }
        function ensureModel() {
            const source = getSource();
            if (model?.source === source) return model;
            const child = parse(source), nodes = [child.body, ...child.body.querySelectorAll('*')];
            // Global design controls change head CSS without starting a new document lineage.
            // Only an unchanged body tree can safely retain identities by path.
            const compatible = model && nodes.length === model.entries.length && nodes.every((element, index) =>
                model.entries[index].path === pathOf(element, child.body) && model.entries[index].tag === element.localName);
            if (model && !compatible) { journal = {}; selected = null; lineage++; }
            if (compatible) {
                // A global control may intentionally replace a canvas-owned rule. Once it
                // removes that override, its old reset button must not resurrect it later.
                journal = Object.fromEntries(Object.entries(journal).filter(([, original]) => original.type !== 'rules' ||
                    !original.rules.some(rule => model.document.getElementById(rule.id)?.localName === 'style' && !child.getElementById(rule.id))));
            }
            model = { source, document: child, entries: indexDocument(child, compatible ? model.entries : []) };
            return model;
        }
        function workingDocument() {
            const current = ensureModel(), child = parse(current.source);
            for (const entry of current.entries) { const node = nodeAt(child, entry.path); if (node?.localName === entry.tag) node[IDENTITY] = entry.id; }
            return child;
        }
        function entryById(id) { return ensureModel().entries.find(entry => entry.id === id); }
        function captureState() {
            const current = ensureModel();
            return copy({ source: current.source, entries: current.entries, journal, selected, identitySequence, lineage });
        }
        function restoreState(snapshot) {
            cancelGesture();
            if (!snapshot || snapshot.source !== getSource() || !Array.isArray(snapshot.entries)) { resetLineage(); return false; }
            lineage = snapshot.lineage || lineage; identitySequence = Math.max(identitySequence, snapshot.identitySequence || 0);
            const child = parse(snapshot.source);
            model = { source: snapshot.source, document: child, entries: indexDocument(child, snapshot.entries) };
            journal = copy(snapshot.journal || {}); selected = copy(snapshot.selected); parsedSource = null;
            return true;
        }
        function resetLineage() {
            cancelGesture(); model = null; journal = {}; selected = null; identitySequence = 0; lineage++;
            parsedSource = null; onClear();
        }
        function commit(child, nextSelection, nextJournal = journal, historyGroup = null) {
            const previousCanvasState = captureState(), next = serialize(child);
            if (next === serialize(ensureModel().document)) return false;
            const entries = indexDocument(child);
            if (onChange(next, { canvasEdit: true, historyGroup, previousCanvasState }) === false) return false;
            model = { source: next, document: child, entries }; journal = nextJournal; parsedSource = null;
            selected = nextSelection;
            if (selected?.id && ['text', 'block'].includes(selected.kind)) {
                const entry = entries.find(item => item.id === (selected.generated ? selected.id.slice(10) : selected.id));
                selected = entry ? { ...selected, path: entry.path, tag: entry.tag } : null;
            }
            // The parent records Undo before this point and refreshes navigation after it.
            onStructureChange(); refresh(); return true;
        }
        function prepareCurrent(source) {
            if (prepared?.source === source) return prepared.html;
            const child = parse(prepare(source)), revision = String(++nextRevision);
            child.body.setAttribute('data-template-revision', revision);
            const html = serialize(child);
            preparedSources.set(revision, source);
            if (preparedSources.size > 12) preparedSources.delete(preparedSources.keys().next().value);
            prepared = { source, html };
            return html;
        }
        // Hover hit-testing asks this on every frame; validate and parse a given source only once.
        let normalizedSource = null;
        function isCurrent(child) {
            try {
                const raw = getSource();
                if (normalizedSource?.raw !== raw)
                    normalizedSource = { raw, source: global.ScheduleTemplateCore ? global.ScheduleTemplateCore.normalize(raw) : raw };
                return preparedSources.get(child.body.getAttribute('data-template-revision')) === normalizedSource.source;
            } catch { return false; }
        }
        function frameDocument() {
            try { const frame = getFrame(); return frame?.contentDocument?.body ? { frame, child: frame.contentDocument } : null; }
            catch { return null; }
        }
        // Hover and click hit-testing read the same source repeatedly; parse it once.
        function sourceDocument() {
            return ensureModel().document;
        }
        function sourceTarget(path, allowEmpty = false, kind = 'text') {
            const source = sourceDocument(), element = nodeAt(source, path);
            if (!element || element === source.body) return null;
            const fixed = element.textContent.includes('{{schedule}}');
            const structure = { id: element[IDENTITY], parentId: element.parentElement === source.body ? null : element.parentElement?.[IDENTITY],
                path, tag: element.localName, canDelete: !fixed, canDuplicate: !fixed, canReorder: canReorder(element),
                canMoveUp: canReorder(element) && canReorder(element.previousElementSibling),
                canMoveDown: canReorder(element) && canReorder(element.nextElementSibling) };
            if (kind === 'block') return { kind: 'block', key: 'block:' + path, ...structure,
                label: fixed ? 'Блок із графіком' : BLOCK_LABELS[element.localName] || 'Блок', text: '', canEditText: false,
                canEditDimensions: true, canEditBackground: true, canEditTypography: !fixed };
            if (!editableText(element, allowEmpty)) return null;
            return { kind: 'text', key: 'text:' + structure.id, ...structure,
                label: /^h[1-6]$/.test(element.localName) ? 'Заголовок' : 'Напис', text: captionText(element),
                textFragments: textFragments(element), richText: element.children.length > 0 || textFragments(element).length > 1,
                canEditText: element.children.length === 0 };
        }
        function getStructure() {
            const source = sourceDocument();
            function visit(element, parentId = null) {
                if (/^(style|script|link|meta|template|br)$/.test(element.localName)) return null;
                const target = sourceTarget(pathOf(element, source.body), true) || sourceTarget(pathOf(element, source.body), true, 'block');
                if (!target) return null;
                target.parentId = parentId;
                const title = (target.text || '').replace(/\}\}\s+\{\{/g, '}} · {{').replace(/\{\{[^}]*\}\}/g, token => global.TemplateFieldTags?.caption?.(token) || '…')
                    .replace(/\s+/g, ' ').trim().slice(0, 64);
                const label = title && target.kind === 'text' && target.text.startsWith('{{') && target.label === 'Напис'
                    ? title : target.label + (title ? ': ' + title : '');
                const item = { id: target.id, label, kind: target.kind,
                    parentId, canSelect: true, canReorder: target.canReorder, siblingIndex: [...element.parentElement.children].indexOf(element), target, children: [] };
                // The runtime schedule is one protected semantic group, never its thousands of cells.
                for (const child of element.childNodes) {
                    if (child.nodeType === 3 && /\{\{\s*schedule\s*\}\}/i.test(child.textContent)) {
                        item.children.push({ id: 'generated:' + item.id, parentId: item.id, label: 'Графік (автоматичні дані)',
                            kind: 'generated', generated: true, canSelect: true, canReorder: false, children: [],
                            target: { ...target, id: 'generated:' + item.id, parentId: item.id, generated: true, canDelete: false,
                                canDuplicate: false, canReorder: false, canMoveUp: false, canMoveDown: false } });
                    } else if (child.nodeType === 1) {
                        const nested = visit(child, item.id); if (nested) item.children.push(nested);
                    }
                }
                return item;
            }
            return [...source.body.children].map(element => visit(element)).filter(Boolean);
        }
        function selectionById(id) {
            if (typeof id !== 'string') return null;
            if (id.startsWith('generated:')) {
                const owner = entryById(id.slice(10));
                const target = owner && sourceTarget(owner.path, true, 'block');
                return target && { ...target, id, parentId: owner.id, generated: true, canDelete: false, canDuplicate: false,
                    canReorder: false, canMoveUp: false, canMoveDown: false };
            }
            const entry = entryById(id);
            return entry && (sourceTarget(entry.path, true) || sourceTarget(entry.path, true, 'block'));
        }
        function selectById(id) {
            cancelGesture();
            const target = selectionById(id); if (!target) return false;
            selected = target; selectionOrigin = 'navigation';
            const current = frameDocument(), element = current && isCurrent(current.child) && elementFor(target, current.child);
            if (element) { ensureSurface(current.frame); notify(target, element, current.frame, 'navigation'); }
            else onSelect(enrich(target), { origin: 'navigation' });
            return true;
        }
        function selectParent() { return selected?.parentId ? selectById(selected.parentId) : false; }
        function pick(element) {
            if (!element) return null;
            let block = null;
            for (let current = element; current && current.localName !== 'body'; current = current.parentElement) {
                const variant = SLOT_CLASSES.find(name => current.classList.contains(name));
                if (variant) {
                    const state = [...current.classList].map(name => /^schedule-state-(yes|no|maybe|unknown|first|second|mfirst|msecond|nmfirst|nmsecond)$/.exec(name)?.[1]).find(Boolean) || null;
                    return { kind: 'slot', key: 'slot:' + variant + ':' + (state || 'all'), variant,
                        label: variant === 'schedule-interval' ? 'Інтервали графіка' : variant === 'radial-segment' ? 'Сектори графіка' : 'Погодинні слоти',
                        text: '', canEditText: false, canEditDimensions: variant !== 'radial-segment', canEditBackground: false,
                        state, stateLabel: LABELS[state] || '', scope: 'all' };
                }
                const path = current.getAttribute(MARKER);
                if (path !== null) {
                    const target = sourceTarget(path); if (target) return target;
                    if (block === null) block = path;
                }
                const generated = GENERATED_TEXT.find(name => current.classList.contains(name));
                if (generated) {
                    const [label, canEditDimensions, canEditBackground] = GENERATED_LABELS[generated] || ['Підписи графіка', false, false];
                    return { kind: 'slot', key: 'slot:' + generated, variant: generated,
                        label, text: '', canEditText: false, canEditDimensions, canEditBackground, state: null, scope: 'all' };
                }
            }
            // Anything else the author wrote (a wrapper, a line, an empty block) is still
            // selectable, so it can be recoloured, moved or deleted.
            return block === null ? null : sourceTarget(block, true, 'block');
        }
        function elementFor(target, child) {
            if (target.kind === 'global') return child.body;
            if (target.kind === 'text' || target.kind === 'block') return child.querySelector('[' + MARKER + '="' + target.path + '"]');
            if (target.anchor) {
                const element = nodeAt(child, target.anchor.path);
                return element && element.classList.contains(target.variant) &&
                    (!target.state || element.classList.contains('schedule-state-' + target.state)) &&
                    element.textContent === target.anchor.text ? element : null;
            }
            return null;
        }
        function place(box, element, frame) {
            const rect = element.getBoundingClientRect(), frameRect = frame.getBoundingClientRect();
            const scaleX = frameRect.width / (frame.offsetWidth || frame.clientWidth || frameRect.width);
            const scaleY = frameRect.height / (frame.offsetHeight || frame.clientHeight || frameRect.height);
            const area = { left: Math.max(0, rect.left * scaleX), top: Math.max(0, rect.top * scaleY),
                width: Math.max(1, rect.width * scaleX), height: Math.max(1, rect.height * scaleY) };
            Object.assign(box.style, { left: area.left + 'px', top: area.top + 'px', width: area.width + 'px', height: area.height + 'px' });
            box.hidden = false;
            return area;
        }
        function draw(element, frame) {
            if (!outline) return;
            if (hover) hover.hidden = true;
            const structural = Boolean(selected && ['text', 'block'].includes(selected.kind));
            if (toolbar) toolbar.hidden = !structural || !element;
            if (element && selected?.kind === 'global') {
                // The whole canvas is framed, so the choice is visible on the canvas too.
                Object.assign(outline.style, { left: '0', top: '0', width: '100%', height: '100%' });
                outline.hidden = false; hideHandles(); return;
            }
            if (!element) { outline.hidden = true; hideHandles(); return; }
            const area = place(outline, element, frame);
            // Drag the right edge, the bottom edge or the corner to resize.
            const resizable = selected.canEditDimensions !== false;
            // An element as wide as the canvas would have its edge handles cut in half; keep them inside.
            for (const handle of handles) {
                const mode = handle.getAttribute('data-canvas-handle');
                const size = parseFloat(handle.style.width) || 24;
                const maxX = Math.max(0, (surface?.clientWidth || Infinity) - size), maxY = Math.max(0, (surface?.clientHeight || Infinity) - size);
                handle.hidden = !resizable;
                Object.assign(handle.style, { left: Math.max(0, Math.min(maxX, area.left + (mode === 's' ? area.width / 2 : area.width) - size / 2)) + 'px',
                    top: Math.max(0, Math.min(maxY, area.top + (mode === 'e' ? area.height / 2 : area.height) - size / 2)) + 'px' });
            }
            if (!structural || !toolbar) return;
            const enabled = { up: selected.canMoveUp, down: selected.canMoveDown, duplicate: selected.canDuplicate, remove: selected.canDelete };
            for (const button of toolbar.children) button.disabled = !enabled[button.getAttribute('data-canvas-action')];
            const width = toolbar.offsetWidth || 164, height = toolbar.offsetHeight || 38, limit = surface.clientWidth || width;
            const bottom = surface.clientHeight || Infinity;
            // Above the element, else below it; a block that fills the canvas gets the toolbar inside its top edge,
            // where the canvas cannot clip it.
            const above = area.top >= height + 4, below = area.top + area.height + 4 + height <= bottom;
            const left = above || below ? area.left : area.left + 6;
            Object.assign(toolbar.style, { left: Math.max(0, Math.min(left, limit - width)) + 'px',
                top: (above ? area.top - height - 4 : below ? area.top + area.height + 4 : area.top + 6) + 'px' });
        }
        function journalKey(target, name) {
            const owner = target.kind === 'slot' ? [target.id || '', target.variant, target.scope === 'state' ? target.state : 'all'].join(':') : target.id || target.key;
            return owner + ':' + (target.scope || '') + ':' + name;
        }
        function ruleIds(target, name) {
            const key = target.kind === 'global' ? 'global' : target.variant + '-' + (target.scope === 'state' && target.state ? target.state : 'all');
            const ids = ['schedule-canvas-' + key + '-' + name.toLowerCase()];
            if (target.kind === 'global' && name === 'color') ids.push('schedule-editor-text');
            if (name === 'gap' && target.kind === 'slot') ids.push('schedule-canvas-table-gap');
            const keys = [key];
            if (target.kind === 'slot' && target.scope === 'all') keys.push(...Object.keys(LABELS).map(state => target.variant + '-' + state));
            for (const item of keys) {
                ids.push('schedule-canvas-' + item + '-' + name.toLowerCase());
                if (name === 'textAlign') ids.push('schedule-canvas-' + item + '-alignment');
                if (name === 'backgroundColor') ids.push('schedule-canvas-radial-palette-' + item);
            }
            return [...new Set(ids)];
        }
        function baseline(child, target, name) {
            if (['text', 'block'].includes(target.kind)) {
                const node = nodeAt(child, target.path);
                return { type: 'inline', style: node.getAttribute('style') };
            }
            return { type: 'rules', rules: ruleIds(target, name).map(id => {
                const node = child.getElementById(id);
                return { id, text: node?.localName === 'style' ? node.textContent : null,
                    index: node?.localName === 'style' ? [...child.head.children].indexOf(node) : -1 };
            }) };
        }
        function resetProperty(child, target, name, original) {
            if (original.type === 'inline') {
                const node = nodeAt(child, target.path), style = restoreDeclaration(node.getAttribute('style'), original.style, CSS_NAMES[name]);
                if (style || original.style !== null) node.setAttribute('style', style); else node.removeAttribute('style');
            } else {
                for (const rule of original.rules) removeRule(child, rule.id);
                for (const rule of original.rules.filter(item => item.text !== null).sort((a, b) => a.index - b.index)) {
                    const style = child.createElement('style'); style.id = rule.id; style.textContent = rule.text;
                    child.head.insertBefore(style, child.head.children[rule.index] || null);
                }
            }
        }
        function enrich(target, element, frame) {
            const source = sourceDocument(), own = ['text', 'block'].includes(target.kind) ? nodeAt(source, target.path) : null;
            const result = { ...target, resettableProperties: Object.keys(CSS_NAMES).filter(name => Object.hasOwn(journal, journalKey(target, name))),
                dimensionModes: {} };
            for (const name of ['width', 'height']) {
                const inline = own?.style?.[name];
                const key = target.kind === 'global' ? 'global' : target.variant + '-' + (target.scope === 'state' && target.state ? target.state : 'all');
                const rule = source.getElementById('schedule-canvas-' + key + '-' + name)?.textContent || '';
                let computed = null;
                try { computed = element?.computedStyleMap?.().get(name)?.toString(); } catch { /* Typed OM is optional; explicit source overrides remain authoritative. */ }
                const declared = inline || /(?:^|[;{])\s*(?:width|height)\s*:\s*([^;!}]+)/.exec(rule)?.[1]?.trim();
                result.dimensionModes[name] = computed ? computed === 'auto' ? 'auto' : 'fixed' : declared ? declared === 'auto' ? 'auto' : 'fixed' : 'auto';
            }
            const mixed = target.kind === 'slot' && (target.scope !== 'state' && SLOT_CLASSES.includes(target.variant) || MIXED_STATES.includes(target.state));
            const style = element && frame?.contentWindow.getComputedStyle(element);
            const kind = backgroundKind(element?.namespaceURI === 'http://www.w3.org/2000/svg'
                ? { backgroundColor: style?.fill } : style, mixed);
            const complex = kind === 'complex';
            result.backgroundInfo = { kind,
                description: mixed || complex ? 'Складений фон. Змініть базові кольори у палітрі графіка.' : undefined };
            result.canEditBackground = target.canEditBackground !== false && !mixed && !complex;
            // State scope for a solid slot is editable even if its default all-slot scope was protected.
            if (target.kind === 'slot' && SLOT_CLASSES.includes(target.variant)) result.canEditBackground = !mixed && !complex;
            if (element && frame) result.properties = properties(element, frame, target);
            return result;
        }
        function notify(target, element, frame, origin = 'refresh') {
            selected = enrich(target, element, frame);
            draw(element, frame); onSelect(selected, { origin });
        }
        function locate(event) {
            const current = frameDocument(); if (!current || !isCurrent(current.child)) return null;
            const rect = current.frame.getBoundingClientRect();
            if (!rect.width || !rect.height) return null;
            const x = (event.clientX - rect.left) * (current.frame.offsetWidth || current.frame.clientWidth) / rect.width;
            const y = (event.clientY - rect.top) * (current.frame.offsetHeight || current.frame.clientHeight) / rect.height;
            const hit = current.child.elementFromPoint(x, y), target = pick(hit);
            const element = !target ? null : target.kind === 'slot' ? hit.closest('.' + target.variant) : elementFor(target, current.child);
            if (target?.kind === 'slot' && element) {
                target.anchor = { path: pathOf(element, current.child.body), text: element.textContent };
                // Navigate from a runtime cell back to the protected source schedule group.
                for (let ancestor = element.parentElement; ancestor && ancestor !== current.child.body; ancestor = ancestor.parentElement) {
                    const path = ancestor.getAttribute(MARKER), owner = path !== null && sourceTarget(path, true, 'block');
                    if (owner) { target.id = 'generated:' + owner.id; target.parentId = owner.id; break; }
                }
            }
            return { ...current, target: element ? target : null, element };
        }
        function hideHandles() { for (const handle of handles) handle.hidden = true; }
        function grab(event) {
            if (!selected || event.button !== 0 || event.isPrimary === false || selected.canEditDimensions === false) return;
            cancelGesture();
            const current = frameDocument(); if (!current || !isCurrent(current.child)) return;
            event.preventDefault(); event.stopPropagation();
            const rect = current.frame.getBoundingClientRect(), handle = event.currentTarget;
            drag = { handle, mode: handle.getAttribute('data-canvas-handle'), x: event.clientX, y: event.clientY,
                scale: rect.width / (current.frame.offsetWidth || current.frame.clientWidth || rect.width) || 1,
                width: selected.properties.width, height: selected.properties.height, pending: null, queued: false,
                pointerId: event.pointerId, source: getSource(), revision: getRevision(), target: copy(selected), current,
                head: current.child.head.innerHTML,
                styles: [current.child.body, ...current.child.body.querySelectorAll('[style]')].map(node => [node, node.getAttribute('style')]),
                selectedStyle: elementFor(selected, current.child)?.getAttribute('style') ?? null };
            try {
                if (typeof handle.setPointerCapture !== 'function') { drag = null; return; }
                handle.setPointerCapture(event.pointerId);
            } catch { drag = null; return; } // Numeric fields and keyboard handles remain available.
            handle.addEventListener('pointermove', resize); handle.addEventListener('pointerup', release);
            handle.addEventListener('pointercancel', cancelPointer); handle.addEventListener('lostpointercapture', cancelPointer);
            document.addEventListener('keydown', gestureKey);
        }
        function validGesture(active = drag) { return active && getSource() === active.source && getRevision() === active.revision; }
        function restorePreview(active) {
            active.current.child.head.innerHTML = active.head;
            for (const [node, style] of active.styles) {
                if (style === null) node.removeAttribute('style'); else node.setAttribute('style', style);
            }
            const node = elementFor(active.target, active.current.child);
            if (node) { if (active.selectedStyle === null) node.removeAttribute('style'); else node.setAttribute('style', active.selectedStyle); }
        }
        function cleanupGesture() {
            const active = drag; if (!active) return null;
            drag = null; draggedAt = Date.now();
            active.handle.removeEventListener('pointermove', resize); active.handle.removeEventListener('pointerup', release);
            active.handle.removeEventListener('pointercancel', cancelPointer); active.handle.removeEventListener('lostpointercapture', cancelPointer);
            document.removeEventListener('keydown', gestureKey);
            try { if (active.handle.hasPointerCapture?.(active.pointerId)) active.handle.releasePointerCapture(active.pointerId); } catch { /* Already released by the browser. */ }
            restorePreview(active); return active;
        }
        function cancelGesture() {
            if (!drag) return false;
            cleanupGesture(); refresh(); return true;
        }
        function cancelPointer(event) { if (drag && event.pointerId === drag.pointerId) cancelGesture(); }
        function gestureKey(event) { if (event.key === 'Escape' && drag) { event.preventDefault(); event.stopPropagation(); cancelGesture(); } }
        function resize(event) {
            if (!drag || event.pointerId !== drag.pointerId) return;
            if (!validGesture()) { cancelGesture(); return; }
            const size = (start, delta, maximum) => Math.max(8, Math.min(maximum, Math.round(start + delta / drag.scale)));
            drag.pending = {};
            // A corner handle changes only the side the pointer has actually moved along, so a
            // sideways drag never rewrites the height of a tall block.
            const dx = event.clientX - drag.x, dy = event.clientY - drag.y;
            if (!drag.started && Math.hypot(dx, dy) < 4) return;
            drag.started = true; event.preventDefault();
            drag.movedX ||= dx !== 0; drag.movedY ||= dy !== 0;
            if (drag.mode === 'e' || drag.mode !== 's' && drag.movedX) drag.pending.width = size(drag.width, dx, 4096);
            if (drag.mode === 's' || drag.mode !== 'e' && drag.movedY) drag.pending.height = size(drag.height, dy, 4096);
            if (!Object.keys(drag.pending).length) { drag.pending = null; return; }
            if (drag.queued) return;
            drag.queued = true;
            const active = drag;
            (global.requestAnimationFrame || (callback => callback()))(() => {
                if (drag !== active) return;
                drag.queued = false;
                if (!validGesture()) { cancelGesture(); return; }
                try {
                    if (drag.pending) {
                        apply(drag.source, drag.target, drag.pending, drag.current.child);
                        const element = elementFor(drag.target, drag.current.child); if (element) draw(element, drag.current.frame);
                    }
                } catch (error) { cancelGesture(); onError(error); }
            });
        }
        function release(event) {
            if (!drag || event.pointerId !== drag.pointerId) return;
            const valid = validGesture(), active = cleanupGesture();
            const patch = Object.fromEntries(Object.entries(active.pending || {}).filter(([name, value]) => value !== active[name]));
            try { if (valid && Object.keys(patch).length && selected) change(patch, { historyGroup: null }); else refresh(); } catch (error) { refresh(); onError(error); }
        }
        function handleKey(event) {
            if (!selected || !['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown'].includes(event.key)) return;
            event.preventDefault(); event.stopPropagation();
            const mode = event.currentTarget.getAttribute('data-canvas-handle'), horizontal = /Left|Right/.test(event.key);
            if (horizontal && mode === 's' || !horizontal && mode === 'e') return;
            const name = horizontal ? 'width' : 'height', sign = /Left|Up/.test(event.key) ? -1 : 1;
            try { change({ [name]: Math.max(8, Math.min(4096, selected.properties[name] + sign * (event.shiftKey ? 10 : 1))) }, { historyGroup: null }); }
            catch (error) { onError(error); }
        }
        function click(event) {
            if (event.button !== undefined && event.button !== 0) return;
            // The click that ends a resize must not pick whatever lies under the pointer.
            if (event.target?.closest?.('[data-canvas-handle]') || Date.now() - draggedAt < 300) return;
            const found = locate(event); if (!found) return;
            wantGlobal = false;
            if (found.target) { cancelGesture(); notify(found.target, found.element, found.frame, 'canvas'); }
            else clear();
        }
        function move(event) {
            if (hoverFrame || !hover) return;
            const point = { clientX: event.clientX, clientY: event.clientY };
            const schedule = global.requestAnimationFrame || (callback => { callback(); return 0; });
            hoverFrame = 1;
            schedule(() => {
                hoverFrame = 0;
                if (destroyed || !hover) return;
                let found = null;
                try { found = locate(point); } catch { found = null; }
                if (!found?.target || found.target.key === selected?.key) { hover.hidden = true; return; }
                place(hover, found.element, found.frame);
            });
        }
        function leave() { if (hover) hover.hidden = true; }
        function press(event) {
            event.stopPropagation();
            const button = event.target?.closest?.('[data-canvas-action]');
            if (button && !button.disabled) act(button.getAttribute('data-canvas-action'));
        }
        function removeSurface() {
            if (!surface) return;
            cleanupGesture();
            surface.removeEventListener('click', click); surface.removeEventListener('mousemove', move);
            surface.removeEventListener('mouseleave', leave); toolbar?.removeEventListener('click', press);
            for (const handle of handles) { handle.removeEventListener('pointerdown', grab); handle.removeEventListener('keydown', handleKey); }
            handles = []; drag = null;
            surface.remove();
        }
        function ensureSurface(frame) {
            if (canvas === frame.parentElement && surface) return;
            removeSurface();
            canvas = frame.parentElement;
            if (!canvas) return;
            // WebKit suppresses callbacks attached to a sandboxed child when scripts are
            // disabled. Hit-test from the trusted parent instead; keep touch scrolling native.
            surface = document.createElement('div'); surface.className = 'template-canvas-hit-surface';
            surface.setAttribute('aria-label', 'Вибрати напис, блок або слот на макеті');
            Object.assign(surface.style, { position: 'absolute', inset: '0', zIndex: '2', cursor: 'pointer',
                background: 'transparent', touchAction: 'pan-x pan-y pinch-zoom', overflow: 'hidden' });
            const box = (name, border) => {
                const node = document.createElement('div'); node.className = name; node.hidden = true;
                node.setAttribute('aria-hidden', 'true');
                Object.assign(node.style, { position: 'absolute', boxSizing: 'border-box', border, borderRadius: '3px', pointerEvents: 'none' });
                return node;
            };
            // What the bot photographs: the [data-schedule-container] box, or the body without one.
            // Everything outside this frame is page background that never reaches the image.
            bounds = box('template-canvas-bounds', '2px dashed #0f766e');
            bounds.style.borderRadius = '0';
            hover = box('template-canvas-hover', '1px dashed #3488ff');
            outline = box('template-canvas-selection', '2px solid #3488ff');
            toolbar = document.createElement('div'); toolbar.className = 'template-canvas-toolbar'; toolbar.hidden = true;
            toolbar.setAttribute('role', 'toolbar'); toolbar.setAttribute('aria-label', 'Дії з вибраним елементом');
            Object.assign(toolbar.style, { position: 'absolute', zIndex: '1' });
            for (const [action, glyph, title] of TOOLBAR) {
                const button = document.createElement('button'); button.type = 'button'; button.textContent = glyph;
                button.title = title; button.setAttribute('aria-label', title); button.setAttribute('data-canvas-action', action);
                toolbar.append(button);
            }
            toolbar.addEventListener('click', press);
            handles = HANDLES.map(([mode, cursor]) => {
                const handle = document.createElement('button'); handle.type = 'button'; handle.className = 'template-canvas-handle'; handle.hidden = true;
                handle.setAttribute('data-canvas-handle', mode);
                handle.title = mode === 'e' ? 'Потягніть, щоб змінити ширину' : mode === 's' ? 'Потягніть, щоб змінити висоту' : 'Потягніть, щоб змінити розмір';
                handle.setAttribute('aria-label', handle.title + '. Клавіші зі стрілками: 1 піксель, Shift: 10. Escape: скасувати.');
                const hitSize = global.matchMedia?.('(pointer: coarse)').matches ? 48 : 24;
                Object.assign(handle.style, { position: 'absolute', zIndex: '1', width: hitSize + 'px', height: hitSize + 'px',
                    boxSizing: 'border-box', padding: '0', cursor, touchAction: 'none', userSelect: 'none', webkitUserSelect: 'none' });
                handle.addEventListener('pointerdown', grab); handle.addEventListener('keydown', handleKey);
                return handle;
            });
            surface.append(bounds, hover, outline, ...handles, toolbar);
            surface.addEventListener('click', click); surface.addEventListener('mousemove', move); surface.addEventListener('mouseleave', leave);
            canvas.append(surface);
        }
        function refresh() {
            if (destroyed) return;
            if (drag && !validGesture()) cleanupGesture();
            const current = frameDocument(); if (!current) return;
            ensureSurface(current.frame);
            if (hover) hover.hidden = true;
            const container = current.child.querySelector('[data-schedule-container]') || current.child.body;
            if (bounds && container) place(bounds, container, current.frame);
            if (!isCurrent(current.child)) { if (outline) outline.hidden = true; if (toolbar) toolbar.hidden = true; if (!drag) hideHandles(); return; }
            if (wantGlobal) { wantGlobal = false; selectGlobal(); return; }
            if (!selected) return;
            if (selected.kind === 'text' || selected.kind === 'block') {
                const target = selected.id ? selectionById(selected.id) : sourceTarget(selected.path, true, selected.kind);
                if (!target) { clear(); return; }
                const element = elementFor(target, current.child);
                if (!element) { clear(); return; }
                notify(target, element, current.frame);
            } else {
                const element = elementFor(selected, current.child);
                if (!element) { clear(); return; }
                notify(selected, element, current.frame);
            }
        }
        function clear() {
            cleanupGesture();
            selected = null; wantGlobal = false;
            if (outline) outline.hidden = true;
            if (toolbar) toolbar.hidden = true;
            if (hover) hover.hidden = true;
            hideHandles();
            onClear();
        }
        function selectGlobal() {
            cancelGesture();
            // While a new preview is still loading, remember the request and honour it
            // as soon as that preview is on screen instead of ignoring the click.
            const current = frameDocument(); if (!current) { wantGlobal = true; return; }
            ensureSurface(current.frame);
            if (!isCurrent(current.child)) { wantGlobal = true; return; }
            wantGlobal = false;
            notify({ kind: 'global', id: 'global', key: 'global', label: 'Увесь шаблон', text: '', canEditText: false }, current.child.body, current.frame, 'navigation');
        }
        function change(patch, options = {}) {
            cancelGesture();
            if (!selected) throw new Error('Спочатку виберіть елемент на макеті.');
            // Property inputs may continue during a buffered repaint; the selected source
            // path is retained, but canvas picking itself waits for the matching revision.
            if ((selected.kind === 'text' || selected.kind === 'block') && !sourceTarget(selected.path, true, selected.kind))
                throw new Error('Цей елемент змінився. Виберіть його ще раз.');
            const changes = normalizePatch(patch);
            if (Object.hasOwn(changes, 'scope')) {
                if (selected.kind !== 'slot' || changes.scope === 'state' && !selected.state) throw new Error('Для цього елемента доступна лише спільна зміна.');
                selected = { ...selected, scope: changes.scope };
                const current = frameDocument();
                if (current && isCurrent(current.child)) { const element = elementFor(selected, current.child); if (element) notify(selected, element, current.frame); }
                else { selected = enrich(selected); onSelect(selected, { origin: 'refresh' }); }
            }
            if (Object.keys(changes).every(name => name === 'scope')) return true;
            const child = workingDocument(), nextJournal = copy(journal);
            if (changes.reset) {
                const key = journalKey(selected, changes.reset), original = nextJournal[key];
                if (!original) return false;
                resetProperty(child, selected, changes.reset, original); delete nextJournal[key];
            } else {
                for (const name of Object.keys(changes).filter(name => Object.hasOwn(CSS_NAMES, name))) {
                    const key = journalKey(selected, name);
                    if (!Object.hasOwn(nextJournal, key)) nextJournal[key] = baseline(child, selected, name);
                }
                apply(getSource(), selected, patch, child);
            }
            const names = Object.keys(changes).filter(name => name !== 'scope');
            const property = names.length === 1 ? names[0] === 'textFragment' ? 'textFragment:' + changes.textFragment.index : names[0] : 'multiple';
            const historyGroup = Object.hasOwn(options, 'historyGroup') ? options.historyGroup : changes.reset ? null : 'canvas:' + journalKey(selected, property);
            return commit(child, selected, nextJournal, historyGroup);
        }
        // Delete, duplicate, reorder or add a caption. Each action is one Undo step.
        function act(action) {
            cancelGesture(); const previous = selected;
            try {
                const structural = Boolean(selected && !selected.generated && ['text', 'block'].includes(selected.kind));
                if (selected && !structural && action !== 'text')
                    throw new Error('Цей елемент створюється графіком автоматично. Його можна оформити, але не видалити.');
                const child = workingDocument(), result = edit(getSource(), structural ? selected : null, action, child);
                const element = result.path === null ? null : nodeAt(child, result.path);
                if (element && !element[IDENTITY]) element[IDENTITY] = 'node-' + lineage + '-' + (++identitySequence);
                const nextSelection = element ? { kind: action === 'text' ? 'text' : previous.kind,
                    id: element[IDENTITY], path: result.path, tag: result.tag, key: 'node:' + element[IDENTITY] } : null;
                const accepted = commit(child, nextSelection);
                if (accepted && !nextSelection) clear();
                return accepted;
            } catch (error) { onError(error); return false; }
        }
        function reorder(sourceId, beforeId = null) {
            cancelGesture();
            try {
                const generatedAnchor = typeof beforeId === 'string' && beforeId.startsWith('generated:');
                const sourceEntry = entryById(sourceId), beforeEntry = beforeId === null ? null : entryById(generatedAnchor ? beforeId.slice(10) : beforeId);
                if (!sourceEntry || beforeId !== null && !beforeEntry) throw new Error('Блок для переміщення більше недоступний.');
                const child = workingDocument(), source = nodeAt(child, sourceEntry.path), owner = beforeEntry && nodeAt(child, beforeEntry.path);
                const before = generatedAnchor ? [...owner.childNodes].find(node => node.nodeType === 3 && /\{\{\s*schedule\s*\}\}/i.test(node.textContent)) : owner;
                if (!canReorder(source) || generatedAnchor && !before || before && ((!generatedAnchor && !canReorder(before)) || before.parentElement !== source.parentElement))
                    throw new Error('Переміщуйте лише сусідні блоки одного рівня.');
                const siblings = [...source.parentElement.childNodes], following = siblings.slice(siblings.indexOf(source) + 1)
                    .find(node => node.nodeType !== 3 || node.textContent.trim());
                if (source === before || following === before || !before && !following) return false;
                source.parentElement.insertBefore(source, before || null);
                return commit(child, selected);
            } catch (error) { onError(error); return false; }
        }
        function destroy() {
            destroyed = true;
            removeSurface();
            surface = outline = hover = toolbar = canvas = bounds = null; selected = null;
        }
        return Object.freeze({ prepare: prepareCurrent, refresh, selectGlobal, clear, change, act, destroy, getSelection: () => selected,
            getStructure, selectById, selectParent, reorder, captureState, restoreState, resetLineage, cancelGesture,
            isGestureActive: () => Boolean(drag) });
    }
    global.TemplateCanvasEditor = Object.freeze({ create, prepare, apply, edit, sourceRange, normalizePatch, patchStyle,
        readProperties: properties, restoreDeclaration, canReorder, backgroundKind });
})(window);
