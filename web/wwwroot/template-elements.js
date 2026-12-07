(function (global) {
    'use strict';

    // This list belongs to the trusted editor, never to the exported template.
    function create(options = {}) {
        const document = options.document || global.document;
        const root = document.getElementById('templateElements');
        if (!root) return null;
        const nodes = new Map(), collapsed = new Set();
        const list = document.createElement('ol');
        list.className = 'element-list'; root.append(list);
        const announcement = document.getElementById('elementsStatus');
        let structure = [], items = new Map(), selectedId = null, drag = null, destroyed = false;
        const announce = text => { if (announcement) announcement.textContent = text; };
        const button = (label, className) => {
            const node = document.createElement('button'); node.type = 'button';
            node.className = className; node.textContent = label; return node;
        };
        const revision = () => options.getRevision?.();
        function rowFor(item) {
            let entry = nodes.get(item.id);
            if (entry) return entry;
            const li = document.createElement('li'), row = document.createElement('div');
            li.dataset.elementId = item.id; row.className = 'element-row';
            const toggle = button('›', 'element-toggle');
            const handle = button('⠿', 'element-reorder'); handle.dataset.reorderHandle = item.id;
            const select = button('', 'element-select'); select.dataset.selectElement = item.id;
            const actions = document.createElement('div'); actions.className = 'element-actions';
            actions.setAttribute('role', 'group'); actions.setAttribute('aria-label', 'Дії з блоком');
            const actionButtons = {};
            for (const [action, label, title] of [['up', '↑', 'Перемістити вище'], ['down', '↓', 'Перемістити нижче'],
                ['duplicate', '⧉', 'Дублювати блок'], ['remove', '×', 'Видалити блок']]) {
                const actionButton = button(label, 'element-action');
                actionButton.dataset.elementAction = action; actionButton.title = title; actionButton.setAttribute('aria-label', title);
                actionButton.addEventListener('click', () => {
                    if (actionButton.disabled || drag) return;
                    const siblings = siblingsOf(item.id), index = siblings.findIndex(other => other.id === item.id);
                    const neighbour = siblings[index + 1]?.id || siblings[index - 1]?.id;
                    if (options.onAction?.(action, item.id) === false) return;
                    render();
                    const current = nodes.get(options.getSelection?.()?.id) || nodes.get(item.id) || nodes.get(neighbour);
                    if (current) {
                        const preferred = current.actionButtons[action];
                        const focus = preferred && !preferred.disabled ? preferred
                            : ['up', 'down'].map(name => current.actionButtons[name]).find(field => !field.disabled) || current.select;
                        focus.focus({ preventScroll: true }); current.row.scrollIntoView({ block: 'nearest' });
                    }
                    announce(({ up: 'Блок переміщено вище.', down: 'Блок переміщено нижче.', duplicate: 'Блок дубльовано.', remove: 'Блок видалено.' })[action]);
                });
                actionButtons[action] = actionButton; actions.append(actionButton);
            }
            const children = document.createElement('ol'); children.className = 'element-list';
            toggle.addEventListener('click', () => {
                if (collapsed.has(item.id)) collapsed.delete(item.id); else collapsed.add(item.id);
                render();
            });
            select.addEventListener('click', () => options.onSelect?.(item.id, { properties: true }));
            handle.addEventListener('pointerdown', grab);
            row.append(toggle, handle, select); li.append(row, actions, children);
            entry = { li, row, toggle, handle, select, actions, actionButtons, children };
            nodes.set(item.id, entry); return entry;
        }
        function reconcile(parent, children, seen, parentId = null) {
            let position = parent.firstElementChild;
            for (const item of children) {
                if (!item || typeof item.id !== 'string') continue;
                items.set(item.id, { ...item, parentId: item.parentId ?? parentId }); seen.add(item.id);
                const entry = rowFor(item), target = item.target || item;
                if (entry.li !== position) {
                    if (typeof parent.moveBefore === 'function' && entry.li.isConnected) parent.moveBefore(entry.li, position);
                    else parent.insertBefore(entry.li, position);
                }
                position = entry.li.nextElementSibling;
                const label = String(item.label || target.label || 'Блок');
                entry.select.textContent = label; entry.select.title = label;
                entry.select.disabled = item.canSelect === false;
                entry.handle.disabled = !item.canReorder;
                entry.handle.setAttribute('aria-label', 'Перетягнути блок: ' + label);
                entry.handle.title = item.canReorder ? 'Перетягнути між сусідніми блоками' : 'Цей елемент не можна перетягувати';
                const nested = Array.isArray(item.children) ? item.children : [];
                entry.toggle.hidden = !nested.length; entry.toggle.disabled = !nested.length;
                entry.toggle.setAttribute('aria-label', (collapsed.has(item.id) ? 'Розгорнути: ' : 'Згорнути: ') + label);
                entry.toggle.setAttribute('aria-expanded', String(!collapsed.has(item.id)));
                entry.children.hidden = collapsed.has(item.id);
                entry.children.id = 'element-children-' + item.id.replace(/[^a-zA-Z0-9_-]/g, '-');
                entry.toggle.setAttribute('aria-controls', entry.children.id);
                const capabilities = { up: target.canMoveUp, down: target.canMoveDown, duplicate: target.canDuplicate, remove: target.canDelete };
                for (const [action, field] of Object.entries(entry.actionButtons)) {
                    field.disabled = !capabilities[action]; field.setAttribute('aria-label', field.title + ': ' + label);
                }
                entry.actions.hidden = !Object.values(capabilities).some(Boolean);
                entry.li.classList.toggle('element-generated', item.generated === true || item.kind === 'generated');
                reconcile(entry.children, nested, seen, item.id);
            }
        }
        function syncSelection() {
            const selected = options.getSelection?.(), nextId = selected?.id || null;
            if (nextId !== selectedId) {
                // Selecting on the canvas reveals its ancestors in the navigator.
                for (let item = items.get(nextId); item?.parentId; item = items.get(item.parentId)) collapsed.delete(item.parentId);
                for (const [id, entry] of nodes) entry.children.hidden = collapsed.has(id);
            }
            selectedId = nextId; root.dataset.selectedId = nextId || '';
            for (const [id, entry] of nodes) {
                entry.li.classList.toggle('is-selected', id === selectedId);
                if (id === selectedId) entry.select.setAttribute('aria-current', 'true'); else entry.select.removeAttribute('aria-current');
                entry.toggle.setAttribute('aria-expanded', String(!collapsed.has(id)));
            }
            const parent = document.getElementById('selectCanvasParent');
            if (parent) parent.disabled = !selected?.parentId;
        }
        function render() {
            if (destroyed) return;
            const focused = document.activeElement;
            if (drag && revision() !== drag.revision) cancel();
            structure = options.getStructure?.() || [];
            items = new Map(); const seen = new Set();
            reconcile(list, structure, seen);
            for (const [id, entry] of nodes) if (!seen.has(id)) { entry.li.remove(); nodes.delete(id); collapsed.delete(id); }
            syncSelection();
            if (focused?.isConnected && document.activeElement !== focused && root.contains(focused)) focused.focus({ preventScroll: true });
        }
        function siblingsOf(id) {
            const item = items.get(id);
            if (!item) return [];
            return item.parentId ? items.get(item.parentId)?.children || [] : structure;
        }
        function updateDrop(x, y) {
            if (!drag?.started) return;
            let hit = document.elementFromPoint(x, y)?.closest?.('[data-element-id]');
            const source = items.get(drag.id);
            while (hit && items.get(hit.dataset.elementId)?.parentId !== source?.parentId)
                hit = hit.parentElement?.closest?.('[data-element-id]');
            const target = hit && items.get(hit.dataset.elementId);
            drag.valid = false; drag.marker.hidden = true;
            if (!source || !target || source.parentId !== target.parentId) return;
            const entry = nodes.get(target.id), rect = entry.li.getBoundingClientRect();
            if (x < rect.left - 24 || x > rect.right + 24) return;
            const siblings = siblingsOf(source.id), index = siblings.findIndex(item => item.id === target.id);
            const after = y >= rect.top + rect.height / 2;
            drag.beforeId = after ? siblings[index + 1]?.id || null : target.id;
            drag.valid = true; drag.marker.hidden = false;
            Object.assign(drag.marker.style, { left: rect.left + 'px', top: (after ? rect.bottom : rect.top) + 'px', width: rect.width + 'px' });
        }
        function scrollDrag(now) {
            if (!drag?.started) return;
            let panel = document.getElementById('elementsPanel');
            while (panel && panel !== document.body && !(panel.scrollHeight > panel.clientHeight + 1
                && /^(auto|scroll)$/.test(global.getComputedStyle(panel).overflowY))) panel = panel.parentElement;
            const box = panel && panel !== document.body ? panel.getBoundingClientRect() : null;
            const elapsed = Math.min(32, now - (drag.lastFrame || now)); drag.lastFrame = now;
            if (box && drag.x >= box.left && drag.x <= box.right && drag.y >= box.top - 16 && drag.y <= box.bottom + 16) {
                const edge = 32, delta = drag.y < box.top + edge ? -elapsed * .5 : drag.y > box.bottom - edge ? elapsed * .5 : 0;
                if (delta) { panel.scrollTop += delta; updateDrop(drag.x, drag.y); }
            }
            drag.animation = global.requestAnimationFrame(scrollDrag);
        }
        function grab(event) {
            if (drag || event.button > 0 || event.isPrimary === false) return;
            const handle = event.currentTarget, id = handle.dataset.reorderHandle;
            if (!items.get(id)?.canReorder) return;
            const marker = document.createElement('div'); marker.className = 'element-drop-marker';
            marker.setAttribute('aria-hidden', 'true'); marker.hidden = true; root.append(marker);
            drag = { id, handle, marker, pointerId: event.pointerId, revision: revision(), x: event.clientX, y: event.clientY,
                startX: event.clientX, startY: event.clientY, started: false, valid: false, beforeId: null, animation: 0 };
            try { handle.setPointerCapture(event.pointerId); }
            catch { cancel(); return; } // Without capture a release outside the handle cannot safely complete this gesture.
            handle.addEventListener('pointermove', move); handle.addEventListener('pointerup', release);
            handle.addEventListener('pointercancel', cancelPointer); handle.addEventListener('lostpointercapture', cancelPointer);
        }
        function move(event) {
            if (!drag || event.pointerId !== drag.pointerId) return;
            if (revision() !== drag.revision) { cancel(); return; }
            drag.x = event.clientX; drag.y = event.clientY;
            if (!drag.started && Math.hypot(drag.x - drag.startX, drag.y - drag.startY) < 6) return;
            event.preventDefault();
            if (!drag.started) {
                drag.started = true; nodes.get(drag.id)?.li.classList.add('is-dragging');
                drag.animation = global.requestAnimationFrame(scrollDrag);
            }
            updateDrop(drag.x, drag.y);
        }
        function cleanup() {
            if (!drag) return null;
            const active = drag; drag = null;
            global.cancelAnimationFrame(active.animation);
            const handle = active.handle;
            handle.removeEventListener('pointermove', move); handle.removeEventListener('pointerup', release);
            handle.removeEventListener('pointercancel', cancelPointer); handle.removeEventListener('lostpointercapture', cancelPointer);
            try { if (handle.hasPointerCapture?.(active.pointerId)) handle.releasePointerCapture(active.pointerId); } catch {}
            active.marker.remove(); nodes.get(active.id)?.li.classList.remove('is-dragging');
            return active;
        }
        function release(event) {
            if (!drag || event.pointerId !== drag.pointerId) return;
            const active = cleanup();
            if (!active.started || !active.valid || revision() !== active.revision) return;
            const siblings = siblingsOf(active.id), index = siblings.findIndex(item => item.id === active.id);
            if (active.beforeId === active.id || active.beforeId === (siblings[index + 1]?.id || null)) return;
            try {
                if (options.onReorder?.(active.id, active.beforeId) === false) return;
                render();
                const item = items.get(active.id), position = siblingsOf(active.id).findIndex(other => other.id === active.id) + 1;
                announce((item?.label || 'Блок') + ': позиція ' + position + '.');
                nodes.get(active.id)?.handle.focus({ preventScroll: true });
                nodes.get(active.id)?.row.scrollIntoView({ block: 'nearest' });
            } catch (error) { options.onError?.(error); }
        }
        function cancelPointer(event) { if (drag && event.pointerId === drag.pointerId) cancel(); }
        function cancel() { const active = cleanup(); if (active?.started) announce('Переміщення скасовано.'); }
        function keydown(event) {
            if (event.key === 'Escape' && drag) { event.preventDefault(); event.stopPropagation(); cancel(); }
        }
        document.addEventListener('keydown', keydown, true);
        render();
        return { render, syncSelection, cancelGesture: cancel, isGestureActive: () => Boolean(drag),
            destroy() { cancel(); destroyed = true; document.removeEventListener('keydown', keydown, true); root.replaceChildren(); nodes.clear(); } };
    }
    global.TemplateElements = Object.freeze({ create });
})(window);
