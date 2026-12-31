import type { TaskRecord } from '@/app/types';
import type { DateDropDecision } from '../dated-column';
import { useFlatMoves } from './moves/useFlatMoves';
import { useMoveCore } from './moves/useMoveCore';
import type {
  MoveAgendaItemMutation,
  MoveTaskMutation,
  RescheduleAgendaItemMutation,
} from './moves/useMoveCore';
import { useDatedMoves } from './moves/useDatedMoves';

export function useBoardMoves({
  tasksRef,
  setTasks,
  plannedToday,
  setMovingIds,
  moveTaskMutation,
  moveAgendaItemMutation,
  rescheduleAgendaItemMutation,
}: {
  tasksRef: { current: TaskRecord[] };
  setTasks: (
    updater: TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]),
  ) => void;
  plannedToday: string;
  setMovingIds: (
    updater: Set<string> | ((prev: Set<string>) => Set<string>),
  ) => void;
  moveTaskMutation: MoveTaskMutation;
  moveAgendaItemMutation: MoveAgendaItemMutation;
  rescheduleAgendaItemMutation: RescheduleAgendaItemMutation;
}) {
  const core = useMoveCore({ setMovingIds, setTasks, plannedToday });
  const flat = useFlatMoves({
    tasksRef,
    setTasks,
    moveTaskMutation,
    core,
  });
  const dated = useDatedMoves({
    setTasks,
    moveTaskMutation,
    moveAgendaItemMutation,
    rescheduleAgendaItemMutation,
    core,
  });

  const executeDateDecision = async (
    taskId: string,
    decision: DateDropDecision,
  ): Promise<void> => {
    switch (decision.kind) {
      case 'reorderDated':
        await dated.reorderDated(
          taskId,
          decision.group,
          decision.itemId,
          decision.targetRank,
        );
        return;
      case 'moveToDate':
        await dated.moveToDateForDrop(
          decision.group.status,
          taskId,
          decision.group.date!,
          decision.itemId,
          decision.targetRank,
        );
        return;
      case 'unschedule':
        await dated.unschedule(taskId, decision.itemId);
        return;
      case 'reorderUndated':
        await dated.reorderUndated(decision.taskId, decision.targetRank);
        return;
      case 'joinDated':
        await dated.joinDated(taskId, decision.group, decision.targetRank);
        return;
      case 'joinUndated':
        await dated.joinUndated(taskId, decision.targetRank);
        return;
      case 'joinDefault':
        await flat.moveTaskToStatus(taskId, 'WAITING');
        return;
      case 'none':
      case 'leaveColumn':
        return;
    }
  };

  return {
    actionError: core.actionError,
    setActionError: core.setActionError,
    addMoving: core.addMoving,
    removeMoving: core.removeMoving,
    reconcileAfterSkipped: core.reconcileAfterSkipped,
    cancelPlannedRead: core.cancelPlannedRead,
    settleWrite: core.settleWrite,
    performMove: flat.performMove,
    moveTaskToStatus: flat.moveTaskToStatus,
    moveToDate: dated.moveToDate,
    unschedule: dated.unschedule,
    executeDateDecision,
  };
}
