const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../wwwroot/schedule-template-core.js'), 'utf8');

function preview() {
  const CSS = { supports() { throw new Error('Preview sizing must work without CSS zoom support detection.'); } };
  const window = { CSS };
  vm.runInNewContext(source, { window, CSS, TextEncoder });
  const canvas = { style: {} };
  const frame = { style: {}, parentElement: canvas, srcdoc: '<!doctype html><html><body>24 hours</body></html>' };
  return { frame, canvas, fit: options => window.ScheduleTemplateCore.fitPreview(frame, options) };
}

function assertSize(actual, expected) {
  assert.ok(Math.abs(actual - expected) < 0.000001, `Expected ${actual} to equal ${expected}.`);
}

function assertLayout(page, result, width, height, expectedScale) {
  assertSize(result.scale, expectedScale);
  assertSize(result.width, width * expectedScale);
  assertSize(result.height, height * expectedScale);
  assertSize(parseFloat(page.canvas.style.width), result.width);
  assertSize(parseFloat(page.canvas.style.height), result.height);
  assert.equal(page.canvas.style.position, 'relative');
  assert.equal(page.canvas.style.overflow, 'hidden');
  // The document keeps its production viewport; only its final painted surface shrinks.
  assert.equal(page.frame.style.width, width + 'px');
  assert.equal(page.frame.style.height, height + 'px');
  assert.equal(page.frame.style.position, 'absolute');
  assert.match(page.frame.style.transformOrigin, /^0(?:px)? 0(?:px)?$/);
  const transform = /^scale\(([^)]+)\)$/.exec(page.frame.style.transform);
  assert.ok(transform, 'The iframe must scale with a transform independently of CSS zoom.');
  assertSize(Number(transform[1]), expectedScale);
  assert.equal(String(page.frame.style.zoom), '1');
}

test('Phone previews preserve the native iframe viewport and reserve the complete scaled document height', () => {
  for (const availableWidth of [197, 291, 344]) {
    const page = preview();
    const document = page.frame.srcdoc;
    const result = page.fit({ width: 860, height: 900, availableWidth });
    assertLayout(page, result, 860, 900, availableWidth / 860);
    assertSize(result.width, availableWidth);
    assert.equal(page.frame.srcdoc, document);
  }
});

test('Tall regional previews reserve all rows at phone size without changing the regional document viewport', () => {
  const page = preview();
  const result = page.fit({ width: 1120, height: 3250, availableWidth: 256 });
  assertLayout(page, result, 1120, 3250, 256 / 1120);
  assertSize(result.width, 256);
  assert.ok(result.height > 700, 'The canvas must account for the entire tall regional schedule.');
});

test('Fit mode never enlarges a template when the desktop viewport is wider than its original size', () => {
  const page = preview();
  assertLayout(page, page.fit({ width: 860, height: 900, availableWidth: 1600, scale: 'fit' }), 860, 900, 1);
});

test('Switching between fit and 100% updates both the iframe transform and its scrollable canvas', () => {
  const page = preview();
  assertLayout(page, page.fit({ width: 1120, height: 1500, availableWidth: 320 }), 1120, 1500, 320 / 1120);
  assertLayout(page, page.fit({ width: 1120, height: 1500, availableWidth: 320, scale: 1 }), 1120, 1500, 1);
  assertLayout(page, page.fit({ width: 1120, height: 1500, availableWidth: 640, scale: 'fit' }), 1120, 1500, 640 / 1120);
});

test('Resizing a preview replaces previous zoom styling while keeping its native dimensions stable', () => {
  const page = preview();
  Object.assign(page.frame.style, { zoom: '0.3', width: '258px', height: '270px' });
  assertLayout(page, page.fit({ width: 860, height: 900, availableWidth: 300 }), 860, 900, 300 / 860);
  assertLayout(page, page.fit({ width: 860, height: 900, availableWidth: 600 }), 860, 900, 600 / 860);
});
