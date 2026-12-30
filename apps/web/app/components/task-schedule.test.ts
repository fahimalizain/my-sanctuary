import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { TaskRecord } from '../types';
import {
  createHighlightedStatus,
  createScheduleLabel,
  createSchedulePlansTask,
  createScheduleTarget,
  createScheduleVisible,
  taskScheduleOptions,
} from './task-schedule';

const TODAY = '2026-08-23';

function task(overrides: Partial<TaskRecord> = {}): TaskRecord {
  return {
    id: 'task-1',
    user_id: 'u-1',
    title: 'Work',
    display_title: 'Work',
    description: '',
    duration_minutes: 15,
    priority: 'medium',
    difficulty: 'easy',
    sort_order: 0,
    status: 'PLANNED',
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
    agenda: {
      item_id: 'item-1',
      local_date: TODAY,
      undated: false,
    },
    ...overrides,
  };
}

test('taskScheduleOptions labels dated rows relative to today', () => {
  assert.equal(taskScheduleOptions(task(), TODAY).label, 'Today');
  assert.equal(
    taskScheduleOptions(
      task({
        agenda: { item_id: 'i', local_date: '2026-08-24', undated: false },
      }),
      TODAY,
    ).label,
    'Tomorrow',
  );
  assert.equal(
    taskScheduleOptions(
      task({
        agenda: { item_id: 'i', local_date: '2026-08-30', undated: false },
      }),
      TODAY,
    ).label,
    'Sun 30 Aug',
  );
});

test('taskScheduleOptions labels undated and rowless agenda states', () => {
  assert.equal(
    taskScheduleOptions(
      task({
        agenda: { item_id: 'i', local_date: '2076-08-23', undated: true },
      }),
      TODAY,
    ).label,
    'Undated',
  );
  assert.equal(
    taskScheduleOptions(
      task({
        status: 'OPEN',
        agenda: { item_id: 'i', local_date: '2076-08-23', undated: true },
      }),
      TODAY,
    ).label,
    'Backlog',
  );
  const noRow = taskScheduleOptions(task({ agenda: null }), TODAY);
  assert.equal(noRow.label, 'Not scheduled');
  assert.equal(noRow.visible, true);
  assert.equal(noRow.disabledReason, 'Not on the agenda');
  assert.equal(noRow.canBacklog, false);
  assert.equal(noRow.canUnschedule, false);
});

test('taskScheduleOptions hides the row when agenda is absent or terminal', () => {
  const absent = task({ agenda: undefined });
  assert.equal(taskScheduleOptions(absent, TODAY).visible, false);
  assert.equal(
    taskScheduleOptions(task({ status: 'COMPLETED', agenda: undefined }), TODAY)
      .visible,
    false,
  );
  assert.equal(
    taskScheduleOptions(task({ status: 'DISCARDED', agenda: undefined }), TODAY)
      .visible,
    false,
  );
  assert.equal(
    taskScheduleOptions(task({ status: 'COMPLETED' }), TODAY).visible,
    false,
  );
  assert.equal(
    taskScheduleOptions(task({ status: 'DISCARDED' }), TODAY).visible,
    false,
  );
});

test('taskScheduleOptions disables IN_PROGRESS with a pause hint', () => {
  const options = taskScheduleOptions(task({ status: 'IN_PROGRESS' }), TODAY);
  assert.equal(options.visible, true);
  assert.equal(options.disabledReason, 'Pause the task to reschedule');
  assert.equal(options.canBacklog, false);
  assert.equal(options.canUnschedule, false);
});

test('taskScheduleOptions offers backlog and unschedule per server rules', () => {
  assert.deepEqual(taskScheduleOptions(task({ status: 'PLANNED' }), TODAY), {
    visible: true,
    label: 'Today',
    disabledReason: null,
    canBacklog: true,
    canUnschedule: true,
  });
  assert.deepEqual(
    taskScheduleOptions(
      task({
        status: 'PLANNED',
        agenda: { item_id: 'i', local_date: '2076-08-23', undated: true },
      }),
      TODAY,
    ),
    {
      visible: true,
      label: 'Undated',
      disabledReason: null,
      canBacklog: true,
      canUnschedule: false,
    },
  );
  const openDated = taskScheduleOptions(task({ status: 'OPEN' }), TODAY);
  assert.equal(openDated.canBacklog, true);
  assert.equal(openDated.canUnschedule, false);
  const openUndated = taskScheduleOptions(
    task({
      status: 'OPEN',
      agenda: { item_id: 'i', local_date: '2076-08-23', undated: true },
    }),
    TODAY,
  );
  assert.equal(openUndated.label, 'Backlog');
  assert.equal(openUndated.canBacklog, false);
  assert.equal(openUndated.canUnschedule, false);
  const waiting = taskScheduleOptions(task({ status: 'WAITING' }), TODAY);
  assert.equal(waiting.disabledReason, null);
  assert.equal(waiting.canBacklog, false);
  assert.equal(waiting.canUnschedule, false);
});

test('createScheduleVisible shows the picker only for dateable create columns', () => {
  assert.equal(createScheduleVisible(undefined), true);
  assert.equal(createScheduleVisible('OPEN'), true);
  assert.equal(createScheduleVisible('PLANNED'), true);
  assert.equal(createScheduleVisible('WAITING'), true);
  assert.equal(createScheduleVisible('IN_PROGRESS'), false);
  assert.equal(createScheduleVisible('COMPLETED'), false);
  assert.equal(createScheduleVisible('DISCARDED'), false);
});

test('createScheduleTarget plans unless the destination is WAITING', () => {
  assert.equal(createScheduleTarget(undefined), 'PLANNED');
  assert.equal(createScheduleTarget('OPEN'), 'PLANNED');
  assert.equal(createScheduleTarget('PLANNED'), 'PLANNED');
  assert.equal(createScheduleTarget('WAITING'), 'WAITING');
});

test('createHighlightedStatus follows a picked date', () => {
  assert.equal(createHighlightedStatus('OPEN', false), 'OPEN');
  assert.equal(createHighlightedStatus('OPEN', true), 'PLANNED');
  assert.equal(createHighlightedStatus('PLANNED', true), 'PLANNED');
  assert.equal(createHighlightedStatus('WAITING', false), 'WAITING');
  assert.equal(createHighlightedStatus('WAITING', true), 'WAITING');
});

test('createSchedulePlansTask hints only for OPEN or Lists create', () => {
  assert.equal(createSchedulePlansTask(undefined), true);
  assert.equal(createSchedulePlansTask('OPEN'), true);
  assert.equal(createSchedulePlansTask('PLANNED'), false);
  assert.equal(createSchedulePlansTask('WAITING'), false);
});

test('createScheduleLabel defaults to Not scheduled and follows the picked day', () => {
  assert.equal(createScheduleLabel(null, TODAY), 'Not scheduled');
  assert.equal(createScheduleLabel(TODAY, TODAY), 'Today');
  assert.equal(createScheduleLabel('2026-08-24', TODAY), 'Tomorrow');
});
