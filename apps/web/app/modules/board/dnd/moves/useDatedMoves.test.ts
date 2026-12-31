import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { QueryObserver } from '@tanstack/react-query';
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
const { useMoveCore } = await import('./useMoveCore');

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
  rescheduleError,
  gate = async () => {},
  agendaAfterMove,
}: {
  tasks: TaskRecord[];
  rows: PlannedBoardRow[];
  moveError?: string;
  rescheduleError?: string;
  /** Holds each write open until it resolves. */
  gate?: (id: string) => Promise<void>;
  agendaAfterMove?: TaskRecord['agenda'];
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
  let real!: MoveCore;
  renderToStaticMarkup(
    createElement(function Core() {
      real = useMoveCore({
        setMovingIds: () => {},
        setTasks,
        plannedToday: TODAY,
      });
      return null;
    }),
  );
  const core: MoveCore = {
    ...real,
    setActionError: (message) => {
      calls.errors.push(String(message));
    },
    reconcileAfterSkipped: (flags) => {
      calls.reconcile.push(flags);
      real.reconcileAfterSkipped(flags);
    },
  };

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
      await gate(id);
      if (moveError) throw new Error(moveError);
      const current = readTasks().find((entry) => entry.id === id);
      if (!current) throw new Error('missing task');
      const itemId = current.agenda?.item_id ?? `item-${id}`;
      return {
        task: {
          ...current,
          status: input.status,
          sort_order:
            input.date &&
            tasks.find((entry) => entry.id === id)?.status === input.status
              ? current.sort_order
              : (input.sort_order ?? current.sort_order),
          agenda: input.date
            ? { item_id: itemId, local_date: input.date, undated: false }
            : agendaAfterMove !== undefined
              ? agendaAfterMove
              : // The server's stored row, not the optimistic paint.
                tasks.find((entry) => entry.id === id)?.agenda,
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
      await gate(id);
      if (rescheduleError) throw new Error(rescheduleError);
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
      await gate(id);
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

function rowlessWaiting() {
  return {
    tasks: [
      task({ id: 'w', status: 'WAITING', sort_order: 1 }),
      task({
        id: 'r',
        status: 'WAITING',
        sort_order: 4,
        agenda: agendaOn('r', OTHER_DATE),
      }),
    ],
    rows: [onDate('w', 2)],
  };
}

test('joinDated within WAITING paints synchronously and keeps every Board rank', async () => {
  const harness = setup(rowlessWaiting());

  const done = harness.planned.joinDated('r', waitingGroup(['w', 'r']));

  assert.deepEqual(placement(harness, 'r'), {
    status: 'WAITING',
    date: DATE,
    rank: 3,
  });
  assert.equal(
    harness.readRows().find((entry) => entry.task_id === 'r')?.board_sort_order,
    4,
  );
  await done;
  assert.deepEqual(harness.calls.move[0].input, {
    status: 'WAITING',
    date: DATE,
    sort_order: 3,
  });
  assert.deepEqual(placement(harness, 'r'), {
    status: 'WAITING',
    date: DATE,
    rank: 3,
  });
  assert.deepEqual(
    harness.readTasks().map((entry) => entry.sort_order),
    [1, 4],
  );
});

test('joinDated within WAITING failure removes the row and restores the agenda', async () => {
  const source = rowlessWaiting();
  const harness = setup({ ...source, moveError: 'no' });

  await harness.planned.joinDated('r', waitingGroup(['w', 'r']), 2);

  assert.deepEqual(harness.readRows(), source.rows);
  assert.deepEqual(harness.readTasks(), source.tasks);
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

const held = <T = void>() => {
  let release!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((resolve, fail) => {
    release = resolve;
    reject = fail;
  });
  return { promise, release, reject };
};

const settled = () => new Promise((resolve) => setImmediate(resolve));

const readPlanned = () =>
  queryClient.getQueryData<PlannedBoardResponse>(
    queryKeys.agenda.boardPlanned(),
  )!;

const placement = (harness: ReturnType<typeof setup>, taskId: string) => {
  const found = harness.readRows().find((entry) => entry.task_id === taskId);
  const owner = harness.readTasks().find((entry) => entry.id === taskId);
  return {
    status: owner?.status,
    date: found && !found.undated ? found.local_date : null,
    rank: found?.undated ? owner?.sort_order : found?.agenda_sort_order,
  };
};

function syncSource() {
  return {
    tasks: [
      task({ id: 'a', agenda: agendaOn('a', DATE) }),
      task({ id: 'x', sort_order: 1, agenda: agendaOn('x', DATE) }),
      task({
        id: 'u',
        sort_order: 5,
        agenda: { item_id: 'item-u', local_date: SENTINEL, undated: true },
      }),
      task({ id: 'w', status: 'WAITING', agenda: agendaOn('w') }),
    ],
    rows: [
      onDate('a', 0),
      row('x', { agenda_sort_order: 1, board_sort_order: 1 }),
      row('u', {
        local_date: SENTINEL,
        agenda_sort_order: 0,
        board_sort_order: 5,
        undated: true,
      }),
      row('w', { local_date: OTHER_DATE }),
    ],
  };
}

const SYNC_CASES: Array<
  [
    string,
    (harness: ReturnType<typeof setup>) => Promise<unknown>,
    string,
    ReturnType<typeof placement>,
  ]
> = [
  [
    'reorderDated',
    (h) => h.planned.reorderDated('x', datedGroup(['a', 'x']), 'item-x', 0),
    'x',
    { status: 'PLANNED', date: DATE, rank: 0 },
  ],
  [
    'moveToDateForDrop',
    (h) => h.planned.moveToDateForDrop('PLANNED', 'x', OTHER_DATE, 'item-x', 4),
    'x',
    { status: 'PLANNED', date: OTHER_DATE, rank: 4 },
  ],
  [
    'joinDated',
    (h) => h.planned.joinDated('w', datedGroup(['a', 'x']), 1),
    'w',
    { status: 'PLANNED', date: DATE, rank: 1 },
  ],
  [
    'reorderUndated',
    (h) => h.planned.reorderUndated('u', 0),
    'u',
    { status: 'PLANNED', date: null, rank: 0 },
  ],
  [
    'unschedule',
    (h) => h.planned.unschedule('x', 'item-x'),
    'x',
    { status: 'PLANNED', date: null, rank: 1 },
  ],
  [
    'joinUndated',
    (h) => h.planned.joinUndated('w', 2),
    'w',
    { status: 'PLANNED', date: null, rank: 2 },
  ],
];

for (const [name, run, taskId, expected] of SYNC_CASES) {
  test(`${name} paints the final placement synchronously`, async () => {
    const harness = setup(syncSource());

    const done = run(harness);

    assert.deepEqual(placement(harness, taskId), expected);
    await done;
    assert.deepEqual(
      harness.calls.errors.filter((e) => e !== 'null'),
      [],
    );
  });
}

test('a paint right after cancelling a pending Planned read survives it', async () => {
  const harness = setup(syncSource());
  const stale = readPlanned();
  const read = held<PlannedBoardResponse>();
  const pending = queryClient
    .fetchQuery({
      queryKey: queryKeys.agenda.boardPlanned(),
      queryFn: () => read.promise,
      staleTime: 0,
    })
    .catch(() => {});

  const done = harness.planned.unschedule('x', 'item-x');
  assert.equal(placement(harness, 'x').date, null);

  read.release(stale);
  await Promise.all([pending, done]);
  await settled();
  assert.equal(placement(harness, 'x').date, null);
});

test('joinUndated never exposes a dated row for the card', async () => {
  const harness = setup(syncSource());
  const dates: Array<string | null> = [];
  const unsubscribe = queryClient.getQueryCache().subscribe(() => {
    const found = harness.readRows().find((entry) => entry.task_id === 'w');
    dates.push(found && !found.undated ? found.local_date : null);
  });

  await harness.planned.joinUndated('w', 2);
  await settled();
  unsubscribe();

  // The first notification is the task paint, one statement before the row's.
  assert.deepEqual(new Set(dates.slice(1)), new Set([null]));
  assert.deepEqual(harness.calls.reschedule[0].input, { unschedule: true });
  assert.equal(harness.calls.reschedule[0].id, 'item-w');
});

test('joinUndated skips the unschedule when the move reports no dated row', async () => {
  const harness = setup({ ...syncSource(), agendaAfterMove: null });

  await harness.planned.joinUndated('w', 2);

  assert.equal(harness.calls.reschedule.length, 0);
});

test('joinUndated move failure restores task and row', async () => {
  const source = syncSource();
  const harness = setup({ ...source, moveError: 'nope' });

  await harness.planned.joinUndated('w', 2);

  assert.deepEqual(harness.readRows(), source.rows);
  assert.equal(placement(harness, 'w').status, 'WAITING');
  assert.deepEqual(harness.calls.errors, ['nope']);
});

test('joinUndated unschedule failure shows PLANNED on the old date', async () => {
  const harness = setup({ ...syncSource(), rescheduleError: 'nope' });

  await harness.planned.joinUndated('w', 2);

  assert.equal(placement(harness, 'w').status, 'PLANNED');
  assert.equal(placement(harness, 'w').date, OTHER_DATE);
  assert.deepEqual(harness.calls.errors, [
    'Moved to Planned, but could not move it to Undated: nope',
  ]);
  assert.equal(
    harness.calls.reconcile.some((flags) => flags.planned),
    true,
  );
});

test('a move settling first does not repaint over one still in flight', async () => {
  const first = held();
  const second = held();
  const harness = setup({
    ...syncSource(),
    gate: (id) => (id === 'a' ? first.promise : second.promise),
  });
  const stale = readPlanned();
  const reads: Array<ReturnType<typeof held<PlannedBoardResponse>>> = [];
  const unsubscribe = new QueryObserver(queryClient, {
    queryKey: queryKeys.agenda.boardPlanned(),
    queryFn: () => {
      reads.push(held<PlannedBoardResponse>());
      return reads.at(-1)!.promise;
    },
    staleTime: Infinity,
  }).subscribe(() => {});

  const moveA = harness.flat.moveTaskToStatus('a', 'WAITING');
  const moveX = harness.planned.moveToDateForDrop(
    'PLANNED',
    'x',
    OTHER_DATE,
    'item-x',
  );
  // What `useMoveTask`'s onSettled does.
  void first.promise.then(() =>
    queryClient.invalidateQueries({
      queryKey: queryKeys.agenda.boardPlanned(),
    }),
  );
  first.release();
  await moveA;
  assert.equal(reads.length, 1);
  reads[0].release(stale);
  await settled();
  assert.equal(placement(harness, 'x').date, OTHER_DATE);
  assert.equal(reads.length, 1);

  second.release();
  await moveX;
  assert.equal(reads.length, 2);
  reads[1].release(readPlanned());
  await settled();
  assert.equal(placement(harness, 'x').date, OTHER_DATE);
  unsubscribe();
});

for (const moveError of [undefined, 'nope']) {
  test(`reorderDated ${moveError ? 'failure' : 'success'} refetches once over a foreign read`, async () => {
    const write = held();
    const harness = setup({ ...syncSource(), gate: () => write.promise });
    const stale = readPlanned();
    const reads: Array<ReturnType<typeof held<PlannedBoardResponse>>> = [];
    const unsubscribe = new QueryObserver(queryClient, {
      queryKey: queryKeys.agenda.boardPlanned(),
      queryFn: () => {
        reads.push(held<PlannedBoardResponse>());
        return reads.at(-1)!.promise;
      },
      staleTime: Infinity,
    }).subscribe(() => {});

    const done = harness.planned.reorderDated(
      'x',
      datedGroup(['a', 'x']),
      'item-x',
      0,
    );
    void queryClient.invalidateQueries({
      queryKey: queryKeys.agenda.boardPlanned(),
    });
    reads[0].release(stale);
    await settled();
    assert.equal(placement(harness, 'x').rank, 1);
    assert.equal(reads.length, 1);

    if (moveError) write.reject(new Error(moveError));
    else write.release();
    await done;
    assert.equal(reads.length, 2);

    const server = {
      ...stale,
      rows: stale.rows.map((entry) =>
        !moveError && (entry.task_id === 'a' || entry.task_id === 'x')
          ? { ...entry, agenda_sort_order: entry.task_id === 'x' ? 0 : 1 }
          : entry,
      ),
    };
    reads[1].release(server);
    await settled();
    assert.deepEqual(harness.readRows(), server.rows);
    assert.equal(reads.length, 2);
    unsubscribe();
  });
}
