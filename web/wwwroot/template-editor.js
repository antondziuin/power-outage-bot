(function (global) {
    'use strict';
    const MAX_BYTES = 256 * 1024;
    const DRAFT_KEY = 'dtek-template-editor-draft-v1';
    const TOKEN_KEY = 'dtek-template-editor-handoff-v1';
    const ASSISTANT_TOKEN_KEY = 'dtek-template-assistant-session-v1';
    const GRANT_KEY = 'dtek-template-editor-grant-v1';
    const TOUR_KEY = 'dtek-template-editor-tour-v1';
    const SAVE_MODE_KEY = 'dtek-template-editor-save-mode-v1';
    const CAPABILITY = /^[A-Za-z0-9_-]{43}$/;
    const COLOR_DEFAULTS = { Background: '#e5e5e7', Panel: '#f8f8f9', Text: '#1d2129', Border: '#d7d8dd', On: '#ffffff', Off: '#182a4a', Maybe: '#d4d6db' };
    const DESIGN_FIELDS = [...Object.keys(COLOR_DEFAULTS), 'Font', 'Size', 'Radius', 'Heading', 'Footer',
        'BodySize', 'Weight', 'LineHeight', 'LetterSpacing', 'FontStyle', 'TextDecoration', 'Align', 'Gap', 'SlotHeight',
        'TableLayout', 'CellContent', 'HourLabels', 'HeaderPosition', 'Corner', 'GroupNames', 'GridColumns', 'HeaderSize',
        'ChangeShape', 'ChangeLine', 'ChangeWidth', 'ChangeFill', 'ChangeAdded', 'ChangeAddedOpacity', 'ChangeRemoved', 'ChangeRemovedOpacity',
        'ChangeChanged', 'ChangeChangedOpacity'];
    // How the marks of a schedule change look. The fields set CSS variables that the bot's change rules read
    // (ScheduleHtmlRenderStyles and schedule-shared.css), so the editor, the preview and the bot draw the same marks.
    const CHANGE_FIELDS = {
        ChangeShape: ['frame', 'line', value => value === 'frame' ? '1' : value === 'line' ? '0' : null],
        ChangeLine: ['line-style', 'solid', value => ['dashed', 'dotted', 'solid', 'none'].includes(value) ? value : null],
        ChangeWidth: ['line-width', '3', value => /^[1-6]$/.test(value) ? value + 'px' : null],
        ChangeFill: ['stripe', 'none', value => ({ hatch: '3px', solid: '8px', none: '0px' })[value] || null],
        ChangeAdded: ['added', '#f97316', value => /^#[a-f0-9]{6}$/i.test(value) ? value : null],
        ChangeRemoved: ['removed', '#16a34a', value => /^#[a-f0-9]{6}$/i.test(value) ? value : null],
        ChangeChanged: ['changed', '#7c3aed', value => /^#[a-f0-9]{6}$/i.test(value) ? value : null],
        ChangeAddedOpacity: ['added-opacity', '40', value => /^(100|[1-9]?[0-9])$/.test(value) ? value + '%' : null],
        ChangeRemovedOpacity: ['removed-opacity', '22', value => /^(100|[1-9]?[0-9])$/.test(value) ? value + '%' : null],
        ChangeChangedOpacity: ['changed-opacity', '30', value => /^(100|[1-9]?[0-9])$/.test(value) ? value + '%' : null]
    };
    // The value a template sets for a change variable, back in the editor's own terms.
    function changeFieldValue(html, name) {
        const [variable, fallback] = CHANGE_FIELDS[name];
        const raw = [...html.matchAll(new RegExp('--schedule-change-' + variable + '\\s*:\\s*([^;}!]+)', 'gi'))].at(-1)?.[1].trim();
        if (!raw) return fallback;
        if (name === 'ChangeShape') return raw === '1' ? 'frame' : 'line';
        if (name === 'ChangeFill') return ({ '3px': 'hatch', '8px': 'solid', '0px': 'none', '0': 'none' })[raw] || fallback;
        if (name === 'ChangeWidth' || name.endsWith('Opacity')) {
            const value = raw.replace(/(?:px|%)$/i, '');
            return CHANGE_FIELDS[name][2](value) === null ? fallback : value;
        }
        return /^#[a-f0-9]{6}$/i.test(raw) ? raw.toLowerCase() : name === 'ChangeLine' ? raw : fallback;
    }
    // Structure of the schedule itself. Each choice is one small stylesheet over the classes the bot
    // emits, so a design keeps working in the bot exactly as it previews here. '' means "as designed".
    const T = '.schedule-table ', BOTH = (suffix, css) => T + suffix + ',.schedule-grid ' + suffix + '{' + css + '}';
    const CORNER_PLAIN = T + '.schedule-corner{background-image:none!important}';
    const CORNER_LINE = 'linear-gradient(27.5deg,rgba(0,0,0,0) 49.5%,rgba(100,116,139,0.55) 50%,rgba(0,0,0,0) 50.5%)';
    const TABLE_CHOICES = {
        CellContent: {
            time: BOTH('.schedule-time', 'display:flex!important') + BOTH('.schedule-icon', 'display:none!important'),
            icons: BOTH('.schedule-time', 'display:none!important') + BOTH('.schedule-icon', 'display:block!important;width:20px!important;height:20px!important'),
            outage: BOTH('.schedule-time', 'display:none!important') + BOTH('.schedule-icon', 'display:block!important;width:20px!important;height:20px!important')
                + BOTH('.schedule-icon-yes', 'display:none!important'),
            both: BOTH('.schedule-time', 'display:flex!important;width:auto!important') + BOTH('.schedule-icon', 'display:block!important;width:18px!important;height:18px!important')
                + BOTH('.schedule-slot', 'gap:6px!important'),
            none: BOTH('.schedule-time', 'display:none!important') + BOTH('.schedule-icon', 'display:none!important')
        },
        HourLabels: {
            // Narrow hour columns: keep five characters inside a 30px cell.
            horizontal: T + '.schedule-hour{writing-mode:horizontal-tb!important;font-size:9px!important;letter-spacing:0!important}',
            vertical: T + '.schedule-hour{writing-mode:vertical-rl!important;text-orientation:mixed!important}' + T + 'thead th{height:55px!important}'
        },
        HeaderPosition: {
            top: T + 'thead{display:table-header-group!important}',
            bottom: T + 'thead{display:table-footer-group!important}'
        },
        Corner: {
            diagonal: T + '.schedule-corner{background-image:' + CORNER_LINE + '!important}'
                + T + '.schedule-corner-labels{display:flex!important;flex-direction:column-reverse!important;justify-content:space-between!important;height:42px!important}'
                + T + '.schedule-corner-separator{display:none!important}' + T + '.schedule-corner-group{display:block!important;text-align:left!important}'
                + T + '.schedule-corner-time{display:block!important;text-align:right!important;text-transform:capitalize!important}',
            inline: CORNER_PLAIN + T + '.schedule-corner-labels{display:inline!important}' + T + '.schedule-corner-separator{display:inline!important}'
                + T + '.schedule-corner-group{display:inline!important}' + T + '.schedule-corner-time{display:inline!important;text-transform:none!important}',
            stacked: CORNER_PLAIN + T + '.schedule-corner-labels{display:flex!important;flex-direction:column-reverse!important;justify-content:center!important;height:auto!important}'
                + T + '.schedule-corner-separator{display:none!important}' + T + '.schedule-corner-group{display:block!important;text-align:center!important}'
                + T + '.schedule-corner-time{display:block!important;text-align:center!important;text-transform:capitalize!important}',
            group: CORNER_PLAIN + T + '.schedule-corner-labels{display:inline!important}' + T + '.schedule-corner-separator{display:none!important}'
                + T + '.schedule-corner-time{display:none!important}' + T + '.schedule-corner-group{display:inline!important}',
            time: CORNER_PLAIN + T + '.schedule-corner-labels{display:inline!important}' + T + '.schedule-corner-separator{display:none!important}'
                + T + '.schedule-corner-group{display:none!important}' + T + '.schedule-corner-time{display:inline!important;text-transform:capitalize!important}',
            empty: CORNER_PLAIN + T + '.schedule-corner-labels{display:none!important}'
        },
        GroupNames: {
            full: T + '.schedule-group-prefix{display:inline!important}',
            short: T + '.schedule-group-prefix{display:none!important}'
        },
        GridColumns: Object.fromEntries([2, 3, 4, 6, 8, 12].map(count =>
            [String(count), '.schedule-grid{grid-template-columns:repeat(' + count + ',minmax(0,1fr))!important}']))
    };
    const TABLE_LAYOUTS = ['standard', 'numeric'];
    const tableStyle = (html, name) =>
        new RegExp('<style\\b[^>]*id=["\']schedule-editor-table-' + name.toLowerCase() + '["\'][^>]*>([\\s\\S]*?)<\\/style>', 'i').exec(html)?.[1] ?? null;
    // "Tidy code" and hand edits reformat the rule; compare its meaning, not its spelling.
    const cssShape = css => css.replace(/\s+/g, '').replace(/;\}/g, '}').toLowerCase();
    const tableChoice = (html, name) => {
        const css = tableStyle(html, name);
        return css === null ? '' : Object.entries(TABLE_CHOICES[name]).find(([, rule]) => cssShape(rule) === cssShape(css))?.[0] || '';
    };
    const escapeHtml = text => String(text).replace(/[&<>"']/g, character => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]);
    const bytes = text => new TextEncoder().encode(text).length;
    const scopeOf = value => value === 'region' ? 'region' : 'address';
    const layoutOf = html => global.ScheduleTemplateCore.layoutOf(html);

    // The last declaration of a rule whose selector ends with `selector`. `skip` leaves out rules written
    // for another kind of schedule (the grid of one address inside a regional design and vice versa).
    function cssProperty(html, selector, names, skip = null) {
        const wanted = selector.toLowerCase().replace(/\s+/g, ' ');
        const rules = [];
        for (const sheet of html.matchAll(/<style\b[^>]*>([\s\S]*?)<\/style>/gi))
            for (const rule of sheet[1].matchAll(/([^{}]+)\{([^{}]*)\}/g))
                if (rule[1].split(',').some(part => {
                    const own = part.trim().toLowerCase().replace(/\s+/g, ' ');
                    // A whole name only: "body" is not the end of "tbody".
                    return own.endsWith(wanted) && !/[\w-]/.test(own.charAt(own.length - wanted.length - 1)) && !(skip && skip.test(own));
                })) rules.push(rule[2]);
        for (const declarations of rules.reverse()) {
            for (const declaration of declarations.split(';').reverse()) {
                const colon = declaration.indexOf(':');
                if (colon >= 0 && names.includes(declaration.slice(0, colon).trim().toLowerCase()))
                    return declaration.slice(colon + 1).replace(/\s*!important\s*$/i, '').trim();
            }
        }
        return null;
    }

    function colorValue(html, raw, depth = 0) {
        if (!raw || depth > 8) return null;
        const variable = /^var\(\s*(--[a-z0-9-]+)\s*(?:,\s*(.+))?\)$/i.exec(raw);
        if (variable) return colorValue(html, cssProperty(html, 'body', [variable[1]]) || cssProperty(html, ':root', [variable[1]]) || variable[2], depth + 1);
        if (/^#[a-f0-9]{3}$/i.test(raw)) return '#' + [...raw.slice(1)].map(value => value + value).join('');
        if (/^#[a-f0-9]{6}$/i.test(raw)) return raw;
        const context = global.document.createElement('canvas').getContext?.('2d');
        if (context && global.CSS?.supports?.('color', raw)) {
            context.fillStyle = raw;
            if (/^#[a-f0-9]{6}$/i.test(context.fillStyle)) return context.fillStyle;
        }
        const rgb = /^rgba?\(\s*([\d.]+)(%)?\s*[, ]\s*([\d.]+)(%)?\s*[, ]\s*([\d.]+)(%)?(?:\s*[,/]\s*[\d.]+%?)?\s*\)$/i.exec(raw);
        return rgb ? '#' + [1, 3, 5].map(index => Math.min(255, Math.max(0, Math.round(Number(rgb[index]) * (rgb[index + 1] ? 2.55 : 1)))).toString(16).padStart(2, '0')).join('') : null;
    }

    function foreground(html, raw) {
        const color = colorValue(html, raw) || '#ffffff';
        const rgb = [1, 3, 5].map(offset => parseInt(color.slice(offset, offset + 2), 16) / 255)
            .map(channel => channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4);
        return rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722 > 0.179 ? '#1d2129' : '#ffffff';
    }

    function withStyle(html, name, css) {
        const id = 'schedule-editor-' + name;
        const style = '<style id="' + id + '">' + css + '</style>';
        const pattern = new RegExp('<style\\b[^>]*id=["\']' + id + '["\'][^>]*>[\\s\\S]*?<\\/style>', 'i');
        if (pattern.test(html)) html = html.replace(pattern, '');
        return /<\/head>/i.test(html) ? html.replace(/<\/head>/i, () => style + '</head>')
            : html.replace(/(<html\b[^>]*>)/i, tag => tag + '<head>' + style + '</head>');
    }

    function withoutStyle(html, name) {
        return html.replace(new RegExp('<style\\b[^>]*id=["\']schedule-editor-' + name + '["\'][^>]*>[\\s\\S]*?<\\/style>', 'i'), '');
    }

    // Half-hour cells are painted from the two state colours on either side.
    function withSplits(html) {
        const defaults = { yes: '#ffffff', no: '#182a4a', maybe: '#d4d6db' };
        const colors = Object.fromEntries(Object.entries(defaults).map(([key, fallback]) => [key,
            cssProperty(html, '.schedule-state-' + key, ['background', 'background-color']) || cssProperty(html, '.legend-' + key, ['background', 'background-color']) || fallback]));
        let css = '';
        for (const [split, left, right] of [['first', 'no', 'yes'], ['second', 'yes', 'no'], ['mfirst', 'maybe', 'yes'], ['msecond', 'yes', 'maybe'], ['nmfirst', 'no', 'maybe'], ['nmsecond', 'maybe', 'no']])
            css += '.schedule-state-' + split + '{background:linear-gradient(90deg,' + colors[left] + ' 0 50%,' + colors[right] + ' 50% 100%)!important}'
                + '.schedule-state-' + split + ' .schedule-time-half-left{color:' + foreground(html, colors[left]) + '!important}'
                + '.schedule-state-' + split + ' .schedule-time-half-right{color:' + foreground(html, colors[right]) + '!important}';
        return withStyle(html, 'splits', css);
    }

    // The style block each design field writes; removing it returns the field to the design's own value.
    const FIELD_STYLES = { Background: 'background', Panel: 'panel', Text: 'text', Border: 'border', On: 'state-yes', Off: 'state-no', Maybe: 'state-maybe',
        Font: 'font', Size: 'size', Radius: 'radius', BodySize: 'bodysize', Weight: 'weight', LineHeight: 'lineheight', LetterSpacing: 'letterspacing',
        FontStyle: 'fontstyle', TextDecoration: 'textdecoration', Align: 'align', Gap: 'gap', SlotHeight: 'slotheight', HeaderSize: 'headersize',
        ...Object.fromEntries(Object.entries(CHANGE_FIELDS).map(([name, [variable]]) => [name, 'change-' + variable])) };
    function resetDesign(source, name) {
        if (!Object.hasOwn(FIELD_STYLES, name)) throw new Error('Це поле не можна скинути.');
        let html = withoutStyle(global.ScheduleTemplateCore.normalize(source), FIELD_STYLES[name]);
        if (!['On', 'Off', 'Maybe'].includes(name)) return html;
        const custom = ['yes', 'no', 'maybe'].some(state => new RegExp('id=["\']schedule-editor-state-' + state + '["\']', 'i').test(html));
        return custom ? withSplits(html) : withoutStyle(html, 'splits');
    }

    function alterDesign(source, name, value) {
        // Text fields may contain a temporarily invalid placeholder while the user edits it.
        // Render and download still validate the entire resulting document.
        let html = typeof source === 'string' && ['Heading', 'Footer'].includes(name)
            ? source : global.ScheduleTemplateCore.normalize(source);
        if (name === 'Heading') return /<h1\b/i.test(html)
            ? html.replace(/(<h1\b[^>]*>)[\s\S]*?<\/h1>/i, (_, tag) => tag + escapeHtml(value.slice(0, 120)) + '</h1>')
            : html.replace(/(<main\b[^>]*>)/i, tag => tag + '<h1>' + escapeHtml(value.slice(0, 120)) + '</h1>');
        if (name === 'Footer') {
            const footer = '<p id="schedule-builder-footer">' + escapeHtml(value.slice(0, 200)) + '</p>';
            return /<p\b[^>]*id=["']schedule-builder-footer["']/i.test(html)
                ? html.replace(/<p\b[^>]*id=["']schedule-builder-footer["'][^>]*>[\s\S]*?<\/p>/i, () => footer)
                : /<\/main>/i.test(html) ? html.replace(/<\/main>/i, () => footer + '</main>') : html.replace(/<\/body>/i, () => footer + '</body>');
        }
        if (name === 'TableLayout') {
            if (value === '') return html;
            if (!TABLE_LAYOUTS.includes(value) || !TABLE_LAYOUTS.includes(layoutOf(html))) throw new Error('Розміщення таблиці можна змінити лише в табличному дизайні.');
            if (value === layoutOf(html)) return html;
            html = /<body\b[^>]*data-schedule-layout\s*=/i.test(html)
                ? html.replace(/(<body\b[^>]*\sdata-schedule-layout\s*=\s*)(?:"[a-z]+"|'[a-z]+'|[a-z]+(?=\s|>))/i, (_, before) => before + '"' + value + '"')
                : html.replace(/<body\b/i, () => '<body data-schedule-layout="' + value + '"');
            // With hours in rows the hour is written in the cell itself; do not leave the table without hours.
            // This is a separate, temporary rule: turning the table back restores the user's own cell choice.
            html = withoutStyle(html, 'table-autotime');
            if (value === 'numeric' && /^none/i.test(cssProperty(html, T + '.schedule-time', ['display']) || ''))
                html = withStyle(html, 'table-autotime', TABLE_CHOICES.CellContent.both);
            return html;
        }
        if (Object.hasOwn(CHANGE_FIELDS, name)) {
            const [variable, , css] = CHANGE_FIELDS[name];
            const declared = css(String(value).trim().toLowerCase());
            if (declared === null) throw new Error('Перевірте вигляд позначок змін: лінія, товщина 1–6 px, заливка, колір і прозорість 0–100 %.');
            let declarations = '--schedule-change-' + variable + ':' + declared;
            if (name === 'ChangeLine') {
                declarations += ';--schedule-change-radial-dasharray:' + ({ dashed: '3 2', dotted: '1 2', solid: 'none', none: 'none' })[declared];
                if (declared === 'none') declarations += ';--schedule-change-radial-line-width:0px';
            }
            return withStyle(html, 'change-' + variable, 'body{' + declarations + '}');
        }
        if (Object.hasOwn(TABLE_CHOICES, name)) {
            if (value !== '' && !Object.hasOwn(TABLE_CHOICES[name], value)) throw new Error('Оберіть вигляд таблиці зі списку.');
            if (name === 'CellContent') html = withoutStyle(html, 'table-autotime');
            return value === '' ? withoutStyle(html, 'table-' + name.toLowerCase()) : withStyle(html, 'table-' + name.toLowerCase(), TABLE_CHOICES[name][value]);
        }
        if (Object.hasOwn(COLOR_DEFAULTS, name) && !/^#[a-f0-9]{6}$/i.test(value)) throw new Error('Перевірте колір.');
        // An emptied field means "as designed"; it must not write a declaration without a value.
        if (name === 'Radius' && String(value).trim() === '') return withoutStyle(html, 'radius');
        if (['Size', 'Radius'].includes(name) && (!Number.isInteger(Number(value)) || Number(value) < (name === 'Size' ? 8 : 0) || Number(value) > (name === 'Size' ? 120 : 24)))
            throw new Error('Розмір часу: 8–120. Заокруглення: 0–24.');
        if (['BodySize', 'LineHeight', 'LetterSpacing'].includes(name)) {
            const [min, max] = ({ BodySize: [8, 120], LineHeight: [0.5, 4], LetterSpacing: [-5, 30] })[name];
            if (String(value).trim() === '' || !Number.isFinite(Number(value)) || Number(value) < min || Number(value) > max
                || name === 'BodySize' && !Number.isInteger(Number(value))) throw new Error('Перевірте параметри шрифту.');
            value = String(Number(value));
        }
        if (name === 'HeaderSize') {
            if (String(value).trim() === '') return withoutStyle(html, 'headersize');
            if (!Number.isInteger(Number(value)) || Number(value) < 6 || Number(value) > 60) throw new Error('Розмір шапки й назв груп: 6–60.');
            // Stronger than the page-wide font size and the "hour labels" choice, and it reaches the
            // spans inside a header cell, so the whole header keeps this size.
            const header = '.schedule-table.schedule-table th';
            return withStyle(html, 'headersize', header + ',' + header + ' *{font-size:' + Number(value) + 'px!important}');
        }
        if (name === 'Gap' || name === 'SlotHeight') {
            // An emptied field returns to the design's own value.
            if (String(value).trim() === '') return withoutStyle(html, name.toLowerCase());
            const [min, max] = name === 'Gap' ? [0, 100] : [12, 300];
            if (!Number.isInteger(Number(value)) || Number(value) < min || Number(value) > max)
                throw new Error(name === 'Gap' ? 'Відстань між клітинками: 0–100.' : 'Висота клітинок: 12–300.');
            value = String(Number(value));
        }
        const choices = { Weight: ['100', '200', '300', '400', '500', '600', '700', '800', '900'], FontStyle: ['normal', 'italic'],
            TextDecoration: ['none', 'underline'], Align: ['left', 'center', 'right'] };
        if (choices[name] && !choices[name].includes(value)) throw new Error('Оберіть параметр шрифту зі списку.');
        if (name === 'Text') html = html.replace(/<style\b[^>]*id=["']schedule-canvas-global-color["'][^>]*>[\s\S]*?<\/style>/i, '');
        const rules = {
            Background: 'body{background:' + value + '!important}',
            // Where cards are separate .panel blocks inside <main>, the space between them keeps the page colour.
            Panel: (/class\s*=\s*["'](?:[^"']*\s)?panel(?:\s[^"']*)?["']/i.test(html) ? '' : 'main,') + '.sheet,.page,.panel{background:' + value + '!important}body{--radial-panel:' + value + '}',
            Text: 'body,h1,h2,h3,.schedule-table th{color:' + value + '!important}body{--radial-label:' + value + '}',
            // Table designs without slot borders draw their grid on the cells themselves.
            Border: 'body .schedule-slot,body .schedule-interval,body .legend-swatch,body .timeline-track,body .hour-track,'
                + 'body .schedule-table th,body .schedule-table td{border-color:' + value + '!important}',
            Size: '.schedule-time,.hour-label,.interval-range,.radial-hour-label,.timeline-axis{font-size:' + value + 'px!important}',
            Radius: '.schedule-slot,.schedule-interval,.timeline-track,.hour-track{border-radius:' + value + 'px!important}',
            BodySize: 'body,body *{font-size:' + value + 'px!important}',
            Weight: 'body,body *{font-weight:' + value + '!important}',
            LineHeight: 'body,body *{line-height:' + value + '!important}',
            LetterSpacing: 'body,body *{letter-spacing:' + value + 'px!important}',
            FontStyle: 'body,body *{font-style:' + value + '!important}',
            TextDecoration: 'body,body *{text-decoration:' + value + '!important}',
            // The two halves of a half-hour cell meet in the middle whatever the page alignment is.
            Align: 'body,body *{text-align:' + value + '!important}.schedule-time-half-left{text-align:right!important}.schedule-time-half-right{text-align:left!important}',
            Gap: '.schedule-grid,.schedule-mosaic,.daypart-grid,.schedule-intervals,.timeline-hours{gap:' + value + 'px!important}'
                + '.schedule-table{border-spacing:' + value + 'px!important;border-collapse:separate!important}',
            SlotHeight: '.schedule-slot,.schedule-interval{height:' + value + 'px!important;min-height:0!important}'
        };
        if (name === 'Font') {
            const font = ({ system: 'Segoe UI,Arial,sans-serif', arial: 'Arial,sans-serif', verdana: 'Verdana,sans-serif',
                georgia: 'Georgia,serif', courier: 'Courier New,monospace', monospace: 'Courier New,monospace' })[value];
            if (!font) throw new Error('Оберіть шрифт зі списку.');
            return withStyle(html, 'font', 'body,body *{font-family:' + font + '!important}');
        }
        if (['On', 'Off', 'Maybe'].includes(name)) {
            const state = ({ On: 'yes', Off: 'no', Maybe: 'maybe' })[name];
            // The palette replaces this state's explicit inspector colour, including
            // its stronger two-class selector; other states and typography stay intact.
            html = html.replace(new RegExp('<style\\b[^>]*\\bid=["\']schedule-canvas-(?:schedule-slot|schedule-interval|schedule-segment|radial-segment)-'
                + state + '-backgroundcolor["\'][^>]*>[\\s\\S]*?<\\/style>', 'gi'), '');
            html = html.replace(new RegExp('<style\\b[^>]*\\bid=["\']schedule-canvas-radial-palette-radial-segment-'
                + state + '["\'][^>]*>[\\s\\S]*?<\\/style>', 'gi'), '');
            // The legend of every built-in design, so it never contradicts the cells.
            html = withStyle(html, 'state-' + state, '.schedule-state-' + state + ',.legend-' + state + ',.legend-box-' + state + ',.day-legend-dot.is-' + state
                + '{background:' + value + '!important;color:' + foreground(html, value) + '!important;border-color:' + value + '!important}'
                // An outage icon keeps contrast with the chosen colour instead of its fixed black or grey.
                + (state === 'yes' ? '' : '.schedule-state-' + state + ' .schedule-icon,.legend-box-' + state + ' .schedule-legend-icon{color:' + foreground(html, value) + '!important}')
                + 'body{--radial-' + state + ':' + value + '}');
            return withSplits(html);
        }
        return rules[name] ? withStyle(html, name.toLowerCase(), rules[name]) : html;
    }

    function create(options = {}) {
        const document = options.document || global.document;
        const request = options.fetch || global.fetch.bind(global);
        const core = options.core || global.ScheduleTemplateCore;
        const $ = id => document.getElementById(id);
        const state = { apiBase: '/api', scope: 'address', scopeLocked: false, sourceScope: 'address', catalog: new Map(), defaultCss: '', source: '', baseline: '', presetId: '', revision: 0,
            catalogRevision: 0, downloadRevision: 0, valid: false, importPending: false, savedDraft: null, native: null, timer: null,
            hasDocument: false, acceptedVersion: 0, past: [], future: [], historyGroup: null, historyAt: 0, assistantToken: '', grant: '', previewMeta: null, regionGroups: null, applying: false, botSource: null };
        let assistant = null, gptAssistant = null, canvasEditor = null, properties = null, codeEditor = null, revealed = null, elementsNavigator = null;
        let inspectorView = 'elements', inspectorOpen = false, selectingFromList = false;
        // The same message appears next to the code, where the eyes are while typing HTML.
        const status = (message, error = false) => {
            for (const id of ['editorStatus', 'codeStatus']) { $(id).textContent = message; $(id).className = 'editor-status' + (error ? ' error' : ''); }
        };
        const HISTORY_DEPTH = 200, HISTORY_CHARACTERS = 16 * 1024 * 1024;
        function captureCanvasState() {
            try { return state.source.trim() ? canvasEditor?.captureState?.() || null : null; }
            catch { return null; } // Invalid/empty code is still an undoable document state.
        }
        const capture = (canvasState = captureCanvasState()) => ({ source: state.source, scope: state.sourceScope,
            baseline: state.baseline, acceptedVersion: state.acceptedVersion, presetId: state.presetId, native: state.native, canvasState });
        function syncHistory() {
            $('undoEdit').disabled = !state.past.length || state.importPending;
            $('redoEdit').disabled = !state.future.length || state.importPending;
        }
        function remember(group, previousCanvasState) {
            // A catalogue can change scope before its replacement source is installed. The
            // old document must not become an undo entry belonging to the new scope.
            if (state.sourceScope !== state.scope) { state.future = []; state.historyGroup = null; return; }
            const now = Date.now();
            if (!group || group !== state.historyGroup || now - state.historyAt > 750) {
                state.past.push(capture(previousCanvasState));
                // Deep enough for a long editing session; the size budget keeps very large
                // templates (up to 256 KiB each) from holding hundreds of megabytes.
                let size = state.past.reduce((total, entry) => total + entry.source.length, 0);
                while (state.past.length > 1 && (state.past.length > HISTORY_DEPTH || size > HISTORY_CHARACTERS))
                    size -= state.past.shift().source.length;
            }
            state.future = [];
            state.historyGroup = group || null; state.historyAt = now;
        }
        function travelHistory(redo = false) {
            if (state.importPending) return;
            const from = redo ? state.future : state.past;
            if (!from.length) return;
            if (from[from.length - 1].scope !== state.scope) { from.length = 0; syncHistory(); return; }
            (redo ? state.past : state.future).push(capture());
            const entry = from.pop();
            state.historyGroup = null;
            // Undo can cross an acknowledged save. It changes the document, never
            // the bot's last accepted reset point.
            state.baseline = entry.acceptedVersion === state.acceptedVersion ? entry.baseline : state.botSource ?? entry.baseline;
            setSource(entry.source, { presetId: entry.presetId, native: entry.native, recordHistory: false,
                restoreCanvasState: entry.canvasState, newLineage: !entry.canvasState });
            if (state.catalog.has(entry.presetId)) $('preset').value = entry.presetId;
            if (!state.valid && $('codePanel').hidden) setTab(true);
        }
        let draftKey = DRAFT_KEY, pending = null, draftFailed = false;
        // The grant is a bearer credential. Only a one-way fingerprint may enter local storage.
        async function selectBoundStorage(grant) {
            draftKey = null;
            try {
                const digest = await global.crypto.subtle.digest('SHA-256', new TextEncoder().encode(grant));
                draftKey = DRAFT_KEY + ':bot:' + Array.from(new Uint8Array(digest), b => b.toString(16).padStart(2, '0')).join('');
                const saved = JSON.parse(global.sessionStorage?.getItem(draftKey + ':pending') || 'null');
                if (saved && typeof saved.id === 'string' && /^[a-zA-Z0-9_-]{1,64}$/.test(saved.id) && typeof saved.sent === 'string'
                    && bytes(saved.sent) <= MAX_BYTES) pending = saved;
            } catch { /* Without Web Crypto or storage, keep changes in this page only. */ }
        }
        function setPending(value) {
            pending = value;
            if (!draftKey || draftKey === DRAFT_KEY) return;
            try {
                if (pending) global.sessionStorage?.setItem(draftKey + ':pending', JSON.stringify(pending));
                else global.sessionStorage?.removeItem(draftKey + ':pending');
            } catch { /* The in-memory status check still works. */ }
        }
        const readLocalDraft = (key = draftKey) => {
            if (!key) return null;
            try {
                const draft = JSON.parse(global.localStorage?.getItem(key) || 'null');
                return draft?.version === 1 && typeof draft.html === 'string' && bytes(draft.html) <= MAX_BYTES
                    && typeof draft.baseline === 'string' && bytes(draft.baseline) <= MAX_BYTES
                    && ['address', 'region'].includes(draft.scope) ? draft : null;
            } catch { return null; }
        };
        const persist = () => {
            try {
                if (!draftKey || bytes(state.source) > MAX_BYTES) throw new Error();
                const previous = draftKey === DRAFT_KEY && readLocalDraft();
                if (previous && previous.scope !== state.scope)
                    global.localStorage.setItem(DRAFT_KEY + ':' + previous.scope, JSON.stringify(previous));
                global.localStorage.setItem(draftKey, JSON.stringify({ version: 1, html: state.source, baseline: state.baseline, scope: state.scope, presetId: state.presetId }));
                draftFailed = false;
                // Only a local copy: saving into the bot is the separate button beside this note.
                $('draftStatus').textContent = 'Чернетка в браузері ✓';
            } catch { draftFailed = true; $('draftStatus').textContent = 'Чернетку не збережено. Збережіть HTML перед виходом.'; }
        };

        const invalidNumbers = new Map();
        function clearNumberError(input) {
            if (invalidNumbers.delete(input)) input.removeAttribute?.('aria-invalid');
        }
        function syncFields() {
            for (const input of invalidNumbers.keys()) clearNumberError(input);
            for (const [name, value] of Object.entries(COLOR_DEFAULTS)) $('design' + name).value = value;
            $('designFont').value = 'system'; $('designSize').value = '15'; $('designRadius').value = '8';
            $('designBodySize').value = '16'; $('designWeight').value = '400'; $('designLineHeight').value = '1.4';
            $('designLetterSpacing').value = '0'; $('designFontStyle').value = 'normal';
            $('designTextDecoration').value = 'none'; $('designAlign').value = 'left';
            const html = state.source;
            const pixels = raw => /^([0-9]+)px/.exec(raw || '')?.[1] || '';
            // Read the rules of the schedule this scope draws, not those written for the other one.
            const regional = state.scope === 'region', other = regional ? /\.schedule-grid\b/ : /\.schedule-table\b|\.schedule-regional\b/;
            const gaps = [cssProperty(html, '.schedule-grid', ['gap']), cssProperty(html, '.schedule-table', ['border-spacing'])];
            $('designGap').value = pixels(regional ? gaps[1] || gaps[0] : gaps[0] || gaps[1]);
            $('designSlotHeight').value = pixels(cssProperty(html, '.schedule-slot', ['height'], other));
            for (const [name, selectors, names] of [['Background', ['body.day-template', 'body.day-groups-template', 'body'], ['background', 'background-color']], ['Panel', ['.sheet', '.page', '.panel'], ['background', 'background-color']],
                ['Text', ['body.day-template', 'body.day-groups-template', 'body'], ['color']], ['Border', ['.schedule-slot', '.legend-swatch'], ['border-color']],
                ['On', ['.schedule-state-yes', '.legend-yes'], ['background', 'background-color']], ['Off', ['.schedule-state-no', '.legend-no'], ['background', 'background-color']], ['Maybe', ['.schedule-state-maybe', '.legend-maybe'], ['background', 'background-color']]]) {
                const color = selectors.map(selector => colorValue(html, cssProperty(html, selector, names))).find(Boolean);
                if (color) $('design' + name).value = color;
            }
            const border = cssProperty(html, '.schedule-slot', ['border'])?.match(/#[a-f0-9]{6}/i)?.[0];
            if (border && !cssProperty(html, '.schedule-slot', ['border-color'])) $('designBorder').value = border;
            const size = ['.schedule-time', '.interval-range', '.radial-hour-label', '.hour-label'].map(selector => cssProperty(html, selector, ['font-size'], other)).find(Boolean)?.match(/^([0-9]+)px/);
            const radius = cssProperty(html, '.schedule-slot', ['border-radius'], other)?.match(/^([0-9]+)px/);
            if (size) $('designSize').value = size[1];
            if (radius) $('designRadius').value = radius[1];
            const font = cssProperty(html, 'body', ['font-family'])?.toLowerCase() || '';
            $('designFont').value = font.includes('verdana') ? 'verdana' : font.includes('georgia') ? 'georgia'
                : font.includes('courier') || font.includes('monospace') ? 'courier' : /^['"]?arial/i.test(font) ? 'arial' : 'system';
            for (const [name, property] of Object.entries({ BodySize: 'font-size', Weight: 'font-weight', LineHeight: 'line-height',
                LetterSpacing: 'letter-spacing', FontStyle: 'font-style', TextDecoration: 'text-decoration', Align: 'text-align' })) {
                const raw = cssProperty(html, 'body', [property]);
                if (!raw) continue;
                const numeric = ['BodySize', 'LineHeight', 'LetterSpacing'].includes(name);
                if (numeric && Number.isFinite(parseFloat(raw))) $('design' + name).value = String(parseFloat(raw));
                else if (!numeric) $('design' + name).value = name === 'TextDecoration' ? raw.includes('underline') ? 'underline' : 'none' : raw;
            }
            // Table structure: which choices apply depends on the kind of schedule the design draws.
            const layout = layoutOf(html), table = state.scope === 'region' && TABLE_LAYOUTS.includes(layout);
            const grid = state.scope !== 'region' && TABLE_LAYOUTS.includes(layout);
            $('designTableLayout').value = table ? layout : '';
            for (const name of Object.keys(TABLE_CHOICES)) $('design' + name).value = tableChoice(html, name);
            // While the table is turned, the hour is shown in the cells whatever the design said.
            if (tableStyle(html, 'autotime') !== null) $('designCellContent').value = 'both';
            $('designTableLayout').disabled = $('designHeaderPosition').disabled = !table;
            $('designHourLabels').disabled = $('designCorner').disabled = $('designGroupNames').disabled = !table || layout !== 'standard';
            $('designCellContent').disabled = !table && !grid;
            $('designGridColumns').disabled = !grid;
            $('designHeaderSize').disabled = !table;
            $('designHeaderSize').value = /id=["']schedule-editor-headersize["'][^>]*>[^<]*?font-size:\s*([0-9]+)px/i.exec(html)?.[1] || '';
            $('tableHint').hidden = table || grid;
            for (const name of Object.keys(CHANGE_FIELDS)) $('design' + name).value = changeFieldValue(html, name);
            const radial = layoutOf(html) === 'radial';
            for (const name of ['ChangeShape', 'ChangeFill', 'ChangeAddedOpacity', 'ChangeRemovedOpacity', 'ChangeChangedOpacity'])
                $('design' + name).disabled = radial;
            $('radialChangeHint').hidden = !radial;
            $('designBorder').disabled = $('designRadius').disabled = $('designGap').disabled = $('designSlotHeight').disabled = radial;
            $('shapeHint').hidden = !radial;
            if (typeof DOMParser !== 'undefined') {
                const doc = new DOMParser().parseFromString(html, 'text/html');
                $('designHeading').value = doc.querySelector('h1')?.textContent || '';
                $('designFooter').value = doc.getElementById('schedule-builder-footer')?.textContent || '';
            }
        }

        // The example draws the groups of the bound region; the toolbar can try any other number.
        function previewMeta(scope = state.scope) {
            const base = state.previewMeta || { groupKey: 'GPV1.1', groupLabel: 'Група 1.1', addressLabel: 'Приклад адреси' };
            const chosen = Number($('previewGroups').value) || 0;
            const groupKeys = chosen ? Array.from({ length: chosen }, (_, index) => 'GPV' + (Math.floor(index / 2) + 1) + '.' + (index % 2 + 1))
                : state.regionGroups || undefined;
            return { ...base, isAllGroupsSubscription: scope === 'region', groupKeys };
        }
        let previewExpanded = false, returnControl = null, previousScroll = 0, previousZoom = 'fit';
        const syncZoomButton = () => {
            const actual = $('previewZoom').value === '1';
            const button = $('toggleActualSize');
            button.setAttribute('aria-pressed', String(actual));
            button.textContent = actual ? 'Умістити' : '100 %';
            button.title = actual ? 'За шириною екрана' : 'Справжній розмір';
            button.setAttribute('aria-label', actual ? 'Умістити за шириною' : '100 % — справжній розмір');
        };
        function expandPreview(expand) {
            if (expand === previewExpanded) return;
            if (expand) {
                previousScroll = global.scrollY || 0;
                previousZoom = $('previewZoom').value;
                returnControl = document.activeElement;
                canvasEditor?.clear();
            }
            previewExpanded = expand;
            if (expand && phoneInspector()) $('previewZoom').value = '1';
            else if (!expand) $('previewZoom').value = previousZoom;
            syncZoomButton();
            closeInspector();
            $('previewOptions').open = false;
            const control = $('expandPreview');
            control.title = expand ? 'Згорнути приклад' : 'Розгорнути приклад';
            control.setAttribute('aria-label', control.title);
            control.setAttribute('aria-pressed', String(expand));
            document.body.classList?.toggle('preview-expanded', expand);
            $('previewCanvas').inert = expand;
            if (state.source) render();
            $('previewViewport').scrollTo?.(0, 0);
            global.scrollTo?.(0, expand ? 0 : previousScroll);
            const target = !expand && returnControl?.isConnected ? returnControl : control;
            target.focus?.({ preventScroll: true });
        }
        function startViewControls() {
            const preview = $('previewOptions');
            const review = $('reviewDesign');
            if (typeof global.IntersectionObserver === 'function') {
                new global.IntersectionObserver(([entry]) => {
                    if (!previewExpanded) review.hidden = entry.isIntersecting || entry.boundingClientRect.bottom > 0;
                }, { rootMargin: '-60px 0px 0px' }).observe($('previewViewport'));
            }
            review.addEventListener('click', () => expandPreview(true));
            $('toggleActualSize').addEventListener('click', () => {
                const zoom = $('previewZoom');
                zoom.value = zoom.value === '1' ? 'fit' : '1';
                zoom.dispatchEvent(new Event('change'));
            });
            $('expandPreview').addEventListener('click', () => expandPreview(!previewExpanded));
            for (const event of ['click', 'focusin']) document.addEventListener(event, e => {
                if (preview.open && !preview.contains?.(e.target)) preview.open = false;
            });
        }
        function syncPreviewGroups() {
            $('previewGroups').disabled = state.scope !== 'region';
            // One address has no groups to count; the control only takes room there.
            $('previewGroupsControl').hidden = state.scope !== 'region';
            $('previewGroupsAuto').textContent = state.regionGroups ? 'Як у регіоні (' + state.regionGroups.length + ')' : 'Типово (12)';
        }

        let syncPalettes = null;
        function initPalettes() {
            syncPalettes = global.ScheduleTemplateWizard?.mountPalettes?.({
                document, root: $('editorPalettes'), read: key => $('design' + key).value,
                apply: palette => {
                    if (!state.valid || state.importPending) return;
                    designBatch(palette);
                    const box = $('previewViewport').getBoundingClientRect?.();
                    if (phoneInspector() && box && box.bottom < 90) $('previewTitle').scrollIntoView?.({ block: 'start' });
                }
            });
            syncPalettes?.(!state.valid || state.importPending);
        }

        function syncFileActions(disabled = !state.valid || state.importPending) {
            syncPalettes?.(disabled);
            for (const id of ['downloadHtml', 'copyHtml', 'saveFile']) $(id).disabled = disabled;
        }

        // The phone wizard covers the canvas. Show a second, inert, sandboxed thumbnail
        // using the same validated source, demo data and CSS instead of a static illustration.
        function renderGuide() {
            const container = $('guidePreview');
            container.hidden = !narrow() || $('helperDrawer').hidden || $('editorGuide').hidden || !state.valid;
            if (container.hidden || !container.clientWidth) return;
            const html = core.preview(core.normalize(state.source), {
                subscriptionMeta: previewMeta(), defaultCss: state.defaultCss,
                sampleSplits: $('previewSplits').checked, sampleChanges: $('previewChanges').checked,
                showChangeIntervals: $('previewChangeIntervals')?.checked === true
            });
            const h = state.measuredHeight || 1050;
            const zoom = Math.min(container.clientWidth / 1120, Math.max(115, global.innerHeight * .24) / h);
            const frame = core.updatePreview($('guideFrame'), html, { width:1120, height:Math.max(h, state.previewHeight || 1050),
                scale:zoom, availableWidth:container.clientWidth });
            if (frame?.parentElement) frame.parentElement.style.height = Math.ceil(h * zoom) + 'px';
        }

        function render() {
            try {
                const html = core.normalize(state.source);
                const frame = $('templatePreview');
                if ($('previewIntervalsOption')) $('previewIntervalsOption').hidden = !$('previewChanges').checked;
                const rendered = core.preview(canvasEditor ? canvasEditor.prepare(html) : html, {
                    subscriptionMeta: previewMeta(), defaultCss: state.defaultCss,
                    sampleSplits: $('previewSplits').checked === true, sampleChanges: $('previewChanges').checked === true,
                    showChangeIntervals: $('previewChangeIntervals')?.checked === true });
                const width = 1120;
                const layout = layoutOf(html);
                const height = state.scope === 'region' ? ({ radial: 2300, mosaic: 1950, agenda: 2100, clean: 1960, timeline: 1500, standard: 1000 })[layout] || 1500
                    : ({ radial: 1400, mosaic: 1100, agenda: 1250, clean: 460, timeline: 900 })[layout] || 1050;
                const available = Math.max(1, ($('previewViewport').clientWidth || 600) - 2);
                const sizing = { width, height, availableWidth: available, scale: $('previewZoom').value === '1' ? 1 : 'fit' };
                // A short design leaves an empty page below it. Only the visible canvas is trimmed: the frame keeps
                // the bot's viewport height, so a design sized in vh still lays out as in the image. Every preview
                // update first restores the full height, so the last trim is applied again in the same task,
                // before the page paints; otherwise the canvas would jump on each edit, zoom or resize.
                const trim = current => {
                    const canvas = current?.parentElement, used = state.canvasHeight;
                    if (!canvas?.style || !used || used >= height) return;
                    const zoom = sizing.scale === 'fit' ? Math.min(1, sizing.availableWidth / width) : Number(sizing.scale) || 1;
                    // The floating toolbar fits inside the canvas. Only the resize handles need extra room.
                    canvas.style.height = Math.ceil(used * zoom) + 6 + 'px';
                };
                trim(core.updatePreview(frame, rendered, { ...sizing, sameOrigin: Boolean(canvasEditor),
                    onReady: current => {
                        if (canvasEditor && current?.contentDocument) {
                            const child = current.contentDocument;
                            const measured = Math.ceil(Math.max(child.body?.scrollHeight || 0, child.documentElement?.scrollHeight || 0));
                            if (measured > height + 1) core.fitPreview(current, { ...sizing, height: Math.min(32768, measured + 8) });
                            // The size the bot crops to, framed by a dashed line on the canvas.
                            const box = (child.querySelector('[data-schedule-container]') || child.body)?.getBoundingClientRect?.();
                            if ($('imageSize')) $('imageSize').textContent = box?.width ? Math.round(box.width) + ' × ' + Math.round(box.height) + ' px' : '';
                            const used = Math.ceil(Math.max(child.body?.getBoundingClientRect?.().bottom || 0, box?.bottom || 0) + 8);
                            state.measuredHeight = Math.min(32768, used);
                            state.previewHeight = height;
                            state.canvasHeight = measured <= height + 1 && used < height ? used : 0;
                            trim(current);
                        }
                        canvasEditor?.refresh();
                        elementsNavigator?.render();
                        // The canvas may have just changed size under an open tour step.
                        queueTourPlacement();
                        renderGuide();
                    } }));
                state.valid = true;
                status('');
                return html;
            } catch (error) {
                state.valid = false;
                core.cancelPreview?.($('templatePreview'));
                status(error.message + ' Останній коректний приклад залишається на екрані.', true);
                return null;
            } finally {
                syncFileActions();
                syncApplyButton();
                syncHistory(); assistant?.refresh(); gptAssistant?.refresh();
            }
        }

        function setSource(html, { baseline = false, persistDraft = true, presetId = state.presetId, native = null,
            recordHistory = true, historyGroup = null, syncControls = true, canvasEdit = false,
            previousCanvasState, restoreCanvasState = null, newLineage = !canvasEdit } = {}) {
            if (!canvasEdit) { canvasEditor?.cancelGesture?.(); elementsNavigator?.cancelGesture(); }
            // A deliberately empty code editor is an undoable document too.
            if (recordHistory && state.hasDocument && html !== state.source) remember(historyGroup, previousCanvasState);
            state.hasDocument = true;
            if (!canvasEdit && !restoreCanvasState && (newLineage || !canvasEditor?.captureState)) {
                resetCanvasLineage(); closeInspector();
            }
            state.revision++; state.importPending = false; clearTimeout(state.timer);
            state.source = html; state.sourceScope = state.scope; state.presetId = presetId; state.native = native;
            if (restoreCanvasState) canvasEditor?.restoreState?.(restoreCanvasState);
            if (baseline) state.baseline = html;
            $('htmlSource').value = html;
            codeEditor?.refresh();
            if (syncControls) syncFields();
            render();
            if (!canvasEdit) elementsNavigator?.render();
            syncUnsaved();
            if (persistDraft) persist();
        }

        async function catalog(scope, { preserve = false, sourceRevision = null, data: supplied = null } = {}) {
            const requestedScope = scopeOf(scope);
            if (state.scopeLocked && requestedScope !== state.scope) return false;
            const revision = ++state.catalogRevision;
            let data = supplied;
            if (!data) {
                const response = await request(state.apiBase + '/template-editor/catalog?scope=' + requestedScope, { cache: 'no-store', credentials: 'omit' });
                if (!response.ok) throw new Error('Не вдалося завантажити готові дизайни. Оновіть сторінку та спробуйте ще раз.');
                data = await response.json();
            }
            if (revision !== state.catalogRevision || sourceRevision !== null && sourceRevision !== state.revision) return false;
            const nextScope = scopeOf(data.scope || requestedScope);
            if (nextScope !== requestedScope) throw new Error('Не вдалося завантажити дизайни для цього підключення.');
            if (nextScope !== state.scope) { state.past = []; state.future = []; state.historyGroup = null; syncHistory(); }
            state.scope = nextScope;
            syncPreviewGroups();
            state.defaultCss = typeof data.imageTemplateDefaultCss === 'string' ? data.imageTemplateDefaultCss : '';
            state.catalog = new Map((Array.isArray(data.imageTemplates) ? data.imageTemplates : []).filter(item => item && typeof item.id === 'string' && typeof item.html === 'string').map(item => [item.id, item]));
            $('preset').replaceChildren();
            for (const preset of state.catalog.values()) { const option = document.createElement('option'); option.value = preset.id; option.textContent = preset.label || preset.id; $('preset').append(option); }
            if (state.catalog.has(state.presetId)) $('preset').value = state.presetId;
            if (preserve && state.source) {
                const native = !state.importPending && state.native?.html === state.source
                    ? state.catalog.get(state.presetId) : null;
                if (native) setSource(native.html, { baseline: true, presetId: native.id, native, persistDraft: false, recordHistory: false });
                else { state.native = null; state.sourceScope = state.scope; render(); }
            }
            return true;
        }

        function loadPreset(id = $('preset').value, persistDraft = true) {
            const preset = state.catalog.get(id);
            if (!preset) { status('Оберіть доступний дизайн.', true); return; }
            $('preset').value = id;
            setSource(preset.html, { baseline: true, presetId: id, native: preset, persistDraft });
        }

        function setTab(code) {
            if (code) { canvasEditor?.clear(); closeInspector(); }
            if (!code) { if (!render()) return; syncFields(); }
            $('codePanel').hidden = !code; $('designControls').hidden = code;
            if (code && phoneInspector()) $('codeTab').scrollIntoView?.({ block: 'start' });
            // Code needs room: the source takes the wide column and the canvas refits beside it.
            $('editorWorkspace').classList.toggle('code-mode', code);
            codeEditor?.refresh();
            if (state.source) render();
            for (const [id, selected] of [['codeTab', code], ['designTab', !code]]) { $(id).classList.toggle('active', selected); $(id).setAttribute('aria-selected', String(selected)); $(id).tabIndex = selected ? 0 : -1; }
        }

        function sourceInput() {
            if ($('htmlSource').value !== state.source) remember('source');
            canvasEditor?.cancelGesture?.(); elementsNavigator?.cancelGesture(); resetCanvasLineage();
            state.revision++; state.importPending = false; state.native = null; state.source = $('htmlSource').value; state.sourceScope = state.scope;
            state.valid = false;
            core.cancelPreview?.($('templatePreview'));
            clearTimeout(state.timer); state.timer = setTimeout(render, 120); persist(); syncUnsaved();
            syncFileActions(true);
            syncHistory(); assistant?.refresh(); gptAssistant?.refresh();
        }

        // "As designed" for one field: drops what this panel wrote for it, as a single undoable step.
        function resetField(name) {
            try {
                const html = resetDesign(state.source, name);
                if (html === state.source) {
                    if (invalidNumbers.has($('design' + name))) syncFields();
                    status('Це поле вже таке, як у шаблоні.');
                    return false;
                }
                setSource(html, { historyGroup: null, newLineage: false });
                return state.valid;
            } catch (error) { status(error.message, true); return false; }
        }

        // How the bot treats the posts it already published. A save never sends a new post or a report to the
        // chat: it either edits the pictures of the published posts in place or leaves them for the next post.
        const delivery = () => $('refreshPosts')?.checked === false ? 'quiet' : 'quiet-refresh';
        function rememberSaveMode() {
            try { global.localStorage?.setItem(SAVE_MODE_KEY, delivery()); } catch {}
        }
        function restoreSaveMode() {
            let saved = '';
            try { saved = global.localStorage?.getItem(SAVE_MODE_KEY) || ''; } catch {}
            if ($('refreshPosts')) $('refreshPosts').checked = saved !== 'quiet';
        }

        // A bound editor shows whether the bot still has an older design than the one on screen.
        // The API strips outer whitespace. Preserve cursor positions in the text
        // editor while comparing the same document that the server receives.
        const unsaved = () => Boolean(state.grant) && state.botSource !== null && state.source.trim() !== state.botSource;
        // Nothing to save while the bot already has exactly this design.
        const savedInBot = () => Boolean(state.grant) && state.botSource !== null && !unsaved();
        function syncApplyButton() {
            const button = $('applyToBot');
            if (!button) return;
            const same = savedInBot();
            button.disabled = !state.grant || state.botSource === null || state.importPending || state.applying || (!pending && (!state.valid || same));
            button.title = pending ? 'Перевірити попереднє збереження' : same ? 'У боті вже цей шаблон. Змініть щось, щоб зберегти' : 'Зберегти в бот (Ctrl+S / ⌘S)';
        }
        function syncUnsaved() {
            syncApplyButton();
            $('botDirty').hidden = !unsaved();
            $('applyToBot').textContent = pending ? 'Перевірити' : 'Зберегти' + (unsaved() ? ' •' : '');
        }

        function design(name, value) {
            try {
                const html = alterDesign(state.source, name, value);
                clearNumberError($('design' + name));
                // Show the marks being styled: the change sample turns on with the first change setting.
                if (Object.hasOwn(CHANGE_FIELDS, name) && !$('previewChanges').checked) $('previewChanges').checked = true;
                if ($('design' + name).value !== value) $('design' + name).value = value;
                // A new table arrangement changes which of the other table choices apply.
                setSource(html, { historyGroup: 'design:' + name, syncControls: name === 'TableLayout', newLineage: false });
            }
            catch (error) {
                const input = $('design' + name);
                if (input?.type === 'number') {
                    invalidNumbers.set(input, error.message);
                    input.setAttribute('aria-invalid', 'true');
                }
                status(error.message, true);
            }
        }

        function designBatch(values, historyGroup = null) {
            try {
                let html = state.source;
                for (const [name, value] of Object.entries(values)) {
                    if (!DESIGN_FIELDS.includes(name)) continue;
                    html = alterDesign(html, name, String(value));
                }
                setSource(core.normalize(html), { historyGroup, newLineage: false });
                return state.valid;
            } catch (error) { status(error.message, true); return false; }
        }

        // In code mode a click on the canvas shows where that element lives in the HTML.
        function revealSource(target) {
            if (!codeEditor || $('codePanel').hidden || revealed === target.key) return;
            revealed = target.key;
            if (target.kind === 'global') return;
            if (target.kind !== 'text' && target.kind !== 'block') {
                status('Цю частину графіка бот малює сам, тому в HTML її немає. Вигляд задають стилі класів .schedule-… у блоці <style>.');
                return;
            }
            const range = global.TemplateCanvasEditor.sourceRange?.(state.source, target);
            if (range) { codeEditor.reveal(range.start, range.end); status('Код вибраного елемента виділено.'); }
            else status('Не вдалося знайти цей елемент у коді автоматично.');
        }

        async function importFile(file) {
            if (!file) return;
            const revision = ++state.revision; state.importPending = true;
            syncApplyButton();
            syncHistory(); assistant?.refresh(); gptAssistant?.refresh();
            syncFileActions(true);
            status('Читаємо HTML-файл…');
            try {
                if (file.size > MAX_BYTES) throw new Error('Файл шаблону перевищує 256 КіБ.');
                const html = core.normalize(await file.text());
                if (revision !== state.revision) return;
                setSource(html, { baseline: true, presetId: '' });
                status('Файл відкрито.');
            } catch (error) {
                if (revision !== state.revision) return;
                status(error.message + ' Поточний шаблон збережено.', true);
            } finally {
                if (revision === state.revision) { state.importPending = false; syncFileActions(); syncApplyButton(); syncHistory(); assistant?.refresh(); gptAssistant?.refresh(); }
            }
        }

        function download() {
            if (state.importPending || !validateEditing()) return;
            const html = render(); if (!html) return;
            const revision = ++state.downloadRevision;
            const sourceRevision = state.revision;
            const frame = document.createElement('iframe');
            frame.name = 'schedule-template-download-' + revision;
            frame.title = 'Відповідь сервера на збереження HTML'; frame.hidden = true;
            frame.setAttribute('sandbox', 'allow-same-origin allow-downloads allow-forms');
            const form = document.createElement('form');
            form.method = 'POST'; form.action = state.apiBase + '/template-editor/download'; form.target = frame.name; form.style.display = 'none';
            for (const [name, value] of Object.entries({ html, filename: 'schedule-template-' + (state.presetId || 'custom') + '.html' })) {
                const input = document.createElement('textarea'); input.name = name; input.value = value; form.append(input);
            }
            let cleanupTimer;
            const cleanup = () => { clearTimeout(cleanupTimer); form.remove(); frame.remove(); };
            frame.addEventListener('load', () => {
                try {
                    const body = frame.contentDocument?.body?.textContent?.trim();
                    if (!body) return; // Initial about:blank; successful attachment responses do not replace it.
                    let message = '';
                    try { const error = JSON.parse(body); message = error.error || error.message || error.detail || error.title || ''; } catch {}
                    if (revision === state.downloadRevision && sourceRevision === state.revision) status(message
                        ? 'Файл не збережено: ' + String(message).slice(0, 500) + ' Виправте HTML і спробуйте ще раз.'
                        : 'Браузер не почав збереження файлу. Скористайтеся «Копіювати HTML» або іншим браузером.', true);
                    cleanup();
                } catch {
                    if (revision === state.downloadRevision && sourceRevision === state.revision) status('Не вдалося перевірити відповідь сервера. Спробуйте ще раз або скопіюйте HTML.', true);
                    cleanup();
                }
            });
            document.body.append(frame, form);
            cleanupTimer = setTimeout(cleanup, 30000);
            try { form.submit(); status('Запит на збереження передано браузеру.'); }
            catch { cleanup(); status('Браузер не відкрив збереження. Скопіюйте HTML або спробуйте інший браузер.', true); }
        }

        async function copy() {
            if (state.importPending || !validateEditing()) return;
            const html = render(); if (!html) return;
            try { await global.navigator.clipboard.writeText(html); status('HTML скопійовано.'); }
            catch { setTab(true); $('htmlSource').focus(); $('htmlSource').select(); status('HTML виділено. Скопіюйте його через меню браузера або Ctrl+C / ⌘C.'); }
        }

        async function restoreDraft() {
            const draft = state.savedDraft || readLocalDraft(); if (!draft) return;
            if (scopeOf(draft.scope) !== state.scope) {
                status('Ця чернетка належить іншому типу графіка.', true);
                return false;
            }
            const revision = ++state.revision;
            state.importPending = false;
            // Startup has just loaded this catalog. A manual restoration can
            // refresh it, except for a bound subscription with a filtered catalog.
            const manual = state.hasDocument;
            if (manual && !state.grant && (!await catalog(scopeOf(draft.scope), { sourceRevision: revision }) || revision !== state.revision)) return;
            setSource(draft.html, { presetId: draft.presetId || '', persistDraft: false });
            state.baseline = state.botSource ?? draft.baseline;
            if (state.catalog.has(state.presetId)) $('preset').value = state.presetId;
            if (manual) persist();
            $('restoreBanner').hidden = true;
            if (!draftFailed) $('draftStatus').textContent = 'Чернетку відновлено.';
            if (!state.valid) setTab(true);
        }

        function reset() {
            // While a submission is in flight the old base is an intentional new
            // edit. Without a draft a reload would resurrect the queued design.
            const keepReset = state.applying || Boolean(pending);
            setSource(state.baseline, { persistDraft: keepReset, native: state.catalog.get(state.presetId)?.html === state.baseline ? state.catalog.get(state.presetId) : null });
            if (!keepReset) {
                try {
                    if (draftKey && readLocalDraft()?.scope === state.scope) global.localStorage?.removeItem(draftKey);
                    if (draftKey === DRAFT_KEY) global.localStorage?.removeItem(DRAFT_KEY + ':' + state.scope);
                    draftFailed = false;
                } catch {}
            }
            state.savedDraft = null; $('restoreBanner').hidden = true;
            if (!draftFailed) $('draftStatus').textContent = 'Основу відновлено.';
        }

        function startAssistant() {
            if (!global.ScheduleTemplateWizard) return;
            // The same time size range as the design panel (alterDesign), so a larger size set there stays valid here.
            assistant = global.ScheduleTemplateWizard.create({ document, prefix: 'editorGuide', fixedScope: true, sizeRange: [8, 120],
                hasPreset: id => state.catalog.has(id),
                getState: () => ({ scope: state.scope, presetId: state.presetId,
                    colors: Object.fromEntries(['Text', 'Panel', 'On', 'Off', 'Maybe'].map(name => [name, $('design' + name).value])),
                    size: Number($('designSize').value), heading: $('designHeading').value, footer: $('designFooter').value,
                    valid: state.valid, busy: state.importPending }),
                onPreset: id => {
                    if (!state.catalog.has(id)) throw new Error('Цей дизайн недоступний. Оберіть іншу основу.');
                    loadPreset(id); setTab(false);
                },
                onPalette: values => designBatch(values), onText: values => designBatch(values, 'wizard:text'), onFinish: save, onCopy: copy,
                onFocus: () => { closeHelper(); setTab(false); $('fontFields').open = true; $('designSize').focus(); $('designSize').scrollIntoView?.({ block: 'center' }); },
                finishLabel: state.grant ? 'Зберегти в бот' : 'Зберегти файл' });
        }

        function startGptAssistant() {
            $('showGptAssistant').hidden = !global.TemplateGptAssistant || !state.assistantToken;
            if (!global.TemplateGptAssistant) return;
            gptAssistant = global.TemplateGptAssistant.create({ document, fetch: request, core, token: state.assistantToken,
                apiBase: () => state.apiBase,
                getState: () => ({ source: state.source, scope: state.scope, revision: state.revision, valid: state.valid, importPending: state.importPending }),
                apply: html => { setSource(core.normalize(html)); return state.valid; },
                onAuthLost: () => { state.assistantToken = ''; try { global.sessionStorage?.removeItem(ASSISTANT_TOKEN_KEY); } catch {} },
                renderProposal: (frame, html, scope, viewport) => {
                    const rendered = core.preview(html, { subscriptionMeta: previewMeta(scope), defaultCss: state.defaultCss });
                    const layout = layoutOf(html);
                    const height = scope === 'region' ? ({ radial: 2300, mosaic: 1950, agenda: 2100, clean: 1960, timeline: 1500 })[layout] || 1500
                        : ({ radial: 1400, mosaic: 1100, agenda: 1250, clean: 460, timeline: 900 })[layout] || 1050;
                    core.updatePreview(frame, rendered, { width: 1120, height, availableWidth: Math.max(1, viewport.clientWidth || 600) });
                }
            });
            void gptAssistant?.start();
        }

        const phoneInspector = () => global.matchMedia?.('(max-width:1099px)')?.matches ?? (global.innerWidth || 1440) < 1100;
        function resetCanvasLineage() {
            if (canvasEditor?.resetLineage) canvasEditor.resetLineage(); else canvasEditor?.clear();
        }
        function syncInspectorLayout() {
            const phone = phoneInspector();
            $('templateInspector')?.classList?.toggle('is-open', phone && inspectorOpen);
            document.body.classList?.toggle('inspector-open', phone && inspectorOpen);
            $('elementsDrawerSlot').hidden = inspectorView !== 'elements';
            $('templateProperties').hidden = inspectorView !== 'properties';
            for (const [id, active] of [['elementsPanelTab', inspectorView === 'elements'], ['propertiesPanelTab', inspectorView === 'properties']]) {
                $(id)?.setAttribute?.('aria-selected', String(active));
                if ($(id)) $(id).tabIndex = active ? 0 : -1;
            }
            $('showElements')?.setAttribute?.('aria-expanded', String((!phone || inspectorOpen) && inspectorView === 'elements'));
            const label = $('botBindingLabel');
            if (phone) {
                label?.setAttribute?.('role', 'button'); label?.setAttribute?.('aria-expanded', String(Boolean($('botBinding')?.classList?.contains?.('is-expanded'))));
                if (label) label.tabIndex = 0;
            } else for (const name of ['role', 'aria-expanded', 'tabindex']) label?.removeAttribute?.(name);
        }
        function toggleBindingLabel() {
            if (!phoneInspector()) return;
            const expanded = $('botBinding').classList.toggle('is-expanded');
            $('botBindingLabel').setAttribute('aria-expanded', String(expanded));
        }
        function showInspector(view = 'properties') {
            if (previewExpanded) return;
            inspectorView = view; inspectorOpen = true; syncInspectorLayout();
        }
        function closeInspector() {
            inspectorOpen = false; inspectorView = 'elements'; syncInspectorLayout();
        }
        function validateEditing() {
            if (canvasEditor?.isGestureActive?.() || elementsNavigator?.isGestureActive()) {
                status('Завершіть або скасуйте перетягування перед збереженням.', true); return false;
            }
            if (!$('helperDrawer').hidden && !$('editorGuide').hidden && assistant?.validate?.() === false) return false;
            if (!$('designControls').hidden && invalidNumbers.size) {
                const [input, message] = invalidNumbers.entries().next().value;
                const section = input.closest?.('details');
                if (section) section.open = true;
                status(message, true);
                input.focus();
                return false;
            }
            if (properties?.validate?.({ focus: false }) === false) {
                showInspector('properties'); properties.validate(); return false;
            }
            return true;
        }
        function startCanvasEditor() {
            if (!global.TemplateCanvasEditor || !global.ScheduleTemplateProperties) return;
            properties = global.ScheduleTemplateProperties.create({ document,
                onChange: patch => {
                    try { return canvasEditor?.change(patch); }
                    catch (error) { status(error.message, true); return false; }
                }, onAction: action => canvasEditor?.act(action), onClear: () => { canvasEditor?.clear(); closeInspector(); } });
            canvasEditor = global.TemplateCanvasEditor.create({ document, getFrame: () => $('templatePreview'), getSource: () => state.source,
                getRevision: () => state.revision,
                onSelect: (target, metadata = {}) => {
                    properties?.select(target); revealSource(target); elementsNavigator?.syncSelection();
                    if (!selectingFromList && metadata.origin !== 'refresh' && metadata.origin !== 'navigation') showInspector('properties');
                },
                onClear: () => { revealed = null; properties?.clear(); elementsNavigator?.syncSelection(); },
                onStructureChange: () => elementsNavigator?.render(),
                onError: error => status(error.message, true),
                onChange: (html, metadata = {}) => {
                    try { setSource(core.normalize(html), { ...metadata, canvasEdit: true }); return state.valid; }
                    catch (error) { status(error.message, true); return false; }
                } });
            elementsNavigator = global.TemplateElements?.create({ document,
                getStructure: () => state.valid ? canvasEditor.getStructure?.() || [] : [], getSelection: () => canvasEditor.getSelection(), getRevision: () => state.revision,
                onSelect: (id, options = {}) => {
                    selectingFromList = true;
                    try { canvasEditor.selectById?.(id); } finally { selectingFromList = false; }
                    if (options.properties) showInspector('properties');
                },
                onAction: (action, id) => {
                    selectingFromList = true;
                    try { return canvasEditor.selectById?.(id) ? canvasEditor.act(action) : false; }
                    finally { selectingFromList = false; }
                },
                onReorder: (id, beforeId) => {
                    selectingFromList = true;
                    try { return canvasEditor.reorder?.(id, beforeId); } finally { selectingFromList = false; }
                }, onError: error => status(error.message, true) }) || null;
            syncInspectorLayout();
            $('showElements')?.addEventListener('click', () => {
                if (!$('codePanel').hidden) setTab(false);
                if (!$('codePanel').hidden) { $('htmlSource').focus(); return; }
                showInspector('elements');
                $('elementsPanelTab')?.focus?.({ preventScroll: true });
            });
            $('selectCanvasParent')?.addEventListener('click', () => {
                selectingFromList = true;
                try { canvasEditor.selectParent?.(); } finally { selectingFromList = false; }
            });
            for (const [id, view] of [['elementsPanelTab', 'elements'], ['propertiesPanelTab', 'properties']])
                $(id)?.addEventListener('click', () => showInspector(view));
            for (const id of ['elementsPanelTab', 'propertiesPanelTab']) $(id)?.addEventListener('keydown', event => {
                if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
                event.preventDefault();
                const view = event.key === 'Home' ? 'elements' : event.key === 'End' ? 'properties' : inspectorView === 'elements' ? 'properties' : 'elements';
                showInspector(view); $(view === 'elements' ? 'elementsPanelTab' : 'propertiesPanelTab')?.focus();
            });
            $('closeInspector')?.addEventListener('click', () => { closeInspector(); $('showElements')?.focus?.({ preventScroll: true }); });
        }

        const botStatus = (message, error = false) => {
            $('botStatus').textContent = message;
            $('botStatus').className = 'bot-status' + (error ? ' error' : '');
        };
        const grantHeaders = extra => ({ ...extra, 'X-Template-Editor-Grant': state.grant });
        const requestTimeout = () => global.AbortSignal?.timeout?.(20000);

        // A link from the bot binds the editor to one subscription: it opens with the design the bot uses
        // now (custom HTML included), and "Save to bot" sends the result back.
        const expiredLink = 'Посилання недійсне. Відкрийте редактор із бота ще раз.';
        function detachBot() {
            setPending(null);
            state.grant = '';
            try { global.sessionStorage?.removeItem(GRANT_KEY); } catch {}
            $('botBinding').hidden = true;
            $('applyToBot').hidden = true;
            if ($('saveOptions')) $('saveOptions').hidden = true;
            $('saveFile').hidden = false;
            $('errorState').hidden = false;
            $('errorState').textContent = expiredLink + ' Можна зберегти HTML-файл.';
        }
        async function loadBoundSubscription() {
            // Ask for a GPT session only when this tab has none, so reloads do not pile up sessions.
            const response = await request(state.apiBase + '/template-editor/subscription' + (state.assistantToken ? '' : '?assistant=1'),
                { headers: grantHeaders(), cache: 'no-store', credentials: 'omit', signal: requestTimeout() });
            const data = await response.json().catch(() => ({}));
            if ([401, 403, 404].includes(response.status)) { detachBot(); return null; }
            if (!response.ok || typeof data.html !== 'string' || !['address', 'region'].includes(data.scope))
                throw new Error('Не вдалося завантажити шаблон із бота.');
            if (!state.assistantToken && CAPABILITY.test(data.assistantToken || '')) {
                state.assistantToken = data.assistantToken;
                try { global.sessionStorage?.setItem(ASSISTANT_TOKEN_KEY, state.assistantToken); } catch {}
            }
            const meta = data.subscription || {};
            state.previewMeta = { isAllGroupsSubscription: data.scope === 'region', groupKey: meta.groupKey || 'GPV1.1',
                groupLabel: meta.groupLabel || '', addressLabel: typeof meta.addressLabel === 'string' ? meta.addressLabel : '' };
            const groups = data.scope === 'region' && Array.isArray(meta.groupKeys)
                ? meta.groupKeys.filter(key => typeof key === 'string' && /^GPV(?:\d{1,4}\.\d{1,4}|[1-9]|1[0-2])$/.test(key)).slice(0, 240) : [];
            state.regionGroups = groups.length ? groups : null;
            $('botBindingLabel').textContent = [meta.addressLabel || meta.groupLabel || meta.groupKey, meta.destinationLabel].filter(Boolean).join(' · ') || 'Шаблон у боті';
            $('botBindingLabel').textContent += (data.scope !== 'region' ? '' : state.regionGroups
                    ? ' · У прикладі ' + state.regionGroups.length + ' груп'
                    : ' · Кількість груп дізнатися не вдалося. У прикладі 12.')
                + (Array.isArray(data.unsuitableImageTemplates) && data.unsuitableImageTemplates.length
                    ? ' Завузькі шаблони приховано.' : '');
            $('botBinding').hidden = false; $('applyToBot').hidden = false;
            if ($('saveOptions')) $('saveOptions').hidden = false;
            return data;
        }

        async function applyToBot() {
            if (!state.grant || state.botSource === null || state.applying || state.importPending) return false;
            if (!pending) {
                if (!validateEditing()) return false;
                if (savedInBot()) { botStatus('Змін немає: у боті вже цей шаблон.'); return false; }
                if (!render()) return false;
            }
            state.applying = true; $('applyToBot').disabled = true;
            const recheck = Boolean(pending);
            try {
                if (!pending) {
                    botStatus('Зберігаю в боті…');
                    const sent = core.normalize(state.source);
                    // A new keystroke while awaiting the server belongs after this
                    // checkpoint, even inside the 750 ms typing coalescing window.
                    state.historyGroup = null;
                    const response = await request(state.apiBase + '/template-editor/apply', { method: 'POST', cache: 'no-store', credentials: 'omit',
                        headers: grantHeaders({ 'Content-Type': 'application/json' }), signal: requestTimeout(),
                        body: JSON.stringify({ html: sent, presetId: state.presetId || '', delivery: delivery() }) });
                    const queued = await response.json().catch(() => ({}));
                    if ([401, 403, 404].includes(response.status)) { detachBot(); return false; }
                    if (!response.ok || typeof queued.submissionId !== 'string' || !queued.submissionId) {
                        botStatus(queued.error || 'Не вдалося передати шаблон у бот.', true);
                        return false;
                    }
                    setPending({ id: queued.submissionId, sent });
                }
                botStatus('Чекаю підтвердження бота…');
                for (let attempt = 0; attempt < 40; attempt++) {
                    if (!recheck || attempt) await new Promise(resolve => setTimeout(resolve, 1500));
                    const check = await request(state.apiBase + '/template-editor/apply/' + encodeURIComponent(pending.id),
                        { headers: grantHeaders(), cache: 'no-store', credentials: 'omit', signal: requestTimeout() });
                    const result = await check.json().catch(() => ({}));
                    if ([401, 403].includes(check.status)) { detachBot(); return false; }
                    if (check.status === 404) {
                        setPending(null);
                        botStatus('Запит уже недоступний. Перевірте шаблон у боті.', true);
                        return false;
                    }
                    if (!check.ok) break;
                    if (result.status === 'completed') {
                        state.botSource = core.normalize(pending.sent);
                        state.acceptedVersion++;
                        setPending(null);
                        try { global.sessionStorage?.removeItem(TOKEN_KEY); } catch {}
                        state.baseline = state.botSource;
                        if (!unsaved()) {
                            draftFailed = false;
                            if (readLocalDraft()?.html.trim() === state.botSource) {
                                try { global.localStorage?.removeItem(draftKey); } catch {}
                            }
                            $('draftStatus').textContent = 'Збережено в боті.';
                        }
                        botStatus(unsaved() ? 'Збережено попередню версію. Є нові зміни.' : result.message || 'Збережено в боті.');
                        return true;
                    }
                    if (result.status === 'rejected') {
                        setPending(null);
                        botStatus(result.message || 'Бот не прийняв шаблон.', true);
                        return false;
                    }
                    if (result.status !== 'pending') break;
                }
                botStatus('Ще немає підтвердження. Натисніть «Перевірити».');
                return false;
            } catch {
                botStatus(pending ? 'Зв’язок перервано. Натисніть «Перевірити».' : 'Не отримано відповіді. Перевірте шаблон у боті.', true);
                return false;
            } finally { state.applying = false; syncUnsaved(); }
        }

        // One "Save" for both ways of opening the editor: a link from the bot saves into the bot,
        // a standalone page saves the HTML file the bot accepts as a custom template.
        function save() {
            if (state.grant) return applyToBot();
            download();
            return false;
        }

        // Top-layer panels: the Popover API where the browser has it, a plain hidden/shown element otherwise.
        const hasPopover = element => typeof element?.showPopover === 'function' && element.hasAttribute?.('popover') === true;
        const isPopoverOpen = element => { try { return element?.matches?.(':popover-open') === true; } catch { return false; } };
        const hasFocusIn = element => Boolean(document.activeElement && element?.contains?.(document.activeElement));

        // "More": a popup menu of commands. Native invoker + popover toggle it; the script adds what they do not:
        // aria-expanded, entering the menu from the keyboard, arrow keys where focusgroup is missing, placement.
        let menuOpen = false, menuEnter = false;
        const menuItems = () => [...($('moreMenu').querySelectorAll?.('.menu-item') || [])].filter(item => !item.disabled);
        function menuToggled(open) {
            menuOpen = open;
            $('moreTrigger').setAttribute('aria-expanded', String(open));
            if (!open) { menuEnter = false; return; }
            const menu = $('moreMenu'), trigger = $('moreTrigger');
            // Without CSS anchor positioning, keep the menu under its trigger, right-aligned and inside the window.
            if (hasPopover(menu) && !global.CSS?.supports?.('position-area', 'block-end') && trigger.getBoundingClientRect) {
                const t = trigger.getBoundingClientRect(), m = menu.getBoundingClientRect();
                const below = t.bottom + 6 + m.height <= global.innerHeight;
                menu.style.top = Math.max(0, below ? t.bottom + 6 : t.top - 6 - m.height) + 'px';
                menu.style.left = Math.max(0, Math.min(t.right - m.width, global.innerWidth - m.width)) + 'px';
            }
            // Only a keyboard open enters the menu; a pointer open leaves focus on the trigger.
            if (menuEnter) { menuEnter = false; menuItems()[0]?.focus?.(); }
        }
        function openMenu({ enter = false } = {}) {
            const menu = $('moreMenu');
            menuEnter = enter;
            if (menuOpen) { if (enter) menuItems()[0]?.focus?.(); return; }
            if (hasPopover(menu)) {
                try { menu.showPopover({ source: $('moreTrigger') }); } catch { try { menu.showPopover(); } catch { return; } }
            } else { menu.classList?.toggle('is-open', true); menuToggled(true); }
        }
        // Focus goes back to the trigger first, so closing never leaves it inside hidden content.
        function closeMenu({ restore = false, pointer = false } = {}) {
            if (!menuOpen) return;
            const menu = $('moreMenu');
            if (restore || hasFocusIn(menu)) $('moreTrigger').focus?.(pointer ? { focusVisible: false } : undefined);
            if (hasPopover(menu)) { try { menu.hidePopover(); } catch {} if (isPopoverOpen(menu)) return; }
            menu.classList?.toggle('is-open', false);
            menuToggled(false);
        }
        // A command closes the menu first, then runs; a click with detail 0 came from the keyboard.
        const menuCommand = action => event => { closeMenu({ restore: true, pointer: event?.detail > 0 }); return action(); };
        function startMenu() {
            const menu = $('moreMenu'), trigger = $('moreTrigger'), list = menu.querySelector?.('.more-list');
            // Where invoker commands work, the browser toggles the popover itself after this click.
            const nativeInvoker = hasPopover(menu) && 'commandForElement' in (global.HTMLButtonElement?.prototype || {});
            menu.addEventListener('toggle', event => menuToggled(event.newState === 'open'));
            trigger.addEventListener('click', event => {
                const keyboard = event.detail === 0;
                if (nativeInvoker) { menuEnter = keyboard && !menuOpen; return; }
                event.preventDefault();
                if (menuOpen) closeMenu({ restore: true, pointer: !keyboard }); else openMenu({ enter: keyboard });
            });
            trigger.addEventListener('keydown', event => {
                if (event.key === 'ArrowDown') { event.preventDefault(); openMenu({ enter: true }); }
            });
            // Tab out of the menu closes it; so does a click outside where there is no native light dismiss.
            document.addEventListener('focusin', event => {
                if (menuOpen && !menu.contains?.(event.target) && event.target !== trigger) closeMenu();
            });
            document.addEventListener('click', event => {
                if (menuOpen && !hasPopover(menu) && !menu.contains?.(event.target) && !trigger.contains?.(event.target)) closeMenu();
            });
            // focusgroup gives the arrow keys natively; elsewhere the menu roles and keys come from here.
            if (!list || 'focusGroup' in (global.HTMLElement?.prototype || {})) return;
            list.setAttribute('role', 'menu');
            for (const item of list.querySelectorAll?.('button:not([role])') || []) { item.setAttribute('role', 'menuitem'); item.tabIndex = -1; }
            list.addEventListener('keydown', event => {
                if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) return;
                const items = menuItems(), current = items.indexOf(document.activeElement);
                if (current < 0) return;
                const next = event.key === 'Home' ? 0 : event.key === 'End' ? items.length - 1
                    : (current + (event.key === 'ArrowUp' ? -1 : 1) + items.length) % items.length;
                event.preventDefault();
                items[next].focus({ preventScroll: true });
            });
        }

        // The wizard and GPT open beside the example: a non-modal dialog the user keeps working next to.
        // On a phone the panel covers the page, so there it is modal and the page behind becomes inert.
        const HELPERS = { editorGuide: ['Майстер шаблону', 'showEditorGuide'], gptAssistant: ['GPT-помічник', 'showGptAssistant'] };
        let helperOpener = null;
        const narrow = () => global.matchMedia?.('(max-width: 760px)')?.matches === true;
        function syncHelperButtons(open) {
            for (const [name, [, button]] of Object.entries(HELPERS))
                $(button).setAttribute('aria-expanded', String(open && !$(name).hidden));
        }
        function openHelper(id) {
            canvasEditor?.clear(); elementsNavigator?.cancelGesture(); closeInspector(); closeMenu();
            for (const name of Object.keys(HELPERS)) $(name).hidden = name !== id;
            $(id).open = true;
            $('helperTitle').textContent = HELPERS[id][0];
            const drawer = $('helperDrawer');
            if (drawer.hidden) {
                helperOpener = $(HELPERS[id][1]);
                drawer.hidden = false;
                try {
                    if (narrow() && typeof drawer.showModal === 'function') drawer.showModal();
                    else if (hasPopover(drawer)) drawer.showPopover();
                    else drawer.show?.();
                } catch {}
            }
            syncHelperButtons(true);
            renderGuide();
            $('closeHelper').focus?.();
        }
        // A modal dialog returns focus by itself; the non-modal one returns it to the button that opened it.
        function helperClosed(returnFocus) {
            const drawer = $('helperDrawer');
            if (drawer.hidden) return;
            drawer.hidden = true;
            $('guidePreview').hidden = true;
            syncHelperButtons(false);
            if (returnFocus) helperOpener?.focus?.();
            helperOpener = null;
        }
        function closeHelper() {
            const drawer = $('helperDrawer');
            if (drawer.hidden) return;
            const returnFocus = hasFocusIn(drawer) && drawer.matches?.(':modal') !== true;
            try { if (drawer.open) drawer.close(); else if (isPopoverOpen(drawer)) drawer.hidePopover(); } catch {}
            helperClosed(returnFocus);
        }

        // Help is opt-in, so the first visit starts with the editable schedule.
        let tourStep = -1, tourTarget = null;
        const tourSteps = () => [
            { target: 'previewCanvas', title: 'Приклад графіка',
                text: 'У допис потрапить частина всередині пунктиру. Час на прикладі умовний.' },
            { target: 'previewCanvas', title: 'Змінюйте прямо на графіку',
                text: 'Натисніть напис чи клітинку, щоб змінити текст, розмір або колір.' },
            { target: 'editorPanel', title: 'Дизайн',
                text: 'Виберіть шаблон і палітру. Стрілки вгорі скасовують і повертають зміни.' },
            { target: 'editorTools', title: 'Майстер',
                text: 'За чотири кроки виберіть основу, кольори й текст, а потім перевірте вигляд.' },
            state.grant
                ? { target: 'applyToBot', title: 'Збереження в боті',
                    text: '«Зберегти» змінить дизайн цього підключення. Стрілка поруч дозволяє вимкнути оновлення поточних дописів.' }
                : { target: 'saveFile', title: 'Збереження файлу',
                    text: 'Натисніть «Зберегти файл». У боті відкрийте «Вигляд» → «Шаблон зображення» та завантажте файл.' }
        ];
        // The spotlight is its own top-layer element: a ring around the zone that no neighbour can paint
        // over, with the rest of the page dimmed. It ignores the pointer, so the page stays usable.
        let tourFrame = 0;
        function placeTour() {
            tourFrame = 0;
            const card = $('tourCard'), light = $('tourSpotlight');
            const box = tourTarget?.getBoundingClientRect?.();
            const view = { width: global.innerWidth || 0, height: global.innerHeight || 0 };
            if (!box || !view.width || !view.height) return;
            const pad = 6, margin = 8, gap = 14;
            // A zone taller than the screen is framed by its visible part, so the ring stays on screen.
            const left = Math.max(margin, box.left - pad), top = Math.max(margin, box.top - pad);
            const right = Math.min(view.width - margin, box.right + pad), bottom = Math.min(view.height - margin, box.bottom + pad);
            if (light?.style) Object.assign(light.style, { left: left + 'px', top: top + 'px',
                width: Math.max(0, right - left) + 'px', height: Math.max(0, bottom - top) + 'px' });
            const width = card.offsetWidth || 0, height = card.offsetHeight || 0;
            if (!width || !height || !card.style) return;
            const clampX = x => Math.max(margin, Math.min(x, view.width - width - margin));
            const clampY = y => Math.max(margin, Math.min(y, view.height - height - margin));
            // The card sits next to the zone it explains: below, above, right, left, or else in its corner.
            let x, y;
            if (view.height - bottom - gap >= height + margin) { x = clampX(left); y = bottom + gap; }
            else if (top - gap >= height + margin) { x = clampX(left); y = top - gap - height; }
            else if (view.width - right - gap >= width + margin) { x = right + gap; y = clampY(top); }
            else if (left - gap >= width + margin) { x = left - gap - width; y = clampY(top); }
            else { x = clampX(right - width - gap); y = clampY(bottom - height - gap); }
            // On a phone the card is nearly as wide as the screen: centre it instead of hugging one edge.
            if (view.width - width < 120) x = (view.width - width) / 2;
            Object.assign(card.style, { left: Math.round(x) + 'px', top: Math.round(y) + 'px' });
        }
        const queueTourPlacement = () => {
            if (tourStep < 0 || tourFrame) return;
            const schedule = global.requestAnimationFrame || global.setTimeout;
            if (typeof schedule !== 'function') { placeTour(); return; }
            tourFrame = schedule.call(global, placeTour, 16) || -1;
        };
        function showTourStep(index, { focus = true } = {}) {
            const steps = tourSteps(), card = $('tourCard'), light = $('tourSpotlight');
            tourStep = index;
            const step = steps[index];
            tourTarget = $(step.target);
            // Scroll only to a zone that is entirely off screen (the stacked phone layout); a large
            // panel already in view would otherwise slide its own heading under the toolbar.
            const box = tourTarget?.getBoundingClientRect?.(), height = global.innerHeight || 0;
            if (box && height && (box.bottom < 0 || box.top > height)) tourTarget.scrollIntoView?.({ block: 'center' });
            $('tourCount').textContent = 'Крок ' + (index + 1) + ' з ' + steps.length;
            $('tourTitle').textContent = step.title;
            $('tourText').textContent = step.text;
            $('tourBack').hidden = index === 0;
            $('tourNext').textContent = index === steps.length - 1 ? 'Зрозуміло' : 'Далі';
            if (card.hidden) {
                // The spotlight opens first, so the card stays above it in the top layer.
                for (const panel of [light, card]) {
                    if (!panel) continue;
                    panel.hidden = false;
                    try { if (hasPopover(panel)) panel.showPopover(); else if (panel === card) card.show?.(); } catch {}
                }
            }
            placeTour();
            if (focus) $('tourNext').focus?.();
        }
        function startTour({ focus = true } = {}) { closeMenu(); closeHelper(); showTourStep(0, { focus }); }
        function endTour() {
            const card = $('tourCard'), light = $('tourSpotlight'), target = tourTarget;
            const returnFocus = hasFocusIn(card);
            tourTarget = null; tourStep = -1;
            for (const panel of [card, light]) {
                if (!panel) continue;
                try { if (isPopoverOpen(panel)) panel.hidePopover(); else if (panel.open) panel.close(); } catch {}
                panel.hidden = true;
            }
            // Focus moves to the control the last step was about, or back to the button that replays the tour.
            if (returnFocus) (target?.tagName === 'BUTTON' && !target.hidden && !target.disabled ? target : $('moreTrigger')).focus?.();
            try { global.localStorage?.setItem(TOUR_KEY, '1'); } catch {}
        }

        async function start() {
            let handoffReloading = false;
            startCanvasEditor();
            // A reused browser tab can receive a new handoff while its first catalogue is
            // still loading. Observe it before the first await, not after initialization.
            global.addEventListener('hashchange', () => {
                const incoming = new URLSearchParams((global.location.hash || new URL(global.location.href).hash).slice(1));
                if (incoming.has('draft') || incoming.has('assistant') || incoming.has('grant')) { handoffReloading = true; global.location.reload(); }
            });
            const url = new URL(global.location.href);
            const fragment = new URLSearchParams(url.hash.slice(1));
            const supplied = fragment.getAll('draft');
            const suppliedAssistant = fragment.getAll('assistant');
            const suppliedGrant = fragment.getAll('grant');
            const newHandoff = supplied.length > 0 || suppliedAssistant.length > 0 || suppliedGrant.length > 0;
            if (newHandoff) {
                fragment.delete('draft'); fragment.delete('assistant'); fragment.delete('grant'); url.hash = fragment.toString();
                global.history.replaceState(global.history.state, '', url.pathname + url.search + url.hash);
                try { global.sessionStorage?.removeItem(TOKEN_KEY); } catch {}
                try { global.sessionStorage?.removeItem(ASSISTANT_TOKEN_KEY); } catch {}
                try { global.sessionStorage?.removeItem(GRANT_KEY); } catch {}
            }
            // Kept for reloads of this tab only; the bot can issue a fresh link at any time.
            let grant = suppliedGrant.length === 1 ? suppliedGrant[0] : '';
            if (!newHandoff) { try { grant = global.sessionStorage?.getItem(GRANT_KEY) || ''; } catch {} }
            if (CAPABILITY.test(grant)) {
                state.grant = grant;
                try { global.sessionStorage?.setItem(GRANT_KEY, grant); } catch {}
                await selectBoundStorage(grant);
            } else if (suppliedGrant.length) {
                $('errorState').hidden = false;
                $('errorState').textContent = expiredLink;
            }
            let token = supplied.length === 1 && /^[A-Za-z0-9_-]{43}$/.test(supplied[0]) ? supplied[0] : '';
            if (supplied.length && !token) {
                $('errorState').hidden = false;
                $('errorState').textContent = 'Посилання на шаблон пошкоджене. Відкрийте редактор із бота ще раз або імпортуйте HTML-файл.';
            }
            if (!newHandoff) { try { token = global.sessionStorage?.getItem(TOKEN_KEY) || ''; } catch {} }
            if (!/^[A-Za-z0-9_-]{43}$/.test(token)) token = '';
            if (token) { try { global.sessionStorage?.setItem(TOKEN_KEY, token); } catch {} }
            let assistantToken = suppliedAssistant.length === 1 ? suppliedAssistant[0] : '';
            if (!newHandoff) { try { assistantToken = global.sessionStorage?.getItem(ASSISTANT_TOKEN_KEY) || ''; } catch {} }
            if (/^[A-Za-z0-9_-]{43}$/.test(assistantToken)) {
                state.assistantToken = assistantToken;
                try { global.sessionStorage?.setItem(ASSISTANT_TOKEN_KEY, assistantToken); } catch {}
            }
            try {
                try {
                    const prefix = await request('/api-prefix', { cache: 'no-store', credentials: 'omit', signal: requestTimeout() });
                    if (prefix.ok) { const data = await prefix.json(); if (typeof data.apiPrefix === 'string' && /^[a-z0-9/_-]+$/i.test(data.apiPrefix)) state.apiBase = '/' + data.apiPrefix.replace(/^\/+|\/+$/g, ''); }
                } catch { /* The same-host default API remains available. */ }
                let handed = null;
                if (token) {
                    const response = await request(state.apiBase + '/template-editor/draft', { headers: { 'X-Template-Editor-Token': token }, cache: 'no-store', credentials: 'omit', signal: requestTimeout() });
                    if (response.ok) { handed = await response.json(); handed.html = core.normalize(handed.html); }
                    else if (response.status >= 500 || response.status === 429) throw new Error('Не вдалося отримати передану чернетку.');
                    else { try { global.sessionStorage?.removeItem(TOKEN_KEY); } catch {} $('errorState').hidden = false; $('errorState').textContent = 'Посилання на шаблон уже недоступне. Можна відкрити редактор із бота ще раз або імпортувати HTML-файл.'; }
                }
                const bound = state.grant ? await loadBoundSubscription() : null;
                if (bound && handed && bound.scope !== handed.scope) {
                    handed = null;
                    try { global.sessionStorage?.removeItem(TOKEN_KEY); } catch {}
                    $('errorState').hidden = false;
                    $('errorState').textContent = 'Передана чернетка для іншого типу графіка. Відкрито шаблон із бота.';
                }
                state.savedDraft = readLocalDraft();
                const requestedScope = scopeOf(bound?.scope || handed?.scope || url.searchParams.get('scope') || state.savedDraft?.scope);
                if (draftKey === DRAFT_KEY && state.savedDraft?.scope !== requestedScope)
                    state.savedDraft = readLocalDraft(DRAFT_KEY + ':' + requestedScope) || state.savedDraft;
                await catalog(requestedScope, { data: bound });
                state.scopeLocked = true;
                const matchingDraft = state.savedDraft && scopeOf(state.savedDraft.scope) === state.scope;
                const requestedPreset = url.searchParams.get('preset');
                const boundPreset = bound?.presetId && state.catalog.get(bound.presetId)?.html === bound.html ? state.catalog.get(bound.presetId) : null;
                if (handed) setSource(handed.html, { baseline: true, presetId: '', persistDraft: false });
                else if (bound) {
                    if (boundPreset) $('preset').value = boundPreset.id;
                    setSource(core.normalize(bound.html), { baseline: true, presetId: boundPreset?.id || '', native: boundPreset, persistDraft: false });
                }
                else if (!requestedPreset && matchingDraft) { await restoreDraft(); }
                else loadPreset(state.catalog.has(requestedPreset) ? requestedPreset : state.catalog.has('standard') ? 'standard' : state.catalog.keys().next().value, false);
                // Also when a handed-over draft opened instead of the bot's design: that draft is not in the bot yet.
                if (bound) { try { state.botSource = core.normalize(bound.html); } catch { state.botSource = bound.html; } syncUnsaved(); }
                if (bound && pending) {
                    // A reload can still return the old server copy while this submission is queued.
                    // Preserve any newer local edits and never write that stale copy back by mistake.
                    const working = matchingDraft ? state.savedDraft.html : pending.sent;
                    if ((!handed || !newHandoff) && working !== state.source) {
                        setSource(working, { presetId: matchingDraft ? state.savedDraft.presetId : '', persistDraft: false, recordHistory: false });
                        if (!state.valid) setTab(true);
                    }
                    botStatus('Є непідтверджене збереження. Натисніть «Перевірити».');
                }
                $('restoreBanner').hidden = !matchingDraft || state.savedDraft.html === state.source;
                // Without a link from the bot the same place saves the file instead.
                $('saveFile').hidden = Boolean(state.grant);
                $('loadingState').hidden = true; $('editorWorkspace').hidden = false; render();
            } catch (error) {
                if (handoffReloading) return;
                $('loadingState').hidden = true; $('editorWorkspace').hidden = true; $('errorState').hidden = false;
                $('errorState').textContent = state.grant ? 'Не вдалося завантажити шаблон із бота. Спробуйте ще раз.' : 'Не вдалося відкрити редактор. Спробуйте ще раз.';
                for (const id of ['applyToBot', 'saveFile', 'saveOptions', 'botBinding']) if ($(id)) $(id).hidden = true;
                const retry = $('retryLoad');
                if (retry) {
                    retry.hidden = false;
                    retry.addEventListener('click', () => global.location.reload());
                }
                return;
            }

            if (handoffReloading) return;
            startAssistant(); startGptAssistant(); syncHistory(); initPalettes(); startViewControls();
            codeEditor = global.TemplateCodeEditor?.create({ document, textarea: $('htmlSource') }) || null;
            global.TemplateFieldTags?.create({ document, rootId: 'editorFieldTags', fields: ['designHeading', 'designFooter'] });
            $('loadPreset').addEventListener('click', () => loadPreset());
            for (const id of ['designTab', 'codeTab']) $(id).addEventListener('keydown', event => {
                if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
                event.preventDefault();
                setTab(event.key === 'End' || (id === 'designTab' && event.key !== 'Home'));
                $($('codePanel').hidden ? 'designTab' : 'codeTab').focus();
            });
            $('codeTab').addEventListener('click', () => setTab(true)); $('designTab').addEventListener('click', () => setTab(false));
            $('htmlSource').addEventListener('input', sourceInput);
            DESIGN_FIELDS.forEach(name => $('design' + name).addEventListener('input', event => design(name, event.target.value)));
            $('importHtml').addEventListener('change', event => { const file = event.target.files?.[0]; event.target.value = ''; return importFile(file); });
            $('openHtmlFile').addEventListener('click', menuCommand(() => $('importHtml').click?.()));
            $('downloadHtml').addEventListener('click', menuCommand(download));
            $('copyHtml').addEventListener('click', menuCommand(copy));
            $('applyToBot').addEventListener('click', () => applyToBot());
            restoreSaveMode();
            $('refreshPosts')?.addEventListener?.('change', rememberSaveMode);
            // The save options panel closes on a click elsewhere and on Escape, like any small menu.
            const saveOptions = $('saveOptions');
            document.addEventListener('click', event => { if (saveOptions?.open && !saveOptions.contains?.(event.target)) saveOptions.open = false; });
            saveOptions?.addEventListener?.('keydown', event => {
                if (event.key !== 'Escape' || !saveOptions.open) return;
                event.preventDefault(); saveOptions.open = false; saveOptions.querySelector?.('summary')?.focus?.();
            });
            $('saveFile').addEventListener('click', download);
            for (const id of ['previewSplits', 'previewChanges', 'previewChangeIntervals', 'previewGroups']) $(id)?.addEventListener('change', () => {
                canvasEditor?.cancelGesture?.(); elementsNavigator?.cancelGesture(); render();
            });
            // Leaving with a design the bot has not received yet asks first.
            global.addEventListener('beforeunload', event => { if (unsaved() || draftFailed || state.applying) { event.preventDefault(); event.returnValue = ''; } });
            for (const name of Object.keys(FIELD_STYLES)) {
                const label = $('design' + name).parentElement;
                if (!label?.append) continue;
                const button = document.createElement('button');
                button.type = 'button'; button.className = 'field-reset'; button.textContent = '↺';
                button.title = 'Повернути як у шаблоні'; button.setAttribute('aria-label', 'Повернути як у шаблоні');
                button.addEventListener('click', event => { event.preventDefault(); resetField(name); });
                label.classList?.add('has-reset'); label.append(button);
            }
            $('previewZoom').addEventListener('change', () => { canvasEditor?.cancelGesture?.(); syncZoomButton(); render(); });
            global.addEventListener('resize', () => {
                canvasEditor?.cancelGesture?.(); elementsNavigator?.cancelGesture(); syncInspectorLayout();
                if (state.source) render();
            });
            $('botBindingLabel')?.addEventListener?.('click', toggleBindingLabel);
            $('botBindingLabel')?.addEventListener?.('keydown', event => {
                if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); toggleBindingLabel(); }
            });
            $('selectSource').addEventListener('click', () => { $('htmlSource').focus(); $('htmlSource').select(); });
            $('formatSource').addEventListener('click', () => {
                if (!global.TemplateCodeEditor || !state.source) return;
                const tidy = global.TemplateCodeEditor.format(state.source);
                if (tidy === state.source) { if (state.valid) status('Код уже впорядковано.'); return; }
                // One Undo step; an HTML error, if any, stays visible instead of this note.
                setSource(tidy);
                if (state.valid) status('Код упорядковано: кожен блок і стиль тепер з нового рядка. Звірте приклад: відступи між сусідніми блоками могли трохи змінитися.');
            });
            for (const button of document.querySelectorAll?.('[data-code-insert]') || [])
                button.addEventListener('click', () => codeEditor?.insert(button.getAttribute('data-code-insert')));
            $('addCanvasText').addEventListener('click', () => {
                if (canvasEditor?.act('text')) { showInspector('properties'); status('Напис додано. Змініть його текст у властивостях.'); }
            });
            $('restoreDraft').addEventListener('click', () => restoreDraft().catch(error => status(error.message, true)));
            $('dismissRestore').addEventListener('click', () => { $('restoreBanner').hidden = true; state.savedDraft = null; });
            $('resetEdits').addEventListener('click', menuCommand(reset));
            $('undoEdit').addEventListener('click', () => travelHistory());
            $('redoEdit').addEventListener('click', () => travelHistory(true));
            document.addEventListener('keydown', event => {
                const target = event.target;
                if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
                if (event.key === 'Escape') {
                    // The topmost layer closes first: the menu, then the tour, then the helper drawer.
                    if (menuOpen) closeMenu({ restore: true }); else if (tourStep >= 0) endTour(); else if (!$('helperDrawer').hidden) closeHelper();
                    else if ($('previewOptions').open) {
                        $('previewOptions').open = false;
                        $('previewOptions').querySelector?.('summary')?.focus();
                    } else if (inspectorOpen && phoneInspector()) closeInspector();
                    else if (previewExpanded) expandPreview(false);
                    return;
                }
                // Inspection is read-only, including for Delete and keyboard shortcuts.
                if (previewExpanded) {
                    if ((event.ctrlKey || event.metaKey) && event.code === 'KeyS') event.preventDefault();
                    return;
                }
                // Save works from anywhere, the code editor included, as in any editor.
                if ((event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey && !event.isComposing
                    && (String(event.key || '').toLowerCase() === 's' || event.code === 'KeyS')) {
                    event.preventDefault();
                    if (!event.repeat && !state.importPending && !state.applying && (pending || state.source)) void save();
                    return;
                }
                const textInput = target?.tagName === 'TEXTAREA' || target?.tagName === 'INPUT'
                    && !['color', 'range', 'checkbox', 'radio', 'button', 'submit'].includes(target.type || 'text');
                if (event.altKey || textInput || target?.isContentEditable) return;
                if (!event.ctrlKey && !event.metaKey) {
                    // Delete removes the element picked on the canvas, as in any layout editor.
                    if ((event.key === 'Delete' || event.key === 'Backspace') && target?.tagName !== 'SELECT' && canvasEditor?.getSelection?.()?.canDelete) {
                        event.preventDefault(); canvasEditor.act('remove');
                    }
                    return;
                }
                // The physical key: with a Ukrainian layout Ctrl+Z reports the letter "я".
                // The letter wins where the layout has one (QWERTZ swaps the two physical keys).
                const letter = String(event.key || '').toLowerCase();
                const key = letter === 'z' || letter === 'y' ? letter : event.code === 'KeyZ' ? 'z' : event.code === 'KeyY' ? 'y' : letter;
                if (key === 'z' || key === 'y') {
                    event.preventDefault(); travelHistory(key === 'y' || event.shiftKey);
                }
            });
            $('showGptAssistant').addEventListener('click', () => openHelper('gptAssistant'));
            $('showEditorGuide').addEventListener('click', () => openHelper('editorGuide'));
            $('closeHelper').addEventListener('click', closeHelper);
            // Esc on the modal (phone) panel closes it natively and returns focus by itself.
            $('helperDrawer').addEventListener('close', () => helperClosed(false));
            startMenu();
            $('startTour').addEventListener('click', () => { closeMenu(); startTour(); });
            $('tourSkip').addEventListener('click', endTour);
            $('tourBack').addEventListener('click', () => { if (tourStep > 0) showTourStep(tourStep - 1); });
            $('tourNext').addEventListener('click', () => { if (tourStep < tourSteps().length - 1) showTourStep(tourStep + 1); else endTour(); });
            // The spotlight and the card follow their zone while the page scrolls or resizes.
            global.addEventListener('resize', queueTourPlacement);
            global.addEventListener('scroll', queueTourPlacement, { capture: true, passive: true });
            $('selectCanvasGlobal').addEventListener('click', () => {
                // Properties live beside the canvas, so leave the code view first.
                if (!$('codePanel').hidden) setTab(false);
                if (!state.valid) { status('Спочатку виправте помилку в HTML: загальні властивості працюють лише з коректним шаблоном.', true); return; }
                canvasEditor?.selectGlobal();
                showInspector('properties');
                $('propertiesPanelTab')?.focus?.({ preventScroll: true });
            });
        }

        return { start, setSource, loadPreset, catalog, design, designBatch, resetField, unsaved, importFile, download, copy, reset, restoreDraft, setTab, applyToBot, save,
            startTour, endTour, openHelper, closeHelper, menuOpen: () => menuOpen,
            undo: () => travelHistory(), redo: () => travelHistory(true),
            snapshot: () => ({ source: state.source, scope: state.scope, presetId: state.presetId, valid: state.valid, importPending: state.importPending }) };
    }

    global.ScheduleTemplateEditor = Object.freeze({ create, alterDesign, resetDesign });
    global.document.addEventListener('DOMContentLoaded', () => create().start());
})(window);
