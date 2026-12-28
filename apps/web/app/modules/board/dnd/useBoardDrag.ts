import { useMemo, useRef, useState } from 'react';
import type {
  DragEndEvent,
  DragOverEvent,
  DragStartEvent,
} from '@dnd-kit/core';
import type { TaskRecord } from '@/app/types';
import type { BoardDragPreviewInput } from './drag-preview';
import { resolveBoardDragPreview } from './drag-preview';

export interface BoardDrop {
  activeId: string;
  activeTask: TaskRecord;
  overId: string;
  overIsSelf: boolean;
  preview: ReturnType<typeof resolveBoardDragPreview>['previewItems'];
}

export interface DragCompletion {
  activeId: string;
  activeTask: TaskRecord;
  overId: string;
  overIsSelf: boolean;
  lastTarget: string | null;
}

/** The drag state machine: stores only the lifted card and the last non-self
 *  hover target; previews are derived from committed state on every render. */
export function useBoardDrag(tasksRef: { current: TaskRecord[] }) {
  const [active, setActive] = useState<{
    id: string;
    task: TaskRecord | null;
  } | null>(null);
  const [hoverTarget, setHoverTarget] = useState<string | null>(null);
  const hoverTargetRef = useRef<string | null>(null);

  const activeId = active?.id ?? null;
  const activeTask = active?.task ?? null;

  const reset = () => {
    hoverTargetRef.current = null;
    setHoverTarget(null);
    setActive(null);
  };

  const setHover = (target: string | null) => {
    if (hoverTargetRef.current === target) return;
    hoverTargetRef.current = target;
    setHoverTarget(target);
  };

  const onDragStart = (event: DragStartEvent) => {
    const id = String(event.active.id);
    const task = tasksRef.current.find((entry) => entry.id === id) ?? null;
    hoverTargetRef.current = null;
    setHoverTarget(null);
    setActive({ id, task });
  };

  const onDragOver = (event: DragOverEvent) => {
    if (!activeId) return;
    if (!event.over) {
      setHover(null);
      return;
    }
    const overId = String(event.over.id);
    // Over the active ghost: keep the last real target so card/column
    // collision cannot ping-pong the preview between containers.
    if (overId === activeId) return;
    setHover(overId);
  };

  const onDragCancel = () => {
    reset();
  };

  const completeDrag = (event: DragEndEvent): DragCompletion | null => {
    const currentActive = active;
    const lastTarget = hoverTargetRef.current;
    reset();
    if (!currentActive?.task || !event.over) return null;
    const task =
      tasksRef.current.find((entry) => entry.id === currentActive.id) ??
      currentActive.task;
    const overId = String(event.over.id);
    return {
      activeId: currentActive.id,
      activeTask: task,
      overId,
      overIsSelf: overId === currentActive.id,
      lastTarget,
    };
  };

  return {
    activeTask,
    activeId,
    hoverTarget,
    dragHandlers: {
      onDragStart,
      onDragOver,
      onDragCancel,
    },
    completeDrag,
  };
}

export function useBoardDragPreview(input: BoardDragPreviewInput) {
  const {
    activeId,
    activeTask,
    hoverTarget,
    itemsByColumn,
    plannedGroups,
    plannedRowsByTask,
    taskById,
    plannedToday,
    plannedReady,
  } = input;
  return useMemo(
    () =>
      resolveBoardDragPreview({
        activeId,
        activeTask,
        hoverTarget,
        itemsByColumn,
        plannedGroups,
        plannedRowsByTask,
        taskById,
        plannedToday,
        plannedReady,
      }),
    [
      activeId,
      activeTask,
      hoverTarget,
      itemsByColumn,
      plannedGroups,
      plannedRowsByTask,
      taskById,
      plannedToday,
      plannedReady,
    ],
  );
}

export { resolveBoardDragPreview } from './drag-preview';
export type { BoardDragPreview, BoardDragPreviewInput } from './drag-preview';
