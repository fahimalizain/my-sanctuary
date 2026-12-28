import type { PlannedBoardRow, TaskRecord } from '@/app/types';

export interface OptimisticPatch<T extends object> {
  id: string;
  before: T;
  painted: T;
  fields: Array<keyof T>;
}

function captureOptimisticPatches<T extends object>(
  idOf: (record: T) => string,
  before: readonly T[],
  after: readonly T[],
): OptimisticPatch<T>[] {
  const beforeById = new Map<string, T>();
  for (const record of before) beforeById.set(idOf(record), record);

  const patches: OptimisticPatch<T>[] = [];
  for (const painted of after) {
    const id = idOf(painted);
    const previous = beforeById.get(id);
    if (!previous) continue;
    const fields: Array<keyof T> = [];
    for (const field of Object.keys(painted) as Array<keyof T>) {
      if (!Object.is(previous[field], painted[field])) fields.push(field);
    }
    if (fields.length > 0) {
      patches.push({ id, before: previous, painted, fields });
    }
  }
  return patches;
}

export interface RestorePatchResult<T> {
  items: T[];
  /** True when a field was left alone because another write repainted it. */
  skipped: boolean;
}

function restoreOptimisticPatches<T extends object>(
  current: T[],
  idOf: (record: T) => string,
  patches: readonly OptimisticPatch<T>[],
): RestorePatchResult<T> {
  if (patches.length === 0) return { items: current, skipped: false };
  const patchesById = new Map(patches.map((patch) => [patch.id, patch]));
  let changed = false;
  let skipped = false;

  const next = current.map((record) => {
    const patch = patchesById.get(idOf(record));
    if (!patch) return record;
    const reverts: Array<keyof T> = [];
    for (const field of patch.fields) {
      if (Object.is(record[field], patch.painted[field])) {
        reverts.push(field);
      } else {
        skipped = true;
      }
    }
    if (reverts.length === 0) return record;
    changed = true;
    const restored = { ...record } as T;
    for (const field of reverts) {
      (restored as Record<PropertyKey, unknown>)[field as PropertyKey] =
        patch.before[field];
    }
    return restored;
  });
  return { items: changed ? next : current, skipped };
}

export type TaskPatch = OptimisticPatch<TaskRecord>;
export type PlannedRowPatch = OptimisticPatch<PlannedBoardRow>;

export function snapshotTask(
  tasks: readonly TaskRecord[],
  taskId: string,
): TaskRecord | null {
  return tasks.find((task) => task.id === taskId) ?? null;
}

export function captureTaskPatches(
  before: readonly TaskRecord[],
  after: readonly TaskRecord[],
): TaskPatch[] {
  return captureOptimisticPatches((task) => task.id, before, after);
}

export function restoreTaskPatchesWithMeta(
  current: TaskRecord[],
  patches: readonly TaskPatch[],
): RestorePatchResult<TaskRecord> {
  return restoreOptimisticPatches(current, (task) => task.id, patches);
}

export function restoreTaskPatches(
  current: TaskRecord[],
  patches: readonly TaskPatch[],
): TaskRecord[] {
  return restoreTaskPatchesWithMeta(current, patches).items;
}

export function capturePlannedRowPatches(
  before: readonly PlannedBoardRow[],
  after: readonly PlannedBoardRow[],
): PlannedRowPatch[] {
  return captureOptimisticPatches((row) => row.task_id, before, after);
}

export function restorePlannedRowPatchesWithMeta(
  current: PlannedBoardRow[],
  patches: readonly PlannedRowPatch[],
): RestorePatchResult<PlannedBoardRow> {
  return restoreOptimisticPatches(current, (row) => row.task_id, patches);
}

export function restorePlannedRowPatches(
  current: PlannedBoardRow[],
  patches: readonly PlannedRowPatch[],
): PlannedBoardRow[] {
  return restorePlannedRowPatchesWithMeta(current, patches).items;
}
