import { setPlannedBoardCache } from '@/app/queries/board';
import { queryKeys } from '@/app/queries/keys';
import { getPlannedBoard } from '@/lib/api';
import { queryClient } from '@/lib/queryClient';
import type {
  AgendaItemRecord,
  MoveTaskResponse,
  RescheduleAgendaItemInput,
  TaskRecord,
} from '@/app/types';
import {
  agendaDateLabel,
  replaceCachedTask,
} from '../../../home/agenda-helpers';
import { applyOptimisticMove } from '../../board-model';
import {
  applyPlannedAgendaMove,
  applyPlannedBoardReorder,
  markPlannedRowUndated,
  movePlannedRowToDate,
} from '../../planned-board';
import type { PlannedBoardGroup } from '../../planned-board';
import type { PlannedRowPatch, TaskPatch } from '../optimistic-move';
import type {
  MoveAgendaItemMutation,
  MoveCore,
  MoveTaskMutation,
  RescheduleAgendaItemMutation,
} from './useMoveCore';

type PlannedWriteResult = { item: AgendaItemRecord } | { error: string };

/** Planned column negotiated and two-write flows with row-level rollback
 *  (the mover and sibling agenda/board rank fields this write painted). */
export function usePlannedMoves({
  setTasks,
  plannedToday,
  moveTaskMutation,
  moveAgendaItemMutation,
  rescheduleAgendaItemMutation,
  core,
}: {
  setTasks: (
    updater: TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]),
  ) => void;
  plannedToday: string;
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

  const reorderDated = async (
    taskId: string,
    group: PlannedBoardGroup,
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

  const moveToDate = async (
    taskId: string,
    date: string,
    itemId: string,
    targetRank?: number,
  ): Promise<PlannedWriteResult> => {
    if (!core.beginPlannedMove(taskId)) {
      return { error: 'Another move is already in progress' };
    }
    await cancelPlannedRead();
    const patches = applyOptimisticPlannedRows((rows) =>
      movePlannedRowToDate(rows, itemId, date, targetRank),
    );
    const input: RescheduleAgendaItemInput =
      targetRank === undefined ? { date } : { date, sort_order: targetRank };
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
    const rowPatches = applyOptimisticPlannedRows((rows) =>
      applyPlannedBoardReorder(rows, taskId, targetRank),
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
    group: PlannedBoardGroup,
    targetRank?: number,
  ): Promise<void> => {
    if (!core.beginPlannedMove(taskId)) return;
    await cancelPlannedRead();
    const date = group.date!;
    const label = agendaDateLabel(date, plannedToday);
    let first: MoveTaskResponse;
    try {
      first = await moveTaskMutation.mutateAsync({
        id: taskId,
        input: { status: 'PLANNED' },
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
        `Moved to Planned, but could not move it to ${label}: ${core.moveErrorMessage(err)}`,
      );
      core.endPlannedMove(taskId);
      return;
    }
    setPlannedBoardCache(board);
    setTasks((prev) => replaceCachedTask(prev, first.task));
    const row = board.rows.find((entry) => entry.task_id === taskId);
    if (!row?.item_id) {
      core.setActionError('Planned, but its agenda row is not ready yet.');
      core.endPlannedMove(taskId);
      return;
    }
    const itemId = row.item_id;
    if (row.local_date === date) {
      if (targetRank !== undefined) {
        const patches = applyOptimisticPlannedRows((rows) =>
          applyPlannedAgendaMove(rows, date, itemId, targetRank),
        );
        try {
          const data = await moveAgendaItemMutation.mutateAsync({
            id: itemId,
            input: { sort_order: targetRank },
          });
          mergePlannedItem(data.item);
        } catch (err) {
          rollback(patches);
          core.setActionError(core.moveErrorMessage(err));
        }
      }
      core.endPlannedMove(taskId);
      return;
    }
    const input: RescheduleAgendaItemInput =
      targetRank === undefined ? { date } : { date, sort_order: targetRank };
    try {
      const data = await rescheduleAgendaItemMutation.mutateAsync({
        id: itemId,
        input,
      });
      mergePlannedItem(data.item);
    } catch (err) {
      core.setActionError(
        `Moved to Planned, but could not move it to ${label}: ${core.moveErrorMessage(err)}`,
      );
      refreshPlannedBoard();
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
    unschedule,
    reorderUndated,
    joinDated,
    joinUndated,
  };
}
