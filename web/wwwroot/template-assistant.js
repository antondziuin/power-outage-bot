(function (global) {
    'use strict';
    const TOKEN = /^[A-Za-z0-9_-]{43}$/;

    function create(options) {
        const document = options.document || global.document;
        const root = document.getElementById('gptAssistant');
        if (!root) return null;
        const $ = name => document.getElementById('gpt' + name);
        const request = options.fetch || global.fetch.bind(global);
        let token = TOKEN.test(options.token || '') ? options.token : '';
        let account = null, busy = false, proposal = null, statusRevision = 0, needsRecovery = false;
        root.innerHTML = '<summary><span class="assistant-mark" aria-hidden="true">GPT</span><span>GPT-помічник<small>Опишіть дизайн своїми словами</small></span></summary>'
            + '<div class="assistant-body"><p id="gptAccess" class="assistant-hint" role="status">Перевіряємо доступ…</p>'
            + '<div id="gptBudget" hidden><progress id="gptMeter" max="100" value="0" aria-label="Залишок денного ліміту GPT"></progress><p id="gptBalance" class="assistant-hint"></p></div>'
            + '<label for="gptPrompt">Що змінити у шаблоні?</label><textarea id="gptPrompt" rows="4" maxlength="2000" placeholder="Наприклад: зроби темну тему з жовтими можливими відключеннями й більшими годинами"></textarea>'
            + '<p class="assistant-hint">GPT отримає запит і поточний шаблон.</p>'
            + '<div class="gpt-actions"><button type="button" class="assistant-action" id="gptSend" disabled>Оновити дизайн з GPT</button><button type="button" id="gptReload" hidden>Оновити доступ</button></div>'
            + '<p class="assistant-status" id="gptStatus" role="status" aria-live="polite"></p><section id="gptResult" hidden><p id="gptStale" class="assistant-hint" hidden>Шаблон уже змінився. Надішліть новий запит.</p><div class="gpt-actions"><button type="button" id="gptPreview">Переглянути результат</button><button type="button" class="assistant-action" id="gptApply">Застосувати</button></div></section></div>';
        const dialog = document.createElement('dialog');
        dialog.id = 'gptProposalDialog'; dialog.className = 'gpt-proposal-dialog';
        dialog.setAttribute('aria-labelledby', 'gptProposalTitle');
        dialog.innerHTML = '<header><h2 id="gptProposalTitle">Оновлений дизайн</h2><button type="button" id="gptClosePreview" aria-label="Закрити перегляд">✕</button></header>'
            + '<p id="gptProposalMessage"></p>'
            + '<div id="gptProposalViewport"><div class="template-preview-canvas"><iframe id="gptProposalFrame" title="Попередній перегляд пропозиції GPT" sandbox="" referrerpolicy="no-referrer"></iframe></div></div>'
            + '<footer><p>Зміну можна скасувати.</p><button type="button" class="button primary" id="gptApplyPreview">Застосувати</button></footer>';
        document.body.append(dialog);
        const snapshot = () => options.getState();
        const matches = state => proposal && proposal.scope === state.scope && proposal.source === state.source
            && proposal.revision === state.revision;
        function refresh() {
            const state = snapshot(), stale = proposal && !matches(state);
            $('Send').disabled = busy || !account?.enabled || !account?.authenticated || account.remainingTokens <= 0 || !state.valid || state.importPending;
            $('Prompt').disabled = busy;
            $('Reload').disabled = busy;
            $('Reload').hidden = !needsRecovery && (!account?.authenticated || Boolean(account.enabled && account.remainingTokens > 0));
            $('Send').textContent = busy ? 'GPT оновлює дизайн…' : 'Оновити дизайн з GPT';
            $('Result').hidden = !proposal;
            $('Stale').hidden = !stale;
            $('Apply').disabled = $('ApplyPreview').disabled = $('Preview').disabled = busy || !proposal || stale || !state.valid || state.importPending;
            $('ProposalMessage').textContent = proposal?.message || '';
            $('ProposalMessage').hidden = !proposal?.message;
            if (dialog.open && (!proposal || stale || !state.valid || state.importPending)) dialog.close();
        }
        function showAccount(data) {
            account = data;
            $('Access').hidden = Boolean(data.authenticated && data.enabled);
            $('Access').textContent = !data.authenticated ? 'Для GPT відкрийте редактор із налаштувань підписки у Telegram.'
                : !data.enabled ? 'GPT зараз недоступний. Спробуйте пізніше.' : '';
            const limit = Math.max(1, Number(data.dailyLimit) || 100000);
            const remaining = Math.min(limit, Math.max(0, Number(data.remainingTokens) || 0));
            const percent = Math.ceil(remaining / limit * 100);
            $('Budget').hidden = !data.authenticated || !data.enabled || remaining / limit > 0.2;
            $('Meter').max = 100; $('Meter').value = percent;
            $('Balance').textContent = $('Budget').hidden ? '' : remaining > 0
                ? 'Залишилось ' + percent + '% ліміту' : 'Денний ліміт вичерпано. Спробуйте завтра.';
            refresh();
        }
        const headers = () => token ? { 'X-Template-Assistant-Token': token } : {};
        async function requestJson(path, init = {}, timeoutMs = 15000) {
            const controller = new AbortController();
            const timer = setTimeout(() => controller.abort(), timeoutMs);
            try {
                const response = await request(options.apiBase() + path, { ...init, signal: controller.signal,
                    credentials: 'omit', cache: 'no-store', headers: { ...headers(), ...init.headers } });
                // A proxy error page is not JSON; report it as a failed request, not as a parser message.
                const data = await response.json().catch(error => { if (controller.signal.aborted) throw error; return {}; });
                return { response, data };
            } catch (error) {
                if (controller.signal.aborted) throw new Error('Час очікування GPT вичерпано. Натисніть «Оновити доступ» перед повторною спробою.');
                if (error?.name === 'TypeError') throw new Error('Немає зв’язку з GPT. Натисніть «Оновити доступ».');
                throw error;
            } finally { clearTimeout(timer); }
        }
        function forgetIdentity() {
            token = ''; options.onAuthLost?.();
            showAccount({ enabled: account?.enabled, authenticated: false });
        }
        async function loadStatus() {
            const revision = ++statusRevision;
            needsRecovery = false;
            try {
                const { response, data } = await requestJson('/template-editor/assistant/status');
                if (revision !== statusRevision) return;
                if (response.status === 401) { forgetIdentity(); return; }
                if (!response.ok) throw new Error(data.error || 'Не вдалося перевірити ліміт GPT.');
                showAccount(data);
            } catch (error) {
                if (revision === statusRevision) {
                    account = null; needsRecovery = true;
                    $('Budget').hidden = true;
                    $('Balance').textContent = '';
                    $('Access').hidden = false;
                    $('Access').textContent = error.message || 'Не вдалося з’єднатися з GPT. Спробуйте ще раз.';
                    refresh();
                }
            }
        }
        async function send() {
            if (busy) return;
            const state = snapshot(), prompt = $('Prompt').value.trim();
            if (!account?.enabled || !account?.authenticated || account.remainingTokens <= 0) return;
            if (!state.valid || state.importPending) { $('Status').textContent = 'Спершу виправте HTML або дочекайтеся імпорту.'; return; }
            if (!prompt || prompt.length > 2000) { $('Status').textContent = 'Опишіть бажані зміни: від 1 до 2000 символів.'; return; }
            if (new TextEncoder().encode(state.source).length > 48 * 1024) { $('Status').textContent = 'GPT підтримує шаблони до 48 КіБ. Зменште HTML або скористайтеся ручним редагуванням.'; return; }
            busy = true; statusRevision++; proposal = null; needsRecovery = false;
            $('Status').textContent = 'Оновлюємо дизайн…';
            refresh();
            try {
                // The deadline covers response headers AND the JSON body. Never retry a paid
                // request automatically: a lost response may still have consumed the budget.
                const { response, data } = await requestJson('/template-editor/assistant', { method: 'POST',
                    headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ prompt, html: state.source, scope: state.scope }) }, 240000);
                if (data.usage && account) showAccount({ ...account, ...data.usage });
                if (response.status === 401) forgetIdentity();
                if (!response.ok) throw new Error(data.error || 'GPT не зміг підготувати зміни. Спробуйте пізніше.');
                const html = options.core.normalize(data.html);
                proposal = { html, message: String(data.message || ''), source: state.source, scope: state.scope, revision: state.revision };
                $('Status').textContent = matches(snapshot()) ? '' : 'Шаблон змінився під час запиту. Надішліть новий запит.';
            } catch (error) {
                $('Status').textContent = error.message || 'З’єднання перервано. Натисніть «Оновити доступ».';
                await loadStatus();
                needsRecovery = true;
            } finally {
                busy = false; refresh();
                if (proposal && matches(snapshot()) && snapshot().valid && !snapshot().importPending) preview();
            }
        }
        function apply() {
            const state = snapshot();
            if (busy || !matches(state) || !state.valid || state.importPending) return;
            if (options.apply(proposal.html) === false) return;
            proposal = null;
            if (dialog.open) dialog.close();
            $('Status').textContent = 'Дизайн оновлено.';
            refresh();
        }
        function preview() {
            const state = snapshot();
            if (busy || !matches(state) || !state.valid || state.importPending) return;
            try {
                if (!dialog.open) dialog.showModal();
                options.renderProposal($('ProposalFrame'), proposal.html, proposal.scope, $('ProposalViewport'));
            } catch (error) { $('Status').textContent = error.message || 'Не вдалося показати пропозицію.'; }
        }
        $('Send').addEventListener('click', send);
        $('Reload').addEventListener('click', () => { $('Status').textContent = ''; return loadStatus(); });
        $('Preview').addEventListener('click', preview);
        $('Apply').addEventListener('click', apply);
        $('ApplyPreview').addEventListener('click', apply);
        $('ClosePreview').addEventListener('click', () => dialog.close());
        dialog.addEventListener('close', () => options.core.cancelPreview?.($('ProposalFrame')));
        global.addEventListener?.('resize', () => { if (dialog.open) preview(); });
        refresh();
        return { start: loadStatus, refresh, send, apply, preview, snapshot: () => ({ busy, proposal: proposal?.html || null, stale: Boolean(proposal && !matches(snapshot())) }) };
    }
    global.TemplateGptAssistant = Object.freeze({ create });
})(window);
