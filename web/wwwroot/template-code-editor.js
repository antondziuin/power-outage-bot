(function (global) {
    'use strict';
    // A dependency-free source editor: the native textarea keeps the caret, the keyboard,
    // IME and mobile selection, while a layer underneath paints the same text in colour.
    const ALLOWED_TAGS = new Set('html head title meta style body main section article header footer div span table caption colgroup col thead tbody tfoot tr th td p h1 h2 h3 h4 h5 h6 small strong em b i u br hr ul ol li'.split(' '));
    const FIELDS = ['schedule', 'date', 'weekday', 'region', 'group', 'address', 'updatedAt'];
    const VOID_TAGS = new Set(['meta', 'col', 'br', 'hr']);
    const INLINE_TAGS = new Set(['span', 'small', 'strong', 'em', 'b', 'i', 'u', 'br']);
    const HTML_TOKEN = /<!--[\s\S]*?(?:-->|$)|<!doctype[^>]*>?|<style\b(?:"[^"]*"|'[^']*'|[^>"'])*>[\s\S]*?(?:<\/style\s*>|$)|<\/?[a-z](?:"[^"]*"|'[^']*'|[^>"'])*>?|[^<]+|</gi;
    const CSS_TOKEN = /(\/\*[\s\S]*?(?:\*\/|$)|"(?:[^"\\\n]|\\.)*"?|'(?:[^'\\\n]|\\.)*'?|[{};])/;
    const escapeHtml = text => text.replace(/[&<>]/g, character => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;' })[character]);
    const span = (name, text) => text ? '<span class="tk-' + name + '">' + escapeHtml(text) + '</span>' : '';

    function fields(text, name) {
        let result = '', last = 0;
        for (const match of text.matchAll(/\{\{([^{}]*)\}\}/g)) {
            result += (name ? span(name, text.slice(last, match.index)) : escapeHtml(text.slice(last, match.index)))
                + span(FIELDS.includes(match[1]) ? 'field' : 'err', match[0]);
            last = match.index + match[0].length;
        }
        const rest = text.slice(last);
        return result + (name ? span(name, rest) : escapeHtml(rest));
    }

    function highlightCss(css) {
        const parts = css.split(CSS_TOKEN);
        let result = '';
        for (let index = 0; index < parts.length;) {
            // One selector or declaration runs up to the next brace or semicolon.
            let end = index;
            while (end < parts.length && !['{', '}', ';'].includes(parts[end])) end++;
            const selector = parts[end] === '{';
            let value = false;
            for (; index < end; index++) {
                const part = parts[index];
                if (!part) continue;
                if (part.startsWith('/*')) result += span('com', part);
                else if (/^["']/.test(part)) result += span('str', part);
                else if (selector) result += span(/^\s*@/.test(part) ? 'at' : 'sel', part);
                else if (value) result += span('val', part);
                else {
                    const colon = part.indexOf(':');
                    if (colon < 0) result += span('prop', part);
                    else { result += span('prop', part.slice(0, colon)) + span('punc', ':') + span('val', part.slice(colon + 1)); value = true; }
                }
            }
            if (index < parts.length) result += span('punc', parts[index++]);
        }
        return result;
    }

    function highlightTag(tag) {
        const head = /^<\/?[a-z][a-z0-9:-]*/i.exec(tag)[0], name = head.replace(/^<\/?/, '').toLowerCase();
        let result = span(ALLOWED_TAGS.has(name) ? 'tag' : 'err', head);
        for (const match of tag.slice(head.length).matchAll(/(\s+)|("[^"]*"?|'[^']*'?)|(\/?>)|(=)|([^\s=>"']+)/g)) {
            if (match[1]) result += match[1];
            else if (match[2]) result += fields(match[2], 'str');
            else if (match[3]) result += span('tag', match[3]);
            else if (match[4]) result += span('punc', '=');
            else result += span('attr', match[5]);
        }
        return result;
    }

    function highlight(source) {
        let result = '';
        for (const [token] of String(source).matchAll(HTML_TOKEN)) {
            if (token.startsWith('<!--')) result += span('com', token);
            else if (/^<!doctype/i.test(token)) result += span('doc', token);
            else if (/^<style\b/i.test(token)) {
                const open = /^<style\b(?:"[^"]*"|'[^']*'|[^>"'])*>/i.exec(token)[0];
                const close = /<\/style\s*>$/i.exec(token.slice(open.length))?.[0] || '';
                result += highlightTag(open) + highlightCss(token.slice(open.length, token.length - close.length)) + (close ? highlightTag(close) : '');
            } else if (/^<\/?[a-z]/i.test(token)) result += highlightTag(token);
            else result += fields(token, '');
        }
        return result;
    }

    function formatCss(css) {
        const parts = css.split(CSS_TOKEN);
        let index = 0;
        const declaration = text => {
            const value = text.trim();
            if (!value) return null;
            const colon = value.indexOf(':');
            return (colon > 0 && !value.startsWith('@') ? value.slice(0, colon).trim() + ': ' + value.slice(colon + 1).trim() : value) + ';';
        };
        function block() {
            const lines = [];
            let current = '', simple = true;
            const flush = () => { const line = declaration(current); if (line) lines.push(line); current = ''; };
            for (; index < parts.length; index++) {
                const part = parts[index];
                if (part === '{') {
                    const header = current.trim(); current = ''; index++;
                    const inner = block(), single = header + ' { ' + inner.lines.join(' ') + ' }';
                    if (!inner.lines.length) lines.push(header + ' {}');
                    else if (inner.simple && single.length <= 100) lines.push(single);
                    else lines.push(header + ' {', ...inner.lines.map(line => '  ' + line), '}');
                    simple = false;
                } else if (part === '}') { flush(); return { lines, simple }; }
                else if (part === ';') flush();
                else if (part.startsWith('/*')) { if (current.trim()) current += part; else { lines.push(part.trim()); simple = false; } }
                else current += /^["']/.test(part) ? part : part.replace(/\s+/g, ' ');
            }
            flush();
            return { lines, simple };
        }
        return block().lines;
    }

    // Reindents markup without changing how it renders: only whitespace next to block
    // tags moves, the spacing inside a line of text and inline tags stays as written.
    function format(source) {
        const lines = [], stack = [];
        let buffer = '';
        const indent = () => '  '.repeat(stack.length);
        const flush = () => { const text = buffer.replace(/\s+/g, ' ').trim(); buffer = ''; if (text) lines.push(indent() + text); };
        for (const [token] of String(source).matchAll(HTML_TOKEN)) {
            if (token.startsWith('<!--')) { flush(); lines.push(indent() + token.trim()); continue; }
            if (/^<!doctype/i.test(token)) { flush(); lines.push(token.trim()); continue; }
            if (/^<style\b/i.test(token)) {
                flush();
                const open = /^<style\b(?:"[^"]*"|'[^']*'|[^>"'])*>/i.exec(token)[0];
                const close = /<\/style\s*>$/i.exec(token.slice(open.length))?.[0] || '';
                if (stack.length) stack[stack.length - 1].nested = true;
                lines.push(indent() + open, ...formatCss(token.slice(open.length, token.length - close.length)).map(line => indent() + '  ' + line));
                if (close) lines.push(indent() + '</style>');
                continue;
            }
            const tag = /^<(\/?)([a-z][a-z0-9:-]*)/i.exec(token);
            if (!tag || INLINE_TAGS.has(tag[2].toLowerCase())) { buffer += token; continue; }
            const name = tag[2].toLowerCase();
            flush();
            if (!tag[1]) {
                if (stack.length) stack[stack.length - 1].nested = true;
                lines.push(indent() + token.trim());
                if (!VOID_TAGS.has(name) && !/\/>$/.test(token)) stack.push({ name, line: lines.length - 1, nested: false });
                continue;
            }
            const depth = stack.map(entry => entry.name).lastIndexOf(name);
            if (depth < 0) { lines.push(indent() + token.trim()); continue; }
            const entry = stack[depth];
            stack.length = depth;
            const content = lines.slice(entry.line + 1);
            // A block holding one short line of text reads best on a single line.
            if (!entry.nested && content.length <= 1 && (lines[entry.line] + (content[0] || '').trim() + token).length <= 110)
                lines.splice(entry.line, lines.length - entry.line, lines[entry.line] + (content[0] || '').trim() + token.trim());
            else lines.push(indent() + token.trim());
        }
        flush();
        return lines.join('\n');
    }

    function create(options = {}) {
        const document = options.document || global.document;
        const textarea = options.textarea || document.getElementById(options.id || 'htmlSource');
        if (!textarea?.parentNode || !document.createElement) return null;
        const node = (tag, name) => { const element = document.createElement(tag); element.className = name; return element; };
        const root = node('div', 'code-editor'), gutter = node('pre', 'code-gutter'), area = node('div', 'code-area');
        const layer = node('pre', 'code-highlight'), code = document.createElement('code');
        gutter.setAttribute('aria-hidden', 'true'); layer.setAttribute('aria-hidden', 'true');
        textarea.parentNode.insertBefore(root, textarea);
        layer.append(code); area.append(layer, textarea); root.append(gutter, area);
        textarea.classList.add('code-input'); textarea.setAttribute('wrap', 'off');
        let lineCount = 0, painted = null, escaped = false;
        function scroll() {
            layer.scrollTop = gutter.scrollTop = textarea.scrollTop;
            layer.scrollLeft = textarea.scrollLeft;
        }
        function refresh() {
            const value = textarea.value;
            if (value === painted) return;
            painted = value;
            // The trailing line break keeps the last empty line as tall as the textarea's.
            code.innerHTML = highlight(value) + '\n';
            const count = value.split('\n').length;
            if (count !== lineCount) {
                lineCount = count;
                gutter.textContent = Array.from({ length: count }, (_, index) => index + 1).join('\n') + '\n';
            }
            scroll();
        }
        function replace(text, start = textarea.selectionStart, end = textarea.selectionEnd, caret = null) {
            textarea.focus();
            textarea.setSelectionRange(start, end);
            // execCommand keeps the browser's own Undo stack; setRangeText is the fallback.
            let inserted = false;
            try { inserted = document.execCommand?.('insertText', false, text) === true; } catch { inserted = false; }
            if (!inserted) {
                textarea.setRangeText(text, start, end, 'end');
                const EventType = document.defaultView?.Event || global.Event;
                textarea.dispatchEvent(new EventType('input', { bubbles: true }));
            }
            if (caret !== null) textarea.setSelectionRange(start + caret, start + caret);
            refresh();
        }
        function keydown(event) {
            if (event.defaultPrevented || event.isComposing || event.ctrlKey || event.metaKey || event.altKey) return;
            const value = textarea.value, start = textarea.selectionStart, end = textarea.selectionEnd;
            if (event.key === 'Escape') { escaped = true; return; }
            // After Escape, Tab leaves the editor as usual, so the keyboard is never trapped.
            if (event.key === 'Tab' && !escaped) {
                event.preventDefault();
                const lineStart = value.lastIndexOf('\n', start - 1) + 1;
                if (start === end && !event.shiftKey) replace('  ');
                else {
                    // A selection that ends right after a line break does not include the next line.
                    const blockEnd = end > start && value[end - 1] === '\n' ? end - 1 : end;
                    const block = value.slice(lineStart, blockEnd);
                    const next = event.shiftKey ? block.replace(/^ {1,2}/gm, '') : block.replace(/^/gm, '  ');
                    replace(next, lineStart, blockEnd);
                    // Without a selection Shift+Tab keeps a caret, not a selection the next key would overwrite.
                    if (start === end) { const caret = Math.max(lineStart, start - (block.length - next.length)); textarea.setSelectionRange(caret, caret); }
                    else textarea.setSelectionRange(lineStart, lineStart + next.length);
                }
            } else if (event.key === 'Enter') {
                event.preventDefault();
                const line = value.slice(value.lastIndexOf('\n', start - 1) + 1, start);
                const opened = /<([a-z][a-z0-9]*)\b[^<>]*>\s*$/i.exec(line)?.[1].toLowerCase();
                const deeper = /\{\s*$/.test(line) || Boolean(opened) && !VOID_TAGS.has(opened) && !INLINE_TAGS.has(opened);
                replace('\n' + /^[ \t]*/.exec(line)[0] + (deeper ? '  ' : ''));
            } else if (event.key === '>' && start === end) {
                // Typing the end of an opening tag adds its closing pair.
                const open = /<([a-z][a-z0-9]*)\b(?:"[^"]*"|'[^']*'|[^<>"'])*$/i.exec(value.slice(Math.max(0, start - 400), start));
                const name = open?.[1].toLowerCase();
                if (!name || VOID_TAGS.has(name) || !ALLOWED_TAGS.has(name) || /\/$/.test(open[0])
                    || value.slice(start, start + name.length + 3).toLowerCase() === '</' + name + '>') return;
                event.preventDefault();
                replace('></' + name + '>', start, end, 1);
            }
            if (event.key !== 'Escape') escaped = false;
        }
        function reveal(start, end = start) {
            textarea.focus({ preventScroll: true });
            textarea.setSelectionRange(start, end);
            const styles = global.getComputedStyle?.(textarea);
            const lineHeight = parseFloat(styles?.lineHeight) || 20;
            const line = textarea.value.slice(0, start).split('\n').length - 1;
            textarea.scrollTop = Math.max(0, line * lineHeight - textarea.clientHeight / 3);
            textarea.scrollLeft = 0;
            scroll();
        }
        const blur = () => { escaped = false; };
        textarea.addEventListener('input', refresh);
        textarea.addEventListener('scroll', scroll);
        textarea.addEventListener('keydown', keydown);
        textarea.addEventListener('blur', blur);
        refresh();
        return { refresh, reveal, insert: text => replace(text),
            format() {
                const next = format(textarea.value);
                if (next === textarea.value) return false;
                replace(next, 0, textarea.value.length, 0);
                textarea.scrollTop = 0; scroll();
                return true;
            },
            destroy() {
                textarea.removeEventListener('input', refresh); textarea.removeEventListener('scroll', scroll);
                textarea.removeEventListener('keydown', keydown); textarea.removeEventListener('blur', blur);
                textarea.classList.remove('code-input');
                root.parentNode?.insertBefore(textarea, root); root.remove();
            } };
    }

    global.TemplateCodeEditor = Object.freeze({ create, highlight, format, formatCss });
})(window);
