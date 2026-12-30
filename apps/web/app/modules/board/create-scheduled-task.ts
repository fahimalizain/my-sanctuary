import type {
  MoveTaskInput,
  MoveTaskResponse,
  PlannedBoardResponse,
  TaskRecord,
  TaskStatus,
} from '@/app/types';
import { createScheduleTarget } from '@/app/components/task-schedule';
import { replaceCachedTask } from '../home/agenda-helpers';
import { applyOptimisticCreate, defaultMoveRank } from './board-model';
import {
  restoreTaskPatchesWithMeta,
  type TaskPatch,
} from './dnd/optimistic-move';
import { joinPlannedRowOnDate, removePlannedTask } from './planned-board';

export interface CreateScheduledTaskDeps {
  setTasks: (
    updater: TaskRecord[] | ((prev: TaskRecord[]) => TaskRecord[]),
  ) => void;
  setPlannedBoardCache: (
    updater:
      | PlannedBoardResponse
      | ((
          prev: PlannedBoardResponse | undefined,
        ) => PlannedBoardResponse | undefined),
  ) => void;
  cancelPlannedRead: () => Promise<void>;
  moveTask: (id: string, input: MoveTaskInput) => Promise<MoveTaskResponse>;
  setActionError: (message: string) => void;
  invalidateAfterFailure: () => void;
  invalidateAfterSuccess: () => void;
}

export interface CreateScheduledTaskInput {
  task: TaskRecord;
  date: string;
  createStatus?: TaskStatus;
  tasksBeforeMove: TaskRecord[];
}

export async function createScheduledTask(
  {
    setTasks,
    setPlannedBoardCache,
    cancelPlannedRead,
    moveTask,
    setActionError,
    invalidateAfterFailure,
    invalidateAfterSuccess,
  }: CreateScheduledTaskDeps,
  { task, date, createStatus, tasksBeforeMove }: CreateScheduledTaskInput,
): Promise<void> {
  const target = createScheduleTarget(createStatus);
  const destRank = defaultMoveRank('OPEN', target, tasksBeforeMove, task.id);
  const itemId = task.agenda?.item_id ?? null;

  await cancelPlannedRead();
  if (target === 'PLANNED') {
    setPlannedBoardCache((prev) =>
      prev
        ? {
            ...prev,
            rows: joinPlannedRowOnDate(
              prev.rows,
              task.id,
              itemId,
              date,
              destRank,
            ),
          }
        : prev,
    );
  }
  let patches: TaskPatch[] = [];
  setTasks((prev) => {
    const paint = applyOptimisticCreate(prev, task, target, destRank, {
      agenda: itemId
        ? { item_id: itemId, local_date: date, undated: false }
        : task.agenda,
    });
    patches = paint.patches;
    return paint.tasks;
  });

  let moveData: MoveTaskResponse;
  try {
    moveData = await moveTask(task.id, { status: target, date });
  } catch (err) {
    setTasks((prev) => restoreTaskPatchesWithMeta(prev, patches).items);
    if (target === 'PLANNED') {
      setPlannedBoardCache((prev) =>
        prev ? { ...prev, rows: removePlannedTask(prev.rows, task.id) } : prev,
      );
    }
    setActionError(err instanceof Error ? err.message : 'Move failed');
    invalidateAfterFailure();
    return;
  }

  if (target === 'PLANNED') {
    const agenda = moveData.task.agenda;
    setPlannedBoardCache((prev) =>
      prev
        ? {
            ...prev,
            rows: joinPlannedRowOnDate(
              prev.rows,
              task.id,
              agenda?.item_id ?? itemId,
              agenda?.local_date ?? date,
              moveData.task.sort_order,
            ),
          }
        : prev,
    );
  }
  setTasks((prev) => replaceCachedTask(prev, moveData.task));
  invalidateAfterSuccess();
}
