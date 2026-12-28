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
import { agendaPointerTarget } from './agenda-collision';
import { AgendaDndUiProvider } from './AgendaDndUiContext';
import {
  AGENDA_AUTO_SCROLL,
  MOUSE_DND_DISTANCE_PX,
  TOUCH_DND_DELAY_MS,
  TOUCH_DND_TOLERANCE_PX,
} from './constants';
import type { DropHintStore } from './drop-hint';
import { DragOverlayChip } from './DragOverlayChip';
import { dragPointerPoint, eventClientPoint, type Point } from './pointer';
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
  const pointerRef = useRef<Point | null>(null);
  const rawTargetRef = useRef<string | null>(null);

  const collisionDetection = useCallback<CollisionDetection>(
    (args) => {
      if (args.pointerCoordinates) {
        pointerRef.current = { ...args.pointerCoordinates };
      }
      const target = agendaPointerTarget(args, scrollRef.current);
      rawTargetRef.current = target === null ? null : String(target);
      if (target === null) return [];
      if (!canDropOn(String(target))) return [];
      return [{ id: target }];
    },
    [canDropOn, scrollRef],
  );

  const currentPointer = (event: DragMoveEvent | DragEndEvent): Point | null =>
    pointerRef.current ?? dragPointerPoint(event.activatorEvent, event.delta);

  return (
    <DndContext
      sensors={sensors}
      collisionDetection={collisionDetection}
      autoScroll={AGENDA_AUTO_SCROLL}
      accessibility={ACCESSIBILITY}
      onDragStart={(event: DragStartEvent) => {
        pointerRef.current = eventClientPoint(event.activatorEvent);
        rawTargetRef.current = null;
        onDragStart(event);
      }}
      onDragMove={(event: DragMoveEvent) => {
        onDragMove(event, currentPointer(event));
      }}
      onDragEnd={(event: DragEndEvent) => {
        const rawTarget = rawTargetRef.current;
        const pointer = currentPointer(event);
        pointerRef.current = null;
        rawTargetRef.current = null;
        onDragEnd(event, rawTarget, pointer);
      }}
      onDragCancel={(event: DragCancelEvent) => {
        pointerRef.current = null;
        rawTargetRef.current = null;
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
