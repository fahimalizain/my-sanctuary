import {
  readPlannedBoardCache,
  setPlannedBoardCache,
} from '@/app/queries/board';
import { queryKeys } from '@/app/queries/keys';
import { getPlannedBoard } from '@/lib/api';
import { queryClient } from '@/lib/queryClient';
import type {
  AgendaItemRecord,
  MoveTaskResponse,
  RescheduleAgendaItemInput,
  TaskRecord,
} from '@/app/types';
import { replaceCachedTask } from '../../../home/agenda-helpers';
import { applyOptimisticMove, defaultMoveRank } from '../../board-model';
import {
  applyPlannedAgendaMove,
  applyPlannedBoardReorder,
  applyDatedJoinTask,
  joinPlannedRowOnDate,
  markPlannedRowUndated,
  movePlannedRowToDate,
  dayRankForDrop,
  datedJoinMoveInput,
  removePlannedTask,
  settlePlannedJoinRow,
} from '../../dated-column';
import type { DateGroup, DatedStatus } from '../../dated-column';
import type { PlannedRowPatch, TaskPatch } from '../optimistic-move';
import type {
  MoveAgendaItemMutation,
  MoveCore,
  MoveTaskMutation,
  RescheduleAgendaItemMutation,
} from './useMoveCore';

type PlannedWriteResult = { item: AgendaItemRecord } | { error: string };

/** Dated-column moves and joins with row-level rollback (the mover and
 *  sibling agenda/board rank fields this write painted). */
export function useDatedMoves({
  setTasks,
  moveTaskMutation,
  moveAgendaItemMutation,
  rescheduleAgendaItemMutation,
  core,
}: {
  setTasks: (
    updater: TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]),
  ) => void;
  moveTaskMutation: MoveTaskMutation;
  moveAgendaItemMutation: MoveAgendaItemMutation;
  rescheduleAgendaItemMutation: RescheduleAgendaItemMutation;
  core: MoveCore;
}) {
  const {
    applyOptimisticPlannedRows,
    rollbackPlannedRows,
    rollbackTasks,
    mergePlannedItem,
    cancelPlannedRead,
    refreshPlannedBoard,
  } = core;

  const rollback = (
    rowPatches: PlannedRowPatch[] = [],
    taskPatches: TaskPatch[] = [],
  ): void => {
    const planSkipped = rollbackPlannedRows(rowPatches);
    const taskSkipped = rollbackTasks(taskPatches);
    if (planSkipped || taskSkipped) {
      core.reconcileAfterSkipped({
        planned: planSkipped,
        tasks: taskSkipped,
      });
    }
  };

  const idsOfStatus = (status: DatedStatus): ReadonlySet<string> =>
    new Set(
      core
        .readTasksCache()
        .filter((task) => task.status === status)
        .map((task) => task.id),
    );

  const reorderDated = async (
    taskId: string,
    group: DateGroup,
    itemId: string,
    targetRank: number,
  ): Promise<void> => {
    if (!core.beginPlannedMove(taskId)) return;
    await cancelPlannedRead();
    const date = group.date!;
    const patches = applyOptimisticPlannedRows((rows) =>
      applyPlannedAgendaMove(rows, date, itemId, targetRank),
    );
    try {
      const data = await moveAgendaItemMutation.mutateAsync({
        id: itemId,
        input: { sort_order: targetRank },
      });
      mergePlannedItem(data.item);
      void queryClient.invalidateQueries({
        queryKey: queryKeys.agenda.current(),
      });
    } catch (err) {
      rollback(patches);
      core.setActionError(core.moveErrorMessage(err));
    } finally {
      core.endPlannedMove(taskId);
    }
  };

  const writeToDate = async (
    taskId: string,
    date: string,
    itemId: string,
    targetRank: number | undefined,
    /** Set for a drag drop: the column whose cards the day rank counts. */
    dropStatus?: DatedStatus,
  ): Promise<PlannedWriteResult> => {
    if (!core.beginPlannedMove(taskId)) {
      return { error: 'Another move is already in progress' };
    }
    await cancelPlannedRead();
    const rank = dropStatus
      ? dayRankForDrop(
          readPlannedBoardCache()?.rows ?? [],
          date,
          targetRank,
          idsOfStatus(dropStatus),
        )
      : targetRank;
    const patches = applyOptimisticPlannedRows((rows) =>
      movePlannedRowToDate(rows, itemId, date, rank),
    );
    const input: RescheduleAgendaItemInput =
      rank === undefined ? { date } : { date, sort_order: rank };
    try {
      const data = await rescheduleAgendaItemMutation.mutateAsync({
        id: itemId,
        input,
      });
      mergePlannedItem(data.item);
      return { item: data.item };
    } catch (err) {
      rollback(patches);
      const message = core.moveErrorMessage(err);
      core.setActionError(message);
      return { error: message };
    } finally {
      core.endPlannedMove(taskId);
    }
  };

  const moveToDate = (
    taskId: string,
    date: string,
    itemId: string,
    targetRank?: number,
  ): Promise<PlannedWriteResult> =>
    writeToDate(taskId, date, itemId, targetRank);

  const moveToDateForDrop = (
    status: DatedStatus,
    taskId: string,
    date: string,
    itemId: string,
    targetRank?: number,
  ): Promise<PlannedWriteResult> =>
    writeToDate(taskId, date, itemId, targetRank, status);

  const unschedule = async (
    taskId: string,
    itemId: string,
  ): Promise<PlannedWriteResult> => {
    if (!core.beginPlannedMove(taskId)) {
      return { error: 'Another move is already in progress' };
    }
    await cancelPlannedRead();
    const patches = applyOptimisticPlannedRows((rows) =>
      markPlannedRowUndated(rows, itemId),
    );
    try {
      const data = await rescheduleAgendaItemMutation.mutateAsync({
        id: itemId,
        input: { unschedule: true },
      });
      mergePlannedItem(data.item, true);
      return { item: data.item };
    } catch (err) {
      rollback(patches);
      const message = core.moveErrorMessage(err);
      core.setActionError(message);
      return { error: message };
    } finally {
      core.endPlannedMove(taskId);
    }
  };

  const reorderUndated = async (
    taskId: string,
    targetRank: number,
  ): Promise<void> => {
    if (!core.beginPlannedMove(taskId)) return;
    await cancelPlannedRead();
    const peers = idsOfStatus('PLANNED');
    const rowPatches = applyOptimisticPlannedRows((rows) =>
      applyPlannedBoardReorder(rows, taskId, targetRank, peers),
    );
    const taskPatches = core.applyTaskUpdate((prev) =>
      applyOptimisticMove(prev, taskId, 'PLANNED', targetRank),
    );
    try {
      const data = await moveTaskMutation.mutateAsync({
        id: taskId,
        input: { status: 'PLANNED', sort_order: targetRank },
      });
      setTasks((prev) => replaceCachedTask(prev, data.task));
      core.patchPlannedRows((rows) =>
        rows.map((row) =>
          row.task_id === taskId
            ? { ...row, board_sort_order: data.task.sort_order }
            : row,
        ),
      );
    } catch (err) {
      rollback(rowPatches, taskPatches);
      core.setActionError(core.moveErrorMessage(err));
    } finally {
      core.endPlannedMove(taskId);
    }
  };

  const joinDated = async (
    taskId: string,
    group: DateGroup,
    targetRank?: number,
  ): Promise<void> => {
    if (!core.beginPlannedMove(taskId)) return;
    await cancelPlannedRead();
    const date = group.date!;
    const { status } = group;

    const tasks = core.readTasksCache();
    const active = tasks.find((task) => task.id === taskId);
    const itemId = active?.agenda?.item_id;
    const beforeRows = readPlannedBoardCache()?.rows;
    const rank = dayRankForDrop(
      beforeRows ?? [],
      date,
      targetRank,
      idsOfStatus(status),
    );
    const input = datedJoinMoveInput(status, date, rank);

    let addedRow = false;
    let rowPatches: PlannedRowPatch[] = [];
    let taskPatches: TaskPatch[] = [];
    if (active && beforeRows) {
      const boardRank = defaultMoveRank(active.status, status, tasks, taskId);
      addedRow = !beforeRows.some((row) => row.task_id === taskId);
      taskPatches = core.applyTaskUpdate((prev) =>
        applyDatedJoinTask(status, prev, taskId, date, boardRank),
      );
      rowPatches = applyOptimisticPlannedRows((rows) =>
        joinPlannedRowOnDate(
          rows,
          taskId,
          itemId ?? null,
          date,
          boardRank,
          rank,
        ),
      );
    }

    try {
      const data = await moveTaskMutation.mutateAsync({
        id: taskId,
        input,
      });
      const agenda = data.task.agenda;
      core.patchPlannedRows((rows) =>
        settlePlannedJoinRow(
          rows,
          taskId,
          agenda?.item_id ?? itemId ?? null,
          agenda?.local_date ?? date,
          data.task.sort_order,
        ),
      );
      setTasks((prev) => replaceCachedTask(prev, data.task));
      core.reconcileAfterSkipped({ planned: true });
    } catch (err) {
      rollback(rowPatches, taskPatches);
      if (addedRow) {
        core.patchPlannedRows((rows) => removePlannedTask(rows, taskId));
      }
      core.setActionError(core.moveErrorMessage(err));
      core.reconcileAfterSkipped({ tasks: true, planned: true });
    } finally {
      core.endPlannedMove(taskId);
    }
  };

  const joinUndated = async (
    taskId: string,
    targetRank: number,
  ): Promise<void> => {
    if (!core.beginPlannedMove(taskId)) return;
    await cancelPlannedRead();
    let first: MoveTaskResponse;
    try {
      first = await moveTaskMutation.mutateAsync({
        id: taskId,
        input: { status: 'PLANNED', sort_order: targetRank },
      });
    } catch (err) {
      core.setActionError(core.moveErrorMessage(err));
      core.endPlannedMove(taskId);
      return;
    }

    let board;
    try {
      board = await getPlannedBoard();
    } catch (err) {
      void queryClient.invalidateQueries({ queryKey: queryKeys.tasks.all });
      refreshPlannedBoard();
      core.setActionError(
        `Moved to Planned, but could not move it to Undated: ${core.moveErrorMessage(err)}`,
      );
      core.endPlannedMove(taskId);
      return;
    }
    setPlannedBoardCache(board);
    setTasks((prev) => replaceCachedTask(prev, first.task));
    const row = board.rows.find((entry) => entry.task_id === taskId);
    if (!row || row.undated || !row.item_id) {
      core.endPlannedMove(taskId);
      return;
    }
    try {
      const data = await rescheduleAgendaItemMutation.mutateAsync({
        id: row.item_id,
        input: { unschedule: true },
      });
      mergePlannedItem(data.item, true);
    } catch (err) {
      core.setActionError(
        `Moved to Planned, but could not move it to Undated: ${core.moveErrorMessage(err)}`,
      );
      refreshPlannedBoard();
    } finally {
      core.endPlannedMove(taskId);
    }
  };

  return {
    reorderDated,
    moveToDate,
    moveToDateForDrop,
    unschedule,
    reorderUndated,
    joinDated,
    joinUndated,
  };
}
