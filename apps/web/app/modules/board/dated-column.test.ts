import { test } from 'node:test';
import assert from 'node:assert/strict';
import type {
  AgendaItemRecord,
  PlannedBoardRow,
  TaskRecord,
  TaskStatus,
} from '../../types';
import {
  UNDATED_GROUP_KEY,
  applyPlannedAgendaMove,
  applyPlannedBoardReorder,
  applyDatedJoinTask,
  buildDateGroups,
  findPlannedRow,
  joinPlannedRowOnDate,
  markPlannedRowUndated,
  movePlannedRowToDate,
  agendaRankForDrop,
  boardRankForDrop,
  dateGroupId,
  dateGroupKeyFromId,
  dateGroupOfTask,
  dateHoverForDecision,
  dateTargetForOver,
  dateTargetGroup,
  datedJoinMoveInput,
  dayRankForDrop,
  plannedRowFromItem,
  plannedRowsByTaskId,
  removePlannedTask,
  resolveDateDrop,
  resolveDatedDrop,
  settlePlannedJoinRow,
  upsertPlannedRow,
  visibleGroupPreviewIndex,
  visibleGroupTaskIds,
} from './dated-column';
import type { DateGroup, DateDropTarget } from './dated-column';

// ── Fixtures (inline — never import mock-data) ───────────────────────────

let seq = 0;

function task(
  overrides: Partial<TaskRecord> & { status?: TaskStatus } = {},
): TaskRecord {
  const id = overrides.id ?? `task-${++seq}`;
  const { status = 'PLANNED', ...rest } = overrides;
  return {
    id,
    user_id: 'u1',
    title: 'Work',
    display_title: 'Work',
    description: '',
    duration_minutes: 15,
    priority: 'medium',
    difficulty: 'easy',
    sort_order: 0,
    status,
    focused: false,
    created_at: '2026-08-20T00:00:00Z',
    updated_at: '2026-08-20T00:00:00Z',
    category: {
      id: 'cat-1',
      title: 'Work',
      slug: 'work',
      list_id: 'list-1',
      inherited_list_id: 'list-1',
      is_untracked: false,
      color: '#2a5c8a',
    },
    ...rest,
  };
}

function row(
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

function idsOf(rows: readonly PlannedBoardRow[]): Set<string> {
  return new Set(rows.map((entry) => entry.task_id));
}

function taskMap(tasks: TaskRecord[]): Map<string, TaskRecord> {
  return new Map(tasks.map((entry) => [entry.id, entry]));
}

function agendaItem(
  overrides: Partial<AgendaItemRecord> & { ref_id: string },
): AgendaItemRecord {
  return {
    id: 'item-1',
    user_id: 'u1',
    local_date: '2026-11-21',
    kind: 'task',
    sort_order: 0,
    task: null,
    occurrence: null,
    ...overrides,
  };
}

// ── Group ids ────────────────────────────────────────────────────────────

test('dateGroupId / dateGroupKeyFromId round-trip a date and Undated', () => {
  assert.equal(UNDATED_GROUP_KEY, 'undated');
  assert.equal(
    dateGroupId('PLANNED', '2026-11-21'),
    'planned-group:2026-11-21',
  );
  assert.equal(dateGroupId('PLANNED', 'undated'), 'planned-group:undated');
  assert.equal(dateGroupKeyFromId('planned-group:2026-11-21'), '2026-11-21');
  assert.equal(dateGroupKeyFromId('planned-group:undated'), 'undated');
});

test('dateGroupKeyFromId: non-group ids and an empty key return null', () => {
  assert.equal(dateGroupKeyFromId('column:PLANNED'), null);
  assert.equal(dateGroupKeyFromId('2026-11-21'), null);
  assert.equal(dateGroupKeyFromId('planned-group:'), null);
});

// ── buildDateGroups: dated groups ─────────────────────────────────────

test('buildDateGroups: dated groups sort by date, members by agenda rank then id', () => {
  const tasks = [
    task({ id: 'b-task' }),
    task({ id: 'a-task' }),
    task({ id: 'c-task' }),
    task({ id: 'later' }),
    task({ id: 'open', status: 'OPEN' }),
    task({ id: 'done', status: 'COMPLETED' }),
    task({ id: 'undated' }),
  ];
  const rows = [
    row('b-task', { agenda_sort_order: 1 }),
    row('a-task', { agenda_sort_order: 1 }),
    row('c-task', { agenda_sort_order: 0 }),
    row('later', { local_date: '2026-11-25', agenda_sort_order: 0 }),
    row('open', { local_date: '2026-11-20' }),
    row('done', { local_date: '2026-11-19' }),
  ];

  const groups = buildDateGroups('PLANNED', tasks, rows, () => true, TODAY);

  assert.deepEqual(
    groups.map((group) => group.key),
    ['2026-11-21', '2026-11-25', UNDATED_GROUP_KEY],
  );
  assert.deepEqual(groups[0], {
    id: 'planned-group:2026-11-21',
    status: 'PLANNED',
    key: '2026-11-21',
    date: '2026-11-21',
    undated: false,
    taskIds: ['c-task', 'a-task', 'b-task'],
  });
  assert.deepEqual(groups[1].taskIds, ['later']);
  // Only living PLANNED tasks are grouped: OPEN / COMPLETED and their dates
  // never surface.
  assert.equal(
    groups.some((group) => group.key === '2026-11-20'),
    false,
  );
  assert.equal(
    groups.some((group) => group.key === '2026-11-19'),
    false,
  );
});

// ── buildDateGroups: Undated fallback and Board order ──────────────────

test('buildDateGroups: rowless / undated / null-date rows fall into Undated last, in task order', () => {
  const tasks = [
    task({ id: 'rowless', sort_order: 1 }),
    task({
      id: 'horizon',
      sort_order: 4,
      created_at: '2026-08-20T02:00:00Z',
    }),
    task({
      id: 'sentinel',
      sort_order: 4,
      created_at: '2026-08-20T01:00:00Z',
    }),
    task({
      id: 'nulldate',
      sort_order: 9,
      created_at: '2026-08-20T00:00:00Z',
    }),
  ];
  const rows = [
    row('horizon', {
      local_date: '2076-11-20',
      undated: true,
      board_sort_order: 4,
    }),
    row('sentinel', {
      local_date: '2076-11-20',
      undated: true,
      board_sort_order: 4,
    }),
    // A stale/low row rank must NOT reorder the card: display follows the
    // task's own `sort_order` (9 here), exactly like the Undated reorder math.
    row('nulldate', {
      item_id: null,
      local_date: null,
      agenda_sort_order: null,
      board_sort_order: 0,
      undated: false,
    }),
  ];

  const groups = buildDateGroups('PLANNED', tasks, rows, () => true, TODAY);

  assert.equal(groups.length, 1);
  assert.deepEqual(groups[0], {
    id: 'planned-group:undated',
    status: 'PLANNED',
    key: UNDATED_GROUP_KEY,
    date: null,
    undated: true,
    taskIds: ['rowless', 'sentinel', 'horizon', 'nulldate'],
  });
});

// ── buildDateGroups: filters ──────────────────────────────────────────

test('buildDateGroups: a filter hides its tasks and any emptied dated group, but Undated stays', () => {
  const tasks = [
    task({ id: 'keep' }),
    task({ id: 'hidden-dated' }),
    task({ id: 'hidden-undated' }),
  ];
  const rows = [
    row('keep', { local_date: '2026-11-21' }),
    row('hidden-dated', { local_date: '2026-11-22' }),
  ];
  const isVisible = (entry: TaskRecord) => !entry.id.startsWith('hidden');

  const groups = buildDateGroups('PLANNED', tasks, rows, isVisible, TODAY);

  assert.deepEqual(
    groups.map((group) => group.key),
    ['2026-11-21', UNDATED_GROUP_KEY],
  );
  assert.deepEqual(groups[0].taskIds, ['keep']);
  // The Undated target survives an empty visible pile; a dated group never
  // does.
  assert.deepEqual(groups[1].taskIds, []);
  assert.equal(groups[1].undated, true);
  assert.deepEqual(
    buildDateGroups('PLANNED', tasks, rows, () => false, TODAY),
    [
      {
        id: 'planned-group:undated',
        status: 'PLANNED',
        key: UNDATED_GROUP_KEY,
        date: null,
        undated: true,
        taskIds: [],
      },
    ],
  );
});

// ── Row lookup ───────────────────────────────────────────────────────────

test('findPlannedRow / plannedRowsByTaskId find the row and keep the first duplicate', () => {
  const rows = [
    row('a', { item_id: 'first' }),
    row('a', { item_id: 'second' }),
    row('b'),
  ];

  assert.equal(findPlannedRow(rows, 'b')?.task_id, 'b');
  assert.equal(findPlannedRow(rows, 'ghost'), undefined);
  assert.equal(plannedRowsByTaskId(rows).get('a')?.item_id, 'first');
  assert.equal(plannedRowsByTaskId(rows).get('ghost'), undefined);
});

test('dateGroupOfTask returns the owning group or null', () => {
  const tasks = [task({ id: 'a' }), task({ id: 'u' })];
  const rows = [
    row('a', { local_date: '2026-11-21' }),
    row('u', { local_date: '2076-11-20', undated: true }),
  ];
  const groups = buildDateGroups('PLANNED', tasks, rows, () => true, TODAY);

  assert.equal(dateGroupOfTask(groups, 'a')?.key, '2026-11-21');
  assert.equal(dateGroupOfTask(groups, 'u')?.key, 'undated');
  assert.equal(dateGroupOfTask(groups, 'ghost'), null);
});

// ── Hiding the lifted card inside its committed group ────────────────────

test('visibleGroupTaskIds: hides only the lifted card and keeps the group', () => {
  const group = datedGroup(['a', 'b', 'c']);

  assert.deepEqual(visibleGroupTaskIds(group, 'b'), ['a', 'c']);
  // A single-card group keeps its identity (and therefore its droppable body)
  // while its only card is lifted.
  assert.deepEqual(visibleGroupTaskIds(datedGroup(['only']), 'only'), []);
  // Absent / null keeps the same array reference.
  assert.equal(visibleGroupTaskIds(group, 'ghost'), group.taskIds);
  assert.equal(visibleGroupTaskIds(group, null), group.taskIds);
});

test('visibleGroupPreviewIndex: the committed hover slot is already visible-relative', () => {
  const group = datedGroup(['a', 'b', 'c']);

  // Hovering a (its own slot), b, c or the body. Clamped to the two visible
  // cards still present after a is hidden.
  assert.equal(visibleGroupPreviewIndex(group, 'a', 0), 0);
  assert.equal(visibleGroupPreviewIndex(group, 'a', 1), 1);
  assert.equal(visibleGroupPreviewIndex(group, 'a', 2), 2);
  assert.equal(visibleGroupPreviewIndex(group, 'a', 3), 2);
  // Downward [A, B]: hovering B keeps index 1, which is AFTER B once A is
  // hidden — matching the rank math's `B.rank + 1`.
  assert.equal(visibleGroupPreviewIndex(datedGroup(['A', 'B']), 'A', 1), 1);
  // Upward [A, B]: hovering A keeps index 0, before A.
  assert.equal(visibleGroupPreviewIndex(datedGroup(['A', 'B']), 'B', 0), 0);
  // Hovering another card in a multi-card group keeps its committed index.
  assert.equal(visibleGroupPreviewIndex(group, 'b', 2), 2);
  // Absent / null hidden ids leave the index alone.
  assert.equal(visibleGroupPreviewIndex(group, 'ghost', 2), 2);
  assert.equal(visibleGroupPreviewIndex(group, null, 2), 2);
  assert.equal(visibleGroupPreviewIndex(group, 'a', null), null);
  // Clamped to the visible pile (a single hidden card leaves two).
  assert.equal(visibleGroupPreviewIndex(group, 'a', 9), 2);
  assert.equal(visibleGroupPreviewIndex(datedGroup(['only']), 'only', 1), 0);
});

// ── Dated rank math (mirrors agendaMoveTargetAt) ─────────────────────────

function datedGroup(taskIds: string[]): DateGroup {
  return {
    id: dateGroupId('PLANNED', '2026-11-21'),
    status: 'PLANNED',
    key: '2026-11-21',
    date: '2026-11-21',
    undated: false,
    taskIds,
  };
}

test('agendaRankForDrop: below the target takes rank + 1', () => {
  const group = datedGroup(['a', 'b', 'c']);
  const rows = plannedRowsByTaskId([
    row('a', { agenda_sort_order: 0 }),
    row('b', { agenda_sort_order: 2 }),
    row('c', { agenda_sort_order: 5 }),
  ]);

  assert.equal(agendaRankForDrop(group, rows, 'c', 'a'), 6);
  assert.equal(agendaRankForDrop(group, rows, 'b', 'a'), 3);
});

test('agendaRankForDrop: above the target or from another group takes its rank', () => {
  const group = datedGroup(['a', 'b', 'c']);
  const rows = plannedRowsByTaskId([
    row('a', { agenda_sort_order: 0 }),
    row('b', { agenda_sort_order: 2 }),
    row('c', { agenda_sort_order: 5 }),
  ]);

  assert.equal(agendaRankForDrop(group, rows, 'a', 'c'), 0);
  assert.equal(agendaRankForDrop(group, rows, 'b', 'c'), 2);
  assert.equal(agendaRankForDrop(group, rows, 'b', 'outsider'), 2);
});

test('agendaRankForDrop: body / self / missing rank / Undated return undefined', () => {
  const group = datedGroup(['a', 'b']);
  const rows = plannedRowsByTaskId([row('a', { agenda_sort_order: 0 })]);

  assert.equal(agendaRankForDrop(group, rows, null, 'a'), undefined);
  assert.equal(agendaRankForDrop(group, rows, 'a', 'a'), undefined);
  assert.equal(agendaRankForDrop(group, rows, 'b', 'a'), undefined);
  assert.equal(
    agendaRankForDrop({ ...group, undated: true, date: null }, rows, 'a', 'b'),
    undefined,
  );
});

// ── Undated rank math (mirrors resolveSortOrder) ─────────────────────────

test('boardRankForDrop: the hovered card rank in both directions', () => {
  const tasks = [
    task({ id: 'a', sort_order: 0 }),
    task({ id: 'b', sort_order: 2 }),
    task({ id: 'c', sort_order: 5 }),
  ];

  assert.equal(boardRankForDrop(tasks, 'b', 'c'), 2);
  assert.equal(boardRankForDrop(tasks, 'b', 'a'), 2);
});

test('boardRankForDrop: group body appends last + 1, empty pile is 0', () => {
  const tasks = [
    task({ id: 'a', sort_order: 0 }),
    task({ id: 'b', sort_order: 2 }),
    task({ id: 'c', sort_order: 5 }),
  ];

  assert.equal(boardRankForDrop(tasks, null, null), 6);
  // The mover is excluded from the append target, like the Board's `remaining`.
  assert.equal(boardRankForDrop(tasks, null, 'c'), 3);
  assert.equal(boardRankForDrop([], null, null), 0);
  assert.equal(boardRankForDrop(tasks, null, 'a'), 6);
});

test('boardRankForDrop: an unknown target falls back to append', () => {
  const tasks = [task({ id: 'a', sort_order: 4 })];
  assert.equal(boardRankForDrop(tasks, 'ghost', null), 5);
});

// ── Drop decisions ───────────────────────────────────────────────────────

const TODAY = '2026-11-20';

function decisionFixture() {
  const tasks = [
    task({ id: 'a', sort_order: 0 }),
    task({ id: 'b', sort_order: 1 }),
    task({ id: 'c', sort_order: 2 }),
    task({ id: 'noitem', sort_order: 3 }),
    task({ id: 'x', sort_order: 4 }),
    task({ id: 'u', sort_order: 5 }),
    task({ id: 'v', sort_order: 6 }),
    task({ id: 'past', sort_order: 7 }),
    task({ id: 'past2', sort_order: 8 }),
    task({ id: 'open', status: 'OPEN', sort_order: 0 }),
    task({ id: 'done', status: 'COMPLETED', sort_order: 0 }),
    task({ id: 'rowless', sort_order: 8 }),
  ];
  const rows = [
    row('a', { local_date: '2026-11-21', agenda_sort_order: 0 }),
    row('b', { local_date: '2026-11-21', agenda_sort_order: 1 }),
    row('c', { local_date: '2026-11-21', agenda_sort_order: 2 }),
    row('noitem', {
      local_date: '2026-11-21',
      agenda_sort_order: 3,
      item_id: null,
    }),
    row('x', { local_date: '2026-11-22', agenda_sort_order: 0 }),
    row('u', {
      local_date: '2076-11-20',
      undated: true,
      board_sort_order: 5,
    }),
    row('v', {
      local_date: '2076-11-20',
      undated: true,
      board_sort_order: 6,
    }),
    row('past', { local_date: '2026-11-19', agenda_sort_order: 0 }),
    row('past2', { local_date: '2026-11-19', agenda_sort_order: 1 }),
    row('open', {
      local_date: '2076-11-20',
      undated: true,
      board_sort_order: 0,
    }),
    row('done', { local_date: '2026-11-19', agenda_sort_order: 0 }),
  ];
  const groups = buildDateGroups('PLANNED', tasks, rows, () => true, TODAY);
  const byKey = new Map(groups.map((group) => [group.key, group]));
  const rowsByTask = plannedRowsByTaskId(rows);
  const byTask = taskMap(tasks);
  const group = (key: string): DateGroup => {
    const found = byKey.get(key);
    assert.ok(found, `missing group ${key}`);
    return found;
  };
  const resolve = (
    activeTaskId: string,
    over: DateDropTarget,
    activeStatus: TaskStatus = 'PLANNED',
    activeGroup: DateGroup | null = dateGroupOfTask(groups, activeTaskId),
  ) =>
    resolveDateDrop({
      status: 'PLANNED',
      activeTaskId,
      activeStatus,
      activeGroup,
      over,
      groups,
      rows: rowsByTask,
      tasks: byTask,
      today: TODAY,
    });
  return { tasks, rows, groups, group, resolve };
}

test('resolveDateDrop: PLANNED same dated group card reorders with agenda rank', () => {
  const { group, resolve } = decisionFixture();

  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'c' }), {
    kind: 'reorderDated',
    group: group('2026-11-21'),
    itemId: 'item-a',
    targetRank: 3,
  });
});

test('resolveDateDrop: PLANNED card in another dated group moves to that date', () => {
  const { group, resolve } = decisionFixture();

  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'x' }), {
    kind: 'moveToDate',
    group: group('2026-11-22'),
    itemId: 'item-a',
    targetRank: 0,
  });
  // Undated → dated card carries the hovered card's rank too.
  assert.deepEqual(resolve('u', { kind: 'card', taskId: 'x' }), {
    kind: 'moveToDate',
    group: group('2026-11-22'),
    itemId: 'item-u',
    targetRank: 0,
  });
});

test('resolveDateDrop: a dated group body appends (no targetRank)', () => {
  const { group, resolve } = decisionFixture();

  assert.deepEqual(
    resolve('a', { kind: 'group', groupId: group('2026-11-22').id }),
    { kind: 'moveToDate', group: group('2026-11-22'), itemId: 'item-a' },
  );
  assert.deepEqual(
    resolve('u', { kind: 'group', groupId: group('2026-11-22').id }),
    { kind: 'moveToDate', group: group('2026-11-22'), itemId: 'item-u' },
  );
});

test('resolveDateDrop: dropping on itself or its own group body is none', () => {
  const { group, resolve } = decisionFixture();

  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'a' }), {
    kind: 'none',
  });
  assert.deepEqual(
    resolve('a', { kind: 'group', groupId: group('2026-11-21').id }),
    {
      kind: 'none',
    },
  );
  assert.deepEqual(
    resolve('u', { kind: 'group', groupId: group('undated').id }),
    {
      kind: 'none',
    },
  );
});

test('resolveDateDrop: PLANNED dated → Undated card/group unschedules, column body is inert', () => {
  const { group, resolve } = decisionFixture();

  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'u' }), {
    kind: 'unschedule',
    itemId: 'item-a',
  });
  assert.deepEqual(
    resolve('a', { kind: 'group', groupId: group('undated').id }),
    { kind: 'unschedule', itemId: 'item-a' },
  );
  // The column's padding is not the Undated group: a PLANNED date never
  // changes from a body drop.
  assert.deepEqual(resolve('a', { kind: 'column' }), { kind: 'none' });
});

test('resolveDateDrop: PLANNED Undated card reorders, Undated body/column is none', () => {
  const { resolve } = decisionFixture();

  assert.deepEqual(resolve('u', { kind: 'card', taskId: 'v' }), {
    kind: 'reorderUndated',
    taskId: 'u',
    targetRank: 6,
  });
  assert.deepEqual(resolve('u', { kind: 'column' }), { kind: 'none' });
});

test('resolveDateDrop: PLANNED on another status card leaves the column', () => {
  const { resolve } = decisionFixture();

  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'done' }), {
    kind: 'leaveColumn',
  });
  // An OPEN card is another column's card too.
  assert.deepEqual(resolve('u', { kind: 'card', taskId: 'open' }), {
    kind: 'leaveColumn',
  });
});

test('resolveDateDrop: non-PLANNED joins a dated card or body', () => {
  const { group, resolve } = decisionFixture();

  assert.deepEqual(
    resolve('open', { kind: 'card', taskId: 'x' }, 'OPEN', null),
    {
      kind: 'joinDated',
      group: group('2026-11-22'),
      targetRank: 0,
    },
  );
  assert.deepEqual(
    resolve(
      'open',
      { kind: 'group', groupId: group('2026-11-21').id },
      'OPEN',
      null,
    ),
    { kind: 'joinDated', group: group('2026-11-21') },
  );
});

test('resolveDateDrop: non-PLANNED joins Undated by card rank or append', () => {
  const { group, resolve } = decisionFixture();

  assert.deepEqual(
    resolve('open', { kind: 'card', taskId: 'v' }, 'OPEN', null),
    {
      kind: 'joinUndated',
      targetRank: 6,
    },
  );
  assert.deepEqual(
    resolve(
      'open',
      { kind: 'group', groupId: group('undated').id },
      'OPEN',
      null,
    ),
    { kind: 'joinUndated', targetRank: 9 },
  );
  assert.deepEqual(resolve('open', { kind: 'column' }, 'OPEN', null), {
    kind: 'joinUndated',
    targetRank: 9,
  });
});

test('resolveDateDrop: non-PLANNED on a non-Planned card is none', () => {
  const { resolve } = decisionFixture();

  assert.deepEqual(
    resolve('open', { kind: 'card', taskId: 'done' }, 'OPEN', null),
    {
      kind: 'none',
    },
  );
  assert.deepEqual(
    resolve('open', { kind: 'card', taskId: 'ghost' }, 'OPEN', null),
    {
      kind: 'none',
    },
  );
});

test('resolveDateDrop: past dated targets are inert in every direction', () => {
  const { group, resolve } = decisionFixture();
  const pastGroup = group('2026-11-19');

  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'past' }), {
    kind: 'none',
  });
  assert.deepEqual(resolve('a', { kind: 'group', groupId: pastGroup.id }), {
    kind: 'none',
  });
  // Even the past group's own members cannot reorder there.
  assert.deepEqual(resolve('past', { kind: 'group', groupId: pastGroup.id }), {
    kind: 'none',
  });
  assert.deepEqual(
    resolve('open', { kind: 'card', taskId: 'past' }, 'OPEN', null),
    { kind: 'none' },
  );
  assert.deepEqual(
    resolve('open', { kind: 'group', groupId: pastGroup.id }, 'OPEN', null),
    { kind: 'none' },
  );
});

test('resolveDateDrop: a past dated group still reorders inside itself', () => {
  const { group, resolve } = decisionFixture();
  const pastGroup = group('2026-11-19');

  // A same-group reorder is the agenda `/move`, which has no date floor: the
  // card may reorder inside its OWN past day. `past` (rank 0) dropped over
  // `past2` (rank 1) lands just after it.
  assert.deepEqual(resolve('past', { kind: 'card', taskId: 'past2' }), {
    kind: 'reorderDated',
    group: pastGroup,
    itemId: 'item-past',
    targetRank: 2,
  });
  // The reverse direction takes the hovered card's own rank.
  assert.deepEqual(resolve('past2', { kind: 'card', taskId: 'past' }), {
    kind: 'reorderDated',
    group: pastGroup,
    itemId: 'item-past2',
    targetRank: 0,
  });
  // A card from another group still cannot move into the past day.
  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'past2' }), {
    kind: 'none',
  });
});

test('resolveDateDrop: today itself is a valid dated target', () => {
  const tasks = [
    task({ id: 'a', sort_order: 0 }),
    task({ id: 'today', sort_order: 1 }),
  ];
  const rows = [
    row('a', { local_date: '2026-11-21', agenda_sort_order: 0 }),
    row('today', { local_date: TODAY, agenda_sort_order: 0 }),
  ];
  const groups = buildDateGroups('PLANNED', tasks, rows, () => true, TODAY);
  const todayGroup = groups.find((group) => group.key === TODAY);
  assert.ok(todayGroup);

  assert.deepEqual(
    resolveDateDrop({
      status: 'PLANNED',
      activeTaskId: 'a',
      activeStatus: 'PLANNED',
      activeGroup: dateGroupOfTask(groups, 'a'),
      over: { kind: 'group', groupId: todayGroup.id },
      groups,
      rows: plannedRowsByTaskId(rows),
      tasks: taskMap(tasks),
      today: TODAY,
    }),
    { kind: 'moveToDate', group: todayGroup, itemId: 'item-a' },
  );
});

test('resolveDateDrop: a rowless PLANNED task has no item id, so date writes are refused', () => {
  const { resolve } = decisionFixture();

  // `noitem` is dated but its row has no item_id; `rowless` has no row at all.
  assert.deepEqual(resolve('noitem', { kind: 'card', taskId: 'x' }), {
    kind: 'none',
  });
  assert.deepEqual(resolve('noitem', { kind: 'column' }), { kind: 'none' });
  assert.deepEqual(resolve('rowless', { kind: 'card', taskId: 'x' }), {
    kind: 'none',
  });
});

test('resolveDateDrop: unknown or malformed group ids are none', () => {
  const { resolve } = decisionFixture();

  assert.deepEqual(resolve('a', { kind: 'group', groupId: '2026-11-22' }), {
    kind: 'none',
  });
  assert.deepEqual(
    resolve('a', { kind: 'group', groupId: 'planned-group:2030-01-01' }),
    { kind: 'none' },
  );
});

// ── No mutation of inputs ────────────────────────────────────────────────

test('buildDateGroups and resolveDateDrop never mutate their inputs', () => {
  const tasks = [
    task({ id: 'b', sort_order: 1 }),
    task({ id: 'a', sort_order: 0 }),
    task({ id: 'u', sort_order: 2 }),
  ];
  const rows = [
    row('b', { local_date: '2026-11-21', agenda_sort_order: 1 }),
    row('a', { local_date: '2026-11-21', agenda_sort_order: 0 }),
    row('u', { local_date: '2076-11-20', undated: true, board_sort_order: 2 }),
  ];
  const tasksBefore = JSON.parse(JSON.stringify(tasks));
  const rowsBefore = JSON.parse(JSON.stringify(rows));

  const groups = buildDateGroups('PLANNED', tasks, rows, () => true, TODAY);
  const groupsBefore = JSON.parse(JSON.stringify(groups));
  resolveDateDrop({
    status: 'PLANNED',
    activeTaskId: 'a',
    activeStatus: 'PLANNED',
    activeGroup: dateGroupOfTask(groups, 'a'),
    over: { kind: 'card', taskId: 'b' },
    groups,
    rows: plannedRowsByTaskId(rows),
    tasks: taskMap(tasks),
    today: TODAY,
  });
  resolveDateDrop({
    status: 'PLANNED',
    activeTaskId: 'a',
    activeStatus: 'PLANNED',
    activeGroup: dateGroupOfTask(groups, 'a'),
    over: { kind: 'group', groupId: groups[0].id },
    groups,
    rows: plannedRowsByTaskId(rows),
    tasks: taskMap(tasks),
    today: TODAY,
  });

  assert.deepEqual(tasks, tasksBefore);
  assert.deepEqual(rows, rowsBefore);
  assert.deepEqual(groups, groupsBefore);
});

// ── Optimistic row edits ─────────────────────────────────────────────────

const DATE = '2026-11-21';

test('applyPlannedAgendaMove: shifts only target-date dated peers at/after the rank', () => {
  const rows = [
    row('a', {
      item_id: 'item-a',
      local_date: DATE,
      agenda_sort_order: 0,
    }),
    row('b', {
      item_id: 'item-b',
      local_date: DATE,
      agenda_sort_order: 1,
    }),
    row('c', {
      item_id: 'item-c',
      local_date: DATE,
      agenda_sort_order: 2,
    }),
    row('x', {
      item_id: 'item-x',
      local_date: '2026-11-22',
      agenda_sort_order: 5,
    }),
    row('u', {
      item_id: 'item-u',
      local_date: '2076-11-20',
      agenda_sort_order: 5,
      undated: true,
    }),
  ];
  const before = JSON.parse(JSON.stringify(rows));

  const next = applyPlannedAgendaMove(rows, DATE, 'item-a', 2);

  assert.deepEqual(
    next.map((entry) => [entry.task_id, entry.agenda_sort_order]),
    [
      ['a', 2],
      ['b', 1],
      ['c', 3],
      ['x', 5],
      ['u', 5],
    ],
  );
  assert.deepEqual(rows, before);
  assert.notEqual(next, rows);
});

test('applyPlannedAgendaMove: no-op, missing mover and an undated mover keep the reference', () => {
  const rows = [
    row('a', { item_id: 'item-a', local_date: DATE, agenda_sort_order: 0 }),
    row('b', { item_id: 'item-b', local_date: DATE, agenda_sort_order: 1 }),
    row('u', {
      item_id: 'item-u',
      local_date: '2076-11-20',
      agenda_sort_order: 4,
      undated: true,
    }),
  ];

  // `b` already sits at the target rank and has no peer at/after it.
  assert.equal(applyPlannedAgendaMove(rows, DATE, 'item-b', 1), rows);
  assert.equal(applyPlannedAgendaMove(rows, DATE, 'ghost', 0), rows);
  assert.equal(applyPlannedAgendaMove(rows, '2076-11-20', 'item-u', 0), rows);
});

test('applyPlannedBoardReorder: an upward move shifts the crossed peers down', () => {
  const rows = [
    row('a', { board_sort_order: 0 }),
    row('b', { board_sort_order: 1 }),
    row('c', { board_sort_order: 2 }),
    row('u', { board_sort_order: 3, undated: true }),
  ];
  const before = JSON.parse(JSON.stringify(rows));

  const next = applyPlannedBoardReorder(rows, 'u', 0, idsOf(rows));

  assert.deepEqual(
    next.map((entry) => [entry.task_id, entry.board_sort_order]),
    [
      ['a', 1],
      ['b', 2],
      ['c', 3],
      ['u', 0],
    ],
  );
  assert.deepEqual(rows, before);
});

test('applyPlannedBoardReorder: a downward move mirrors reorder_in_place', () => {
  const rows = [
    row('a', { board_sort_order: 0 }),
    row('b', { board_sort_order: 1 }),
    row('c', { board_sort_order: 2 }),
  ];

  // A dropped onto C sends C's own rank; the crossed peers (B, C) shift up
  // one, so the visible order is [B, C, A], not [B, A, C].
  const next = applyPlannedBoardReorder(rows, 'a', 2, idsOf(rows));

  assert.deepEqual(
    next.map((entry) => [entry.task_id, entry.board_sort_order]),
    [
      ['a', 2],
      ['b', 0],
      ['c', 1],
    ],
  );
});

test('applyPlannedBoardReorder: a no-op and a missing task keep the reference', () => {
  const rows = [
    row('a', { board_sort_order: 0 }),
    row('b', { board_sort_order: 1 }),
  ];

  assert.equal(applyPlannedBoardReorder(rows, 'b', 1, idsOf(rows)), rows);
  assert.equal(applyPlannedBoardReorder(rows, 'ghost', 0, idsOf(rows)), rows);
});

test('movePlannedRowToDate: an explicit rank shifts target peers and keeps ids/Board rank', () => {
  const rows = [
    row('a', {
      item_id: 'item-a',
      local_date: '2026-11-21',
      agenda_sort_order: 4,
      board_sort_order: 9,
    }),
    row('b', {
      item_id: 'item-b',
      local_date: '2026-11-22',
      agenda_sort_order: 0,
      board_sort_order: 1,
    }),
    row('c', {
      item_id: 'item-c',
      local_date: '2026-11-22',
      agenda_sort_order: 1,
      board_sort_order: 2,
    }),
    row('u', {
      item_id: 'item-u',
      local_date: '2076-11-20',
      agenda_sort_order: 7,
      undated: true,
      board_sort_order: 3,
    }),
  ];
  const before = JSON.parse(JSON.stringify(rows));

  const next = movePlannedRowToDate(rows, 'item-a', '2026-11-22', 1);

  assert.deepEqual(
    next.map((entry) => [
      entry.task_id,
      entry.local_date,
      entry.undated,
      entry.agenda_sort_order,
      entry.board_sort_order,
    ]),
    [
      ['a', '2026-11-22', false, 1, 9],
      ['b', '2026-11-22', false, 0, 1],
      ['c', '2026-11-22', false, 2, 2],
      ['u', '2076-11-20', true, 7, 3],
    ],
  );
  assert.equal(next[0].item_id, 'item-a');
  assert.deepEqual(rows, before);
});

test('movePlannedRowToDate: without a rank appends, 0 on an empty day', () => {
  const rows = [
    row('a', {
      item_id: 'item-a',
      local_date: '2026-11-21',
      agenda_sort_order: 4,
    }),
    row('b', {
      item_id: 'item-b',
      local_date: '2026-11-22',
      agenda_sort_order: 0,
    }),
    row('c', {
      item_id: 'item-c',
      local_date: '2026-11-22',
      agenda_sort_order: 2,
    }),
  ];

  const appended = movePlannedRowToDate(rows, 'item-a', '2026-11-22');
  assert.equal(appended[0].agenda_sort_order, 3);
  assert.equal(appended[0].local_date, '2026-11-22');
  assert.equal(appended[0].undated, false);

  const empty = movePlannedRowToDate(rows, 'item-a', '2026-11-25');
  assert.equal(empty[0].agenda_sort_order, 0);
  assert.equal(empty[0].local_date, '2026-11-25');
});

test('movePlannedRowToDate: same date/rank and a missing item keep the reference', () => {
  const rows = [
    row('a', {
      item_id: 'item-a',
      local_date: '2026-11-22',
      agenda_sort_order: 1,
    }),
  ];

  assert.equal(movePlannedRowToDate(rows, 'item-a', '2026-11-22', 1), rows);
  assert.equal(movePlannedRowToDate(rows, 'ghost', '2026-11-22', 1), rows);
});

test('markPlannedRowUndated: keeps local_date and Board rank, clears the agenda rank', () => {
  const rows = [
    row('a', {
      item_id: 'item-a',
      local_date: DATE,
      agenda_sort_order: 3,
      board_sort_order: 7,
    }),
    row('b', { item_id: 'item-b', agenda_sort_order: 4 }),
  ];
  const before = JSON.parse(JSON.stringify(rows));

  const next = markPlannedRowUndated(rows, 'item-a');

  assert.deepEqual(next[0], {
    ...rows[0],
    undated: true,
    agenda_sort_order: null,
  });
  assert.equal(next[0].local_date, DATE);
  assert.equal(next[0].board_sort_order, 7);
  assert.equal(next[1], rows[1]);
  assert.deepEqual(rows, before);
});

test('markPlannedRowUndated: already-undated and missing ids keep the reference', () => {
  const rows = [
    row('u', {
      item_id: 'item-u',
      local_date: '2076-11-20',
      agenda_sort_order: null,
      undated: true,
    }),
  ];

  assert.equal(markPlannedRowUndated(rows, 'item-u'), rows);
  assert.equal(markPlannedRowUndated(rows, 'ghost'), rows);
});

test('removePlannedTask: drops the row and keeps the reference when missing', () => {
  const rows = [row('a'), row('b'), row('c')];

  const next = removePlannedTask(rows, 'b');

  assert.deepEqual(
    next.map((entry) => entry.task_id),
    ['a', 'c'],
  );
  assert.equal(next[0], rows[0]);
  assert.equal(next[1], rows[2]);
  assert.equal(removePlannedTask(rows, 'ghost'), rows);
});

test('upsertPlannedRow: replaces by task_id and preserves the other row references', () => {
  const rows = [
    row('a', { board_sort_order: 1 }),
    row('b', { board_sort_order: 2 }),
  ];
  const replacement = row('a', { board_sort_order: 9 });

  const replaced = upsertPlannedRow(rows, replacement);

  assert.equal(replaced.length, 2);
  assert.equal(replaced[0], replacement);
  assert.equal(replaced[1], rows[1]);

  const appended = upsertPlannedRow(rows, row('c', { board_sort_order: 3 }));
  assert.deepEqual(
    appended.map((entry) => entry.task_id),
    ['a', 'b', 'c'],
  );
  assert.equal(appended[0], rows[0]);
  assert.equal(appended[1], rows[1]);
});

test('upsertPlannedRow: an identical row keeps the array reference', () => {
  const rows = [row('a', { board_sort_order: 1 })];

  assert.equal(upsertPlannedRow(rows, rows[0]), rows);
  assert.equal(upsertPlannedRow(rows, { ...rows[0] }), rows);
});

test('plannedRowFromItem: builds a dated row from the agenda item and its task rank', () => {
  const item = agendaItem({
    id: 'item-a',
    ref_id: 'task-a',
    sort_order: 4,
    task: task({ id: 'task-a', sort_order: 7 }),
  });

  assert.deepEqual(plannedRowFromItem(item), {
    task_id: 'task-a',
    item_id: 'item-a',
    local_date: '2026-11-21',
    agenda_sort_order: 4,
    board_sort_order: 7,
    undated: false,
  });

  // No task embed: the caller's fallback wins, then 0.
  assert.equal(
    plannedRowFromItem(agendaItem({ ref_id: 'task-b' }), 5).board_sort_order,
    5,
  );
  assert.equal(
    plannedRowFromItem(agendaItem({ ref_id: 'task-b' })).board_sort_order,
    0,
  );
});

// ── One-call dated join (cross-column drop onto a date group) ─────────────

test('datedJoinMoveInput: sort_order is the day rank only when named', () => {
  const appended = datedJoinMoveInput('PLANNED', '2026-11-21');
  assert.deepEqual(appended, { status: 'PLANNED', date: '2026-11-21' });
  assert.equal('sort_order' in appended, false);
  assert.deepEqual(datedJoinMoveInput('PLANNED', '2026-11-21', 0), {
    status: 'PLANNED',
    date: '2026-11-21',
    sort_order: 0,
  });
});

test('dayRankForDrop: a named target rank wins', () => {
  const rows = [row('b', { local_date: DATE, agenda_sort_order: 4 })];

  assert.equal(dayRankForDrop(rows, DATE, 2, idsOf(rows)), 2);
  assert.equal(dayRankForDrop(rows, DATE, 0, idsOf(rows)), 0);
});

test('dayRankForDrop: a header/body drop takes the day Planned max + 1', () => {
  const rows = [
    row('b', { local_date: DATE, agenda_sort_order: 0 }),
    row('c', { local_date: DATE, agenda_sort_order: 2 }),
    row('n', { local_date: DATE, agenda_sort_order: null }),
    row('x', { local_date: '2026-11-22', agenda_sort_order: 9 }),
    row('u', {
      local_date: '2076-11-21',
      agenda_sort_order: 9,
      undated: true,
    }),
  ];

  assert.equal(dayRankForDrop(rows, DATE, undefined, idsOf(rows)), 3);
});

test('dayRankForDrop: a header/body drop on a day with no Planned rows omits the rank', () => {
  const rows = [
    row('x', { local_date: '2026-11-22', agenda_sort_order: 1 }),
    row('u', {
      local_date: '2076-11-21',
      agenda_sort_order: 1,
      undated: true,
    }),
  ];

  assert.equal(dayRankForDrop(rows, DATE, undefined, idsOf(rows)), undefined);
});

test('plannedJoin: a non-PLANNED mover already on the target date paints and requests the same body-drop rank', () => {
  const rows = [
    row('p1', { item_id: 'item-p1', local_date: DATE, agenda_sort_order: 0 }),
    row('p2', { item_id: 'item-p2', local_date: DATE, agenda_sort_order: 2 }),
  ];
  const mover = task({
    id: 'mover',
    status: 'WAITING',
    sort_order: 4,
    agenda: { item_id: 'item-mover', local_date: DATE, undated: false },
  });

  const rank = dayRankForDrop(rows, DATE, undefined, idsOf(rows));
  const input = datedJoinMoveInput('PLANNED', DATE, rank);
  assert.deepEqual(input, {
    status: 'PLANNED',
    date: DATE,
    sort_order: 3,
  });

  const painted = joinPlannedRowOnDate(
    rows,
    mover.id,
    mover.agenda?.item_id ?? null,
    DATE,
    5,
    rank,
  );
  assert.equal(
    painted.find((entry) => entry.task_id === mover.id)?.agenda_sort_order,
    input.sort_order,
  );
  assert.deepEqual(
    painted.map((entry) => [entry.task_id, entry.agenda_sort_order]),
    [
      ['p1', 0],
      ['p2', 2],
      ['mover', 3],
    ],
  );
});

test('two overlapping header drops keep their painted order and request ranks', () => {
  const rows = [
    row('a', { item_id: 'item-a', local_date: DATE, agenda_sort_order: 0 }),
    row('b', { item_id: 'item-b', local_date: DATE, agenda_sort_order: 1 }),
    row('c', { item_id: 'item-c', local_date: DATE, agenda_sort_order: 2 }),
  ];
  const backlog = task({
    id: 'backlog',
    status: 'OPEN',
    agenda: {
      item_id: 'item-backlog',
      local_date: '2076-11-21',
      undated: true,
    },
  });
  const progress = task({
    id: 'progress',
    status: 'IN_PROGRESS',
    agenda: { item_id: 'item-progress', local_date: DATE, undated: false },
  });
  let paintedTasks = [
    task({ id: 'a' }),
    task({ id: 'b' }),
    task({ id: 'c' }),
    backlog,
    progress,
  ];

  const firstRank = dayRankForDrop(rows, DATE, undefined, idsOf(rows));
  const firstInput = datedJoinMoveInput('PLANNED', DATE, firstRank);
  const afterFirst = joinPlannedRowOnDate(
    rows,
    backlog.id,
    'item-backlog',
    DATE,
    5,
    firstRank,
  );
  paintedTasks = applyDatedJoinTask(
    'PLANNED',
    paintedTasks,
    backlog.id,
    DATE,
    5,
  );

  const secondRank = dayRankForDrop(
    afterFirst,
    DATE,
    undefined,
    idsOf(afterFirst),
  );
  const secondInput = datedJoinMoveInput('PLANNED', DATE, secondRank);
  const afterSecond = joinPlannedRowOnDate(
    afterFirst,
    progress.id,
    'item-progress',
    DATE,
    6,
    secondRank,
  );
  paintedTasks = applyDatedJoinTask(
    'PLANNED',
    paintedTasks,
    progress.id,
    DATE,
    6,
  );

  assert.deepEqual(firstInput, {
    status: 'PLANNED',
    date: DATE,
    sort_order: 3,
  });
  assert.deepEqual(secondInput, {
    status: 'PLANNED',
    date: DATE,
    sort_order: 4,
  });
  assert.equal(
    afterFirst.find((entry) => entry.task_id === backlog.id)?.agenda_sort_order,
    firstInput.sort_order,
  );
  assert.equal(
    afterSecond.find((entry) => entry.task_id === progress.id)
      ?.agenda_sort_order,
    secondInput.sort_order,
  );
  const groups = buildDateGroups(
    'PLANNED',
    paintedTasks,
    afterSecond,
    () => true,
    TODAY,
  );
  assert.deepEqual(groups.find((group) => group.key === DATE)?.taskIds, [
    'a',
    'b',
    'c',
    'backlog',
    'progress',
  ]);
});

test('joinPlannedRowOnDate: a new row lands at the named rank and shifts target-day peers', () => {
  const rows = [
    row('b', { item_id: 'item-b', local_date: DATE, agenda_sort_order: 0 }),
    row('c', { item_id: 'item-c', local_date: DATE, agenda_sort_order: 1 }),
    row('x', {
      item_id: 'item-x',
      local_date: '2026-11-22',
      agenda_sort_order: 0,
    }),
    row('u', {
      item_id: 'item-u',
      local_date: '2076-11-20',
      agenda_sort_order: 4,
      undated: true,
    }),
  ];
  const before = JSON.parse(JSON.stringify(rows));

  const next = joinPlannedRowOnDate(rows, 'a', 'item-a', DATE, 7, 1);

  assert.deepEqual(
    next.map((entry) => [
      entry.task_id,
      entry.local_date,
      entry.undated,
      entry.agenda_sort_order,
      entry.board_sort_order,
      entry.item_id,
    ]),
    [
      ['b', DATE, false, 0, 0, 'item-b'],
      ['c', DATE, false, 2, 0, 'item-c'],
      ['x', '2026-11-22', false, 0, 0, 'item-x'],
      ['u', '2076-11-20', true, 4, 0, 'item-u'],
      ['a', DATE, false, 1, 7, 'item-a'],
    ],
  );
  assert.deepEqual(rows, before);
});

test('joinPlannedRowOnDate: without a rank a new row appends after the day max, 0 on an empty day', () => {
  const rows = [
    row('b', { local_date: DATE, agenda_sort_order: 0 }),
    row('c', { local_date: DATE, agenda_sort_order: 2 }),
    row('n', { local_date: DATE, agenda_sort_order: null }),
    row('x', { local_date: '2026-11-22', agenda_sort_order: 9 }),
    row('u', {
      local_date: '2076-11-20',
      agenda_sort_order: 9,
      undated: true,
    }),
  ];

  const appended = joinPlannedRowOnDate(rows, 'a', 'item-a', DATE, 3);
  const added = appended.find((entry) => entry.task_id === 'a');
  assert.ok(added);
  assert.deepEqual(added, {
    task_id: 'a',
    item_id: 'item-a',
    local_date: DATE,
    agenda_sort_order: 3,
    board_sort_order: 3,
    undated: false,
  });
  assert.deepEqual(
    appended.filter((entry) => entry.task_id !== 'a'),
    rows,
  );

  const empty = joinPlannedRowOnDate(rows, 'a', 'item-a', '2026-11-25', 3);
  assert.equal(
    empty.find((entry) => entry.task_id === 'a')?.agenda_sort_order,
    0,
  );
});

test('joinPlannedRowOnDate: a row already on the day keeps its rank without a rank, and the same rank never double-shifts', () => {
  const rows = [
    row('a', {
      item_id: 'item-a',
      local_date: DATE,
      agenda_sort_order: 1,
      board_sort_order: 0,
    }),
    row('b', {
      item_id: 'item-b',
      local_date: DATE,
      agenda_sort_order: 2,
      board_sort_order: 1,
    }),
  ];

  assert.equal(joinPlannedRowOnDate(rows, 'a', 'item-a', DATE, 0), rows);
  assert.equal(joinPlannedRowOnDate(rows, 'a', 'item-a', DATE, 0, 1), rows);

  const synced = joinPlannedRowOnDate(rows, 'a', 'item-a', DATE, 4, 1);
  assert.equal(synced[0].board_sort_order, 4);
  assert.equal(synced[0].agenda_sort_order, 1);
  assert.equal(synced[1].agenda_sort_order, 2);
  assert.equal(synced[0].item_id, 'item-a');

  const keptItem = joinPlannedRowOnDate(rows, 'a', null, DATE, 4, 1);
  assert.equal(keptItem[0].item_id, 'item-a');
});

test('joinPlannedRowOnDate: a named rank moves a row already on the day and shifts the crossed peers', () => {
  const rows = [
    row('a', { item_id: 'item-a', local_date: DATE, agenda_sort_order: 0 }),
    row('b', { item_id: 'item-b', local_date: DATE, agenda_sort_order: 1 }),
    row('c', { item_id: 'item-c', local_date: DATE, agenda_sort_order: 2 }),
  ];

  const next = joinPlannedRowOnDate(rows, 'a', 'item-a', DATE, 5, 2);

  assert.deepEqual(
    next.map((entry) => [
      entry.task_id,
      entry.agenda_sort_order,
      entry.board_sort_order,
    ]),
    [
      ['a', 2, 5],
      ['b', 1, 0],
      ['c', 3, 0],
    ],
  );
});

test('joinPlannedRowOnDate: a row on another day or undated moves to the target day, old peers untouched', () => {
  const rows = [
    row('a', {
      item_id: 'item-a',
      local_date: '2026-11-20',
      agenda_sort_order: 0,
    }),
    row('p', {
      item_id: 'item-p',
      local_date: '2026-11-20',
      agenda_sort_order: 1,
    }),
    row('b', { item_id: 'item-b', local_date: DATE, agenda_sort_order: 0 }),
    row('u', {
      item_id: 'item-u',
      local_date: '2076-11-21',
      agenda_sort_order: 3,
      undated: true,
    }),
  ];
  const before = JSON.parse(JSON.stringify(rows));

  const moved = joinPlannedRowOnDate(rows, 'a', 'item-a', DATE, 6, 0);
  assert.equal(moved[0].local_date, DATE);
  assert.equal(moved[0].undated, false);
  assert.equal(moved[0].agenda_sort_order, 0);
  assert.equal(moved[0].board_sort_order, 6);
  assert.equal(moved[1].agenda_sort_order, 1);
  assert.equal(moved[2].agenda_sort_order, 1);

  const unshelved = joinPlannedRowOnDate(rows, 'u', 'item-u', DATE, 2);
  const u = unshelved.find((entry) => entry.task_id === 'u');
  assert.equal(u?.undated, false);
  assert.equal(u?.local_date, DATE);
  assert.equal(u?.agenda_sort_order, 1);
  assert.deepEqual(rows, before);
});

test('applyDatedJoinTask: paints PLANNED at the Board rank, repoints agenda and shifts dest peers', () => {
  const tasks = [
    task({
      id: 'a',
      status: 'IN_PROGRESS',
      sort_order: 5,
      agenda: {
        item_id: 'item-a',
        local_date: '2076-11-20',
        undated: true,
      },
    }),
    task({ id: 'b', status: 'PLANNED', sort_order: 0 }),
    task({ id: 'c', status: 'OPEN', sort_order: 2 }),
  ];
  const before = JSON.parse(JSON.stringify(tasks));

  const next = applyDatedJoinTask('PLANNED', tasks, 'a', DATE, 0);

  assert.equal(next[0].status, 'PLANNED');
  assert.equal(next[0].sort_order, 0);
  assert.deepEqual(next[0].agenda, {
    item_id: 'item-a',
    local_date: DATE,
    undated: false,
  });
  assert.equal(next[1].sort_order, 1);
  assert.equal(next[2].status, 'OPEN');
  assert.equal(next[2].sort_order, 2);
  assert.deepEqual(tasks, before);
});

test('applyDatedJoinTask: a terminal mover paints PLANNED and keeps its missing agenda', () => {
  const tasks = [
    task({ id: 'done', status: 'COMPLETED', sort_order: 2 }),
    task({ id: 'planned', status: 'PLANNED', sort_order: 0 }),
  ];
  const before = JSON.parse(JSON.stringify(tasks));

  const next = applyDatedJoinTask('PLANNED', tasks, 'done', DATE, 3);

  assert.equal(next[0].status, 'PLANNED');
  assert.equal(next[0].sort_order, 3);
  assert.equal('agenda' in next[0], false);
  assert.deepEqual(tasks, before);

  const rowless = [task({ id: 'rowless', status: 'OPEN', agenda: null })];
  const painted = applyDatedJoinTask('PLANNED', rowless, 'rowless', DATE, 1);
  assert.equal(painted[0].status, 'PLANNED');
  assert.equal(painted[0].sort_order, 1);
  assert.equal(painted[0].agenda, null);
  assert.equal(applyDatedJoinTask('PLANNED', tasks, 'ghost', DATE, 0), tasks);
});

test('a terminal mover paints a null item_id row into the target day group', () => {
  const terminal = task({ id: 'done', status: 'COMPLETED', sort_order: 2 });
  const plannedPeer = task({ id: 'p', status: 'PLANNED', sort_order: 1 });
  const rows = [
    row('p', { item_id: 'item-p', local_date: DATE, agenda_sort_order: 0 }),
  ];
  const rank = dayRankForDrop(rows, DATE, undefined, idsOf(rows));
  assert.equal(rank, 1);

  const paintedTasks = applyDatedJoinTask(
    'PLANNED',
    [terminal, plannedPeer],
    'done',
    DATE,
    2,
  );
  const paintedRows = joinPlannedRowOnDate(rows, 'done', null, DATE, 2, rank);
  const rowDone = paintedRows.find((entry) => entry.task_id === 'done');
  assert.ok(rowDone);
  assert.equal(rowDone.item_id, null);
  assert.equal(rowDone.local_date, DATE);
  assert.equal(rowDone.undated, false);
  assert.equal(rowDone.agenda_sort_order, rank);
  assert.equal(paintedTasks[0].status, 'PLANNED');

  const groups = buildDateGroups(
    'PLANNED',
    paintedTasks,
    paintedRows,
    () => true,
    TODAY,
  );
  const dated = groups.find((group) => group.key === DATE);
  assert.deepEqual(dated?.taskIds, ['p', 'done']);
});

test('settlePlannedJoinRow: a row already on the day syncs item id and Board rank without touching the day rank', () => {
  const rows = [
    row('a', {
      item_id: null,
      local_date: DATE,
      agenda_sort_order: 3,
      board_sort_order: 1,
    }),
    row('newcomer', {
      item_id: 'item-newcomer',
      local_date: DATE,
      agenda_sort_order: 2,
      board_sort_order: 0,
    }),
  ];

  const next = settlePlannedJoinRow(rows, 'a', 'item-a', DATE, 7);

  assert.deepEqual(next, [
    row('a', {
      item_id: 'item-a',
      local_date: DATE,
      agenda_sort_order: 3,
      board_sort_order: 7,
    }),
    rows[1],
  ]);
  assert.equal(next[1], rows[1]);
  assert.equal(settlePlannedJoinRow(next, 'a', 'item-a', DATE, 7), next);
});

test('settlePlannedJoinRow: a missing or undated row falls back to an unranked join', () => {
  const rows = [
    row('p', { item_id: 'item-p', local_date: DATE, agenda_sort_order: 2 }),
  ];

  const next = settlePlannedJoinRow(rows, 'a', 'item-a', DATE, 4);

  assert.deepEqual(
    next.map((entry) => [
      entry.task_id,
      entry.local_date,
      entry.agenda_sort_order,
      entry.item_id,
    ]),
    [
      ['p', DATE, 2, 'item-p'],
      ['a', DATE, 3, 'item-a'],
    ],
  );
});

// ── WAITING column (ADR 0017) ────────────────────────────────────────────

function waiting(id: string, overrides: Partial<TaskRecord> = {}): TaskRecord {
  return task({ id, status: 'WAITING', ...overrides });
}

function agendaOn(id: string, date: string, undated = false) {
  return { item_id: `item-${id}`, local_date: date, undated };
}

test('date group ids are unique per column and both prefixes parse', () => {
  assert.equal(dateGroupId('WAITING', TODAY), `waiting-group:${TODAY}`);
  assert.notEqual(dateGroupId('WAITING', TODAY), dateGroupId('PLANNED', TODAY));
  assert.equal(dateGroupKeyFromId(`waiting-group:${TODAY}`), TODAY);
  assert.equal(dateGroupKeyFromId('waiting-group:'), null);
  assert.equal(dateGroupKeyFromId('column:WAITING'), null);
});

test('buildDateGroups WAITING: row date, then agenda date, then Today; past first, no Undated', () => {
  const tasks = [
    waiting('future', { agenda: agendaOn('future', '2026-11-19') }),
    waiting('past'),
    waiting('by-agenda', { agenda: agendaOn('by-agenda', '2026-11-25') }),
    waiting('agenda-undated', {
      agenda: agendaOn('agenda-undated', '2076-11-20', true),
    }),
    waiting('nothing'),
    waiting('row-undated', {
      agenda: agendaOn('row-undated', '2026-11-25'),
    }),
    task({ id: 'planned' }),
  ];
  const rows = [
    // The row wins over the task's own agenda date.
    row('future', { local_date: '2026-11-22' }),
    row('past', { local_date: '2026-11-18' }),
    row('row-undated', { local_date: '2076-11-20', undated: true }),
    row('planned', { local_date: '2026-11-23' }),
  ];

  const groups = buildDateGroups('WAITING', tasks, rows, () => true, TODAY);

  assert.deepEqual(
    groups.map((group) => [group.id, group.undated, group.taskIds]),
    [
      ['waiting-group:2026-11-18', false, ['past']],
      [
        `waiting-group:${TODAY}`,
        false,
        ['agenda-undated', 'nothing', 'row-undated'],
      ],
      ['waiting-group:2026-11-22', false, ['future']],
      ['waiting-group:2026-11-25', false, ['by-agenda']],
    ],
  );
  assert.equal(
    groups.every((group) => group.status === 'WAITING'),
    true,
  );
});

test('buildDateGroups WAITING: Today stays when empty or filtered out; no groups without today', () => {
  const tasks = [waiting('a')];
  const rows = [row('a', { local_date: '2026-11-22' })];

  for (const list of [[], tasks]) {
    const groups = buildDateGroups('WAITING', list, rows, () => false, TODAY);
    assert.deepEqual(
      groups.map((group) => [group.key, group.taskIds]),
      [[TODAY, []]],
    );
  }
  assert.deepEqual(
    buildDateGroups('WAITING', tasks, rows, () => true, ''),
    [],
  );
});

test('buildDateGroups WAITING: unknown ranks sort last, ties by id; a sentinel rank is ignored', () => {
  const tasks = [
    waiting('z-undated'),
    waiting('b-missing'),
    waiting('ranked-late'),
    waiting('ranked-early'),
  ];
  const rows = [
    row('z-undated', {
      local_date: '2076-11-20',
      undated: true,
      agenda_sort_order: 0,
    }),
    row('ranked-late', { local_date: TODAY, agenda_sort_order: 9 }),
    row('ranked-early', { local_date: TODAY, agenda_sort_order: 2 }),
  ];

  const [today] = buildDateGroups('WAITING', tasks, rows, () => true, TODAY);

  assert.deepEqual(today.taskIds, [
    'ranked-early',
    'ranked-late',
    'b-missing',
    'z-undated',
  ]);
});

function waitingFixture() {
  const tasks = [
    waiting('past'),
    waiting('past2'),
    waiting('older'),
    waiting('a'),
    waiting('b'),
    waiting('undated'),
    waiting('rowless'),
    waiting('noitem'),
    waiting('x'),
    task({ id: 'planned' }),
    task({ id: 'open', status: 'OPEN' }),
  ];
  const rows = [
    row('older', { local_date: '2026-11-18' }),
    row('past', { local_date: '2026-11-19', agenda_sort_order: 0 }),
    row('past2', { local_date: '2026-11-19', agenda_sort_order: 1 }),
    row('a', { local_date: TODAY, agenda_sort_order: 0 }),
    row('b', { local_date: TODAY, agenda_sort_order: 1 }),
    row('undated', {
      local_date: '2076-11-20',
      undated: true,
      agenda_sort_order: 0,
    }),
    row('noitem', { local_date: '2026-11-22', item_id: null }),
    row('x', { local_date: '2026-11-21', agenda_sort_order: 4 }),
    row('planned', { local_date: TODAY, agenda_sort_order: 5 }),
  ];
  const groups = buildDateGroups('WAITING', tasks, rows, () => true, TODAY);
  const group = (key: string): DateGroup => {
    const found = groups.find((entry) => entry.key === key);
    assert.ok(found, `missing group ${key}`);
    return found;
  };
  const header = (key: string): DateDropTarget => ({
    kind: 'group',
    groupId: group(key).id,
  });
  const card = (taskId: string): DateDropTarget => ({ kind: 'card', taskId });
  const rowsByTask = plannedRowsByTaskId(rows);
  const resolve = (
    activeTaskId: string,
    over: DateDropTarget,
    activeStatus: TaskStatus = 'WAITING',
  ) =>
    resolveDateDrop({
      status: 'WAITING',
      activeTaskId,
      activeStatus,
      activeGroup: dateGroupOfTask(groups, activeTaskId),
      over,
      groups,
      rows: rowsByTask,
      tasks: taskMap(tasks),
      today: TODAY,
    });
  return { groups, group, header, card, resolve, rowsByTask };
}

test('resolveDateDrop WAITING: same group card reorders, its own past group included', () => {
  const { group, card, header, resolve } = waitingFixture();

  assert.deepEqual(resolve('a', card('b')), {
    kind: 'reorderDated',
    group: group(TODAY),
    itemId: 'item-a',
    targetRank: 2,
  });
  assert.deepEqual(resolve('past2', card('past')), {
    kind: 'reorderDated',
    group: group('2026-11-19'),
    itemId: 'item-past2',
    targetRank: 0,
  });
  assert.deepEqual(resolve('a', header(TODAY)), { kind: 'none' });
  assert.deepEqual(resolve('past', header('2026-11-19')), { kind: 'none' });
  assert.deepEqual(resolve('a', card('undated')), { kind: 'none' });
});

test('resolveDateDrop WAITING: a fallback card dropped inside Today is a date write', () => {
  const { group, card, header, resolve } = waitingFixture();
  const move = {
    kind: 'moveToDate',
    group: group(TODAY),
    itemId: 'item-undated',
  };

  assert.deepEqual(resolve('undated', card('a')), { ...move, targetRank: 0 });
  assert.deepEqual(resolve('undated', card('rowless')), move);
  assert.deepEqual(resolve('undated', header(TODAY)), move);
});

test('resolveDateDrop WAITING: a card with no row item id joins today or later', () => {
  const { group, card, header, resolve } = waitingFixture();
  const join = { kind: 'joinDated', group: group(TODAY) };

  assert.deepEqual(resolve('rowless', card('a')), { ...join, targetRank: 0 });
  assert.deepEqual(resolve('rowless', card('undated')), join);
  assert.deepEqual(resolve('rowless', header(TODAY)), join);
  assert.deepEqual(resolve('noitem', header(TODAY)), join);
  assert.deepEqual(resolve('noitem', header('2026-11-22')), {
    kind: 'joinDated',
    group: group('2026-11-22'),
  });
  assert.deepEqual(resolve('rowless', card('x')), {
    kind: 'joinDated',
    group: group('2026-11-21'),
    targetRank: 4,
  });
  for (const over of [
    card('rowless'),
    card('past'),
    header('2026-11-19'),
    { kind: 'column' } as const,
  ]) {
    assert.deepEqual(resolve('rowless', over), { kind: 'none' });
  }
});

test('resolveDateDrop WAITING: other groups move today or later, never into the past', () => {
  const { group, card, header, resolve } = waitingFixture();

  assert.deepEqual(resolve('a', card('x')), {
    kind: 'moveToDate',
    group: group('2026-11-21'),
    itemId: 'item-a',
    targetRank: 4,
  });
  assert.deepEqual(resolve('past', header(TODAY)), {
    kind: 'moveToDate',
    group: group(TODAY),
    itemId: 'item-past',
  });
  assert.deepEqual(resolve('a', card('past')), { kind: 'none' });
  assert.deepEqual(resolve('past', card('older')), { kind: 'none' });
  assert.deepEqual(resolve('a', header('2026-11-19')), { kind: 'none' });
  assert.deepEqual(resolve('a', { kind: 'column' }), { kind: 'none' });
});

test('resolveDateDrop WAITING: an arriving card joins a date, or hands off with no date', () => {
  const { group, card, header, resolve } = waitingFixture();

  for (const status of ['OPEN', 'PLANNED'] as const) {
    const id = status === 'OPEN' ? 'open' : 'planned';
    assert.deepEqual(resolve(id, card('x'), status), {
      kind: 'joinDated',
      group: group('2026-11-21'),
      targetRank: 4,
    });
    assert.deepEqual(resolve(id, card('rowless'), status), {
      kind: 'joinDated',
      group: group(TODAY),
    });
    assert.deepEqual(resolve(id, header(TODAY), status), {
      kind: 'joinDated',
      group: group(TODAY),
    });
    for (const over of [
      card('past'),
      header('2026-11-19'),
      { kind: 'column' } as const,
    ]) {
      assert.deepEqual(resolve(id, over, status), { kind: 'joinDefault' });
    }
  }
});

test('resolveDateDrop: a card of another status means leaving the column', () => {
  const { resolve } = waitingFixture();

  assert.deepEqual(resolve('a', { kind: 'card', taskId: 'planned' }), {
    kind: 'leaveColumn',
  });
});

test('dateHoverForDecision WAITING: previews only the drops that write a position', () => {
  const { groups, group, card, header, resolve, rowsByTask } = waitingFixture();
  const hover = (id: string, over: DateDropTarget, status?: TaskStatus) =>
    dateHoverForDecision(
      resolve(id, over, status),
      over,
      groups,
      rowsByTask,
      id,
    );

  assert.deepEqual(hover('a', card('b')), {
    groupId: group(TODAY).id,
    index: 1,
  });
  // Ahead of the unranked `rowless` and `undated`.
  for (const id of ['undated', 'rowless', 'past']) {
    assert.deepEqual(hover(id, header(TODAY)), {
      groupId: group(TODAY).id,
      index: 2,
    });
  }
  assert.deepEqual(hover('open', header(TODAY), 'OPEN'), {
    groupId: group(TODAY).id,
    index: 2,
  });
  assert.deepEqual(hover('past', card('rowless')), {
    groupId: group(TODAY).id,
    index: 2,
  });
  // A dragged ranked card above the slot does not shift it.
  assert.deepEqual(
    dateHoverForDecision(
      { kind: 'joinDated', group: group(TODAY) },
      header(TODAY),
      groups,
      rowsByTask,
      'a',
    ),
    { groupId: group(TODAY).id, index: 1 },
  );
  assert.deepEqual(hover('open', card('x'), 'OPEN'), {
    groupId: group('2026-11-21').id,
    index: 0,
  });
  assert.equal(hover('open', card('past'), 'OPEN'), null);
  assert.equal(hover('open', header('2026-11-19'), 'OPEN'), null);
  assert.equal(hover('open', { kind: 'column' }, 'OPEN'), null);
});

test('dateTargetForOver: each column only claims its own ids', () => {
  const { groups, group } = waitingFixture();

  assert.deepEqual(dateTargetForOver('WAITING', 'column:WAITING', groups), {
    kind: 'column',
  });
  assert.equal(dateTargetForOver('WAITING', 'column:PLANNED', groups), null);
  assert.equal(
    dateTargetForOver('WAITING', `planned-group:${TODAY}`, groups),
    null,
  );
  assert.deepEqual(dateTargetForOver('WAITING', group(TODAY).id, groups), {
    kind: 'group',
    groupId: group(TODAY).id,
  });
  assert.equal(dateTargetGroup({ kind: 'column' }, groups), null);
});

test('WAITING joins send and paint the WAITING status', () => {
  assert.deepEqual(datedJoinMoveInput('WAITING', TODAY, 2), {
    status: 'WAITING',
    date: TODAY,
    sort_order: 2,
  });
  const tasks = [task({ id: 'a', agenda: agendaOn('a', '2026-11-25') })];
  const [painted] = applyDatedJoinTask('WAITING', tasks, 'a', TODAY, 0);
  assert.equal(painted.status, 'WAITING');
  assert.deepEqual(painted.agenda, agendaOn('a', TODAY));
});

test('rank helpers scope to the column; day shifts cross both statuses', () => {
  const rows = [
    row('w', { agenda_sort_order: 1, board_sort_order: 0 }),
    row('p', { agenda_sort_order: 7, board_sort_order: 0 }),
    row('w2', { agenda_sort_order: 0, board_sort_order: 1 }),
  ];
  const waitingIds = new Set(['w', 'w2']);

  assert.equal(dayRankForDrop(rows, '2026-11-21', undefined, waitingIds), 2);
  assert.equal(
    dayRankForDrop(rows, '2026-11-21', undefined, new Set(['p'])),
    8,
  );
  assert.equal(
    dayRankForDrop(rows, '2026-11-21', undefined, new Set()),
    undefined,
  );
  assert.deepEqual(
    applyPlannedBoardReorder(rows, 'w2', 0, waitingIds).map(
      (entry) => entry.board_sort_order,
    ),
    [1, 0, 0],
  );
  assert.deepEqual(
    applyPlannedAgendaMove(rows, '2026-11-21', 'item-w2', 1).map(
      (entry) => entry.agenda_sort_order,
    ),
    [2, 8, 1],
  );
});

test('resolveDatedDrop: picks the one dated column the over id targets', () => {
  const tasks = [
    task({ id: 'p' }),
    task({ id: 'w', status: 'WAITING' }),
    task({ id: 'o', status: 'OPEN' }),
  ];
  const rows = [row('p'), row('w', { agenda_sort_order: 1 })];
  const groupsByStatus = {
    PLANNED: buildDateGroups('PLANNED', tasks, rows, () => true, TODAY),
    WAITING: buildDateGroups('WAITING', tasks, rows, () => true, TODAY),
  };
  const drop = (activeTaskId: string, overId: string) =>
    resolveDatedDrop({
      activeTaskId,
      activeStatus: taskMap(tasks).get(activeTaskId)!.status,
      overId,
      groupsByStatus,
      rows: plannedRowsByTaskId(rows),
      tasks: taskMap(tasks),
      today: TODAY,
    });

  assert.equal(drop('w', 'p')?.status, 'PLANNED');
  assert.equal(drop('w', 'p')?.decision.kind, 'joinDated');
  assert.equal(drop('p', 'w')?.status, 'WAITING');
  assert.equal(drop('p', 'w')?.decision.kind, 'joinDated');
  assert.equal(drop('o', 'column:WAITING')?.decision.kind, 'joinDefault');
  assert.equal(drop('o', 'column:OPEN'), null);
  assert.equal(drop('w', 'o'), null);
});
