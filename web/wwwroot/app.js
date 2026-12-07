const firstExisting = (...ids) => {
  for (const id of ids) {
    const el = document.getElementById(id);
    if (el) {
      return el;
    }
  }

  return null;
};

const ensureDropdown = (existing, wrap, id) => {
  if (existing) {
    existing.id = id;
    existing.classList.add('dropdown');
    return existing;
  }

  if (!wrap) {
    return null;
  }

  const dropdown = document.createElement('div');
  dropdown.id = id;
  dropdown.className = 'dropdown';
  dropdown.hidden = true;
  wrap.appendChild(dropdown);
  return dropdown;
};

const ensureHint = (existing, field, id, text) => {
  if (existing) {
    existing.id = id;
    existing.classList.add('hint');
    return existing;
  }

  if (!field) {
    return null;
  }

  const hint = document.createElement('p');
  hint.id = id;
  hint.className = 'hint';
  hint.hidden = true;
  hint.textContent = text;
  field.appendChild(hint);
  return hint;
};

const regionSelect = firstExisting('regionSelect');
const modeSelect = firstExisting('modeSelect');
const cityField = firstExisting('cityField');
const cityInput = firstExisting('cityInput', 'cityQuery');
const streetInput = firstExisting('streetInput', 'streetQuery');
const houseInput = firstExisting('houseInput', 'houseQuery');
const houseRetryBtn = firstExisting('houseRetryBtn');
const groupField = firstExisting('groupField');
const groupInput = firstExisting('groupInput', 'groupQuery');
const confirmBtn = firstExisting('confirmBtn');
const statusText = firstExisting('statusText');
const loadingOverlay = firstExisting('loadingOverlay');
const addressReviewField = firstExisting('addressReviewField');
const addressReviewText = firstExisting('addressReviewText');
const addressReviewBackBtn = firstExisting('addressReviewBackBtn');
const addressReviewNextBtn = firstExisting('addressReviewNextBtn');
const groupReviewField = firstExisting('groupReviewField');
const groupReviewAddressText = firstExisting('groupReviewAddressText');
const groupReviewDetectedText = firstExisting('groupReviewDetectedText');
const groupReviewBackBtn = firstExisting('groupReviewBackBtn');
const groupUseManualBtn = firstExisting('groupUseManualBtn');
const groupUseAutoBtn = firstExisting('groupUseAutoBtn');
const groupReviewConfirmBtn = firstExisting('groupReviewConfirmBtn');
const groupReviewLinesWrap = firstExisting('groupReviewLinesWrap');

const cityWrap = firstExisting('cityWrap') ?? cityInput?.closest('.autocomplete') ?? cityInput?.parentElement ?? null;
const streetWrap = firstExisting('streetWrap') ?? streetInput?.closest('.autocomplete') ?? streetInput?.parentElement ?? null;
const houseWrap = firstExisting('houseWrap') ?? houseInput?.closest('.autocomplete') ?? houseInput?.parentElement ?? null;
const groupWrap = firstExisting('groupWrap') ?? groupInput?.closest('.autocomplete') ?? groupInput?.parentElement ?? null;

let cityDropdown = firstExisting('cityDropdown', 'citySuggestions');
let streetDropdown = firstExisting('streetDropdown', 'streetSuggestions');
let houseDropdown = firstExisting('houseDropdown', 'houseSuggestions');
let groupDropdown = firstExisting('groupDropdown', 'groupSuggestions');

cityDropdown = ensureDropdown(cityDropdown, cityWrap, 'cityDropdown');
streetDropdown = ensureDropdown(streetDropdown, streetWrap, 'streetDropdown');
houseDropdown = ensureDropdown(houseDropdown, houseWrap, 'houseDropdown');
groupDropdown = ensureDropdown(groupDropdown, groupWrap, 'groupDropdown');

// The address fields are ARIA comboboxes: focus stays in the field, the list is a listbox and the
// highlighted option is announced through aria-activedescendant, so the options are no Tab stops.
const wireCombobox = (input, dropdown, listLabel) => {
  if (typeof input?.setAttribute !== 'function' || typeof dropdown?.setAttribute !== 'function') {
    return;
  }

  dropdown.comboboxInput = input;
  input.setAttribute('role', 'combobox');
  input.setAttribute('aria-autocomplete', 'list');
  input.setAttribute('aria-expanded', 'false');
  input.setAttribute('aria-controls', dropdown.id);
  dropdown.setAttribute('role', 'listbox');
  dropdown.setAttribute('aria-label', listLabel);
  // Picking an option must not take focus from the field: the list would close before the click lands.
  dropdown.addEventListener('pointerdown', (event) => event.preventDefault());
  // Leaving the field with Tab closes its list instead of leaving it over the next field.
  input.addEventListener('focusout', () => hideDropdown(dropdown));
};

wireCombobox(cityInput, cityDropdown, 'Знайдені міста');
wireCombobox(streetInput, streetDropdown, 'Знайдені вулиці');
wireCombobox(houseInput, houseDropdown, 'Знайдені будинки');
wireCombobox(groupInput, groupDropdown, 'Групи відключень');

const streetField = streetWrap?.closest('.field') ?? streetWrap?.parentElement ?? null;
const houseField = houseWrap?.closest('.field') ?? houseWrap?.parentElement ?? null;
const resolvedGroupField = groupField ?? groupWrap?.closest('.field') ?? groupWrap?.parentElement ?? null;
const modeField = modeSelect?.closest('.field') ?? null;
// This hint improves the edit form; the bot independently enforces the allowed selection.
const addressOnlySetup = new URLSearchParams(window.location.search).get('addressOnly') === '1';
const onboardingEnabled = !addressOnlySetup && new URLSearchParams(window.location.search).get('wizard') === '1';
const destinationStep = firstExisting('destinationStep');
const notificationsStep = firstExisting('notificationsStep');
const summaryStep = firstExisting('summaryStep');
const setupSaveBtn = firstExisting('setupSaveBtn');
const regionField = regionSelect?.closest('.field') ?? null;
const confirmActions = confirmBtn?.closest('.actions') ?? null;
const addressReviewActions = addressReviewField?.querySelector('.review-actions') ?? null;
const groupReviewActions = groupReviewField?.querySelector('.review-actions') ?? null;

let streetHint = firstExisting('streetHint');
let houseHint = firstExisting('houseHint');
let groupHint = firstExisting('groupHint');

streetHint = ensureHint(streetHint, streetField, 'streetHint', 'Спочатку оберіть місто зі списку.');
houseHint = ensureHint(houseHint, houseField, 'houseHint', 'Спочатку оберіть вулицю зі списку.');
groupHint = ensureHint(groupHint, resolvedGroupField, 'groupHint', 'Спочатку оберіть населений пункт, потім групу зі списку (або введіть 3.2).');

for (const legacyId of ['citySelect', 'streetSelect', 'houseSelect']) {
  const legacyElement = document.getElementById(legacyId);
  if (legacyElement) {
    legacyElement.style.display = 'none';
  }
}

const canRun = !!(
  regionSelect
  && modeSelect
  && cityField
  && cityInput
  && cityDropdown
  && streetInput
  && streetDropdown
  && houseInput
  && houseDropdown
  && groupInput
  && groupDropdown
  && confirmBtn
  && addressReviewField
  && addressReviewText
  && addressReviewBackBtn
  && addressReviewNextBtn
  && groupReviewField
  && groupReviewAddressText
  && groupReviewDetectedText
  && groupReviewBackBtn
  && groupUseManualBtn
  && groupUseAutoBtn
  && groupReviewConfirmBtn
  && statusText
);

const tg = window.Telegram && window.Telegram.WebApp ? window.Telegram.WebApp : null;
if (tg) {
  tg.ready();
  tg.expand();
}

const state = {
  regions: [],
  regionId: '',
  mode: 'address',
  submitting: false,
  submissionLocked: false,
  submissionPayload: null,
  pendingSelection: null,
  stage: 'form',
  requiresCity: true,
  city: '',
  street: '',
  streetSelected: false,
  house: '',
  groupKey: '',
  addressGroupMode: 'auto',
  autoGroupKey: '',
  autoGroupLabel: '',
  autoGroupResolved: false,
  autoGroupError: '',
  lines: [],
  selectedLineId: '',
  selectedLineLabel: '',
  addressReviewToken: 0,
  cityOptions: [],
  streetOptions: [],
  houseOptions: [],
  groupOptions: [],
  houseCatalog: [],
  houseCatalogSourceKey: '',
  houseCatalogLoaded: false,
  houseCatalogLoading: false,
  houseCatalogLoadingKey: '',
  streetCatalog: [],
  streetCatalogSourceKey: '',
  streetCatalogLoaded: false,
  streetCatalogLoading: null,
  streetCatalogLoadingKey: '',
  groupCatalog: [],
  groupCatalogSourceKey: '',
  groupCatalogLoaded: false,
  groupCatalogLoading: false,
  groupCatalogLoadingKey: '',
  cityActive: -1,
  streetActive: -1,
  houseActive: -1,
  groupActive: -1,
  cityReqToken: 0,
  streetReqToken: 0,
  houseReqToken: 0,
  groupReqToken: 0
};

const InputRequestDebounceMs = 400;
const LocalFilterDebounceMs = 120;
const RequestRetryCount = 2;
const RequestRetryDelayMs = 350;
const RequestTimeoutMs = 15000;
const LoadingOverlayDelayMs = 280;
const LoadingOverlayMinVisibleMs = 220;
const HousePendingRetryLimit = 3;
const houseRetry = { timer: null, notBefore: 0, attempts: 0 };

let apiBase = '/api';

const loadingState = {
  pendingRequests: 0,
  showTimer: null,
  visibleSince: 0
};

const showLoadingOverlay = () => {
  if (!loadingOverlay || !loadingOverlay.hidden) {
    return;
  }

  loadingOverlay.hidden = false;
  loadingOverlay.setAttribute('aria-hidden', 'false');
  document.body.classList.add('is-loading');
  loadingState.visibleSince = Date.now();
};

const hideLoadingOverlay = () => {
  if (!loadingOverlay || loadingOverlay.hidden) {
    return;
  }

  loadingOverlay.hidden = true;
  loadingOverlay.setAttribute('aria-hidden', 'true');
  document.body.classList.remove('is-loading');
  loadingState.visibleSince = 0;
};

const beginLoadingRequest = () => {
  loadingState.pendingRequests += 1;

  if (loadingState.pendingRequests !== 1) {
    return;
  }

  if (loadingState.showTimer) {
    clearTimeout(loadingState.showTimer);
  }

  loadingState.showTimer = setTimeout(() => {
    loadingState.showTimer = null;
    if (loadingState.pendingRequests > 0) {
      showLoadingOverlay();
    }
  }, LoadingOverlayDelayMs);
};

const endLoadingRequest = () => {
  if (loadingState.pendingRequests > 0) {
    loadingState.pendingRequests -= 1;
  }

  if (loadingState.pendingRequests > 0) {
    return;
  }

  if (loadingState.showTimer) {
    clearTimeout(loadingState.showTimer);
    loadingState.showTimer = null;
  }

  if (!loadingOverlay || loadingOverlay.hidden) {
    return;
  }

  const elapsed = Date.now() - loadingState.visibleSince;
  const remaining = Math.max(LoadingOverlayMinVisibleMs - elapsed, 0);
  if (remaining > 0) {
    setTimeout(() => {
      if (loadingState.pendingRequests === 0) {
        hideLoadingOverlay();
      }
    }, remaining);
    return;
  }

  hideLoadingOverlay();
};

const debounce = (fn, delay) => {
  let timer = null;
  return (...args) => {
    if (timer) {
      clearTimeout(timer);
    }

    timer = setTimeout(() => fn(...args), delay);
  };
};

const normalizeValue = (value) => (value || '').trim();
const normalizeSearchText = (value) => normalizeValue(value)
  .toUpperCase()
  .replaceAll('’', '')
  .replaceAll("'", '')
  .replaceAll('`', '')
  .replaceAll('ʼ', '');
const normalizeCompactSearchText = (value) => normalizeSearchText(value).replace(/[\s/.-]+/g, '');

const suggestLocalValues = (values, query, limit) => {
  const prepared = (Array.isArray(values) ? values : [])
    .map((x) => normalizeValue(x))
    .filter((x) => x.length > 0);

  if (prepared.length === 0) {
    return [];
  }

  const normalizedQuery = normalizeSearchText(query);
  if (!normalizedQuery) {
    return prepared.slice(0, limit);
  }
  const compactQuery = normalizeCompactSearchText(query);

  const normalizedValues = prepared.map((value) => ({
    value,
    normalized: normalizeSearchText(value),
    compact: normalizeCompactSearchText(value)
  }));

  const result = [];
  const seen = new Set();
  const pushIfMissing = (value) => {
    if (seen.has(value)) {
      return;
    }
    seen.add(value);
    result.push(value);
  };

  normalizedValues
    .filter((x) => x.normalized === normalizedQuery || (compactQuery && x.compact === compactQuery))
    .forEach((x) => pushIfMissing(x.value));

  normalizedValues
    .filter((x) => x.normalized.startsWith(normalizedQuery) || (compactQuery && x.compact.startsWith(compactQuery)))
    .forEach((x) => pushIfMissing(x.value));

  if (result.length > 0) {
    return result.slice(0, limit);
  }

  normalizedValues
    .filter((x) => x.normalized
      .split(/[\s/.-]+/)
      .some((token) => token.startsWith(normalizedQuery) || (compactQuery && token.startsWith(compactQuery))))
    .forEach((x) => pushIfMissing(x.value));

  if (result.length > 0) {
    return result.slice(0, limit);
  }

  normalizedValues
    .filter((x) => x.normalized.includes(normalizedQuery) || (compactQuery && x.compact.includes(compactQuery)))
    .forEach((x) => pushIfMissing(x.value));

  return result.slice(0, limit);
};
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const shouldRetryStatus = (status) => (
  status === 408
  || status === 425
  || (status >= 500 && status !== 502)
);

const buildHttpError = (status, text) => {
  const error = new Error(text || `HTTP ${status}`);
  error.status = status;
  try {
    const problem = JSON.parse(text);
    if (typeof problem?.code === 'string' && /^[a-z_]{1,64}$/.test(problem.code)) {
      error.code = problem.code;
    }
  } catch {
    // Upstream HTML and other error bodies are never shown as a catalogue state.
  }
  return error;
};

const setStatus = (text, isError = false) => {
  if (!statusText) {
    return;
  }

  if (window.TelegramWebAppRequest.authenticationRequired) {
    text = window.TelegramWebAppRequest.authorizationMessage;
    isError = true;
  }

  statusText.textContent = text || '';
  statusText.classList.toggle('error', !!isError);
};

const extractGroupNumber = (value) => {
  const normalized = normalizeValue(value)
    .toUpperCase()
    .replace(/^ГРУПА\s*/i, '')
    .replace(/^GPV\s*/i, '');
  const match = normalized.match(/^(\d+)\.(\d+)$/);
  if (!match) {
    return '';
  }

  return `${match[1]}.${match[2]}`;
};

const formatGroupUiValue = (value) => extractGroupNumber(value) || normalizeValue(value);

const formatGroupDropdownLabel = (value) => {
  const groupNumber = extractGroupNumber(value);
  if (!groupNumber) {
    return normalizeValue(value);
  }

  return `Група ${groupNumber}`;
};

const normalizeManualGroupKey = (value) => {
  const groupNumber = extractGroupNumber(value);
  if (!groupNumber) {
    return '';
  }

  return `GPV${groupNumber}`;
};

const extractGroupQuery = (value) => {
  return normalizeValue(value)
    .toUpperCase()
    .replace(/^ГРУПА\s*/i, '')
    .replace(/^GPV\s*/i, '')
    .trim();
};

const suggestGroups = (values, query, limit) => {
  const prepared = (Array.isArray(values) ? values : []).filter((v) => normalizeValue(v).length > 0);
  if (prepared.length === 0) {
    return [];
  }

  const rawQuery = extractGroupQuery(query);
  if (!rawQuery) {
    return prepared.slice(0, limit);
  }

  const withNumbers = prepared.map((value) => ({
    value,
    number: extractGroupNumber(value),
  }));

  const result = [];
  const seen = new Set();
  const pushIfMissing = (value) => {
    if (!seen.has(value)) {
      seen.add(value);
      result.push(value);
    }
  };

  // Exact match on group number (e.g. "1.2" → "GPV1.2")
  withNumbers.filter((x) => x.number === rawQuery).forEach((x) => pushIfMissing(x.value));

  // startsWith on group number (e.g. "1" → "1.1", "1.2"; "1." → "1.1")
  withNumbers
    .filter((x) => x.number && x.number !== rawQuery && x.number.startsWith(rawQuery))
    .forEach((x) => pushIfMissing(x.value));

  if (result.length > 0) {
    return result.slice(0, limit);
  }

  // includes fallback (e.g. ".2" → "1.2", "2.2")
  withNumbers
    .filter((x) => x.number && x.number.includes(rawQuery))
    .forEach((x) => pushIfMissing(x.value));

  if (result.length > 0) {
    return result.slice(0, limit);
  }

  // Generic fallback for non-numeric queries
  return suggestLocalValues(values, query, limit);
};

const isGroupMode = () => state.mode === 'group';
const supportsAddressSelection = () => state.regions.find(region => region.id === state.regionId)?.capabilities?.addressSelection !== false;
const isAddressMode = () => !isGroupMode();
const isAddressGroupManualStage = () => (
  isAddressMode()
  && state.stage === 'confirmGroup'
  && state.addressGroupMode === 'manual'
);
const isGroupInputActive = () => isGroupMode() || isAddressGroupManualStage();
const canPickGroupNow = () => state.regionId && (!state.requiresCity || !!state.city);

const setFieldVisible = (field, visible) => {
  if (!field) {
    return;
  }

  field.hidden = !visible;
  field.style.display = visible ? '' : 'none';
};

const buildSelectedAddressLabel = () => {
  const selectedRegion = state.regions.find((x) => x.id === state.regionId);
  const parts = [];
  const regionLabel = normalizeValue(selectedRegion?.name || state.regionId);
  if (regionLabel) {
    parts.push(regionLabel);
  }

  if (state.requiresCity) {
    const cityLabel = normalizeValue(state.city);
    if (cityLabel) {
      parts.push(cityLabel);
    }
  }

  const streetLabel = normalizeValue(state.street);
  if (streetLabel) {
    parts.push(streetLabel);
  } else if (state.streetSelected) {
    parts.push('без назви вулиці');
  }

  const houseLabel = normalizeValue(state.house);
  if (houseLabel) {
    parts.push(`буд. ${houseLabel}`);
  }

  return parts.join(', ');
};

const resetAddressReviewFlow = () => {
  state.addressReviewToken += 1;
  state.stage = 'form';
  state.addressGroupMode = 'auto';
  state.autoGroupKey = '';
  state.autoGroupLabel = '';
  state.autoGroupResolved = false;
  state.autoGroupError = '';
  if (addressReviewNextBtn) {
    addressReviewNextBtn.disabled = false;
  }
};

const renderAddressReview = () => {
  if (!addressReviewText) {
    return;
  }

  let text = `Перевірте адресу:\n${buildSelectedAddressLabel()}`;
  if (state.lines && state.lines.length > 1 && state.selectedLineId) {
    const active = state.lines.find((l) => l.id === state.selectedLineId) || state.lines[0];
    const groupName = active.groupLabel || formatGroupDropdownLabel(active.groupKey);
    text += `\nЛінія живлення: ${active.label} (${groupName})`;
  }
  text += '\n\nАдреса вірна?';

  addressReviewText.textContent = text;
};

const renderLinesSelector = () => {
  if (!groupReviewLinesWrap) {
    return;
  }

  if (state.stage !== 'confirmGroup' || state.addressGroupMode !== 'auto' || !state.lines || state.lines.length <= 1) {
    groupReviewLinesWrap.hidden = true;
    groupReviewLinesWrap.innerHTML = '';
    return;
  }

  groupReviewLinesWrap.hidden = false;
  groupReviewLinesWrap.innerHTML = '';

  state.lines.forEach((line) => {
    const isSelected = state.selectedLineId ? state.selectedLineId === line.id : state.autoGroupKey === line.groupKey;
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = `line-option-btn${isSelected ? ' selected' : ''}`;
    btn.setAttribute('aria-pressed', isSelected ? 'true' : 'false');

    const radioSpan = document.createElement('span');
    radioSpan.className = 'line-radio';
    radioSpan.textContent = isSelected ? '●' : '○';

    const labelSpan = document.createElement('span');
    labelSpan.className = 'line-label';
    labelSpan.textContent = line.label;

    const groupSpan = document.createElement('span');
    groupSpan.className = 'line-group';
    groupSpan.textContent = line.groupLabel || formatGroupDropdownLabel(line.groupKey);

    btn.appendChild(radioSpan);
    btn.appendChild(labelSpan);
    btn.appendChild(groupSpan);

    btn.addEventListener('click', () => {
      state.selectedLineId = line.id;
      state.selectedLineLabel = line.label;
      state.autoGroupKey = line.groupKey;
      state.autoGroupLabel = line.groupLabel || formatGroupDropdownLabel(line.groupKey);
      state.groupKey = line.groupKey;
      renderLinesSelector();
      renderGroupReview();
      updateConfirmState();
    });

    groupReviewLinesWrap.appendChild(btn);
  });
};

const renderGroupReview = () => {
  if (groupReviewAddressText) {
    groupReviewAddressText.textContent = `Адреса: ${buildSelectedAddressLabel()}`;
  }

  if (!groupReviewDetectedText) {
    return;
  }

  const lines = [];
  if (state.autoGroupResolved) {
    if (state.lines && state.lines.length > 1) {
      lines.push(`Будинок підключено до ${state.lines.length} ліній живлення.`);
      const activeLine = state.lines.find((l) => l.id === state.selectedLineId) || state.lines[0];
      const activeGroupLabel = activeLine ? (activeLine.groupLabel || formatGroupDropdownLabel(activeLine.groupKey)) : '';
      lines.push(`Обрано: ${activeLine.label} (${activeGroupLabel}).`);
      lines.push('Оберіть лінію, якщо потрібна інша:');
    } else {
      const autoLabel = state.autoGroupLabel || formatGroupDropdownLabel(state.autoGroupKey);
      lines.push(`Автовизначена група: ${autoLabel}.`);
    }

    if (state.addressGroupMode === 'manual') {
      lines.push('Зараз увімкнено ручний вибір групи.');
    }
  } else {
    lines.push('Автовизначення групи не спрацювало.');
    if (normalizeValue(state.autoGroupError)) {
      lines.push(`Причина: ${normalizeValue(state.autoGroupError)}.`);
    }
    lines.push('Оберіть групу вручну.');
  }

  if (state.addressGroupMode === 'manual' && state.groupKey) {
    lines.push(`Обрана вручну: ${formatGroupDropdownLabel(state.groupKey)}.`);
  }

  groupReviewDetectedText.textContent = lines.join('\n');
  renderLinesSelector();
};

const applyReviewActionsLayout = (container) => {
  if (!container) {
    return;
  }

  const visibleButtons = [...container.querySelectorAll('button')]
    .filter((button) => !button.hidden);
  container.classList.toggle('single-action', visibleButtons.length <= 1);
};

const syncReviewActionsLayout = () => {
  applyReviewActionsLayout(addressReviewActions);
  applyReviewActionsLayout(groupReviewActions);
};

const applyModeVisibility = () => {
  const groupMode = isGroupMode();
  const inFormStep = state.stage === 'form';
  const showAddressReview = isAddressMode() && state.stage === 'confirmAddress';
  const showGroupReview = isAddressMode() && state.stage === 'confirmGroup';
  const showManualGroupField = isAddressGroupManualStage();

  setFieldVisible(modeField, inFormStep && !addressOnlySetup && supportsAddressSelection());
  setFieldVisible(regionField, inFormStep);
  setFieldVisible(confirmActions, inFormStep);

  setFieldVisible(cityField, inFormStep && state.requiresCity);
  setFieldVisible(streetField, inFormStep && !groupMode);
  setFieldVisible(houseField, inFormStep && !groupMode);
  setFieldVisible(resolvedGroupField, (inFormStep && groupMode) || showManualGroupField);
  setFieldVisible(addressReviewField, showAddressReview);
  setFieldVisible(groupReviewField, showGroupReview);

  if (confirmBtn) {
    confirmBtn.textContent = groupMode ? 'Підтвердити групу' : 'Перевірити адресу';
  }

  if (groupReviewConfirmBtn) {
    groupReviewConfirmBtn.textContent = state.addressGroupMode === 'manual'
      ? 'Підтвердити групу та надіслати'
      : 'Підтвердити та надіслати';
    if (typeof onboardingEnabled !== 'undefined' && onboardingEnabled) {
      groupReviewConfirmBtn.textContent = 'Далі — куди надсилати';
    }
  }

  if (groupUseManualBtn) {
    groupUseManualBtn.hidden = !(
      showGroupReview
      && state.autoGroupResolved
      && state.addressGroupMode !== 'manual'
    );
    groupUseManualBtn.textContent = state.lines && state.lines.length > 1
      ? 'Вказати іншу групу вручну'
      : 'Вказати групу вручну';
  }

  if (groupUseAutoBtn) {
    groupUseAutoBtn.hidden = !(
      showGroupReview
      && state.autoGroupResolved
      && state.addressGroupMode === 'manual'
    );
    groupUseAutoBtn.textContent = state.lines && state.lines.length > 1
      ? 'Повернутися до вибору лінії'
      : 'Використати автовизначення';
  }

  if ((inFormStep && groupMode) || showManualGroupField) {
    setHint(groupHint, state.requiresCity && !state.city);
  } else {
    setHint(groupHint, false);
  }

  if (showAddressReview) {
    renderAddressReview();
  }

  if (showGroupReview) {
    renderGroupReview();
  }

  syncReviewActionsLayout();
  if (typeof renderSetupWizard === 'function') renderSetupWizard();
};

const updateConfirmState = () => {
  if (window.TelegramWebAppRequest.authenticationRequired || state.submitting || state.submissionLocked) {
    if (confirmBtn) confirmBtn.disabled = true;
    if (groupReviewConfirmBtn) groupReviewConfirmBtn.disabled = true;
    if (typeof syncTelegramControls === 'function') syncTelegramControls();
    return;
  }

  if (confirmBtn) {
    const readyInForm = isGroupMode()
      ? (state.regionId && state.groupKey && (!state.requiresCity || state.city))
      : (state.regionId
        && (state.street || state.streetSelected)
        && state.house
        && (!state.requiresCity || state.city));

    confirmBtn.disabled = !(state.stage === 'form' && readyInForm);
  }

  if (!groupReviewConfirmBtn) {
    return;
  }

  const readyInGroupReview =
    state.stage === 'confirmGroup'
    && isAddressMode()
    && (state.addressGroupMode === 'manual'
      ? !!normalizeManualGroupKey(groupInput.value || state.groupKey)
      : state.autoGroupResolved);

  groupReviewConfirmBtn.disabled = !readyInGroupReview;
  if (typeof syncTelegramControls === 'function') syncTelegramControls();
};

// The flag only controls presentation. The worker checks that this is a new,
// owned setup session before it accepts any setup preferences.
function setupCapabilities() {
  const region = state.regions.find(item => item.id === state.regionId);
  return {
    scheduleReminders: region?.capabilities?.scheduleReminders === true,
    houseOutageNotifications: isAddressMode() && region?.capabilities?.houseOutageNotifications === true
  };
}

function collectSetupPreferences() {
  const capabilities = setupCapabilities();
  const selectedDestination = document.querySelector('input[name="destination"]:checked')?.value;
  const reminder = Number(firstExisting('setupReminderMinutes')?.value);
  // DTEK house reports: every kind, emergency only (no stabilization or planned outages), or none.
  const outageChoice = firstExisting('setupOutageMode')?.value;
  const outageMode = !capabilities.houseOutageNotifications ? 'off'
    : outageChoice === 'emergency' || outageChoice === 'off' ? outageChoice : 'all';
  return {
    destination: selectedDestination === 'chat' ? 'chat' : 'private',
    notifyOnScheduleChanges: firstExisting('setupScheduleChanges')?.checked === true,
    notifyOnOutageInfoChanges: outageMode !== 'off',
    dtekOutageEmergencyOnly: outageMode === 'emergency',
    reminderMinutes: capabilities.scheduleReminders && [15, 30].includes(reminder) ? reminder : 0,
    deleteOldMessageOnScheduleUpdate: firstExisting('setupDeleteOld')?.checked === true
  };
}

function showSetupStage(stage) {
  if (state.submitting || state.submissionLocked) return;
  state.stage = stage;
  hideAllDropdowns();
  applyModeVisibility();
  updateConfirmState();
  setStatus('');
  firstExisting('wizardTitle')?.focus({ preventScroll: true });
  window.scrollTo?.({ top: 0, behavior: 'instant' });
}

function beginSetupPreferences(payload) {
  state.pendingSelection = payload;
  showSetupStage('destination');
  enableUnsavedConfirmation();
}

function renderSetupWizard() {
  if (!onboardingEnabled) return;
  const isDestination = state.stage === 'destination';
  const isNotifications = state.stage === 'notifications';
  const isSummary = state.stage === 'summary';
  setFieldVisible(destinationStep, isDestination);
  setFieldVisible(notificationsStep, isNotifications);
  setFieldVisible(summaryStep, isSummary);
  const step = isDestination ? 2 : isNotifications ? 3 : isSummary ? 4 : 1;
  const titles = ['Знайдемо ваш графік', 'Оберіть місце отримання', 'Налаштуйте сповіщення', 'Перевірте та підключіть'];
  const descriptions = ['Вкажіть адресу. Групу відключень знайдемо автоматично.', 'Особисто для вас або для спільного чату.', 'Оберіть, які повідомлення вам потрібні.', 'Налаштування можна буде змінити в будь-який момент.'];
  if (isGroupMode()) descriptions[0] = 'Оберіть місцевість і відому вам групу відключень.';
  firstExisting('wizardEyebrow').textContent = `Крок ${step} із 4`;
  firstExisting('wizardTitle').textContent = titles[step - 1];
  firstExisting('wizardDescription').textContent = descriptions[step - 1];
  const progress = firstExisting('wizardProgress');
  progress.hidden = false;
  progress.querySelectorAll('[data-step]').forEach(item => {
    const active = Number(item.dataset.step) === step;
    item.classList.toggle('active', active);
    if (active) item.setAttribute('aria-current', 'step');
    else item.removeAttribute('aria-current');
  });
  const capabilities = setupCapabilities();
  setFieldVisible(firstExisting('setupOutageRow'), capabilities.houseOutageNotifications);
  setFieldVisible(firstExisting('setupReminderRow'), capabilities.scheduleReminders);
  if (isSummary) renderSetupSummary();
  syncTelegramControls();
}

function renderSetupSummary() {
  const preferences = collectSetupPreferences();
  const summary = firstExisting('setupSummary');
  summary.replaceChildren();
  const add = (label, value) => {
    const term = document.createElement('dt');
    const detail = document.createElement('dd');
    term.textContent = label;
    detail.textContent = value;
    summary.append(term, detail);
  };
  add(isGroupMode() ? 'Місцевість' : 'Адреса', buildSelectedAddressLabel());
  add('Група', formatGroupDropdownLabel(state.pendingSelection?.groupKey || state.groupKey));
  if (isAddressMode() && state.selectedLineLabel) add('Лінія живлення', state.selectedLineLabel);
  add('Куди надсилати', preferences.destination === 'chat' ? 'У групу або канал — підключимо в боті' : 'В особистий чат із ботом');
  add('Зміни графіка', preferences.notifyOnScheduleChanges ? 'Сповіщати' : 'Без окремих сповіщень');
  if (setupCapabilities().houseOutageNotifications) add('Повідомлення ДТЕК', !preferences.notifyOnOutageInfoChanges ? 'Не надсилати'
    : preferences.dtekOutageEmergencyOnly ? 'Лише аварійні' : 'Усі: аварійні, стабілізаційні та планові');
  if (setupCapabilities().scheduleReminders) add('Нагадування', preferences.reminderMinutes ? `За ${preferences.reminderMinutes} хвилин` : 'Вимкнено');
  add('Попередні графіки', preferences.deleteOldMessageOnScheduleUpdate ? 'Видаляти після оновлення' : 'Залишати в чаті');
  firstExisting('setupFinishHint').textContent = preferences.destination === 'chat'
    ? 'Після збереження поверніться до бота. Він допоможе додати себе в потрібний чат і перевірить права на надсилання.'
    : 'Бот збереже адресу та надсилатиме графіки сюди, щойно вони будуть доступні.';
  setupSaveBtn.textContent = preferences.destination === 'chat' ? 'Зберегти й підключити чат' : 'Підключити графіки';
}

function goBackInSetup() {
  if (state.submitting || state.submissionLocked) return;
  const previous = { confirmAddress: 'form', confirmGroup: 'confirmAddress',
    destination: isGroupMode() ? 'form' : 'confirmGroup', notifications: 'destination', summary: 'notifications' };
  if (previous[state.stage]) {
    state.addressReviewToken += 1;
    if (addressReviewNextBtn) addressReviewNextBtn.disabled = false;
    showSetupStage(previous[state.stage]);
  }
}

function setupPrimaryButton() {
  if (state.stage === 'destination') return firstExisting('destinationNextBtn');
  if (state.stage === 'notifications') return firstExisting('notificationsNextBtn');
  if (state.stage === 'summary') return setupSaveBtn;
  if (state.stage === 'confirmAddress') return addressReviewNextBtn;
  if (state.stage === 'confirmGroup') return groupReviewConfirmBtn;
  return confirmBtn;
}

function syncTelegramControls() {
  if (!tg) return;
  try {
    if (!tg.isVersionAtLeast || tg.isVersionAtLeast('6.1')) {
      if (state.stage !== 'form' && !state.submitting && !state.submissionLocked) tg.BackButton?.show();
      else tg.BackButton?.hide();
    }
    const button = setupPrimaryButton();
    if (!button || !tg.MainButton?.setParams) return;
    if (!state.submitting) tg.MainButton.hideProgress?.();
    tg.MainButton.setParams({ text: button.textContent, is_visible: true, is_active: !button.disabled && !state.submitting });
    if (state.submitting) tg.MainButton.showProgress?.(false);
  } catch {
    // All navigation remains available in the page on older Telegram clients.
  }
}

function enableUnsavedConfirmation() {
  try {
    if (!tg?.isVersionAtLeast || tg.isVersionAtLeast('6.2')) tg?.enableClosingConfirmation?.();
  } catch { /* The in-page back buttons preserve the selection on older clients. */ }
}

async function saveSetupWizard() {
  if (!state.pendingSelection || state.submitting) return;
  await sendPayloadToTelegram(state.submissionPayload || {
    ...state.pendingSelection,
    setupPreferences: collectSetupPreferences()
  });
}

// A background request does not cover the form with the loading overlay.
const fetchJson = async (url, retryCount = RequestRetryCount, { background = false } = {}) => {
  if (!background) {
    beginLoadingRequest();
  }
  try {
    let attempt = 0;

    while (true) {
      const controller = new AbortController();
      const timeoutId = setTimeout(() => controller.abort(), RequestTimeoutMs);
      try {
        const response = await window.TelegramWebAppRequest.fetch(url, { signal: controller.signal });
        if (!response.ok) {
          const text = await response.text();
          const error = buildHttpError(response.status, text);
          error.retryAfter = response.headers.get('Retry-After');
          if (attempt < retryCount && !error.retryAfter && shouldRetryStatus(response.status)) {
            clearTimeout(timeoutId);
            attempt++;
            await sleep(RequestRetryDelayMs * attempt);
            continue;
          }

          clearTimeout(timeoutId);
          throw error;
        }

        const payload = await response.json();
        clearTimeout(timeoutId);
        return payload;
      } catch (error) {
        clearTimeout(timeoutId);
        if (error?.name === 'AbortError') {
          throw buildHttpError(408, 'Request timeout');
        }

        const status = error?.status;
        const canRetry = !error?.retryAfter && (typeof status !== 'number' || shouldRetryStatus(status));
        if (attempt < retryCount && canRetry) {
          attempt++;
          await sleep(RequestRetryDelayMs * attempt);
          continue;
        }

        throw error;
      }
    }
  } finally {
    if (!background) {
      endLoadingRequest();
    }
  }
};

const toQuery = (params) => {
  const usp = new URLSearchParams();
  Object.entries(params).forEach(([key, value]) => {
    if (value !== null && value !== undefined && (String(value).trim() !== '' || key === 'street' && value === '')) {
      usp.set(key, value);
    }
  });
  return usp.toString();
};

const hideDropdown = (dropdown) => {
  if (!dropdown) {
    return;
  }

  dropdown.hidden = true;
  dropdown.comboboxInput?.setAttribute('aria-expanded', 'false');
  dropdown.comboboxInput?.removeAttribute('aria-activedescendant');
};

const hideAllDropdowns = () => {
  hideDropdown(cityDropdown);
  hideDropdown(streetDropdown);
  hideDropdown(houseDropdown);
  hideDropdown(groupDropdown);
};

const setHint = (hint, visible) => {
  if (!hint) {
    return;
  }

  hint.hidden = !visible;
};

const highlightActiveItem = (dropdown, activeIndex) => {
  if (!dropdown) {
    return;
  }

  let activeItem = null;
  [...dropdown.children].forEach((el, idx) => {
    const active = idx === activeIndex;
    el.classList.toggle('active', active);
    el.setAttribute?.('aria-selected', active ? 'true' : 'false');
    if (active) {
      activeItem = el;
    }
  });

  // The field keeps focus; tell assistive technology which option the arrows reached and keep it in view.
  const input = dropdown.comboboxInput;
  if (activeItem?.id) {
    input?.setAttribute('aria-activedescendant', activeItem.id);
    activeItem.scrollIntoView?.({ block: 'nearest' });
  } else {
    input?.removeAttribute('aria-activedescendant');
  }
};

const renderDropdown = (dropdown, items, onSelect, getLabel = (value) => value) => {
  if (!dropdown) {
    return;
  }

  dropdown.innerHTML = '';
  if (!items.length) {
    hideDropdown(dropdown);
    return;
  }

  items.forEach((value, index) => {
    const item = document.createElement('button');
    item.type = 'button';
    item.className = 'item';
    // An option of the field's listbox, reached with the arrow keys, not with Tab.
    item.id = `${dropdown.id}-option-${index}`;
    item.tabIndex = -1;
    item.setAttribute?.('role', 'option');
    item.setAttribute?.('aria-selected', 'false');
    item.textContent = getLabel(value);
    item.addEventListener('click', () => onSelect(index));
    dropdown.appendChild(item);
  });

  dropdown.hidden = false;
  dropdown.comboboxInput?.setAttribute('aria-expanded', 'true');
  dropdown.comboboxInput?.removeAttribute('aria-activedescendant');
};

const clearCitySelection = (keepInput = false) => {
  state.cityReqToken += 1;
  state.city = '';
  state.cityOptions = [];
  state.cityActive = -1;
  if (!keepInput) {
    cityInput.value = '';
  }
  hideDropdown(cityDropdown);
};

const clearStreetSelection = (keepInput = false) => {
  state.streetReqToken += 1;
  state.street = '';
  state.streetSelected = false;
  state.streetOptions = [];
  state.streetActive = -1;
  state.lines = [];
  state.selectedLineId = '';
  state.selectedLineLabel = '';
  if (!keepInput) {
    streetInput.value = '';
  }
  hideDropdown(streetDropdown);
};

const clearHouseSelection = (keepInput = false) => {
  resetHouseRetry();
  state.houseReqToken += 1;
  state.house = '';
  state.houseOptions = [];
  state.houseCatalog = [];
  state.houseCatalogSourceKey = '';
  state.houseCatalogLoaded = false;
  state.houseCatalogLoading = false;
  state.houseCatalogLoadingKey = '';
  state.houseActive = -1;
  state.lines = [];
  state.selectedLineId = '';
  state.selectedLineLabel = '';
  if (!keepInput) {
    houseInput.value = '';
  }
  hideDropdown(houseDropdown);
};

const clearGroupSelection = (keepInput = false) => {
  state.groupReqToken += 1;
  state.groupKey = '';
  state.lines = [];
  state.selectedLineId = '';
  state.selectedLineLabel = '';
  state.groupOptions = [];
  state.groupCatalog = [];
  state.groupCatalogSourceKey = '';
  state.groupCatalogLoaded = false;
  state.groupCatalogLoading = false;
  state.groupCatalogLoadingKey = '';
  state.groupActive = -1;
  if (!keepInput) {
    groupInput.value = '';
  }

  if (groupReviewLinesWrap) {
    groupReviewLinesWrap.hidden = true;
    groupReviewLinesWrap.innerHTML = '';
  }

  hideDropdown(groupDropdown);
};

const DefaultRegionId = 'kyiv';

const loadRegions = async () => {
  setStatus('Завантажую регіони...');
  const regions = await fetchJson(`${apiBase}/regions`);
  state.regions = Array.isArray(regions)
    ? regions.filter(region => !addressOnlySetup || region.capabilities?.addressSelection !== false)
    : [];

  regionSelect.innerHTML = '';
  state.regions.forEach((region) => {
    const option = document.createElement('option');
    option.value = region.id;
    option.textContent = region.name;
    regionSelect.appendChild(option);
  });

  setStatus('');
  if (state.regions.length > 0) {
    // Most subscribers are in Kyiv; the list itself stays alphabetical, so preselect it explicitly.
    const initial = state.regions.find((region) => region.id === DefaultRegionId) ?? state.regions[0];
    regionSelect.value = initial.id;
    applyRegionSelection(initial.id);
  }
};

const applyRegionSelection = (regionId) => {
  const region = state.regions.find((x) => x.id === regionId);
  if (!region) {
    return;
  }

  state.regionId = region.id;
  state.requiresCity = !!region.requiresCity;
  if (!supportsAddressSelection()) state.mode = 'group';
  modeSelect.value = state.mode;

  clearCitySelection();
  clearStreetSelection();
  clearHouseSelection();
  clearGroupSelection();
  resetAddressReviewFlow();
  setHint(streetHint, state.requiresCity);
  setHint(houseHint, true);
  setHint(groupHint, isGroupMode());
  applyModeVisibility();
  updateConfirmState();
  prefetchStreetCatalog();
};

const setMode = (modeValue) => {
  state.mode = !supportsAddressSelection() || (!addressOnlySetup && modeValue === 'group') ? 'group' : 'address';
  modeSelect.value = state.mode;
  resetAddressReviewFlow();
  applyModeVisibility();
  hideAllDropdowns();

  if (isGroupMode()) {
    clearStreetSelection();
    clearHouseSelection();
    setHint(groupHint, true);
  } else {
    clearGroupSelection();
    setHint(streetHint, state.requiresCity);
    setHint(houseHint, true);
  }

  updateConfirmState();
};

const selectCity = (index) => {
  const picked = state.cityOptions[index];
  if (!picked) {
    return;
  }

  state.city = picked;
  state.cityReqToken += 1;
  cityInput.value = picked;
  hideDropdown(cityDropdown);

  clearStreetSelection();
  clearHouseSelection();
  clearGroupSelection();
  setHint(streetHint, false);
  setHint(houseHint, true);
  updateConfirmState();
  if (isGroupMode()) {
    groupInput.focus();
    loadGroupsDebounced();
    return;
  }

  void loadStreetCatalog();
  streetInput.focus();
};

const buildHouseSourceKey = () => [
  normalizeValue(state.regionId),
  normalizeValue(state.requiresCity ? state.city : ''),
  normalizeValue(state.street)
].join('|').toUpperCase();

const buildGroupSourceKey = () => [
  normalizeValue(state.regionId),
  normalizeValue(state.requiresCity ? state.city : '')
].join('|').toUpperCase();

const applyHouseFilter = (query) => {
  if (!state.houseCatalogLoaded) {
    state.houseOptions = [];
    state.houseActive = -1;
    hideDropdown(houseDropdown);
    return;
  }

  const suggestions = suggestLocalValues(state.houseCatalog, query, 24);
  state.houseOptions = suggestions;
  state.houseActive = -1;
  renderDropdown(houseDropdown, suggestions, selectHouse);
};

const resetHouseRetry = () => {
  if (houseRetry.timer !== null) clearTimeout(houseRetry.timer);
  houseRetry.timer = null;
  houseRetry.notBefore = 0;
  houseRetry.attempts = 0;
  if (houseRetryBtn) {
    houseRetryBtn.hidden = true;
    houseRetryBtn.disabled = false;
  }
};

const scheduleHouseRetry = (error, sourceKey, token) => {
  const pending = error?.status === 503 && error?.code === 'collection_pending';
  if (error?.status === 401 || window.TelegramWebAppRequest.authenticationRequired) {
    resetHouseRetry();
    return;
  }

  if (houseRetryBtn) {
    houseRetryBtn.hidden = false;
    houseRetryBtn.disabled = false;
    houseRetryBtn.textContent = 'Повторити завантаження будинків';
  }
  // New streets are collected in the background. Keep the user's selection and
  // poll the saved catalogue only after Retry-After, never the supplier site.
  const seconds = Number(error.retryAfter);
  const retryAfter = Number.isFinite(seconds) && seconds > 0 ? seconds : 0;
  if (!pending && retryAfter === 0) return;
  const delay = Math.max(pending ? 30 : 1, retryAfter);
  houseRetry.notBefore = Date.now() + delay * 1000;
  if (houseRetryBtn) {
    houseRetryBtn.disabled = true;
    houseRetryBtn.textContent = pending ? 'Очікуємо на дані будинків…' : 'Завантаження тимчасово недоступне';
  }
  if (pending) {
    setStatus('Завантажуємо будинки цієї вулиці. Список оновиться автоматично — адресу повторно обирати не потрібно.');
  }
  if (houseRetry.timer !== null) clearTimeout(houseRetry.timer);
  houseRetry.timer = setTimeout(() => {
    houseRetry.timer = null;
    if (token !== state.houseReqToken || sourceKey !== buildHouseSourceKey()) return;
    houseRetry.notBefore = 0;
    if (window.TelegramWebAppRequest.authenticationRequired) {
      resetHouseRetry();
      return;
    }
    if (houseRetryBtn) {
      houseRetryBtn.disabled = false;
      houseRetryBtn.textContent = 'Повторити завантаження будинків';
    }
    if (!pending) return;
    if (houseRetry.attempts >= HousePendingRetryLimit || state.stage !== 'form'
        || state.mode !== 'address' || document.hidden) {
      setStatus('Будинки ще завантажуються. Натисніть «Повторити завантаження будинків», щоб перевірити ще раз.');
      return;
    }
    houseRetry.attempts++;
    void loadHouseCatalog();
  }, delay * 1000);
};

const loadHouseCatalog = async () => {
  if (!state.regionId || !(state.street || state.streetSelected)) {
    setHint(houseHint, true);
    state.houseOptions = [];
    state.houseActive = -1;
    hideDropdown(houseDropdown);
    return;
  }

  setHint(houseHint, false);

  const sourceKey = buildHouseSourceKey();
  if (state.houseCatalogLoaded && state.houseCatalogSourceKey === sourceKey) {
    applyHouseFilter(houseInput.value);
    return;
  }

  if (state.houseCatalogLoading && state.houseCatalogLoadingKey === sourceKey) {
    return;
  }
  if (houseRetry.notBefore > Date.now()) return;

  state.houseCatalogLoading = true;
  state.houseCatalogLoadingKey = sourceKey;
  if (houseRetryBtn) houseRetryBtn.disabled = true;

  const token = ++state.houseReqToken;
  try {
    const qs = toQuery({
      regionId: state.regionId,
      city: state.requiresCity ? state.city : '',
      street: state.street,
      prefetch: 'true'
    });
    const list = await fetchJson(`${apiBase}/houses?${qs}`);
    if (token !== state.houseReqToken || sourceKey !== buildHouseSourceKey()) {
      return;
    }

    state.houseCatalog = Array.isArray(list) ? list : [];
    state.houseCatalogSourceKey = sourceKey;
    state.houseCatalogLoaded = true;
    resetHouseRetry();
    setStatus('');
    applyHouseFilter(houseInput.value);
  } catch (error) {
    if (token !== state.houseReqToken) {
      return;
    }

    setStatus('Не вдалося завантажити будинки.', true);
    state.houseCatalog = [];
    state.houseCatalogSourceKey = '';
    state.houseCatalogLoaded = false;
    state.houseOptions = [];
    state.houseActive = -1;
    hideDropdown(houseDropdown);
    scheduleHouseRetry(error, sourceKey, token);
  } finally {
    if (state.houseCatalogLoadingKey === sourceKey) {
      state.houseCatalogLoading = false;
    }
  }
};

const selectStreet = async (index) => {
  const picked = state.streetOptions[index];
  if (typeof picked !== 'string' || picked === '' && (!state.requiresCity || !state.city)) {
    return;
  }

  state.street = picked;
  state.streetSelected = true;
  state.streetReqToken += 1;
  streetInput.value = picked || 'Без назви вулиці';
  hideDropdown(streetDropdown);

  clearHouseSelection();
  setHint(houseHint, false);
  updateConfirmState();
  houseInput.focus();
  await loadHouseCatalog();
};

const selectHouse = (index) => {
  const picked = state.houseOptions[index];
  if (!picked) {
    return;
  }

  if (state.house !== picked) {
    state.lines = [];
    state.selectedLineId = '';
    state.selectedLineLabel = '';
  }
  state.house = picked;
  houseInput.value = picked;
  hideDropdown(houseDropdown);
  updateConfirmState();
};

const selectGroup = (index) => {
  const picked = state.groupOptions[index];
  if (!picked) {
    return;
  }

  const normalized = normalizeManualGroupKey(picked);
  state.groupKey = normalized || picked;
  groupInput.value = formatGroupUiValue(state.groupKey);
  hideDropdown(groupDropdown);
  updateConfirmState();
  if (state.stage === 'confirmGroup' && isAddressMode()) {
    renderGroupReview();
  }
};

const applyGroupFilter = (query) => {
  if (!state.groupCatalogLoaded) {
    state.groupOptions = [];
    state.groupActive = -1;
    hideDropdown(groupDropdown);
    return;
  }

  const suggestions = suggestGroups(state.groupCatalog, query, 30);
  state.groupOptions = suggestions;
  state.groupActive = -1;
  renderDropdown(groupDropdown, suggestions, selectGroup, formatGroupDropdownLabel);
};

const loadGroups = async () => {
  if (!state.regionId || !isGroupInputActive()) {
    state.groupOptions = [];
    state.groupActive = -1;
    hideDropdown(groupDropdown);
    return;
  }

  if (state.requiresCity && !state.city) {
    state.groupOptions = [];
    state.groupActive = -1;
    hideDropdown(groupDropdown);
    setHint(groupHint, true);
    return;
  }

  setHint(groupHint, false);

  const query = normalizeValue(groupInput.value);
  const sourceKey = buildGroupSourceKey();
  if (state.groupCatalogLoaded && state.groupCatalogSourceKey === sourceKey) {
    applyGroupFilter(query);
    return;
  }

  if (state.groupCatalogLoading && state.groupCatalogLoadingKey === sourceKey) {
    return;
  }

  state.groupCatalogLoading = true;
  state.groupCatalogLoadingKey = sourceKey;

  const token = ++state.groupReqToken;
  try {
    const qs = toQuery({
      regionId: state.regionId,
      city: state.requiresCity ? state.city : ''
    });
    const list = await fetchJson(`${apiBase}/groups?${qs}`);
    if (token !== state.groupReqToken || sourceKey !== buildGroupSourceKey()) {
      return;
    }

    state.groupCatalog = Array.isArray(list) ? list : [];
    state.groupCatalogSourceKey = sourceKey;
    state.groupCatalogLoaded = true;
    applyGroupFilter(query);
  } catch (error) {
    if (token !== state.groupReqToken) {
      return;
    }

    setStatus('Не вдалося завантажити групи відключень.', true);
    state.groupCatalog = [];
    state.groupCatalogSourceKey = '';
    state.groupCatalogLoaded = false;
    state.groupOptions = [];
    state.groupActive = -1;
    hideDropdown(groupDropdown);
  } finally {
    if (state.groupCatalogLoadingKey === sourceKey) {
      state.groupCatalogLoading = false;
    }
  }
};

const buildStreetSourceKey = () => [
  normalizeValue(state.regionId),
  normalizeValue(state.requiresCity ? state.city : '')
].join('|').toUpperCase();

const suggestCatalogStreets = (query) => {
  const suggestions = suggestLocalValues(state.streetCatalog, query, 20);
  const normalizedQuery = normalizeSearchText(query);
  // The unnamed street is a real key for some villages; the server lists it first in the same way.
  if (state.streetCatalog.includes('')
      && (!normalizedQuery || normalizeSearchText('Без назви вулиці').includes(normalizedQuery))) {
    return ['', ...suggestions].slice(0, 20);
  }

  return suggestions;
};

// The whole street list is fetched in the background as soon as the settlement is known, so the
// street field answers without waiting. Typing still falls back to the server's fuzzy search.
const loadStreetCatalog = () => {
  const sourceKey = buildStreetSourceKey();
  if (!state.regionId || (state.requiresCity && !state.city)
      || (state.streetCatalogLoaded && state.streetCatalogSourceKey === sourceKey)) {
    return Promise.resolve();
  }

  if (state.streetCatalogLoading && state.streetCatalogLoadingKey === sourceKey) {
    return state.streetCatalogLoading;
  }

  const qs = toQuery({
    regionId: state.regionId,
    city: state.requiresCity ? state.city : '',
    prefetch: 'true'
  });
  const loading = fetchJson(`${apiBase}/streets?${qs}`, RequestRetryCount, { background: true })
    .then((list) => {
      if (sourceKey !== buildStreetSourceKey()) {
        return;
      }

      state.streetCatalog = Array.isArray(list) ? list : [];
      state.streetCatalogSourceKey = sourceKey;
      state.streetCatalogLoaded = true;
    })
    .catch(() => {
      // The street field then searches on the server, which reports its own errors.
    })
    .finally(() => {
      if (state.streetCatalogLoading === loading) {
        state.streetCatalogLoading = null;
        state.streetCatalogLoadingKey = '';
      }
    });
  state.streetCatalogLoading = loading;
  state.streetCatalogLoadingKey = sourceKey;
  return loading;
};

const prefetchStreetCatalog = () => {
  if (isAddressMode()) {
    void loadStreetCatalog();
  }
};

const loadCities = async () => {
  const token = ++state.cityReqToken;
  const regionId = state.regionId;
  if (!state.requiresCity || !state.regionId) {
    return;
  }

  const query = normalizeValue(cityInput.value);
  if (query.length < 2) {
    state.cityOptions = [];
    state.cityActive = -1;
    hideDropdown(cityDropdown);
    return;
  }

  try {
    const qs = toQuery({
      regionId: state.regionId,
      q: query
    });
    const list = await fetchJson(`${apiBase}/cities?${qs}`);
    if (token !== state.cityReqToken || regionId !== state.regionId || query !== normalizeValue(cityInput.value)) {
      return;
    }

    state.cityOptions = Array.isArray(list) ? list.slice(0, 18) : [];
    state.cityActive = -1;
    renderDropdown(cityDropdown, state.cityOptions, selectCity);
  } catch (error) {
    if (token !== state.cityReqToken || regionId !== state.regionId || query !== normalizeValue(cityInput.value)) return;
    setStatus('Не вдалося завантажити міста.', true);
    state.cityOptions = [];
    hideDropdown(cityDropdown);
  }
};

const loadStreets = async () => {
  const token = ++state.streetReqToken;
  const regionId = state.regionId;
  const city = state.requiresCity ? state.city : '';
  if (!state.regionId) {
    return;
  }

  if (state.requiresCity && !state.city) {
    setHint(streetHint, true);
    state.streetOptions = [];
    state.streetActive = -1;
    hideDropdown(streetDropdown);
    return;
  }

  setHint(streetHint, false);

  const query = normalizeValue(streetInput.value);
  if (query.length > 0 && query.length < 2) {
    state.streetOptions = [];
    state.streetActive = -1;
    hideDropdown(streetDropdown);
    return;
  }

  if (state.streetCatalogLoading || state.streetCatalogLoaded) {
    const sourceKey = buildStreetSourceKey();
    if (state.streetCatalogLoading && state.streetCatalogLoadingKey === sourceKey) {
      beginLoadingRequest();
      try {
        await state.streetCatalogLoading;
      } finally {
        endLoadingRequest();
      }

      if (token !== state.streetReqToken || sourceKey !== buildStreetSourceKey()
          || query !== normalizeValue(streetInput.value)) {
        return;
      }
    }

    if (state.streetCatalogLoaded && state.streetCatalogSourceKey === sourceKey) {
      const suggestions = suggestCatalogStreets(query);
      // Only a longer query without a local match is worth the server's typo-tolerant search.
      if (suggestions.length > 0 || query.length < 3) {
        state.streetOptions = suggestions;
        state.streetActive = -1;
        renderDropdown(streetDropdown, state.streetOptions, selectStreet, value => value || 'Без назви вулиці');
        return;
      }
    }
  }

  try {
    const qs = toQuery({
      regionId: state.regionId,
      city: state.requiresCity ? state.city : '',
      q: query
    });
    const list = await fetchJson(`${apiBase}/streets?${qs}`);
    if (token !== state.streetReqToken || regionId !== state.regionId
        || city !== (state.requiresCity ? state.city : '') || query !== normalizeValue(streetInput.value)) {
      return;
    }

    state.streetOptions = Array.isArray(list) ? list.slice(0, 20) : [];
    state.streetActive = -1;
    renderDropdown(streetDropdown, state.streetOptions, selectStreet, value => value || 'Без назви вулиці');
  } catch (error) {
    if (token !== state.streetReqToken || regionId !== state.regionId
        || city !== (state.requiresCity ? state.city : '') || query !== normalizeValue(streetInput.value)) return;
    setStatus('Не вдалося завантажити вулиці.', true);
    state.streetOptions = [];
    hideDropdown(streetDropdown);
  }
};

const loadCitiesDebounced = debounce(loadCities, InputRequestDebounceMs);
const loadStreetsDebounced = debounce(loadStreets, InputRequestDebounceMs);
const filterStreetsDebounced = debounce(loadStreets, LocalFilterDebounceMs);
const refreshStreetSuggestions = () => {
  const catalogReady = state.streetCatalogLoaded && state.streetCatalogSourceKey === buildStreetSourceKey();
  (catalogReady ? filterStreetsDebounced : loadStreetsDebounced)();
};
const loadGroupsDebounced = debounce(loadGroups, InputRequestDebounceMs);
const applyGroupFilterDebounced = debounce(
  () => applyGroupFilter(groupInput.value),
  LocalFilterDebounceMs);
const applyHouseFilterDebounced = debounce(
  () => applyHouseFilter(houseInput.value),
  LocalFilterDebounceMs);

const handleArrowNavigation = (event, options, activeIndex, setActive, dropdown, onSelect) => {
  if (!dropdown || dropdown.hidden || options.length === 0) {
    return false;
  }

  if (event.key === 'ArrowDown') {
    event.preventDefault();
    const next = Math.min(activeIndex + 1, options.length - 1);
    setActive(next);
    highlightActiveItem(dropdown, next);
    return true;
  }

  if (event.key === 'ArrowUp') {
    event.preventDefault();
    const next = Math.max(activeIndex - 1, 0);
    setActive(next);
    highlightActiveItem(dropdown, next);
    return true;
  }

  // An Enter that confirms an IME or predictive-keyboard composition belongs to the keyboard, not the list
  // (keyCode 229 covers Safari, which reports the composition as finished before this keydown).
  if (event.key === 'Enter' && (event.isComposing || event.keyCode === 229)) {
    return false;
  }

  if (event.key === 'Enter' && activeIndex >= 0) {
    event.preventDefault();
    onSelect(activeIndex);
    return true;
  }

  if (event.key === 'Escape') {
    event.preventDefault();
    hideDropdown(dropdown);
    return true;
  }

  return false;
};

const isAddressFormReady = () => (
  !!state.regionId
  && !!(state.street || state.streetSelected)
  && !!state.house
  && (!state.requiresCity || !!state.city)
);

const tryReadErrorMessage = (error) => {
  const message = normalizeValue(error?.message || error?.toString?.() || '');
  if (!message) {
    return 'невідома помилка';
  }

  return message;
};

const sendPayloadToTelegram = async (payload) => {
  if (state.submitting) return;
  if (window.TelegramWebAppRequest.authenticationRequired) {
    setStatus(window.TelegramWebAppRequest.authorizationMessage, true);
    return;
  }

  let context;
  try {
    context = window.TelegramWebAppRequest.submissionContext?.();
  } catch {
    setStatus(window.TelegramWebAppRequest.authorizationMessage, true);
    return;
  }
  const submittedPayload = state.submissionPayload || { ...payload, ...context };
  const serialized = JSON.stringify(submittedPayload);

  if (tg) {
    if (window.TelegramWebAppRequest.usesServerSubmission) {
      state.submitting = true;
      state.submissionLocked = true;
      state.submissionPayload = submittedPayload;
      document.querySelectorAll('input, select, button').forEach(element => { element.disabled = true; });
      updateConfirmState();
      setStatus('Зберігаю вибір...');
      let canRetry = true;
      try {
        const result = await window.TelegramWebAppRequest.submit(apiBase, submittedPayload, {
          onPending: () => setStatus('Бот обробляє вибір. Зачекайте...')
        });
        if (result.status === 'completed') {
          canRetry = false;
          setStatus(result.message || 'Вибір збережено. Повертаю вас у Telegram...');
          tg.disableClosingConfirmation?.();
          setTimeout(() => tg.close(), 400);
        } else if (result.status === 'rejected') {
          canRetry = false;
          setStatus((result.message || 'Не вдалося зберегти вибір.') + ' Відкрийте форму з меню бота ще раз.', true);
        } else {
          setStatus('Запит прийнято, бот ще обробляє його. Можна повернутися в чат — результат з’явиться там, або перевірити тут.');
        }
      } catch (error) {
        canRetry = !window.TelegramWebAppRequest.authenticationRequired
          && !(error?.status >= 400 && error.status < 500 && ![408, 429].includes(error.status));
        setStatus(error?.status === 401 ? error.message
          : canRetry ? 'Не вдалося перевірити збереження. Натисніть «Перевірити збереження» — повторної підписки не буде.'
            : (error.message || 'Не вдалося зберегти вибір.') + ' Відкрийте форму з меню бота ще раз.', true);
      } finally {
        state.submitting = false;
        if (canRetry) {
          const retryButton = typeof onboardingEnabled !== 'undefined' && onboardingEnabled
            ? setupSaveBtn : state.mode === 'group' ? confirmBtn : groupReviewConfirmBtn;
          retryButton.textContent = 'Перевірити збереження';
          retryButton.disabled = false;
        }
        if (typeof syncTelegramControls === 'function') syncTelegramControls();
      }
      return;
    }
    try {
      state.submitting = true;
      updateConfirmState();
      tg.sendData(serialized);
      setStatus('Адресу передано в бот. Повертаю вас у Telegram...');
      tg.disableClosingConfirmation?.();
      setTimeout(() => tg.close(), 400);
      return;
    } catch (error) {
      state.submitting = false;
      updateConfirmState();
      setStatus('Не вдалося передати адресу в Telegram.', true);
      return;
    }
  }

  setStatus('Відкрийте цю форму через кнопку в Telegram.', true);
};

const submitGroupModeSelection = async () => {
  if (addressOnlySetup) {
    setStatus('Під час зміни адреси оберіть повну адресу.', true);
    return;
  }

  const normalizedGroupKey = normalizeManualGroupKey(groupInput.value || state.groupKey);
  if (!state.regionId || !normalizedGroupKey || (state.requiresCity && !state.city)) {
    setStatus(
      state.requiresCity && !state.city
        ? 'Спочатку оберіть населений пункт зі списку, потім групу.'
        : 'Оберіть групу або введіть у форматі 3.2.',
      true);
    return;
  }

  state.groupKey = normalizedGroupKey;
  groupInput.value = formatGroupUiValue(normalizedGroupKey);
  const payload = {
    type: 'groupSelection',
    version: 2,
    regionId: state.regionId,
    city: state.requiresCity ? state.city : '',
    groupKey: normalizedGroupKey,
    ts: Date.now()
  };
  if (typeof onboardingEnabled !== 'undefined' && onboardingEnabled) {
    beginSetupPreferences(payload);
    return;
  }
  await sendPayloadToTelegram(payload);
};

const openAddressConfirmationStep = () => {
  if (!isAddressFormReady()) {
    setStatus('Заповніть адресу повністю: оберіть місто/вулицю/будинок зі списків.', true);
    return;
  }

  hideAllDropdowns();
  state.stage = 'confirmAddress';
  state.addressGroupMode = 'auto';
  state.autoGroupResolved = false;
  state.autoGroupKey = '';
  state.autoGroupLabel = '';
  state.autoGroupError = '';
  if (addressReviewNextBtn) {
    addressReviewNextBtn.disabled = false;
  }
  applyModeVisibility();
  updateConfirmState();
  setStatus('');
};

const resolveAddressGroupForCurrentAddress = async () => {
  try {
    const qs = toQuery({
      regionId: state.regionId,
      city: state.requiresCity ? state.city : '',
      street: state.street,
      house: state.house
    });
    const result = await fetchJson(`${apiBase}/address-group?${qs}`);
    const rawLines = Array.isArray(result?.lines) ? result.lines : [];
    const lines = rawLines.map((l, index) => {
      const gKey = normalizeManualGroupKey(l?.groupKey || '');
      return {
        id: String(l?.id || (index + 1)),
        label: normalizeValue(l?.label) || `Лінія ${index + 1}`,
        groupKey: gKey,
        groupLabel: normalizeValue(l?.groupLabel) || (gKey ? formatGroupDropdownLabel(gKey) : '')
      };
    }).filter((l) => !!l.groupKey);

    const normalizedGroupKey = normalizeManualGroupKey(result?.groupKey || '') || (lines.length > 0 ? lines[0].groupKey : '');
    const groupLabel = normalizeValue(result?.groupLabel) || (lines.length > 0 ? lines[0].groupLabel : '') || (normalizedGroupKey ? formatGroupDropdownLabel(normalizedGroupKey) : '');

    if (normalizedGroupKey || lines.length > 0) {
      return {
        resolved: true,
        key: normalizedGroupKey,
        label: groupLabel,
        lines,
        error: ''
      };
    }

    return { resolved: false, key: '', label: '', lines: [], error: normalizeValue(result?.error || 'Не вдалося визначити групу по адресі.') };
  } catch (error) {
    return { resolved: false, key: '', label: '', lines: [], error: tryReadErrorMessage(error) };
  }
};

const openGroupConfirmationStep = async () => {
  if (!isAddressFormReady()) {
    setStatus('Адреса змінилась. Перевірте поля ще раз.', true);
    state.stage = 'form';
    applyModeVisibility();
    updateConfirmState();
    return;
  }

  const requestToken = ++state.addressReviewToken;
  const addressKey = JSON.stringify([state.regionId, state.requiresCity ? state.city : '', state.street, state.house]);
  if (addressReviewNextBtn) {
    addressReviewNextBtn.disabled = true;
  }
  if (typeof syncTelegramControls === 'function') syncTelegramControls();

  hideAllDropdowns();
  setStatus('Визначаю групу для адреси...');
  const result = await resolveAddressGroupForCurrentAddress();

  if (window.TelegramWebAppRequest.authenticationRequired) {
    return;
  }

  if (requestToken !== state.addressReviewToken || state.stage !== 'confirmAddress'
      || addressKey !== JSON.stringify([state.regionId, state.requiresCity ? state.city : '', state.street, state.house])) {
    return;
  }

  state.autoGroupResolved = result.resolved;
  state.autoGroupKey = result.key;
  state.autoGroupLabel = result.label;
  state.autoGroupError = result.error;
  state.lines = result.lines || [];

  if (state.lines.length > 0) {
    const selectedLine = state.lines.find((line) => line.id === state.selectedLineId) || state.lines[0];
    state.selectedLineId = selectedLine.id;
    state.selectedLineLabel = selectedLine.label;
    state.autoGroupKey = selectedLine.groupKey;
    state.autoGroupLabel = selectedLine.groupLabel;
    state.groupKey = selectedLine.groupKey;
  } else {
    state.selectedLineId = '';
    state.selectedLineLabel = '';
  }

  state.stage = 'confirmGroup';
  if (state.autoGroupResolved) {
    state.addressGroupMode = 'auto';
    setStatus('');
  } else {
    state.addressGroupMode = 'manual';
    clearGroupSelection();
    setStatus('Автовизначення не спрацювало. Оберіть групу вручну.');
    await loadGroups();
  }

  applyModeVisibility();
  updateConfirmState();
  if (addressReviewNextBtn) {
    addressReviewNextBtn.disabled = false;
  }
  if (typeof syncTelegramControls === 'function') syncTelegramControls();
};

const enableAddressManualGroupMode = async () => {
  state.addressGroupMode = 'manual';
  if (groupReviewLinesWrap) {
    groupReviewLinesWrap.hidden = true;
  }
  if (!state.groupCatalogLoaded || state.groupCatalogSourceKey !== buildGroupSourceKey()) {
    await loadGroups();
  } else {
    applyGroupFilter(groupInput.value);
  }

  applyModeVisibility();
  updateConfirmState();
};

const enableAddressAutoGroupMode = () => {
  if (!state.autoGroupResolved) {
    return;
  }

  state.addressGroupMode = 'auto';
  if (state.lines && state.lines.length > 0) {
    const currentLine = state.lines.find((l) => l.id === state.selectedLineId) || state.lines[0];
    state.selectedLineId = currentLine.id;
    state.selectedLineLabel = currentLine.label;
    state.autoGroupKey = currentLine.groupKey;
    state.autoGroupLabel = currentLine.groupLabel;
    state.groupKey = currentLine.groupKey;
  }
  hideDropdown(groupDropdown);
  applyModeVisibility();
  updateConfirmState();
};

const submitAddressAfterGroupConfirmation = async () => {
  if (!isAddressFormReady()) {
    setStatus('Адреса змінилась. Поверніться та перевірте адресу ще раз.', true);
    return;
  }

  let selectedGroupMode = state.addressGroupMode === 'manual' ? 'manual' : 'auto';
  let selectedGroupKey = '';

  if (selectedGroupMode === 'manual') {
    const normalizedGroupKey = normalizeManualGroupKey(groupInput.value || state.groupKey);
    if (!normalizedGroupKey) {
      setStatus('Оберіть групу зі списку або введіть у форматі 3.2.', true);
      return;
    }

    state.groupKey = normalizedGroupKey;
    groupInput.value = formatGroupUiValue(normalizedGroupKey);
    selectedGroupKey = normalizedGroupKey;
  } else {
    if (!state.autoGroupResolved || !state.autoGroupKey) {
      setStatus('Автовизначення недоступне. Перейдіть на ручний вибір групи.', true);
      return;
    }

    selectedGroupMode = 'auto';
    selectedGroupKey = state.autoGroupKey;
  }

  const payload = {
    type: 'addressSelection',
    version: 2,
    regionId: state.regionId,
    city: state.requiresCity ? state.city : '',
    street: state.street,
    house: state.house,
    groupKey: selectedGroupKey,
    groupSelectionMode: selectedGroupMode,
    addressConfirmed: true,
    groupConfirmed: true,
    ts: Date.now()
  };

  if (state.selectedLineId) {
    payload.lineId = state.selectedLineId;
  }
  if (state.selectedLineLabel) {
    payload.lineLabel = state.selectedLineLabel;
  }

  if (typeof onboardingEnabled !== 'undefined' && onboardingEnabled) {
    beginSetupPreferences(payload);
    return;
  }
  await sendPayloadToTelegram(payload);
};

const handleConfirmButtonClick = async () => {
  if (isGroupMode()) {
    await submitGroupModeSelection();
    return;
  }

  openAddressConfirmationStep();
};

window.addEventListener('telegram-webapp-auth-required', (event) => {
  document.querySelectorAll('input, select, button').forEach((element) => { element.disabled = true; });
  setStatus(event.detail.message, true);
  syncTelegramControls();
});

if (!canRun) {
  const missing = [];
  if (!regionSelect) missing.push('regionSelect');
  if (!modeSelect) missing.push('modeSelect');
  if (!cityField) missing.push('cityField');
  if (!cityInput) missing.push('cityInput/cityQuery');
  if (!cityDropdown) missing.push('cityDropdown');
  if (!streetInput) missing.push('streetInput/streetQuery');
  if (!streetDropdown) missing.push('streetDropdown');
  if (!houseInput) missing.push('houseInput/houseQuery');
  if (!houseDropdown) missing.push('houseDropdown');
  if (!groupInput) missing.push('groupInput/groupQuery');
  if (!groupDropdown) missing.push('groupDropdown');
  if (!confirmBtn) missing.push('confirmBtn');
  if (!addressReviewField) missing.push('addressReviewField');
  if (!addressReviewText) missing.push('addressReviewText');
  if (!addressReviewBackBtn) missing.push('addressReviewBackBtn');
  if (!addressReviewNextBtn) missing.push('addressReviewNextBtn');
  if (!groupReviewField) missing.push('groupReviewField');
  if (!groupReviewAddressText) missing.push('groupReviewAddressText');
  if (!groupReviewDetectedText) missing.push('groupReviewDetectedText');
  if (!groupReviewBackBtn) missing.push('groupReviewBackBtn');
  if (!groupUseManualBtn) missing.push('groupUseManualBtn');
  if (!groupUseAutoBtn) missing.push('groupUseAutoBtn');
  if (!groupReviewConfirmBtn) missing.push('groupReviewConfirmBtn');
  if (!statusText) missing.push('statusText');

  if (statusText) {
    statusText.textContent = 'Форма оновлюється. Оновіть сторінку ще раз.';
    statusText.classList.add('error');
  }

  console.error('Address WebApp init blocked. Missing elements:', missing.join(', '));
} else {
  firstExisting('destinationBackBtn')?.addEventListener('click', goBackInSetup);
  firstExisting('destinationNextBtn')?.addEventListener('click', () => showSetupStage('notifications'));
  firstExisting('notificationsBackBtn')?.addEventListener('click', goBackInSetup);
  firstExisting('notificationsNextBtn')?.addEventListener('click', () => showSetupStage('summary'));
  firstExisting('summaryBackBtn')?.addEventListener('click', goBackInSetup);
  setupSaveBtn?.addEventListener('click', saveSetupWizard);
  document.addEventListener('input', enableUnsavedConfirmation);
  document.addEventListener('change', enableUnsavedConfirmation);
  try {
    if (tg && (!tg.isVersionAtLeast || tg.isVersionAtLeast('6.1'))) tg.BackButton?.onClick(goBackInSetup);
    tg?.MainButton?.onClick(() => {
      const button = setupPrimaryButton();
      if (button && !button.disabled) button.click();
    });
  } catch { /* In-page controls work on clients without native buttons. */ }
  modeSelect.addEventListener('change', (event) => {
    setStatus('');
    setMode(event.target.value);
    prefetchStreetCatalog();
  });

  regionSelect.addEventListener('change', (event) => {
    setStatus('');
    hideAllDropdowns();
    applyRegionSelection(event.target.value);
  });

  cityInput.addEventListener('focus', () => {
    if (normalizeValue(cityInput.value).length >= 2) {
      loadCitiesDebounced();
    }
  });

  cityInput.addEventListener('input', () => {
    setStatus('');
    state.cityReqToken += 1;
    state.city = '';
    clearStreetSelection();
    clearHouseSelection();
    clearGroupSelection();
    setHint(streetHint, state.requiresCity);
    setHint(houseHint, true);
    updateConfirmState();
    loadCitiesDebounced();
  });

  cityInput.addEventListener('keydown', (event) => {
    handleArrowNavigation(
      event,
      state.cityOptions,
      state.cityActive,
      (value) => { state.cityActive = value; },
      cityDropdown,
      selectCity);
  });

  streetInput.addEventListener('focus', () => {
    if (state.requiresCity && !state.city) {
      setHint(streetHint, true);
      return;
    }

    if (normalizeValue(streetInput.value).length !== 1) {
      refreshStreetSuggestions();
    }
  });

  streetInput.addEventListener('input', () => {
    setStatus('');
    state.streetReqToken += 1;
    state.street = '';
    state.streetSelected = false;
    clearHouseSelection();
    setHint(houseHint, true);
    updateConfirmState();
    refreshStreetSuggestions();
  });

  streetInput.addEventListener('keydown', (event) => {
    handleArrowNavigation(
      event,
      state.streetOptions,
      state.streetActive,
      (value) => { state.streetActive = value; },
      streetDropdown,
      selectStreet);
  });

  houseInput.addEventListener('focus', () => {
    if (!(state.street || state.streetSelected)) {
      setHint(houseHint, true);
      return;
    }

    if (state.houseCatalogLoaded) {
      applyHouseFilter(houseInput.value);
      return;
    }

    loadHouseCatalog();
  });

  houseInput.addEventListener('input', () => {
    setStatus('');
    state.house = '';
    updateConfirmState();
    applyHouseFilterDebounced();
  });

  houseRetryBtn?.addEventListener('click', () => {
    if (houseRetry.notBefore > Date.now()) return;
    houseRetry.attempts = 0;
    void loadHouseCatalog();
  });

  houseInput.addEventListener('keydown', (event) => {
    handleArrowNavigation(
      event,
      state.houseOptions,
      state.houseActive,
      (value) => { state.houseActive = value; },
      houseDropdown,
      selectHouse);
  });

  groupInput.addEventListener('focus', () => {
    if (!isGroupInputActive()) {
      return;
    }

    if (state.requiresCity && !state.city) {
      setStatus('Спочатку оберіть населений пункт зі списку.', true);
      return;
    }

    if (state.groupCatalogLoaded && state.groupCatalogSourceKey === buildGroupSourceKey()) {
      applyGroupFilter(groupInput.value);
      return;
    }

    loadGroupsDebounced();
  });

  groupInput.addEventListener('input', () => {
    setStatus('');
    if (!isGroupInputActive()) {
      return;
    }

    if (state.requiresCity && !state.city) {
      setStatus('Спочатку оберіть населений пункт зі списку.', true);
      state.groupKey = '';
      updateConfirmState();
      return;
    }

    state.groupKey = normalizeManualGroupKey(groupInput.value);
    updateConfirmState();
    if (state.stage === 'confirmGroup' && isAddressMode()) {
      renderGroupReview();
    }

    if (state.groupCatalogLoaded && state.groupCatalogSourceKey === buildGroupSourceKey()) {
      applyGroupFilterDebounced();
      return;
    }

    loadGroupsDebounced();
  });

  groupInput.addEventListener('keydown', (event) => {
    if (!isGroupInputActive()) {
      return;
    }

    handleArrowNavigation(
      event,
      state.groupOptions,
      state.groupActive,
      (value) => { state.groupActive = value; },
      groupDropdown,
      selectGroup);
  });

  document.addEventListener('click', (event) => {
    if (!event.target.closest('#cityWrap')) {
      hideDropdown(cityDropdown);
    }

    if (!event.target.closest('#streetWrap')) {
      hideDropdown(streetDropdown);
    }

    if (!event.target.closest('#houseWrap')) {
      hideDropdown(houseDropdown);
    }

    if (!event.target.closest('#groupWrap')) {
      hideDropdown(groupDropdown);
    }
  });

  confirmBtn.addEventListener('click', handleConfirmButtonClick);
  addressReviewBackBtn.addEventListener('click', () => {
    state.addressReviewToken += 1;
    state.stage = 'form';
    hideAllDropdowns();
    applyModeVisibility();
    updateConfirmState();
    setStatus('');
  });
  addressReviewNextBtn.addEventListener('click', async () => {
    await openGroupConfirmationStep();
  });
  groupReviewBackBtn.addEventListener('click', () => {
    state.stage = 'confirmAddress';
    hideAllDropdowns();
    applyModeVisibility();
    updateConfirmState();
    setStatus('');
  });
  groupUseManualBtn.addEventListener('click', async () => {
    await enableAddressManualGroupMode();
    setStatus('Оберіть групу зі списку або введіть у форматі 3.2.');
    groupInput.focus();
  });
  groupUseAutoBtn.addEventListener('click', () => {
    enableAddressAutoGroupMode();
    setStatus('');
  });
  groupReviewConfirmBtn.addEventListener('click', async () => {
    await submitAddressAfterGroupConfirmation();
  });

  (async () => {
    try {
      try {
        const prefixResp = await window.TelegramWebAppRequest.fetch('/api-prefix');
        if (prefixResp.ok) {
          const prefixData = await prefixResp.json();
          if (prefixData.apiPrefix) {
            apiBase = '/' + prefixData.apiPrefix.replace(/^\/+|\/+$/g, '');
          }
        }
      } catch (error) {
        if (error?.status === 401) {
          throw error;
        }
        // keep default apiBase
      }

      resetAddressReviewFlow();
      applyModeVisibility();
      await loadRegions();
      setMode(modeSelect.value);
    } catch (error) {
      setStatus(`Не вдалося ініціалізувати форму: ${error?.message ?? 'невідома помилка'}`, true);
      console.error('Address WebApp init error', error);
    }
  })();
}
