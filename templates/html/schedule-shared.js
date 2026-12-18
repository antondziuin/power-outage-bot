/* Shared JS logic for schedule templates (full, emergency, week, groups, day)
 * Exposes global: window.Schedule.scheduleInit(options)
 * Options: { mode: 'full' | 'emergency' | 'week' | 'groups' | 'summary' | 'day' | 'auto', highlightCurrentTime?: boolean }
 * Behavior keeps parity with previous inline scripts in all templates.
 */
(function () {
  'use strict';

  function initThemeFromQuery() {
    try {
      const qs = new URLSearchParams(location.search);
      if (qs.get('theme') === 'dark') document.body.classList.add('theme-dark');
    } catch (_) { }
  }

  function pickGpvKey(data) {
    function hasGpvInFact(key) {
      const days = Object.values(data?.fact?.data || {});
      for (const dayObj of days) {
        if (dayObj && typeof dayObj === 'object' && dayObj[key]) return true;
      }
      return false;
    }

    try {
      const qs = new URLSearchParams(location.search);
      const fromUrl = qs.get('gpv');
      if (fromUrl && ((data?.preset?.data && data.preset.data[fromUrl]) || hasGpvInFact(fromUrl))) return fromUrl;
    } catch (e) { }
    if (window.__GPV_KEY__ && ((data?.preset?.data && data.preset.data[window.__GPV_KEY__]) || hasGpvInFact(window.__GPV_KEY__))) return window.__GPV_KEY__;
    const keys = Object.keys(data?.preset?.data || {});
    const factKeys = Object.keys((data?.fact?.data && data?.fact?.today != null && data.fact.data[String(data.fact.today)]) || {});
    const merged = [...new Set([...factKeys, ...keys])];
    const firstGpv = merged.find(k => /^GPV(?:\d+\.\d+|[1-9]|1[0-2])$/.test(k));
    return firstGpv || 'GPV1.2';
  }

  // Map cell state to icon file path
  function stateIconSrc(state) {
    switch (state) {
      case 'no': return 'icons/no.svg';
      case 'maybe': return 'icons/maybe.svg';
      case 'mfirst': return 'icons/mfirst.svg';
      case 'msecond': return 'icons/msecond.svg';
      case 'first': return 'icons/nfirst.svg';
      case 'second': return 'icons/nsecond.svg';
      default: return null;
    }
  }

  // For the Today table we keep the same icon mapping as other views.
  function stateIconSrcToday(state) {
    return stateIconSrc(state);
  }

  // ===== Helpers for mapping update timestamps to time slot columns =====
  function parseTimeLabelStartMinutes(label) {
    if (!label) return NaN;
    const s = String(label).trim();
    let m = s.match(/^([0-9]{1,2}):([0-9]{2})$/);
    if (m) {
      const hh = Math.min(24, Math.max(0, Number(m[1])));
      const mm = Math.min(59, Math.max(0, Number(m[2])));
      return (hh * 60) + mm;
    }
    m = s.match(/^([0-9]{1,2})\s*-\s*([0-9]{1,2})$/);
    if (m) {
      const hh = Math.min(24, Math.max(0, Number(m[1])));
      return hh * 60;
    }
    m = s.match(/^([0-9]{1,2})$/);
    if (m) {
      const hh = Math.min(24, Math.max(0, Number(m[1])));
      return hh * 60;
    }
    return NaN;
  }

  function buildStartsMinutesFromPreset(preset) {
    const tzKeys = Object.keys(preset?.time_zone || {}).map(Number).sort((a, b) => a - b);
    const labels = tzKeys.map(k => preset.time_zone[String(k)]?.[0] || '');
    const starts = labels.map(parseTimeLabelStartMinutes);
    return { tzKeys, starts };
  }

  function parseUpdateToMinutes(str) {
    if (!str || typeof str !== 'string') return NaN;
    // Expected like "DD.MM.YYYY HH:mm" or "DD.MM HH:mm" (rare). We only need time of day.
    const m = str.match(/(\d{1,2})\.(\d{1,2})(?:\.(\d{2,4}))?\s+(\d{1,2}):(\d{2})/);
    if (!m) return NaN;
    const hh = Math.min(24, Math.max(0, Number(m[4])));
    const mi = Math.min(59, Math.max(0, Number(m[5])));
    return hh * 60 + mi;
  }

  // Parse "DD.MM[.YYYY] HH:mm" and return comparable tuple { y, m, d, hh, mi }
  function parseUpdateToParts(str) {
    if (!str || typeof str !== 'string') return null;
    const m = str.trim().match(/^(\d{1,2})\.(\d{1,2})(?:\.(\d{2,4}))?\s+(\d{1,2}):(\d{2})$/);
    if (!m) return null;
    const dd = Math.min(31, Math.max(1, Number(m[1])));
    const mm = Math.min(12, Math.max(1, Number(m[2])));
    let yyyy = m[3] ? Number(m[3]) : NaN;
    if (!Number.isFinite(yyyy)) {
      try {
        // Current year in Europe/Kyiv
        const now = new Date();
        const parts = new Intl.DateTimeFormat('en-CA', { timeZone: 'Europe/Kyiv', year: 'numeric' }).formatToParts(now);
        yyyy = Number(parts.find(p => p.type === 'year')?.value) || now.getFullYear();
      } catch (_) { yyyy = new Date().getFullYear(); }
    }
    const hh = Math.min(23, Math.max(0, Number(m[4])));
    const mi = Math.min(59, Math.max(0, Number(m[5])));
    return { y: yyyy, m: mm, d: dd, hh, mi };
  }

  function compareUpdateParts(a, b) {
    if (!a && !b) return 0; if (!a) return -1; if (!b) return 1;
    if (a.y !== b.y) return a.y - b.y;
    if (a.m !== b.m) return a.m - b.m;
    if (a.d !== b.d) return a.d - b.d;
    if (a.hh !== b.hh) return a.hh - b.hh;
    return a.mi - b.mi;
  }

  function getKyivParts(date = new Date()) {
    try {
      const fmt = new Intl.DateTimeFormat('en-GB', {
        timeZone: 'Europe/Kyiv',
        year: 'numeric',
        month: '2-digit',
        day: '2-digit',
        hour: '2-digit',
        minute: '2-digit',
        hour12: false
      });
      const parts = fmt.formatToParts(date);
      const year = Number(parts.find(p => p.type === 'year')?.value || NaN);
      const month = Number(parts.find(p => p.type === 'month')?.value || NaN);
      const day = Number(parts.find(p => p.type === 'day')?.value || NaN);
      const hour = Number(parts.find(p => p.type === 'hour')?.value || NaN);
      const minute = Number(parts.find(p => p.type === 'minute')?.value || NaN);
      if (!Number.isFinite(year) || !Number.isFinite(month) || !Number.isFinite(day) || !Number.isFinite(hour) || !Number.isFinite(minute)) {
        return null;
      }

      return { y: year, m: month, d: day, hh: hour, mi: minute };
    } catch (_) {
      return null;
    }
  }

  function toComparableMinuteStamp(parts) {
    if (!parts) return NaN;
    return Math.floor(Date.UTC(
      Number(parts.y) || 0,
      (Number(parts.m) || 1) - 1,
      Number(parts.d) || 1,
      Number(parts.hh) || 0,
      Number(parts.mi) || 0) / 60000);
  }

  function mapMinutesToIndex(starts, mins) {
    if (!Array.isArray(starts) || !Number.isFinite(mins)) return -1;
    if (starts.length === 0) return -1;
    // Find the last start <= mins
    let idx = 0;
    for (let i = 0; i < starts.length; i++) {
      if (!Number.isFinite(starts[i])) continue;
      if (starts[i] <= mins) idx = i;
    }
    return idx;
  }

  function highlightColumn(tableId, colIdx, className) {
    if (!Number.isFinite(colIdx) || colIdx < 0) return;
    const table = document.getElementById(tableId);
    if (!table) return;
    const theadRow = table.querySelector('thead tr');
    if (theadRow) {
      const ths = theadRow.querySelectorAll('th');
      const th = ths[1 + colIdx]; // +1 due to row header corner cell
      if (th) th.classList.add(className);
    }
    const rows = table.querySelectorAll('tbody tr');
    rows.forEach(tr => {
      const tds = tr.querySelectorAll('td');
      const td = tds[colIdx];
      if (td) td.classList.add(className);
    });
  }

  // Changes against the version the subscription last published, injected by the bot only for subscriptions that show
  // them: window.__SCHEDULE_CHANGES__ = { "GPV1.1": 48 half-hours of "", "added", "removed" or "changed" }.
  // Mirrors BuiltInScheduleHtmlRenderer.CellChangeClasses: an hour whose halves changed alike is marked whole; when only
  // one half changed, or they changed differently, each changed half is marked alone (schedule-change-half with
  // schedule-change-first-{kind} / schedule-change-second-{kind}). Other cells take their only change, or "changed".
  function markScheduleChange(element, gpvKey, startMinutes, minutes) {
    const changes = window.__SCHEDULE_CHANGES__?.[gpvKey];
    if (!Array.isArray(changes) || !Number.isFinite(startMinutes) || !Number.isFinite(minutes)) return;
    element.dataset.changeGroup = gpvKey;
    const start = Math.floor(startMinutes / 30);
    if (startMinutes >= 0 && startMinutes % 30 === 0 && minutes === 60 && start + 1 < 48) {
      const first = changes[start] || '', second = changes[start + 1] || '';
      if (first !== second) {
        element.classList.add('schedule-change-half');
        if (first) element.classList.add('schedule-change-first-' + first);
        if (second) element.classList.add('schedule-change-second-' + second);
        return;
      }
    }
    const found = new Set();
    for (let half = Math.max(0, Math.floor(startMinutes / 30)); half < Math.min(48, Math.ceil((startMinutes + minutes) / 30)); half++)
      if (changes[half]) found.add(changes[half]);
    if (found.size) element.classList.add('schedule-change-' + (found.size === 1 ? [...found][0] : 'changed'));
  }

  // Explains the marks right after the schedule (or its wrapper), inside the photographed container; replaces an earlier
  // legend. Without injected changes the page is left exactly as before.
  function appendScheduleChangeLegend(scope, anchorSelector) {
    if (!window.__SCHEDULE_CHANGES__) return;
    document.getElementById('scheduleChangeLegend')?.remove();
    const anchor = (anchorSelector && scope.closest?.(anchorSelector)) || scope;
    const kinds = [['added', '+ Нове відключення'], ['removed', '− Скасоване відключення'], ['changed', '↔ Змінено тип відключення']]
      .filter(([kind]) => scope.querySelector('.schedule-change-' + kind + ', .schedule-change-first-' + kind + ', .schedule-change-second-' + kind));
    if (!kinds.length) return;
    const legend = document.createElement('div');
    legend.id = 'scheduleChangeLegend';
    legend.className = 'schedule-change-legend';
    const title = document.createElement('span');
    title.className = 'schedule-change-title';
    title.textContent = 'Зміни в графіку:';
    legend.appendChild(title);
    for (const [kind, label] of kinds) {
      const key = document.createElement('span');
      key.className = 'schedule-change-key';
      const swatch = document.createElement('span');
      swatch.className = 'schedule-change-swatch schedule-change-' + kind;
      key.append(swatch, label);
      legend.appendChild(key);
    }
    anchor.insertAdjacentElement('afterend', legend);
    if (window.__SHOW_CHANGE_INTERVALS__ !== true) return;
    const groups = new Set(Array.from(scope.querySelectorAll('[data-change-group]'), el => el.dataset.changeGroup));
    const clock = half => String(Math.floor(half / 2)).padStart(2, '0') + (half % 2 ? ':30' : ':00');
    const signs = { added: '+', removed: '−', changed: '↔' };
    for (const group of groups) {
      const slots = window.__SCHEDULE_CHANGES__[group];
      const row = document.createElement('div');
      row.className = 'delta-row';
      row.style.flexBasis = '100%';
      for (let start = 0, end; start < 48; start = end) {
        const kind = slots[start];
        end = start + 1;
        while (end < 48 && slots[end] === kind) end++;
        if (!Object.hasOwn(signs, kind)) continue;
        const span = document.createElement('span');
        span.className = 'delta-time delta-' + kind;
        span.textContent = signs[kind] + ' ' + clock(start) + '–' + clock(end);
        row.appendChild(span);
      }
      if (!row.childElementCount) continue;
      if (groups.size > 1) {
        const label = document.createElement('strong');
        label.textContent = group.replace(/^GPV/, '');
        row.prepend(label);
      }
      legend.appendChild(row);
    }
  }

  async function loadData() {
    if (window.__SCHEDULE__) return window.__SCHEDULE__;
    let regionId = 'kyiv-region';
    try {
      const qs = new URLSearchParams(location.search);
      regionId = qs.get('region') || regionId;
    } catch (e) { }
    const url = `../../data/${regionId}.json`;
    try {
      const res = await fetch(url);
      return await res.json();
    } catch (e) {
      const meta = document.getElementById('meta');
      if (meta) meta.textContent = 'Не вдалося завантажити дані (' + url + '). Запустіть локальний сервер (наприклад: npx serve або python3 -m http.server) з кореня проєкту.';
      throw e;
    }
  }

  function formatLastUpdated(data) {
    // Choose timestamp for "last updated" from either preset.updateFact or fact.update (or preset.update fallback).
    // If both exist, pick the later one by date/time (Europe/Kyiv). Otherwise return whichever is present.
    const factUpd = (data?.fact?.update || '').trim();
    const presetUpd = (data?.preset?.updateFact || data?.preset?.update || '').trim();
    const hasFact = !!factUpd;
    const hasPreset = !!presetUpd;
    if (hasFact && hasPreset) {
      const a = parseUpdateToParts(factUpd);
      const b = parseUpdateToParts(presetUpd);
      if (a && b) {
        // compareUpdateParts returns negative if a < b
        return compareUpdateParts(a, b) >= 0 ? factUpd : presetUpd;
      }
      // If parsing failed for one of them, return the one that parses, else prefer fact
      if (a && !b) return factUpd;
      if (!a && b) return presetUpd;
      return factUpd; // both unparsed: prefer fact by convention
    }
    if (hasFact) return factUpd;
    if (hasPreset) return presetUpd;
    return '';
  }

  function extractHm(str) {
    if (!str || typeof str !== 'string') return '';
    const m = str.match(/(\d{1,2}):(\d{2})/);
    if (!m) return '';
    const hh = String(Math.max(0, Math.min(23, Number(m[1])))).padStart(2, '0');
    const mm = String(Math.max(0, Math.min(59, Number(m[2])))).padStart(2, '0');
    return `${hh}:${mm}`;
  }

  function injectLastUpdatedIfPresent(data, mode) {
    const el = document.getElementById('lastUpdated');
    if (!el) return;
    // Requirement: show date/time from fact.update if present
    const preferFact = (data?.fact?.update || '').trim();
    const label = preferFact || formatLastUpdated(data);
    if (!label) return;

    if (mode === 'day') {
      const hm = extractHm(label);
      el.textContent = hm ? `Оновлено: ${hm}` : `Оновлено: ${label}`;
      return;
    }

    el.textContent = 'Дата та час останнього оновлення інформації на графіку: ' + label;
  }

  function injectMetaIfPresent(data) {
    const meta = document.getElementById('meta');
    if (!meta) return;
    const hash = data.meta && data.meta.contentHash;
    if (hash) {
      meta.textContent = 'contentHash: ' + hash;
    } else if (data.fact && data.fact.update) {
      meta.textContent = 'Оновлено: ' + data.fact.update;
    }
  }

  function injectGroupBadgeIfPresent(data, gpvKey) {
    try {
      const h1 = document.querySelector('.container > h1');
      if (h1) {
        const names = data?.preset?.sch_names || {};
        let label = names[gpvKey] || '';
        if (label) {
          label = label.replace(/^(?:Черга|Група)\b\s*/i, 'Група: ');
        } else if (gpvKey) {
          const m = String(gpvKey).match(/^GPV(\d+\.\d+|[1-9]|1[0-2])$/);
          if (m) label = `Група: ${m[1]}`;
        }
        if (label) {
          let badge = h1.querySelector('.group-badge');
          if (!badge) {
            badge = document.createElement('span');
            badge.className = 'group-badge';
            h1.appendChild(badge);
          }
          badge.textContent = label;
        }
      }
    } catch (_) { }
  }

  function computeTodayWeekdayIdx(data) {
    let todayIdx = null;
    try {
      const epoch = data?.fact?.today;
      if (epoch != null) {
        const baseDate = new Date(Number(epoch) * 1000);
        const w = new Intl.DateTimeFormat('en-GB', { timeZone: 'Europe/Kyiv', weekday: 'short' }).format(baseDate);
        const map = { Mon: 1, Tue: 2, Wed: 3, Thu: 4, Fri: 5, Sat: 6, Sun: 7 };
        todayIdx = map[w] || null;
      }
    } catch (_) { }
    return todayIdx;
  }

  function getKyivNowWeekdayAndMinutes(date = new Date()) {
    try {
      const fmt = new Intl.DateTimeFormat('en-GB', {
        timeZone: 'Europe/Kyiv',
        weekday: 'short',
        hour: '2-digit',
        minute: '2-digit',
        hour12: false
      });
      const parts = fmt.formatToParts(date);
      const weekdayShort = parts.find(p => p.type === 'weekday')?.value || '';
      const hh = Number(parts.find(p => p.type === 'hour')?.value || NaN);
      const mm = Number(parts.find(p => p.type === 'minute')?.value || NaN);
      const map = { Mon: 1, Tue: 2, Wed: 3, Thu: 4, Fri: 5, Sat: 6, Sun: 7 };
      if (!Number.isFinite(hh) || !Number.isFinite(mm)) return null;
      return { weekdayIdx: map[weekdayShort] || null, minutes: (hh * 60) + mm };
    } catch (_) {
      return null;
    }
  }

  function buildWeek(preset, gpvKey, todayWeekdayIdx) {
    const table = document.getElementById('matrix');
    if (!table) return;
    table.innerHTML = '';

    const tzKeys = Object.keys(preset.time_zone).map(Number).sort((a, b) => a - b);
    const times = tzKeys.map(k => preset.time_zone[String(k)][0]);

    const dayKeys = Object.keys(preset.days).map(Number).sort((a, b) => a - b);

    const thead = document.createElement('thead');
    const hr = document.createElement('tr');

    const corner = document.createElement('th');
    corner.innerHTML = 'Часові<br>проміжки';
    hr.appendChild(corner);

    for (const t of times) {
      const th = document.createElement('th');
      const div = document.createElement('div');
      div.className = 'vlabel';
      div.textContent = t;
      th.appendChild(div);
      hr.appendChild(th);
    }
    thead.appendChild(hr);

    const tbody = document.createElement('tbody');
    const schedule = preset.data && preset.data[gpvKey];

    if (!schedule) {
      const tr = document.createElement('tr');
      const th = document.createElement('th');
      th.textContent = 'Помилка: відсутні дані для ' + gpvKey;
      th.colSpan = 1 + tzKeys.length;
      tr.appendChild(th);
      tbody.appendChild(tr);
      table.appendChild(thead);
      table.appendChild(tbody);
      return;
    }

    dayKeys.forEach(dk => {
      const dayName = preset.days[String(dk)];
      const tr = document.createElement('tr');
      if (todayWeekdayIdx && Number(dk) === Number(todayWeekdayIdx)) {
        tr.classList.add('is-today');
      }
      const th = document.createElement('th');
      th.textContent = dayName; tr.appendChild(th);

      tzKeys.forEach(hk => {
        const td = document.createElement('td');
        const value = schedule?.[String(dk)]?.[String(hk)];
        if (value) {
          td.classList.add('state-' + value);
          const timeLabel = preset.time_zone[String(hk)]?.[0] || '';
          const desc = preset.time_type?.[value] || value;
          td.title = dayName + ' ' + timeLabel + ' — ' + desc;
          const iconSrc = stateIconSrc(value);
          if (iconSrc) {
            const img = document.createElement('img');
            img.className = 'cell-icon';
            img.src = iconSrc;
            img.width = 20; img.height = 20; img.alt = ''; img.setAttribute('aria-hidden', 'true'); img.decoding = 'async';
            td.appendChild(img);
          }
        }
        tr.appendChild(td);
      });
      tbody.appendChild(tr);
    });

    table.appendChild(thead);
    table.appendChild(tbody);

    // Return tzKeys for highlighting
    return { tzKeys, times };
  }

  function buildToday(preset, fact, gpvKey) {
    const table = document.getElementById('today');
    if (!table) return;
    table.innerHTML = '';

    const tzKeys = Object.keys(preset.time_zone).map(Number).sort((a, b) => a - b);

    const thead = document.createElement('thead');
    const hr = document.createElement('tr');
    const corner = document.createElement('th');
    corner.innerHTML = 'Часові<br>проміжки';
    hr.appendChild(corner);
    for (const hk of tzKeys) {
      const th = document.createElement('th');
      const div = document.createElement('div');
      div.className = 'vlabel';
      div.textContent = preset.time_zone[String(hk)]?.[0] || '';
      th.appendChild(div);
      hr.appendChild(th);
    }
    thead.appendChild(hr);

    function renderRow(label, dayEpoch) {
      const tr = document.createElement('tr');
      const rowTh = document.createElement('th');
      rowTh.textContent = label;
      tr.appendChild(rowTh);

      const dayObj = fact && fact.data && (dayEpoch != null) && fact.data[String(dayEpoch)];
      const schedule = dayObj && (dayObj[gpvKey]);

      tzKeys.forEach(hk => {
        const td = document.createElement('td');
        const raw = schedule?.[String(hk)];
        if (raw) td.classList.add('state-' + raw);
        const timeLabel = preset.time_zone[String(hk)]?.[0] || '';
        const desc = raw ? (preset.time_type?.[raw] || raw) : '';
        if (desc) td.title = label + ' ' + timeLabel + ' — ' + desc;
        const iconSrc = raw ? stateIconSrcToday(raw) : null;
        if (iconSrc) {
          const img = document.createElement('img');
          img.className = 'cell-icon';
          img.src = iconSrc;
          img.width = 20; img.height = 20; img.alt = ''; img.setAttribute('aria-hidden', 'true'); img.decoding = 'async';
          td.appendChild(img);
        }
        tr.appendChild(td);
      });
      return tr;
    }

    const tbody = document.createElement('tbody');

    // Format epoch seconds (00:00 of a day) to 'D місяця' in Ukrainian, Europe/Kyiv timezone
    function formatUkDate(epochSec) {
      try {
        const d = new Date(Number(epochSec) * 1000);
        return new Intl.DateTimeFormat('uk-UA', { timeZone: 'Europe/Kyiv', day: 'numeric', month: 'long' }).format(d);
      } catch (_) { return ''; }
    }

    const todayEpoch = (fact && fact.today != null) ? Number(fact.today) : null;
    if (todayEpoch != null) {
      const todayLabel = formatUkDate(todayEpoch) || 'Сьогодні';
      tbody.appendChild(renderRow(todayLabel, todayEpoch));
    }

    let tomorrowEpoch = null;
    try {
      const keys = Object.keys(fact?.data || {}).map(Number).filter(n => !Number.isNaN(n));
      if (keys.length) {
        const greater = keys.filter(k => todayEpoch != null ? k > todayEpoch : true).sort((a, b) => a - b);
        tomorrowEpoch = greater[0] ?? keys.find(k => k !== todayEpoch) ?? null;
      }
    } catch (_) { }

    if (tomorrowEpoch != null && tomorrowEpoch !== todayEpoch) {
      const label = formatUkDate(tomorrowEpoch) || 'Завтра';
      tbody.appendChild(renderRow(label, tomorrowEpoch));
    }

    table.appendChild(thead);
    table.appendChild(tbody);

    // Return tzKeys for highlighting
    return { tzKeys };
  }

  // Build matrix with rows = GPV groups available for target epoch (default today) and columns = time slots
  function buildGroups(preset, fact, targetEpoch) {
    const table = document.getElementById('matrix');
    if (!table) return;
    table.innerHTML = '';

    const tzKeys = Object.keys(preset.time_zone).map(Number).sort((a, b) => a - b);
    const times = tzKeys.map(k => preset.time_zone[String(k)]?.[0] || '');

    // Determine target epoch and the set of groups present
    const epochStr = (targetEpoch != null) ? String(targetEpoch) : ((fact && fact.today != null) ? String(fact.today) : null);
    const dayObj = (epochStr && fact && fact.data) ? fact.data[epochStr] : null;
    const gpvKeys = dayObj ? Object.keys(dayObj).filter(k => /^GPV(?:\d+\.\d+|[1-9]|1[0-2])$/.test(k)).sort((a, b) => {
      const pa = a.match(/\d+|\.|/g)?.join('') || '';
      const pb = b.match(/\d+|\.|/g)?.join('') || '';
      return pa.localeCompare(pb, 'en', { numeric: true });
    }) : [];

    // Detect half-hourly slots and decide whether to aggregate to hourly
    const rawEntries = tzKeys.map(hk => {
      const timeData = preset.time_zone[String(hk)] || [];
      const startMinutes = parseTimeLabelStartMinutes(timeData?.[1] || timeData?.[0] || '');
      return { key: hk, startMinutes };
    });
    const aggregate = shouldAggregateToHourlySlots(rawEntries);

    // Build display columns: either merged hourly pairs or raw slots
    let displayColumns;
    if (aggregate) {
      displayColumns = [];
      for (let i = 0; i < rawEntries.length; i += 2) {
        if (i + 1 < rawEntries.length &&
            Math.floor(rawEntries[i].startMinutes / 60) === Math.floor(rawEntries[i + 1].startMinutes / 60)) {
          displayColumns.push({
            label: formatHourLabelFromMinutes(rawEntries[i].startMinutes),
            firstKey: rawEntries[i].key,
            secondKey: rawEntries[i + 1].key
          });
        } else {
          displayColumns.push({
            label: times[i],
            firstKey: rawEntries[i].key,
            secondKey: null
          });
        }
      }
    } else {
      displayColumns = rawEntries.map((e, idx) => ({
        label: times[idx],
        firstKey: e.key,
        secondKey: null
      }));
    }
    const halfHourlyColumns = rawEntries.some(entry => entry.startMinutes % 60 === 30);
    for (const col of displayColumns) {
      col.startMinutes = rawEntries.find(entry => entry.key === col.firstKey)?.startMinutes;
      col.minutes = col.secondKey != null || !halfHourlyColumns ? 60 : 30;
    }

    const thead = document.createElement('thead');
    const hr = document.createElement('tr');
    const corner = document.createElement('th');
    corner.className = 'corner-split';
    corner.innerHTML = '<span class="corner-top">Час</span><span class="corner-bottom">Група</span>';
    hr.appendChild(corner);
    for (const col of displayColumns) {
      const th = document.createElement('th');
      const div = document.createElement('div');
      div.className = 'vlabel';
      div.textContent = col.label;
      th.appendChild(div);
      hr.appendChild(th);
    }
    thead.appendChild(hr);

    const tbody = document.createElement('tbody');

    if (!gpvKeys.length) {
      const tr = document.createElement('tr');
      const th = document.createElement('th');
      th.textContent = 'Помилка: відсутні дані на ' + (targetEpoch ? 'обрану дату' : 'сьогодні');
      th.colSpan = 1 + displayColumns.length;
      tr.appendChild(th);
      tbody.appendChild(tr);
      table.appendChild(thead);
      table.appendChild(tbody);
      return;
    }

    const names = preset?.sch_names || {};

    for (const gpvKey of gpvKeys) {
      const tr = document.createElement('tr');
      const th = document.createElement('th');
      th.textContent = names[gpvKey] || gpvKey.replace(/^GPV/, 'Група ');
      tr.appendChild(th);

      for (const col of displayColumns) {
        const td = document.createElement('td');
        let state;
        if (col.secondKey != null) {
          const firstRaw = dayObj?.[gpvKey]?.[String(col.firstKey)] || '';
          const secondRaw = dayObj?.[gpvKey]?.[String(col.secondKey)] || '';
          state = mergeHalfHourStates(firstRaw, secondRaw);
        } else {
          state = dayObj?.[gpvKey]?.[String(col.firstKey)] || '';
        }
        if (state) td.classList.add('state-' + state);
        markScheduleChange(td, gpvKey, col.startMinutes, col.minutes);
        const desc = state ? (preset.time_type?.[state] || state) : '';
        if (desc) td.title = (names[gpvKey] || gpvKey) + ' ' + col.label + ' — ' + desc;
        const iconSrc = state ? stateIconSrcToday(state) : null;
        if (iconSrc) {
          const img = document.createElement('img');
          img.className = 'cell-icon';
          img.src = iconSrc;
          img.width = 20; img.height = 20; img.alt = ''; img.setAttribute('aria-hidden', 'true'); img.decoding = 'async';
          td.appendChild(img);
        }
        tr.appendChild(td);
      }

      tbody.appendChild(tr);
    }

    table.appendChild(thead);
    table.appendChild(tbody);
    appendScheduleChangeLegend(table, '.table-wrap');

    return { tzKeys, times };
  }

  // Each group has a column of numeric hour tiles, matching the individual day view.
  function buildGroupsNumeric(preset, fact, targetEpoch) {
    const table = document.getElementById('matrix');
    if (!table) return;
    table.innerHTML = '';

    const tzKeys = Object.keys(preset?.time_zone || {}).map(Number).sort((a, b) => a - b);
    const times = tzKeys.map(k => formatDaySlotLabel(preset.time_zone[String(k)]));

    // Determine target epoch and the set of groups present
    const epochStr = (targetEpoch != null) ? String(targetEpoch) : ((fact && fact.today != null) ? String(fact.today) : null);
    const dayObj = (epochStr && fact && fact.data) ? fact.data[epochStr] : null;
    const gpvKeys = dayObj ? Object.keys(dayObj).filter(k => /^GPV(?:\d+\.\d+|[1-9]|1[0-2])$/.test(k)).sort((a, b) => {
      const pa = a.match(/\d+|\.|/g)?.join('') || '';
      const pb = b.match(/\d+|\.|/g)?.join('') || '';
      return pa.localeCompare(pb, 'en', { numeric: true });
    }) : [];

    // Detect half-hourly slots and decide whether to aggregate to hourly
    const rawEntries = tzKeys.map(hk => {
      const timeData = preset.time_zone[String(hk)] || [];
      const startMinutes = parseTimeLabelStartMinutes(timeData?.[1] || timeData?.[0] || '');
      return { key: hk, startMinutes };
    });
    const aggregate = shouldAggregateToHourlySlots(rawEntries);

    // Build hour rows from either paired half-hours or the original slots.
    let displayRows;
    if (aggregate) {
      displayRows = [];
      for (let i = 0; i < rawEntries.length; i += 2) {
        if (i + 1 < rawEntries.length &&
            Math.floor(rawEntries[i].startMinutes / 60) === Math.floor(rawEntries[i + 1].startMinutes / 60)) {
          displayRows.push({
            label: formatHourLabelFromMinutes(rawEntries[i].startMinutes),
            firstKey: rawEntries[i].key,
            secondKey: rawEntries[i + 1].key
          });
        } else {
          displayRows.push({
            label: times[i],
            firstKey: rawEntries[i].key,
            secondKey: null
          });
        }
      }
    } else {
      displayRows = rawEntries.map((e, idx) => ({
        label: times[idx],
        firstKey: e.key,
        secondKey: null
      }));
    }
    const halfHourlyRows = rawEntries.some(entry => entry.startMinutes % 60 === 30);
    for (const row of displayRows) {
      row.startMinutes = rawEntries.find(entry => entry.key === row.firstKey)?.startMinutes;
      row.minutes = row.secondKey != null || !halfHourlyRows ? 60 : 30;
    }

    const thead = document.createElement('thead');
    const hr = document.createElement('tr');
    const names = preset?.sch_names || {};
    for (const gpvKey of gpvKeys) {
      const th = document.createElement('th');
      th.scope = 'col';
      th.textContent = extractGroupNumber(gpvKey, names) || gpvKey;
      th.title = names[gpvKey] || gpvKey.replace(/^GPV/, 'Група ');
      hr.appendChild(th);
    }
    thead.appendChild(hr);

    const tbody = document.createElement('tbody');

    if (!gpvKeys.length) {
      const tr = document.createElement('tr');
      const th = document.createElement('th');
      th.textContent = 'Помилка: відсутні дані на ' + (targetEpoch ? 'обрану дату' : 'сьогодні');
      th.colSpan = 1;
      tr.appendChild(th);
      tbody.appendChild(tr);
      table.appendChild(thead);
      table.appendChild(tbody);
      return;
    }

    for (const hourSlot of displayRows) {
      const tr = document.createElement('tr');

      for (const gpvKey of gpvKeys) {
        const td = document.createElement('td');
        let state;
        if (hourSlot.secondKey != null) {
          const firstRaw = dayObj?.[gpvKey]?.[String(hourSlot.firstKey)] || '';
          const secondRaw = dayObj?.[gpvKey]?.[String(hourSlot.secondKey)] || '';
          state = mergeHalfHourStates(firstRaw, secondRaw);
        } else {
          state = dayObj?.[gpvKey]?.[String(hourSlot.firstKey)] || '';
        }
        state = normalizeDayState(state);
        const slot = document.createElement('div');
        slot.className = 'day-slot day-slot-state-' + state;
        markScheduleChange(slot, gpvKey, hourSlot.startMinutes, hourSlot.minutes);
        const content = document.createElement('div');
        content.className = 'day-slot-content';
        appendDaySlotTime(content, hourSlot.label, state);
        slot.appendChild(content);
        const desc = resolveDayStateDescription(preset, state);
        slot.title = (names[gpvKey] || gpvKey.replace(/^GPV/, 'Група ')) + ' ' + hourSlot.label + ' — ' + desc;
        slot.setAttribute('aria-label', slot.title);
        td.appendChild(slot);
        tr.appendChild(td);
      }

      tbody.appendChild(tr);
    }

    table.appendChild(thead);
    table.appendChild(tbody);
    appendScheduleChangeLegend(table, '.table-wrap');

    return { tzKeys, times };
  }

  function normalizeDayState(raw) {
    if (raw === 'no') return 'no';
    if (raw === 'maybe') return 'maybe';
    if (raw === 'first') return 'first';
    if (raw === 'second') return 'second';
    if (raw === 'mfirst') return 'mfirst';
    if (raw === 'msecond') return 'msecond';
    if (raw === 'nmfirst') return 'nmfirst';
    if (raw === 'nmsecond') return 'nmsecond';
    if (raw === 'yes') return 'yes';
    return 'unknown';
  }

  function normalizeMergedBaseState(raw) {
    const normalized = normalizeDayState(raw);
    if (normalized === 'first' || normalized === 'second') return 'no';
    if (normalized === 'mfirst' || normalized === 'msecond') return 'maybe';
    if (normalized === 'no' || normalized === 'maybe' || normalized === 'yes') return normalized;
    return 'unknown';
  }

  function mergeHalfHourStates(firstRaw, secondRaw) {
    const first = normalizeMergedBaseState(firstRaw);
    const second = normalizeMergedBaseState(secondRaw);

    if (first === second) return first;
    if (first === 'unknown') return second;
    if (second === 'unknown') return first;

    if (first === 'no' && second === 'yes') return 'first';
    if (first === 'yes' && second === 'no') return 'second';
    if (first === 'maybe' && second === 'yes') return 'mfirst';
    if (first === 'yes' && second === 'maybe') return 'msecond';
    if (first === 'no' && second === 'maybe') return 'nmfirst';
    if (first === 'maybe' && second === 'no') return 'nmsecond';

    if (first === 'no' || second === 'no') return 'no';
    if (first === 'maybe' || second === 'maybe') return 'maybe';
    return 'yes';
  }

  function formatHourLabelFromMinutes(startMinutes) {
    if (!Number.isFinite(startMinutes)) return '--:--';
    const normalized = ((Math.floor(startMinutes / 60) % 24) + 24) % 24;
    return `${String(normalized).padStart(2, '0')}:00`;
  }

  function shouldAggregateToHourlySlots(entries) {
    if (!Array.isArray(entries) || entries.length <= 24) return false;

    let pairCandidates = 0;
    for (let i = 0; i < entries.length - 1; i++) {
      const first = entries[i];
      const second = entries[i + 1];
      if (!Number.isFinite(first.startMinutes) || !Number.isFinite(second.startMinutes)) {
        return false;
      }

      if (first.startMinutes % 30 !== 0 || second.startMinutes % 30 !== 0) {
        return false;
      }

      const sameHour = Math.floor(first.startMinutes / 60) === Math.floor(second.startMinutes / 60);
      if (sameHour && second.startMinutes - first.startMinutes === 30) {
        pairCandidates++;
      }
    }

    return pairCandidates >= Math.max(8, Math.floor(entries.length / 3));
  }

  function formatDaySlotLabel(slotData) {
    const direct = String(slotData?.[1] || '').trim();
    if (/^\d{1,2}:\d{2}$/.test(direct)) return direct.padStart(5, '0');
    const range = String(slotData?.[0] || '').trim();
    const m = range.match(/^(\d{1,2})/);
    if (m) return `${String(m[1]).padStart(2, '0')}:00`;
    return '--:--';
  }

  function isSplitDayState(state) {
    return state === 'first'
      || state === 'second'
      || state === 'mfirst'
      || state === 'msecond'
      || state === 'nmfirst'
      || state === 'nmsecond';
  }

  function appendDaySlotTime(content, label, state) {
    const text = String(label || '--:--');
    const m = text.match(/^(\d{2}):(\d{2})$/);
    if (!isSplitDayState(state) || !m) {
      const time = document.createElement('span');
      time.className = 'day-slot-time';
      time.textContent = text;
      content.appendChild(time);
      return time;
    }

    const time = document.createElement('span');
    time.className = 'day-slot-time day-slot-time-split';

    const left = document.createElement('span');
    left.className = 'day-slot-time-half day-slot-time-half-left';
    left.textContent = `${m[1]}:`;

    const right = document.createElement('span');
    right.className = 'day-slot-time-half day-slot-time-half-right';
    right.textContent = m[2];

    time.appendChild(left);
    time.appendChild(right);
    content.appendChild(time);
    return time;
  }

  function resolveDayStateDescription(preset, state, firstRaw, secondRaw) {
    const customType = preset?.time_type?.[state];
    if (customType) return customType;

    switch (normalizeDayState(state)) {
      case 'yes': return 'Є світло';
      case 'no': return 'Немає світла';
      case 'maybe': return 'Електропостачання можливе';
      case 'first': return 'Немає світла у першій половині години';
      case 'second': return 'Немає світла у другій половині години';
      case 'mfirst': return 'Можливе відключення у першій половині години';
      case 'msecond': return 'Можливе відключення у другій половині години';
      case 'nmfirst': return 'Відключення у першій половині години, можливе у другій';
      case 'nmsecond': return 'Можливе відключення у першій половині години, відключення у другій';
      default:
        if (firstRaw && secondRaw) {
          return `Стан 00-30: ${firstRaw}; 30-60: ${secondRaw}`;
        }
        return 'Немає даних';
    }
  }

  function buildDay(data, preset, gpvKey, dayOption, dayEpochOption, addressOption, temporaryOption, highlightCurrentTimeOption) {
    const tabs = document.getElementById('dayTabs');
    const grid = document.getElementById('dayGrid');
    if (!tabs || !grid) return;

    const dayMini = preset?.days_mini || {};
    const dayFull = preset?.days || {};
    const tzKeys = Object.keys(preset?.time_zone || {}).map(Number).sort((a, b) => a - b);
    if (!tzKeys.length) return;

    const addressEl = document.getElementById('dayAddress');
    const groupEl = document.getElementById('dayGroup');
    const weekdayEl = document.getElementById('dayWeekday');
    const schNames = preset?.sch_names || {};
    let groupLabel = String(schNames[gpvKey] || '').trim();
    if (!groupLabel && gpvKey) {
      const m = String(gpvKey).match(/^GPV(\d+\.\d+|[1-9]|1[0-2])$/);
      groupLabel = m ? `Група ${m[1]}` : String(gpvKey);
    }
    if (!groupLabel) groupLabel = 'Група не визначена';
    const groupNumber = extractGroupNumber(gpvKey, schNames);
    const headerGroup = groupNumber ? `Група ${groupNumber}` : groupLabel;
    const addressLabel = String(addressOption || '').trim();

    const temporaryBadgeEl = document.getElementById('dayTemporaryBadge');
    if (temporaryBadgeEl && temporaryOption === false) {
      temporaryBadgeEl.style.display = 'none';
    }

    const dayLegendNowItemEl = document.getElementById('dayLegendNowItem');
    if (dayLegendNowItemEl && highlightCurrentTimeOption !== true) {
      dayLegendNowItemEl.style.display = 'none';
    }

    const factData = data?.fact?.data || {};
    const factTodayEpoch = Number(data?.fact?.today);
    const factEpochs = Object.keys(factData).map(Number).filter(n => !Number.isNaN(n)).sort((a, b) => a - b);
    const factEpochsFromToday = factEpochs.filter(epoch => !Number.isFinite(factTodayEpoch) || epoch >= factTodayEpoch);
    const useFactMode = factEpochsFromToday.length > 0;

    function weekdayIdxFromEpoch(epoch) {
      try {
        const wd = new Intl.DateTimeFormat('en-US', { timeZone: 'Europe/Kyiv', weekday: 'short' }).format(new Date(Number(epoch) * 1000));
        switch (wd) {
          case 'Mon': return 1;
          case 'Tue': return 2;
          case 'Wed': return 3;
          case 'Thu': return 4;
          case 'Fri': return 5;
          case 'Sat': return 6;
          case 'Sun': return 7;
          default: return null;
        }
      } catch (_) {
        return null;
      }
    }

    function formatDayLabelByEpoch(epoch) {
      try {
        return new Intl.DateTimeFormat('uk-UA', {
          timeZone: 'Europe/Kyiv',
          weekday: 'long',
          day: 'numeric',
          month: 'long'
        }).format(new Date(Number(epoch) * 1000));
      } catch (_) {
        return `День ${epoch}`;
      }
    }

    function appendStateIcon(content, rawState) {
      const iconSrc = stateIconSrc(rawState);
      if (!iconSrc) return;

      const icon = document.createElement('img');
      icon.className = 'day-slot-icon';
      if (rawState === 'no') icon.classList.add('day-slot-icon-no');
      if (rawState === 'maybe' || rawState === 'mfirst' || rawState === 'msecond') icon.classList.add('day-slot-icon-maybe');
      icon.src = iconSrc;
      icon.width = 22;
      icon.height = 22;
      icon.alt = '';
      icon.setAttribute('aria-hidden', 'true');
      icon.decoding = 'async';
      content.appendChild(icon);
    }

    function buildDayRenderSlots(schedule, useFactForDay) {
      const rawEntries = tzKeys.map(hk => {
        const rawState = useFactForDay ? (schedule[String(hk)] || 'unknown') : (schedule[String(hk)] || 'yes');
        const timeData = preset?.time_zone?.[String(hk)] || [];
        const startMinutes = parseTimeLabelStartMinutes(timeData?.[1] || timeData?.[0] || '');

        return {
          key: hk,
          rawState,
          state: normalizeDayState(rawState),
          label: formatDaySlotLabel(timeData),
          startMinutes
        };
      });

      if (!shouldAggregateToHourlySlots(rawEntries)) {
        return rawEntries.map(entry => ({
          ...entry,
          description: resolveDayStateDescription(preset, entry.rawState)
        }));
      }

      const merged = [];
      for (let i = 0; i < rawEntries.length; i++) {
        const first = rawEntries[i];
        const second = rawEntries[i + 1];
        const canPair = second
          && Number.isFinite(first.startMinutes)
          && Number.isFinite(second.startMinutes)
          && Math.floor(first.startMinutes / 60) === Math.floor(second.startMinutes / 60)
          && second.startMinutes - first.startMinutes === 30;

        if (!canPair) {
          merged.push({
            ...first,
            description: resolveDayStateDescription(preset, first.rawState)
          });
          continue;
        }

        const mergedState = mergeHalfHourStates(first.rawState, second.rawState);
        merged.push({
          key: first.key,
          rawState: mergedState,
          state: normalizeDayState(mergedState),
          label: formatHourLabelFromMinutes(first.startMinutes),
          startMinutes: first.startMinutes,
          description: resolveDayStateDescription(preset, mergedState, first.rawState, second.rawState)
        });
        i++;
      }

      return merged;
    }

    const fixedDayMini = {
      '1': 'Пн',
      '2': 'Вт',
      '3': 'Ср',
      '4': 'Чт',
      '5': 'Пт',
      '6': 'Сб',
      '7': 'Нд'
    };
    const fixedDayFull = {
      '1': 'понеділок',
      '2': 'вівторок',
      '3': 'середа',
      '4': 'четвер',
      '5': "п'ятниця",
      '6': 'субота',
      '7': 'неділя'
    };
    const fallbackDayKeys = [1, 2, 3, 4, 5, 6, 7];
    const parsedDayKeys = [...new Set([
      ...Object.keys(dayFull),
      ...Object.keys(dayMini)
    ].map(Number).filter(n => !Number.isNaN(n)))].sort((a, b) => a - b);
    const dayKeys = parsedDayKeys.length ? parsedDayKeys : fallbackDayKeys;
    const todayIdx = computeTodayWeekdayIdx(data) || dayKeys[0];

    function dayMiniLabel(dayKey) {
      const key = String(dayKey);
      return fixedDayMini[key] || String(dayKey);
    }

    function dayFullLabel(dayKey) {
      const key = String(dayKey);
      return fixedDayFull[key] || dayMiniLabel(dayKey);
    }

    function parsePresetDaySelection(value) {
      if (value == null || value === '') return null;
      const raw = String(value).trim().toLowerCase();
      if (!raw) return null;
      if (raw === 'today') return todayIdx;
      if (raw === 'tomorrow') return todayIdx === 7 ? 1 : todayIdx + 1;
      if (/^\d+$/.test(raw)) return Number(raw);
      for (const dk of dayKeys) {
        const mini = String(dayMiniLabel(dk) || '').toLowerCase();
        const full = String(dayFullLabel(dk) || '').toLowerCase();
        const presetMini = String(dayMini[String(dk)] || '').toLowerCase();
        const presetFull = String(dayFull[String(dk)] || '').toLowerCase();
        if (raw === mini || raw === full || raw === presetMini || raw === presetFull) return dk;
      }
      return null;
    }

    let activeDay = parsePresetDaySelection(dayOption);
    if (!activeDay || !dayKeys.includes(activeDay)) activeDay = todayIdx;
    if (!dayKeys.includes(activeDay)) activeDay = dayKeys[0];

    const factEpochByDay = new Map();
    if (useFactMode) {
      for (const epoch of factEpochsFromToday) {
        const dayIdx = weekdayIdxFromEpoch(epoch);
        if (!dayIdx || factEpochByDay.has(dayIdx)) continue;
        factEpochByDay.set(dayIdx, epoch);
      }
    }

    let activeEpoch = null;
    if (useFactMode) {
      const requestedEpoch = Number(String(dayEpochOption || '').trim());
      if (Number.isFinite(requestedEpoch) && factEpochsFromToday.includes(requestedEpoch)) {
        activeEpoch = requestedEpoch;
        const requestedDayIdx = weekdayIdxFromEpoch(requestedEpoch);
        if (requestedDayIdx && dayKeys.includes(requestedDayIdx)) {
          activeDay = requestedDayIdx;
        }
      }

      if (activeEpoch == null) {
        const epochForActiveDay = factEpochByDay.get(activeDay);
        if (Number.isFinite(epochForActiveDay)) {
          activeEpoch = epochForActiveDay;
        }
      }

      if (activeEpoch == null) {
        activeEpoch = factEpochsFromToday[0] ?? null;
        const fallbackDayIdx = weekdayIdxFromEpoch(activeEpoch);
        if (fallbackDayIdx && dayKeys.includes(fallbackDayIdx)) {
          activeDay = fallbackDayIdx;
        }
      }
    }

    function estimateEpochByDay(dayIdx) {
      if (!Number.isFinite(dayIdx)) return null;
      const mappedEpoch = factEpochByDay.get(dayIdx);
      if (Number.isFinite(mappedEpoch)) return mappedEpoch;
      if (!Number.isFinite(factTodayEpoch)) return null;
      const todayDayIdx = weekdayIdxFromEpoch(factTodayEpoch);
      if (!Number.isFinite(todayDayIdx)) return null;
      let delta = Number(dayIdx) - Number(todayDayIdx);
      if (delta < 0) delta += 7;
      return Number(factTodayEpoch) + (delta * 86400);
    }

    function renderDayHeader() {
      if (!addressEl && !groupEl && !weekdayEl) return;
      const epochForHeader = Number.isFinite(activeEpoch)
        ? Number(activeEpoch)
        : estimateEpochByDay(activeDay);
      const headerAddress = addressLabel || groupLabel;
      const dayLabel = Number.isFinite(epochForHeader)
        ? formatDayLabelByEpoch(epochForHeader)
        : dayFullLabel(activeDay);
      const activeOutageType = String(data?.activeOutageType || '').trim();
      const hasMismatch = data?.activeOutageTypeMismatch === true;
      const activeOutageUpdatedAt = String(data?.activeOutageUpdatedAt || '').trim();
      const outageModeEl = document.getElementById('dayOutageMode');
      const dataQualityEl = document.getElementById('dayDataQuality');
      const dataSourceLabel = 'off.energy.mk.ua/api/v2/schedule/active';

      if (addressEl) {
        addressEl.textContent = headerAddress;
      }
      if (groupEl) {
        groupEl.textContent = (hasMismatch && activeOutageType)
          ? `${headerGroup} • активний режим: ${activeOutageType}`
          : headerGroup;
      }
      if (weekdayEl) {
        weekdayEl.textContent = dayLabel;
      }
      if (outageModeEl) {
        if (!activeOutageType) {
          outageModeEl.textContent = '';
          outageModeEl.style.display = 'none';
        } else {
          const updatedSuffix = activeOutageUpdatedAt ? ` (оновлено ${activeOutageUpdatedAt})` : '';
          outageModeEl.textContent = `Активний режим зараз: ${activeOutageType}${updatedSuffix}`;
          outageModeEl.style.display = '';
        }
      }

      if (dataQualityEl) {
        const updatedLabel = activeOutageUpdatedAt
          || String(data?.updateTimestamp || '').trim()
          || String(data?.fact?.update || '').trim();
        const updatedParts = parseUpdateToParts(updatedLabel);
        const nowParts = getKyivParts();
        const updatedStamp = toComparableMinuteStamp(updatedParts);
        const nowStamp = toComparableMinuteStamp(nowParts);
        const staleThresholdMinutes = 30;
        const ageMinutes = Number.isFinite(updatedStamp) && Number.isFinite(nowStamp)
          ? Math.max(0, nowStamp - updatedStamp)
          : NaN;

        dataQualityEl.classList.remove('is-fresh', 'is-stale', 'is-unknown');
        if (!updatedLabel) {
          dataQualityEl.classList.add('is-unknown');
          dataQualityEl.textContent = `Час оновлення недоступний. Джерело: ${dataSourceLabel}`;
        } else if (Number.isFinite(ageMinutes) && ageMinutes > staleThresholdMinutes) {
          dataQualityEl.classList.add('is-stale');
          dataQualityEl.textContent = `Дані можуть бути неактуальні: останнє оновлення ${updatedLabel} (>${staleThresholdMinutes} хв). Джерело: ${dataSourceLabel}`;
        } else if (Number.isFinite(ageMinutes)) {
          dataQualityEl.classList.add('is-fresh');
          dataQualityEl.textContent = `Дані актуальні: оновлено ${updatedLabel}. Джерело: ${dataSourceLabel}`;
        } else {
          dataQualityEl.classList.add('is-unknown');
          dataQualityEl.textContent = `Оновлено: ${updatedLabel}. Джерело: ${dataSourceLabel}`;
        }
      }
    }

    function renderTabs() {
      tabs.innerHTML = '';

      for (const dk of dayKeys) {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'day-tab' + (dk === activeDay ? ' is-active' : '');
        button.textContent = dayMiniLabel(dk);
        button.setAttribute('aria-pressed', dk === activeDay ? 'true' : 'false');
        button.addEventListener('click', () => {
          if (activeDay === dk) return;
          activeDay = dk;
          if (useFactMode) {
            activeEpoch = factEpochByDay.get(dk) ?? null;
          }
          renderTabs();
          renderGrid();
          try {
            const qs = new URLSearchParams(window.location.search);
            qs.set('day', String(activeDay));
            if (useFactMode && Number.isFinite(activeEpoch)) {
              qs.set('dayEpoch', String(activeEpoch));
            } else {
              qs.delete('dayEpoch');
            }
            const next = `${window.location.pathname}?${qs.toString()}`;
            window.history.replaceState(null, '', next);
          } catch (_) { }
        });
        tabs.appendChild(button);
      }
    }

    function renderGrid() {
      renderDayHeader();
      grid.innerHTML = '';
      const useFactForDay = useFactMode && Number.isFinite(activeEpoch);
      const schedule = useFactForDay
        ? (factData?.[String(activeEpoch)]?.[gpvKey] || {})
        : (preset?.data?.[gpvKey]?.[String(activeDay)] || {});
      const daySlots = buildDayRenderSlots(schedule, useFactForDay);

      const now = new Date();
      const kyivNow = getKyivNowWeekdayAndMinutes(now);
      const currentDate = useFactForDay ? getKyivParts(now) : null;
      const activeDate = useFactForDay ? getKyivParts(new Date(activeEpoch * 1000)) : null;
      // fact.today can still point to yesterday after midnight. Match calendar
      // dates in Kyiv, whose days can be 23 or 25 hours during DST changes.
      const isToday = useFactForDay
        ? (activeDate && currentDate && activeDate.y === currentDate.y
          && activeDate.m === currentDate.m && activeDate.d === currentDate.d)
        : (kyivNow && Number(kyivNow.weekdayIdx) === Number(activeDay));
      const starts = daySlots.map(x => x.startMinutes);
      const nowIdx = (highlightCurrentTimeOption === true && kyivNow && isToday)
        ? mapMinutesToIndex(starts, kyivNow.minutes)
        : -1;

      const halfHourlyDay = starts.some(minutes => minutes % 60 === 30);
      daySlots.forEach((daySlot, idx) => {
        const raw = daySlot.rawState;
        const state = daySlot.state;
        const slot = document.createElement('div');
        slot.className = `day-slot day-slot-state-${state}`;
        if (idx === nowIdx) slot.classList.add('is-now');
        if (useFactForDay)
          markScheduleChange(slot, gpvKey, daySlot.startMinutes,
            (starts[idx + 1] ?? daySlot.startMinutes + (halfHourlyDay ? 30 : 60)) - daySlot.startMinutes);

        const content = document.createElement('div');
        content.className = 'day-slot-content';

        if (state === 'yes') {
          const icon = document.createElement('img');
          icon.className = 'day-slot-icon';
          icon.src = 'icons/yes.svg';
          icon.width = 18;
          icon.height = 18;
          icon.alt = '';
          icon.setAttribute('aria-hidden', 'true');
          icon.decoding = 'async';
          content.appendChild(icon);
        } else if (!isSplitDayState(state)) {
          appendStateIcon(content, raw);
        }

        const time = appendDaySlotTime(content, daySlot.label, state);
        slot.appendChild(content);

        const dayLabel = useFactForDay
          ? formatDayLabelByEpoch(activeEpoch)
          : dayFullLabel(activeDay);
        const desc = daySlot.description || resolveDayStateDescription(preset, raw);
        slot.title = `${dayLabel} ${time.textContent} — ${desc}`;

        grid.appendChild(slot);
      });
      appendScheduleChangeLegend(grid);
    }

    renderTabs();
    renderGrid();
  }

  function extractGroupNumber(gpvKey, names) {
    // Return string like "1.2" from GPV1.2 or from the sch_names label
    if (gpvKey) {
      const m = String(gpvKey).match(/^GPV(\d+\.\d+|[1-9]|1[0-2])$/);
      if (m) return `${m[1]}`;
    }
    const label = names && gpvKey ? names[gpvKey] : '';
    if (label) {
      const mm = label.match(/(\d+)\.(\d+)/);
      if (mm) return `${mm[1]}.${mm[2]}`;
    }
    return '';
  }

  function buildSummary(preset, fact, gpvKey) {
    // Elements expected in summary template
    const badge = document.querySelector('.group-badge-left');
    const note = document.querySelector('.summary-status');
    const dateEl = document.querySelector('.summary-date');
    const list = document.querySelector('.summary-intervals');
    const statusBadge = document.querySelector('.status-badge');
    if (!note || !list) return;

    // Replace the static label "Черга" in the summary title with regionAffiliation from JSON
    try {
      const titleEl = document.querySelector('.summary-title');
      if (titleEl) {
        const dataAll = (typeof window !== 'undefined') ? (window.__SCHEDULE__ || null) : null;
        const aff = (dataAll && typeof dataAll.regionAffiliation === 'string') ? dataAll.regionAffiliation.trim() : '';
        if (aff) {
          // Remove any existing text nodes (including the original "Черга")
          const toRemove = [];
          titleEl.childNodes.forEach(n => { if (n.nodeType === Node.TEXT_NODE) toRemove.push(n); });
          toRemove.forEach(n => titleEl.removeChild(n));

          // Insert a single text node with a leading space right after the badge (if present)
          const badgeEl = titleEl.querySelector('.group-badge-left');
          const textNode = document.createTextNode(' ' + aff);
          if (badgeEl && badgeEl.nextSibling) {
            titleEl.insertBefore(textNode, badgeEl.nextSibling);
          } else if (badgeEl) {
            // No nextSibling: append after badge
            titleEl.appendChild(textNode);
          } else {
            // No badge for some reason — append at the end
            titleEl.appendChild(textNode);
          }
        }
      }
    } catch (_) { }

    // Build today OFF intervals (strict OFF = state 'no', plus half-hour first/second)
    const todayEpoch = (fact && fact.today != null) ? Number(fact.today) : null;
    const dayObj = (todayEpoch != null) ? (fact && fact.data && fact.data[String(todayEpoch)]) : null;
    const schedule = dayObj && (dayObj[gpvKey]);

    // Inject date line with full Ukrainian date like "8 листопада,"
    if (dateEl && Number.isFinite(todayEpoch)) {
      try {
        const d = new Date(todayEpoch * 1000);
        const longDate = new Intl.DateTimeFormat('uk-UA', { timeZone: 'Europe/Kyiv', day: 'numeric', month: 'long' }).format(d);
        if (longDate) dateEl.textContent = `${longDate},`;
      } catch (_) { }
    }

    const tzKeys = Object.keys(preset.time_zone || {}).map(Number).sort((a, b) => a - b);
    const labels = tzKeys.map(k => preset.time_zone[String(k)]?.[0] || '');

    // Parse time label to start minutes (00:00 = 0)
    function parseStartMinutes(label) {
      if (!label) return NaN;
      const s = String(label).trim();
      // 1) HH:MM or H:MM
      let m = s.match(/^([0-9]{1,2}):([0-9]{2})$/);
      if (m) {
        const hh = Math.min(24, Math.max(0, Number(m[1])));
        const mm = Math.min(59, Math.max(0, Number(m[2])));
        return (hh * 60) + mm;
      }
      // 2) "H-H+1" or "HH-HH" — take the first hour as start
      m = s.match(/^([0-9]{1,2})\s*-\s*([0-9]{1,2})$/);
      if (m) {
        const hh = Math.min(24, Math.max(0, Number(m[1])));
        return hh * 60;
      }
      // 3) plain hour "H" or "HH"
      m = s.match(/^([0-9]{1,2})$/);
      if (m) {
        const hh = Math.min(24, Math.max(0, Number(m[1])));
        return hh * 60;
      }
      return NaN;
    }
    const startsMin = labels.map(parseStartMinutes);

    // Build 30/60-minute aware OFF chunks and merge into intervals
    const intervals = [];
    let allYes = false;
    if (schedule) {
      const chunks = []; // array of [startMin, endMin] in minutes from 00:00
      const getState = (idx) => schedule[String(tzKeys[idx])] || '';
      let yesOnly = true;
      for (let i = 0; i < tzKeys.length; i++) {
        const s = startsMin[i];
        const e = (i + 1 < tzKeys.length) ? startsMin[i + 1] : 24 * 60;
        if (!Number.isFinite(s) || !Number.isFinite(e) || e <= s) continue;
        const st = getState(i);
        if (st === 'no') {
          chunks.push([s, e]);
          yesOnly = false;
        } else if (st === 'first' || st === 'mfirst') {
          const mid = Math.min(s + 30, e);
          if (mid > s) chunks.push([s, mid]);
          yesOnly = false;
        } else if (st === 'second' || st === 'msecond') {
          const mid = Math.min(s + 30, e);
          if (e > mid) chunks.push([mid, e]);
          yesOnly = false;
        } else if (st === 'maybe') {
          yesOnly = false; // not strictly yes
        } else if (st === 'yes') {
          // keep yesOnly true
        } else {
          // unknown -> not strictly yes
          yesOnly = false;
        }
      }

      // Merge contiguous/overlapping chunks into consolidated intervals
      if (chunks.length) {
        chunks.sort((a, b) => a[0] - b[0]);
        let cur = chunks[0].slice();
        for (let i = 1; i < chunks.length; i++) {
          const [cs, ce] = chunks[i];
          if (cs <= cur[1]) {
            // overlap or touching -> extend
            cur[1] = Math.max(cur[1], ce);
          } else {
            intervals.push(cur);
            cur = [cs, ce];
          }
        }
        intervals.push(cur);
      }
      allYes = yesOnly;
    }

    // Render
    list.innerHTML = '';
    const pad = (n) => String(n).padStart(2, '0');
    const fmt = (mins) => `${pad(Math.floor(mins / 60))}:${pad(mins % 60)}`;

    if (intervals.length === 0 && allYes) {
      // All YES for today: ON all day
      note.textContent = 'світло буде весь день';
      if (statusBadge) {
        statusBadge.textContent = 'ON';
        statusBadge.className = 'badge-on status-badge';
      }
      // No intervals/placeholder needed when ON all day
    } else if (intervals.length === 0) {
      // No OFF chunks but not all strictly yes (missing data or maybe values)
      note.textContent = 'Відключень за даними графіка не очікується';
      if (statusBadge) {
        statusBadge.textContent = 'OFF';
        statusBadge.className = 'legend-box state-no badge-off status-badge';
      }
      const div = document.createElement('div');
      div.textContent = '—';
      list.appendChild(div);
    } else {
      // There are OFF intervals
      note.textContent = 'світло буде відсутнє';
      if (statusBadge) {
        statusBadge.textContent = 'OFF';
        statusBadge.className = 'legend-box state-no badge-off status-badge';
      }
      for (const [s, e] of intervals) {
        const row = document.createElement('div');
        row.textContent = `з ${fmt(s)} до ${fmt(e)}`;
        list.appendChild(row);
      }
    }

    // Badge number only (e.g., 1.2)
    if (badge) {
      const num = extractGroupNumber(gpvKey, preset?.sch_names || {});
      if (num) badge.textContent = num;
    }
  }

  function applyUpdateHighlights(preset, data) {
    const { tzKeys, starts } = buildStartsMinutesFromPreset(preset);
    if (!tzKeys || !tzKeys.length) return;
    const factMins = parseUpdateToMinutes(data?.fact?.update || data?.fact?.updateFact || '');
    const presetMins = parseUpdateToMinutes(data?.preset?.updateFact || data?.preset?.update || '');
    const factIdx = Number.isFinite(factMins) ? mapMinutesToIndex(starts, factMins) : -1;
    const presetIdx = Number.isFinite(presetMins) ? mapMinutesToIndex(starts, presetMins) : -1;
    // Apply to today table (if exists)
    if (document.getElementById('today')) {
      if (factIdx >= 0) highlightColumn('today', factIdx, 'col-update');
      if (presetIdx >= 0) highlightColumn('today', presetIdx, 'col-update');
    }
    // Apply to weekly matrix (if exists)
    if (document.getElementById('matrix')) {
      if (factIdx >= 0) highlightColumn('matrix', factIdx, 'col-update');
      if (presetIdx >= 0) highlightColumn('matrix', presetIdx, 'col-update');
    }
  }

  function extractDayMonthFromFactUpdate(data) {
    const upd = (data?.fact?.update || '').trim();
    if (!upd) return '';
    const m = upd.match(/^(\d{1,2})\.(\d{1,2})/);
    if (!m) return '';
    const dd = String(m[1]).padStart(2, '0');
    const mm = String(m[2]).padStart(2, '0');
    return `(${dd}.${mm})`;
  }

  // ===== Region affiliation injection helpers =====
  function getRegionAffiliation(data) {
    const aff = (data && typeof data.regionAffiliation === 'string') ? data.regionAffiliation.trim() : '';
    return aff;
  }

  function h1TextNode(el) {
    if (!el) return null;
    // Prefer the first text node
    for (const n of el.childNodes) {
      if (n.nodeType === Node.TEXT_NODE) return n;
    }
    return el.firstChild || null;
  }

  function insertAffilBeforeColon(el, affil) {
    const tn = h1TextNode(el);
    if (!tn) return;
    const txt = tn.nodeValue || '';
    const marker = `(${affil})`;
    if (!affil || !txt || txt.includes(marker)) return;
    const idx = txt.indexOf(':');
    if (idx === -1) {
      // no colon — append at the end with a space
      tn.nodeValue = `${txt} ${marker}`.trim();
    } else {
      tn.nodeValue = `${txt.slice(0, idx).trim()} ${marker}${txt.slice(idx)}`;
    }
  }

  function appendAffilAtEnd(el, affil) {
    const tn = h1TextNode(el);
    if (!tn) return;
    const txt = tn.nodeValue || '';
    const marker = `(${affil})`;
    if (!affil || !txt || txt.includes(marker)) return;
    // Ensure a space before
    tn.nodeValue = `${txt.trim()} ${marker}`;
  }

  // Groups mode: an explicit dayEpoch (present in fact.data) wins; otherwise derive today/tomorrow from fact.today
  function resolveGroupsTargetEpoch(data, dayOption, dayEpochOption) {
    const fact = data && data.fact;
    const todayEpoch = (fact && fact.today != null) ? Number(fact.today) : null;
    const keys = Object.keys(fact?.data || {}).map(Number).filter(n => !Number.isNaN(n));

    const requestedEpoch = Number(String(dayEpochOption || '').trim());
    if (Number.isFinite(requestedEpoch) && requestedEpoch > 0 && keys.includes(requestedEpoch)) {
      return requestedEpoch;
    }

    if (dayOption !== 'tomorrow' || !keys.length) {
      return todayEpoch;
    }

    const greater = keys.filter(k => todayEpoch != null ? k > todayEpoch : true).sort((a, b) => a - b);
    return greater[0] ?? keys.find(k => k !== todayEpoch) ?? todayEpoch;
  }

  async function scheduleInit(options) {
    const mode = (options && options.mode) || 'auto';
    const dayOption = (options && options.day) || 'today'; // groups: today/tomorrow, day: 1..7|today|tomorrow
    const dayEpochOption = (options && options.dayEpoch) || '';
    const addressOption = (options && options.address) || '';
    const temporaryOption = !(options && options.temporary === false);
    const highlightCurrentTimeOption = !!(options && options.highlightCurrentTime === true);
    initThemeFromQuery();

    let data;
    try {
      data = await loadData();
    } catch (e) {
      // data failed to load; stop here
      return;
    }

    const gpvKey = pickGpvKey(data);

    // lastUpdated/meta only if such elements exist (full template)
    injectLastUpdatedIfPresent(data, mode);

    // For groups mode: replace word "сьогодні" with full date (e.g., "8 листопада") and remove short (DD.MM)
    if (mode === 'groups') {
      try {
        const targetEpoch = resolveGroupsTargetEpoch(data, dayOption, dayEpochOption);

        let longDate = '';
        if (Number.isFinite(targetEpoch)) {
          try {
            const d = new Date(targetEpoch * 1000);
            longDate = new Intl.DateTimeFormat('uk-UA', { timeZone: 'Europe/Kyiv', day: 'numeric', month: 'long' }).format(d);
          } catch (_) { longDate = ''; }
        }
        if (longDate) {
          // Update document.title: replace '(сьогодні ...)' or '(сьогодні)' with '(D місяця)'
          const cur = document.title || '';
          let next = cur.replace(/\(сьогодні\s*\(\d{2}\.\d{2}\)\)/i, `(${longDate})`)
            .replace(/\(сьогодні\)/i, `(${longDate})`);
          if (next !== cur) {
            document.title = next;
          } else if (!/\([^)]*\)/.test(cur)) {
            // No parentheses at all — append date in parentheses
            document.title = `${cur} (${longDate})`;
          }

          // Update H1: replace 'на сьогодні (DD.MM)' or 'на сьогодні' with 'на D місяця'
          const h1 = document.querySelector('.container > h1');
          if (h1 && h1.firstChild) {
            const text = h1.firstChild.nodeValue || '';
            let updated = text.replace(/на сьогодні\s*\(\d{2}\.\d{2}\)/i, `на ${longDate}`)
              .replace(/на сьогодні/i, `на ${longDate}`);
            // If we are showing tomorrow, we might want to replace "на сьогодні" with "на завтра" or just the date.
            // The regex above handles "на сьогодні" -> "на D місяця".
            // If the text was "Графік відключень на сьогодні ...", it becomes "Графік відключень на D місяця ...".
            if (updated !== text) {
              h1.firstChild.nodeValue = updated;
            }
          }
        }
      } catch (_) { }
    }

    // Inject region affiliation into H1 per template requirements
    try {
      const aff = getRegionAffiliation(data);
      if (aff) {
        const h1 = document.querySelector('.container > h1');
        if (h1) {
          if (mode === 'groups') {
            // groups-template.html — after "всіх групах" (append at the end)
            appendAffilAtEnd(h1, aff);
          } else if (mode === 'emergency') {
            // emergency-template.html — before ':'
            insertAffilBeforeColon(h1, aff);
          } else if (mode === 'full') {
            // full-template.html — first H1 "Графік відключень:" before ':'
            insertAffilBeforeColon(h1, aff);
          } else if (mode === 'week') {
            // week-template.html — H1 "Графік відключень на тиждень:" before ':'
            insertAffilBeforeColon(h1, aff);
          }
        }
      }
    } catch (_) { }

    // For summary/groups modes, do not auto-inject the default badge (we show all groups or custom badge)
    const suppressBadge = (mode === 'summary' || mode === 'groups' || mode === 'day' || !!document.getElementById('dayGrid'));
    if (!suppressBadge) {
      // badge is shown in all templates where an H1 exists
      injectGroupBadgeIfPresent(data, gpvKey);
    }

    const hasToday = !!document.getElementById('today');
    const hasMatrix = !!document.getElementById('matrix');
    const hasDay = !!document.getElementById('dayGrid');

    if (mode === 'full' || (mode === 'auto' && hasToday && hasMatrix)) {
      buildToday(data.preset, data.fact, gpvKey);
      const idx = computeTodayWeekdayIdx(data);
      buildWeek(data.preset, gpvKey, idx);
      injectMetaIfPresent(data);
      return;
    }

    if ((mode === 'emergency' || mode === 'auto') && hasToday) {
      buildToday(data.preset, data.fact, gpvKey);
      // also inject meta hash if element exists
      injectMetaIfPresent(data);
    }

    if ((mode === 'week' || mode === 'auto') && hasMatrix) {
      const idx = computeTodayWeekdayIdx(data);
      buildWeek(data.preset, gpvKey, idx);
      // also inject meta hash if element exists
      injectMetaIfPresent(data);
    }

    if ((mode === 'groups' || mode === 'auto') && hasMatrix) {
      // Pass the determined targetEpoch (if we are in groups mode and calculated it)
      // If mode is auto, we default to today (which is what targetEpoch is init to if not 'tomorrow')
      // But we need to make sure we calculated targetEpoch above.
      // The block above runs `if (mode === 'groups')`.
      // Let's recalculate targetEpoch if needed or scope it better.
      // For safety, let's just re-derive if not set, or move the logic up.
      // Actually, let's just duplicate the simple logic here or assume 'today' if not 'groups' mode.

      const effectiveEpoch = mode === 'groups'
        ? resolveGroupsTargetEpoch(data, dayOption, dayEpochOption)
        : ((data && data.fact && data.fact.today != null) ? Number(data.fact.today) : null);

      const renderGroups = options?.groupsLayout === 'numeric' ? buildGroupsNumeric : buildGroups;
      renderGroups(data.preset, data.fact, effectiveEpoch);
      injectMetaIfPresent(data);
      return;
    }

    if (mode === 'day' || (mode === 'auto' && hasDay)) {
      buildDay(data, data.preset, gpvKey, dayOption, dayEpochOption, addressOption, temporaryOption, highlightCurrentTimeOption);
      injectMetaIfPresent(data);
      return;
    }

    if (mode === 'summary' || (mode === 'auto' && document.querySelector('.summary-card'))) {
      buildSummary(data.preset, data.fact, gpvKey);
      // inject meta hash for summary template if present
      injectMetaIfPresent(data);
    }
  }

  // Export
  window.Schedule = {
    scheduleInit,
    // exposing helpers for potential debugging
    _pickGpvKey: pickGpvKey,
    _computeTodayIdx: computeTodayWeekdayIdx,
    _resolveGroupsTargetEpoch: resolveGroupsTargetEpoch
  };
})();
