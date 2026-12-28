import type { PlannedBoardRow, TaskRecord, TaskStatus } from '@/app/types';
import { columnOf, previewBoardItems } from '../board-dnd';
import type { BoardColumnItems } from '../board-dnd';
import {
  plannedGroupOfTask,
  plannedHoverForDecision,
  plannedTargetForOver,
  resolvePlannedDrop,
} from '../planned-board';
import type { PlannedBoardGroup, PlannedHoverPreview } from '../planned-board';

export interface BoardDragPreviewInput {
  activeId: string | null;
  activeTask: TaskRecord | null;
  hoverTarget: string | null;
  itemsByColumn: BoardColumnItems;
  plannedGroups: PlannedBoardGroup[];
  plannedRowsByTask: ReadonlyMap<string, PlannedBoardRow>;
  taskById: ReadonlyMap<string, TaskRecord>;
  plannedToday: string;
  plannedReady: boolean;
}

export interface BoardDragPreview {
  previewItems: BoardColumnItems;
  plannedPreview: PlannedHoverPreview | null;
  flatPreviewStatus: TaskStatus | null;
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
      flatPreviewStatus: null,
      isPlannedTarget: false,
    };
  }

  const plannedTarget =
    activeTask &&
    hoverTarget !== null &&
    hoverTarget !== activeId &&
    plannedReady
      ? plannedTargetForOver(hoverTarget, plannedGroups)
      : null;
  const isPlannedTarget = plannedTarget !== null;

  let plannedPreview: PlannedHoverPreview | null = null;
  if (plannedTarget && activeTask) {
    const activeGroup = plannedGroupOfTask(plannedGroups, activeTask.id);
    const decision = resolvePlannedDrop({
      activeTaskId: activeTask.id,
      activeStatus: activeTask.status,
      activeGroup,
      over: plannedTarget,
      groups: plannedGroups,
      rows: plannedRowsByTask,
      tasks: taskById,
      today: plannedToday,
    });
    plannedPreview = plannedHoverForDecision(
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
  const flatPreviewStatus =
    activeTask &&
    hoverTarget !== null &&
    hoverTarget !== activeId &&
    !isPlannedTarget
      ? columnOf(previewItems, activeId)
      : null;

  return {
    previewItems,
    plannedPreview,
    flatPreviewStatus,
    isPlannedTarget,
  };
}
