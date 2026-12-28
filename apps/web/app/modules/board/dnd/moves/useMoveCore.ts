import { useRef, useState } from 'react';
import type {
  useMoveAgendaItem,
  useRescheduleAgendaItem,
} from '@/app/queries/agenda';
import type { useMoveTask } from '@/app/queries/tasks';
import {
  readPlannedBoardCache,
  setPlannedBoardCache,
} from '@/app/queries/board';
import { queryKeys } from '@/app/queries/keys';
import { queryClient } from '@/lib/queryClient';
import type {
  AgendaItemRecord,
  PlannedBoardRow,
  TaskRecord,
} from '@/app/types';
import {
  replaceCachedTask,
  withTaskAgendaFromItem,
} from '../../../home/agenda-helpers';
import { plannedRowFromItem, upsertPlannedRow } from '../../planned-board';
import {
  capturePlannedRowPatches,
  captureTaskPatches,
  restorePlannedRowPatches,
} from '../optimistic-move';
import type { PlannedRowPatch, TaskPatch } from '../optimistic-move';

export type MoveTaskMutation = ReturnType<typeof useMoveTask>;
export type MoveAgendaItemMutation = ReturnType<typeof useMoveAgendaItem>;
export type RescheduleAgendaItemMutation = ReturnType<
  typeof useRescheduleAgendaItem
>;

/** Shared move state: error banner, moving-card bookkeeping, the synchronous
 *  Planned in-flight lock, and the Planned read-cache patch helpers. */
export function useMoveCore({
  setMovingIds,
  setTasks,
  plannedToday,
}: {
  setMovingIds: (
    updater: Set<string> | ((prev: Set<string>) => Set<string>),
  ) => void;
  setTasks: (
    updater: TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]),
  ) => void;
  plannedToday: string;
}) {
  const [actionError, setActionError] = useState<string | null>(null);
  const plannedMovingRef = useRef<Set<string>>(new Set());

  const addMoving = (taskId: string) => {
    setMovingIds((prev) => new Set(prev).add(taskId));
  };

  const removeMoving = (taskId: string) => {
    setMovingIds((prev) => {
      const next = new Set(prev);
      next.delete(taskId);
      return next;
    });
  };

  const beginPlannedMove = (taskId: string): boolean => {
    if (plannedMovingRef.current.has(taskId)) return false;
    plannedMovingRef.current.add(taskId);
    setMovingIds((prev) => {
      if (prev.has(taskId)) return prev;
      const next = new Set(prev);
      next.add(taskId);
      return next;
    });
    setActionError(null);
    return true;
  };

  const endPlannedMove = (taskId: string): void => {
    plannedMovingRef.current.delete(taskId);
    setMovingIds((prev) => {
      if (!prev.has(taskId)) return prev;
      const next = new Set(prev);
      next.delete(taskId);
      return next;
    });
  };

  const moveErrorMessage = (err: unknown): string =>
    err instanceof Error ? err.message : 'Move failed';

  const applyTaskUpdate = (
    updater: (prev: TaskRecord[]) => TaskRecord[],
  ): TaskPatch[] => {
    let patches: TaskPatch[] = [];
    setTasks((prev) => {
      const next = updater(prev);
      patches = captureTaskPatches(prev, next);
      return next;
    });
    return patches;
  };

  const patchPlannedRows = (
    updater: (rows: PlannedBoardRow[]) => PlannedBoardRow[],
  ): void => {
    setPlannedBoardCache((prev) =>
      prev ? { ...prev, rows: updater(prev.rows) } : prev,
    );
  };

  const applyOptimisticPlannedRows = (
    updater: (rows: PlannedBoardRow[]) => PlannedBoardRow[],
  ): PlannedRowPatch[] => {
    const before = readPlannedBoardCache()?.rows;
    if (!before) return [];
    const after = updater(before);
    const patches = capturePlannedRowPatches(before, after);
    if (patches.length > 0) patchPlannedRows(() => after);
    return patches;
  };

  const rollbackPlannedRows = (patches: PlannedRowPatch[]): void => {
    if (patches.length === 0) return;
    patchPlannedRows((rows) => restorePlannedRowPatches(rows, patches));
  };

  const mergePlannedItem = (
    item: AgendaItemRecord,
    undated?: boolean,
  ): void => {
    const row: PlannedBoardRow =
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
    patchPlannedRows((rows) => upsertPlannedRow(rows, row));
    const today = readPlannedBoardCache()?.today ?? plannedToday;
    setTasks((prev) =>
      withTaskAgendaFromItem(replaceCachedTask(prev, item.task), item, today),
    );
  };

  const cancelPlannedRead = (): Promise<void> =>
    queryClient.cancelQueries({ queryKey: queryKeys.agenda.boardPlanned() });

  const refreshPlannedBoard = (): void => {
    void queryClient.invalidateQueries({
      queryKey: queryKeys.agenda.boardPlanned(),
    });
  };

  return {
    actionError,
    setActionError,
    addMoving,
    removeMoving,
    beginPlannedMove,
    endPlannedMove,
    moveErrorMessage,
    applyTaskUpdate,
    patchPlannedRows,
    applyOptimisticPlannedRows,
    rollbackPlannedRows,
    mergePlannedItem,
    cancelPlannedRead,
    refreshPlannedBoard,
  };
}

export type MoveCore = ReturnType<typeof useMoveCore>;
