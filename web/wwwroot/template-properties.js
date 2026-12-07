(function (global) {
    'use strict';
    const FONT_OPTIONS = [
        ['system', 'Системний'], ['arial', 'Arial'], ['verdana', 'Verdana'],
        ['georgia', 'Georgia'], ['courier', 'Courier New']
    ];
    const STATE_LABELS = { no: 'Немає світла', maybe: 'Можливе відключення', yes: 'Є світло', unknown: 'Немає даних' };
    const NUMBERS = {
        fontSize: [8, 120], width: [8, 4096], height: [8, 4096], borderRadius: [0, 128],
        gap: [0, 100], letterSpacing: [-5, 30], lineHeight: [.5, 4], padding: [0, 300], marginTop: [0, 300], marginBottom: [0, 300]
    };
    const SUFFIX = { fontFamily: 'FontFamily', fontSize: 'FontSize', fontWeight: 'FontWeight', fontStyle: 'Italic', textDecoration: 'Underline', textAlign: 'Align',
        color: 'Color', backgroundColor: 'BackgroundColor', width: 'Width', height: 'Height', borderRadius: 'BorderRadius', gap: 'Gap',
        letterSpacing: 'LetterSpacing', lineHeight: 'LineHeight', padding: 'Padding', marginTop: 'MarginTop', marginBottom: 'MarginBottom' };
    const LABELS = { fontFamily: 'Шрифт', fontSize: 'Розмір тексту', fontWeight: 'Насиченість', fontStyle: 'Курсив', textDecoration: 'Підкреслення', textAlign: 'Вирівнювання',
        color: 'Колір тексту', backgroundColor: 'Колір тла', width: 'Ширина', height: 'Висота', borderRadius: 'Кути', gap: 'Проміжок',
        letterSpacing: 'Між літерами', lineHeight: 'Міжряддя', padding: 'Внутрішній відступ', marginTop: 'Відступ зверху', marginBottom: 'Відступ знизу' };
    const resetMarkup = name => '<button type="button" class="property-reset" id="propertyReset' + name[0].toUpperCase() + name.slice(1)
        + '" data-property-reset="' + name + '" aria-label="Скинути: ' + LABELS[name] + '" hidden>Скинути</button>';
    const errorMarkup = id => '<span class="property-error" id="' + id + 'Error" hidden></span>';
    function numberMarkup(name, label, wrapper = '') {
        const id = 'property' + SUFFIX[name], [min, max] = NUMBERS[name], dimension = name === 'width' || name === 'height';
        return '<div class="property-field' + (name === 'padding' ? ' property-wide' : '') + '"' + (wrapper ? ' id="' + wrapper + '"' : '')
            + '><div class="property-label-row"><label for="' + id + '">' + label + '</label>' + resetMarkup(name) + '</div>'
            + (dimension ? '<label class="property-mode-label" for="' + id + 'Mode">' + LABELS[name] + ': режим</label><select id="' + id
                + 'Mode"><option value="auto">Авто</option><option value="fixed">Фіксована</option></select>' : '')
            + '<input id="' + id + '" type="number" min="' + min + '" max="' + max + '" step="' + (['lineHeight', 'letterSpacing'].includes(name) ? '0.1' : '1')
            + '" aria-describedby="' + id + 'Error' + (dimension ? ' ' + id + 'Hint' : '') + '">' + errorMarkup(id)
            + (dimension ? '<span class="property-hint" id="' + id + 'Hint"></span>' : '') + '</div>';
    }
    function colorMarkup(name, suffix, label) {
        return '<div class="property-color-label" id="property' + (name === 'color' ? 'Color' : 'Background') + 'Row"><div class="property-label-row"><label for="property' + suffix
            + 'Hex"' + (name === 'backgroundColor' ? ' id="propertyBackgroundLabel"' : '') + '>' + label + '</label>' + resetMarkup(name) + '</div><div class="property-color"><input id="property' + suffix
            + '" type="color" value="#ffffff" aria-label="Вибрати новий ' + label.toLowerCase() + '"><input id="property' + suffix
            + 'Hex" type="text" maxlength="7" placeholder="#RRGGBB" spellcheck="false" autocapitalize="none" aria-describedby="property' + suffix + 'HexError'
            + (name === 'backgroundColor' ? ' propertyBackgroundInfo' : '') + '"></div>' + errorMarkup('property' + suffix + 'Hex')
            + (name === 'backgroundColor' ? '<p class="property-hint" id="propertyBackgroundInfo" hidden></p>' : '') + '</div>';
    }
    function colorHex(value) {
        const text = String(value || '').trim();
        if (/^#[0-9a-f]{6}$/i.test(text)) return text.toLowerCase();
        if (/^#[0-9a-f]{3}$/i.test(text)) return '#' + text.slice(1).split('').map(char => char + char).join('').toLowerCase();
        const rgb = /^rgba?\(\s*(\d+)\s*[, ]\s*(\d+)\s*[, ]\s*(\d+)(?:\s*[,/]\s*([\d.]+))?\s*\)$/i.exec(text);
        if (rgb && (rgb[4] === undefined || Number(rgb[4]) === 1)) return '#' + rgb.slice(1, 4).map(value => Math.min(255, Number(value)).toString(16).padStart(2, '0')).join('');
        return '';
    }
    function create(options = {}) {
        const document = options.document || global.document, root = document.getElementById(options.rootId || 'templateProperties');
        if (!root) return null;
        root.innerHTML = '<div class="properties-empty" id="propertiesEmpty"><span aria-hidden="true">↖</span><h2>Властивості</h2><p>Виберіть напис або клітинку на полотні.</p></div>'
            + '<div id="propertiesContent" hidden><div class="properties-header"><div><p class="properties-kind" id="propertiesKind"></p><h2 id="propertiesTitle"></h2></div><button type="button" id="closeProperties" class="property-close" title="Закрити властивості (Esc)" aria-label="Закрити властивості">×</button></div>'
            + '<div class="property-actions" id="propertyActions" role="group" aria-label="Дії з елементом" hidden><button type="button" id="propertyMoveUp" title="Перемістити вище" aria-label="Перемістити вище">↑</button><button type="button" id="propertyMoveDown" title="Перемістити нижче" aria-label="Перемістити нижче">↓</button><button type="button" id="propertyDuplicate">Дублювати</button><button type="button" id="propertyDelete" class="danger" title="Видалити елемент (Delete)">Видалити</button></div>'
            + '<p class="property-note" id="propertyNote" hidden></p>'
            + '<div class="properties-body"><div id="propertyScopeRow" class="property-section" hidden><label for="propertyScope">Застосувати до</label><select id="propertyScope"><option value="all">Усіх клітинок</option><option value="state">Вибраного стану</option></select></div>'
            + '<div id="propertyTextRow" class="property-section" hidden><label for="propertyText">Текст напису</label><textarea id="propertyText" rows="2" maxlength="2000" spellcheck="false" aria-describedby="propertyTextError"></textarea>' + errorMarkup('propertyText') + '</div><div id="propertyTextFragments" class="property-section" hidden></div>'
            + '<fieldset class="property-section"><legend>Текст</legend><div class="property-font"><div class="property-label-row"><label for="propertyFontFamily">Шрифт</label>' + resetMarkup('fontFamily') + '</div><select id="propertyFontFamily">'
            + FONT_OPTIONS.map(([value, label]) => '<option value="' + value.replace(/"/g, '&quot;') + '">' + label + '</option>').join('')
            + '</select></div><p class="property-hint" id="propertyFontNote" hidden>Шрифт діє на весь блок. Розмір, колір і накреслення в кожної частини графіка свої: клацніть клітинку, підпис чи напис, щоб змінити саме їх.</p><div class="property-grid" id="propertyTypeGrid">' + numberMarkup('fontSize', 'Розмір, px') + '<div class="property-field"><div class="property-label-row"><label for="propertyFontWeight">Насиченість</label>' + resetMarkup('fontWeight') + '</div><select id="propertyFontWeight">'
            + [['100','Тонкий'],['200','Дуже легкий'],['300','Легкий'],['400','Звичайний'],['500','Середній'],['600','Напівжирний'],['700','Жирний'],['800','Дуже жирний'],['900','Наджирний']].map(([value,label])=>'<option value="'+value+'">'+label+'</option>').join('')
            + '</select></div></div><div class="property-format-row" id="propertyFormatRow"><div class="property-button-group" role="group" aria-label="Накреслення"><button type="button" id="propertyItalic" class="property-format italic" aria-label="Курсив" title="Курсив" aria-pressed="false">К</button>' + resetMarkup('fontStyle') + '<button type="button" id="propertyUnderline" class="property-format underline" aria-label="Підкреслення" title="Підкреслення" aria-pressed="false">П</button>' + resetMarkup('textDecoration') + '</div>'
            + '<div class="property-button-group" role="group" aria-label="Вирівнювання тексту"><button type="button" id="propertyAlignLeft" class="property-format" title="Ліворуч" aria-label="Вирівняти ліворуч" aria-pressed="false"><span class="alignment-icon left" aria-hidden="true"></span></button><button type="button" id="propertyAlignCenter" class="property-format" title="По центру" aria-label="Вирівняти по центру" aria-pressed="false"><span class="alignment-icon center" aria-hidden="true"></span></button><button type="button" id="propertyAlignRight" class="property-format" title="Праворуч" aria-label="Вирівняти праворуч" aria-pressed="false"><span class="alignment-icon right" aria-hidden="true"></span></button>' + resetMarkup('textAlign') + '</div></div>'
            + colorMarkup('color', 'Color', 'Колір тексту')
            + '<details class="property-advanced" id="propertyTextSpacing"><summary>Інтервали тексту</summary><div class="property-grid">' + numberMarkup('lineHeight', 'Міжряддя') + numberMarkup('letterSpacing', 'Між літерами, px') + '</div></details></fieldset>'
            + '<fieldset class="property-section" id="propertySlotFields" hidden><legend id="propertySlotLegend">Клітинки</legend><div class="property-grid" id="propertySlotDimensions">' + numberMarkup('width', 'Ширина, px') + numberMarkup('height', 'Висота, px') + numberMarkup('borderRadius', 'Кути, px') + numberMarkup('gap', 'Проміжок між клітинками, px', 'propertyGapRow')
            + '</div><div class="property-grid" id="propertyBoxSpacing">' + numberMarkup('padding', 'Внутрішній відступ, px') + numberMarkup('marginTop', 'Відступ зверху, px') + numberMarkup('marginBottom', 'Відступ знизу, px') + '</div>' + colorMarkup('backgroundColor', 'BackgroundColor', 'Колір клітинок') + '</fieldset>'
            + '</div><p class="properties-announcement visually-hidden" id="propertiesAnnouncement" role="status" aria-live="polite"></p></div>';
        const ids = ['propertiesEmpty', 'propertiesContent', 'propertiesKind', 'propertiesTitle', 'closeProperties', 'propertyScopeRow', 'propertyScope', 'propertyTextRow', 'propertyText', 'propertyFontFamily', 'propertyFontSize', 'propertyFontWeight', 'propertyItalic', 'propertyUnderline', 'propertyAlignLeft', 'propertyAlignCenter', 'propertyAlignRight', 'propertyColor', 'propertyColorHex', 'propertyLineHeight', 'propertyLetterSpacing', 'propertySlotFields', 'propertySlotDimensions', 'propertyBackgroundRow', 'propertyWidth', 'propertyHeight', 'propertyBorderRadius', 'propertyGap', 'propertyBackgroundColor', 'propertyBackgroundColorHex', 'propertiesAnnouncement', 'propertyActions', 'propertyMoveUp', 'propertyMoveDown', 'propertyDuplicate', 'propertyDelete', 'propertyNote', 'propertySlotLegend', 'propertyBackgroundLabel', 'propertyGapRow', 'propertyBoxSpacing', 'propertyFontNote', 'propertyTypeGrid', 'propertyFormatRow', 'propertyColorRow', 'propertyTextSpacing', 'propertyPadding', 'propertyMarginTop', 'propertyMarginBottom'];
        const fields = Object.fromEntries(ids.map(id => [id, document.getElementById(id)])), listeners = [];
        const $ = id => document.getElementById(id), checks = new Map(), edited = new Set(), invalidDrafts = new Set(), rejected = new Set();
        let target = null, destroyed = false, fragmentFields = new Map(), fragmentListeners = [], fragmentSignature = '';
        const on = (node, name, callback, removers = listeners) => { if (!node?.addEventListener) return; node.addEventListener(name, callback); removers.push(() => node.removeEventListener(name, callback)); };
        const set = (id, value, preserveFocus) => { const field = $(id); if (field && (!preserveFocus || document.activeElement !== field && !invalidDrafts.has(id))) field.value = value; };
        const pressed = (id, value) => fields[id].setAttribute('aria-pressed', String(value));
        const structural = () => target?.kind === 'text' || target?.kind === 'block';
        function available(name) {
            if (!target || destroyed) return false;
            if (['fontSize','fontWeight','fontStyle','textDecoration','textAlign','lineHeight','letterSpacing','color'].includes(name)) return target.canEditTypography !== false;
            if (name === 'backgroundColor') return target.kind !== 'global' && target.canEditBackground !== false && !target.mixedBackground;
            if (['padding','marginTop','marginBottom'].includes(name)) return structural();
            if (name === 'gap') return target.kind === 'slot' && target.canEditDimensions !== false;
            if (['width','height','borderRadius'].includes(name)) return target.kind !== 'global' && target.canEditDimensions !== false;
            return true;
        }
        function emit(patch) {
            return target && !destroyed ? options.onChange?.(patch) !== false : false;
        }
        function validity(id, message, announce = false) {
            const field = $(id), note = $(id + 'Error');
            const previous = note?.textContent;
            field?.setAttribute('aria-invalid', String(Boolean(message))); field?.setCustomValidity?.(message);
            if (note) { note.textContent = message; note.hidden = !message; }
            if (announce && message) fields.propertiesAnnouncement.textContent = message;
            else if (!message && previous && fields.propertiesAnnouncement.textContent === previous) fields.propertiesAnnouncement.textContent = '';
        }
        function check(id, show = false, announce = show) {
            const spec = checks.get(id);
            if (!spec || !spec.enabled() || !edited.has(id)) return true;
            const message = spec.message(String($(id).value)) || (rejected.has(id) ? 'Зміну не застосовано. Перевірте повідомлення редактора.' : '');
            if (message) invalidDrafts.add(id); else invalidDrafts.delete(id);
            if (show || !message) validity(id, message, announce);
            return !message;
        }
        function watch(id, message, enabled, apply, removers = listeners) {
            checks.set(id, { message, enabled });
            on($(id), 'input', () => {
                if (!enabled()) return;
                edited.add(id); rejected.delete(id);
                if (check(id) && apply(String($(id).value)) === false) { rejected.add(id); invalidDrafts.add(id); }
            }, removers);
            on($(id), 'blur', () => { if (enabled()) check(id, true); }, removers);
        }
        const textError = value => value.length > 2000 || /\{\{\s*schedule\s*\}\}/i.test(value) || /[\u0000-\u0008\u000B\u000C\u000E-\u001F]/.test(value)
            ? 'Текст: до 2000 символів, без поля {{schedule}} та керівних символів.' : '';
        for (const [name, [min, max]] of Object.entries(NUMBERS)) {
            const id = 'property' + SUFFIX[name];
            watch(id, value => !value.trim() || !Number.isFinite(Number(value)) || Number(value) < min || Number(value) > max
                ? LABELS[name] + ': введіть число від ' + min + ' до ' + max + '.' : '', () => available(name) && !$(id).disabled,
                value => emit({ [name]: String(Number(value)) }));
        }
        for (const name of ['width', 'height']) {
            const id = 'property' + SUFFIX[name];
            on($(id + 'Mode'), 'change', () => {
                if (!available(name)) return;
                const automatic = $(id + 'Mode').value === 'auto';
                $(id).disabled = automatic; edited.delete(id); invalidDrafts.delete(id); rejected.delete(id); validity(id, '');
                if (automatic) { $(id).value = ''; emit({ [name]: 'auto' }); }
                else {
                    const value = Math.max(8, Math.min(4096, Math.round(Number(target.properties?.[name]) || 8)));
                    $(id).value = String(value); emit({ [name]: String(value) });
                }
            });
        }
        watch('propertyText', textError, () => Boolean(target?.canEditText && $('propertyTextFragments').hidden), value => emit({ text: value }));
        on(fields.propertyFontFamily, 'change', () => { if (available('fontFamily')) emit({ fontFamily: fields.propertyFontFamily.value }); });
        on(fields.propertyFontWeight, 'change', () => { if (available('fontWeight')) emit({ fontWeight: fields.propertyFontWeight.value }); });
        on(fields.propertyScope, 'change', () => { if (target?.kind === 'slot') emit({ scope: fields.propertyScope.value }); });
        on(fields.propertyItalic, 'click', () => { if (available('fontStyle')) emit({ fontStyle: fields.propertyItalic.getAttribute('aria-pressed') === 'true' ? 'normal' : 'italic' }); });
        on(fields.propertyUnderline, 'click', () => { if (available('textDecoration')) emit({ textDecoration: fields.propertyUnderline.getAttribute('aria-pressed') === 'true' ? 'none' : 'underline' }); });
        for (const align of ['Left', 'Center', 'Right']) on(fields['propertyAlign' + align], 'click', () => { if (available('textAlign')) emit({ textAlign: align.toLowerCase() }); });
        for (const [name, suffix] of [['color', 'Color'], ['backgroundColor', 'BackgroundColor']]) {
            const picker = fields['property' + suffix], text = fields['property' + suffix + 'Hex'];
            watch(text.id, value => colorHex(value) ? '' : LABELS[name] + ': введіть HEX, наприклад #123ABC.', () => available(name) && !text.disabled,
                value => { picker.value = colorHex(value); return emit({ [name]: colorHex(value) }); });
            on(picker, 'input', () => {
                if (!available(name) || picker.disabled) return;
                const value = colorHex(picker.value); if (!value) return;
                text.value = value; invalidDrafts.delete(text.id); rejected.delete(text.id); validity(text.id, ''); emit({ [name]: value });
            });
            on(text, 'blur', () => { const value = colorHex(text.value); if (edited.has(text.id) && value) text.value = value; });
        }
        for (const name of Object.keys(SUFFIX)) on($('propertyReset' + name[0].toUpperCase() + name.slice(1)), 'click', () => {
            if (!target?.resettableProperties?.includes(name)) return;
            const id = 'property' + SUFFIX[name] + (name === 'color' || name === 'backgroundColor' ? 'Hex' : '');
            edited.delete(id); invalidDrafts.delete(id); rejected.delete(id); validity(id, ''); emit({ reset: name });
        });
        for (const [id, action] of [['propertyMoveUp', 'up'], ['propertyMoveDown', 'down'], ['propertyDuplicate', 'duplicate'], ['propertyDelete', 'remove']])
            on(fields[id], 'click', () => { if (target && !destroyed && !fields[id].disabled) options.onAction?.(action); });
        function clearFragments() {
            for (const remove of fragmentListeners) remove(); fragmentListeners = [];
            for (const { id } of fragmentFields.values()) { checks.delete(id); edited.delete(id); invalidDrafts.delete(id); rejected.delete(id); }
            fragmentFields = new Map(); fragmentSignature = ''; $('propertyTextFragments').replaceChildren();
        }
        function fragments(next, same) {
            const values = Array.isArray(next.textFragments) ? next.textFragments.filter(value => Number.isInteger(value.index) && value.index >= 0 && typeof value.text === 'string') : [];
            const show = values.length > 1 || values.length === 1 && !next.canEditText;
            $('propertyTextFragments').hidden = !show;
            fields.propertyTextRow.hidden = !next.canEditText || show; fields.propertyText.disabled = !next.canEditText || show;
            const signature = show ? values.map(value => value.index).join(',') : '';
            if (!same || signature !== fragmentSignature) {
                clearFragments(); fragmentSignature = signature;
                if (show) {
                    const hint = document.createElement('p'); hint.className = 'property-hint';
                    hint.textContent = 'Частини тексту показано у порядку макета. Вкладене оформлення між ними зберігається.';
                    $('propertyTextFragments').appendChild(hint);
                    values.forEach((value, position) => {
                        const id = 'propertyTextFragment-' + value.index, wrapper = document.createElement('div'), label = document.createElement('label');
                        wrapper.className = 'property-fragment'; label.setAttribute('for', id); label.textContent = 'Частина тексту ' + (position + 1);
                        const input = document.createElement('textarea'); input.id = id; input.rows = 2; input.maxLength = 2000; input.spellcheck = false;
                        input.setAttribute('aria-describedby', id + 'Error');
                        const note = document.createElement('span'); note.id = id + 'Error'; note.className = 'property-error'; note.hidden = true;
                        wrapper.appendChild(label); wrapper.appendChild(input); wrapper.appendChild(note); $('propertyTextFragments').appendChild(wrapper);
                        fragmentFields.set(value.index, { id });
                        watch(id, textError, () => Boolean(target?.textFragments?.some(fragment => fragment.index === value.index)),
                            text => emit({ textFragment: { index: value.index, text } }), fragmentListeners);
                    });
                }
            }
            if (show) for (const value of values) set(fragmentFields.get(value.index).id, value.text, same);
        }
        function background(next, same) {
            const props = next.properties || {}, raw = String(props.backgroundColor || '');
            const transparent = raw === 'transparent' || /^rgba?\([^)]*[,/]\s*0(?:\.0+)?\s*\)$/i.test(raw);
            const kind = next.backgroundInfo?.kind || (next.mixedBackground ? 'mixed' : props.backgroundImage && props.backgroundImage !== 'none' ? 'complex' : colorHex(raw) ? 'solid' : transparent ? 'transparent' : raw ? 'complex' : 'unavailable');
            const descriptions = { transparent: 'Тло прозоре. Нижче можна вибрати новий суцільний колір.', complex: 'Тло містить кілька шарів або градієнт. Суцільний колір тут недоступний.',
                mixed: 'Вибрані елементи мають різне тло. Виберіть окремий стан або елемент.', solid: '', unavailable: '' };
            $('propertyBackgroundInfo').textContent = next.backgroundInfo?.description || descriptions[kind] || '';
            $('propertyBackgroundInfo').hidden = !$('propertyBackgroundInfo').textContent;
            const enabled = available('backgroundColor') && !['complex', 'mixed'].includes(kind);
            fields.propertyBackgroundColor.disabled = fields.propertyBackgroundColorHex.disabled = !enabled;
            const hex = kind === 'solid' ? colorHex(raw) : '';
            set('propertyBackgroundColor', hex || '#ffffff', same); set('propertyBackgroundColorHex', hex, same);
            fields.propertyBackgroundColorHex.placeholder = kind === 'transparent' ? 'Новий #RRGGBB' : '#RRGGBB';
            return kind;
        }
        function clear() {
            target = null;
            edited.clear(); invalidDrafts.clear(); rejected.clear(); clearFragments();
            for (const id of checks.keys()) validity(id, '');
            root.classList.remove('has-selection');
            fields.propertiesContent.hidden = true;
            fields.propertiesEmpty.hidden = false;
            fields.propertiesAnnouncement.textContent = '';
        }
        function close() {
            if (!target) return;
            clear();
            options.onClear?.();
        }
        on(fields.closeProperties, 'click', close);
        on(document, 'keydown', event => {
            if (event.key === 'Escape' && !event.defaultPrevented && target && !document.querySelector?.('dialog[open]')) {
                event.preventDefault();
                close();
            }
        });
        function select(next) {
            if (!next || destroyed) { clear(); return; }
            const same = Boolean(target && target.kind === next.kind && (target.id || target.key) === (next.id || next.key) && target.scope === next.scope);
            if (!same) { edited.clear(); invalidDrafts.clear(); rejected.clear(); for (const id of checks.keys()) validity(id, ''); }
            target = next;
            root.classList.add('has-selection');
            fields.propertiesEmpty.hidden = true;
            fields.propertiesContent.hidden = false;
            const structural = next.kind === 'text' || next.kind === 'block';
            fields.propertiesKind.textContent = next.kind === 'slot' ? 'Клітинки графіка' : next.kind === 'global' ? 'Увесь шаблон' : next.kind === 'block' ? 'Блок' : 'Напис';
            fields.propertyActions.hidden = !structural;
            fields.propertyMoveUp.disabled = !next.canMoveUp; fields.propertyMoveDown.disabled = !next.canMoveDown;
            fields.propertyDuplicate.disabled = !next.canDuplicate; fields.propertyDelete.disabled = !next.canDelete;
            fields.propertyNote.hidden = next.kind !== 'slot' && !(structural && !next.canDelete);
            fields.propertyNote.textContent = next.kind === 'slot' ? 'Ці елементи бот малює з графіка сам: їх можна оформити, але не видалити.'
                : 'У цьому блоці розміщено графік, тому його не можна видалити.';
            fields.propertySlotLegend.textContent = structural ? 'Розмір і відступи' : 'Клітинки';
            fields.propertyBackgroundLabel.textContent = next.kind === 'block' ? 'Колір тла блока' : next.kind === 'text' ? 'Колір тла напису' : 'Колір клітинок';
            fields.propertyBackgroundColor.setAttribute('aria-label', 'Вибрати новий ' + fields.propertyBackgroundLabel.textContent.toLowerCase());
            fields.propertyGapRow.hidden = next.kind !== 'slot';
            fields.propertyBoxSpacing.hidden = !structural;
            fields.propertiesTitle.textContent = next.label || (next.kind === 'slot' ? 'Погодинний графік' : next.kind === 'global' ? 'Загальні властивості' : 'Текст');
            fields.propertyScopeRow.hidden = next.kind !== 'slot' || !next.state;
            fields.propertySlotDimensions.hidden = next.canEditDimensions === false;
            // The block that holds the schedule: every part the bot draws inside it sets its own size, weight,
            // colour and alignment, so only the font family reaches them all. The rest would silently do nothing.
            const typography = next.canEditTypography !== false;
            for (const id of ['propertyTypeGrid', 'propertyFormatRow', 'propertyColorRow', 'propertyTextSpacing']) fields[id].hidden = !typography;
            fields.propertyFontNote.hidden = typography;
            fragments(next, same);
            set('propertyScope', next.scope || 'all', same);
            const stateOption = fields.propertyScope.options?.[1];
            if (stateOption) { stateOption.textContent = 'Стан: ' + (STATE_LABELS[next.state] || 'вибраний'); stateOption.disabled = !next.state; }
            set('propertyText', next.text || '', same);
            const props = next.properties || {};
            const family = props.fontFamily || FONT_OPTIONS[0][0], familySelect = fields.propertyFontFamily;
            if (familySelect.options && !Array.from(familySelect.options).some(option => option.value === family)) {
                let custom = document.getElementById('propertyCustomFont');
                if (!custom) { custom = document.createElement('option'); custom.id = 'propertyCustomFont'; familySelect.appendChild(custom); }
                custom.value = family; custom.textContent = family.split(',')[0].replace(/["']/g, '');
            }
            set('propertyFontFamily', family, same);
            const weight = props.fontWeight === 'bold' ? '700' : props.fontWeight === 'normal' ? '400' : String(props.fontWeight || '400');
            set('propertyFontWeight', weight, same);
            for (const [name, suffix] of [['fontSize','FontSize'],['width','Width'],['height','Height'],['borderRadius','BorderRadius'],['gap','Gap'],['padding','Padding'],['marginTop','MarginTop'],['marginBottom','MarginBottom'],['letterSpacing','LetterSpacing'],['lineHeight','LineHeight']]) {
                let number = parseFloat(props[name]);
                if (name === 'lineHeight' && /px$/i.test(String(props[name])) && parseFloat(props.fontSize) > 0) number /= parseFloat(props.fontSize);
                const id = 'property' + suffix, dimension = name === 'width' || name === 'height';
                const mode = next.dimensionModes?.[name] === 'auto' || props[name] === 'auto' ? 'auto' : 'fixed';
                fields[id].disabled = !available(name) || dimension && mode === 'auto';
                if (dimension) {
                    set(id + 'Mode', mode, same); $(id + 'Mode').disabled = !available(name);
                    $(id + 'Hint').textContent = mode === 'auto' ? 'За макетом' + (Number.isFinite(number) ? ': зараз ' + Math.round(number) + ' px.' : '.') : 'Задано у пікселях.';
                }
                set(id, dimension && mode === 'auto' ? '' : Number.isFinite(number) ? String(Math.round(number * 100) / 100) : '', same);
            }
            const kind = background(next, same), showBackground = next.canEditBackground !== false || ['complex','mixed','transparent'].includes(kind);
            fields.propertyBackgroundRow.hidden = !showBackground;
            fields.propertySlotFields.hidden = next.kind === 'global' || next.canEditDimensions === false && !showBackground;
            for (const [name, suffix] of [['color','Color']]) {
                const hex = colorHex(props[name]);
                set('property' + suffix, hex || (name === 'color' ? '#102024' : '#ffffff'), same);
                set('property' + suffix + 'Hex', hex, same);
            }
            pressed('propertyItalic', props.fontStyle === 'italic');
            pressed('propertyUnderline', String(props.textDecoration || '').includes('underline'));
            for (const align of ['Left','Center','Right']) pressed('propertyAlign' + align, (props.textAlign || 'left').replace('start', 'left').replace('end', 'right') === align.toLowerCase());
            for (const name of Object.keys(SUFFIX)) $('propertyReset' + name[0].toUpperCase() + name.slice(1)).hidden = !next.resettableProperties?.includes(name);
            // Selecting on a touch screen must not open the keyboard or scroll the canvas away.
            if (!same) {
                root.scrollTop = 0;
                fields.propertiesAnnouncement.textContent = fields.propertiesKind.textContent + ': ' + fields.propertiesTitle.textContent;
            }
        }
        function validate({ focus = true } = {}) {
            if (!target || destroyed) return true;
            let first = null;
            for (const id of checks.keys()) if (!check(id, true, false) && !first) first = $(id);
            if (first) fields.propertiesAnnouncement.textContent = $(first.id + 'Error')?.textContent || 'Перевірте значення поля.';
            if (focus) {
                for (let node = first?.parentElement; node; node = node.parentElement) if (node.localName === 'details') node.open = true;
                first?.focus();
            }
            return !first;
        }
        clear();
        return { select, refresh(next) { if (next || target) select(next || target); }, clear, validate, destroy() { destroyed = true; for (const remove of listeners) remove(); clear(); root.replaceChildren(); } };
    }
    global.ScheduleTemplateProperties = Object.freeze({ create, colorHex });
})(window);
