import { test } from 'node:test';
import assert from 'node:assert/strict';
import { queryClient } from '@/lib/queryClient';
import { queryKeys } from '@/app/queries/keys';
import type {
  AgendaItemRecord,
  MoveAgendaItemInput,
  MoveTaskInput,
  MoveTaskResponse,
  PlannedBoardResponse,
  PlannedBoardRow,
  RescheduleAgendaItemInput,
  TaskRecord,
  TaskStatus,
} from '@/app/types';
import {
  replaceCachedTask,
  withTaskAgendaFromItem,
} from '../../../home/agenda-helpers';
import {
  capturePlannedRowPatches,
  captureTaskPatches,
  restorePlannedRowPatchesWithMeta,
  restoreTaskPatchesWithMeta,
} from '../optimistic-move';
import type { PlannedRowPatch, TaskPatch } from '../optimistic-move';
import { plannedRowFromItem, upsertPlannedRow } from '../../dated-column';
import type { DateGroup } from '../../dated-column';
import type {
  MoveAgendaItemMutation,
  MoveCore,
  MoveTaskMutation,
  RescheduleAgendaItemMutation,
} from './useMoveCore';

(globalThis as { __API_BASE_URL__?: string }).__API_BASE_URL__ =
  'http://localhost';
const { useDatedMoves } = await import('./useDatedMoves');
const { useFlatMoves } = await import('./useFlatMoves');

const TODAY = '2026-11-20';
const DATE = '2026-11-21';
const OTHER_DATE = '2026-11-22';
const SENTINEL = '2076-11-21';

function task(
  overrides: Partial<TaskRecord> & { status?: TaskStatus } = {},
): TaskRecord {
  const { status = 'PLANNED', ...rest } = overrides;
  return {
    id: rest.id ?? 'task',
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
    local_date: DATE,
    agenda_sort_order: 0,
    board_sort_order: 0,
    undated: false,
    ...overrides,
  };
}

function datedGroup(taskIds: string[], date = DATE): DateGroup {
  return {
    id: `planned-group:${date}`,
    status: 'PLANNED',
    key: date,
    date,
    undated: false,
    taskIds,
  };
}

function setup({
  tasks,
  rows,
  moveError,
}: {
  tasks: TaskRecord[];
  rows: PlannedBoardRow[];
  moveError?: string;
}) {
  queryClient.clear();
  queryClient.setQueryData(queryKeys.tasks.all, { tasks });
  queryClient.setQueryData<PlannedBoardResponse>(
    queryKeys.agenda.boardPlanned(),
    { today: TODAY, time_zone: 'Asia/Jakarta', rows },
  );
  const calls = {
    move: [] as {
      id: string;
      input: MoveTaskInput;
      rowsAtCall: PlannedBoardRow[];
      tasksAtCall: TaskRecord[];
    }[],
    reschedule: [] as {
      id: string;
      input: RescheduleAgendaItemInput;
      rowsAtCall: PlannedBoardRow[];
    }[],
    errors: [] as string[],
    reconcile: [] as { tasks?: boolean; planned?: boolean }[],
  };
  const readTasks = () =>
    queryClient.getQueryData<{ tasks: TaskRecord[] }>(queryKeys.tasks.all)
      ?.tasks ?? [];
  const readRows = () =>
    queryClient.getQueryData<PlannedBoardResponse>(
      queryKeys.agenda.boardPlanned(),
    )?.rows ?? [];
  const setTasks = (
    updater: TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]),
  ): void => {
    queryClient.setQueryData<{ tasks: TaskRecord[] }>(
      queryKeys.tasks.all,
      (old) => ({
        tasks:
          typeof updater === 'function' ? updater(old?.tasks ?? []) : updater,
      }),
    );
  };
  const patchPlannedRows = (
    updater: (rows: PlannedBoardRow[]) => PlannedBoardRow[],
  ): void => {
    queryClient.setQueryData<PlannedBoardResponse>(
      queryKeys.agenda.boardPlanned(),
      (prev) => (prev ? { ...prev, rows: updater(prev.rows) } : prev),
    );
  };
  const applyOptimisticPlannedRows = (
    updater: (rows: PlannedBoardRow[]) => PlannedBoardRow[],
  ): PlannedRowPatch[] => {
    const before = queryClient.getQueryData<PlannedBoardResponse>(
      queryKeys.agenda.boardPlanned(),
    )?.rows;
    if (!before) return [];
    const after = updater(before);
    const patches = capturePlannedRowPatches(before, after);
    if (after !== before) patchPlannedRows(() => after);
    return patches;
  };
  const rollbackPlannedRows = (patches: PlannedRowPatch[]): boolean => {
    if (patches.length === 0) return false;
    const current = queryClient.getQueryData<PlannedBoardResponse>(
      queryKeys.agenda.boardPlanned(),
    )?.rows;
    if (!current) return false;
    const result = restorePlannedRowPatchesWithMeta(current, patches);
    if (result.items !== current) patchPlannedRows(() => result.items);
    return result.skipped;
  };
  const applyTaskUpdate = (
    updater: (prev: TaskRecord[]) => TaskRecord[],
  ): TaskPatch[] => {
    const before = readTasks();
    const after = updater(before);
    const patches = captureTaskPatches(before, after);
    setTasks(after);
    return patches;
  };
  const rollbackTasks = (patches: TaskPatch[]): boolean => {
    if (patches.length === 0) return false;
    const current = readTasks();
    const result = restoreTaskPatchesWithMeta(current, patches);
    if (result.items !== current) setTasks(result.items);
    return result.skipped;
  };
  const mergePlannedItem = (
    item: AgendaItemRecord,
    undated?: boolean,
  ): void => {
    const merged: PlannedBoardRow =
      undated === true
        ? {
            task_id: item.ref_id,
            item_id: item.id,
            local_date: item.local_date,
            agenda_sort_order: null,
            board_sort_order: item.task?.sort_order ?? 0,
            undated: true,
          }
        : plannedRowFromItem(item);
    patchPlannedRows((rows) => upsertPlannedRow(rows, merged));
    const today =
      queryClient.getQueryData<PlannedBoardResponse>(
        queryKeys.agenda.boardPlanned(),
      )?.today ?? TODAY;
    setTasks((prev) =>
      withTaskAgendaFromItem(replaceCachedTask(prev, item.task), item, today),
    );
  };
  const core = {
    setActionError: (message: string) => {
      calls.errors.push(message);
    },
    addMoving: () => {},
    removeMoving: () => {},
    beginPlannedMove: () => true,
    endPlannedMove: () => {},
    moveErrorMessage: (err: unknown) =>
      err instanceof Error ? err.message : 'Move failed',
    applyTaskUpdate,
    rollbackTasks,
    readTasksCache: readTasks,
    patchPlannedRows,
    applyOptimisticPlannedRows,
    rollbackPlannedRows,
    mergePlannedItem,
    cancelPlannedRead: () =>
      queryClient.cancelQueries({ queryKey: queryKeys.agenda.boardPlanned() }),
    refreshPlannedBoard: () => {},
    reconcileAfterSkipped: (flags: { tasks?: boolean; planned?: boolean }) => {
      calls.reconcile.push(flags);
    },
  } as unknown as MoveCore;

  const moveTaskMutation = {
    mutateAsync: async ({
      id,
      input,
    }: {
      id: string;
      input: MoveTaskInput;
    }): Promise<MoveTaskResponse> => {
      calls.move.push({
        id,
        input,
        rowsAtCall: readRows(),
        tasksAtCall: readTasks(),
      });
      if (moveError) throw new Error(moveError);
      const current = readTasks().find((entry) => entry.id === id);
      if (!current) throw new Error('missing task');
      const itemId = current.agenda?.item_id ?? `item-${id}`;
      return {
        task: {
          ...current,
          status: input.status,
          sort_order: input.sort_order ?? current.sort_order,
          agenda: input.date
            ? { item_id: itemId, local_date: input.date, undated: false }
            : current.agenda,
        },
        event: null,
      };
    },
  } as unknown as MoveTaskMutation;

  const rescheduleAgendaItemMutation = {
    mutateAsync: async ({
      id,
      input,
    }: {
      id: string;
      input: RescheduleAgendaItemInput;
    }) => {
      calls.reschedule.push({ id, input, rowsAtCall: readRows() });
      const current = readRows().find((entry) => entry.item_id === id);
      return {
        item: {
          id,
          user_id: 'u1',
          local_date: input.date ?? current?.local_date ?? DATE,
          kind: 'task',
          ref_id: current?.task_id ?? '',
          sort_order: input.sort_order ?? 99,
          task: null,
          occurrence: null,
        } satisfies AgendaItemRecord,
      };
    },
  } as unknown as RescheduleAgendaItemMutation;

  const moveAgendaItemMutation = {
    mutateAsync: async ({
      id,
      input,
    }: {
      id: string;
      input: MoveAgendaItemInput;
    }) => {
      const current = readRows().find((entry) => entry.item_id === id);
      return {
        item: {
          id,
          user_id: 'u1',
          local_date: current?.local_date ?? DATE,
          kind: 'task',
          ref_id: current?.task_id ?? '',
          sort_order: input.sort_order,
          task: null,
          occurrence: null,
        } satisfies AgendaItemRecord,
      };
    },
  } as unknown as MoveAgendaItemMutation;

  const planned = useDatedMoves({
    setTasks,
    moveTaskMutation,
    moveAgendaItemMutation,
    rescheduleAgendaItemMutation,
    core,
  });
  const flat = useFlatMoves({
    tasksRef: { current: readTasks() },
    setTasks,
    moveTaskMutation,
    core,
  });
  return { planned, flat, calls, readTasks, readRows };
}

const onDate = (taskId: string, rank: number) =>
  row(taskId, { local_date: DATE, agenda_sort_order: rank });

test('drag moveToDate on a header/body sends the day Planned max + 1 for any source date', async () => {
  const harness = setup({
    tasks: [
      task({ id: 'a', agenda: null }),
      task({ id: 'b', agenda: null }),
      task({
        id: 'x',
        agenda: { item_id: 'item-x', local_date: OTHER_DATE, undated: false },
      }),
      task({
        id: 'u',
        agenda: { item_id: 'item-u', local_date: SENTINEL, undated: true },
      }),
    ],
    rows: [
      onDate('a', 0),
      onDate('b', 2),
      row('x', {
        item_id: 'item-x',
        local_date: OTHER_DATE,
        agenda_sort_order: 5,
      }),
      row('u', {
        item_id: 'item-u',
        local_date: SENTINEL,
        agenda_sort_order: 3,
        undated: true,
      }),
    ],
  });

  await harness.planned.moveToDateForDrop('PLANNED', 'x', DATE, 'item-x');
  const first = harness.calls.reschedule[0];
  assert.deepEqual(first.input, { date: DATE, sort_order: 3 });
  assert.equal(
    first.rowsAtCall.find((entry) => entry.item_id === 'item-x')
      ?.agenda_sort_order,
    3,
  );

  await harness.planned.moveToDateForDrop('PLANNED', 'u', DATE, 'item-u');
  const second = harness.calls.reschedule[1];
  assert.deepEqual(second.input, { date: DATE, sort_order: 4 });
  assert.equal(
    second.rowsAtCall.find((entry) => entry.item_id === 'item-u')
      ?.agenda_sort_order,
    4,
  );
});

test('moveToDate + joinDated mix keeps request ranks and painted order', async () => {
  const harness = setup({
    tasks: [
      task({ id: 'a', agenda: null }),
      task({ id: 'b', agenda: null }),
      task({
        id: 'x',
        agenda: { item_id: 'item-x', local_date: OTHER_DATE, undated: false },
      }),
      task({
        id: 'backlog',
        status: 'OPEN',
        agenda: {
          item_id: 'item-backlog',
          local_date: SENTINEL,
          undated: true,
        },
      }),
      task({
        id: 'far',
        status: 'OPEN',
        agenda: {
          item_id: 'item-far',
          local_date: OTHER_DATE,
          undated: false,
        },
      }),
    ],
    rows: [
      onDate('a', 0),
      onDate('b', 2),
      row('x', {
        item_id: 'item-x',
        local_date: OTHER_DATE,
        agenda_sort_order: 5,
      }),
    ],
  });

  await harness.planned.moveToDateForDrop('PLANNED', 'x', DATE, 'item-x');
  await harness.planned.joinDated('backlog', datedGroup(['a', 'b', 'x']));
  await harness.planned.joinDated(
    'far',
    datedGroup(['a', 'b', 'x', 'backlog']),
  );

  assert.deepEqual(harness.calls.reschedule[0].input, {
    date: DATE,
    sort_order: 3,
  });
  assert.deepEqual(harness.calls.move[0].input, {
    status: 'PLANNED',
    date: DATE,
    sort_order: 4,
  });
  assert.deepEqual(harness.calls.move[1].input, {
    status: 'PLANNED',
    date: DATE,
    sort_order: 5,
  });
  assert.equal(
    harness.calls.move[0].rowsAtCall.find(
      (entry) => entry.task_id === 'backlog',
    )?.agenda_sort_order,
    4,
  );
  assert.equal(
    harness.calls.move[1].rowsAtCall.find((entry) => entry.task_id === 'far')
      ?.agenda_sort_order,
    5,
  );
  assert.deepEqual(
    harness
      .readRows()
      .filter((entry) => entry.local_date === DATE)
      .sort(
        (left, right) =>
          (left.agenda_sort_order ?? 0) - (right.agenda_sort_order ?? 0),
      )
      .map((entry) => entry.task_id),
    ['a', 'b', 'x', 'backlog', 'far'],
  );
});

test('non-drag moveToDate still omits sort_order', async () => {
  const harness = setup({
    tasks: [
      task({ id: 'a', agenda: null }),
      task({
        id: 'x',
        agenda: { item_id: 'item-x', local_date: OTHER_DATE, undated: false },
      }),
    ],
    rows: [
      onDate('a', 0),
      row('x', {
        item_id: 'item-x',
        local_date: OTHER_DATE,
        agenda_sort_order: 5,
      }),
    ],
  });

  await harness.planned.moveToDate('x', DATE, 'item-x');

  const input = harness.calls.reschedule[0].input;
  assert.deepEqual(input, { date: DATE });
  assert.equal('sort_order' in input, false);
});

test('drag moveToDate on a hovered card keeps its targetRank', async () => {
  const harness = setup({
    tasks: [
      task({ id: 'a', agenda: null }),
      task({
        id: 'x',
        agenda: { item_id: 'item-x', local_date: OTHER_DATE, undated: false },
      }),
    ],
    rows: [
      onDate('a', 0),
      row('x', {
        item_id: 'item-x',
        local_date: OTHER_DATE,
        agenda_sort_order: 5,
      }),
    ],
  });

  await harness.planned.moveToDateForDrop('PLANNED', 'x', DATE, 'item-x', 1);

  assert.deepEqual(harness.calls.reschedule[0].input, {
    date: DATE,
    sort_order: 1,
  });
});

const waitingGroup = (taskIds: string[]): DateGroup => ({
  ...datedGroup(taskIds),
  id: `waiting-group:${DATE}`,
  status: 'WAITING',
});

const agendaOn = (id: string, date = OTHER_DATE) => ({
  item_id: `item-${id}`,
  local_date: date,
  undated: false,
});

function plannedSource() {
  return {
    tasks: [
      task({ id: 'w', status: 'WAITING' }),
      task({ id: 'p', agenda: agendaOn('p') }),
    ],
    rows: [
      onDate('w', 2),
      row('p', { local_date: OTHER_DATE, agenda_sort_order: 5 }),
    ],
  };
}

test('joinDated to WAITING sends the status and date, painting row and task', async () => {
  const harness = setup(plannedSource());

  await harness.planned.joinDated('p', waitingGroup(['w']));

  const call = harness.calls.move[0];
  assert.deepEqual(call.input, {
    status: 'WAITING',
    date: DATE,
    sort_order: 3,
  });
  const painted = call.rowsAtCall.find((entry) => entry.task_id === 'p');
  assert.equal(painted?.local_date, DATE);
  assert.equal(painted?.agenda_sort_order, 3);
  const paintedTask = call.tasksAtCall.find((entry) => entry.id === 'p');
  assert.equal(paintedTask?.status, 'WAITING');
  assert.deepEqual(paintedTask?.agenda, agendaOn('p', DATE));
  assert.equal(harness.readRows().length, 2);
});

test('joinDated to WAITING failure restores a PLANNED source row', async () => {
  const source = plannedSource();
  const harness = setup({ ...source, moveError: 'nope' });

  await harness.planned.joinDated('p', waitingGroup(['w']));

  assert.deepEqual(harness.readRows(), source.rows);
  // `task.agenda` is left to the refetch: the cache clones nested objects.
  assert.deepEqual(
    harness.readTasks().map((entry) => [entry.id, entry.status]),
    [
      ['w', 'WAITING'],
      ['p', 'PLANNED'],
    ],
  );
  assert.deepEqual(harness.calls.reconcile.at(-1), {
    tasks: true,
    planned: true,
  });
  assert.deepEqual(harness.calls.errors, ['nope']);
});

test('joinDated to WAITING failure removes the row it added', async () => {
  const tasks = [task({ id: 'ip', status: 'IN_PROGRESS', agenda: null })];
  const harness = setup({ tasks, rows: [onDate('other', 0)], moveError: 'no' });

  await harness.planned.joinDated('ip', waitingGroup([]));

  assert.equal(
    harness.calls.move[0].rowsAtCall.some((entry) => entry.task_id === 'ip'),
    true,
  );
  assert.deepEqual(harness.readRows(), [onDate('other', 0)]);
  assert.deepEqual(harness.readTasks(), tasks);
});

test('moveToDateForDrop in WAITING ranks after that column only', async () => {
  const harness = setup({
    tasks: [
      task({ id: 'w', status: 'WAITING' }),
      task({ id: 'p' }),
      task({ id: 'x', status: 'WAITING', agenda: agendaOn('x') }),
    ],
    rows: [
      onDate('w', 1),
      onDate('p', 7),
      row('x', { local_date: OTHER_DATE }),
    ],
  });

  await harness.planned.moveToDateForDrop('WAITING', 'x', DATE, 'item-x');

  assert.deepEqual(harness.calls.reschedule[0].input, {
    date: DATE,
    sort_order: 2,
  });
});

test('a default Waiting join sends the status alone', async () => {
  const harness = setup(plannedSource());

  await harness.flat.moveTaskToStatus('p', 'WAITING');

  assert.deepEqual(harness.calls.move[0].input, { status: 'WAITING' });
});
