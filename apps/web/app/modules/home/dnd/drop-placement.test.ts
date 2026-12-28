import { test } from 'node:test';
import assert from 'node:assert/strict';
import { AGENDA_DND_ANNOUNCEMENTS } from './announcements';
import {
  AGENDA_AUTO_SCROLL,
  AUTO_SCROLL_EDGE_RATIO,
  MOUSE_DND_DISTANCE_PX,
  TOUCH_DND_DELAY_MS,
  TOUCH_DND_TOLERANCE_PX,
} from './constants';
import { createDropHintStore } from './drop-hint';
import { placementAtPoint } from './drop-placement';
import { dragPointerPoint, grabOffsetInRect } from './pointer';

test('placementAtPoint: pointer half decides before/after', () => {
  const row = { left: 0, top: 100, height: 40 };
  assert.equal(placementAtPoint({ x: 10, y: 110 }, row), 'before');
  assert.equal(placementAtPoint({ x: 10, y: 120 }, row), 'before');
  assert.equal(placementAtPoint({ x: 10, y: 121 }, row), 'after');
  assert.equal(placementAtPoint({ x: 10, y: 150 }, row), 'after');
});

test('drag pointer helpers: mouse and touch coordinates', () => {
  const mouse = { clientX: 42, clientY: 24 } as MouseEvent;
  assert.deepEqual(dragPointerPoint(mouse, { x: 5, y: -2 }), {
    x: 47,
    y: 22,
  });
  const touch = {
    touches: [{ clientX: 10, clientY: 20 }],
  } as unknown as Event;
  assert.deepEqual(grabOffsetInRect({ x: 15, y: 35 }, { left: 10, top: 20 }), {
    x: 5,
    y: 15,
  });
  assert.deepEqual(dragPointerPoint(touch, { x: 3, y: 4 }), { x: 13, y: 24 });
});

test('dnd constants: match the Board values and constrain autoScroll', () => {
  assert.equal(MOUSE_DND_DISTANCE_PX, 8);
  assert.equal(TOUCH_DND_DELAY_MS, 250);
  assert.equal(TOUCH_DND_TOLERANCE_PX, 8);
  assert.ok(AUTO_SCROLL_EDGE_RATIO > 0 && AUTO_SCROLL_EDGE_RATIO <= 0.1);
  const autoScroll = AGENDA_AUTO_SCROLL;
  assert.ok(
    typeof autoScroll === 'object' &&
      autoScroll.threshold?.y === AUTO_SCROLL_EDGE_RATIO &&
      (autoScroll.acceleration ?? 10) <= 4,
  );
});

test('announcements: cancel says cancelled and messages are title-based', () => {
  const active = {
    data: { current: { title: 'Write the report' } },
  } as unknown as Parameters<
    typeof AGENDA_DND_ANNOUNCEMENTS.onDragStart
  >[0]['active'];
  const over = {
    data: { current: { label: 'Tomorrow' } },
  } as unknown as Parameters<
    typeof AGENDA_DND_ANNOUNCEMENTS.onDragOver
  >[0]['over'];
  assert.equal(
    AGENDA_DND_ANNOUNCEMENTS.onDragStart({ active }),
    'Picked up Write the report.',
  );
  assert.equal(
    AGENDA_DND_ANNOUNCEMENTS.onDragOver({ active, over }),
    'Moved Write the report over Tomorrow.',
  );
  assert.equal(
    AGENDA_DND_ANNOUNCEMENTS.onDragEnd({ active, over: null }),
    'Dropped Write the report outside a drop target.',
  );
  const cancel = AGENDA_DND_ANNOUNCEMENTS.onDragCancel({ active, over: null });
  assert.ok(cancel?.includes('Cancelled'));
  assert.ok(!cancel?.includes('dropped'));
});

test('drop hint store: updates only on change', () => {
  const store = createDropHintStore();
  let calls = 0;
  const unsubscribe = store.subscribe(() => {
    calls += 1;
  });
  store.set({ targetId: 'a', placement: 'before' });
  store.set({ targetId: 'a', placement: 'before' });
  store.set({ targetId: 'a', placement: 'after' });
  store.clear();
  store.clear();
  assert.equal(calls, 3);
  assert.equal(store.getSnapshot(), null);
  unsubscribe();
});
