import { queryClient } from '../../../../../lib/queryClient';
import type { AgendaPages } from '../../../../queries/agenda';
import {
  useMoveAgendaItem,
  useRescheduleAgendaItem,
} from '../../../../queries/agenda';
import { queryKeys } from '../../../../queries/keys';
import { setTasksCache, useMoveTask } from '../../../../queries/tasks';
import type { AgendaItemRecord, TaskRecord } from '../../../../types';
import {
  agendaDateLabel,
  agendaShortDateLabel,
  isInDatedBacklog,
  placeUndatedTaskOnToday,
  replaceCachedTask,
  runAgendaWriteFlow,
  streamItemsOf,
  updateStreamItem,
  withTaskAgendaFromItem,
} from '../../agenda-helpers';
import type { ActionNotice, RowBusySlot } from '../../agenda-row-contract';
import type { MoveWriteResult } from '../move-result';
import {
  diffAgendaPages,
  rollbackAgendaPages,
  type OptimisticStreamChange,
} from '../optimistic-stream';

export interface UseAgendaMovesArgs {
  readStream: () => AgendaPages | undefined;
  patchStream: (
    updater: (current: AgendaPages | undefined) => AgendaPages | undefined,
  ) => void;
  serverToday: string;
  streamEnd: string;
  beginRowAction: (itemId: string, slot: RowBusySlot) => boolean;
  endRowAction: (itemId: string) => void;
  setActionError: (message: string | null) => void;
  setActionNotice: (notice: ActionNotice | null) => void;
}

export function dayItemsOf(
  items: AgendaItemRecord[],
  day: string,
): AgendaItemRecord[] {
  return items.filter((entry) => entry.local_date === day);
}

export function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

export function updatedRow(
  data: AgendaPages | undefined,
  id: string,
): MoveWriteResult {
  const row = streamItemsOf(data).find((entry) => entry.id === id);
  return row ? { item: row } : null;
}

interface TwoWriteMoveOptions {
  itemId: string;
  change: OptimisticStreamChange;
  first: () => Promise<{ task: TaskRecord }>;
  second?: () => Promise<{ item: AgendaItemRecord }>;
  restoreMode: 'on-today' | 'as-is';
  firstFailureFallback: string;
  secondFailureMessage: (error: unknown) => string;
  onSecondSuccess?: (data: { item: AgendaItemRecord }) => void;
}

export function useOptimisticAgendaWrite({
  readStream,
  patchStream,
  serverToday,
  streamEnd,
  setActionError,
  setActionNotice,
}: UseAgendaMovesArgs) {
  const moveAgendaItemMutation = useMoveAgendaItem();
  const rescheduleAgendaItemMutation = useRescheduleAgendaItem();
  const moveTaskMutation = useMoveTask();

  const mergeRow = (
    itemId: string,
    updater: (item: AgendaItemRecord) => AgendaItemRecord,
  ) => {
    patchStream((current) => updateStreamItem(current, itemId, updater));
  };

  const optimisticUpdate = (
    updater: (current: AgendaPages) => AgendaPages | undefined,
  ): OptimisticStreamChange | null => {
    const before = readStream();
    if (!before) return null;
    const after = updater(before);
    if (!after) return null;
    const change = diffAgendaPages(before, after);
    if (change.changes.length === 0) return null;
    patchStream(() => after);
    return change;
  };

  const rollback = (change: OptimisticStreamChange) => {
    patchStream((current) => rollbackAgendaPages(current, change));
  };

  const restorePartial = (
    change: OptimisticStreamChange,
    itemId: string,
    task: NonNullable<AgendaItemRecord['task']>,
    mode: 'on-today' | 'as-is',
  ) => {
    patchStream((current) => {
      const rolled = rollbackAgendaPages(current, change);
      if (!rolled) return rolled;
      const withTask = (entry: AgendaItemRecord): AgendaItemRecord =>
        entry.task ? { ...entry, task } : entry;
      return mode === 'on-today'
        ? placeUndatedTaskOnToday(rolled, itemId, serverToday, withTask)
        : updateStreamItem(rolled, itemId, withTask);
    });
  };

  const showMoveNotice = (moved: AgendaItemRecord) => {
    const date = moved.local_date;
    const inDatedBacklog = isInDatedBacklog(date, streamEnd);
    const relative = agendaDateLabel(date, serverToday);
    const absolute = agendaShortDateLabel(date, serverToday);
    const dateLabel =
      relative === absolute ? absolute : `${relative} · ${absolute}`;
    setActionNotice({
      message: `Moved to ${dateLabel}${inDatedBacklog ? ' · Backlog' : ''}`,
      itemId: moved.id,
      date,
    });
  };

  const runTwoWriteMove = async ({
    itemId,
    change,
    first,
    second,
    restoreMode,
    firstFailureFallback,
    secondFailureMessage,
    onSecondSuccess,
  }: TwoWriteMoveOptions): Promise<
    { ok: true } | { ok: false; error: string }
  > => {
    let failureMessage: string | null = null;
    const result = await runAgendaWriteFlow({
      first,
      second,
      onFirstSuccess: (data) => {
        mergeRow(itemId, (entry) =>
          entry.task ? { ...entry, task: data.task } : entry,
        );
        setTasksCache((prev) => replaceCachedTask(prev, data.task));
      },
      onSecondSuccess: (data) => {
        mergeRow(data.item.id, () => data.item);
        setTasksCache((prev) =>
          withTaskAgendaFromItem(
            replaceCachedTask(prev, data.item.task),
            data.item,
            serverToday,
          ),
        );
        onSecondSuccess?.(data);
      },
      onFirstFailure: (err) => {
        rollback(change);
        setActionNotice(null);
        failureMessage = errorMessage(err, firstFailureFallback);
        setActionError(failureMessage);
      },
      onSecondFailure: (err, firstResult) => {
        restorePartial(change, itemId, firstResult.task, restoreMode);
        setActionNotice(null);
        failureMessage = secondFailureMessage(err);
        setActionError(failureMessage);
        void queryClient.invalidateQueries({
          queryKey: queryKeys.agenda.all,
        });
      },
    });
    if (result === 'ok') return { ok: true };
    return { ok: false, error: failureMessage ?? 'Move failed' };
  };

  return {
    moveAgendaItemMutation,
    rescheduleAgendaItemMutation,
    moveTaskMutation,
    mergeRow,
    optimisticUpdate,
    rollback,
    restorePartial,
    showMoveNotice,
    runTwoWriteMove,
  };
}

export type AgendaWriteCore = ReturnType<typeof useOptimisticAgendaWrite>;
