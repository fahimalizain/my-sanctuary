import { useCallback, useRef, type ReactNode, type RefObject } from 'react';
import {
  DndContext,
  DragOverlay,
  MouseSensor,
  TouchSensor,
  useSensor,
  useSensors,
  type CollisionDetection,
  type DragCancelEvent,
  type DragEndEvent,
  type DragMoveEvent,
  type DragStartEvent,
} from '@dnd-kit/core';
import { AGENDA_DND_ANNOUNCEMENTS } from './announcements';
import { agendaCollisionDetection } from './agenda-collision';
import { AgendaDndUiProvider } from './AgendaDndUiContext';
import {
  AGENDA_AUTO_SCROLL,
  MOUSE_DND_DISTANCE_PX,
  TOUCH_DND_DELAY_MS,
  TOUCH_DND_TOLERANCE_PX,
} from './constants';
import type { DropHintStore } from './drop-hint';
import { DragOverlayChip } from './DragOverlayChip';
import { dragPointerPoint, type Point } from './pointer';
import type { AgendaDragState } from './types';

const ACCESSIBILITY = { announcements: AGENDA_DND_ANNOUNCEMENTS };

export interface AgendaDndProviderProps {
  scrollRef: RefObject<HTMLDivElement | null>;
  activeDrag: AgendaDragState | null;
  dropHintStore: DropHintStore;
  canDropOn: (overId: string) => boolean;
  onDragStart: (event: DragStartEvent) => void;
  onDragMove: (event: DragMoveEvent, pointer: Point | null) => void;
  onDragEnd: (
    event: DragEndEvent,
    rawTargetId: string | null,
    pointer: Point | null,
  ) => void;
  onDragCancel: (event: DragCancelEvent) => void;
  children: ReactNode;
}

export function AgendaDndProvider({
  scrollRef,
  activeDrag,
  dropHintStore,
  canDropOn,
  onDragStart,
  onDragMove,
  onDragEnd,
  onDragCancel,
  children,
}: AgendaDndProviderProps) {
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
  const rawTargetRef = useRef<string | null>(null);
  const dragStartScrollTopRef = useRef<number | null>(null);

  const dragPointer = (event: DragMoveEvent | DragEndEvent): Point | null => {
    const point = dragPointerPoint(event.activatorEvent, event.delta);
    if (!point) return null;
    const scroller = scrollRef.current;
    const startScrollTop = dragStartScrollTopRef.current;
    if (!scroller || startScrollTop === null) return point;
    return {
      x: point.x,
      y: point.y - (scroller.scrollTop - startScrollTop),
    };
  };

  const collisionDetection = useCallback<CollisionDetection>(
    (args) => {
      rawTargetRef.current = null;
      return agendaCollisionDetection(args, {
        streamScroller: scrollRef.current,
        canDropOn: (overId) => {
          // Kept during collision render for the rejected-drop reason path.
          rawTargetRef.current = overId;
          return canDropOn(overId);
        },
      });
    },
    [canDropOn, scrollRef],
  );

  return (
    <DndContext
      sensors={sensors}
      collisionDetection={collisionDetection}
      autoScroll={AGENDA_AUTO_SCROLL}
      accessibility={ACCESSIBILITY}
      onDragStart={(event: DragStartEvent) => {
        rawTargetRef.current = null;
        dragStartScrollTopRef.current = scrollRef.current?.scrollTop ?? null;
        onDragStart(event);
      }}
      onDragMove={(event: DragMoveEvent) => {
        onDragMove(event, dragPointer(event));
      }}
      onDragEnd={(event: DragEndEvent) => {
        const rawTarget = rawTargetRef.current;
        const pointer = dragPointer(event);
        rawTargetRef.current = null;
        dragStartScrollTopRef.current = null;
        onDragEnd(event, rawTarget, pointer);
      }}
      onDragCancel={(event: DragCancelEvent) => {
        rawTargetRef.current = null;
        dragStartScrollTopRef.current = null;
        onDragCancel(event);
      }}
    >
      <AgendaDndUiProvider dropHintStore={dropHintStore}>
        {children}
      </AgendaDndUiProvider>
      <DragOverlay
        className="pointer-events-none"
        style={{ pointerEvents: 'none' }}
      >
        {activeDrag && (
          <DragOverlayChip
            item={activeDrag.item}
            grabOffset={activeDrag.grabOffset}
          />
        )}
      </DragOverlay>
    </DndContext>
  );
}
