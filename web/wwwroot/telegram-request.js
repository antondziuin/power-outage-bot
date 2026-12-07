(function () {
  'use strict';

  const authorizationMessage = 'Сеанс Telegram завершився. Поверніться до меню бота й знову оберіть потрібну дію, щоб отримати нову кнопку відкриття.';
  let authorizationError = null;
  let launchCredential = '';

  // Keyboard Web Apps may have no initData. The bot supplies a short-lived signed
  // launch credential in the fragment, which is never part of an HTTP request.
  const currentUrl = new URL(window.location.href);
  const subscriptionId = currentUrl.searchParams.get('subscriptionId') || '';
  const storageKey = `dtek-webapp-launch-v1:${currentUrl.pathname}:${subscriptionId}`;
  const launchMetadata = (credential) => {
    try {
      const encoded = credential.split('.')[1].replace(/-/g, '+').replace(/_/g, '/');
      const claims = JSON.parse(atob(encoded + '='.repeat((4 - encoded.length % 4) % 4)));
      const now = Math.floor(Date.now() / 1000);
      if (!Number.isSafeInteger(claims.iat) || !Number.isSafeInteger(claims.exp)
          || claims.iat > now + 30 || claims.exp <= now || claims.exp - claims.iat > 900
          || claims.exp <= claims.iat || !/^[A-Za-z0-9_-]{22}$/.test(claims.n)
          || (subscriptionId ? claims.s !== 'subscription' || claims.b !== subscriptionId
            : claims.s !== 'catalog' || claims.b !== '')) return null;
      return claims;
    } catch { return null; }
  };
  const forgetStoredLaunch = () => {
    try { window.sessionStorage?.removeItem(storageKey); } catch { /* Storage can be unavailable in a WebView. */ }
  };
  const fragment = new URLSearchParams(currentUrl.hash.slice(1));
  const launches = fragment.getAll('launch');
  if (launches.length > 0) {
    forgetStoredLaunch();
    fragment.delete('launch');
    currentUrl.hash = fragment.toString();
    window.history.replaceState(window.history.state, '', currentUrl.pathname + currentUrl.search + currentUrl.hash);
    if (launches.length === 1 && launches[0].length <= 2048
      && /^v1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.test(launches[0])) {
      launchCredential = launches[0];
      if (launchMetadata(launchCredential)) {
        try { window.sessionStorage?.setItem(storageKey, launchCredential); } catch { /* Keep the in-memory launch. */ }
      }
    }
  } else {
    // A reload retains only this tab's exact page/subscription capability. The
    // original signature, owner, scope and expiration are still checked server-side.
    try {
      const stored = window.sessionStorage?.getItem(storageKey);
      if (typeof stored === 'string' && stored.length <= 2048
          && /^v1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.test(stored) && launchMetadata(stored)) {
        launchCredential = stored;
      } else forgetStoredLaunch();
    } catch { /* A disabled store must not prevent the original launch. */ }
  }

  const requireReopen = () => {
    if (!authorizationError) {
      authorizationError = new Error(authorizationMessage);
      authorizationError.status = 401;
      launchCredential = '';
      forgetStoredLaunch();
      window.dispatchEvent(new CustomEvent('telegram-webapp-auth-required', {
        detail: { message: authorizationMessage }
      }));
    }
    return authorizationError;
  };

  const submissionContext = () => {
    if (authorizationError) throw authorizationError;
    if (!launchCredential) return null; // Legacy forms without signed launches remain compatible.
    const metadata = launchMetadata(launchCredential);
    if (!metadata) throw requireReopen();
    return Object.freeze({ launchId: metadata.n, launchToken: launchCredential });
  };

  const authenticatedFetch = async (input, options = {}) => {
    if (authorizationError) {
      throw authorizationError;
    }

    // initData is a credential. Keep it out of URLs and never send it to another origin.
    const url = new URL(input, window.location.href);
    if (url.origin !== window.location.origin || !['http:', 'https:'].includes(url.protocol)) {
      throw new Error('Запит до зовнішнього сервісу заборонено.');
    }

    const headers = new Headers(options.headers);
    const initData = window.Telegram?.WebApp?.initData;
    headers.delete('X-Telegram-Init-Data');
    headers.delete('X-Telegram-Launch');
    if (typeof initData === 'string' && initData.length > 0) {
      headers.set('X-Telegram-Init-Data', initData);
    }
    if (launchCredential) {
      headers.set('X-Telegram-Launch', launchCredential);
    }

    const response = await fetch(url.href, {
      ...options,
      headers,
      cache: 'no-store',
      credentials: 'same-origin',
      redirect: 'error'
    });

    if (response.status === 401) {
      throw requireReopen();
    }

    return response;
  };

  // Inline Web Apps cannot use sendData. The signed launch is the idempotency
  // key, and "pending" only means that the worker has not applied the command yet.
  let submissionAttempt = null;
  const submit = async (apiBase, payload, { onPending = () => {} } = {}) => {
    const context = submissionContext();
    if (!context || !window.Telegram?.WebApp?.initData) throw requireReopen();
    if (!submissionAttempt) {
      const query = subscriptionId ? '?subscriptionId=' + encodeURIComponent(subscriptionId) : '';
      submissionAttempt = {
        url: apiBase.replace(/\/$/, '') + '/submissions' + query,
        statusUrl: apiBase.replace(/\/$/, '') + '/submissions/' + encodeURIComponent(context.launchId) + query,
        body: JSON.stringify({ ...payload, ...context }),
        accepted: false,
        result: null
      };
    }
    const attempt = submissionAttempt;
    if (attempt.result) return attempt.result;

    const request = async (statusOnly) => {
      const controller = new AbortController();
      const timeout = setTimeout(() => controller.abort(), 12000);
      try {
        const response = await authenticatedFetch(statusOnly ? attempt.statusUrl : attempt.url,
          statusOnly ? { signal: controller.signal } : {
            method: 'POST', headers: { 'Content-Type': 'application/json' },
            body: attempt.body, signal: controller.signal
          });
        const data = await response.json().catch(() => ({}));
        if (!response.ok) {
          const error = new Error(data.message || data.error || 'Не вдалося перевірити збереження. Спробуйте ще раз.');
          error.status = response.status;
          error.code = data.code;
          error.templateNotQueued = !statusOnly && !attempt.accepted
            && response.status === 400 && error.code === 'invalid_template';
          if (error.templateNotQueued)
            submissionAttempt = null;
          throw error;
        }
        if (data.submissionId !== context.launchId || !['pending', 'completed', 'rejected'].includes(data.status)) {
          throw new Error('Не вдалося перевірити результат. Спробуйте ще раз.');
        }
        attempt.accepted = true;
        if (data.status !== 'pending') attempt.result = data;
        return data;
      } finally { clearTimeout(timeout); }
    };

    let result = await request(attempt.accepted);
    // The bot may still be waiting for its normal Telegram long-poll to end.
    // Give the worker time to acknowledge without making the user tap again.
    for (let poll = 0; result.status === 'pending' && poll < 30; poll++) {
      onPending(result);
      await new Promise(resolve => setTimeout(resolve, 1500));
      result = await request(true);
    }
    return result;
  };

  window.TelegramWebAppRequest = Object.freeze({
    fetch: authenticatedFetch,
    submissionContext,
    submit,
    get usesServerSubmission() { return typeof window.Telegram?.WebApp?.initData === 'string' && window.Telegram.WebApp.initData.length > 0; },
    get authenticationRequired() { return authorizationError !== null; },
    authorizationMessage
  });
})();
