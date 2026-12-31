import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  BOARD_AUTO_SCROLL,
  MOUSE_DND_DISTANCE_PX,
  TOUCH_DND_DELAY_MS,
  TOUCH_DND_TOLERANCE_PX,
  applyDragOverPreview,
  cloneBoardItems,
  columnOf,
  createBoardCollisionDetection,
  dropInsertIndex,
  isFlatDropNoop,
  pickPointerHit,
  previewBoardItems,
  removeFromPreview,
  resolveFlatColumnGapTarget,
  resolveFlatDropTarget,
} from './board-dnd';
import type { BoardColumnItems } from './board-dnd';
import type { PlannedBoardRow, TaskRecord, TaskStatus } from '../../types';
import { TERMINAL_COLUMN_CAP, applyOptimisticMove } from './board-model';
import { resolveBoardDragPreview } from './dnd/drag-preview';
import { InFlightCounter } from './dnd/moves/inflight';
import {
  capturePlannedRowPatches,
  captureTaskPatches,
  restorePlannedRowPatches,
  restorePlannedRowPatchesWithMeta,
  restoreTaskPatches,
  restoreTaskPatchesWithMeta,
  snapshotTask,
} from './dnd/optimistic-move';
import {
  applyPlannedAgendaMove,
  applyPlannedBoardReorder,
  movePlannedRowToDate,
  planDateGroupSlots,
  dateGroupId,
  dateHoverForDecision,
  dateTargetForOver,
} from './dated-column';
import type { DateGroup } from './dated-column';

/** Full 6-key board — tests pass only the columns they care about. */
function board(
  entries: Partial<Record<TaskStatus, string[]>>,
): BoardColumnItems {
  return {
    OPEN: [],
    PLANNED: [],
    IN_PROGRESS: [],
    WAITING: [],
    COMPLETED: [],
    DISCARDED: [],
    ...entries,
  };
}

/** A full Done/Discarded pile: `c-0` … `c-19`. */
function cappedPile(): string[] {
  return Array.from({ length: TERMINAL_COLUMN_CAP }, (_, i) => `c-${i}`);
}

// ── DnD activation constants (ADR 0002 § DnD) ───────────────────────────

test('MOUSE_DND_DISTANCE_PX keeps a click a click and a drag a drag', () => {
  assert.equal(MOUSE_DND_DISTANCE_PX, 8);
});

test('TOUCH_DND_DELAY_MS lets a swipe pan before a hold lifts the card', () => {
  assert.equal(TOUCH_DND_DELAY_MS, 250);
});

test('TOUCH_DND_TOLERANCE_PX cancels the lift once the finger moves', () => {
  assert.equal(TOUCH_DND_TOLERANCE_PX, 8);
});

// ── pickPointerHit (which pointer-within hit wins the drop) ──────────────

test('pickPointerHit: no hits resolve to null', () => {
  assert.equal(pickPointerHit([]), null);
});

test('pickPointerHit: only a column resolves to that column', () => {
  assert.equal(
    pickPointerHit([{ id: 'column:OPEN', type: 'column' }]),
    'column:OPEN',
  );
});

test('pickPointerHit: a card beats its parent column (insert, not append)', () => {
  assert.equal(
    pickPointerHit([
      { id: 'task-1', type: 'task' },
      { id: 'column:OPEN', type: 'column' },
    ]),
    'task-1',
  );
});

test('pickPointerHit: a card beats a column even when listed after it', () => {
  assert.equal(
    pickPointerHit([
      { id: 'column:OPEN', type: 'column' },
      { id: 'task-1', type: 'task' },
    ]),
    'task-1',
  );
});

test('pickPointerHit: two cards resolve to the first (nearest) card', () => {
  assert.equal(
    pickPointerHit([
      { id: 'task-1', type: 'task' },
      { id: 'task-2', type: 'task' },
    ]),
    'task-1',
  );
});

test('pickPointerHit: only unknown / missing types resolve to null', () => {
  assert.equal(pickPointerHit([{ id: 'task-1' }]), null);
  assert.equal(pickPointerHit([{ id: 'task-1' }, { id: 'task-2' }]), null);
});

test('pickPointerHit: a column wins over an unknown-type hit', () => {
  assert.equal(
    pickPointerHit([{ id: 'task-1' }, { id: 'column:OPEN', type: 'column' }]),
    'column:OPEN',
  );
});

test('pickPointerHit: a date-group body beats its parent column (append to the day)', () => {
  assert.equal(
    pickPointerHit([
      { id: 'planned-group:2026-11-21', type: 'date-group' },
      { id: 'column:PLANNED', type: 'column' },
    ]),
    'planned-group:2026-11-21',
  );
});

test('pickPointerHit: a date-group header/gap wins even when listed after the column', () => {
  // The group section (header + padding + body) is one droppable; the column
  // hit never wins over it, regardless of array order.
  assert.equal(
    pickPointerHit([
      { id: 'column:PLANNED', type: 'column' },
      { id: 'planned-group:2026-11-21', type: 'date-group' },
    ]),
    'planned-group:2026-11-21',
  );
});

test('pickPointerHit: a card beats its planned group and the column', () => {
  assert.equal(
    pickPointerHit([
      { id: 'task-1', type: 'task' },
      { id: 'planned-group:2026-11-21', type: 'date-group' },
      { id: 'column:PLANNED', type: 'column' },
    ]),
    'task-1',
  );
});

test('pickPointerHit: a planned group wins over an unknown-type hit', () => {
  assert.equal(
    pickPointerHit([
      { id: 'unknown' },
      { id: 'planned-group:undated', type: 'date-group' },
    ]),
    'planned-group:undated',
  );
});

test('pickPointerHit: two date-group hits resolve to the first (nearest)', () => {
  assert.equal(
    pickPointerHit([
      { id: 'planned-group:2026-11-21', type: 'date-group' },
      { id: 'planned-group:2026-11-22', type: 'date-group' },
    ]),
    'planned-group:2026-11-21',
  );
});

// ── columnOf (which preview column holds an id) ─────────────────────────

test('columnOf: reports the column holding the id', () => {
  const items = board({ OPEN: ['o-1'], PLANNED: ['p-1'] });
  assert.equal(columnOf(items, 'p-1'), 'PLANNED');
});

test('columnOf: an id in no column resolves to null', () => {
  assert.equal(columnOf(board({ OPEN: ['o-1'] }), 'zzz'), null);
});

// ── removeFromPreview (the grouped Planned placeholder lift) ────────────

test('removeFromPreview: drops the id from the column that holds it', () => {
  const items = board({ OPEN: ['o-1'], PLANNED: ['p-1', 'p-2'] });

  const next = removeFromPreview(items, 'p-1');

  assert.deepEqual(next.PLANNED, ['p-2']);
  assert.deepEqual(next.OPEN, ['o-1']);
  assert.notEqual(next, items);
  assert.equal(next.OPEN, items.OPEN);
});

test('removeFromPreview: an absent id keeps the same map and every array', () => {
  const items = board({ OPEN: ['o-1'], PLANNED: ['p-1'] });

  const next = removeFromPreview(items, 'ghost');

  assert.equal(next, items);
  assert.equal(next.OPEN, items.OPEN);
  assert.equal(next.PLANNED, items.PLANNED);
});

test('removeFromPreview: removes a mover lifted out of Open', () => {
  const items = board({ OPEN: ['o-1', 'o-2'], PLANNED: [] });

  const next = removeFromPreview(items, 'o-1');

  assert.deepEqual(next.OPEN, ['o-2']);
  assert.equal(next.PLANNED, items.PLANNED);
});

// ── cloneBoardItems (the drag-start snapshot) ────────────────────────────

test('cloneBoardItems: deep-equal values, fresh array references', () => {
  const items = board({ OPEN: ['o-1'], PLANNED: ['p-1'] });
  const clone = cloneBoardItems(items);
  assert.deepEqual(clone, items);
  assert.notEqual(clone, items);
  assert.notEqual(clone.OPEN, items.OPEN);
});

test('cloneBoardItems: mutating the clone leaves the original intact', () => {
  const items = board({ OPEN: ['o-1'] });
  const clone = cloneBoardItems(items);
  clone.OPEN.push('x');
  clone.PLANNED.push('y');
  assert.deepEqual(items.OPEN, ['o-1']);
  assert.deepEqual(items.PLANNED, []);
});

// ── applyDragOverPreview (the live cross-column ghost policy) ───────────

test('preview: same-column hover over a sibling card is a no-op (same reference)', () => {
  // Sortable CSS transforms already show that motion; rewriting would flicker.
  const items = board({ OPEN: ['o-1', 'o-2', 'o-3'] });
  assert.equal(applyDragOverPreview(items, 'o-1', 'o-2'), items);
  assert.equal(applyDragOverPreview(items, 'o-3', 'o-1'), items);
});

test('preview: same-column hover on the column body appends the mover to the tail', () => {
  const items = board({ OPEN: ['o-1', 'o-2', 'o-3'] });
  const next = applyDragOverPreview(items, 'o-1', 'column:OPEN');
  assert.notEqual(next, items);
  assert.deepEqual(next.OPEN, ['o-2', 'o-3', 'o-1']);
});

test('preview: same-column hover on the column body with mover already last is a no-op', () => {
  const items = board({ OPEN: ['o-2', 'o-3', 'o-1'] });
  assert.equal(applyDragOverPreview(items, 'o-1', 'column:OPEN'), items);
});

test('preview: hovering the own ghost rewrites nothing', () => {
  const items = board({ OPEN: ['o-1', 'o-2'] });
  assert.equal(applyDragOverPreview(items, 'o-1', 'o-1'), items);
});

test('preview: an unknown over task id rewrites nothing', () => {
  const items = board({ OPEN: ['o-1'] });
  assert.equal(applyDragOverPreview(items, 'o-1', 'not-a-task'), items);
});

test('preview: cross-column over a dest card inserts at that card', () => {
  const items = board({ OPEN: ['o-1'], PLANNED: ['p-1', 'p-2'] });
  const next = applyDragOverPreview(items, 'o-1', 'p-1');
  assert.deepEqual(next.OPEN, []);
  assert.deepEqual(next.PLANNED, ['o-1', 'p-1', 'p-2']);
});

test('preview: cross-column over a dest column body appends', () => {
  const items = board({ OPEN: ['o-1'], PLANNED: ['p-1', 'p-2'] });
  const next = applyDragOverPreview(items, 'o-1', 'column:PLANNED');
  assert.deepEqual(next.OPEN, []);
  assert.deepEqual(next.PLANNED, ['p-1', 'p-2', 'o-1']);
});

test('preview: second call after a cross (same container + dest card) is a no-op', () => {
  const start = board({ OPEN: ['o-1'], PLANNED: ['p-1', 'p-2'] });
  const crossed = applyDragOverPreview(start, 'o-1', 'p-1');
  // The mover now lives in PLANNED — hovering another card there must not
  // rewrite again.
  assert.equal(applyDragOverPreview(crossed, 'o-1', 'p-1'), crossed);
});

test('preview: hovering back into the source restores the id at that card', () => {
  const start = board({ OPEN: ['o-1', 'o-2', 'o-3'], PLANNED: [] });
  const crossed = applyDragOverPreview(start, 'o-1', 'column:PLANNED');
  const back = applyDragOverPreview(crossed, 'o-1', 'o-3');
  assert.deepEqual(back.OPEN, ['o-2', 'o-1', 'o-3']);
  assert.deepEqual(back.PLANNED, []);
});

test('preview: Done insert at head evicts the old tail id, never the mover', () => {
  const items = board({ OPEN: ['m-1'], COMPLETED: cappedPile() });
  const next = applyDragOverPreview(items, 'm-1', 'c-0');
  assert.deepEqual(next.OPEN, []);
  assert.equal(next.COMPLETED.length, TERMINAL_COLUMN_CAP);
  assert.equal(next.COMPLETED[0], 'm-1');
  assert.ok(!next.COMPLETED.includes('c-19'));
  assert.ok(next.COMPLETED.includes('c-18'));
});

test('preview: Done body append keeps 20 with the mover last', () => {
  const items = board({ OPEN: ['m-1'], COMPLETED: cappedPile() });
  const next = applyDragOverPreview(items, 'm-1', 'column:COMPLETED');
  // The mover lands past the cap as the tail; the trim splices out its
  // neighbour (`c-19`) instead of the mover.
  assert.equal(next.COMPLETED.length, TERMINAL_COLUMN_CAP);
  assert.equal(next.COMPLETED[next.COMPLETED.length - 1], 'm-1');
  assert.ok(!next.COMPLETED.includes('c-19'));
});

test('preview: Done insert before the last card still keeps the mover of 20', () => {
  const items = board({ OPEN: ['m-1'], COMPLETED: cappedPile() });
  // Insert at index 19 pushes the pile to 21; the trim pops `c-19`, so the
  // mover ends as the tail and stays in the array.
  const next = applyDragOverPreview(items, 'm-1', 'c-19');
  assert.equal(next.COMPLETED.length, TERMINAL_COLUMN_CAP);
  assert.ok(next.COMPLETED.includes('m-1'));
  assert.ok(!next.COMPLETED.includes('c-19'));
});

// ── dropInsertIndex (destIndex → index into `remaining`) ────────────────

test('dropInsertIndex: column/card append on [mover,A,B] yields remaining.length', () => {
  // Column over passes destShown.length (3), not the preview tail index —
  // hoisted that is 2 = remaining.length → resolveSortOrder appends. Feeding
  // the preview index 2 here would walk back to 1 = "before B".
  assert.equal(dropInsertIndex(3, 0, false), 2);
});

test('dropInsertIndex: self-over preview index passes through (tail append)', () => {
  // Preview [A,B,mover]: the index already counts remaining cards before the
  // mover, so it must stay 2 (append) instead of hoisting to 1.
  assert.equal(dropInsertIndex(2, 0, true), 2);
});

test('dropInsertIndex: self-over unmoved ghost stays on its own slot', () => {
  // BoardPage's same-slot check no-ops this before any performMove.
  assert.equal(dropInsertIndex(0, 0, true), 0);
});

test('dropInsertIndex: card path moving down still walks the index back', () => {
  assert.equal(dropInsertIndex(2, 0, false), 1);
});

// ── B1: flat-column gaps resolve to a card, never append ─────────────────

test('resolveFlatColumnGapTarget: empty column resolves to the column body', () => {
  assert.equal(
    resolveFlatColumnGapTarget({
      columnId: 'column:OPEN',
      cards: [],
      pointerY: 100,
      lastCardId: null,
    }),
    'column:OPEN',
  );
});

test('resolveFlatColumnGapTarget: below the last card is append', () => {
  const cards = [
    { id: 'a', top: 0, bottom: 60 },
    { id: 'b', top: 68, bottom: 128 },
  ];
  assert.equal(
    resolveFlatColumnGapTarget({
      columnId: 'column:OPEN',
      cards,
      pointerY: 140,
      lastCardId: 'b',
    }),
    'column:OPEN',
  );
});

test('resolveFlatColumnGapTarget: a gap keeps a bordering last card target', () => {
  const cards = [
    { id: 'a', top: 0, bottom: 60 },
    { id: 'b', top: 68, bottom: 128 },
  ];
  assert.equal(
    resolveFlatColumnGapTarget({
      columnId: 'column:OPEN',
      cards,
      pointerY: 64,
      lastCardId: 'a',
    }),
    'a',
  );
});

test('resolveFlatColumnGapTarget: honors the lower bordering card too', () => {
  const cards = [
    { id: 'a', top: 0, bottom: 20 },
    { id: 'b', top: 28, bottom: 40 },
    { id: 'c', top: 56, bottom: 68 },
  ];
  // y 44 is in the b/c gap; c is the sticky last card even though b is nearer.
  assert.equal(
    resolveFlatColumnGapTarget({
      columnId: 'column:OPEN',
      cards,
      pointerY: 44,
      lastCardId: 'c',
    }),
    'c',
  );
});

test('resolveFlatColumnGapTarget: ignores a far sticky card and takes nearest', () => {
  const cards = [
    { id: 'a', top: 0, bottom: 20 },
    { id: 'b', top: 28, bottom: 40 },
    { id: 'c', top: 56, bottom: 68 },
    { id: 'd', top: 76, bottom: 88 },
  ];
  // y 52 is in the b/c gap (nearest c); stale sticky a is not bordering it.
  assert.equal(
    resolveFlatColumnGapTarget({
      columnId: 'column:OPEN',
      cards,
      pointerY: 52,
      lastCardId: 'a',
    }),
    'c',
  );
});

test('resolveFlatColumnGapTarget: with no sticky target, the nearest card by Y wins', () => {
  const cards = [
    { id: 'a', top: 0, bottom: 60 },
    { id: 'b', top: 68, bottom: 128 },
  ];
  assert.equal(
    resolveFlatColumnGapTarget({
      columnId: 'column:OPEN',
      cards,
      pointerY: 70,
      lastCardId: null,
    }),
    'b',
  );
  assert.equal(
    resolveFlatColumnGapTarget({
      columnId: 'column:OPEN',
      cards,
      pointerY: 20,
      lastCardId: null,
    }),
    'a',
  );
});

// ── B3/B7: derived preview from committed state ──────────────────────────

test('previewBoardItems: hovering the active ghost is a no-op', () => {
  const committed = board({ OPEN: ['o-1', 'o-2'] });
  assert.equal(previewBoardItems(committed, 'o-1', 'o-1', false), committed);
  assert.equal(previewBoardItems(committed, 'o-1', null, false), committed);
});

test('previewBoardItems: Done preview is recomputed from committed, restoring #20 on leave', () => {
  const committed = board({ OPEN: ['m-1'], COMPLETED: cappedPile() });
  const hovering = previewBoardItems(committed, 'm-1', 'c-0', false);
  assert.equal(hovering.COMPLETED.length, TERMINAL_COLUMN_CAP);
  assert.ok(!hovering.COMPLETED.includes('c-19'));

  // Moving away derives from the committed map again: c-19 is back.
  const left = previewBoardItems(committed, 'm-1', 'column:OPEN', false);
  assert.equal(left.COMPLETED.length, TERMINAL_COLUMN_CAP);
  assert.ok(left.COMPLETED.includes('c-19'));
  assert.ok(!left.COMPLETED.includes('m-1'));
});

test('previewBoardItems: crossing two flat columns does not flip-flop the source', () => {
  const committed = board({
    OPEN: ['o-1', 'o-2'],
    IN_PROGRESS: ['ip-1'],
    WAITING: ['w-1'],
  });
  const inProgress = previewBoardItems(committed, 'o-1', 'ip-1', false);
  assert.deepEqual(inProgress.OPEN, ['o-2']);
  assert.deepEqual(inProgress.IN_PROGRESS, ['o-1', 'ip-1']);
  const waiting = previewBoardItems(committed, 'o-1', 'w-1', false);
  assert.deepEqual(waiting.OPEN, ['o-2']);
  assert.deepEqual(waiting.IN_PROGRESS, ['ip-1']);
  assert.deepEqual(waiting.WAITING, ['o-1', 'w-1']);
  const back = previewBoardItems(committed, 'o-1', 'column:OPEN', false);
  assert.deepEqual(back.OPEN, ['o-2', 'o-1']);
  assert.deepEqual(back.IN_PROGRESS, ['ip-1']);
});

test('resolveBoardDragPreview: planned self target stays out of the grouped placeholder', () => {
  const plannedGroup: DateGroup = {
    id: dateGroupId('PLANNED', '2026-11-21'),
    status: 'PLANNED',
    key: '2026-11-21',
    date: '2026-11-21',
    undated: false,
    taskIds: ['p-1'],
  };
  const input = {
    activeId: 'p-1',
    activeTask: { id: 'p-1', status: 'PLANNED' } as TaskRecord,
    hoverTarget: 'p-1',
    itemsByColumn: board({ PLANNED: ['p-1'] }),
    dateGroups: { PLANNED: [plannedGroup], WAITING: [] },
    plannedRowsByTask: new Map(),
    taskById: new Map(),
    today: '2026-11-21',
    datesReady: true,
  };
  const preview = resolveBoardDragPreview(input);
  assert.equal(preview.isDatedTarget, false);
  assert.equal(preview.datePreview, null);
  assert.equal(preview.previewItems.PLANNED.includes('p-1'), true);
});

test('resolveBoardDragPreview: each kind of Waiting target', () => {
  const waitingGroup = (date: string, taskIds: string[]): DateGroup => ({
    id: dateGroupId('WAITING', date),
    status: 'WAITING',
    key: date,
    date,
    undated: false,
    taskIds,
  });
  const past = waitingGroup('2026-11-19', ['w-past']);
  const today = waitingGroup('2026-11-21', ['w-1']);
  const active = { id: 'o-1', status: 'OPEN' } as TaskRecord;
  const tasks = [
    active,
    { id: 'w-past', status: 'WAITING' } as TaskRecord,
    { id: 'w-1', status: 'WAITING' } as TaskRecord,
  ];
  const items = board({ OPEN: ['o-1'], WAITING: ['w-past', 'w-1'] });
  const at = (hoverTarget: string) =>
    resolveBoardDragPreview({
      activeId: 'o-1',
      activeTask: active,
      hoverTarget,
      itemsByColumn: items,
      dateGroups: { PLANNED: [], WAITING: [past, today] },
      plannedRowsByTask: new Map([
        [
          'w-1',
          {
            task_id: 'w-1',
            item_id: 'item-w-1',
            local_date: '2026-11-21',
            agenda_sort_order: 0,
            board_sort_order: 0,
            undated: false,
          },
        ],
      ]),
      taskById: new Map(tasks.map((entry) => [entry.id, entry])),
      today: '2026-11-21',
      datesReady: true,
    });

  const cases = [
    ['w-1', { groupId: today.id, index: 0 }],
    [today.id, { groupId: today.id, index: 1 }],
    ['w-past', null],
    [past.id, null],
    ['column:WAITING', null],
  ] as const;
  for (const [target, expected] of cases) {
    const preview = at(target);
    assert.equal(preview.isDatedTarget, true, target);
    assert.deepEqual(preview.datePreview, expected, target);
    assert.deepEqual(preview.previewItems.OPEN, [], target);
    assert.deepEqual(preview.previewItems.WAITING, ['w-past', 'w-1'], target);
  }
});

test('resolveFlatDropTarget: cross-column card drop lands after hovered card as dnd-kit renders', () => {
  const committed = board({ OPEN: ['o-1'], PLANNED: ['p-1', 'p-2'] });
  const preview = previewBoardItems(committed, 'o-1', 'p-1', false);
  assert.deepEqual(preview.PLANNED, ['o-1', 'p-1', 'p-2']);
  const target = resolveFlatDropTarget({
    activeId: 'o-1',
    activeStatus: 'OPEN',
    overId: 'p-1',
    committedItems: committed,
    previewItems: preview,
  });
  // Preview puts o-1 before p-1; over=p-1 slides p-1 up and o-1 down.
  assert.deepEqual(target, {
    destStatus: 'PLANNED',
    destIndex: 1,
    remainingShaped: true,
  });
});

test('resolveFlatDropTarget: same-column card drop uses sortable arrayMove position', () => {
  const committed = board({ OPEN: ['o-1', 'o-2', 'o-3'] });
  const down = resolveFlatDropTarget({
    activeId: 'o-1',
    activeStatus: 'OPEN',
    overId: 'o-3',
    committedItems: committed,
    previewItems: committed,
  });
  // o-1 lands after o-3 visually; same-column downward moves target the
  // predecessor card's rank in `remaining` (o-3 at remaining index 1).
  assert.deepEqual(down, {
    destStatus: 'OPEN',
    destIndex: 1,
    remainingShaped: true,
  });
  const up = resolveFlatDropTarget({
    activeId: 'o-3',
    activeStatus: 'OPEN',
    overId: 'o-1',
    committedItems: committed,
    previewItems: committed,
  });
  // Moving up targets the hovered card itself: final index 0.
  assert.deepEqual(up, {
    destStatus: 'OPEN',
    destIndex: 0,
    remainingShaped: true,
  });
});

test('flat drop guard: adjacent downward same-column move is not a no-op', () => {
  const committed = board({ OPEN: ['a', 'b', 'c'] });
  const target = resolveFlatDropTarget({
    activeId: 'a',
    activeStatus: 'OPEN',
    overId: 'b',
    committedItems: committed,
    previewItems: committed,
  });
  assert.deepEqual(target, {
    destStatus: 'OPEN',
    destIndex: 0,
    remainingShaped: true,
  });
  assert.equal(
    isFlatDropNoop({
      activeId: 'a',
      activeStatus: 'OPEN',
      target: target!,
      committedItems: committed,
    }),
    false,
  );
});

test('flat drop guard: adjacent upward same-column move is not a no-op', () => {
  const committed = board({ OPEN: ['a', 'b', 'c'] });
  const target = resolveFlatDropTarget({
    activeId: 'b',
    activeStatus: 'OPEN',
    overId: 'a',
    committedItems: committed,
    previewItems: committed,
  });
  assert.deepEqual(target, {
    destStatus: 'OPEN',
    destIndex: 0,
    remainingShaped: true,
  });
  assert.equal(
    isFlatDropNoop({
      activeId: 'b',
      activeStatus: 'OPEN',
      target: target!,
      committedItems: committed,
    }),
    false,
  );
});

test('flat drop guard: same-column self-over is a no-op; column append on self is not', () => {
  const committed = board({ OPEN: ['a', 'b'] });
  assert.equal(
    resolveFlatDropTarget({
      activeId: 'a',
      activeStatus: 'OPEN',
      overId: 'a',
      committedItems: committed,
      previewItems: committed,
    }),
    null,
  );
  const lastAppend = resolveFlatDropTarget({
    activeId: 'b',
    activeStatus: 'OPEN',
    overId: 'column:OPEN',
    committedItems: committed,
    previewItems: committed,
  });
  assert.deepEqual(lastAppend, {
    destStatus: 'OPEN',
    destIndex: 2,
    remainingShaped: false,
  });
  assert.equal(
    isFlatDropNoop({
      activeId: 'b',
      activeStatus: 'OPEN',
      target: lastAppend!,
      committedItems: committed,
    }),
    true,
  );
});

test('resolveFlatDropTarget: column body drop appends at the committed length', () => {
  const committed = board({ OPEN: ['o-1'], PLANNED: ['p-1', 'p-2'] });
  const preview = previewBoardItems(committed, 'o-1', 'column:PLANNED', false);
  const target = resolveFlatDropTarget({
    activeId: 'o-1',
    activeStatus: 'OPEN',
    overId: 'column:PLANNED',
    committedItems: committed,
    previewItems: preview,
  });
  assert.deepEqual(target, {
    destStatus: 'PLANNED',
    destIndex: 2,
    remainingShaped: false,
  });
});

test('resolveFlatDropTarget: self-over resolves through the preview slot', () => {
  const committed = board({ OPEN: ['o-1', 'o-2'], PLANNED: ['p-1'] });
  const preview = previewBoardItems(committed, 'o-1', 'p-1', false);
  const target = resolveFlatDropTarget({
    activeId: 'o-1',
    activeStatus: 'OPEN',
    overId: 'o-1',
    committedItems: committed,
    previewItems: preview,
  });
  assert.deepEqual(target, {
    destStatus: 'PLANNED',
    destIndex: 0,
    remainingShaped: true,
  });
});

// ── B5: outside viewport / nav has no target ─────────────────────────────

test('resolveFlatDropTarget: unknown over ids and invalid columns return null', () => {
  const committed = board({ OPEN: ['o-1'] });
  assert.equal(
    resolveFlatDropTarget({
      activeId: 'o-1',
      activeStatus: 'OPEN',
      overId: 'column:NOPE',
      committedItems: committed,
      previewItems: committed,
    }),
    null,
  );
  assert.equal(
    resolveFlatDropTarget({
      activeId: 'o-1',
      activeStatus: 'OPEN',
      overId: 'missing-card',
      committedItems: committed,
      previewItems: committed,
    }),
    null,
  );
});

test('createBoardCollisionDetection: outside the viewport or blocked nav returns []', () => {
  const rect = {
    left: 0,
    top: 0,
    width: 100,
    height: 100,
    right: 100,
    bottom: 100,
  };
  const column = {
    id: 'column:OPEN',
    data: { current: { type: 'column', status: 'OPEN', flat: true } },
    node: { current: null },
    rect: { current: rect },
  };
  const args = {
    active: { id: 'o-1' },
    collisionRect: rect,
    droppableRects: new Map([['column:OPEN', rect]]),
    droppableContainers: [column],
    pointerCoordinates: { x: 50, y: 50 },
  } as never;
  const viewport = { left: 0, top: 0, right: 200, bottom: 200 };

  const visible = createBoardCollisionDetection({
    getViewportRect: () => viewport,
  });
  assert.equal(visible(args)[0]?.id, 'column:OPEN');

  const outside = createBoardCollisionDetection({
    getViewportRect: () => ({ left: 0, top: 0, right: 40, bottom: 40 }),
  });
  assert.deepEqual(outside(args), []);

  const blocked = createBoardCollisionDetection({
    getViewportRect: () => viewport,
    isBlockedPoint: () => true,
  });
  assert.deepEqual(blocked(args), []);
});

function collisionRect(
  left: number,
  top: number,
  width: number,
  height: number,
) {
  return {
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
  };
}

function collisionContainer(id: string, current: Record<string, unknown>) {
  return {
    id,
    key: id,
    disabled: false,
    node: { current: null },
    rect: { current: null },
    data: { current },
  };
}

function runCollision(
  detector: ReturnType<typeof createBoardCollisionDetection>,
  activeId: string,
  pointer: { x: number; y: number },
  containers: ReturnType<typeof collisionContainer>[],
  rects: Map<string, ReturnType<typeof collisionRect>>,
) {
  const args = {
    active: { id: activeId },
    collisionRect: collisionRect(0, 0, 10, 10),
    droppableRects: rects,
    droppableContainers: containers,
    pointerCoordinates: pointer,
  } as never;
  return detector(args);
}

function flatHarness() {
  const column = collisionContainer('column:OPEN', {
    type: 'column',
    status: 'OPEN',
    flat: true,
  });
  const waitingColumn = collisionContainer('column:WAITING', {
    type: 'column',
    status: 'WAITING',
    flat: true,
  });
  const cards = (
    [
      ['a', 10, 10],
      ['b', 28, 12],
      ['c', 56, 12],
      ['d', 76, 12],
    ] as Array<[string, number, number]>
  ).map(([id]) => collisionContainer(id, { type: 'task', status: 'OPEN' }));
  const waitingCard = collisionContainer('w1', {
    type: 'task',
    status: 'WAITING',
  });
  const containers = [column, waitingColumn, ...cards, waitingCard];
  const rects = new Map<string, ReturnType<typeof collisionRect>>([
    ['column:OPEN', collisionRect(0, 0, 200, 300)],
    ['column:WAITING', collisionRect(300, 0, 200, 300)],
    ['a', collisionRect(0, 10, 100, 10)],
    ['b', collisionRect(0, 28, 100, 12)],
    ['c', collisionRect(0, 56, 100, 12)],
    ['d', collisionRect(0, 76, 100, 12)],
    ['w1', collisionRect(300, 100, 100, 20)],
  ]);
  return { containers, rects };
}

const collisionViewport = { left: 0, top: 0, right: 1000, bottom: 1000 };

test('createBoardCollisionDetection: synthetic gap collision resolves to nearest card', () => {
  const { containers, rects } = flatHarness();
  const detector = createBoardCollisionDetection({
    getViewportRect: () => collisionViewport,
  });
  const hits = runCollision(
    detector,
    'active',
    { x: 50, y: 52 },
    containers,
    rects,
  );
  assert.equal(hits[0]?.id, 'c');
});

test('createBoardCollisionDetection: sticky gap target works, resets across columns and on reset', () => {
  const { containers, rects } = flatHarness();
  const detector = createBoardCollisionDetection({
    getViewportRect: () => collisionViewport,
  });
  // Hover c, then move into the b/c gap where b is nearer: sticky c wins.
  assert.equal(
    runCollision(detector, 'active', { x: 50, y: 60 }, containers, rects)[0]
      ?.id,
    'c',
  );
  assert.equal(
    runCollision(detector, 'active', { x: 50, y: 44 }, containers, rects)[0]
      ?.id,
    'c',
  );

  // Moving to another column clears the OPEN sticky target.
  assert.equal(
    runCollision(detector, 'active', { x: 350, y: 250 }, containers, rects)[0]
      ?.id,
    'column:WAITING',
  );
  assert.equal(
    runCollision(detector, 'active', { x: 50, y: 44 }, containers, rects)[0]
      ?.id,
    'b',
  );

  // Same for an explicit reset.
  runCollision(detector, 'active', { x: 50, y: 60 }, containers, rects);
  detector.reset();
  assert.equal(
    runCollision(detector, 'active', { x: 50, y: 44 }, containers, rects)[0]
      ?.id,
    'b',
  );
});

test('createBoardCollisionDetection: flat:false Planned column skips gap-to-card', () => {
  const plannedColumn = collisionContainer('column:PLANNED', {
    type: 'column',
    status: 'PLANNED',
    flat: false,
  });
  const card = collisionContainer('p1', {
    type: 'task',
    status: 'PLANNED',
  });
  const containers = [plannedColumn, card];
  const rects = new Map<string, ReturnType<typeof collisionRect>>([
    ['column:PLANNED', collisionRect(0, 0, 200, 300)],
    ['p1', collisionRect(0, 10, 100, 20)],
  ]);
  const detector = createBoardCollisionDetection({
    getViewportRect: () => collisionViewport,
  });
  const hits = runCollision(
    detector,
    'active',
    { x: 50, y: 60 },
    containers,
    rects,
  );
  assert.equal(hits[0]?.id, 'column:PLANNED');
});

test('createBoardCollisionDetection: gap resolution excludes the active card', () => {
  const column = collisionContainer('column:OPEN', {
    type: 'column',
    status: 'OPEN',
    flat: true,
  });
  const a = collisionContainer('a', { type: 'task', status: 'OPEN' });
  const b = collisionContainer('b', { type: 'task', status: 'OPEN' });
  const containers = [column, a, b];
  const rects = new Map<string, ReturnType<typeof collisionRect>>([
    ['column:OPEN', collisionRect(0, 0, 200, 300)],
    ['a', collisionRect(0, 0, 100, 60)],
    ['b', collisionRect(0, 68, 100, 60)],
  ]);
  const detector = createBoardCollisionDetection({
    getViewportRect: () => collisionViewport,
  });
  const hits = runCollision(detector, 'a', { x: 50, y: 63 }, containers, rects);
  assert.equal(hits[0]?.id, 'b');
});

test('BOARD_AUTO_SCROLL: narrow bands, moderate interval, no layout-shift jump', () => {
  assert.ok(BOARD_AUTO_SCROLL.threshold);
  assert.ok(BOARD_AUTO_SCROLL.threshold!.x < 0.1);
  assert.ok(BOARD_AUTO_SCROLL.threshold!.y < 0.12);
  assert.ok((BOARD_AUTO_SCROLL.interval ?? 5) >= 12);
  assert.ok((BOARD_AUTO_SCROLL.acceleration ?? 10) <= 6);
  assert.equal(BOARD_AUTO_SCROLL.layoutShiftCompensation, false);
});

// ── B4: per-task rollback does not wipe later successful moves ───────────

function taskFixture(
  id: string,
  overrides: Partial<TaskRecord> = {},
): TaskRecord {
  return {
    id,
    user_id: 'u1',
    title: id,
    display_title: id,
    description: '',
    duration_minutes: 15,
    priority: 'medium',
    difficulty: 'easy',
    sort_order: 0,
    status: 'OPEN' as TaskStatus,
    focused: false,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    category: {
      id: 'cat',
      title: 'Work',
      slug: 'work',
      list_id: 'list',
      inherited_list_id: 'list',
      is_untracked: false,
      color: '#000',
    },
    ...overrides,
  };
}

function plannedRowFixture(
  taskId: string,
  overrides: Partial<PlannedBoardRow> = {},
): PlannedBoardRow {
  return {
    task_id: taskId,
    item_id: `item-${taskId}`,
    local_date: '2026-11-21',
    agenda_sort_order: 0,
    board_sort_order: 0,
    undated: false,
    ...overrides,
  };
}

test('restoreTaskPatches: restores mover and sibling ranks, keeping later values', () => {
  const before = [
    taskFixture('a', { status: 'OPEN', sort_order: 0 }),
    taskFixture('b', { status: 'OPEN', sort_order: 1 }),
    taskFixture('c', { status: 'OPEN', sort_order: 2 }),
  ];
  const painted = applyOptimisticMove(before, 'a', 'OPEN', 2);
  assert.deepEqual(
    painted.map((task) => [task.id, task.sort_order]),
    [
      ['a', 2],
      ['b', 0],
      ['c', 1],
    ],
  );
  const patches = captureTaskPatches(before, painted);
  assert.deepEqual(
    patches.map((patch) => [patch.id, patch.fields]),
    [
      ['a', ['sort_order']],
      ['b', ['sort_order']],
      ['c', ['sort_order']],
    ],
  );

  // A later successful write painted c's rank to 9: it must be kept.
  const later = painted.map((task) =>
    task.id === 'c' ? { ...task, sort_order: 9 } : task,
  );
  const restored = restoreTaskPatches(later, patches);
  assert.deepEqual(
    restored.map((task) => [task.id, task.sort_order]),
    [
      ['a', 0],
      ['b', 1],
      ['c', 9],
    ],
  );
  const meta = restoreTaskPatchesWithMeta(painted, patches);
  assert.equal(meta.skipped, false);
  const skippedMeta = restoreTaskPatchesWithMeta(later, patches);
  assert.equal(skippedMeta.skipped, true);
  assert.deepEqual(skippedMeta.items, restored);
});

test('restoreTaskPatches: restores the mover status and dest sibling ranks', () => {
  const before = [
    taskFixture('a', { status: 'OPEN', sort_order: 0 }),
    taskFixture('b', { status: 'IN_PROGRESS', sort_order: 0 }),
    taskFixture('c', { status: 'IN_PROGRESS', sort_order: 1 }),
  ];
  const painted = applyOptimisticMove(before, 'a', 'IN_PROGRESS', 1);
  const patches = captureTaskPatches(before, painted);

  const restored = restoreTaskPatches(painted, patches);

  assert.deepEqual(
    restored.map((task) => [task.id, task.status, task.sort_order]),
    [
      ['a', 'OPEN', 0],
      ['b', 'IN_PROGRESS', 0],
      ['c', 'IN_PROGRESS', 1],
    ],
  );
});

test('restoreTaskPatches: missing task or unchanged array keeps references', () => {
  const current = [taskFixture('a')];
  assert.equal(restoreTaskPatches(current, []), current);
  assert.equal(
    restoreTaskPatches(current, [
      {
        id: 'ghost',
        before: taskFixture('ghost'),
        painted: taskFixture('ghost'),
        fields: ['sort_order'],
      },
    ]),
    current,
  );
});

test('restorePlannedRowPatches: restores sibling agenda ranks after failed dated reorder', () => {
  const before = [
    plannedRowFixture('a', { agenda_sort_order: 0 }),
    plannedRowFixture('b', { agenda_sort_order: 1 }),
    plannedRowFixture('c', { agenda_sort_order: 2 }),
  ];
  const painted = applyPlannedAgendaMove(before, '2026-11-21', 'item-a', 1);
  assert.deepEqual(
    painted.map((row) => [row.task_id, row.agenda_sort_order]),
    [
      ['a', 1],
      ['b', 2],
      ['c', 3],
    ],
  );
  const patches = capturePlannedRowPatches(before, painted);
  assert.deepEqual(
    patches.map((patch) => [patch.id, patch.fields]),
    [
      ['a', ['agenda_sort_order']],
      ['b', ['agenda_sort_order']],
      ['c', ['agenda_sort_order']],
    ],
  );

  const restored = restorePlannedRowPatches(painted, patches);
  assert.deepEqual(
    restored.map((row) => [row.task_id, row.agenda_sort_order]),
    [
      ['a', 0],
      ['b', 1],
      ['c', 2],
    ],
  );

  // A later successful write changed c: only a/b are rolled back.
  const later = painted.map((row) =>
    row.task_id === 'c' ? { ...row, agenda_sort_order: 9 } : row,
  );
  const partlyRestored = restorePlannedRowPatches(later, patches);
  assert.deepEqual(
    partlyRestored.map((row) => [row.task_id, row.agenda_sort_order]),
    [
      ['a', 0],
      ['b', 1],
      ['c', 9],
    ],
  );
  assert.equal(
    restorePlannedRowPatchesWithMeta(painted, patches).skipped,
    false,
  );
  const skippedMeta = restorePlannedRowPatchesWithMeta(later, patches);
  assert.equal(skippedMeta.skipped, true);
  assert.deepEqual(skippedMeta.items, partlyRestored);
});

test('restorePlannedRowPatches: restores sibling board ranks after failed undated reorder', () => {
  const before = [
    plannedRowFixture('a', { undated: true, board_sort_order: 0 }),
    plannedRowFixture('b', { undated: true, board_sort_order: 1 }),
    plannedRowFixture('c', { undated: true, board_sort_order: 2 }),
  ];
  const painted = applyPlannedBoardReorder(
    before,
    'a',
    2,
    new Set(before.map((row) => row.task_id)),
  );
  const patches = capturePlannedRowPatches(before, painted);
  const restored = restorePlannedRowPatches(painted, patches);
  assert.deepEqual(
    restored.map((row) => [row.task_id, row.board_sort_order]),
    [
      ['a', 0],
      ['b', 1],
      ['c', 2],
    ],
  );
});

test('restorePlannedRowPatches: restores mover date and target peers after failed date move', () => {
  const before = [
    plannedRowFixture('a', {
      local_date: '2076-11-21',
      agenda_sort_order: null,
      undated: true,
    }),
    plannedRowFixture('b', { agenda_sort_order: 0 }),
    plannedRowFixture('c', { agenda_sort_order: 1 }),
  ];
  const painted = movePlannedRowToDate(before, 'item-a', '2026-11-21', 0);
  const patches = capturePlannedRowPatches(before, painted);
  const restored = restorePlannedRowPatches(painted, patches);
  assert.deepEqual(
    restored.map((row) => [
      row.task_id,
      row.local_date,
      row.agenda_sort_order,
      row.undated,
    ]),
    [
      ['a', '2076-11-21', null, true],
      ['b', '2026-11-21', 0, false],
      ['c', '2026-11-21', 1, false],
    ],
  );
});

test('snapshotTask: captures the movers previous status, rank and agenda', () => {
  const before = taskFixture('a', { status: 'COMPLETED', sort_order: 7 });
  const snapshot = snapshotTask([before], 'a');
  assert.equal(snapshot, before);
});

// ── B2: Planned group slots keep source height and match placeholder ─────

function plannedGroupFixture(taskIds: string[]): DateGroup {
  return {
    id: dateGroupId('PLANNED', '2026-11-21'),
    status: 'PLANNED',
    key: '2026-11-21',
    date: '2026-11-21',
    undated: false,
    taskIds,
  };
}

test('planDateGroupSlots: lifting keeps a ghost in the source slot', () => {
  const group = plannedGroupFixture(['a', 'b', 'c']);
  const slots = planDateGroupSlots({
    group,
    draggingTaskId: 'a',
    previewIndex: null,
  });
  assert.deepEqual(slots, [
    { kind: 'ghost', taskId: 'a' },
    { kind: 'task', taskId: 'b' },
    { kind: 'task', taskId: 'c' },
  ]);
});

test('planDateGroupSlots: same-group preview replaces the ghost with one placeholder', () => {
  const group = plannedGroupFixture(['a', 'b', 'c']);
  const slots = planDateGroupSlots({
    group,
    draggingTaskId: 'a',
    previewIndex: 2,
  });
  assert.deepEqual(slots, [
    { kind: 'task', taskId: 'b' },
    { kind: 'task', taskId: 'c' },
    { kind: 'placeholder' },
  ]);
  assert.equal(slots.length, 3);
});

test('planDateGroupSlots: source keeps its ghost when preview is in another group', () => {
  const group = plannedGroupFixture(['a', 'b', 'c']);
  const slots = planDateGroupSlots({
    group,
    draggingTaskId: 'a',
    previewIndex: null,
  });
  assert.deepEqual(slots, [
    { kind: 'ghost', taskId: 'a' },
    { kind: 'task', taskId: 'b' },
    { kind: 'task', taskId: 'c' },
  ]);
});

test('planDateGroupSlots: target group inserts a placeholder at the hovered slot', () => {
  const group = plannedGroupFixture(['b', 'c']);
  const slots = planDateGroupSlots({
    group,
    draggingTaskId: 'a',
    previewIndex: 1,
  });
  assert.deepEqual(slots, [
    { kind: 'task', taskId: 'b' },
    { kind: 'placeholder' },
    { kind: 'task', taskId: 'c' },
  ]);
});

// ── Planned target helpers ───────────────────────────────────────────────

test('dateTargetForOver: identifies column, group and card targets', () => {
  const group = plannedGroupFixture(['a']);
  const groups = [group];
  assert.deepEqual(dateTargetForOver('PLANNED', 'column:PLANNED', groups), {
    kind: 'column',
  });
  assert.deepEqual(dateTargetForOver('PLANNED', group.id, groups), {
    kind: 'group',
    groupId: group.id,
  });
  assert.deepEqual(dateTargetForOver('PLANNED', 'a', groups), {
    kind: 'card',
    taskId: 'a',
  });
  assert.equal(dateTargetForOver('PLANNED', 'column:OPEN', groups), null);
  assert.equal(dateTargetForOver('PLANNED', 'ghost', groups), null);
});

test('dateHoverForDecision: joinUndated on the column body targets the end of Undated', () => {
  const undated: DateGroup = {
    id: dateGroupId('PLANNED', 'undated'),
    status: 'PLANNED',
    key: 'undated',
    date: null,
    undated: true,
    taskIds: ['u-1'],
  };
  const groups = [undated];
  const hover = dateHoverForDecision(
    { kind: 'joinUndated', targetRank: 0 },
    { kind: 'column' },
    groups,
    new Map(),
    'mover',
  );
  assert.deepEqual(hover, { groupId: undated.id, index: 1 });
});

// ── In-flight move counting (shared flat + Planned flows) ────────────────

test('InFlightCounter: concurrent writes on the same task hold the lock until both settle', () => {
  const counter = new InFlightCounter();
  counter.add('a');
  counter.add('a');
  assert.equal(counter.count('a'), 2);
  assert.equal(counter.total, 2);

  assert.equal(counter.remove('a'), 1);
  assert.equal(counter.count('a'), 1);
  assert.equal(counter.total, 1);

  assert.equal(counter.remove('a'), 0);
  assert.equal(counter.count('a'), 0);
  assert.equal(counter.total, 0);
});

test('InFlightCounter: totals span distinct tasks and ignoring absent removals', () => {
  const counter = new InFlightCounter();
  counter.add('a');
  counter.add('b');
  assert.equal(counter.remove('a'), 0);
  assert.equal(counter.total, 1);
  assert.equal(counter.remove('ghost'), 0);
  assert.equal(counter.total, 1);
  assert.equal(counter.remove('b'), 0);
  assert.equal(counter.total, 0);
});
