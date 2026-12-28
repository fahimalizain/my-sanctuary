import type { AgendaPages } from '../../../../queries/agenda';
import type {
  AgendaItemRecord,
  MoveTaskInput,
  RescheduleAgendaItemInput,
} from '../../../../types';
import {
  addMonthsClamp,
  agendaDateLabel,
  agendaShortDateLabel,
  appendRankOnStream,
  applyAgendaMove,
  moveItemToBacklog,
  moveStreamItem,
  planWaitingToDateSecondWrite,
  placeUndatedTaskOnToday,
  streamItemsOf,
  unscheduleItem,
  updateStreamItem,
} from '../../agenda-helpers';
import type { MoveWriteResult } from '../move-result';
import {
  dayItemsOf,
  errorMessage,
  updatedRow,
  type AgendaWriteCore,
  type UseAgendaMovesArgs,
} from './useOptimisticAgendaWrite';

export function useWaitingMoves(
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
    moveTaskMutation,
    optimisticUpdate,
    showMoveNotice,
    runTwoWriteMove,
  }: AgendaWriteCore,
) {
  const handleHandOffToWaiting = async (
    item: AgendaItemRecord,
    targetDate: string,
  ): Promise<MoveWriteResult> => {
    const task = item.task;
    if (!task || !serverToday || !targetDate) return null;
    if (targetDate < serverToday) {
      return { error: 'Cannot move to a past date' };
    }
    if (task.status === 'WAITING') return null;
    if (task.status === 'COMPLETED' || task.status === 'DISCARDED') {
      return { error: 'This item cannot be moved to Waiting' };
    }
    if (!beginRowAction(item.id, 'grip')) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const snapshot = readStream();
      const sourceRow = streamItemsOf(snapshot).find(
        (entry) => entry.id === item.id,
      );
      const horizon = addMonthsClamp(serverToday, 120);
      const placedDate =
        sourceRow && sourceRow.local_date < horizon
          ? sourceRow.local_date
          : serverToday;
      const change = optimisticUpdate((current) => {
        const handed = placeUndatedTaskOnToday(
          current,
          item.id,
          serverToday,
          (entry) =>
            entry.task
              ? { ...entry, task: { ...entry.task, status: 'WAITING' } }
              : entry,
        );
        const row = streamItemsOf(handed).find((entry) => entry.id === item.id);
        if (!row || row.local_date === targetDate) return handed;
        return moveStreamItem(
          handed,
          item.id,
          targetDate,
          appendRankOnStream(handed, targetDate),
        );
      });
      if (!change) {
        return { error: 'That item is no longer on the agenda' };
      }
      setActionError(null);
      const outcome = await runTwoWriteMove({
        itemId: item.id,
        change,
        first: () =>
          moveTaskMutation.mutateAsync({
            id: task.id,
            input: { status: 'WAITING' } satisfies MoveTaskInput,
          }),
        second:
          targetDate === placedDate
            ? undefined
            : () =>
                rescheduleAgendaItemMutation.mutateAsync({
                  id: item.id,
                  input: { date: targetDate },
                }),
        restoreMode: 'on-today',
        firstFailureFallback: 'Hand-off failed',
        secondFailureMessage: (err) =>
          `Handed off, but could not move it to ${agendaShortDateLabel(
            targetDate,
            serverToday,
          )}: ${errorMessage(err, 'Move failed')}`,
        onSecondSuccess: (data) => {
          setActionNotice({
            message: `Handed off · ${agendaDateLabel(targetDate, serverToday)}`,
            itemId: data.item.id,
            date: targetDate,
          });
        },
      });
      if (!outcome.ok) return { error: outcome.error };
      if (targetDate === placedDate) {
        setActionNotice({
          message:
            targetDate === serverToday
              ? 'Handed off · Waiting'
              : `Handed off · ${agendaDateLabel(targetDate, serverToday)}`,
          itemId: item.id,
          date: targetDate,
        });
      }
      return updatedRow(readStream(), item.id);
    } finally {
      endRowAction(item.id);
    }
  };

  const handleWaitingToWarehouse = async (
    item: AgendaItemRecord,
    status: 'OPEN' | 'PLANNED',
  ): Promise<MoveWriteResult> => {
    const task = item.task;
    if (!task || task.status !== 'WAITING' || !serverToday) return null;
    if (!beginRowAction(item.id, 'grip')) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const sentinel = addMonthsClamp(serverToday, 600);
      const change = optimisticUpdate((current) => {
        if (status === 'OPEN') {
          return moveItemToBacklog(current, item.id, sentinel);
        }
        const appendRank = streamItemsOf(current)
          .filter((entry) => entry.id !== item.id)
          .flatMap((entry) =>
            entry.task?.status === 'PLANNED' ? [entry.task.sort_order] : [],
          )
          .reduce((rank, value) => Math.max(rank, value + 1), 0);
        const planned = updateStreamItem(current, item.id, (entry) =>
          entry.task
            ? {
                ...entry,
                task: {
                  ...entry.task,
                  status: 'PLANNED',
                  sort_order: appendRank,
                },
              }
            : entry,
        );
        return unscheduleItem(planned, item.id, sentinel, serverToday);
      });
      if (!change) {
        return { error: 'That item is no longer on the agenda' };
      }
      setActionError(null);
      const outcome = await runTwoWriteMove({
        itemId: item.id,
        change,
        first: () =>
          moveTaskMutation.mutateAsync({
            id: task.id,
            input: { status } satisfies MoveTaskInput,
          }),
        second: () =>
          rescheduleAgendaItemMutation.mutateAsync({
            id: item.id,
            input:
              status === 'OPEN'
                ? ({ backlog: true } satisfies RescheduleAgendaItemInput)
                : ({ unschedule: true } satisfies RescheduleAgendaItemInput),
          }),
        restoreMode: 'as-is',
        firstFailureFallback: 'Move failed',
        secondFailureMessage: (err) =>
          `Changed status, but could not shelve the row: ${errorMessage(
            err,
            'Move failed',
          )}`,
        onSecondSuccess: (data) => {
          setActionNotice({
            message:
              status === 'PLANNED' ? 'Moved to Planned' : 'Moved to Backlog',
            itemId: data.item.id,
            section: status === 'PLANNED' ? 'planned' : 'backlog',
          });
        },
      });
      if (!outcome.ok) return { error: outcome.error };
      return updatedRow(readStream(), item.id);
    } finally {
      endRowAction(item.id);
    }
  };

  const handleWaitingToDate = async (
    item: AgendaItemRecord,
    targetDate: string,
    sortOrder?: number,
  ): Promise<MoveWriteResult> => {
    const task = item.task;
    if (!task || task.status !== 'WAITING' || !serverToday) return null;
    if (!targetDate || targetDate < serverToday) {
      return { error: 'Cannot move to a past date' };
    }
    if (!beginRowAction(item.id, 'grip')) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const snapshot = readStream();
      const sourceRow = streamItemsOf(snapshot).find(
        (entry) => entry.id === item.id,
      );
      const placedDate = sourceRow?.local_date ?? item.local_date;
      const secondWrite = planWaitingToDateSecondWrite(
        placedDate,
        targetDate,
        sortOrder,
      );
      const change = optimisticUpdate((current) => {
        const planned = updateStreamItem(current, item.id, (entry) =>
          entry.task
            ? { ...entry, task: { ...entry.task, status: 'PLANNED' } }
            : entry,
        );
        if (!planned || secondWrite.kind === 'none') return planned;
        if (secondWrite.kind === 'reschedule') {
          return moveStreamItem(
            planned,
            item.id,
            targetDate,
            secondWrite.input.sort_order ??
              appendRankOnStream(planned, targetDate),
          );
        }
        const dayItems = dayItemsOf(streamItemsOf(planned), targetDate);
        const moved = applyAgendaMove(dayItems, item.id, secondWrite.sortOrder);
        if (moved === dayItems) return planned;
        return moved.reduce<AgendaPages | undefined>(
          (acc, entry) => updateStreamItem(acc, entry.id, () => entry),
          planned,
        );
      });
      if (!change) {
        return { error: 'That item is no longer on the agenda' };
      }
      setActionError(null);
      const second =
        secondWrite.kind === 'none'
          ? undefined
          : secondWrite.kind === 'reorder'
            ? () =>
                moveAgendaItemMutation.mutateAsync({
                  id: item.id,
                  input: { sort_order: secondWrite.sortOrder },
                })
            : () =>
                rescheduleAgendaItemMutation.mutateAsync({
                  id: item.id,
                  input: secondWrite.input,
                });
      const outcome = await runTwoWriteMove({
        itemId: item.id,
        change,
        first: () =>
          moveTaskMutation.mutateAsync({
            id: task.id,
            input: { status: 'PLANNED' } satisfies MoveTaskInput,
          }),
        second,
        restoreMode: 'as-is',
        firstFailureFallback: 'Move failed',
        secondFailureMessage: (err) =>
          secondWrite.kind === 'reorder'
            ? `Moved out of Waiting, but could not reorder it: ${errorMessage(
                err,
                'Move failed',
              )}`
            : `Moved out of Waiting, but could not place it on ${agendaShortDateLabel(
                targetDate,
                serverToday,
              )}: ${errorMessage(err, 'Move failed')}`,
        onSecondSuccess: (data) => showMoveNotice(data.item),
      });
      if (!outcome.ok) return { error: outcome.error };
      return updatedRow(readStream(), item.id);
    } finally {
      endRowAction(item.id);
    }
  };

  return {
    handleHandOffToWaiting,
    handleWaitingToWarehouse,
    handleWaitingToDate,
  };
}
