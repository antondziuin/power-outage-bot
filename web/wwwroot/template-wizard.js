(function (global) {
    'use strict';
    const PALETTES = Object.freeze({
        Light: { Background: '#edf2f7', Panel: '#ffffff', Text: '#19263b', Border: '#d5deea', On: '#ffffff', Off: '#23375d', Maybe: '#f3d996', Radius: '8' },
        Dark: { Background: '#101827', Panel: '#19263b', Text: '#f4f7fc', Border: '#60718b', On: '#dcece6', Off: '#344a70', Maybe: '#e8bd65', Radius: '8' },
        Contrast: { Background: '#ffffff', Panel: '#ffffff', Text: '#111111', Border: '#505050', On: '#ffffff', Off: '#111111', Maybe: '#f4c542', Radius: '4' }
    });
    const RECOMMENDATIONS = Object.freeze({
        simple: ['minimal', 'Світлий мінімалізм'],
        dense: ['compact', 'Компактний'],
        timeline: ['timeline', 'Часова смуга'],
        agenda: ['agenda', 'Інтервали'],
        overview: ['standard', 'Kyiv Digital (стандартний)']
    });
    function contrast(first, second) {
        const luminance = value => {
            if (!/^#[a-f\d]{6}$/i.test(value || '')) return null;
            const rgb = [1, 3, 5].map(index => parseInt(value.slice(index, index + 2), 16) / 255)
                .map(channel => channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4);
            return rgb[0] * .2126 + rgb[1] * .7152 + rgb[2] * .0722;
        };
        const a = luminance(first), b = luminance(second);
        return a === null || b === null ? null : (Math.max(a, b) + .05) / (Math.min(a, b) + .05);
    }
    function readability(state = {}) {
        const colors = state.colors || {}, ratio = contrast(colors.Text, colors.Panel), messages = [];
        if (ratio !== null && ratio < 4.5) messages.push('Текст зливається з карткою. Оберіть контрастніші кольори.');
        const similar = [['On', 'Off'], ['On', 'Maybe'], ['Off', 'Maybe']].some(([a, b]) => {
            const value = contrast(colors[a], colors[b]);
            return value !== null && value < 1.25;
        });
        if (similar) messages.push('Кольори станів схожі. Зробіть їх відміннішими.');
        if (Number(state.size) < 14) messages.push('На телефоні час може бути замалим. Спробуйте розмір від 14.');
        return { ratio, warning: (ratio !== null && ratio < 4.5) || similar || Number(state.size) < 14, messages };
    }
    function create(options) {
        const document = options.document || global.document, prefix = options.prefix || 'editorGuide';
        if (!/^[a-z][a-z\d-]*$/i.test(prefix)) throw new Error('Invalid assistant prefix.');
        const previewTarget = options.previewTarget || (prefix === 'builderGuide' ? 'templateBuilderViewport' : 'previewViewport');
        if (!/^[a-z][a-z\d-]*$/i.test(previewTarget)) throw new Error('Invalid preview target.');
        const root = document.getElementById(prefix);
        if (!root) return null;
        const $ = name => document.getElementById(prefix + name);
        let step = 0, pending = false, textTouched = false;
        // The host decides the time size it accepts; the wizard must not reject a size set elsewhere in it.
        const [minSize, maxSize] = Array.isArray(options.sizeRange) && options.sizeRange.length === 2
            && options.sizeRange.every(Number.isInteger) && options.sizeRange[0] <= options.sizeRange[1] ? options.sizeRange : [12, 36];
        const validSizeValue = size => Number.isInteger(size) && size >= minSize && size <= maxSize;
        const sizeError = 'Розмір часу має бути цілим числом від ' + minSize + ' до ' + maxSize + '.';
        root.innerHTML = '<summary><span class="assistant-mark" aria-hidden="true">✦</span><span>Налаштувати за 4 кроки</span></summary>'
            + '<div class="assistant-body"><nav class="assistant-steps" aria-label="Кроки помічника">'
            + ['Основа', 'Кольори', 'Текст', 'Готово'].map((label, i) => '<button type="button" id="' + prefix + 'Step' + i + '"><span>' + (i + 1) + '</span>' + label + '</button>').join('') + '</nav>'
            + '<section id="' + prefix + 'Page0"><h3>Оберіть оформлення</h3>'
            + '<label>Що важливіше?<select id="' + prefix + 'Goal"><option value="simple">Просто й зрозуміло</option><option value="dense">Менше місця</option><option value="timeline">Побачити тривалість</option><option value="agenda">Читати інтервалами</option><option value="overview">Погодинна сітка</option></select></label>'
            + '<p class="assistant-recommendation" id="' + prefix + 'Recommendation"></p><button type="button" class="assistant-action" id="' + prefix + 'UseBase">Відкрити основу</button><p class="assistant-hint">Замінить поточні правки. Або натисніть «Далі», щоб зберегти їх.</p></section>'
            + '<section id="' + prefix + 'Page1" hidden><h3>Оберіть палітру</h3><div class="assistant-palettes">'
            + [['Light', 'Світла', '#ffffff', '#23375d', '#f3d996'], ['Dark', 'Темна', '#19263b', '#dcece6', '#e8bd65'], ['Contrast', 'Контрастна', '#ffffff', '#111111', '#f4c542']].map(([key, name, a, b, c]) => '<button type="button" id="' + prefix + 'Palette' + key + '"><span class="assistant-swatches" aria-hidden="true"><i style="background:' + a + '"></i><i style="background:' + b + '"></i><i style="background:' + c + '"></i></span>' + name + '</button>').join('') + '</div></section>'
            + '<section id="' + prefix + 'Page2" hidden><h3>Додайте свій текст</h3><label>Заголовок<input type="text" maxlength="120" id="' + prefix + 'Heading"></label><label>Підпис унизу<input type="text" maxlength="200" id="' + prefix + 'Footer" placeholder="Необов’язково"></label><div id="' + prefix + 'TextTags"></div><label>Розмір часу<input type="number" min="' + minSize + '" max="' + maxSize + '" id="' + prefix + 'Size" value="15"></label><p class="assistant-hint">Зміни одразу видно на прикладі графіка.</p></section>'
            + '<section id="' + prefix + 'Page3" hidden><h3>Перевірте результат</h3><ul class="assistant-checklist"><li>Видно всі 24 години.</li><li>Стани світла відрізняються.</li><li>Текст читається на телефоні.</li></ul><div class="assistant-finish"><button type="button" class="assistant-action" id="' + prefix + 'Finish"></button><button type="button" id="' + prefix + 'Copy">Копіювати HTML</button></div></section>'
            + '<p class="assistant-readability" id="' + prefix + 'Readability"></p><p class="assistant-status" id="' + prefix + 'Status" role="status" aria-live="polite"></p><a class="assistant-preview-link" href="#' + previewTarget + '">Переглянути результат ↑</a><div class="assistant-navigation"><button type="button" id="' + prefix + 'Previous">Назад</button><span id="' + prefix + 'Counter"></span><button type="button" id="' + prefix + 'Next">Далі →</button></div></div>';
        const snapshot = () => options.getState?.() || {};
        const tags = global.TemplateFieldTags?.create({ document, rootId: prefix + 'TextTags', fields: [prefix + 'Heading', prefix + 'Footer'] });
        function recommendation() {
            const result = RECOMMENDATIONS[$('Goal').value] || RECOMMENDATIONS.simple;
            $('Recommendation').textContent = 'Рекомендуємо: ' + result[1];
            return result[0];
        }
        function refresh() {
            const state = snapshot(), busy = pending || Boolean(state.busy), feedback = readability(state);
            for (let i = 0; i < 4; i++) {
                $('Page' + i).hidden = i !== step;
                $('Step' + i).setAttribute('aria-current', i === step ? 'step' : 'false');
                $('Step' + i).disabled = busy;
            }
            $('Counter').textContent = (step + 1) + ' / 4';
            $('Previous').disabled = step === 0 || busy;
            $('Next').hidden = step === 3;
            $('Next').disabled = busy;
            $('UseBase').disabled = busy;
            $('Readability').textContent = feedback.messages.join(' ');
            $('Readability').hidden = !feedback.warning;
            $('Readability').classList.toggle('is-warning', feedback.warning);
            $('Finish').textContent = options.finishLabel || 'Скачати HTML';
            $('Finish').disabled = busy || state.valid === false;
            $('Copy').hidden = !options.onCopy;
            $('Copy').disabled = busy || state.valid === false;
            for (const name of ['Goal', 'Heading', 'Footer', 'Size']) $(name).disabled = busy;
            for (const name of Object.keys(PALETTES)) $('Palette' + name).disabled = busy;
            if (!textTouched) {
                // Rewriting an unchanged value would move the caret of the field being typed in.
                for (const [name, value] of [['Heading', state.heading || ''], ['Footer', state.footer || ''], ['Size', String(state.size || 15)]])
                    if ($(name).value !== value) $(name).value = value;
            }
            tags?.refresh();
            recommendation();
        }
        async function action(callback, message) {
            if (pending || snapshot().busy) return;
            pending = true;
            $('Status').textContent = '';
            refresh();
            try {
                if (await callback() === false) throw new Error('Зміни не застосовано. Перевірте повідомлення редактора.');
                $('Status').textContent = message;
            }
            catch (error) { $('Status').textContent = error?.message || 'Не вдалося застосувати зміни. Спробуйте ще раз.'; }
            finally { pending = false; refresh(); }
        }
        function go(next) { step = Math.max(0, Math.min(3, next)); refresh(); }
        async function commitText() {
            const size = Number($('Size').value);
            if (!validSizeValue(size)) throw new Error(sizeError);
            const values = changedText(size);
            if (Object.keys(values).length && await options.onText(values) === false)
                throw new Error('Текст не застосовано. Перевірте повідомлення редактора.');
            textTouched = false;
        }
        // Only what the user actually changed is sent: typing a heading must not rewrite the time size
        // the design already has, nor add an empty footer.
        function changedText(size) {
            const state = snapshot(), values = {};
            if ($('Heading').value !== (state.heading || '')) values.Heading = $('Heading').value;
            if ($('Footer').value !== (state.footer || '')) values.Footer = $('Footer').value;
            if (validSizeValue(size) && size !== Number(state.size || 15)) values.Size = String(size);
            return values;
        }
        // Typing is applied at once. Controls stay enabled meanwhile, so the field keeps focus.
        function liveText() {
            textTouched = true;
            if (pending || snapshot().busy) return;
            const size = Number($('Size').value), validSize = validSizeValue(size);
            const values = changedText(size);
            try {
                if (Object.keys(values).length && options.onText(values) === false) throw new Error('Текст не застосовано. Перевірте повідомлення редактора.');
                textTouched = !validSize;
                $('Status').textContent = validSize ? '' : sizeError;
            } catch (error) { $('Status').textContent = error?.message || 'Не вдалося застосувати зміни. Спробуйте ще раз.'; }
        }
        function navigate(next) {
            if (pending || snapshot().busy) return;
            if (step === 2 && textTouched && next !== 2)
                action(async () => { await commitText(); go(next); }, 'Текст і розмір часу застосовано.');
            else go(next);
        }
        for (let i = 0; i < 4; i++) $('Step' + i).addEventListener('click', () => navigate(i));
        $('Previous').addEventListener('click', () => navigate(step - 1));
        $('Next').addEventListener('click', () => navigate(step + 1));
        $('Goal').addEventListener('change', recommendation);
        $('Goal').value = 'simple';
        $('UseBase').addEventListener('click', () => action(async () => {
            if (await options.onPreset(recommendation(), snapshot().scope) === false)
                throw new Error('Основу не змінено. Перевірте повідомлення редактора.');
            textTouched = false; step = 1;
        }, 'Основу відкрито.'));
        for (const [name, values] of Object.entries(PALETTES)) $('Palette' + name).addEventListener('click', () => action(() => options.onPalette({ ...values }), 'Палітру застосовано.'));
        for (const name of ['Heading', 'Footer', 'Size']) $(name).addEventListener('input', liveText);
        $('Finish').addEventListener('click', () => { if (!pending && !snapshot().busy && snapshot().valid !== false) options.onFinish(); });
        $('Copy').addEventListener('click', () => { if (!pending && !snapshot().busy && snapshot().valid !== false) options.onCopy?.(); });
        refresh();
        return { refresh, open(next = 0) { root.open = true; go(next); }, snapshot: () => ({ step, pending }) };
    }
    global.ScheduleTemplateWizard = Object.freeze({ create, contrast, readability });
})(window);
