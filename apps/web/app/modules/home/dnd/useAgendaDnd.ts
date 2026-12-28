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
  type AgendaDropDecision,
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

interface DragStreamSnapshot {
  data: AgendaPages | undefined;
  items: AgendaItemRecord[];
  streamItemIds: Set<string>;
  byId: Map<string, AgendaItemRecord>;
}

function sameStreamPages(
  a: AgendaPages | undefined,
  b: AgendaPages | undefined,
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  if (a.pages.length !== b.pages.length) return false;
  return a.pages.every((page, index) => page === b.pages[index]);
}

function buildDragSnapshot(data: AgendaPages | undefined): DragStreamSnapshot {
  const items = streamItemsOf(data);
  const byId = new Map<string, AgendaItemRecord>();
  for (const entry of items) {
    if (!byId.has(entry.id)) byId.set(entry.id, entry);
  }
  const streamItemIds = new Set(
    (data?.pages ?? []).flatMap((page) => page.items.map((entry) => entry.id)),
  );
  return { data, items, streamItemIds, byId };
}

function decisionKey(overId: string, placement: 'before' | 'after'): string {
  return `${overId}\u0000${placement}`;
}

function resolveFromSnapshot(
  snapshot: DragStreamSnapshot,
  draggedId: string,
  fallbackItem: AgendaItemRecord,
  overId: string,
  today: string,
  placement: 'before' | 'after',
): AgendaDropDecision {
  const dragged = snapshot.byId.get(draggedId) ?? fallbackItem;
  const overItem = snapshot.byId.get(overId) ?? null;
  return resolveAgendaDrop({
    dragged,
    overId,
    overItem,
    items: snapshot.items,
    streamItemIds: snapshot.streamItemIds,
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
  const dragSnapshotRef = useRef<DragStreamSnapshot | null>(null);
  const decisionCacheRef = useRef<Map<string, AgendaDropDecision>>(new Map());

  const updateActiveDrag = (next: AgendaDragState | null) => {
    activeDragRef.current = next;
    setActiveDrag(next);
  };

  const clearDragSnapshot = () => {
    dragSnapshotRef.current = null;
    decisionCacheRef.current.clear();
  };

  const installDragSnapshot = (
    data: AgendaPages | undefined,
  ): DragStreamSnapshot => {
    const snapshot = buildDragSnapshot(data);
    dragSnapshotRef.current = snapshot;
    decisionCacheRef.current = new Map();
    return snapshot;
  };

  const refreshDragSnapshot = (): DragStreamSnapshot => {
    const dataNow = readStream();
    const cached = dragSnapshotRef.current;
    if (cached && sameStreamPages(cached.data, dataNow)) return cached;
    return installDragSnapshot(dataNow);
  };

  const decisionFor = (
    snapshot: DragStreamSnapshot,
    draggedId: string,
    fallbackItem: AgendaItemRecord,
    overId: string,
    placement: 'before' | 'after',
  ): AgendaDropDecision => {
    const key = decisionKey(overId, placement);
    const cached = decisionCacheRef.current.get(key);
    if (cached) return cached;
    const decision = resolveFromSnapshot(
      snapshot,
      draggedId,
      fallbackItem,
      overId,
      serverToday,
      placement,
    );
    decisionCacheRef.current.set(key, decision);
    return decision;
  };

  const canDropOn = useCallback(
    (overId: string): boolean => {
      const active = activeDragRef.current;
      if (!active) return false;
      if (overId === active.item.id) return true;
      const snapshot = refreshDragSnapshot();
      const dragged = snapshot.byId.get(active.item.id) ?? active.item;
      return (
        decisionFor(snapshot, active.item.id, dragged, overId, 'before')
          .kind !== 'rejected'
      );
    },
    [readStream, serverToday],
  );

  const handleDragStart = (event: DragStartEvent) => {
    clearPointerHold();
    dropHintStore.clear();
    const dataNow = readStream();
    const draggedId = String(event.active.id);
    const snapshot = installDragSnapshot(dataNow);
    const dragged = snapshot.byId.get(draggedId);
    if (!dragged) {
      clearDragSnapshot();
      updateActiveDrag(null);
      return;
    }
    const pointer = eventClientPoint(event.activatorEvent);
    const rect = event.active.rect.current.initial ?? liveRowRect(draggedId);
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
    const snapshot = refreshDragSnapshot();
    const dragged = snapshot.byId.get(active.item.id) ?? active.item;
    const overItem = snapshot.byId.get(overId) ?? null;
    const rect = overItem ? (liveRowRect(overId) ?? event.over.rect) : null;
    const placement =
      overItem && rect ? placementAtPoint(pointer, rect) : 'before';
    const decision = decisionFor(
      snapshot,
      active.item.id,
      dragged,
      overId,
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
    const activeId = String(event.active.id);
    const dataNow = readStream();
    const cachedSnapshot = dragSnapshotRef.current;
    const snapshot =
      cachedSnapshot && sameStreamPages(cachedSnapshot.data, dataNow)
        ? cachedSnapshot
        : installDragSnapshot(dataNow);
    const dragged = snapshot.byId.get(activeId);
    updateActiveDrag(null);
    dropHintStore.clear();
    if (!dragged) {
      clearDragSnapshot();
      if (active) setActionError('That item is no longer on the agenda');
      return;
    }
    const targetId = event.over ? String(event.over.id) : rawTargetId;
    if (!targetId || targetId === activeId) {
      clearDragSnapshot();
      return;
    }
    const overItem = snapshot.byId.get(targetId) ?? null;
    if (!overItem && !isAgendaDropContainerId(targetId)) {
      clearDragSnapshot();
      setActionError('That drop target is no longer available');
      return;
    }
    const rect = overItem
      ? (liveRowRect(targetId) ?? event.over?.rect ?? null)
      : null;
    const placement =
      overItem && rect && pointer ? placementAtPoint(pointer, rect) : 'before';
    const decision = decisionFor(
      snapshot,
      activeId,
      dragged,
      targetId,
      placement,
    );
    clearDragSnapshot();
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
    clearDragSnapshot();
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
