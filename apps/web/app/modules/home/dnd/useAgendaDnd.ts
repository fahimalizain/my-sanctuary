import { useCallback, useRef, useState } from 'react';
import type {
  DragCancelEvent,
  DragEndEvent,
  DragMoveEvent,
  DragStartEvent,
} from '@dnd-kit/core';
import type { RefObject } from 'react';
import type { AgendaPages } from '../../../queries/agenda';
import type { AgendaItemRecord } from '../../../types';
import {
  DAY_ID_PREFIX,
  isAgendaDropContainerId,
  resolveAgendaDrop,
  streamItemsOf,
} from '../agenda-helpers';
import { placementAtPoint } from './drop-placement';
import { createDropHintStore } from './drop-hint';
import { eventClientPoint, grabOffsetInRect, type Point } from './pointer';
import type { AgendaDragState } from './types';
import { useAgendaMoves, type UseAgendaMovesArgs } from './useAgendaMoves';
import type { MoveWriteResult } from './move-result';

export interface UseAgendaDndArgs extends UseAgendaMovesArgs {
  scrollRef: RefObject<HTMLDivElement | null>;
  clearPointerHold: () => void;
}

function streamItemIdsOf(data: AgendaPages | undefined): Set<string> {
  return new Set(
    (data?.pages ?? []).flatMap((page) => page.items.map((entry) => entry.id)),
  );
}

function resolveDropAgainst(
  dragged: AgendaItemRecord,
  overId: string,
  data: AgendaPages | undefined,
  today: string,
  placement: 'before' | 'after' = 'before',
) {
  const items = streamItemsOf(data);
  const overItem = items.find((entry) => entry.id === overId) ?? null;
  return resolveAgendaDrop({
    dragged,
    overId,
    overItem,
    items,
    streamItemIds: streamItemIdsOf(data),
    today,
    placement,
  });
}

function liveRowRect(itemId: string): DOMRect | null {
  if (typeof document === 'undefined') return null;
  const element = document.getElementById(`agenda-item-${itemId}`);
  return element ? element.getBoundingClientRect() : null;
}

export function useAgendaDnd({
  scrollRef,
  clearPointerHold,
  ...moveArgs
}: UseAgendaDndArgs) {
  const { readStream, serverToday, setActionError } = moveArgs;
  const moves = useAgendaMoves(moveArgs);
  const [dropHintStore] = useState(createDropHintStore);
  const [activeDrag, setActiveDrag] = useState<AgendaDragState | null>(null);
  const activeDragRef = useRef<AgendaDragState | null>(null);

  const updateActiveDrag = (next: AgendaDragState | null) => {
    activeDragRef.current = next;
    setActiveDrag(next);
  };

  const canDropOn = useCallback(
    (overId: string): boolean => {
      const active = activeDragRef.current;
      if (!active) return false;
      if (overId === active.item.id) return true;
      const dataNow = readStream();
      if (!dataNow) return false;
      const dragged =
        streamItemsOf(dataNow).find((entry) => entry.id === active.item.id) ??
        active.item;
      return (
        resolveDropAgainst(dragged, overId, dataNow, serverToday).kind !==
        'rejected'
      );
    },
    [readStream, serverToday],
  );

  const handleDragStart = (event: DragStartEvent) => {
    clearPointerHold();
    dropHintStore.clear();
    const dragged = streamItemsOf(readStream()).find(
      (entry) => entry.id === String(event.active.id),
    );
    if (!dragged) {
      updateActiveDrag(null);
      return;
    }
    const pointer = eventClientPoint(event.activatorEvent);
    const rect =
      event.active.rect.current.initial ?? liveRowRect(String(event.active.id));
    const grabOffset =
      pointer && rect ? grabOffsetInRect(pointer, rect) : { x: 0, y: 0 };
    updateActiveDrag({ item: dragged, grabOffset });
  };

  const handleDragMove = (event: DragMoveEvent, pointer: Point | null) => {
    const active = activeDragRef.current;
    if (!active || !event.over || !pointer) {
      dropHintStore.clear();
      return;
    }
    const overId = String(event.over.id);
    if (overId === active.item.id) {
      dropHintStore.clear();
      return;
    }
    const dataNow = readStream();
    if (!dataNow) {
      dropHintStore.clear();
      return;
    }
    const items = streamItemsOf(dataNow);
    const dragged =
      items.find((entry) => entry.id === active.item.id) ?? active.item;
    const overItem = items.find((entry) => entry.id === overId) ?? null;
    const rect = overItem ? (liveRowRect(overId) ?? event.over.rect) : null;
    const placement =
      overItem && rect ? placementAtPoint(pointer, rect) : 'before';
    const decision = resolveDropAgainst(
      dragged,
      overId,
      dataNow,
      serverToday,
      placement,
    );
    if (decision.kind === 'crossDay' || decision.kind === 'waitingToDate') {
      if (overItem) {
        const isMainRow = overItem.task?.status !== 'WAITING';
        const leavesDay = decision.date !== dragged.local_date;
        if (
          isMainRow &&
          overItem.local_date === decision.date &&
          (decision.kind === 'waitingToDate' || leavesDay)
        ) {
          dropHintStore.set({ targetId: overId, placement });
          return;
        }
      } else if (
        overId.startsWith(DAY_ID_PREFIX) &&
        overId.slice(DAY_ID_PREFIX.length) === decision.date
      ) {
        dropHintStore.set({ targetId: overId, placement: 'end' });
        return;
      }
    }
    dropHintStore.clear();
  };

  const handleDragEnd = (
    event: DragEndEvent,
    rawTargetId: string | null,
    pointer: Point | null,
  ) => {
    const active = activeDragRef.current;
    updateActiveDrag(null);
    dropHintStore.clear();
    const dataNow = readStream();
    const itemsNow = streamItemsOf(dataNow);
    const activeId = String(event.active.id);
    const dragged = itemsNow.find((entry) => entry.id === activeId);
    if (!dragged) {
      if (active) setActionError('That item is no longer on the agenda');
      return;
    }
    const targetId = event.over ? String(event.over.id) : rawTargetId;
    if (!targetId || targetId === activeId) return;
    const overItem = itemsNow.find((entry) => entry.id === targetId) ?? null;
    if (!overItem && !isAgendaDropContainerId(targetId)) {
      setActionError('That drop target is no longer available');
      return;
    }
    const rect = overItem
      ? (liveRowRect(targetId) ?? event.over?.rect ?? null)
      : null;
    const placement =
      overItem && rect && pointer ? placementAtPoint(pointer, rect) : 'before';
    const decision = resolveDropAgainst(
      dragged,
      targetId,
      dataNow,
      serverToday,
      placement,
    );
    const runMove = (promise: Promise<MoveWriteResult>) => {
      void promise
        .then((result) => {
          if (result && 'error' in result) setActionError(result.error);
        })
        .catch((err: unknown) => {
          setActionError(err instanceof Error ? err.message : 'Move failed');
        });
    };
    switch (decision.kind) {
      case 'none':
        return;
      case 'rejected':
        setActionError(decision.reason);
        return;
      case 'sameDay':
        runMove(moves.handleSameDayMove(dragged, decision.target));
        return;
      case 'crossDay':
        runMove(
          moves.handleCrossDayMove(
            dragged,
            decision.date,
            'grip',
            decision.sortOrder,
          ),
        );
        return;
      case 'warehouseReorder':
        runMove(
          moves.handleWarehouseReorder(
            dragged,
            decision.status,
            decision.toIndex,
            decision.target,
          ),
        );
        return;
      case 'plan':
        runMove(moves.handlePlanDrop(dragged));
        return;
      case 'unschedule':
        runMove(moves.handleUnschedule(dragged, 'grip'));
        return;
      case 'backlogDrop':
        runMove(moves.handleBacklogDrop(dragged, 'grip'));
        return;
      case 'handOffToWaiting':
        runMove(moves.handleHandOffToWaiting(dragged, decision.date));
        return;
      case 'waitingToWarehouse':
        runMove(moves.handleWaitingToWarehouse(dragged, decision.status));
        return;
      case 'waitingToDate':
        runMove(
          moves.handleWaitingToDate(dragged, decision.date, decision.sortOrder),
        );
        return;
    }
  };

  const handleDragCancel = (_event: DragCancelEvent) => {
    updateActiveDrag(null);
    dropHintStore.clear();
  };

  return {
    ...moves,
    activeDrag,
    dropHintStore,
    providerProps: {
      scrollRef,
      activeDrag,
      dropHintStore,
      canDropOn,
      onDragStart: handleDragStart,
      onDragMove: handleDragMove,
      onDragEnd: handleDragEnd,
      onDragCancel: handleDragCancel,
    },
  };
}
