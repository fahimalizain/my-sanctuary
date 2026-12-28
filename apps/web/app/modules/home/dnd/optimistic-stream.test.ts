import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { AgendaPages } from '../../../queries/agenda';
import type { AgendaItemRecord, TaskRecord } from '../../../types';
import {
  diffAgendaPages,
  restorePartialAgendaPages,
  rollbackAgendaPages,
} from './optimistic-stream';

function item(
  id: string,
  localDate: string,
  sortOrder: number,
): AgendaItemRecord {
  return {
    id,
    user_id: 'u',
    local_date: localDate,
    kind: 'occurrence',
    ref_id: id,
    sort_order: sortOrder,
    task: null,
    occurrence: null,
  };
}

function pages(
  items: AgendaItemRecord[],
  backlog: AgendaItemRecord[] = [],
): AgendaPages {
  return {
    pages: [
      {
        items,
        backlog,
        from: '2026-08-23',
        to: '2026-09-22',
        today: '2026-08-23',
        time_zone: 'UTC',
        anchor_date: '2026-08-23',
        earliest_date: '2026-08-23',
      },
    ],
    pageParams: [{ from: '2026-08-23', to: '2026-09-22' }],
  };
}

test('optimistic rollback: reverts only the touched items and keeps later moves', () => {
  const a0 = item('a', '2026-08-23', 0);
  const b0 = item('b', '2026-08-23', 1);
  const before = pages([a0, b0]);
  const a1 = { ...a0, sort_order: 2 };
  const after = pages([b0, a1]);
  const change = diffAgendaPages(before, after);

  // Later B moved to tomorrow successfully; A's same-day move fails late.
  const bTomorrow = { ...b0, local_date: '2026-08-24', sort_order: 0 };
  const current = pages([a1], []);
  const currentWithSecondPage: AgendaPages = {
    pages: [
      ...current.pages,
      {
        ...current.pages[0],
        items: [bTomorrow],
        from: '2026-08-24',
        to: '2026-09-23',
      },
    ],
    pageParams: current.pageParams,
  };
  const rolled = rollbackAgendaPages(currentWithSecondPage, change);
  assert.ok(rolled);
  const today = rolled.pages[0].items;
  const tomorrow = rolled.pages[1].items;
  assert.deepEqual(
    today.map((entry) => entry.id),
    ['a'],
  );
  assert.equal(today[0].sort_order, 0);
  assert.deepEqual(
    tomorrow.map((entry) => entry.id),
    ['b'],
  );
  assert.equal(tomorrow[0].local_date, '2026-08-24');
});

test('optimistic rollback: restores peer ranks when nothing else touched them', () => {
  const a0 = item('a', '2026-08-23', 0);
  const b0 = item('b', '2026-08-23', 1);
  const before = pages([a0, b0]);
  const a1 = { ...a0, sort_order: 2 };
  const after = pages([b0, a1]);
  const change = diffAgendaPages(before, after);
  const rolled = rollbackAgendaPages(after, change);
  assert.ok(rolled);
  const items = rolled.pages[0].items;
  assert.deepEqual(
    items.map((entry) => [entry.id, entry.sort_order]),
    [
      ['a', 0],
      ['b', 1],
    ],
  );
});

test('optimistic rollback: cross-day move returns the row to its source page', () => {
  const a0 = item('a', '2026-08-23', 0);
  const c0 = item('c', '2026-08-24', 0);
  const before = pages([a0, c0]);
  const a1 = { ...a0, local_date: '2026-08-24', sort_order: 0 };
  const c1 = { ...c0, sort_order: 1 };
  const after = pages([c1, a1]);
  const change = diffAgendaPages(before, after);
  const rolled = rollbackAgendaPages(after, change);
  assert.ok(rolled);
  const restored = rolled.pages[0].items;
  assert.equal(restored.length, 2);
  const a = restored.find((entry) => entry.id === 'a');
  const c = restored.find((entry) => entry.id === 'c');
  assert.equal(a?.local_date, '2026-08-23');
  assert.equal(a?.sort_order, 0);
  assert.equal(c?.sort_order, 0);
  assert.equal(restored[0].id, 'a');
  assert.equal(restored[1].id, 'c');
});

function taskItem(
  id: string,
  localDate: string,
  sortOrder: number,
  status: TaskRecord['status'] = 'PLANNED',
): AgendaItemRecord {
  return {
    id,
    user_id: 'u',
    local_date: localDate,
    kind: 'task',
    ref_id: `task-${id}`,
    sort_order: sortOrder,
    task: {
      id: `task-${id}`,
      title: id,
      display_title: id,
      status,
      sort_order: sortOrder,
    } as unknown as TaskRecord,
    occurrence: null,
  };
}

test('optimistic restorePartial: reverts the merged mover to its source date with the new task', () => {
  const moved = taskItem('a', '2026-08-23', 0);
  const peer = taskItem('b', '2026-08-23', 1);
  const target = taskItem('c', '2026-08-24', 0);
  const before = pages([moved, peer, target]);
  const movedAfter = { ...moved, local_date: '2026-08-24', sort_order: 0 };
  const targetAfter = { ...target, sort_order: 1 };
  const after = pages([peer, targetAfter, movedAfter]);
  const change = diffAgendaPages(before, after);
  const freshTask = { ...movedAfter.task!, status: 'WAITING' as const };
  const mergedMover = { ...movedAfter, task: freshTask };
  const current = pages([peer, targetAfter, mergedMover]);
  const restored = restorePartialAgendaPages(
    current,
    change,
    'a',
    freshTask,
    'on-today',
    '2026-08-23',
  );
  assert.ok(restored);
  const items = restored.pages[0].items;
  const a = items.find((entry) => entry.id === 'a');
  const c = items.find((entry) => entry.id === 'c');
  assert.equal(a?.local_date, '2026-08-23');
  assert.equal(a?.task, freshTask);
  assert.equal(c?.sort_order, 0);
});

test('optimistic restorePartial: does not revert a mover that moved elsewhere', () => {
  const moved = taskItem('a', '2026-08-23', 0);
  const peer = taskItem('b', '2026-08-23', 1);
  const target = taskItem('c', '2026-08-24', 0);
  const before = pages([moved, peer, target]);
  const movedAfter = { ...moved, local_date: '2026-08-24', sort_order: 0 };
  const targetAfter = { ...target, sort_order: 1 };
  const after = pages([peer, targetAfter, movedAfter]);
  const change = diffAgendaPages(before, after);
  const freshTask = { ...movedAfter.task!, status: 'WAITING' as const };
  const elsewhere = pages([
    peer,
    targetAfter,
    { ...movedAfter, local_date: '2026-08-25', task: freshTask },
  ]);
  const restored = restorePartialAgendaPages(
    elsewhere,
    change,
    'a',
    freshTask,
    'on-today',
    '2026-08-23',
  );
  assert.ok(restored);
  const a = restored.pages[0].items.find((entry) => entry.id === 'a');
  assert.equal(a?.local_date, '2026-08-25');

  const inBacklog = pages(
    [peer, targetAfter],
    [{ ...movedAfter, task: freshTask }],
  );
  const restoredBacklog = restorePartialAgendaPages(
    inBacklog,
    change,
    'a',
    freshTask,
    'as-is',
    '2026-08-23',
  );
  assert.ok(restoredBacklog);
  const backlogCopy = restoredBacklog.pages[0].backlog.find(
    (entry) => entry.id === 'a',
  );
  assert.ok(backlogCopy, 'a mover that moved to another list is not reverted');
  assert.equal(backlogCopy?.local_date, '2026-08-24');
});
