import type { PlannedBoardRow, TaskRecord } from '@/app/types';
import { previewBoardItems } from '../board-dnd';
import type { BoardColumnItems } from '../board-dnd';
import {
  dateGroupOfTask,
  dateHoverForDecision,
  dateTargetForOver,
  resolveDateDrop,
} from '../dated-column';
import type { DateGroup, DateHoverPreview } from '../dated-column';

export interface BoardDragPreviewInput {
  activeId: string | null;
  activeTask: TaskRecord | null;
  hoverTarget: string | null;
  itemsByColumn: BoardColumnItems;
  plannedGroups: DateGroup[];
  plannedRowsByTask: ReadonlyMap<string, PlannedBoardRow>;
  taskById: ReadonlyMap<string, TaskRecord>;
  plannedToday: string;
  plannedReady: boolean;
}

export interface BoardDragPreview {
  previewItems: BoardColumnItems;
  plannedPreview: DateHoverPreview | null;
  isPlannedTarget: boolean;
}

export function resolveBoardDragPreview({
  activeId,
  activeTask,
  hoverTarget,
  itemsByColumn,
  plannedGroups,
  plannedRowsByTask,
  taskById,
  plannedToday,
  plannedReady,
}: BoardDragPreviewInput): BoardDragPreview {
  if (!activeId) {
    return {
      previewItems: itemsByColumn,
      plannedPreview: null,
      isPlannedTarget: false,
    };
  }

  const plannedTarget =
    activeTask &&
    hoverTarget !== null &&
    hoverTarget !== activeId &&
    plannedReady
      ? dateTargetForOver('PLANNED', hoverTarget, plannedGroups)
      : null;
  const isPlannedTarget = plannedTarget !== null;

  let plannedPreview: DateHoverPreview | null = null;
  if (plannedTarget && activeTask) {
    const activeGroup = dateGroupOfTask(plannedGroups, activeTask.id);
    const decision = resolveDateDrop({
      status: 'PLANNED',
      activeTaskId: activeTask.id,
      activeStatus: activeTask.status,
      activeGroup,
      over: plannedTarget,
      groups: plannedGroups,
      rows: plannedRowsByTask,
      tasks: taskById,
      today: plannedToday,
    });
    plannedPreview = dateHoverForDecision(
      decision,
      plannedTarget,
      plannedGroups,
    );
  }

  const previewItems = previewBoardItems(
    itemsByColumn,
    activeId,
    hoverTarget,
    isPlannedTarget,
  );

  return {
    previewItems,
    plannedPreview,
    isPlannedTarget,
  };
}
