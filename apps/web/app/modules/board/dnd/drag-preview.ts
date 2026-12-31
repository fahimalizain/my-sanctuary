import type { PlannedBoardRow, TaskRecord } from '@/app/types';
import { previewBoardItems } from '../board-dnd';
import type { BoardColumnItems } from '../board-dnd';
import { dateHoverForDecision, resolveDatedDrop } from '../dated-column';
import type { DateGroup, DateHoverPreview, DatedStatus } from '../dated-column';

export interface BoardDragPreviewInput {
  activeId: string | null;
  activeTask: TaskRecord | null;
  hoverTarget: string | null;
  itemsByColumn: BoardColumnItems;
  dateGroups: Record<DatedStatus, DateGroup[]>;
  plannedRowsByTask: ReadonlyMap<string, PlannedBoardRow>;
  taskById: ReadonlyMap<string, TaskRecord>;
  today: string;
  datesReady: boolean;
}

export interface BoardDragPreview {
  previewItems: BoardColumnItems;
  datePreview: DateHoverPreview | null;
  isDatedTarget: boolean;
}

export function resolveBoardDragPreview({
  activeId,
  activeTask,
  hoverTarget,
  itemsByColumn,
  dateGroups,
  plannedRowsByTask,
  taskById,
  today,
  datesReady,
}: BoardDragPreviewInput): BoardDragPreview {
  if (!activeId) {
    return {
      previewItems: itemsByColumn,
      datePreview: null,
      isDatedTarget: false,
    };
  }

  const drop =
    activeTask && hoverTarget !== null && hoverTarget !== activeId && datesReady
      ? resolveDatedDrop({
          activeTaskId: activeTask.id,
          activeStatus: activeTask.status,
          overId: hoverTarget,
          groupsByStatus: dateGroups,
          rows: plannedRowsByTask,
          tasks: taskById,
          today,
        })
      : null;
  const isDatedTarget = drop !== null;

  return {
    previewItems: previewBoardItems(
      itemsByColumn,
      activeId,
      hoverTarget,
      isDatedTarget,
    ),
    datePreview: drop
      ? dateHoverForDecision(
          drop.decision,
          drop.over,
          drop.groups,
          plannedRowsByTask,
          activeTask!.id,
        )
      : null,
    isDatedTarget,
  };
}
