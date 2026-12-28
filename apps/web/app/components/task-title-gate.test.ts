import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { TaskRecord } from '../types';
import type { ClassifyStatus } from '../hooks/useTitleClassification';
import { isTitleValidated, persistTitleForSave } from './task-title-gate';

const category = {
  id: 'cat-work',
  title: 'Work',
  slug: 'work',
  list_id: 'list-1',
  inherited_list_id: 'list-1',
  is_untracked: false,
  color: '#2a5c8a',
};

function task(overrides: Partial<TaskRecord> = {}): TaskRecord {
  return {
    id: 'task-1',
    user_id: 'u-1',
    title: 'Plan | Work',
    display_title: 'Plan',
    description: '',
    duration_minutes: 15,
    priority: 'medium',
    difficulty: 'easy',
    sort_order: 0,
    status: 'PLANNED',
    created_at: '2026-08-20T00:00:00Z',
    updated_at: '2026-08-20T00:00:00Z',
    focused: false,
    category,
    ...overrides,
  };
}

const matched = (
  overrides: Partial<Extract<ClassifyStatus, { state: 'matched' }>> = {},
): ClassifyStatus => ({
  state: 'matched',
  category,
  prefix: '',
  suffix: ' | Work',
  persistTitle: 'Plan | Work',
  displayTitle: 'Plan',
  ...overrides,
});

const idle: ClassifyStatus = { state: 'idle' };

test('isTitleValidated: edited values fail, reverted values pass', () => {
  assert.equal(isTitleValidated('Foo', 'Foo'), true);
  assert.equal(isTitleValidated('Foo', 'Foox'), false);
  assert.equal(isTitleValidated('Foo', 'Foo'), true);
  assert.equal(isTitleValidated(null, 'Foo'), false);
  assert.equal(isTitleValidated(' Foo ', 'Foo'), true);
});

test('persistTitleForSave: untouched edit-open title keeps the stored title verbatim', () => {
  const current = task();
  assert.deepEqual(
    persistTitleForSave({
      isEditing: true,
      task: current,
      title: 'Plan',
      lockId: 'cat-work',
      classifyStatus: { state: 'loading' },
    }),
    { kind: 'verbatim', title: 'Plan | Work' },
  );
  assert.deepEqual(
    persistTitleForSave({
      isEditing: true,
      task: current,
      title: ' Plan ',
      lockId: 'cat-work',
      classifyStatus: idle,
    }),
    { kind: 'verbatim', title: 'Plan | Work' },
  );
});

test('persistTitleForSave: changed title or lock needs classify', () => {
  const current = task();
  assert.deepEqual(
    persistTitleForSave({
      isEditing: true,
      task: current,
      title: 'Plan 2',
      lockId: 'cat-work',
      classifyStatus: idle,
    }),
    { kind: 'classify' },
  );
  assert.deepEqual(
    persistTitleForSave({
      isEditing: true,
      task: current,
      title: 'Plan',
      lockId: 'cat-personal',
      classifyStatus: idle,
    }),
    { kind: 'classify' },
  );
});

test('persistTitleForSave: matched status persists its full persistTitle', () => {
  assert.deepEqual(
    persistTitleForSave({
      isEditing: false,
      title: 'Plan',
      lockId: 'cat-work',
      classifyStatus: matched(),
    }),
    { kind: 'matched', title: 'Plan | Work' },
  );
  assert.deepEqual(
    persistTitleForSave({
      isEditing: false,
      title: 'Plan | Work',
      lockId: null,
      classifyStatus: matched({
        category: { ...category, id: 'cat-work' },
        persistTitle: 'Plan | Work',
        displayTitle: 'Plan',
      }),
    }),
    { kind: 'matched', title: 'Plan | Work' },
  );
  assert.deepEqual(
    persistTitleForSave({
      isEditing: false,
      title: 'Something else',
      lockId: null,
      classifyStatus: matched(),
    }),
    { kind: 'classify' },
  );
});

test('persistTitleForSave: snap-window matched result keeps the typed spelling for the new lock', () => {
  assert.deepEqual(
    persistTitleForSave({
      isEditing: false,
      title: 'S',
      lockId: 'cat-spicy',
      classifyStatus: matched({
        category: { ...category, id: 'cat-spicy', title: 'SpicyHome' },
        prefix: '',
        suffix: ' | SpicyHome',
        persistTitle: 'S | SpicyHome',
        displayTitle: 'S',
      }),
    }),
    { kind: 'matched', title: 'S | SpicyHome' },
  );
});

test('persistTitleForSave: matched for category A while lockId is B needs classify', () => {
  assert.deepEqual(
    persistTitleForSave({
      isEditing: false,
      title: 'Plan',
      lockId: 'cat-personal',
      classifyStatus: matched({ category: { ...category, id: 'cat-work' } }),
    }),
    { kind: 'classify' },
  );
});

test('persistTitleForSave: lockId null + title===displayTitle accepts a matched status (even from a locked request)', () => {
  assert.deepEqual(
    persistTitleForSave({
      isEditing: false,
      title: 'Plan',
      lockId: null,
      classifyStatus: matched(),
    }),
    { kind: 'matched', title: 'Plan | Work' },
  );
});
