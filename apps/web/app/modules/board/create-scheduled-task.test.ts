import { test } from 'node:test';
import assert from 'node:assert/strict';
import type {
  MoveTaskInput,
  MoveTaskResponse,
  PlannedBoardResponse,
  TaskRecord,
} from '@/app/types';
import {
  createScheduledTask,
  type CreateScheduledTaskDeps,
} from './create-scheduled-task';

const DATE = '2026-08-24';
const SENTINEL = '2076-08-20';

function task(overrides: Partial<TaskRecord> = {}): TaskRecord {
  return {
    id: 'task-new',
    user_id: 'u-1',
    title: 'Work',
    display_title: 'Work',
    description: '',
    duration_minutes: 15,
    priority: 'medium',
    difficulty: 'easy',
    sort_order: 5,
    status: 'OPEN',
    created_at: '2026-08-20T00:00:00Z',
    updated_at: '2026-08-20T00:00:00Z',
    focused: false,
    category: {
      id: 'cat-1',
      title: 'Work',
      slug: 'work',
      list_id: 'list-1',
      inherited_list_id: 'list-1',
      is_untracked: false,
      color: '#2a5c8a',
    },
    agenda: { item_id: 'item-new', local_date: SENTINEL, undated: true },
    ...overrides,
  };
}

type TasksUpdater = TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]);

function columnIds(
  tasks: TaskRecord[],
  status: TaskRecord['status'],
): string[] {
  return tasks
    .filter((entry) => entry.status === status)
    .sort(
      (a, b) =>
        a.sort_order - b.sort_order || a.created_at.localeCompare(b.created_at),
    )
    .map((entry) => entry.id);
}

function plannedBoard(): PlannedBoardResponse {
  return {
    today: '2026-08-23',
    time_zone: 'Asia/Jakarta',
    rows: [
      {
        task_id: 'task-other',
        item_id: 'item-other',
        local_date: DATE,
        agenda_sort_order: 2,
        board_sort_order: 3,
        undated: false,
      },
    ],
  };
}

function setup({
  createStatus,
  extraTasks = [],
  moveTask,
}: {
  createStatus?: Parameters<typeof createScheduledTask>[1]['createStatus'];
  extraTasks?: TaskRecord[];
  moveTask: (
    id: string,
    input: MoveTaskInput,
    current: { tasks: TaskRecord[]; planned: PlannedBoardResponse | undefined },
    mutateTasks: (updater: TasksUpdater) => void,
  ) => Promise<MoveTaskResponse>;
}) {
  const created = task();
  const other = task({
    id: 'task-other',
    status: 'PLANNED',
    sort_order: 3,
    agenda: { item_id: 'item-other', local_date: DATE, undated: false },
  });
  let tasks: TaskRecord[] = [other, ...extraTasks, created];
  let planned: PlannedBoardResponse | undefined = plannedBoard();
  const calls = {
    cancel: 0,
    errors: [] as string[],
    invalidations: 0,
    successInvalidations: 0,
    successInvalidationsAtMove: null as number | null,
    move: [] as { id: string; input: MoveTaskInput }[],
    nextToMove: null as {
      tasks: TaskRecord[];
      planned: PlannedBoardResponse | undefined;
    } | null,
    nextAtInvalidate: null as {
      tasks: TaskRecord[];
      planned: PlannedBoardResponse | undefined;
    } | null,
    nextAtSuccessInvalidate: null as {
      tasks: TaskRecord[];
      planned: PlannedBoardResponse | undefined;
    } | null,
  };
  const mutateTasks = (updater: TasksUpdater) => {
    tasks = typeof updater === 'function' ? updater(tasks) : updater;
  };
  const deps: CreateScheduledTaskDeps = {
    setTasks: mutateTasks,
    setPlannedBoardCache: (updater) => {
      planned = typeof updater === 'function' ? updater(planned) : updater;
    },
    cancelPlannedRead: async () => {
      calls.cancel += 1;
    },
    moveTask: async (id, input) => {
      calls.move.push({ id, input });
      calls.nextToMove = { tasks, planned };
      calls.successInvalidationsAtMove = calls.successInvalidations;
      return moveTask(id, input, { tasks, planned }, mutateTasks);
    },
    setActionError: (message) => {
      calls.errors.push(message);
    },
    invalidateAfterFailure: () => {
      calls.invalidations += 1;
      calls.nextAtInvalidate = { tasks, planned };
    },
    invalidateAfterSuccess: () => {
      calls.successInvalidations += 1;
      calls.nextAtSuccessInvalidate = { tasks, planned };
    },
  };
  return {
    created,
    calls,
    deps,
    input: {
      task: created,
      date: DATE,
      createStatus,
      tasksBeforeMove: tasks,
    },
    read: () => ({ tasks, planned }),
  };
}

test('createScheduledTask paints optimistically then merges the dated move', async () => {
  const moved = task({
    status: 'PLANNED',
    sort_order: 4,
    agenda: { item_id: 'item-new', local_date: DATE, undated: false },
  });
  const harness = setup({
    createStatus: 'OPEN',
    moveTask: async () => ({ task: moved, event: null }),
  });

  await createScheduledTask(harness.deps, harness.input);

  assert.equal(harness.calls.cancel, 1);
  assert.deepEqual(harness.calls.move, [
    { id: 'task-new', input: { status: 'PLANNED', date: DATE } },
  ]);
  const optimistic = harness.calls.nextToMove!;
  const optimisticTask = optimistic.tasks.find((t) => t.id === 'task-new');
  assert.equal(optimisticTask?.status, 'PLANNED');
  assert.equal(optimisticTask?.sort_order, 4);
  assert.deepEqual(optimisticTask?.agenda, {
    item_id: 'item-new',
    local_date: DATE,
    undated: false,
  });
  const optimisticRow = optimistic.planned?.rows.find(
    (row) => row.task_id === 'task-new',
  );
  assert.deepEqual(optimisticRow, {
    task_id: 'task-new',
    item_id: 'item-new',
    local_date: DATE,
    agenda_sort_order: 3,
    board_sort_order: 4,
    undated: false,
  });

  const final = harness.read();
  assert.deepEqual(
    final.tasks.find((t) => t.id === 'task-new'),
    moved,
  );
  assert.deepEqual(
    final.planned?.rows.find((row) => row.task_id === 'task-new'),
    optimisticRow,
  );
  assert.deepEqual(harness.calls.errors, []);
  assert.equal(harness.calls.invalidations, 0);
  assert.equal(harness.calls.successInvalidations, 1);
  assert.equal(harness.calls.successInvalidationsAtMove, 0);
  assert.deepEqual(harness.calls.nextAtSuccessInvalidate, final);
});

test('createScheduledTask targets WAITING and paints its date row', async () => {
  const waitingPeer = task({
    id: 'task-wait',
    status: 'WAITING',
    sort_order: 0,
    created_at: '2026-08-20T00:00:00Z',
  });
  const moved = task({
    status: 'WAITING',
    sort_order: 0,
    agenda: { item_id: 'item-new', local_date: DATE, undated: false },
  });
  const harness = setup({
    createStatus: 'WAITING',
    extraTasks: [waitingPeer],
    moveTask: async () => ({ task: moved, event: null }),
  });

  await createScheduledTask(harness.deps, harness.input);

  assert.deepEqual(harness.calls.move, [
    { id: 'task-new', input: { status: 'WAITING', date: DATE } },
  ]);
  const optimistic = harness.calls.nextToMove!;
  assert.deepEqual(columnIds(optimistic.tasks, 'WAITING'), [
    'task-new',
    'task-wait',
  ]);
  assert.equal(
    optimistic.tasks.find((t) => t.id === 'task-wait')?.sort_order,
    1,
  );
  const optimisticRow = optimistic.planned?.rows.find(
    (row) => row.task_id === 'task-new',
  );
  assert.equal(optimisticRow?.local_date, DATE);
  assert.equal(optimisticRow?.agenda_sort_order, 3);
  const final = harness.read();
  assert.deepEqual(columnIds(final.tasks, 'WAITING'), [
    'task-new',
    'task-wait',
  ]);
  assert.equal(final.tasks.find((t) => t.id === 'task-wait')?.sort_order, 1);
  assert.deepEqual(
    final.tasks.find((t) => t.id === 'task-new'),
    moved,
  );
  assert.equal(
    final.planned?.rows.find((row) => row.task_id === 'task-new')?.local_date,
    DATE,
  );
  assert.equal(harness.calls.successInvalidations, 1);
});

test('createScheduledTask invalidates the planned read after the success write', async () => {
  const moved = task({
    status: 'PLANNED',
    sort_order: 4,
    agenda: { item_id: 'item-new', local_date: DATE, undated: false },
  });
  const harness = setup({
    createStatus: 'OPEN',
    moveTask: async () => ({ task: moved, event: null }),
  });

  await createScheduledTask(harness.deps, harness.input);

  const after = harness.read();
  assert.equal(harness.calls.successInvalidationsAtMove, 0);
  assert.equal(harness.calls.successInvalidations, 1);
  assert.deepEqual(harness.calls.nextAtSuccessInvalidate, after);
  assert.deepEqual(
    after.planned?.rows.find((row) => row.task_id === 'task-new'),
    {
      task_id: 'task-new',
      item_id: 'item-new',
      local_date: DATE,
      agenda_sort_order: 3,
      board_sort_order: 4,
      undated: false,
    },
  );
});

test('createScheduledTask restores create state before invalidating on failure', async () => {
  const harness = setup({
    createStatus: 'OPEN',
    moveTask: async () => {
      throw new Error('date write failed');
    },
  });

  await createScheduledTask(harness.deps, harness.input);

  const after = harness.read();
  const restored = after.tasks.find((t) => t.id === 'task-new');
  assert.deepEqual(restored, harness.created);
  assert.equal(
    after.tasks.filter((t) => t.id === 'task-new').length,
    1,
    'no duplicate task',
  );
  assert.deepEqual(after.planned, plannedBoard());
  assert.deepEqual(harness.calls.errors, ['date write failed']);
  assert.equal(harness.calls.invalidations, 1);
  assert.equal(harness.calls.successInvalidations, 0);
  assert.deepEqual(harness.calls.nextAtInvalidate, after);
});

test('createScheduledTask failure restores peers and keeps a concurrent change', async () => {
  const peerA = task({ id: 'wait-a', status: 'WAITING', sort_order: 0 });
  const peerB = task({ id: 'wait-b', status: 'WAITING', sort_order: 1 });
  const harness = setup({
    createStatus: 'WAITING',
    extraTasks: [peerA, peerB],
    moveTask: async (_id, _input, _current, mutateTasks) => {
      mutateTasks((prev) =>
        prev.map((t) => (t.id === 'wait-a' ? { ...t, sort_order: 9 } : t)),
      );
      throw new Error('move failed');
    },
  });

  await createScheduledTask(harness.deps, harness.input);

  const after = harness.read();
  assert.deepEqual(
    after.tasks.find((t) => t.id === 'task-new'),
    harness.created,
  );
  assert.equal(after.tasks.find((t) => t.id === 'wait-a')?.sort_order, 9);
  assert.equal(after.tasks.find((t) => t.id === 'wait-b')?.sort_order, 1);
  assert.deepEqual(after.planned, plannedBoard());
  assert.deepEqual(harness.calls.errors, ['move failed']);
  assert.equal(harness.calls.invalidations, 1);
  assert.equal(harness.calls.successInvalidations, 0);
});
