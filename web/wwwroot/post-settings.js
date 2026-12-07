(function () {
    'use strict';

    const MAX_CAPTION = 1024;
    const MAX_IMAGE_TEMPLATE_BYTES = 256 * 1024;
    const IMAGE_TEMPLATE_CONCEPT_IDS = ['timeline', 'agenda', 'radial', 'mosaic'];
    const IMAGE_TEMPLATE_PRESET_IDS = ['minimal', 'dark', 'contrast', 'compact', 'bolt', 'intervals', ...IMAGE_TEMPLATE_CONCEPT_IDS];
    const IMAGE_TEMPLATE_IDS = ['standard', 'numeric', ...IMAGE_TEMPLATE_PRESET_IDS, 'custom'];
    const imageTemplateLabel = id => ({ standard: 'Kyiv Digital (стандартний)', numeric: 'Kyiv Digital: групи колонками',
        intervals: 'Kyiv Digital: інтервали відключень',
        minimal: 'Світлий мінімалізм', dark: 'Темний', contrast: 'Високий контраст', compact: 'Компактна таблиця',
        bolt: 'Стиль ДТЕК', timeline: 'Часові смуги', agenda: 'Список інтервалів', radial: 'Радіальний графік', mosaic: 'Мозаїка годин',
        custom: 'Власний HTML-шаблон' })[id] || 'Kyiv Digital (стандартний)';

    const DEFAULT_PREFIXES = {
        datePrefix: '\u{1F4C5}',
        addressPrefix: '\u{1F3E0}',
        groupPrefix: '\u{1F50C}',
        outagePrefix: '\u{1F534}',
        possiblePrefix: '\u{1F7E0}',
        infoPrefix: '\u2139\uFE0F',
        updateTimePrefix: '\u{1F552}',
        noOutagePrefix: '\u2705',
        noDataPrefix: '\u26A0\uFE0F',
        totalOutagePrefix: '\u23F1'
    };

    const TOGGLE_IDS = [
        'showDateLine', 'showAddressLine', 'showGroupLine',
        'showOutageTimesLines', 'showOutageInfoLine', 'showUpdateTimeLine',
        'showWeekday', 'showOutageDuration', 'showTotalOutageHours',
        'multilineIntervals', 'blankLineBetweenSections'
    ];

    const DEFAULT_TOGGLE_VALUES = {
        showDateLine: true,
        showAddressLine: true,
        showGroupLine: true,
        showOutageTimesLines: true,
        showOutageInfoLine: true,
        showUpdateTimeLine: true,
        showWeekday: true,
        showOutageDuration: false,
        showTotalOutageHours: false,
        multilineIntervals: false,
        blankLineBetweenSections: false
    };

    const PREFIX_IDS = [
        'datePrefix', 'addressPrefix', 'groupPrefix', 'outagePrefix',
        'possiblePrefix', 'infoPrefix', 'updateTimePrefix', 'noOutagePrefix',
        'noDataPrefix', 'totalOutagePrefix'
    ];

    const PRESETS = {
        std: {
            showDateLine: true, showAddressLine: true, showGroupLine: true,
            showOutageTimesLines: true, showOutageInfoLine: true, showUpdateTimeLine: true,
            showWeekday: true, showOutageDuration: false, showTotalOutageHours: false,
            multilineIntervals: false, blankLineBetweenSections: false
        },
        list: {
            showDateLine: true, showAddressLine: true, showGroupLine: true,
            showOutageTimesLines: true, showOutageInfoLine: true, showUpdateTimeLine: true,
            showWeekday: true, showOutageDuration: true, showTotalOutageHours: true,
            multilineIntervals: true, blankLineBetweenSections: true
        },
        channel: {
            showDateLine: true, showAddressLine: true, showGroupLine: true,
            showOutageTimesLines: true, showOutageInfoLine: true, showUpdateTimeLine: false,
            showWeekday: true, showOutageDuration: true, showTotalOutageHours: true,
            multilineIntervals: true, blankLineBetweenSections: true
        },
        compact: {
            showDateLine: true, showAddressLine: false, showGroupLine: true,
            showOutageTimesLines: true, showOutageInfoLine: false, showUpdateTimeLine: false,
            showWeekday: false, showOutageDuration: true, showTotalOutageHours: false,
            multilineIntervals: false, blankLineBetweenSections: false
        }
    };

    let subscriptionMeta = null;
    let apiBase = '/api';
    let submitting = false;
    let submissionPayload = null;
    let previewMode = 'outages'; // 'outages' | 'clear' | 'nodata'
    let step = 0;
    let saved = false;
    let locked = false;
    let loadedPreferences = null;
    let capabilities = {};
    let initialValue = '';
    let customImageTemplateHtml = null;
    let customImageTemplateError = '';
    let rejectedImageTemplateHtml = null;
    let imageTemplateReadRevision = 0;
    let imageTemplateReadPending = false;
    let imageTemplateCatalog = new Map();
    let imageTemplateDefaultCss = '';
    let imageTemplateIdKnown = false;
    // Like imageTemplateId: an older API can omit the option, and a save must then not switch it off.
    let scheduleChangesKnown = false;
    // Like scheduleChangesKnown: the three quiet-hours fields are sent only by a form that received them.
    let quietHoursKnown = false;
    const hourLabel = hour => String(hour).padStart(2, '0') + ':00';
    // The hour lists exist before any saved value is applied to them, whatever runs first.
    // The form may be an older page without the quiet-hours block: then nothing here runs and nothing is sent.
    const hasQuietHours = () => Boolean($('quietHoursEnabled') && $('quietHoursStart') && $('quietHoursEnd') && $('quietHoursRange'));
    function ensureQuietHourOptions() {
        if (!hasQuietHours()) return;
        for (const id of ['quietHoursStart', 'quietHoursEnd'])
            if (typeof $(id).add === 'function' && typeof Option === 'function' && !$(id).options?.length)
                for (let hour = 0; hour < 24; hour++) $(id).add(new Option(hourLabel(hour), String(hour)));
    }
    function syncQuietHours() {
        if (!hasQuietHours()) return;
        ensureQuietHourOptions();
        const enabled = Boolean($('quietHoursEnabled').checked);
        $('quietHoursStart').disabled = $('quietHoursEnd').disabled = !enabled;
        $('quietHoursRange').classList.toggle('is-off', !enabled);
    }
    let imageTemplateHtmlKnown = false;
    let imageTemplateSelectionChanged = false;
    let templateBuilderOpen = false;
    let templateBuilderDraft = null;
    let templateBuilderInitialDraft = null;
    let templateBuilderBaseId = null;
    let templateBuilderImportPending = false;
    let templateBuilderRevision = 0;
    let templateBuilderTimer = null;
    let templateBuilderWizard = null;
    let templateBuilderTags = null;
    let browserTemplateTransfer = null;
    const tg = window.Telegram && window.Telegram.WebApp;
    const preferenceIds = ['enabled', 'notifyOnScheduleChanges', 'notifyOnRestorationTimeChanges',
        'deleteOldMessageOnScheduleUpdate'];
    // DTEK house reports are one three-way choice: every kind, emergency only, or none.
    const outageModeOf = p => !p.notifyOnOutageInfoChanges ? 'off' : p.dtekOutageEmergencyOnly ? 'emergency' : 'all';
    const selectedOutageMode = () => {
        const value = $('dtekOutageMode').value;
        return value === 'emergency' || value === 'off' ? value : 'all';
    };

    const params = new URLSearchParams(window.location.search);
    const subscriptionId = params.get('subscriptionId') || '';
    // The bot's link to the website editor for this subscription: the editor opens bound to it and can
    // save the design straight back to the bot. Kept for reloads of this tab only.
    const editorGrant = (() => {
        const key = 'dtek-post-settings-editor-grant-v1:' + subscriptionId;
        const valid = value => /^[A-Za-z0-9_-]{43}$/.test(value || '') ? value : '';
        try {
            const url = new URL(window.location.href);
            const fragment = new URLSearchParams(url.hash.slice(1));
            const supplied = fragment.getAll('editor');
            if (supplied.length) {
                fragment.delete('editor');
                url.hash = fragment.toString();
                window.history.replaceState(window.history.state, '', url.pathname + url.search + url.hash);
                const grant = supplied.length === 1 ? valid(supplied[0]) : '';
                try { grant ? window.sessionStorage?.setItem(key, grant) : window.sessionStorage?.removeItem(key); } catch { /* Keep it in memory. */ }
                return grant;
            }
            return valid(window.sessionStorage?.getItem(key));
        } catch { return ''; }
    })();

    const $ = id => document.getElementById(id);

    async function resolveApiPrefix() {
        try {
            const resp = await window.TelegramWebAppRequest.fetch('/api-prefix');
            if (resp.ok) {
                const data = await resp.json();
                if (data.apiPrefix) {
                    apiBase = '/' + data.apiPrefix.replace(/^\/+|\/+$/g, '');
                }
            }
        } catch (error) {
            if (error?.status === 401) throw error;
            // keep default
        }
    }

    async function init() {
        if (!subscriptionId) {
            showError('Відкрийте налаштування потрібної адреси з меню бота.');
            return;
        }

        try {
            await resolveApiPrefix();
            const resp = await window.TelegramWebAppRequest.fetch(apiBase + '/post-settings?subscriptionId=' + encodeURIComponent(subscriptionId));
            if (!resp.ok) {
                showError(resp.status === 404 ? 'Це підключення вже недоступне. Відкрийте список адрес у боті.'
                    : 'Не вдалося завантажити налаштування. Відкрийте форму з бота ще раз.');
                return;
            }

            const data = await resp.json();
            imageTemplateDefaultCss = typeof data.imageTemplateDefaultCss === 'string' ? data.imageTemplateDefaultCss : '';
            imageTemplateCatalog = new Map((Array.isArray(data.imageTemplates) ? data.imageTemplates : [])
                .filter(preset => preset && IMAGE_TEMPLATE_IDS.includes(preset.id) && preset.id !== 'custom' && typeof preset.html === 'string')
                .map(preset => [preset.id, preset]));
            subscriptionMeta = {
                addressLabel: data.addressLabel || '',
                groupKey: data.groupKey || '',
                groupLabel: data.groupLabel || '',
                isAllGroupsSubscription: typeof data.isAllGroupsSubscription === 'boolean'
                    ? data.isAllGroupsSubscription : !data.groupKey,
                destinationLabel: data.destinationLabel || 'Підключений чат',
                // The groups this region really has, so the preview matches what the bot will draw.
                groupKeys: Array.isArray(data.groupKeys) ? data.groupKeys : undefined
            };
            // A design with a column per group cannot hold a region with many groups, so it is not offered.
            const unsuitable = Array.isArray(data.unsuitableImageTemplates) ? data.unsuitableImageTemplates : [];
            for (const option of $('imageTemplateId').options || [])
                option.hidden = option.disabled = unsuitable.includes(option.value);
            const groupsHint = $('imageTemplateGroupsHint');
            if (groupsHint) {
                groupsHint.hidden = unsuitable.length === 0;
                groupsHint.textContent = unsuitable.length === 0 ? '' : 'У цьому регіоні ' + (subscriptionMeta.groupKeys?.length || 'багато')
                    + ' груп, тому дизайни з групами в колонках приховано: вони розраховані щонайбільше на 12.';
            }

            $('addressInfo').textContent = data.addressLabel || '';
            $('destinationInfo').textContent = 'Надсилатимемо: ' + subscriptionMeta.destinationLabel;
            loadedPreferences = data.preferences || null;
            capabilities = data.capabilities || {};
            if (loadedPreferences) {
                preferenceIds.forEach(id => { $(id).checked = Boolean(loadedPreferences[id]); });
                $('dtekOutageMode').value = outageModeOf(loadedPreferences);
                $('reminderMinutes').value = String(loadedPreferences.reminderMinutes || 0);
            }
            populateForm(data.settings || {});
            $('loadingState').style.display = 'none';
            $('settingsForm').style.display = '';
            updatePreview();
            initialValue = currentValue();
            showStep(loadedPreferences ? 0 : 1, false);
        } catch (e) {
            showError(e?.status === 401 ? e.message : 'Не вдалося з’єднатися з ботом. Відкрийте форму ще раз.');
        }
    }

    function showError(msg) {
        tg?.MainButton?.hide?.();
        tg?.BackButton?.hide?.();
        $('loadingState').style.display = 'none';
        $('errorState').style.display = '';
        $('errorState').textContent = msg;
    }

    function collectPreferences() {
        if (!loadedPreferences) return null;
        const result = {};
        preferenceIds.forEach(id => { result[id] = Boolean($(id).checked); });
        const outageMode = selectedOutageMode();
        result.notifyOnOutageInfoChanges = outageMode !== 'off';
        // With notices off the saved kind is irrelevant and stays as it was.
        result.dtekOutageEmergencyOnly = outageMode === 'off'
            ? Boolean(loadedPreferences.dtekOutageEmergencyOnly) : outageMode === 'emergency';
        result.reminderMinutes = Number($('reminderMinutes').value);
        // Hidden unsupported settings remain untouched, including legacy values.
        if (!capabilities.scheduleReminders) result.reminderMinutes = loadedPreferences.reminderMinutes || 0;
        if (!capabilities.houseOutageNotifications) {
            ['notifyOnOutageInfoChanges', 'dtekOutageEmergencyOnly', 'notifyOnRestorationTimeChanges']
                .forEach(id => { result[id] = Boolean(loadedPreferences[id]); });
        }
        return result;
    }

    function currentValue() {
        return JSON.stringify({ settings: collectSettings(), preferences: collectPreferences() });
    }

    function updateClosingConfirmation() {
        if (!initialValue || saved) return;
        if (currentValue() !== initialValue || (templateBuilderDraft !== null && templateBuilderDraft !== templateBuilderInitialDraft)) tg?.enableClosingConfirmation?.();
        else tg?.disableClosingConfirmation?.();
    }

    function syncPreferences() {
        $('houseOutagesOption').hidden = !capabilities.houseOutageNotifications;
        $('reminderOption').hidden = !capabilities.scheduleReminders;
        $('restorationOption').hidden = !capabilities.houseOutageNotifications || selectedOutageMode() === 'off';
    }

    function renderSummary() {
        const p = collectPreferences();
        const rows = [['Адреса', subscriptionMeta.addressLabel], ['Куди', subscriptionMeta.destinationLabel]];
        if (p) {
            rows.push(['Підключення', p.enabled ? 'Активне' : 'На паузі'],
                ['Зміни графіка', p.notifyOnScheduleChanges ? 'Сповіщати' : 'Без сповіщень']);
            if (capabilities.houseOutageNotifications) {
                rows.push(['Повідомлення ДТЕК', !p.notifyOnOutageInfoChanges ? 'Не надсилати'
                    : p.dtekOutageEmergencyOnly ? 'Лише аварійні' : 'Усі: аварійні, стабілізаційні та планові']);
                if (p.notifyOnOutageInfoChanges) rows.push(['Зміни часу відновлення', p.notifyOnRestorationTimeChanges ? 'Сповіщати' : 'Без сповіщень']);
            }
            if (capabilities.scheduleReminders) rows.push(['Нагадування', p.reminderMinutes ? 'За ' + p.reminderMinutes + ' хвилин' : 'Вимкнено']);
            rows.push(['Попередній графік', p.deleteOldMessageOnScheduleUpdate ? 'Видаляти після оновлення' : 'Залишати в чаті']);
        }
        const appearance = collectSettings();
        rows.push(['Шаблон зображення', imageTemplateLabel(appearance.imageTemplateId)]);
        const preset = Object.entries(PRESETS).find(([, values]) =>
            Object.entries(values).every(([key, value]) => appearance[key] === value))?.[0];
        rows.push(['Вигляд повідомлень', ({ std: 'Стандартний', list: 'Наочний списком',
            channel: 'Для каналу / ОСББ', compact: 'Компактний' })[preset] || 'Власні налаштування']);
        if (appearance.customAddressText) rows.push(['Назва адреси', appearance.customAddressText]);
        const summary = $('settingsSummary');
        summary.replaceChildren();
        rows.forEach(([label, value]) => {
            const term = document.createElement('dt'), description = document.createElement('dd');
            term.textContent = label;
            description.textContent = value;
            summary.append(term, description);
        });
    }

    function syncNativeButtons() {
        if (templateBuilderOpen) { tg?.MainButton?.hide?.(); tg?.BackButton?.show?.(); return; }
        if (saved) { tg?.MainButton?.hide?.(); tg?.BackButton?.hide?.(); return; }
        const button = step === 2 ? $('saveBtn') : $('stepNextBtn');
        tg?.MainButton?.setText?.(button.textContent);
        tg?.MainButton?.show?.();
        if (button.disabled || submitting) tg?.MainButton?.disable?.();
        else tg?.MainButton?.enable?.();
        if (submitting) tg?.MainButton?.showProgress?.();
        else tg?.MainButton?.hideProgress?.();
        if (step > (loadedPreferences ? 0 : 1) && !locked) tg?.BackButton?.show?.();
        else tg?.BackButton?.hide?.();
    }

    function showStep(next, focus = true) {
        if (locked) return;
        step = next;
        ['notificationsStep', 'appearanceStep', 'reviewStep'].forEach((id, index) => { $(id).hidden = index !== step; });
        ['progressNotifications', 'progressAppearance', 'progressReview'].forEach((id, index) => {
            if (index === step) $(id).setAttribute?.('aria-current', 'step');
            else $(id).removeAttribute?.('aria-current');
        });
        $('stepBackBtn').hidden = step === (loadedPreferences ? 0 : 1);
        $('stepNextBtn').hidden = step === 2;
        $('saveBtn').hidden = step !== 2;
        $('stepNextBtn').textContent = step === 0 ? 'Далі: вигляд' : 'Далі: перевірити';
        syncPreferences();
        if (step === 2) renderSummary();
        if (focus) {
            $(['notificationsTitle', 'appearanceTitle', 'reviewTitle'][step]).focus?.();
            window.scrollTo?.({ top: 0, behavior: 'auto' });
        }
        syncNativeButtons();
        if (step === 1) updateImagePreview();
    }

    function nextStep() {
        if (!locked && step < 2 && (step !== 1 || validateImageTemplateSelection())) showStep(step + 1);
    }
    function previousStep() { if (!locked && step > (loadedPreferences ? 0 : 1)) showStep(step - 1); }

    function populateForm(s) {
        cancelImageTemplateRead();
        imageTemplateIdKnown = Object.prototype.hasOwnProperty.call(s, 'imageTemplateId');
        scheduleChangesKnown = Object.prototype.hasOwnProperty.call(s, 'showScheduleChanges');
        quietHoursKnown = hasQuietHours() && Object.prototype.hasOwnProperty.call(s, 'quietHoursEnabled');
        if (hasQuietHours()) {
            ensureQuietHourOptions();
            $('quietHoursEnabled').checked = s.quietHoursEnabled === true;
            $('quietHoursStart').value = String(Number.isInteger(s.quietHoursStart) ? s.quietHoursStart : 22);
            $('quietHoursEnd').value = String(Number.isInteger(s.quietHoursEnd) ? s.quietHoursEnd : 7);
            syncQuietHours();
        }
        $('showScheduleChanges').checked = s.showScheduleChanges === true;
        imageTemplateHtmlKnown = Object.prototype.hasOwnProperty.call(s, 'customImageTemplateHtml');
        imageTemplateSelectionChanged = false;
        const imageTemplateId = s.imageTemplateId === 'splitday' ? 'radial' : s.imageTemplateId;
        $('imageTemplateId').value = IMAGE_TEMPLATE_IDS.includes(imageTemplateId) ? imageTemplateId : 'standard';
        // The standard design is the one Kyiv Digital; the old separate variant drew the same cells.
        // A subscription that already uses it keeps it, so opening the settings never changes the design.
        for (const option of $('imageTemplateId').options || [])
            if (option.value === 'numeric') option.hidden = option.disabled = $('imageTemplateId').value !== 'numeric';
            // Intervals changes only the regional table; an address image would look exactly like the standard one.
            else if (option.value === 'intervals')
                option.hidden = option.disabled = subscriptionMeta?.isAllGroupsSubscription === false && $('imageTemplateId').value !== 'intervals';
        customImageTemplateHtml = null;
        customImageTemplateError = '';
        rejectedImageTemplateHtml = null;
        if (s.customImageTemplateHtml) {
            try { customImageTemplateHtml = normalizeImageTemplate(s.customImageTemplateHtml); }
            catch (error) { customImageTemplateError = error.message; }
        }
        $('customImageTemplateFile').value = '';
        syncImageTemplateControls();
        $('headerText').value = s.headerText || '';
        $('footerText').value = s.footerText || '';
        $('customAddressText').value = s.customAddressText || '';

        TOGGLE_IDS.forEach(id => {
            const defaultVal = DEFAULT_TOGGLE_VALUES[id];
            if (typeof s[id] === 'boolean') {
                $(id).checked = s[id];
            } else {
                $(id).checked = defaultVal;
            }
        });

        PREFIX_IDS.forEach(id => {
            $(id).value = s[id] || '';
        });

        syncDisabledStates();
        updateCharLimit('headerText', 'headerLimit', 200);
        updateCharLimit('footerText', 'footerLimit', 200);
        updateCharLimit('customAddressText', 'customAddressLimit', 120);
        highlightActivePreset();
        updateClosingConfirmation();
    }

    function syncDisabledStates() {
        const prefixMap = {
            showDateLine: 'datePrefix',
            showAddressLine: 'addressPrefix',
            showGroupLine: 'groupPrefix',
            showOutageTimesLines: 'outagePrefix',
            showOutageInfoLine: 'infoPrefix',
            showUpdateTimeLine: 'updateTimePrefix'
        };

        Object.keys(prefixMap).forEach(toggleId => {
            const prefixId = prefixMap[toggleId];
            $(prefixId).disabled = !$(toggleId).checked;
        });

        const timesEnabled = $('showOutageTimesLines').checked;
        $('possiblePrefix').disabled = !timesEnabled;
        $('totalOutagePrefix').disabled = !timesEnabled || !$('showTotalOutageHours').checked;
    }

    function collectSettings() {
        const s = {};
        // An older API can omit these fields; a caption edit must preserve the server's current design.
        if (imageTemplateIdKnown) s.imageTemplateId = $('imageTemplateId').value || 'standard';
        if (scheduleChangesKnown) s.showScheduleChanges = Boolean($('showScheduleChanges').checked);
        if (quietHoursKnown) {
            s.quietHoursEnabled = Boolean($('quietHoursEnabled').checked);
            s.quietHoursStart = Number($('quietHoursStart').value);
            s.quietHoursEnd = Number($('quietHoursEnd').value);
        }
        if (imageTemplateHtmlKnown) s.customImageTemplateHtml = $('imageTemplateId').value !== 'custom'
            && customImageTemplateHtml === rejectedImageTemplateHtml ? null : customImageTemplateHtml;
        TOGGLE_IDS.forEach(id => {
            s[id] = Boolean($(id).checked);
        });
        PREFIX_IDS.forEach(id => {
            const val = ($(id).value || '').trim();
            s[id] = val || null;
        });
        s.customAddressText = ($('customAddressText').value || '').trim() || null;
        s.headerText = ($('headerText').value || '').trim() || null;
        s.footerText = ($('footerText').value || '').trim() || null;
        return s;
    }

    function normalizeImageTemplate(text) {
        return window.ScheduleTemplateCore.normalize(text);
    }

    function syncImageTemplateControls() {
        const custom = $('imageTemplateId').value === 'custom';
        $('customImageTemplateControls').hidden = !custom;
        $('exportImageTemplate').disabled = !customImageTemplateHtml;
        $('downloadSelectedImageTemplate').disabled = locked || (custom ? !customImageTemplateHtml : !imageTemplateCatalog.has($('imageTemplateId').value));
        const status = $('customImageTemplateStatus');
        status.textContent = imageTemplateReadPending ? 'Завантажую HTML-файл. Зачекайте...'
            : customImageTemplateError || (customImageTemplateHtml
            ? 'Власний шаблон готовий. Натисніть «Зберегти», щоб застосувати його.'
            : 'Створіть шаблон у конструкторі або імпортуйте свій HTML-файл.');
        status.className = 'save-status' + (imageTemplateReadPending ? '' : customImageTemplateError ? ' error' : customImageTemplateHtml ? ' ok' : '');
        if (!locked && !imageTemplateReadPending) {
            const transfer = getBrowserTemplateTransfer();
            if (browserTemplateData().html) transfer?.prepare();
            else transfer?.invalidate?.();
        }
    }

    function validateImageTemplateSelection() {
        if (imageTemplateReadPending) { syncImageTemplateControls(); return false; }
        if ($('imageTemplateId').value !== 'custom') return true;
        if (!imageTemplateHtmlKnown && !imageTemplateSelectionChanged) return true;
        if (!customImageTemplateHtml || customImageTemplateError) {
            customImageTemplateError ||= 'Завантажте HTML-файл власного шаблону або оберіть готовий вигляд.';
            syncImageTemplateControls();
            return false;
        }
        return true;
    }

    function cancelImageTemplateRead() {
        imageTemplateReadRevision++;
        imageTemplateReadPending = false;
    }

    function chooseCustomImageTemplateFile() {
        if (locked) return;
        cancelImageTemplateRead();
        const input = $('customImageTemplateFile');
        input.value = '';
        try {
            if (typeof input.showPicker === 'function') input.showPicker();
            else input.click();
        } catch {
            try { input.click(); }
            catch {
                $('customImageTemplateStatus').textContent = 'Не вдалося відкрити вибір файла. Перетягніть HTML сюди або натисніть «Вставити HTML-код».';
                return;
            }
        }
        $('customImageTemplateStatus').textContent = 'Оберіть HTML-файл. Якщо вікно не відкрилося, перетягніть файл сюди або натисніть «Вставити HTML-код».';
    }

    async function pasteCustomImageTemplate() {
        if (locked) return;
        cancelImageTemplateRead();
        if (templateBuilderDraft === null && !selectedTemplateHtml() && !selectedTemplateHtml('standard')) {
            const html = '<!doctype html><html lang="uk"><head><meta charset="utf-8"></head><body><main data-schedule-container>{{schedule}}</main></body></html>';
            templateBuilderInitialDraft = html;
            setTemplateBuilderDraft(html, 'generated');
        }
        await openTemplateBuilder();
        if (!templateBuilderOpen) return;
        setTemplateBuilderTab(true);
        $('templateBuilderSource').focus?.();
        $('templateBuilderSource').select?.();
        $('templateBuilderStatus').textContent = 'Вставте повний HTML-код замість виділеного через Ctrl+V. Потім натисніть «Використати цей шаблон» і збережіть налаштування.';
    }

    function dragCustomImageTemplate(event) {
        if (!Array.from(event.dataTransfer?.types || []).includes('Files')) return;
        event.preventDefault();
        if (!locked) {
            $('customImageTemplateDropZone').classList.add?.('is-dragging');
            if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy';
        }
    }

    function dropCustomImageTemplate(event) {
        event.preventDefault();
        $('customImageTemplateDropZone').classList.remove?.('is-dragging');
        if (locked) return;
        const files = event.dataTransfer?.files;
        if (!files?.length) return;
        if (files.length !== 1) {
            $('customImageTemplateStatus').textContent = 'Перетягніть лише один HTML-файл.';
            return;
        }
        return uploadImageTemplate({ target: { files, value: '' } });
    }

    async function uploadImageTemplate(event) {
        if (locked) return;
        const file = event.target.files?.[0];
        if (!file) return;
        const revision = ++imageTemplateReadRevision;
        imageTemplateReadPending = true;
        customImageTemplateError = '';
        syncImageTemplateControls();
        try {
            if (file.size > MAX_IMAGE_TEMPLATE_BYTES) throw new Error('Файл шаблону перевищує 256 КіБ.');
            const normalized = normalizeImageTemplate(await file.text());
            if (locked || revision !== imageTemplateReadRevision) return;
            imageTemplateReadPending = false;
            customImageTemplateHtml = normalized;
            templateBuilderDraft = null;
            templateBuilderBaseId = null;
            $('openTemplateBuilder').textContent = 'Відкрити конструктор';
            rejectedImageTemplateHtml = null;
            customImageTemplateError = '';
            $('imageTemplateId').value = 'custom';
            imageTemplateIdKnown = imageTemplateHtmlKnown = imageTemplateSelectionChanged = true;
            submissionPayload = null;
            syncImageTemplateControls();
            $('customImageTemplateStatus').textContent = 'Завантажено: ' + file.name + '. Натисніть «Зберегти», щоб застосувати.';
            updatePreview();
        } catch (error) {
            if (locked || revision !== imageTemplateReadRevision) return;
            imageTemplateReadPending = false;
            customImageTemplateError = error.message || 'Не вдалося завантажити шаблон.';
            syncImageTemplateControls();
        } finally {
            if (revision === imageTemplateReadRevision) {
                imageTemplateReadPending = false;
                event.target.value = '';
            }
        }
    }

    function downloadImageTemplateSample() {
        if (imageTemplateCatalog.has('standard')) {
            downloadTemplateHtml(imageTemplateCatalog.get('standard').html, 'schedule-template-standard.html');
        } else {
            openBrowserTemplateEditor();
        }
    }

    function getPrefix(id) {
        const val = ($(id).value || '').trim();
        return val || DEFAULT_PREFIXES[id] || '';
    }

    function formatIntervalBlock(prefix, label, slots, showDuration, multiline) {
        if (!multiline) {
            const joined = slots.map(slot => showDuration ? (slot.range + ' (' + slot.duration + ')') : slot.range).join(', ');
            return prefix + ' ' + label + ': ' + joined;
        }

        const lines = [prefix + ' ' + label + ':'];
        slots.forEach(slot => {
            const range = slot.range.replace('-', ' - ');
            lines.push('• ' + (showDuration ? (range + ' (' + slot.duration + ')') : range));
        });
        return lines.join('\n');
    }

    function buildPreview() {
        if (!subscriptionMeta) return '';

        const s = collectSettings();
        const now = new Date();
        const dayNames = ['неділя', 'понеділок', 'вівторок', 'середа', 'четвер', "п'ятниця", 'субота'];
        const dd = String(now.getDate()).padStart(2, '0');
        const mm = String(now.getMonth() + 1).padStart(2, '0');
        const yyyy = now.getFullYear();
        const dateStr = s.showWeekday
            ? (dd + '.' + mm + '.' + yyyy + ' (' + dayNames[now.getDay()] + ')')
            : (dd + '.' + mm + '.' + yyyy);

        const headerSection = [];
        const metaSection = [];
        const scheduleSection = [];
        const detailsSection = [];
        const footerSection = [];

        if (s.headerText) {
            headerSection.push(s.headerText);
        }

        if (s.showDateLine !== false) {
            metaSection.push(getPrefix('datePrefix') + ' На сьогодні: ' + dateStr);
        }

        if (s.showAddressLine !== false) {
            const addr = s.customAddressText || subscriptionMeta.addressLabel || 'вул. Прикладна, 1';
            metaSection.push(getPrefix('addressPrefix') + ' ' + addr);
        }

        if (s.showGroupLine !== false) {
            const label = subscriptionMeta.isAllGroupsSubscription ? 'Усі групи'
                : subscriptionMeta.groupLabel || subscriptionMeta.groupKey || 'Група 1.1';
            metaSection.push(getPrefix('groupPrefix') + ' ' + label);
        }

        if (previewMode === 'nodata') {
            scheduleSection.push(getPrefix('noDataPrefix') + ' Дані графіка для цієї доби недоступні');
        } else if (previewMode === 'clear') {
            scheduleSection.push(getPrefix('noOutagePrefix') + ' Відключень за графіком не очікується');
        } else if (s.showOutageTimesLines !== false) {
            const mandatorySlots = [
                { range: '00:00-04:00', duration: '4 год' },
                { range: '10:00-14:00', duration: '4 год' },
                { range: '20:00-24:00', duration: '4 год' }
            ];
            const probableSlots = [
                { range: '04:00-06:00', duration: '2 год' },
                { range: '14:00-16:00', duration: '2 год' }
            ];
            scheduleSection.push(formatIntervalBlock(getPrefix('outagePrefix'), 'Відключення', mandatorySlots, s.showOutageDuration, s.multilineIntervals));
            scheduleSection.push(formatIntervalBlock(getPrefix('possiblePrefix'), 'Можливі', probableSlots, s.showOutageDuration, s.multilineIntervals));

            if (s.showTotalOutageHours) {
                scheduleSection.push(getPrefix('totalOutagePrefix') + ' Всього без світла: 12 год (+4 год можливі)');
            }
        }

        if (previewMode === 'outages' && s.showOutageInfoLine !== false) {
            detailsSection.push(getPrefix('infoPrefix') + ' Планові роботи до 14:00');
        }

        if (s.showUpdateTimeLine !== false) {
            const hh = String(now.getHours()).padStart(2, '0');
            const mi = String(now.getMinutes()).padStart(2, '0');
            detailsSection.push(getPrefix('updateTimePrefix') + ' Оновлено: ' + dd + '.' + mm + '.' + yyyy + ' ' + hh + ':' + mi);
        }

        if (s.footerText) {
            footerSection.push(s.footerText);
        }

        const nonEmpty = [headerSection, metaSection, scheduleSection, detailsSection, footerSection]
            .filter(section => section.length > 0)
            .map(section => section.join('\n'));

        return nonEmpty.join(s.blankLineBetweenSections ? '\n\n' : '\n');
    }

    function highlightActivePreset() {
        const s = collectSettings();
        const map = {
            presetStd: PRESETS.std,
            presetList: PRESETS.list,
            presetChannel: PRESETS.channel,
            presetCompact: PRESETS.compact
        };

        Object.keys(map).forEach(btnId => {
            const def = map[btnId];
            const matches = Object.keys(def).every(key => Boolean(s[key]) === Boolean(def[key]));
            $(btnId).classList.toggle('active', matches);
        });
    }

    function applyPreset(presetKey) {
        const def = PRESETS[presetKey];
        if (!def) return;
        Object.keys(def).forEach(key => {
            $(key).checked = def[key];
        });
        submissionPayload = null;
        syncDisabledStates();
        highlightActivePreset();
        updatePreview();
    }

    function resetAllToDefaults() {
        populateForm({});
        templateBuilderDraft = templateBuilderInitialDraft = templateBuilderBaseId = null;
        $('openTemplateBuilder').textContent = 'Відкрити конструктор';
        imageTemplateIdKnown = imageTemplateHtmlKnown = imageTemplateSelectionChanged = true;
        scheduleChangesKnown = true;
        submissionPayload = null;
        updatePreview();
    }

    function setPreviewMode(mode) {
        previewMode = mode;
        for (const [id, value] of [['tabOutages', 'outages'], ['tabClear', 'clear'], ['tabNoData', 'nodata']]) {
            $(id).classList.toggle('active', mode === value);
            $(id).setAttribute?.('aria-pressed', String(mode === value));
        }
        updatePreview();
    }

    // The fixed preview heights fit twelve groups. Layouts that stack the groups one under another
    // grow with the number the region really has, otherwise the frame would cut the example off.
    function groupPreviewHeight(height, html) {
        const count = subscriptionMeta?.isAllGroupsSubscription !== false && Array.isArray(subscriptionMeta?.groupKeys)
            ? subscriptionMeta.groupKeys.length : 0;
        const layout = window.ScheduleTemplateCore.layoutOf(html || '');
        return count <= 12 || layout === 'numeric' ? height : Math.min(32768, Math.ceil(height * count / 12));
    }

    function updatePreview() {
        updateImagePreview();
        const text = buildPreview();
        $('previewBubble').textContent = text;
        const len = text.length;
        const counter = $('previewCounter');
        counter.textContent = len + ' / ' + MAX_CAPTION + ' символів';
        counter.classList.toggle('over', len > MAX_CAPTION);
        highlightActivePreset();
        updateClosingConfirmation();
    }

    function updateImagePreview() {
        const preview = $('imageTemplatePreview');
        if (!preview?.replaceChildren || !document.createElement) return;
        const id = $('imageTemplateId').value || 'standard';
        const frame = $('customImageTemplatePreview');
        const viewport = $('customImageTemplateViewport');
        const preset = imageTemplateCatalog.get(id);
        const templateHtml = id === 'custom' ? customImageTemplateHtml : preset?.html;
        const useFrame = id === 'custom' || Boolean(templateHtml);
        preview.hidden = useFrame;
        frame.hidden = !useFrame;
        viewport.hidden = !useFrame;
        const description = $('imageTemplateDescription');
        const singleGroup = subscriptionMeta?.isAllGroupsSubscription === false;
        const conceptDescriptions = {
            timeline: singleGroup ? 'Доба на часовій смузі: кожен сегмент — 30 хвилин. Нижче — години з переходами стану.'
                : 'Окрема часова смуга для кожної групи. Один сегмент дорівнює 30 хвилинам.',
            agenda: singleGroup ? 'Послідовні інтервали зі станом і тривалістю. Сусідні півгодини з однаковим станом об’єднані.'
                : 'Картки груп зі списками інтервалів, станами та їхньою тривалістю.',
            radial: singleGroup ? 'Два концентричні кола: внутрішнє — 00:00–12:00, зовнішнє — 12:00–24:00. Кожен сектор — 30 хвилин, час іде за годинниковою стрілкою.'
                : 'Для кожної групи — два концентричні кола: внутрішнє 00:00–12:00, зовнішнє 12:00–24:00. Час іде за годинниковою стрілкою.',
            mosaic: singleGroup ? 'Мозаїка з 24 годинних карток, великим часом і текстовими підписами стану.'
                : 'Окрема мозаїка 24 годин для кожної групи з позначеннями переходів о півгодині.'
        };
        description.textContent = preset && IMAGE_TEMPLATE_CONCEPT_IDS.includes(id) ? conceptDescriptions[id]
            : preset && singleGroup && !['standard', 'numeric', 'bolt', 'intervals'].includes(id)
            ? 'Для адреси або однієї групи графік показує 24 погодинні клітинки, по '
                + (id === 'compact' ? 'шість' : 'чотири') + ' в ряд.'
            : typeof preset?.description === 'string' ? preset.description : '';
        description.hidden = !description.textContent;
        if (useFrame) {
            const availableWidth = Math.max(1, viewport.clientWidth || (viewport.parentElement?.clientWidth || 344) - 24);
            const conceptHeight = {
                timeline: singleGroup ? 900 : 1500,
                agenda: singleGroup ? 1250 : 2100,
                radial: singleGroup ? 1400 : 2300,
                mosaic: singleGroup ? 1100 : 1950
            }[id];
            const previewWidth = preset?.previewWidth || (preset && (id === 'compact' || id === 'bolt' || IMAGE_TEMPLATE_CONCEPT_IDS.includes(id)) ? 1120 : 860);
            const previewHeight = preset?.previewHeight || (preset && conceptHeight ? conceptHeight
                : singleGroup ? preset && id === 'bolt' ? 400 : id === 'compact' && preset ? 720 : 900
                    : preset ? id === 'compact' || id === 'bolt' ? 850 : 1450 : 1450);
            const html = preset?.previewHtml ? protectTemplatePreview(preset.previewHtml)
                : templateHtml ? buildCustomTemplatePreview(templateHtml, true) : '';
            window.ScheduleTemplateCore.updatePreview(frame, html, { width: previewWidth, availableWidth,
                height: preset?.previewHtml ? previewHeight : groupPreviewHeight(previewHeight, templateHtml) });
            $('imageTemplatePreviewLabel').textContent = '📊 Приклад: ' + imageTemplateLabel(id);
            return;
        }
        window.ScheduleTemplateCore.cancelPreview(frame);
        preview.replaceChildren();
        const message = document.createElement('span');
        message.className = 'sample-unavailable';
        message.textContent = 'Попередній перегляд недоступний. Відкрийте налаштування ще раз.';
        preview.append(message);
        $('imageTemplatePreviewLabel').textContent = '📊 Приклад: ' + imageTemplateLabel(id);
    }

    function updateCharLimit(inputId, limitId, max) {
        const len = ($(inputId).value || '').length;
        const el = $(limitId);
        el.textContent = len + ' / ' + max;
        el.classList.toggle('over', len > max);
    }

    function buildCustomTemplatePreview(html) {
        return window.ScheduleTemplateCore.preview(html, { subscriptionMeta, defaultCss: imageTemplateDefaultCss,
            sampleChanges: Boolean($('showScheduleChanges')?.checked) });
    }

    function protectTemplatePreview(html) {
        if ($('showScheduleChanges').checked) {
            html = html.replace(/\bschedule-preview-change-(added|removed|changed)\b/g, 'schedule-change-$1')
                .replace(/<template id="schedule-preview-change-legend">([\s\S]*?)<\/template>/, '$1');
        }
        return window.ScheduleTemplateCore.protect(html);
    }

    function initializeTemplateBuilder() {
        const defaults = { Layout: 'numeric', Font: 'system', Background: '#e5e5e7', Panel: '#f8f8f9',
            Text: '#1d2129', Border: '#d7d8dd', On: '#ffffff', Off: '#182a4a', Maybe: '#d4d6db',
            Size: '15', Radius: '8', Heading: 'Графік відключень', Footer: '' };
        Object.entries(defaults).forEach(([name, value]) => { $('templateBuilder' + name).value = value; });
    }

    function selectedTemplateHtml(id = $('imageTemplateId').value) {
        return id === 'custom' ? customImageTemplateHtml : imageTemplateCatalog.get(id)?.html;
    }

    function browserTemplateData(html = selectedTemplateHtml(), filename) {
        let id = $('imageTemplateId').value || 'standard';
        if (!html && !filename) {
            const base = imageTemplateCatalog.get('standard') || imageTemplateCatalog.values().next().value;
            if (base) { html = base.html; id = base.id; }
        }
        return { html, scope: subscriptionMeta?.isAllGroupsSubscription ? 'region' : 'address',
            filename: filename || 'schedule-template-' + id + '.html',
            presetId: id !== 'custom' && html === selectedTemplateHtml(id) ? id : null };
    }

    function templateTransferStatus(message, details = {}) {
        $('templateDownloadStatus').textContent = message;
        $('templateDownloadStatus').className = 'option-hint' + (details.kind === 'error' ? ' error' : '');
        if (templateBuilderOpen) {
            $('templateBuilderTransferStatus').textContent = message;
            $('templateBuilderTransferStatus').className = 'option-hint' + (details.kind === 'error' ? ' error' : '');
        }
        const link = $('templateBrowserLink');
        if (!details.editorUrl && (details.kind === 'pending' || details.kind === 'error'))
            $('templateBrowserLinkWrap').hidden = true;
        if (details.editorUrl && link) {
            link.href = details.editorUrl;
            link.textContent = details.fallbackBase ? 'Відкрити базовий шаблон без перенесення змін ↗'
                : 'Відкрити сторінку редактора ↗';
            $('templateBrowserLinkWrap').hidden = false;
        }
    }

    function getBrowserTemplateTransfer() {
        if (!browserTemplateTransfer && window.TemplateEditorTransfer) {
            browserTemplateTransfer = window.TemplateEditorTransfer.create({
                request: (input, options) => window.TelegramWebAppRequest.fetch(input, options),
                apiBase: () => apiBase, subscriptionId, grant: () => editorGrant,
                getTemplate: () => browserTemplateData(), onStatus: templateTransferStatus
            });
        }
        return browserTemplateTransfer;
    }

    function openBrowserTemplateEditor() {
        if (locked) return;
        const transfer = getBrowserTemplateTransfer();
        if (transfer) transfer.openEditor();
        else templateTransferStatus('Редактор ще завантажується. Відкрийте налаштування ще раз.', { kind: 'error' });
    }

    function downloadTemplateHtml(html, filename) {
        if (!html || locked) return;
        const transfer = getBrowserTemplateTransfer();
        if (transfer) transfer.download(browserTemplateData(html, filename));
        else templateTransferStatus('Не вдалося відкрити завантаження. Відкрийте редактор на сайті.', { kind: 'error' });
    }

    function downloadSelectedImageTemplate() {
        const id = $('imageTemplateId').value;
        const html = selectedTemplateHtml(id);
        if (!html) { $('templateDownloadStatus').textContent = 'Шаблон ще не завантажений. Оберіть готовий вигляд або імпортуйте власний HTML.'; return; }
        downloadTemplateHtml(html, 'schedule-template-' + id + '.html');
    }

    function setTemplateBuilderTab(code) {
        if (!code && templateBuilderDraft !== null) {
            const html = renderTemplateBuilderPreview();
            if (!html) return;
            syncTemplateBuilderFields(html);
        }
        $('templateBuilderCode').hidden = !code;
        $('templateBuilderDesign').hidden = code;
        for (const [id, active] of [['templateBuilderCodeTab', code], ['templateBuilderDesignTab', !code]]) {
            $(id).className = 'preview-tab' + (active ? ' active' : '');
            $(id).setAttribute?.('aria-selected', String(active));
        }
    }

    function templateCssProperty(html, selector, names) {
        const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
        const matches = [...html.matchAll(new RegExp(escaped + '(?=\\s*[,\\{])[^{}]*\\{([^}]+)\\}', 'gi'))];
        for (const match of matches.reverse()) {
            const declarations = match[1].split(';').reverse();
            for (const declaration of declarations) {
                const colon = declaration.indexOf(':');
                if (colon < 0 || !names.includes(declaration.slice(0, colon).trim().toLowerCase())) continue;
                return declaration.slice(colon + 1).replace(/\s*!important\s*$/i, '').trim();
            }
        }
        return null;
    }

    function templateColorValue(html, value, depth = 0) {
        if (!value || depth > 8) return null;
        const variable = /^var\(\s*(--[a-z0-9-]+)\s*(?:,\s*(.+))?\)$/i.exec(value);
        if (variable) return templateColorValue(html, templateCssProperty(html, 'body', [variable[1]])
            || templateCssProperty(html, ':root', [variable[1]]) || variable[2], depth + 1);
        let color = value.trim();
        if (/^#[a-f0-9]{3}$/i.test(color)) return '#' + [...color.slice(1)].map(character => character + character).join('');
        if (/^#[a-f0-9]{6}$/i.test(color)) return color;
        // The browser normalizes named colors, HSL and RGB without rendering the template.
        const context = document.createElement?.('canvas').getContext?.('2d');
        if (context && (typeof CSS === 'undefined' || CSS.supports('color', color))) {
            context.fillStyle = color;
            color = context.fillStyle;
            if (/^#[a-f0-9]{6}$/i.test(color)) return color;
        }
        const rgb = /^rgba?\(\s*([\d.]+)(%)?\s*[, ]\s*([\d.]+)(%)?\s*[, ]\s*([\d.]+)(%)?(?:\s*[,/]\s*[\d.]+%?)?\s*\)$/i.exec(color);
        if (!rgb) return null;
        return '#' + [1, 3, 5].map(index => Math.min(255, Math.max(0, Math.round(Number(rgb[index]) * (rgb[index + 1] ? 2.55 : 1))))
            .toString(16).padStart(2, '0')).join('');
    }

    function syncTemplateBuilderFields(html) {
        initializeTemplateBuilder();
        const layout = window.ScheduleTemplateCore.layoutOf(html);
        $('templateBuilderLayout').value = ['standard', 'numeric'].includes(layout) ? layout : 'custom-layout';
        $('templateBuilderLayout').disabled = !['standard', 'numeric'].includes(layout);
        $('templateBuilderRadius').disabled = layout === 'radial';
        $('templateBuilderBorder').disabled = layout === 'radial';
        const property = (selector, name, pattern = '#[a-f0-9]{6}') => {
            const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
            const matches = [...html.matchAll(new RegExp(escaped + '(?=\\s*[,\\{])[^{}]*\\{([^}]+)\\}', 'gi'))];
            for (const match of matches.reverse()) {
                const value = new RegExp('(?:^|;)\\s*' + name + '\\s*:\\s*(' + pattern + ')', 'i').exec(match[1])?.[1];
                if (value) return value;
            }
            return null;
        };
        for (const [name, selectors, css] of [['Background', ['body'], 'background'], ['Panel', ['.sheet', '.page', '.panel'], 'background'],
            ['Text', ['body'], 'color'], ['On', ['.schedule-state-yes', '.legend-yes'], 'background'],
            ['Off', ['.schedule-state-no', '.legend-no'], 'background'], ['Maybe', ['.schedule-state-maybe', '.legend-maybe'], 'background']]) {
            const color = selectors.map(selector => templateColorValue(html,
                templateCssProperty(html, selector, css === 'background' ? ['background', 'background-color'] : [css]))).find(Boolean);
            if (color) $('templateBuilder' + name).value = color;
        }
        const border = property('.schedule-slot', 'border-color') || property('.schedule-slot', 'border', '[^;}]+')?.match(/#[a-f0-9]{6}/i)?.[0];
        if (border) $('templateBuilderBorder').value = border;
        const size = property('.schedule-time', 'font-size', '[0-9]+px');
        const radius = property('.schedule-slot', 'border-radius', '[0-9]+px');
        if (size) $('templateBuilderSize').value = String(parseInt(size, 10));
        if (radius) $('templateBuilderRadius').value = String(parseInt(radius, 10));
        const font = property('body', 'font-family', '[^;}]+')?.toLowerCase();
        if (font) $('templateBuilderFont').value = font.includes('verdana') ? 'verdana' : font.startsWith('arial') ? 'arial' : 'system';
        if (typeof DOMParser !== 'undefined') {
            const doc = new DOMParser().parseFromString(html, 'text/html');
            $('templateBuilderHeading').value = doc.querySelector('h1')?.textContent || 'Графік відключень';
            $('templateBuilderFooter').value = doc.getElementById('schedule-builder-footer')?.textContent || '';
        }
    }

    function syncTemplateBuilderBases() {
        const bases = $('templateBuilderBase');
        bases.replaceChildren();
        for (const id of IMAGE_TEMPLATE_IDS) {
            if (!selectedTemplateHtml(id)) continue;
            const option = document.createElement('option'); option.value = id; option.textContent = imageTemplateLabel(id); bases.append(option);
        }
        if (templateBuilderBaseId && !selectedTemplateHtml(templateBuilderBaseId)) {
            const option = document.createElement('option'); option.value = templateBuilderBaseId;
            option.textContent = templateBuilderBaseId === 'imported' ? 'Імпортований HTML' : 'Нова погодинна сітка';
            option.disabled = true; bases.append(option);
        }
        bases.value = templateBuilderDraft !== null && templateBuilderBaseId ? templateBuilderBaseId
            : selectedTemplateHtml() ? $('imageTemplateId').value : 'standard';
        $('loadTemplateBuilderBase').disabled = locked || !selectedTemplateHtml(bases.value);
    }

    function setTemplateBuilderDraft(html, baseId = templateBuilderBaseId) {
        templateBuilderRevision++;
        templateBuilderImportPending = false;
        templateBuilderBaseId = baseId;
        templateBuilderDraft = html;
        $('templateBuilderSource').value = html;
        syncTemplateBuilderBases();
        syncTemplateBuilderFields(html);
        renderTemplateBuilderPreview();
        updateClosingConfirmation();
    }

    async function openTemplateBuilder() {
        if (locked) return;
        cancelImageTemplateRead();
        syncTemplateBuilderBases();
        if (templateBuilderDraft === null) {
            const html = selectedTemplateHtml() || selectedTemplateHtml('standard');
            if (!html) {
                $('templateDownloadStatus').textContent = 'Завантажте приклад HTML нижче та імпортуйте його, щоб відкрити редактор.';
                return;
            }
            templateBuilderInitialDraft = html;
            setTemplateBuilderDraft(html, selectedTemplateHtml() ? $('imageTemplateId').value : 'standard');
        }
        templateBuilderOpen = true;
        const dialog = $('templateBuilderDialog');
        dialog.hidden = false;
        // A native modal: the browser makes the page inert, keeps Tab inside and returns focus on close.
        if (!dialog.open) { try { dialog.showModal?.(); } catch { dialog.show?.(); } }
        dialog.querySelector?.('.studio-body')?.scrollTo?.({ top: 0 });
        document.body?.classList?.add('template-studio-open');
        syncNativeButtons();
        $('templateBuilderTitle').focus?.();
        renderTemplateBuilderPreview();
        initializeTemplateBuilderWizard()?.refresh();
        if (!templateBuilderTags && window.TemplateFieldTags)
            templateBuilderTags = window.TemplateFieldTags.create({ document, rootId: 'builderFieldTags', fields: ['templateBuilderHeading', 'templateBuilderFooter'] });
        templateBuilderTags?.refresh();
    }

    function initializeTemplateBuilderWizard() {
        if (templateBuilderWizard || !window.ScheduleTemplateWizard) return templateBuilderWizard;
        const value = name => $('templateBuilder' + name).value;
        const applyValues = values => {
            if (locked || templateBuilderImportPending) throw new Error('Дочекайтеся завершення поточної дії.');
            const original = $('templateBuilderSource').value;
            const previousValues = Object.fromEntries(Object.keys(values).map(name => [name, value(name)]));
            try {
                for (const [name, next] of Object.entries(values)) {
                    const target = $('templateBuilder' + name);
                    target.value = String(next);
                    if (!updateTemplateBuilderDesign({ target }, { render: false }))
                        throw new Error($('templateBuilderStatus').textContent);
                }
                if (!renderTemplateBuilderPreview()) throw new Error($('templateBuilderStatus').textContent);
            } catch (error) {
                $('templateBuilderSource').value = templateBuilderDraft = original;
                for (const [name, previous] of Object.entries(previousValues)) $('templateBuilder' + name).value = previous;
                renderTemplateBuilderPreview();
                throw error;
            }
        };
        templateBuilderWizard = window.ScheduleTemplateWizard.create({
            document, prefix: 'builderGuide', fixedScope: true, finishLabel: 'Використати шаблон',
            getState: () => ({ scope: subscriptionMeta?.isAllGroupsSubscription === false ? 'address' : 'region',
                presetId: templateBuilderBaseId,
                colors: Object.fromEntries(['Text', 'Panel', 'On', 'Off', 'Maybe'].map(name => [name, value(name)])),
                size: Number(value('Size')), heading: value('Heading'), footer: value('Footer'),
                valid: !$('applyTemplateBuilder').disabled, busy: locked || templateBuilderImportPending }),
            onPreset: id => {
                if (locked || templateBuilderImportPending) throw new Error('Дочекайтеся завершення поточної дії.');
                const html = selectedTemplateHtml(id);
                if (!html) throw new Error('Ця основа поки недоступна. Оберіть іншу.');
                setTemplateBuilderDraft(html, id);
            },
            onPalette: applyValues, onText: applyValues, onFinish: applyTemplateBuilder
        });
        return templateBuilderWizard;
    }

    function closeTemplateBuilder(force = false) {
        if (locked && !force) return;
        if (!templateBuilderOpen) return;
        clearTimeout(templateBuilderTimer);
        templateBuilderOpen = false;
        templateBuilderRevision++;
        templateBuilderImportPending = false;
        if ($('templateBuilderDialog').open) $('templateBuilderDialog').close?.();
        $('templateBuilderDialog').hidden = true;
        document.body?.classList?.remove('template-studio-open');
        $('openTemplateBuilder').textContent = templateBuilderDraft === null ? 'Відкрити конструктор' : 'Продовжити редагування';
        syncNativeButtons();
        updateClosingConfirmation();
        $('openTemplateBuilder').focus?.();
    }

    function renderTemplateBuilderPreview() {
        const source = $('templateBuilderSource').value;
        templateBuilderDraft = source;
        const status = $('templateBuilderStatus');
        try {
            const html = normalizeImageTemplate(source);
            const frame = $('builderTemplatePreview');
            const rendered = buildCustomTemplatePreview(html, true);
            const layout = window.ScheduleTemplateCore.layoutOf(html);
            const width = 1120;
            const regional = subscriptionMeta?.isAllGroupsSubscription !== false;
            const height = regional ? ({ standard: 950, numeric: 1300, minimal: 1450, timeline: 1100, agenda: 1500, radial: 2050, mosaic: 1450 })[layout] || 1450
                : ({ timeline: 850, agenda: 1050, radial: 1300, mosaic: 950 })[layout] || 950;
            const available = $('templateBuilderViewport').clientWidth || 600;
            window.ScheduleTemplateCore.updatePreview(frame, rendered, { width, height: groupPreviewHeight(height, html), availableWidth: available,
                scale: $('templateBuilderZoom').value === '1' ? 1 : 'fit' });
            status.textContent = 'Чернетка · ' + Math.ceil(new TextEncoder().encode(html).length / 1024) + ' КіБ. Застосуйте її, а потім збережіть налаштування поста.';
            status.className = 'save-status';
            $('applyTemplateBuilder').disabled = locked || templateBuilderImportPending;
            templateBuilderWizard?.refresh();
            return html;
        } catch (error) {
            window.ScheduleTemplateCore.cancelPreview($('builderTemplatePreview'));
            status.textContent = error.message + ' Попередній коректний приклад залишається на екрані.';
            status.className = 'save-status error';
            $('applyTemplateBuilder').disabled = true;
            templateBuilderWizard?.refresh();
            return null;
        }
    }

    function updateTemplateBuilderSource() {
        if (locked) return;
        window.ScheduleTemplateCore.cancelPreview($('builderTemplatePreview'));
        templateBuilderRevision++;
        templateBuilderImportPending = false;
        templateBuilderDraft = $('templateBuilderSource').value;
        clearTimeout(templateBuilderTimer);
        templateBuilderTimer = setTimeout(renderTemplateBuilderPreview, 250);
        $('applyTemplateBuilder').disabled = true;
        templateBuilderWizard?.refresh();
        updateClosingConfirmation();
    }

    function updateTemplateBuilderDesign(event, { render = true } = {}) {
        if (locked) return false;
        templateBuilderRevision++;
        templateBuilderImportPending = false;
        try {
            const name = event.target.id.replace('templateBuilder', '');
            const value = event.target.value;
            let html = ['Heading', 'Footer'].includes(name) ? $('templateBuilderSource').value
                : normalizeImageTemplate($('templateBuilderSource').value);
            const escape = text => String(text).replace(/[&<>"']/g, character => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]);
            if (name === 'Layout') {
                html = html.replace(/<body\b[^>]*>/i, tag => /data-schedule-layout\s*=/i.test(tag)
                    ? tag.replace(/data-schedule-layout\s*=\s*(?:"[a-z]+"|'[a-z]+'|[a-z]+(?=\s|>))/i, 'data-schedule-layout="' + value + '"')
                    : tag.replace(/>$/, ' data-schedule-layout="' + value + '">'));
            } else if (name === 'Heading') {
                html = /<h1\b/i.test(html) ? html.replace(/(<h1\b[^>]*>)[\s\S]*?<\/h1>/i, (_, tag) => tag + escape(value) + '</h1>')
                    : html.replace(/(<main\b[^>]*>)/i, tag => tag + '<h1>' + escape(value) + '</h1>');
            } else if (name === 'Footer') {
                const footer = '<p id="schedule-builder-footer">' + escape(value) + '</p>';
                html = /<p\b[^>]*id=["']schedule-builder-footer["']/i.test(html)
                    ? html.replace(/<p\b[^>]*id=["']schedule-builder-footer["'][^>]*>[\s\S]*?<\/p>/i, () => footer)
                    : /<\/main>/i.test(html) ? html.replace(/<\/main>/i, () => footer + '</main>') : html.replace(/<\/body>/i, () => footer + '</body>');
            } else {
                if (['Size', 'Radius'].includes(name) && (!Number.isInteger(Number(value)) || Number(value) < (name === 'Size' ? 12 : 0) || Number(value) > (name === 'Size' ? 36 : 24)))
                    throw new Error('Розмір часу: 12–36. Заокруглення: 0–24.');
                if (['Background', 'Panel', 'Text', 'Border', 'On', 'Off', 'Maybe'].includes(name) && !/^#[a-f0-9]{6}$/i.test(value))
                    throw new Error('Перевірте колір.');
                const declarations = {
                    Background: 'body{background:' + value + '!important}',
                    Panel: 'main,.sheet,.page,.panel{background:' + value + '!important}body{--radial-panel:' + value + '}',
                    Text: 'body,h1,h2,h3,.schedule-table th{color:' + value + '!important}body{--radial-label:' + value + '}',
                    Border: 'body .schedule-slot,body .schedule-interval,body .legend-swatch,body .timeline-track,body .hour-track{border-color:' + value + '!important}',
                    Size: '.schedule-time,.hour-label,.timeline-axis,.interval-range,.radial-hour-label{font-size:' + value + 'px!important}',
                    Radius: '.schedule-slot,.schedule-interval,.timeline-track,.hour-track{border-radius:' + value + 'px!important}',
                    Font: 'body,.radial-dial text{font-family:' + ({ system: 'Segoe UI,Arial,sans-serif', arial: 'Arial,sans-serif', verdana: 'Verdana,sans-serif' })[value] + '!important}'
                };
                let css = declarations[name];
                if (['On', 'Off', 'Maybe'].includes(name)) {
                    const changedState = ({ On: 'yes', Off: 'no', Maybe: 'maybe' })[name];
                    const defaults = { yes: '#ffffff', no: '#182a4a', maybe: '#d4d6db' };
                    const colors = Object.fromEntries(Object.entries(defaults).map(([state, fallback]) => [state,
                        state === changedState ? value : templateCssProperty(html, '.schedule-state-' + state, ['background', 'background-color'])
                            || templateCssProperty(html, '.legend-' + state, ['background', 'background-color']) || fallback]));
                    const foreground = color => {
                        const normalized = templateColorValue(html, color) || '#ffffff';
                        const rgb = [1, 3, 5].map(offset => parseInt(normalized.slice(offset, offset + 2), 16) / 255)
                            .map(channel => channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4);
                        return rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722 > 0.179 ? '#1d2129' : '#ffffff';
                    };
                    const previousPalette = /<style\b[^>]*id=["']schedule-builder-palette["'][^>]*>([\s\S]*?)<\/style>/i.exec(html)?.[1] || '';
                    css = Object.entries(colors).filter(([state]) => state === changedState
                        || templateCssProperty(previousPalette, '.schedule-state-' + state, ['background', 'background-color']))
                        .map(([state, color]) => '.schedule-state-' + state + ',.legend-' + state
                            + '{background:' + color + '!important;color:' + (state === changedState ? foreground(color)
                                : templateCssProperty(previousPalette, '.schedule-state-' + state, ['color']) || foreground(color))
                            + '!important;border-color:' + color + '!important}body{--radial-' + state + ':' + color + '}').join('');
                    for (const [state, left, right] of [['first', 'no', 'yes'], ['second', 'yes', 'no'], ['mfirst', 'maybe', 'yes'],
                        ['msecond', 'yes', 'maybe'], ['nmfirst', 'no', 'maybe'], ['nmsecond', 'maybe', 'no']]) {
                        css += '.schedule-state-' + state + '{background:linear-gradient(90deg,' + colors[left] + ' 0 50%,' + colors[right] + ' 50% 100%)!important}'
                            + '.schedule-state-' + state + ' .schedule-time-half-left{color:' + foreground(colors[left]) + '!important}'
                            + '.schedule-state-' + state + ' .schedule-time-half-right{color:' + foreground(colors[right]) + '!important}';
                    }
                }
                if (!css) return;
                const marker = 'schedule-builder-' + (['On', 'Off', 'Maybe'].includes(name) ? 'palette' : name.toLowerCase());
                const rule = '<style id="' + marker + '">' + css + '</style>';
                const previous = new RegExp('<style\\b[^>]*id=["\']' + marker + '["\'][^>]*>[\\s\\S]*?<\\/style>', 'i');
                html = previous.test(html) ? html.replace(previous, () => rule) : html.replace(/<\/head>/i, () => rule + '</head>');
                if (!/<head\b/i.test(html)) html = html.replace(/(<html\b[^>]*>)/i, '$1<head>' + rule + '</head>');
            }
            templateBuilderDraft = html;
            $('templateBuilderSource').value = html;
            if (render) renderTemplateBuilderPreview();
            updateClosingConfirmation();
            return true;
        } catch (error) {
            window.ScheduleTemplateCore.cancelPreview($('builderTemplatePreview'));
            $('templateBuilderStatus').textContent = error.message;
            $('templateBuilderStatus').className = 'save-status error';
            $('applyTemplateBuilder').disabled = true;
            templateBuilderWizard?.refresh();
            return false;
        }
    }

    function applyTemplateBuilder() {
        if (locked || templateBuilderImportPending) return;
        cancelImageTemplateRead();
        const html = renderTemplateBuilderPreview();
        if (!html) return;
        customImageTemplateHtml = html;
        customImageTemplateError = ''; rejectedImageTemplateHtml = null;
        $('imageTemplateId').value = 'custom';
        imageTemplateIdKnown = imageTemplateHtmlKnown = imageTemplateSelectionChanged = true;
        submissionPayload = null;
        templateBuilderDraft = null;
        templateBuilderBaseId = null;
        closeTemplateBuilder();
        syncImageTemplateControls(); updatePreview();
    }

    async function importTemplateBuilderFile(event) {
        if (locked) return;
        const file = event.target.files?.[0];
        if (!file) return;
        const revision = ++templateBuilderRevision;
        templateBuilderImportPending = true;
        clearTimeout(templateBuilderTimer);
        $('applyTemplateBuilder').disabled = true;
        $('templateBuilderStatus').textContent = 'Завантажую HTML-файл...';
        templateBuilderWizard?.refresh();
        try {
            if (file.size > MAX_IMAGE_TEMPLATE_BYTES) throw new Error('Файл шаблону перевищує 256 КіБ.');
            const html = normalizeImageTemplate(await file.text());
            if (locked || !templateBuilderOpen || revision !== templateBuilderRevision) return;
            setTemplateBuilderDraft(html, 'imported');
        } catch (error) {
            if (locked || !templateBuilderOpen || revision !== templateBuilderRevision) return;
            $('templateBuilderStatus').textContent = error.message;
            $('templateBuilderStatus').className = 'save-status error';
            $('applyTemplateBuilder').disabled = true;
        } finally {
            if (revision === templateBuilderRevision) templateBuilderImportPending = false;
            event.target.value = '';
            templateBuilderWizard?.refresh();
        }
    }

    function buildImageTemplate() {
        if (locked) return;
        cancelImageTemplateRead();
        try {
            const value = name => $('templateBuilder' + name).value;
            const colors = Object.fromEntries(['Background', 'Panel', 'Text', 'Border', 'On', 'Off', 'Maybe'].map(name => [name, value(name)]));
            if (Object.values(colors).some(color => !/^#[0-9a-fA-F]{6}$/.test(color))) throw new Error('Перевірте кольори конструктора.');
            const size = Number(value('Size')), radius = Number(value('Radius'));
            if (!Number.isInteger(size) || size < 12 || size > 36 || !Number.isInteger(radius) || radius < 0 || radius > 24)
                throw new Error('Розмір часу: 12–36. Заокруглення: 0–24.');
            const layout = value('Layout') === 'standard' ? 'standard' : 'numeric';
            const font = value('Font') === 'verdana' ? 'Verdana,sans-serif' : value('Font') === 'arial' ? 'Arial,sans-serif' : 'Segoe UI,Arial,sans-serif';
            const escape = text => String(text).replace(/[&<>"']/g, character => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]);
            const foreground = color => {
                const rgb = [1, 3, 5].map(offset => parseInt(color.slice(offset, offset + 2), 16) / 255)
                    .map(channel => channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4);
                return rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722 > 0.179 ? '#1d2129' : '#ffffff';
            };
            let css = 'body{margin:0;padding:20px;background:' + colors.Background + ';color:' + colors.Text + ';font-family:' + font + ';}'
                + '.page{min-width:760px;padding:20px;background:' + colors.Panel + ';border-radius:24px;}'
                + '.schedule-table{width:100%;border-collapse:separate;border-spacing:4px;}'
                + '.schedule-table th{padding:6px;font-size:14px;text-align:center;}.schedule-table td{padding:0;}'
                + '.schedule-grid{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:8px;}'
                + '.schedule-slot{padding:8px 4px;border:1px solid ' + colors.Border + ';border-radius:' + radius + 'px;text-align:center;}'
                + '.schedule-time{font-size:' + size + 'px;}.schedule-time-half-left,.schedule-time-half-right{display:inline-block;width:50%;}'
                + '.schedule-time-half-left{text-align:right;}.schedule-time-half-right{text-align:left;}';
            for (const [state, color] of [['yes', colors.On], ['no', colors.Off], ['maybe', colors.Maybe]])
                css += '.schedule-state-' + state + '{background:' + color + ';color:' + foreground(color) + ';}';
            for (const [state, left, right] of [['first', colors.Off, colors.On], ['second', colors.On, colors.Off],
                ['mfirst', colors.Maybe, colors.On], ['msecond', colors.On, colors.Maybe],
                ['nmfirst', colors.Off, colors.Maybe], ['nmsecond', colors.Maybe, colors.Off]])
                css += '.schedule-state-' + state + '{background:linear-gradient(90deg,' + left + ' 0 50%,' + right + ' 50% 100%);}'
                    + '.schedule-state-' + state + ' .schedule-time-half-left{color:' + foreground(left) + ';}'
                    + '.schedule-state-' + state + ' .schedule-time-half-right{color:' + foreground(right) + ';}';
            const html = '<!doctype html><html lang="uk"><head><meta charset="utf-8"><style>' + css + '</style></head>'
                + '<body data-schedule-layout="' + layout + '"><main class="page"><h1>' + escape(value('Heading').slice(0, 120)) + '</h1>'
                + '<p>{{region}} · {{date}} · {{weekday}}</p><p>{{address}} {{group}}</p>{{schedule}}'
                + '<p>Оновлено: {{updatedAt}}</p><footer>' + escape(value('Footer').slice(0, 200)) + '</footer></main></body></html>';
            if (templateBuilderOpen) { setTemplateBuilderDraft(normalizeImageTemplate(html), 'generated'); return; }
            customImageTemplateHtml = normalizeImageTemplate(html);
            rejectedImageTemplateHtml = null;
            customImageTemplateError = ''; $('imageTemplateId').value = 'custom'; submissionPayload = null;
            imageTemplateIdKnown = imageTemplateHtmlKnown = imageTemplateSelectionChanged = true;
            syncImageTemplateControls(); updatePreview();
        } catch (error) {
            if (templateBuilderOpen) {
                $('templateBuilderStatus').textContent = error.message;
                $('templateBuilderStatus').className = 'save-status error';
                return;
            }
            customImageTemplateError = error.message; syncImageTemplateControls();
        }
    }

    function exportImageTemplate() {
        if (!customImageTemplateHtml) return;
        downloadTemplateHtml(customImageTemplateHtml, 'my-schedule-template.html');
    }

    async function save() {
        if (submitting || saved) return;
        if (!validateImageTemplateSelection()) { showStep(1); return; }
        if (window.TelegramWebAppRequest.authenticationRequired) {
            $('saveStatus').textContent = window.TelegramWebAppRequest.authorizationMessage;
            $('saveStatus').className = 'save-status error';
            return;
        }

        const tg = window.Telegram && window.Telegram.WebApp;
        if (!tg) {
            $('saveStatus').textContent = 'Відкрийте через Telegram';
            $('saveStatus').className = 'save-status error';
            return;
        }

        let context;
        try { context = window.TelegramWebAppRequest.submissionContext?.(); }
        catch {
            $('saveStatus').textContent = window.TelegramWebAppRequest.authorizationMessage;
            $('saveStatus').className = 'save-status error';
            return;
        }
        submissionPayload ||= {
            type: loadedPreferences ? 'subscriptionSettings' : 'postAppearanceSettings',
            subscriptionId: subscriptionId,
            settings: collectSettings(),
            ...(loadedPreferences ? { preferences: collectPreferences() } : {}),
            ...context
        };
        if (!window.TelegramWebAppRequest.usesServerSubmission && customImageTemplateHtml
            && new TextEncoder().encode(JSON.stringify(submissionPayload)).length > 4096) {
            submissionPayload = null;
            $('saveStatus').textContent = 'Цей HTML-шаблон завеликий для старої форми Telegram. Відкрийте поточні налаштування з меню бота.';
            $('saveStatus').className = 'save-status error';
            return;
        }
        cancelImageTemplateRead();
        const controlDisabledStates = new Map([...document.querySelectorAll('input, textarea, select, button')]
            .map(element => [element, element.disabled]));
        submitting = true;
        locked = true;
        $('saveBtn').disabled = true;
        syncNativeButtons();
        if (!window.TelegramWebAppRequest.usesServerSubmission) {
            try { tg.sendData(JSON.stringify(submissionPayload)); }
            catch {
                submitting = false;
                locked = false;
                $('saveBtn').disabled = false;
                $('saveStatus').textContent = 'Не вдалося передати налаштування в Telegram. Спробуйте ще раз.';
                $('saveStatus').className = 'save-status error';
                syncNativeButtons();
            }
            return;
        }

        document.querySelectorAll('input, textarea, select, button').forEach(element => { element.disabled = true; });
        $('saveStatus').textContent = 'Зберігаю налаштування...';
        $('saveStatus').className = 'save-status';
        let canRetry = true;
        let recoverTemplate = false;
        try {
            const result = await window.TelegramWebAppRequest.submit(apiBase, submissionPayload, {
                onPending: () => { $('saveStatus').textContent = 'Бот обробляє налаштування. Зачекайте...'; }
            });
            if (result.status === 'completed') {
                canRetry = false;
                saved = true;
                tg?.disableClosingConfirmation?.();
                $('saveStatus').textContent = result.message || 'Налаштування збережено.';
                setTimeout(() => tg.close(), 400);
            } else if (result.status === 'rejected') {
                canRetry = false;
                $('saveStatus').textContent = (result.message || 'Не вдалося зберегти налаштування.') + ' Відкрийте форму з меню бота ще раз.';
                $('saveStatus').className = 'save-status error';
            } else {
                $('saveStatus').textContent = 'Запит прийнято, бот ще обробляє його. Можна повернутися в чат — результат з’явиться там, або перевірити тут.';
            }
        } catch (error) {
            recoverTemplate = error?.status === 400 && error.code === 'invalid_template'
                && error.templateNotQueued === true
                && !window.TelegramWebAppRequest.authenticationRequired;
            canRetry = !recoverTemplate && !window.TelegramWebAppRequest.authenticationRequired
                && !(error?.status >= 400 && error.status < 500 && ![408, 429].includes(error.status));
            if (recoverTemplate) {
                customImageTemplateError = error.message;
                rejectedImageTemplateHtml = customImageTemplateHtml;
                imageTemplateHtmlKnown = true;
                submissionPayload = null;
            }
            $('saveStatus').textContent = recoverTemplate ? error.message : error?.status === 401 ? error.message
                : canRetry ? 'Не вдалося перевірити збереження. Повторіть перевірку — налаштування не дублюватимуться.'
                    : (error.message || 'Не вдалося зберегти налаштування.') + ' Відкрийте форму з меню бота ще раз.';
            $('saveStatus').className = 'save-status error';
        } finally {
            submitting = false;
            if (recoverTemplate) {
                locked = false;
                controlDisabledStates.forEach((disabled, element) => { element.disabled = disabled; });
                syncDisabledStates();
                syncPreferences();
                syncImageTemplateControls();
                showStep(1);
            } else if (canRetry) {
                $('saveBtn').textContent = 'Перевірити збереження';
                $('saveBtn').disabled = false;
            }
            syncNativeButtons();
        }
    }

    window.addEventListener('telegram-webapp-auth-required', (event) => {
        locked = true;
        closeTemplateBuilder(true);
        document.querySelectorAll('input, textarea, select, button').forEach((element) => { element.disabled = true; });
        $('settingsForm').style.display = 'none';
        showError(event.detail.message);
    });

    // Wire up events
    document.addEventListener('DOMContentLoaded', () => {
        initializeTemplateBuilder();
        init();

        const formEl = $('settingsForm');
        formEl.addEventListener('input', () => {
            submissionPayload = null;
            updatePreview();
            updateCharLimit('headerText', 'headerLimit', 200);
            updateCharLimit('footerText', 'footerLimit', 200);
            updateCharLimit('customAddressText', 'customAddressLimit', 120);
        });
        formEl.addEventListener('change', () => {
            submissionPayload = null;
            syncDisabledStates();
            syncPreferences();
            updatePreview();
        });
        if (hasQuietHours() && !quietHoursKnown) {
            ensureQuietHourOptions();
            $('quietHoursStart').value = '22';
            $('quietHoursEnd').value = '7';
        }
        syncQuietHours();
        if (hasQuietHours()) for (const id of ['quietHoursEnabled', 'quietHoursStart', 'quietHoursEnd'])
            $(id).addEventListener('change', () => {
                quietHoursKnown = true;
                submissionPayload = null;
                syncQuietHours();
            });
        $('showScheduleChanges').addEventListener('change', () => {
            scheduleChangesKnown = true;
            submissionPayload = null;
            updatePreview();
        });
        $('imageTemplateId').addEventListener('change', () => {
            cancelImageTemplateRead();
            imageTemplateIdKnown = imageTemplateSelectionChanged = true;
            submissionPayload = null;
            syncImageTemplateControls();
            updatePreview();
        });
        $('customImageTemplateFile').addEventListener('change', uploadImageTemplate);
        $('chooseCustomImageTemplateFile').addEventListener('click', chooseCustomImageTemplateFile);
        $('pasteCustomImageTemplate').addEventListener('click', pasteCustomImageTemplate);
        $('customImageTemplateFile').addEventListener('cancel', syncImageTemplateControls);
        $('customImageTemplateDropZone').addEventListener('dragover', dragCustomImageTemplate);
        $('customImageTemplateDropZone').addEventListener('dragleave', () => $('customImageTemplateDropZone').classList.remove?.('is-dragging'));
        $('customImageTemplateDropZone').addEventListener('drop', dropCustomImageTemplate);
        $('downloadImageTemplateSample').addEventListener('click', downloadImageTemplateSample);
        $('buildImageTemplate').addEventListener('click', buildImageTemplate);
        $('exportImageTemplate').addEventListener('click', exportImageTemplate);
        $('openTemplateBuilder').addEventListener('click', openTemplateBuilder);
        $('openBrowserTemplateEditor').addEventListener('click', openBrowserTemplateEditor);
        $('templateBrowserLink').addEventListener('click', event => {
            if (locked) { event.preventDefault(); return; }
            if (typeof tg?.openLink === 'function' && typeof tg.platform === 'string' && tg.platform !== 'unknown') {
                event.preventDefault();
                tg.openLink($('templateBrowserLink').href, { try_instant_view: false });
            }
        });
        $('closeTemplateBuilder').addEventListener('click', () => closeTemplateBuilder());
        $('downloadSelectedImageTemplate').addEventListener('click', downloadSelectedImageTemplate);
        $('applyTemplateBuilder').addEventListener('click', applyTemplateBuilder);
        $('templateBuilderDesignTab').addEventListener('click', () => setTemplateBuilderTab(false));
        $('templateBuilderCodeTab').addEventListener('click', () => setTemplateBuilderTab(true));
        $('templateBuilderSource').addEventListener('input', updateTemplateBuilderSource);
        $('templateBuilderFile').addEventListener('change', importTemplateBuilderFile);
        $('templateBuilderZoom').addEventListener('change', renderTemplateBuilderPreview);
        $('loadTemplateBuilderBase').addEventListener('click', () => {
            if (locked) return;
            const html = selectedTemplateHtml($('templateBuilderBase').value);
            if (html) setTemplateBuilderDraft(html, $('templateBuilderBase').value);
        });
        $('templateBuilderBase').addEventListener('change', () => {
            $('loadTemplateBuilderBase').disabled = locked || !selectedTemplateHtml($('templateBuilderBase').value);
        });
        $('downloadTemplateBuilderDraft').addEventListener('click', () => {
            if (locked || templateBuilderImportPending) return;
            const html = renderTemplateBuilderPreview();
            if (html) downloadTemplateHtml(html, 'my-schedule-template.html');
        });
        ['Layout', 'Font', 'Background', 'Panel', 'Text', 'Border', 'On', 'Off', 'Maybe', 'Size', 'Radius', 'Heading', 'Footer']
            .forEach(name => $('templateBuilder' + name).addEventListener('input', updateTemplateBuilderDesign));
        // Esc and the Android back gesture ask the dialog to close; close it the same way as "Back to the post".
        $('templateBuilderDialog').addEventListener('cancel', event => { event.preventDefault(); closeTemplateBuilder(); });
        // A repeated Esc without user activation may close the dialog without a cancelable "cancel": tidy up then.
        $('templateBuilderDialog').addEventListener('close', () => { if (templateBuilderOpen) closeTemplateBuilder(); });

        TOGGLE_IDS.forEach(id => {
            $(id).addEventListener('change', () => {
                submissionPayload = null;
                syncDisabledStates();
                updatePreview();
            });
        });

        $('presetStd').addEventListener('click', () => applyPreset('std'));
        $('presetList').addEventListener('click', () => applyPreset('list'));
        $('presetChannel').addEventListener('click', () => applyPreset('channel'));
        $('presetCompact').addEventListener('click', () => applyPreset('compact'));
        $('resetBtn').addEventListener('click', resetAllToDefaults);

        $('tabOutages').addEventListener('click', () => setPreviewMode('outages'));
        $('tabClear').addEventListener('click', () => setPreviewMode('clear'));
        $('tabNoData').addEventListener('click', () => setPreviewMode('nodata'));

        $('chipClearCustomAddr').addEventListener('click', () => {
            $('customAddressText').value = '';
            updateCharLimit('customAddressText', 'customAddressLimit', 120);
            updatePreview();
        });
        $('chipHeader1').addEventListener('click', () => {
            $('headerText').value = '⚡ Графік відключень світла';
            updateCharLimit('headerText', 'headerLimit', 200);
            updatePreview();
        });
        $('chipHeader2').addEventListener('click', () => {
            $('headerText').value = '📢 Актуальний графік ДТЕК';
            updateCharLimit('headerText', 'headerLimit', 200);
            updatePreview();
        });
        $('chipFooter1').addEventListener('click', () => {
            $('footerText').value = '🔋 Заряджайте павербанки завчасно!';
            updateCharLimit('footerText', 'footerLimit', 200);
            updatePreview();
        });
        $('chipFooter2').addEventListener('click', () => {
            $('footerText').value = '💬 Питання та обговорення в чаті';
            updateCharLimit('footerText', 'footerLimit', 200);
            updatePreview();
        });

        document.querySelectorAll('.emoji-chips').forEach(group => {
            const targetId = group?.dataset?.target;
            if (!targetId) return;
            const chips = group.querySelectorAll ? group.querySelectorAll('.emoji-chip') : [];
            chips.forEach(chip => {
                chip.addEventListener('click', () => {
                    const input = $(targetId);
                    if (input && !input.disabled) {
                        input.value = chip.textContent.trim();
                        submissionPayload = null;
                        updatePreview();
                    }
                });
            });
        });

        $('saveBtn').addEventListener('click', save);
        window.addEventListener?.('resize', () => { updateImagePreview(); if (templateBuilderOpen) renderTemplateBuilderPreview(); });
        $('stepNextBtn').addEventListener('click', nextStep);
        $('stepBackBtn').addEventListener('click', previousStep);
        tg?.BackButton?.onClick?.(() => templateBuilderOpen ? closeTemplateBuilder() : previousStep());
        tg?.MainButton?.onClick?.(() => {
            if (templateBuilderOpen) return;
            const button = step === 2 ? $('saveBtn') : $('stepNextBtn');
            if (!button.disabled) return step === 2 ? save() : nextStep();
        });

        if (window.Telegram && window.Telegram.WebApp) {
            window.Telegram.WebApp.expand();
            window.Telegram.WebApp.ready();
        }
    });
})();
