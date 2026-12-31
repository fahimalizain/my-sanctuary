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
  TasksResponse,
} from '@/app/types';
import {
  replaceCachedTask,
  withTaskAgendaFromItem,
} from '../../../home/agenda-helpers';
import { plannedRowFromItem, upsertPlannedRow } from '../../dated-column';
import {
  capturePlannedRowPatches,
  captureTaskPatches,
  restorePlannedRowPatchesWithMeta,
  restoreTaskPatchesWithMeta,
} from '../optimistic-move';
import type { PlannedRowPatch, TaskPatch } from '../optimistic-move';
import { InFlightCounter } from './inflight';

export type MoveTaskMutation = ReturnType<typeof useMoveTask>;
export type MoveAgendaItemMutation = ReturnType<typeof useMoveAgendaItem>;
export type RescheduleAgendaItemMutation = ReturnType<
  typeof useRescheduleAgendaItem
>;

/** Shared move state: error banner, moving-card bookkeeping, the synchronous
 *  dated-move in-flight lock, and the Board date read's patch helpers. */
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
  const inFlightRef = useRef(new InFlightCounter());
  const pendingReconcileRef = useRef({ tasks: false, planned: false });

  const flushReconcileIfIdle = () => {
    if (inFlightRef.current.total > 0) return;
    const pending = pendingReconcileRef.current;
    if (!pending.tasks && !pending.planned) return;
    pendingReconcileRef.current = { tasks: false, planned: false };
    if (pending.tasks) {
      void queryClient.invalidateQueries({ queryKey: queryKeys.tasks.all });
    }
    if (pending.planned) {
      void queryClient.invalidateQueries({
        queryKey: queryKeys.agenda.boardPlanned(),
      });
    }
  };

  const reconcileAfterSkipped = ({
    tasks = false,
    planned = false,
  }: {
    tasks?: boolean;
    planned?: boolean;
  }) => {
    if (tasks) pendingReconcileRef.current.tasks = true;
    if (planned) pendingReconcileRef.current.planned = true;
    flushReconcileIfIdle();
  };

  const addMoving = (taskId: string) => {
    inFlightRef.current.add(taskId);
    setMovingIds((prev) => new Set(prev).add(taskId));
  };

  const removeMoving = (taskId: string) => {
    const remaining = inFlightRef.current.remove(taskId);
    if (remaining === 0) {
      setMovingIds((prev) => {
        if (!prev.has(taskId)) return prev;
        const next = new Set(prev);
        next.delete(taskId);
        return next;
      });
    }
    flushReconcileIfIdle();
  };

  const beginPlannedMove = (taskId: string): boolean => {
    if (plannedMovingRef.current.has(taskId)) return false;
    plannedMovingRef.current.add(taskId);
    inFlightRef.current.add(taskId);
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
    const remaining = inFlightRef.current.remove(taskId);
    if (remaining === 0) {
      setMovingIds((prev) => {
        if (!prev.has(taskId)) return prev;
        const next = new Set(prev);
        next.delete(taskId);
        return next;
      });
    }
    flushReconcileIfIdle();
  };

  const moveErrorMessage = (err: unknown): string =>
    err instanceof Error ? err.message : 'Move failed';

  const readTasksCache = (): TaskRecord[] =>
    queryClient.getQueryData<TasksResponse>(queryKeys.tasks.all)?.tasks ?? [];

  const applyTaskUpdate = (
    updater: (prev: TaskRecord[]) => TaskRecord[],
  ): TaskPatch[] => {
    const before = readTasksCache();
    const after = updater(before);
    const patches = captureTaskPatches(before, after);
    setTasks(after);
    return patches;
  };

  const rollbackTasks = (patches: TaskPatch[]): boolean => {
    if (patches.length === 0) return false;
    const current = readTasksCache();
    const result = restoreTaskPatchesWithMeta(current, patches);
    if (result.items !== current) setTasks(result.items);
    return result.skipped;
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
    if (after !== before) patchPlannedRows(() => after);
    return patches;
  };

  const rollbackPlannedRows = (patches: PlannedRowPatch[]): boolean => {
    if (patches.length === 0) return false;
    const current = readPlannedBoardCache()?.rows;
    if (!current) return false;
    const result = restorePlannedRowPatchesWithMeta(current, patches);
    if (result.items !== current) patchPlannedRows(() => result.items);
    return result.skipped;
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

  // Synchronous on purpose: the revert happens inside `cancelQueries`, and the
  // optimistic paint must share the drop event's React batch or the drop
  // animation targets the card's old slot.
  const cancelPlannedRead = (): void => {
    const queryKey = queryKeys.agenda.boardPlanned();
    if (queryClient.getQueryState(queryKey)?.fetchStatus === 'fetching') {
      pendingReconcileRef.current.planned = true;
    }
    void queryClient.cancelQueries({ queryKey });
  };

  /** Awaits one move's write. A read started by its settling must not repaint
   *  over the other moves still in flight, so it is deferred until idle. */
  const settleWrite = async <T>(request: Promise<T>): Promise<T> => {
    try {
      return await request;
    } finally {
      if (inFlightRef.current.total > 1) {
        cancelPlannedRead();
        pendingReconcileRef.current.planned = true;
      }
    }
  };

  return {
    actionError,
    setActionError,
    addMoving,
    removeMoving,
    reconcileAfterSkipped,
    beginPlannedMove,
    endPlannedMove,
    moveErrorMessage,
    applyTaskUpdate,
    rollbackTasks,
    readTasksCache,
    patchPlannedRows,
    applyOptimisticPlannedRows,
    rollbackPlannedRows,
    mergePlannedItem,
    cancelPlannedRead,
    settleWrite,
  };
}

export type MoveCore = ReturnType<typeof useMoveCore>;
