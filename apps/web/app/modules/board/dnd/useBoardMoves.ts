import type { TaskRecord } from '@/app/types';
import type { DateDropDecision } from '../dated-column';
import { useFlatMoves } from './moves/useFlatMoves';
import { useMoveCore } from './moves/useMoveCore';
import type {
  MoveAgendaItemMutation,
  MoveTaskMutation,
  RescheduleAgendaItemMutation,
} from './moves/useMoveCore';
import { usePlannedMoves } from './moves/usePlannedMoves';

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
  const planned = usePlannedMoves({
    setTasks,
    moveTaskMutation,
    moveAgendaItemMutation,
    rescheduleAgendaItemMutation,
    core,
  });

  const executePlannedDecision = async (
    taskId: string,
    decision: DateDropDecision,
  ): Promise<void> => {
    switch (decision.kind) {
      case 'reorderDated':
        await planned.reorderDated(
          taskId,
          decision.group,
          decision.itemId,
          decision.targetRank,
        );
        return;
      case 'moveToDate':
        await planned.moveToDateForDrop(
          taskId,
          decision.group.date!,
          decision.itemId,
          decision.targetRank,
        );
        return;
      case 'unschedule':
        await planned.unschedule(taskId, decision.itemId);
        return;
      case 'reorderUndated':
        await planned.reorderUndated(decision.taskId, decision.targetRank);
        return;
      case 'joinDated':
        await planned.joinDated(taskId, decision.group, decision.targetRank);
        return;
      case 'joinUndated':
        await planned.joinUndated(taskId, decision.targetRank);
        return;
      case 'joinDefault':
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
    performMove: flat.performMove,
    moveTaskToStatus: flat.moveTaskToStatus,
    moveToDate: planned.moveToDate,
    unschedule: planned.unschedule,
    executePlannedDecision,
  };
}
