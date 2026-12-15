const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const source = fs.readFileSync(path.join(__dirname, '../wwwroot/template-canvas-editor.js'), 'utf8');
const window = {};
vm.runInNewContext(source, { window });
const { normalizePatch } = window.TemplateCanvasEditor;
const normalized = patch => JSON.parse(JSON.stringify(normalizePatch(patch)));

test('Canvas typography converts numeric values to bounded CSS lengths and preserves unitless line height', () => {
  assert.deepEqual(normalized({ fontSize: '34', letterSpacing: -1.5, lineHeight: 1.25, fontWeight: 700,
    fontStyle: 'italic', textDecoration: 'underline', textAlign: 'center' }), {
    fontSize: '34px', letterSpacing: '-1.5px', lineHeight: '1.25', fontWeight: '700',
    fontStyle: 'italic', textDecoration: 'underline', textAlign: 'center'
  });
});

test('A property edit changes one declaration and leaves the rest of the inline style as written', () => {
  const { patchStyle } = window.TemplateCanvasEditor;
  // The CSSOM would expand this into border-image and friends, which the bot rejects.
  assert.equal(patchStyle('border:1px solid #ff0000;border-top:0;margin:0 auto', 'width', '200px'),
    'border:1px solid #ff0000; border-top:0; margin:0 auto; width: 200px !important;');
  assert.equal(patchStyle('WIDTH: 10px !important; color:red;', 'width', '200px'), 'color:red; width: 200px !important;');
  assert.equal(patchStyle(null, 'height', 'auto'), 'height: auto !important;');
});

test('Tall blocks can be sized beyond the former 1024px limit', () => {
  assert.deepEqual(normalized({ height: 1500 }), { height: '1500px' });
  assert.throws(() => normalized({ height: 4097 }));
});

test('Slot dimensions support automatic layout and explicit safe sizes', () => {
  assert.deepEqual(normalized({ width: '', height: 'auto', gap: 12, borderRadius: 8 }),
    { width: 'auto', height: 'auto', gap: '12px', borderRadius: '8px' });
  assert.deepEqual(normalized({ width: 4096, height: 1024 }), { width: '4096px', height: '1024px' });
});

test('Canvas limits reject invalid CSS, non-finite values, and values outside the visible controls', () => {
  for (const patch of [{ width: '100%;color:red' }, { height: Infinity }, { fontSize: 121 }, { gap: -1 },
    { borderRadius: 129 }, { letterSpacing: -6 }, { lineHeight: 0 }, { fontSize: '' }, { width: null },
    { opacity: 0 }, { color: 'red' }, { fontFamily: 'Arial;display:none' }, { scope: 'hour' }, { textAlign: 'start' }])
    assert.throws(() => normalized(patch));
});

test('Box spacing of a picked label or block accepts bounded pixel values only', () => {
  assert.deepEqual(normalized({ padding: '24', marginTop: 0, marginBottom: 300 }), { padding: '24px', marginTop: '0px', marginBottom: '300px' });
  for (const patch of [{ padding: -1 }, { marginTop: 301 }, { marginBottom: '1em' }, { margin: 4 }]) assert.throws(() => normalized(patch));
});

test('Font family choices are fixed CSS values instead of arbitrary declarations', () => {
  assert.equal(normalized({ fontFamily: 'georgia' }).fontFamily, 'Georgia, serif');
  assert.equal(normalized({ fontFamily: 'courier' }).fontFamily, '"Courier New", monospace');
  assert.equal(normalized({ fontFamily: 'Arial, sans-serif' }).fontFamily, 'Arial, sans-serif');
});

test('Colors and editing scope normalize without accepting external resources', () => {
  assert.deepEqual(normalized({ color: '#AABBCC', backgroundColor: '#123456', scope: 'state' }),
    { color: '#aabbcc', backgroundColor: '#123456', scope: 'state' });
  for (const value of ['url(https://example.com)', '#fff', 'transparent', '#123456!important'])
    assert.throws(() => normalized({ color: value }));
});

test('Explicit text edits preserve template tags but cannot insert a second generated schedule', () => {
  const text = 'Графік {{group}} · {{date}}';
  assert.equal(normalized({ text }).text, text);
  assert.equal(normalized({ text: '' }).text, '');
  assert.throws(() => normalized({ text: '{{schedule}}' }));
  assert.throws(() => normalized({ text: 'x'.repeat(2001) }));
  assert.throws(() => normalized({ text: 'bad\u0000text' }));
});

test('Global typography reads the body style while a slot reads its time label', () => {
  const own = { fontFamily: 'Arial', fontSize: '16px', fontWeight: '400', fontStyle: 'normal',
    lineHeight: '20px', color: 'rgb(16, 32, 48)', backgroundColor: 'rgb(255, 255, 255)',
    width: '1120px', height: '1050px', borderTopLeftRadius: '0px', gap: '0px' };
  const labelStyle = { ...own, fontSize: '24px', color: 'rgb(255, 255, 255)' };
  const label = {}, body = { namespaceURI: 'http://www.w3.org/1999/xhtml',
    classList: { contains: () => false }, querySelector: () => label, closest: () => null,
    getBoundingClientRect: () => ({ width: 1120, height: 1050 }) };
  const frame = { contentWindow: { getComputedStyle: node => node === label ? labelStyle : own } };
  const globalProps = window.TemplateCanvasEditor.readProperties(body, frame, { kind: 'global' });
  assert.equal(globalProps.fontSize, 16);
  assert.equal(globalProps.color, '#102030');
  assert.equal(globalProps.fontFamily, 'arial');
  const slot = { ...body, classList: { contains: name => name === 'schedule-slot' } };
  const slotProps = window.TemplateCanvasEditor.readProperties(slot, frame, { kind: 'slot' });
  assert.equal(slotProps.fontSize, 24);
  assert.equal(slotProps.color, '#ffffff');
});

test('Rich text patches identify exact own text nodes and reject ambiguous or unsafe updates', () => {
  assert.deepEqual(normalized({ textFragment: { index: 2, text: ' після {{date}} ' } }),
    { textFragment: { index: 2, text: ' після {{date}} ' } });
  assert.deepEqual(normalized({ textFragments: [{ index: 0, text: '' }, { textNodeIndex: 4, text: 'Ґ Є І Ї' }] }),
    { textFragments: [{ index: 0, text: '' }, { index: 4, text: 'Ґ Є І Ї' }] });
  for (const patch of [{ textFragment: { index: -1, text: 'bad' } }, { textFragment: { index: 1.5, text: 'bad' } },
    { textFragments: [] }, { textFragments: [{ index: 0, text: 'a' }, { index: 0, text: 'b' }] },
    { textFragment: { index: 0, text: '{{schedule}}' } }, { text: 'whole', textFragment: { index: 0, text: 'part' } }])
    assert.throws(() => normalized(patch));
});

test('Reset restores only the edited declaration and preserves unrelated edits and author priorities', () => {
  const { restoreDeclaration } = window.TemplateCanvasEditor;
  const author = 'color:red; font-size: 18px; border:1px solid black; FONT-SIZE:20px !important; width: auto;';
  const edited = 'color:red; border:1px solid black; width:240px !important; font-size:36px !important;';
  assert.equal(restoreDeclaration(edited, author, 'font-size'),
    'color:red; font-size: 18px; border:1px solid black; FONT-SIZE:20px !important; width:240px !important;');
  assert.equal(restoreDeclaration('color:red; width:240px !important;', null, 'width'), 'color:red;');
  assert.equal(restoreDeclaration('width:240px !important;', null, 'width'), '');
});

test('Reset is an allowlisted separate operation rather than arbitrary CSS removal', () => {
  assert.deepEqual(normalized({ reset: 'width' }), { reset: 'width' });
  assert.deepEqual(normalized({ scope: 'state', reset: 'backgroundColor' }), { scope: 'state', reset: 'backgroundColor' });
  for (const patch of [{ reset: 'background' }, { reset: 'fontSize', color: '#123456' }, { reset: ['width'] }])
    assert.throws(() => normalized(patch));
});

test('Flow moves admit list items in their list and reject table or inline nodes', () => {
  const { canReorder } = window.TemplateCanvasEditor;
  const node = (tag, parent) => ({ localName: tag, parentElement: parent ? { localName: parent } : null });
  for (const [tag, parent] of [['p', 'main'], ['section', 'div'], ['li', 'ul'], ['li', 'ol'], ['div', 'li']])
    assert.equal(canReorder(node(tag, parent)), true, tag + ' in ' + parent);
  for (const [tag, parent] of [['span', 'p'], ['td', 'tr'], ['tr', 'tbody'], ['li', 'main'], ['p', 'ul'], ['p', 'p']])
    assert.equal(canReorder(node(tag, parent)), false, tag + ' in ' + parent);
});

test('Background metadata distinguishes transparency, alpha, gradients and composed states honestly', () => {
  const { backgroundKind } = window.TemplateCanvasEditor;
  assert.equal(backgroundKind({ backgroundColor: 'rgba(1, 2, 3, 0)' }), 'transparent');
  assert.equal(backgroundKind({ backgroundColor: 'rgba(1, 2, 3, 0.4)' }), 'complex');
  assert.equal(backgroundKind({ backgroundColor: 'rgb(1, 2, 3)' }), 'solid');
  assert.equal(backgroundKind({ backgroundColor: 'transparent', backgroundImage: 'linear-gradient(red,green)' }), 'complex');
  assert.equal(backgroundKind({ backgroundColor: 'rgb(1, 2, 3)' }, true), 'mixed');
});

// A small DOM fixture for core model tests. Real HTML parsing, layout and pointer capture
// are exercised separately by the PuppeteerSharp browser suite; this fixture models only
// the standard tree operations used by the source transaction, without external packages.
function modelEditor(markup) {
  const escape = text => String(text).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('"', '&quot;');
  class Node {
    constructor(document, tag, text = '') { this.ownerDocument = document; this.localName = tag; this.nodeType = tag ? 1 : 3; this.value = text; this.childNodes = []; this.attrs = new Map(); this.parentElement = null; }
    get children() { return this.childNodes.filter(node => node.nodeType === 1); }
    get textContent() { return this.nodeType === 3 ? this.value : this.childNodes.map(node => node.textContent).join(''); }
    set textContent(value) { if (this.nodeType === 3) this.value = value; else { this.childNodes = []; this.appendChild(this.ownerDocument.createTextNode(value)); } }
    get previousElementSibling() { const nodes = this.parentElement?.children || []; return nodes[nodes.indexOf(this) - 1] || null; }
    get nextElementSibling() { const nodes = this.parentElement?.children || []; return nodes[nodes.indexOf(this) + 1] || null; }
    get previousSibling() { const nodes = this.parentElement?.childNodes || []; return nodes[nodes.indexOf(this) - 1] || null; }
    get id() { return this.getAttribute('id') || ''; } set id(value) { this.setAttribute('id', value); }
    get style() { return new Proxy({}, { get: (_, name) => {
      const css = String(name).replace(/[A-Z]/g, match => '-' + match.toLowerCase());
      return (this.getAttribute('style') || '').split(';').map(part => part.trim()).filter(part => part.split(':')[0].trim() === css).pop()?.split(':').slice(1).join(':').replace(/!important/g, '').trim() || '';
    } }); }
    setAttribute(name, value) { this.attrs.set(name, String(value)); }
    getAttribute(name) { return this.attrs.get(name) ?? null; }
    hasAttribute(name) { return this.attrs.has(name); }
    removeAttribute(name) { this.attrs.delete(name); }
    appendChild(node) { this.insertBefore(node, null); return node; }
    append(...nodes) { nodes.forEach(node => this.appendChild(node)); }
    insertBefore(node, before) {
      node.remove(); const position = before ? this.childNodes.indexOf(before) : this.childNodes.length;
      if (position < 0) throw new Error('NotFoundError'); this.childNodes.splice(position, 0, node); node.parentElement = this; return node;
    }
    remove() { if (this.parentElement) { const nodes = this.parentElement.childNodes; nodes.splice(nodes.indexOf(this), 1); this.parentElement = null; } }
    after(node) { const nodes = this.parentElement.childNodes; this.parentElement.insertBefore(node, nodes[nodes.indexOf(this) + 1] || null); }
    before(node) { this.parentElement.insertBefore(node, this); }
    querySelectorAll(selector) {
      const matches = node => selector === '*' || selector === '[id]' && node.hasAttribute('id') || selector === '[style]' && node.hasAttribute('style') || node.localName === selector;
      return this.children.flatMap(node => [...(matches(node) ? [node] : []), ...node.querySelectorAll(selector)]);
    }
    querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
    cloneNode(deep) { const node = new Node(this.ownerDocument, this.localName, this.value); node.attrs = new Map(this.attrs); if (deep) this.childNodes.forEach(child => node.append(child.cloneNode(true))); return node; }
    get outerHTML() { if (this.nodeType === 3) return escape(this.value); return '<' + this.localName + [...this.attrs].map(([key, value]) => ' ' + key + '="' + escape(value) + '"').join('') + '>' + this.childNodes.map(node => node.outerHTML).join('') + '</' + this.localName + '>'; }
  }
  class DOMParser {
    parseFromString(html) {
      const doc = { createElement: tag => new Node(doc, tag), createTextNode: text => new Node(doc, null, text) };
      const root = new Node(doc, '#root'), stack = [root];
      for (const token of html.match(/<[^>]*>|[^<]+/g) || []) {
        if (/^<!/.test(token)) continue;
        if (/^<\//.test(token)) { stack.pop(); continue; }
        if (token[0] === '<') {
          const tag = /^<([a-z0-9]+)/i.exec(token)[1].toLowerCase(), node = doc.createElement(tag);
          for (const attribute of token.matchAll(/\s([\w-]+)="([^"]*)"/g)) node.setAttribute(attribute[1], attribute[2].replaceAll('&quot;', '"').replaceAll('&lt;', '<').replaceAll('&amp;', '&'));
          stack.at(-1).append(node); stack.push(node);
        } else stack.at(-1).append(doc.createTextNode(token.replaceAll('&quot;', '"').replaceAll('&lt;', '<').replaceAll('&amp;', '&')));
      }
      doc.documentElement = root.children[0]; doc.head = doc.documentElement.querySelector('head'); doc.body = doc.documentElement.querySelector('body');
      doc.querySelector = selector => doc.documentElement.querySelector(selector);
      doc.getElementById = id => doc.documentElement.querySelectorAll('[id]').find(node => node.id === id) || null;
      return doc;
    }
  }
  let value = '<!doctype html><html><head></head><body>' + markup + '</body></html>', metadata = null, rejected = false;
  const errors = [], isolatedWindow = { DOMParser };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../wwwroot/template-field-tags.js'), 'utf8'), { window: isolatedWindow });
  vm.runInNewContext(source, { window: isolatedWindow });
  const api = isolatedWindow.TemplateCanvasEditor.create({ getSource: () => value, getFrame: () => null,
    onChange(next, info) { metadata = info; if (rejected) return false; value = next; return true; }, onError: error => errors.push(error.message) });
  const flatten = nodes => nodes.flatMap(node => [node, ...flatten(node.children)]);
  return { api, library: isolatedWindow.TemplateCanvasEditor, errors, nodes: () => flatten(api.getStructure()), get source() { return value; }, set source(next) { value = next; }, get metadata() { return metadata; }, reject: () => { rejected = true; } };
}

test('Structure names dynamic labels without altering the tokens sent to the bot', () => {
  const page = modelEditor('<main><p>{{region}} · {{date}}</p><p>{{address}} {{group}}</p><section>{{schedule}}</section></main>');
  const [date, address] = page.api.getStructure()[0].children;
  assert.equal(date.label, 'Область · Дата');
  assert.equal(address.label, 'Адреса · Група');
  assert.equal(address.target.text, '{{address}} {{group}}');
});

test('Structure protects the generated group and author identity survives duplicate, delete and same-parent reorder', () => {
  const page = modelEditor('<main><p>A</p><p>B</p><section>{{schedule}}</section><ul><li>C</li><li>D</li></ul></main>');
  const a = page.nodes().find(node => node.label.endsWith(': A')), b = page.nodes().find(node => node.label.endsWith(': B'));
  const generated = page.nodes().find(node => node.generated);
  assert.equal(page.nodes()[0].kind, 'block');
  assert.equal(generated.canReorder, false); assert.equal(generated.target.canDelete, false);
  assert.equal(page.api.selectById(b.id), true);
  assert.equal(page.api.act('duplicate'), true);
  const duplicate = page.api.getSelection().id;
  assert.notEqual(duplicate, b.id);
  assert.equal(page.nodes().find(node => node.id === b.id).label, b.label);
  assert.equal(page.api.reorder(b.id, a.id), true);
  assert.ok(page.source.indexOf('<p>B</p>') < page.source.indexOf('<p>A</p>'));
  assert.equal(page.api.selectById(duplicate), true); assert.equal(page.api.act('remove'), true);
  assert.ok(page.nodes().some(node => node.id === b.id)); assert.ok(!page.nodes().some(node => node.id === duplicate));
  const c = page.nodes().find(node => node.label.endsWith(': C'));
  assert.equal(page.api.reorder(c.id, a.id), false);
  assert.match(page.errors.at(-1), /одного рівня/);
  assert.doesNotMatch(page.source, /data-template-node|__templateCanvasIdentity|node-1-/);
});

test('Text fragments preserve rich siblings and reset journal follows identity through reorder and Undo restoration', () => {
  const page = modelEditor('<main><p style="color:red; font-size:18px;">до <strong>{{date}}</strong> після</p><p>Другий</p><section>{{schedule}}</section></main>');
  const first = page.nodes().find(node => node.target.tag === 'p');
  page.api.selectById(first.id);
  assert.deepEqual(JSON.parse(JSON.stringify(page.api.getSelection().textFragments)), [{ index: 0, text: 'до ' }, { index: 2, text: ' після' }]);
  assert.throws(() => page.api.change({ text: 'whole caption' }), /фрагмент/);
  assert.equal(page.api.change({ textFragment: { index: 2, text: ' згодом' } }), true);
  assert.match(page.source, /до <strong>\{\{date\}\}<\/strong> згодом/);
  page.api.change({ fontSize: 36 }); const afterFont = page.api.captureState();
  assert.equal(Object.keys(afterFont.journal).length, 1);
  assert.equal(Object.keys(page.metadata.previousCanvasState.journal).length, 0);
  page.api.change({ color: '#123456' }); page.api.reorder(first.id, null);
  page.api.selectById(first.id); page.api.change({ reset: 'fontSize' });
  assert.match(page.source, /font-size:18px/); assert.match(page.source, /color: #123456 !important/);
  page.source = afterFont.source; assert.equal(page.api.restoreState(afterFont), true);
  page.api.selectById(first.id); page.api.change({ reset: 'fontSize' });
  assert.match(page.source, /font-size:18px/); assert.match(page.source, /color:red/);
  page.api.resetLineage();
  assert.notEqual(page.nodes().find(node => node.target.tag === 'p').id, first.id);
  assert.equal(Object.keys(page.api.captureState().journal).length, 0);
});

test('Rejected source transactions retain the previous identity, journal and source', () => {
  const page = modelEditor('<main><p>A</p><section>{{schedule}}</section></main>');
  const first = page.nodes().find(node => node.target.tag === 'p'); page.api.selectById(first.id);
  const previous = page.source; page.reject();
  assert.equal(page.api.change({ width: 200 }), false);
  assert.equal(page.source, previous); assert.equal(Object.keys(page.api.captureState().journal).length, 0);
  assert.equal(page.api.getSelection().id, first.id);
});

test('The generated group keeps its real sibling order and is a safe drop anchor without being movable', () => {
  const page = modelEditor('<main><h1>A</h1>{{schedule}}<p>B</p></main>');
  const main = page.api.getStructure()[0], [heading, generated, paragraph] = main.children;
  assert.equal(generated.kind, 'generated');
  // Adjacent element siblings can still have the protected schedule text between them.
  assert.equal(page.api.reorder(heading.id, paragraph.id), true);
  assert.match(page.source, /\{\{schedule\}\}<h1>A<\/h1><p>B<\/p>/);
  assert.equal(page.api.reorder(paragraph.id, generated.id), true);
  assert.match(page.source, /<p>B<\/p>\{\{schedule\}\}<h1>A<\/h1>/);
  assert.equal(page.api.reorder(generated.id, heading.id), false);
  assert.equal((page.source.match(/\{\{schedule\}\}/g) || []).length, 1);
});

test('All six split states and all-slot scope reject flattening while solid state edits remain available', () => {
  const page = modelEditor('<main><section>{{schedule}}</section></main>');
  for (const state of ['first', 'second', 'mfirst', 'msecond', 'nmfirst', 'nmsecond']) {
    const target = { kind: 'slot', variant: 'schedule-slot', scope: 'state', state };
    assert.throws(() => page.library.apply(page.source, target, { backgroundColor: '#123456' }), /палітру/);
    assert.match(page.library.apply(page.source, target, { fontSize: 20 }), /font-size:20px!important/);
  }
  assert.throws(() => page.library.apply(page.source, { kind: 'slot', variant: 'schedule-slot', scope: 'all', state: 'yes' },
    { backgroundColor: '#123456' }), /палітру/);
  assert.match(page.library.apply(page.source, { kind: 'slot', variant: 'schedule-slot', scope: 'state', state: 'yes' },
    { backgroundColor: '#123456' }), /background:#123456!important/);
});

test('Property history groups stay stable per field while gestures and reset are independent transactions', () => {
  const page = modelEditor('<main><p>A <strong>{{date}}</strong> B</p><section>{{schedule}}</section></main>');
  page.api.selectById(page.nodes().find(node => node.target.tag === 'p').id);
  page.api.change({ fontSize: 20 }); const first = page.metadata.historyGroup;
  page.api.change({ fontSize: 24 }); assert.equal(page.metadata.historyGroup, first);
  assert.equal(page.api.change({ fontSize: 24 }), false);
  page.api.change({ textFragment: { index: 0, text: 'Before ' } }); const textFirst = page.metadata.historyGroup;
  page.api.change({ textFragment: { index: 2, text: ' After' } }); assert.notEqual(page.metadata.historyGroup, textFirst);
  page.api.change({ width: 240 }, { historyGroup: null }); assert.equal(page.metadata.historyGroup, null);
  page.api.change({ reset: 'fontSize' }); assert.equal(page.metadata.historyGroup, null);
});

test('Head-only design changes retain author identity and reset provenance until a new document lineage', () => {
  const page = modelEditor('<main><p>A</p><section>{{schedule}}</section></main>');
  const first = page.nodes().find(node => node.target.tag === 'p'); page.api.selectById(first.id); page.api.change({ width: 240 });
  page.source = page.source.replace('</head>', '<style>body{color:red}</style></head>');
  assert.equal(page.nodes().find(node => node.target.tag === 'p').id, first.id);
  assert.equal(Object.keys(page.api.captureState().journal).length, 1);
  page.api.resetLineage(); assert.equal(Object.keys(page.api.captureState().journal).length, 0);
  assert.notEqual(page.nodes().find(node => node.target.tag === 'p').id, first.id);
});
