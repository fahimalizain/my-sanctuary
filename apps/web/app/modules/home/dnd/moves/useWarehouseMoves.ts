import { arrayMove } from '@dnd-kit/sortable';
import type { AgendaPages } from '../../../../queries/agenda';
import { setTasksCache } from '../../../../queries/tasks';
import type { AgendaItemRecord, MoveTaskInput } from '../../../../types';
import {
  addMonthsClamp,
  applyOpenTaskReorder,
  backlogStretchesForRebuild,
  canUnschedule,
  dedupeAgendaItems,
  moveItemToBacklog,
  planOpenItem,
  replaceCachedTask,
  splitBacklogSection,
  streamItemsOf,
  unscheduleItem,
  withTaskAgendaFromItem,
} from '../../agenda-helpers';
import type { MoveWriteResult } from '../move-result';
import {
  errorMessage,
  updatedRow,
  type AgendaWriteCore,
  type UseAgendaMovesArgs,
} from './useOptimisticAgendaWrite';

export function useWarehouseMoves(
  {
    readStream,
    serverToday,
    beginRowAction,
    endRowAction,
    setActionError,
    setActionNotice,
  }: UseAgendaMovesArgs,
  {
    moveTaskMutation,
    rescheduleAgendaItemMutation,
    mergeRow,
    optimisticUpdate,
    rollback,
  }: AgendaWriteCore,
) {
  const warehouseRowsOf = (
    data: AgendaPages | undefined,
    status: 'OPEN' | 'PLANNED',
  ) => {
    const split = splitBacklogSection(
      dedupeAgendaItems(
        (data?.pages ?? []).flatMap((page) => page.backlog ?? []),
      ),
      serverToday,
    );
    return status === 'OPEN' ? split.open : split.planned;
  };

  const handleBacklogDrop = async (
    item: AgendaItemRecord,
    slot: 'calendar' | 'grip',
  ): Promise<MoveWriteResult> => {
    const task = item.task;
    if (!task || !serverToday) {
      return { error: 'Cannot move this task to the backlog' };
    }
    if (!beginRowAction(item.id, slot)) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const change = optimisticUpdate((current) =>
        moveItemToBacklog(current, item.id, addMonthsClamp(serverToday, 600)),
      );
      if (!change) {
        return { error: 'That item is no longer on the agenda' };
      }
      setActionError(null);
      try {
        const data = await rescheduleAgendaItemMutation.mutateAsync({
          id: item.id,
          input: { backlog: true },
        });
        mergeRow(data.item.id, () => data.item);
        setTasksCache((prev) =>
          withTaskAgendaFromItem(
            replaceCachedTask(prev, data.item.task),
            data.item,
            serverToday,
          ),
        );
        setActionNotice({
          message: 'Moved to Backlog',
          itemId: data.item.id,
          section: 'backlog',
        });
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

  const handlePlanDrop = async (
    item: AgendaItemRecord,
  ): Promise<MoveWriteResult> => {
    const task = item.task;
    if (!task || task.status !== 'OPEN' || !serverToday) {
      return { error: 'This task cannot be planned' };
    }
    if (!beginRowAction(item.id, 'grip')) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const change = optimisticUpdate((current) =>
        planOpenItem(current, item.id, serverToday),
      );
      if (!change) {
        return { error: 'That item is no longer on the agenda' };
      }
      setActionError(null);
      try {
        const data = await moveTaskMutation.mutateAsync({
          id: task.id,
          input: { status: 'PLANNED' } satisfies MoveTaskInput,
        });
        mergeRow(item.id, (entry) =>
          entry.task ? { ...entry, task: data.task } : entry,
        );
        setTasksCache((prev) => replaceCachedTask(prev, data.task));
        setActionNotice({
          message: 'Moved to Planned',
          itemId: item.id,
          section: 'planned',
        });
        return updatedRow(readStream(), item.id);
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

  const handleUnschedule = async (
    item: AgendaItemRecord,
    slot: 'calendar' | 'grip',
  ): Promise<MoveWriteResult> => {
    if (!serverToday || !canUnschedule(item, serverToday)) {
      return { error: 'Cannot unschedule this task' };
    }
    if (!beginRowAction(item.id, slot)) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const change = optimisticUpdate((current) =>
        unscheduleItem(
          current,
          item.id,
          addMonthsClamp(serverToday, 600),
          serverToday,
        ),
      );
      if (!change) {
        return { error: 'That item is no longer on the agenda' };
      }
      setActionError(null);
      try {
        const data = await rescheduleAgendaItemMutation.mutateAsync({
          id: item.id,
          input: { unschedule: true },
        });
        mergeRow(data.item.id, () => data.item);
        setTasksCache((prev) =>
          withTaskAgendaFromItem(
            replaceCachedTask(prev, data.item.task),
            data.item,
            serverToday,
          ),
        );
        setActionNotice({
          message: 'Moved to Planned',
          itemId: data.item.id,
          section: 'planned',
        });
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

  const handleWarehouseReorder = async (
    item: AgendaItemRecord,
    status: 'OPEN' | 'PLANNED',
    toIndex: number,
    target: number,
  ): Promise<MoveWriteResult> => {
    const task = item.task;
    const rows = warehouseRowsOf(readStream(), status);
    const fromIndex = rows.findIndex((entry) => entry.id === item.id);
    if (!task || fromIndex < 0 || toIndex < 0) return null;
    if (!beginRowAction(item.id, 'grip')) {
      return { error: 'Another change to this task is in progress' };
    }
    try {
      const reordered = arrayMove(rows, fromIndex, toIndex);
      const order = new Map(reordered.map((entry, index) => [entry.id, index]));
      const change = optimisticUpdate((current) => {
        const peerTasks =
          status === 'PLANNED'
            ? streamItemsOf(current).flatMap((entry) =>
                entry.task && entry.task.status === 'PLANNED'
                  ? [entry.task]
                  : [],
              )
            : rows.flatMap((entry) => (entry.task ? [entry.task] : []));
        const shiftedRanks = new Map(
          applyOpenTaskReorder(peerTasks, task.id, target).map((entry) => [
            entry.id,
            entry.sort_order,
          ]),
        );
        const withRank = (entry: AgendaItemRecord): AgendaItemRecord => {
          const rank = entry.task ? shiftedRanks.get(entry.task.id) : null;
          if (!entry.task || rank == null || rank === entry.task.sort_order) {
            return entry;
          }
          return { ...entry, task: { ...entry.task, sort_order: rank } };
        };
        const inDroppedOrder = (entries: AgendaItemRecord[]) =>
          entries
            .slice()
            .sort((a, b) => (order.get(a.id) ?? 0) - (order.get(b.id) ?? 0))
            .map(withRank);
        return {
          ...current,
          pages: current.pages.map((page) => {
            const items = page.items.map(withRank);
            const backlog = page.backlog ?? [];
            if (!backlog.some((entry) => entry.id === item.id)) {
              return items.some((entry, index) => entry !== page.items[index])
                ? { ...page, items }
                : page;
            }
            const split = backlogStretchesForRebuild(backlog, serverToday);
            return {
              ...page,
              items,
              backlog: [
                ...split.dated.map(withRank),
                ...(status === 'PLANNED'
                  ? inDroppedOrder(split.planned)
                  : split.planned.map(withRank)),
                ...(status === 'OPEN'
                  ? inDroppedOrder(split.open)
                  : split.open.map(withRank)),
              ],
            };
          }),
        };
      });
      if (!change) return null;
      setActionError(null);
      try {
        const data = await moveTaskMutation.mutateAsync({
          id: task.id,
          input: { status, sort_order: target } satisfies MoveTaskInput,
        });
        mergeRow(item.id, (entry) =>
          entry.task ? { ...entry, task: data.task } : entry,
        );
        setTasksCache((prev) =>
          replaceCachedTask(
            applyOpenTaskReorder(prev, data.task.id, data.task.sort_order),
            data.task,
          ),
        );
        return updatedRow(readStream(), item.id);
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

  return {
    handleBacklogDrop,
    handlePlanDrop,
    handleUnschedule,
    handleWarehouseReorder,
  };
}
