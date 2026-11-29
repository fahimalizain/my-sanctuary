// The store reads localStorage on every call (no import-time read), so the DOM
// only has to exist before the module is imported — installDom() at the top,
// dynamic import in `before`.

import { afterEach, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { installDom } from './components/install-dom';

installDom();

type Store = typeof import('./viewport-start-store');

let VIEWPORT_START_STORAGE_KEY: string;
let getViewportStart: Store['getViewportStart'];
let setViewportStart: Store['setViewportStart'];
let subscribeViewportStart: Store['subscribeViewportStart'];

before(async () => {
  const range = await import('./lib/initial-strip-range');
  VIEWPORT_START_STORAGE_KEY = range.VIEWPORT_START_STORAGE_KEY;
  const store = await import('./viewport-start-store');
  getViewportStart = store.getViewportStart;
  setViewportStart = store.setViewportStart;
  subscribeViewportStart = store.subscribeViewportStart;
});

afterEach(() => {
  window.localStorage.removeItem(VIEWPORT_START_STORAGE_KEY);
});

test('getViewportStart: reads the stored civil day, else null', () => {
  assert.equal(getViewportStart(), null, 'missing key → no stored viewport');

  window.localStorage.setItem(VIEWPORT_START_STORAGE_KEY, '2026-10-17');
  const stored = getViewportStart();
  assert.ok(stored);
  assert.deepEqual(stored, new Date(2026, 9, 17));
  assert.equal(stored.getHours(), 0, 'local midnight');

  window.localStorage.setItem(VIEWPORT_START_STORAGE_KEY, '2026-02-31');
  assert.equal(getViewportStart(), null, 'a rolled-over date is rejected');
});

test('setViewportStart: persists the civil day and notifies once on a change', () => {
  const notified: Array<Date | null> = [];
  const unsubscribe = subscribeViewportStart(() => {
    notified.push(getViewportStart());
  });

  setViewportStart(new Date(2026, 9, 17, 22, 45));
  assert.equal(
    window.localStorage.getItem(VIEWPORT_START_STORAGE_KEY),
    '2026-10-17',
    'persisted as the local day, not an instant',
  );
  assert.equal(notified.length, 1, 'one notification');

  // Same day, different time: no write, no notification.
  setViewportStart(new Date(2026, 9, 17, 6, 0));
  assert.equal(notified.length, 1, 'an unchanged day notifies nobody');

  setViewportStart(new Date(2026, 9, 18));
  assert.equal(notified.length, 2, 'a different day notifies');
  assert.deepEqual(notified[1], new Date(2026, 9, 18));

  unsubscribe();
  setViewportStart(new Date(2026, 9, 19));
  assert.equal(notified.length, 2, 'a dropped listener stays dropped');
});

test('subscribeViewportStart: an unsubscribed listener is never called again', () => {
  let notifications = 0;
  const unsubscribe = subscribeViewportStart(() => {
    notifications += 1;
  });

  setViewportStart(new Date(2026, 9, 17));
  assert.equal(notifications, 1);
  unsubscribe();
  setViewportStart(new Date(2026, 9, 18));
  assert.equal(notifications, 1);
  assert.deepEqual(
    getViewportStart(),
    new Date(2026, 9, 18),
    'the set applied',
  );
});

// Last: a failed write leaves the day in module memory for this session, which
// the other tests in this file must not inherit.
test('setViewportStart: a failed storage write still moves the viewport in-session', () => {
  const proto = window.Storage.prototype;
  const original = proto.setItem;
  proto.setItem = () => {
    throw new Error('QuotaExceededError');
  };

  try {
    assert.doesNotThrow(() => setViewportStart(new Date(2026, 10, 3)));
    assert.deepEqual(getViewportStart(), new Date(2026, 10, 3));
  } finally {
    proto.setItem = original;
  }
  assert.equal(
    window.localStorage.getItem(VIEWPORT_START_STORAGE_KEY),
    null,
    'a failed write leaves storage alone',
  );
  // A later successful write clears the in-memory fallback (storage wins again).
  setViewportStart(new Date(2026, 10, 4));
  assert.equal(
    window.localStorage.getItem(VIEWPORT_START_STORAGE_KEY),
    '2026-11-04',
  );
});
