(function () {
    'use strict';

    const PRESETS = new Set(['standard', 'numeric', 'intervals', 'minimal', 'dark', 'contrast', 'compact', 'bolt', 'clean', 'timeline', 'agenda', 'radial', 'mosaic']);
    const TOKEN = /^[A-Za-z0-9_-]{43}$/;
    const MAX_BYTES = 256 * 1024;

    function create(options) {
        let prepared = null;
        let preparing = null;
        let revision = 0;
        let activeKey = null;
        let downloadRevision = 0;
        const status = (message, detail = {}) => options.onStatus?.(message, detail);
        const location = () => new URL(window.location.href);
        const filename = value => typeof value === 'string' && /^[A-Za-z0-9][A-Za-z0-9._-]{0,100}\.html?$/i.test(value)
            ? value : 'schedule-template.html';
        const snapshot = override => {
            const value = override || options.getTemplate();
            if (!value || !['address', 'region'].includes(value.scope)) throw new Error('Не вдалося визначити тип графіка.');
            return { html: value.html, scope: value.scope, filename: filename(value.filename),
                presetId: PRESETS.has(value.presetId) ? value.presetId : null };
        };
        const keyOf = value => JSON.stringify([value.html, value.scope, value.filename]);
        const currentGrant = () => typeof options.grant === 'function' ? options.grant() : options.grant;
        const editorUrl = (value, token, assistantToken, grant = currentGrant()) => {
            const url = new URL('template-editor.html', location());
            url.search = '';
            url.hash = '';
            url.searchParams.set('scope', value.scope);
            if (value.presetId) url.searchParams.set('preset', value.presetId);
            const fragment = [];
            if (token) {
                fragment.push('draft=' + token);
                if (TOKEN.test(assistantToken || '')) fragment.push('assistant=' + assistantToken);
            }
            // A bot-issued editor link lets the opened editor save straight back to this subscription.
            if (TOKEN.test(grant || '')) fragment.push('grant=' + grant);
            if (fragment.length) url.hash = fragment.join('&');
            return url.href;
        };
        const apiUrl = path => {
            const configured = typeof options.apiBase === 'function' ? options.apiBase() : options.apiBase;
            const url = new URL(String(configured || '/api').replace(/\/$/, '') + path, location());
            if (url.origin !== location().origin || !['http:', 'https:'].includes(url.protocol)
                || url.username || url.password || url.hash) throw new Error('Некоректна адреса редактора.');
            return url;
        };
        const cached = value => prepared && prepared.key === keyOf(value) && prepared.expiresAt > Date.now() + 5000
            ? prepared : null;
        const result = item => ({ ready: true, editorUrl: item.editorUrl, downloadUrl: item.downloadUrl,
            expiresAt: item.expiresAt, fileName: item.fileName });
        const telegram = () => {
            const client = window.Telegram?.WebApp;
            return client && typeof client.platform === 'string' && client.platform !== 'unknown' ? client : null;
        };
        const openUrl = url => {
            const client = telegram();
            if (client && typeof client.openLink === 'function') {
                client.openLink(url, { try_instant_view: false });
            } else if (typeof window.open === 'function') {
                window.open(url, '_blank', 'noopener,noreferrer');
            } else {
                throw new Error('Відкрийте посилання на редактор у браузері.');
            }
        };

        function invalidate() {
            revision++;
            activeKey = null;
            preparing?.controller?.abort();
            preparing = null;
            prepared = null;
        }

        function activate(value) {
            const key = keyOf(value);
            if (activeKey === key) return;
            activeKey = key;
            revision++;
            preparing?.controller?.abort();
            preparing = null;
        }

        function prepare(override) {
            let value;
            try {
                value = snapshot(override);
                if (typeof value.html !== 'string' || !value.html.trim()
                    || new TextEncoder().encode(value.html).length > MAX_BYTES)
                    throw new Error('Оберіть або завантажте HTML-шаблон розміром до 256 КіБ.');
            } catch (error) {
                invalidate();
                const fallback = value?.presetId ? editorUrl(value) : null;
                status(error.message + (fallback ? ' Можна відкрити базовий шаблон без перенесення змін.' : ''),
                    { kind: 'error', editorUrl: fallback, fallbackBase: Boolean(fallback) });
                return Promise.resolve({ ready: false, error: error.message, editorUrl: fallback, fallbackBase: Boolean(fallback) });
            }
            activate(value);
            const available = cached(value);
            if (available) {
                const ready = result(available);
                status('Редактор і HTML готові. Натисніть потрібну кнопку.', { kind: 'ready', ...ready });
                return Promise.resolve(ready);
            }
            const key = keyOf(value);
            if (preparing?.key === key) return preparing.promise;
            preparing?.controller?.abort();
            const attempt = ++revision;
            const controller = typeof AbortController === 'function' ? new AbortController() : null;
            const task = { key, controller, promise: null };
            preparing = task;
            status('Готую редактор і HTML-файл…', { kind: 'pending' });
            task.promise = (async () => {
                try {
                    if (!options.subscriptionId) throw new Error('Відкрийте налаштування з меню бота ще раз.');
                    const url = apiUrl('/template-editor-sessions');
                    url.searchParams.set('subscriptionId', options.subscriptionId);
                    const response = await options.request(url.href, { method: 'POST',
                        headers: { 'Content-Type': 'application/json' }, signal: controller?.signal,
                        body: JSON.stringify({ html: value.html, scope: value.scope, filename: value.filename }) });
                    const data = await response.json().catch(() => ({}));
                    if (!response.ok) throw new Error(data.error || data.message || 'Не вдалося підготувати редактор. Спробуйте ще раз.');
                    const expiresAt = Date.parse(data.expiresAt);
                    if (typeof data.token !== 'string' || !TOKEN.test(data.token) || !Number.isFinite(expiresAt)
                        || expiresAt <= Date.now() + 5000) throw new Error('Сервер повернув некоректне посилання редактора.');
                    if (attempt !== revision) return { ready: false, stale: true };
                    prepared = { key, editorUrl: editorUrl(value, data.token, data.assistantToken),
                        downloadUrl: apiUrl('/template-editor/download/' + data.token).href,
                        expiresAt, fileName: filename(data.fileName || value.filename) };
                    const ready = result(prepared);
                    status('Редактор і HTML готові. Натисніть потрібну кнопку.', { kind: 'ready', ...ready });
                    return ready;
                } catch (error) {
                    if (attempt !== revision) return { ready: false, stale: true };
                    const fallback = value.presetId ? editorUrl(value) : null;
                    status((error.message || 'Не вдалося підготувати редактор.')
                        + (fallback ? ' Можна відкрити базовий шаблон без перенесення змін.' : ''),
                    { kind: 'error', editorUrl: fallback, fallbackBase: Boolean(fallback) });
                    return { ready: false, error: error.message, editorUrl: fallback, fallbackBase: Boolean(fallback) };
                } finally {
                    if (attempt === revision) preparing = null;
                }
            })();
            return task.promise;
        }

        function openEditor(override) {
            try {
                const value = snapshot(override);
                const grant = currentGrant();
                // A draft takes precedence over the saved version in the editor. Never hand
                // off a stale Mini App snapshot when the user chose the bot's current design.
                const fromBot = !override && TOKEN.test(grant || '') && options.preferBotTemplate?.();
                if (fromBot && preparing) invalidate();
                activate(value);
                const url = fromBot ? editorUrl({ scope: value.scope }, null, null, grant) : cached(value)?.editorUrl;
                if (url) {
                    openUrl(url);
                    status('Посилання передано браузеру. Якщо вкладка не відкрилася, скористайтеся посиланням нижче.',
                        { kind: 'info', editorUrl: url });
                    return { ready: true, opened: true, editorUrl: url };
                }
                void prepare(value);
                return { ready: false, preparing: true };
            } catch (error) {
                status(error.message, { kind: 'error' });
                return { ready: false, error: error.message };
            }
        }

        function download(override) {
            let value;
            try {
                value = snapshot(override);
                activate(value);
                const downloadAttempt = ++downloadRevision;
                const available = cached(value);
                if (!available) {
                    void prepare(value);
                    return { ready: false, preparing: true };
                }
                const client = telegram();
                let supported = false;
                try {
                    supported = Boolean(client && typeof client.downloadFile === 'function'
                        && typeof client.isVersionAtLeast === 'function' && client.isVersionAtLeast('8.0')
                        && new URL(available.downloadUrl).protocol === 'https:');
                } catch { /* Older clients use the external editor. */ }
                if (supported) {
                    const contextRevision = revision;
                    client.downloadFile({ url: available.downloadUrl, file_name: available.fileName }, accepted => {
                        if (contextRevision !== revision || downloadAttempt !== downloadRevision) return;
                        status(accepted
                            ? 'Telegram прийняв запит на завантаження. Перевірте завантаження Telegram або папку «Завантаження».'
                            : 'Завантаження скасовано. Можна повторити або скачати HTML у браузері.',
                        { kind: 'info', editorUrl: available.editorUrl, downloadUrl: available.downloadUrl });
                    });
                    return { ...result(available), requested: true };
                }
                openUrl(available.editorUrl);
                status('Відкриваємо редактор у браузері. Там натисніть «Скачати HTML» і оберіть місце збереження.',
                    { kind: 'info', editorUrl: available.editorUrl, downloadUrl: available.downloadUrl });
                return { ...result(available), opened: true };
            } catch (error) {
                const available = value ? cached(value) : null;
                status(error.message || 'Не вдалося відкрити завантаження. Скористайтеся редактором у браузері.',
                    { kind: 'error', editorUrl: available?.editorUrl });
                return { ready: false, error: error.message, editorUrl: available?.editorUrl };
            }
        }

        return Object.freeze({ prepare, openEditor, download, invalidate });
    }

    window.TemplateEditorTransfer = Object.freeze({ create });
})();
