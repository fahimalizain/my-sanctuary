import type {
  MoveTaskInput,
  MoveTaskResponse,
  TaskRecord,
  TaskStatus,
} from '@/app/types';
import { replaceCachedTask } from '../../../home/agenda-helpers';
import { applyOptimisticMove, defaultMoveRank } from '../../board-model';
import { snapshotTask } from '../optimistic-move';
import type { TaskPatch } from '../optimistic-move';
import type { MoveCore, MoveTaskMutation } from './useMoveCore';

/** Flat column status/rank `/move` commits with transactional task rollback
 *  (the mover and any sibling sort_order fields this write painted). */
export function useFlatMoves({
  tasksRef,
  setTasks,
  moveTaskMutation,
  core,
}: {
  tasksRef: { current: TaskRecord[] };
  setTasks: (
    updater: TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]),
  ) => void;
  moveTaskMutation: MoveTaskMutation;
  core: MoveCore;
}) {
  const sendMoveRequest = async (
    taskId: string,
    body: MoveTaskInput,
    patches: TaskPatch[],
    onSuccess: (data: MoveTaskResponse) => void,
  ): Promise<string | null> => {
    core.setActionError(null);
    core.addMoving(taskId);
    try {
      const data = await core.settleWrite(
        moveTaskMutation.mutateAsync({ id: taskId, input: body }),
      );
      onSuccess(data);
      return null;
    } catch (err) {
      const skipped = core.rollbackTasks(patches);
      const message = core.moveErrorMessage(err);
      core.setActionError(message);
      if (skipped) core.reconcileAfterSkipped({ tasks: true });
      return message;
    } finally {
      core.removeMoving(taskId);
    }
  };

  const performMove = async (
    taskId: string,
    destStatus: TaskStatus,
    destSortOrder: number,
  ) => {
    const patches = core.applyTaskUpdate((prev) =>
      applyOptimisticMove(prev, taskId, destStatus, destSortOrder),
    );
    await sendMoveRequest(
      taskId,
      { status: destStatus, sort_order: destSortOrder },
      patches,
      (data) => {
        setTasks((prev) => replaceCachedTask(prev, data.task));
      },
    );
  };

  const moveTaskToStatus = (
    taskId: string,
    status: TaskStatus,
    onMerged?: (task: TaskRecord) => void,
  ): Promise<string | null> => {
    const tasks = tasksRef.current;
    const previousTask = snapshotTask(tasks, taskId);
    const destRank = defaultMoveRank(
      previousTask?.status ?? status,
      status,
      tasks,
      taskId,
    );
    const patches = core.applyTaskUpdate((prev) =>
      applyOptimisticMove(prev, taskId, status, destRank),
    );
    return sendMoveRequest(taskId, { status }, patches, (data) => {
      setTasks((prev) => replaceCachedTask(prev, data.task));
      onMerged?.(data.task);
    });
  };

  return { performMove, moveTaskToStatus };
}
