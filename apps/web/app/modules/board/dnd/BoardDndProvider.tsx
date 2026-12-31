import {
  DndContext,
  DragOverlay,
  MouseSensor,
  TouchSensor,
  defaultDropAnimationSideEffects,
  useSensor,
  useSensors,
} from '@dnd-kit/core';
import type {
  DragEndEvent,
  DragOverEvent,
  DragStartEvent,
  DropAnimation,
} from '@dnd-kit/core';
import { useMemo, type ReactNode, type RefObject } from 'react';
import type { TaskRecord } from '@/app/types';
import {
  BOARD_AUTO_SCROLL,
  MOUSE_DND_DISTANCE_PX,
  TOUCH_DND_DELAY_MS,
  TOUCH_DND_TOLERANCE_PX,
  createBoardCollisionDetection,
} from '../board-dnd';
import { DragOverlayCard } from './DragOverlayCard';

const DROP_ANIMATION: DropAnimation = {
  duration: 180,
  easing: 'cubic-bezier(0.2, 0, 0, 1)',
  sideEffects: defaultDropAnimationSideEffects({
    styles: { active: { opacity: '0' } },
    className: { dragOverlay: '[&>*]:shadow-none' },
  }),
};

export function BoardDndProvider({
  scrollerRef,
  activeTask,
  onDragStart,
  onDragOver,
  onDragEnd,
  onDragCancel,
  children,
}: {
  scrollerRef: RefObject<HTMLDivElement | null>;
  activeTask: TaskRecord | null;
  onDragStart: (event: DragStartEvent) => void;
  onDragOver: (event: DragOverEvent) => void;
  onDragEnd: (event: DragEndEvent) => void;
  onDragCancel: () => void;
  children: ReactNode;
}) {
  const sensors = useSensors(
    useSensor(MouseSensor, {
      activationConstraint: { distance: MOUSE_DND_DISTANCE_PX },
    }),
    useSensor(TouchSensor, {
      activationConstraint: {
        delay: TOUCH_DND_DELAY_MS,
        tolerance: TOUCH_DND_TOLERANCE_PX,
      },
    }),
  );

  const collisionDetection = useMemo(
    () =>
      createBoardCollisionDetection({
        getViewportRect: () =>
          scrollerRef.current?.getBoundingClientRect() ?? null,
        isBlockedPoint: (x, y) => {
          if (typeof document === 'undefined') return false;
          return Boolean(
            document.elementFromPoint(x, y)?.closest('[data-board-dnd-block]'),
          );
        },
      }),
    [scrollerRef],
  );

  return (
    <DndContext
      sensors={sensors}
      collisionDetection={collisionDetection}
      autoScroll={BOARD_AUTO_SCROLL}
      onDragStart={(event) => {
        collisionDetection.reset();
        onDragStart(event);
      }}
      onDragOver={onDragOver}
      onDragEnd={onDragEnd}
      onDragCancel={onDragCancel}
    >
      {children}
      <DragOverlay
        dropAnimation={DROP_ANIMATION}
        style={{ pointerEvents: 'none' }}
      >
        {activeTask && <DragOverlayCard task={activeTask} />}
      </DragOverlay>
    </DndContext>
  );
}
