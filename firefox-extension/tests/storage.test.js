const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const storage = require('../storage.js');

test('segment defaults use four and preserve valid boundary values', () => {
  assert.equal(storage.cleanDefaults({}).segments, 4);
  assert.equal(storage.cleanDefaults({ segments: 1 }).segments, 1);
  assert.equal(storage.cleanDefaults({ segments: 8 }).segments, 8);
});

test('legacy preferences use smart mode and the new limits round trip', () => {
  assert.equal(storage.cleanDefaults({ segments: 4 }).downloadMode, 'smart');
  for (const downloadMode of ['fixed', 'capped']) {
    const saved = storage.cleanDefaults({ downloadMode, segments: 65535, targetDir: 'saved' });
    assert.equal(saved.segments, 65535);
    assert.equal(saved.downloadMode, downloadMode);
    assert.equal(saved.targetDir, 'saved');
  }
});

test('invalid stored segment values reset to smart mode', () => {
  for (const value of [0, 65536, 2.5, 'four', null]) {
    assert.equal(storage.cleanDefaults({ segments: value, downloadMode: 'fixed' }).downloadMode, 'smart');
  }
});

test('settings page exposes a bounded segment control', () => {
  const html = fs.readFileSync(path.join(__dirname, '..', 'settings.html'), 'utf8');
  assert.match(html, /id="segments"/);
  assert.match(html, /min="1"/);
  assert.match(html, /max="65535"/);
  assert.match(html, /id="download-mode"/);
});