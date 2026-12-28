import { moveDayToToday } from '../../../../../lib/api';
import { queryClient } from '../../../../../lib/queryClient';
import { queryKeys } from '../../../../queries/keys';
import { setTasksCache } from '../../../../queries/tasks';
import type {
  AgendaItemRecord,
  RescheduleAgendaItemInput,
} from '../../../../types';
import {
  appendRankOnStream,
  applyAgendaMove,
  moveStreamItem,
  replaceCachedTask,
  streamItemsOf,
  updateStreamItem,
  withTaskAgendaFromItem,
} from '../../agenda-helpers';
import { canMoveToToday } from '../../agenda-row-contract';
import type { MoveWriteResult } from '../move-result';
import {
  dayItemsOf,
  errorMessage,
  type AgendaWriteCore,
  type UseAgendaMovesArgs,
} from './useOptimisticAgendaWrite';

export function useDatedMoves(
  {
    readStream,
    serverToday,
    beginRowAction,
    endRowAction,
    setActionError,
    setActionNotice,
  }: UseAgendaMovesArgs,
  {
    moveAgendaItemMutation,
    rescheduleAgendaItemMutation,
    mergeRow,
    optimisticUpdate,
    rollback,
    showMoveNotice,
  }: AgendaWriteCore,
) {
  const handleSameDayMove = async (
    item: AgendaItemRecord,
    target: number,
  ): Promise<MoveWriteResult> => {
    const day = item.local_date;
    const snapshot = readStream();
    const dayItems = dayItemsOf(streamItemsOf(snapshot), day);
    const moved = applyAgendaMove(dayItems, item.id, target);
    if (moved === dayItems) return null;
    if (!beginRowAction(item.id, 'grip')) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const change = optimisticUpdate((current) => {
        const currentDayItems = dayItemsOf(streamItemsOf(current), day);
        const currentMoved = applyAgendaMove(currentDayItems, item.id, target);
        if (currentMoved === currentDayItems) return current;
        let next = current;
        for (const entry of currentMoved) {
          next = updateStreamItem(next, entry.id, () => entry) ?? next;
        }
        return next;
      });
      if (!change) return null;
      setActionError(null);
      try {
        const data = await moveAgendaItemMutation.mutateAsync({
          id: item.id,
          input: { sort_order: target },
        });
        mergeRow(data.item.id, () => data.item);
        void queryClient.invalidateQueries({
          queryKey: queryKeys.agenda.boardPlanned(),
        });
        return { item: data.item };
      } catch (err) {
        rollback(change);
        const message = errorMessage(err, 'Move failed');
        setActionError(message);
        return { error: message };
      }
    } finally {
      endRowAction(item.id);
    }
  };

  const handleCrossDayMove = async (
    item: AgendaItemRecord,
    targetDate: string,
    slot: 'calendar' | 'grip',
    sortOrder?: number,
  ): Promise<MoveWriteResult> => {
    if (!targetDate || targetDate === item.local_date) return null;
    if (!serverToday) return { error: 'Agenda not loaded yet' };
    if (targetDate < serverToday) {
      return { error: 'Cannot move to a past date' };
    }
    if (item.occurrence?.status === 'in_progress') {
      return { error: 'Pause the occurrence to reschedule' };
    }
    if (item.task?.status === 'IN_PROGRESS') {
      return { error: 'Pause the task to reschedule' };
    }
    if (!beginRowAction(item.id, slot)) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const input: RescheduleAgendaItemInput =
        sortOrder === undefined
          ? { date: targetDate }
          : { date: targetDate, sort_order: sortOrder };
      const change = optimisticUpdate((current) =>
        moveStreamItem(
          current,
          item.id,
          targetDate,
          sortOrder ?? appendRankOnStream(current, targetDate),
          true,
        ),
      );
      if (!change) {
        return { error: 'That item is no longer on the agenda' };
      }
      setActionError(null);
      try {
        const data = await rescheduleAgendaItemMutation.mutateAsync({
          id: item.id,
          input,
        });
        mergeRow(data.item.id, () => data.item);
        setTasksCache((prev) =>
          withTaskAgendaFromItem(
            replaceCachedTask(prev, data.item.task),
            data.item,
            serverToday,
          ),
        );
        showMoveNotice(data.item);
        return { item: data.item };
      } catch (err) {
        rollback(change);
        setActionNotice(null);
        const message = errorMessage(err, 'Move failed');
        setActionError(message);
        return { error: message };
      }
    } finally {
      endRowAction(item.id);
    }
  };

  const handleMoveDayToToday = async (day: string) => {
    const snapshot = readStream();
    const movable = dayItemsOf(streamItemsOf(snapshot), day).filter(
      canMoveToToday,
    );
    if (movable.length === 0) return;
    const change = optimisticUpdate((current) => {
      let next = current;
      let rank = appendRankOnStream(current, serverToday);
      for (const entry of movable) {
        next = moveStreamItem(next, entry.id, serverToday, rank) ?? next;
        rank += 1;
      }
      return next;
    });
    setActionError(null);
    try {
      await moveDayToToday(day);
    } catch (err) {
      if (change) rollback(change);
      setActionError(errorMessage(err, 'Could not move the day'));
    } finally {
      void queryClient.invalidateQueries({ queryKey: queryKeys.agenda.all });
    }
  };

  return {
    handleSameDayMove,
    handleCrossDayMove,
    handleMoveDayToToday,
  };
}
