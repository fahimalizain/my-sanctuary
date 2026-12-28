import { closestCenter, pointerWithin } from '@dnd-kit/core';
import type {
  AutoScrollOptions,
  Collision,
  CollisionDetection,
} from '@dnd-kit/core';
import { arrayMove } from '@dnd-kit/sortable';
import type { TaskStatus } from '@/app/types';
// No cycle: board-model never imports this file.
import {
  COLUMN_ID_PREFIX,
  TERMINAL_COLUMN_CAP,
  destIndexInRemaining,
} from './board-model';

/** Task ids per column — the throwaway drag preview shape (`dragItems`).
 *  Committed state stays in `tasks`; this only exists while a drag runs. */
export type BoardColumnItems = Record<TaskStatus, string[]>;

/** Fresh deep-enough copy (each column array sliced) for the drag-start
 *  snapshot — the preview mutates its own arrays, never the committed ones. */
export function cloneBoardItems(items: BoardColumnItems): BoardColumnItems {
  const copy = {} as BoardColumnItems;
  for (const status of Object.keys(items) as TaskStatus[]) {
    copy[status] = [...items[status]];
  }
  return copy;
}

/** Which column array holds `id`, or null when nothing does. */
export function columnOf(
  items: BoardColumnItems,
  id: string,
): TaskStatus | null {
  for (const status of Object.keys(items) as TaskStatus[]) {
    if (items[status].includes(id)) return status;
  }
  return null;
}

/** Removes `id` from whichever column preview array holds it, preserving every
 *  other array reference and returning the SAME map when it is absent. The
 *  date-grouped Planned column uses this while a card hovers a day section: the
 *  card is painted as a dashed placeholder there, never spliced into the flat
 *  PLANNED array (which would double it with the grouped render). */
export function removeFromPreview(
  items: BoardColumnItems,
  id: string,
): BoardColumnItems {
  for (const status of Object.keys(items) as TaskStatus[]) {
    const list = items[status];
    if (!list.includes(id)) continue;
    return { ...items, [status]: list.filter((entry) => entry !== id) };
  }
  return items;
}

function sameIds(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((id, i) => id === b[i]);
}

/** The whole live cross-column preview policy: where the dragged id sits
 *  while hovering, before any drop. Copy-on-write — returns the SAME
 *  reference when nothing changed so React can skip the setState.
 *
 *  Same-container card hovers are deliberately ignored: the sortable CSS
 *  transforms already preview that motion, and rewriting the array per
 *  hovered card flickers (insert/oscillate). */
export function applyDragOverPreview(
  items: BoardColumnItems,
  activeId: string,
  overId: string,
): BoardColumnItems {
  const source = columnOf(items, activeId);
  if (source === null) return items;

  // Resolve the destination container: a prefixed id targets a column body
  // (append); anything else is a card. Hovering the mover's own ghost or an
  // unknown id rewrites nothing.
  let dest: TaskStatus | null = null;
  let overIsCard = false;
  if (overId.startsWith(COLUMN_ID_PREFIX)) {
    const suffix = overId.slice(COLUMN_ID_PREFIX.length);
    if (Object.hasOwn(items, suffix)) dest = suffix as TaskStatus;
  } else if (overId !== activeId) {
    dest = columnOf(items, overId);
    overIsCard = true;
  }
  if (dest === null) return items;

  const sourceList = items[source];
  const destList = items[dest];
  let nextSource = sourceList;
  let nextDest = destList;
  if (source === dest) {
    // One same-container mutation: the column body itself means "below the
    // pile" — append unless the mover already IS last (empty-body hover).
    if (!overIsCard && sourceList[sourceList.length - 1] !== activeId) {
      nextSource = [...sourceList.filter((id) => id !== activeId), activeId];
    }
  } else {
    // Cross-container: lift out of source, drop into dest at the hovered
    // card's slot (dest cannot hold the mover yet).
    nextSource = sourceList.filter((id) => id !== activeId);
    const at = overIsCard ? destList.indexOf(overId) : destList.length;
    nextDest = [...destList];
    nextDest.splice(at < 0 ? nextDest.length : at, 0, activeId);
    // Terminal columns mirror the ADR drop in the PREVIEW only: the mover
    // evicts the old #20 (it stays in committed tasks) and is never
    // evicted itself.
    if (dest === 'COMPLETED' || dest === 'DISCARDED') {
      while (nextDest.length > TERMINAL_COLUMN_CAP) {
        if (nextDest[nextDest.length - 1] === activeId) {
          nextDest.splice(nextDest.length - 2, 1);
        } else {
          nextDest.pop();
        }
      }
    }
  }

  if (sameIds(nextSource, sourceList) && sameIds(nextDest, destList)) {
    return items;
  }
  // Same container: one key — writing [dest] too would clobber nextSource
  // with the untouched destList (they are the same key).
  if (source === dest) {
    return { ...items, [source]: nextSource };
  }
  return { ...items, [source]: nextSource, [dest]: nextDest };
}

/** destIndex from handleDragEnd → index into `remaining` for resolveSortOrder.
 *  A card/column drop yields a committed-destShown index, which
 *  `destIndexInRemaining` must adjust for the mover's old slot. A self-over
 *  (ghost) drop yields a PREVIEW index — already remaining-shaped (how many
 *  previewed cards sit before the mover) — so it passes through untouched:
 *  hoisting it would walk a same-column tail-append back one slot. */
export function dropInsertIndex(
  destIndex: number,
  oldIndex: number,
  overIsSelf: boolean,
): number {
  return overIsSelf ? destIndex : destIndexInRemaining(destIndex, oldIndex);
}

/** Preview columns derived from committed columns + the current hover target.
 *  Never cumulative: moving off a capped column restores its #20, and hovering
 *  the active ghost is a no-op instead of a container flip-flop. */
export function previewBoardItems(
  committed: BoardColumnItems,
  activeId: string,
  hoverTarget: string | null,
  plannedTarget: boolean,
): BoardColumnItems {
  if (!hoverTarget || hoverTarget === activeId) return committed;
  if (plannedTarget) return removeFromPreview(committed, activeId);
  return applyDragOverPreview(committed, activeId, hoverTarget);
}

export interface FlatDropTarget {
  destStatus: TaskStatus;
  /** View index in the committed dest column, or a remaining-shaped index
   *  when `remainingShaped` is true (skip `destIndexInRemaining`). */
  destIndex: number;
  remainingShaped: boolean;
}

/** Resolves the flat drop target from the preview shown during the drag.
 *  Card drops follow dnd-kit's vertical sortable render: the active card is
 *  already in the preview list, and hovering a sibling places it where
 *  `arrayMove(previewDest, idx(active), idx(over))` puts it. */
export function resolveFlatDropTarget({
  activeId,
  activeStatus,
  overId,
  committedItems,
  previewItems,
}: {
  activeId: string;
  activeStatus: TaskStatus;
  overId: string;
  committedItems: BoardColumnItems;
  previewItems: BoardColumnItems;
}): FlatDropTarget | null {
  if (overId.startsWith(COLUMN_ID_PREFIX)) {
    const status = overId.slice(COLUMN_ID_PREFIX.length) as TaskStatus;
    if (!Object.hasOwn(committedItems, status)) return null;
    return {
      destStatus: status,
      destIndex: committedItems[status].length,
      remainingShaped: false,
    };
  }
  if (overId === activeId) {
    const destStatus = columnOf(previewItems, activeId) ?? activeStatus;
    const previewIndex = previewItems[destStatus].indexOf(activeId);
    const committedIndex = committedItems[destStatus].indexOf(activeId);
    const destIndex =
      previewIndex >= 0
        ? previewIndex
        : committedIndex >= 0
          ? committedIndex
          : -1;
    if (destIndex === -1) return null;
    if (destStatus === activeStatus && destIndex === committedIndex) {
      return null;
    }
    return { destStatus, destIndex, remainingShaped: true };
  }
  const destStatus =
    columnOf(previewItems, overId) ?? columnOf(committedItems, overId);
  if (destStatus === null) return null;
  const previewDest = previewItems[destStatus];
  const activeIndex = previewDest.indexOf(activeId);
  const overIndex = previewDest.indexOf(overId);
  if (activeIndex !== -1 && overIndex !== -1 && activeIndex !== overIndex) {
    const movedIndex = arrayMove(previewDest, activeIndex, overIndex).indexOf(
      activeId,
    );
    if (destStatus === activeStatus && movedIndex === activeIndex) return null;
    // Same-column downward moves target the predecessor card's rank (the
    // sortable final slot is one past the remaining-array index).
    const destIndex =
      destStatus === activeStatus && activeIndex < overIndex
        ? movedIndex - 1
        : movedIndex;
    return { destStatus, destIndex, remainingShaped: true };
  }
  const destIndex = committedItems[destStatus].indexOf(overId);
  if (destIndex === -1) return null;
  return { destStatus, destIndex, remainingShaped: false };
}

/** Same-column no-op guard for committed-index (non-remaining-shaped) drops
 *  and drops on the current slot. Remaining-shaped targets already encode the
 *  destination through arrayMove and are never a shown-index comparison. */
export function isFlatDropNoop({
  activeId,
  activeStatus,
  target,
  committedItems,
}: {
  activeId: string;
  activeStatus: TaskStatus;
  target: FlatDropTarget;
  committedItems: BoardColumnItems;
}): boolean {
  if (target.remainingShaped) return false;
  if (target.destStatus !== activeStatus) return false;
  const destIds = committedItems[target.destStatus];
  const oldIndex = destIds.indexOf(activeId);
  if (oldIndex === -1) return false;
  const remainingLength = destIds.length - 1;
  const slot =
    target.destIndex >= remainingLength ? remainingLength : target.destIndex;
  return slot === oldIndex;
}

// DnD activation constraints (ADR 0002 § DnD): the sensor constants live
// here so BoardPage, the comments there and the tests below cannot drift.

/** Mouse activation distance (px). A shorter move is a click-to-edit. */
export const MOUSE_DND_DISTANCE_PX = 8;

/** Touch hold (ms) before a card lifts. A swipe under this window pans. */
export const TOUCH_DND_DELAY_MS = 250;

/** If the finger moves more than this (px) during the delay, cancel the drag. */
export const TOUCH_DND_TOLERANCE_PX = 8;

/** Narrow edge bands (fractions of the scrollable box) with a slow, steady
 *  interval; the default 20% band scrolls at ~2px/ms and is hard to control. */
export const BOARD_AUTO_SCROLL: AutoScrollOptions = {
  threshold: { x: 0.04, y: 0.09 },
  acceleration: 4,
  interval: 16,
  layoutShiftCompensation: false,
};

export type BoardDroppableType = 'task' | 'column' | 'planned-group';

/** Which pointer-within hit wins: the nearest card (insert at that index),
 *  then a Planned day group (append to that day / its own insert), else the
 *  nearest column (append), else nothing. Type wins over array order — a card
 *  nested inside its group/column beats the container itself, and a group
 *  nested inside the Planned column beats the column body. */
export function pickPointerHit(
  hits: ReadonlyArray<{ id: string; type?: BoardDroppableType }>,
): string | null {
  const taskHit = hits.find((hit) => hit.type === 'task');
  if (taskHit) return taskHit.id;
  const plannedGroupHit = hits.find((hit) => hit.type === 'planned-group');
  if (plannedGroupHit) return plannedGroupHit.id;
  const columnHit = hits.find((hit) => hit.type === 'column');
  return columnHit ? columnHit.id : null;
}

export interface ColumnCardRect {
  id: string;
  top: number;
  bottom: number;
}

/** Inside a non-empty flat column, a pointer in a gap resolves to a card:
 *  honour the last hovered card only when it borders the gap (the nearest
 *  card above or below pointerY), else take the nearest card by pointer Y.
 *  Only empty space below the last card returns the column id (append). */
export function resolveFlatColumnGapTarget({
  columnId,
  cards,
  pointerY,
  lastCardId,
}: {
  columnId: string;
  cards: readonly ColumnCardRect[];
  pointerY: number;
  lastCardId: string | null;
}): string {
  if (cards.length === 0) return columnId;
  const sorted = [...cards].sort((a, b) => a.top - b.top);
  const last = sorted[sorted.length - 1];
  if (pointerY > last.bottom) return columnId;

  const containing = sorted.find(
    (card) => card.top <= pointerY && pointerY <= card.bottom,
  );
  if (containing) {
    if (lastCardId === containing.id) return containing.id;
  } else if (lastCardId !== null) {
    const above = [...sorted].reverse().find((card) => card.bottom <= pointerY);
    const below = sorted.find((card) => card.top >= pointerY);
    if (above?.id === lastCardId || below?.id === lastCardId) {
      return lastCardId;
    }
  }

  let nearest = sorted[0];
  let nearestDistance = Math.abs(pointerY - (nearest.top + nearest.bottom) / 2);
  for (let i = 1; i < sorted.length; i += 1) {
    const card = sorted[i];
    const distance = Math.abs(pointerY - (card.top + card.bottom) / 2);
    if (distance < nearestDistance) {
      nearest = card;
      nearestDistance = distance;
    }
  }
  return nearest.id;
}

export interface BoardCollisionOptions {
  getViewportRect: () => {
    left: number;
    top: number;
    right: number;
    bottom: number;
  } | null;
  isBlockedPoint?: (x: number, y: number) => boolean;
}

export interface BoardCollisionDetection extends CollisionDetection {
  reset: () => void;
}

/** Board collision: pointer-inside wins (card > planned group > column), with
 *  flat-column gaps resolved to their nearest/sticky card. Outside the column
 *  viewport (or over the floating nav) there is no target, so the drop
 *  cancels; gaps between columns still resolve to the nearest column. */
export function createBoardCollisionDetection(
  options: BoardCollisionOptions,
): BoardCollisionDetection {
  const lastCardByColumn = new Map<string, string>();
  let activeColumnStatus: string | null = null;

  const noteColumn = (status: string) => {
    if (activeColumnStatus === status) return;
    activeColumnStatus = status;
    lastCardByColumn.clear();
  };

  const detect: CollisionDetection = (args) => {
    const pointer = args.pointerCoordinates;
    const viewport = options.getViewportRect();
    if (!pointer || !viewport) return [];
    const { x, y } = pointer;
    if (
      x < viewport.left ||
      x > viewport.right ||
      y < viewport.top ||
      y > viewport.bottom ||
      options.isBlockedPoint?.(x, y)
    ) {
      lastCardByColumn.clear();
      activeColumnStatus = null;
      return [];
    }

    const pointerHits = pointerWithin(args);
    if (pointerHits.length === 0) {
      return closestCenter({
        ...args,
        droppableContainers: args.droppableContainers.filter(
          (container) => container.data.current?.type === 'column',
        ),
      });
    }

    const hits: Array<{
      id: string;
      type?: BoardDroppableType;
      hit: Collision;
    }> = pointerHits.map((hit) => ({
      id: String(hit.id),
      type: hit.data?.droppableContainer?.data.current?.type,
      hit,
    }));

    const picked = pickPointerHit(hits);
    const pickedHit =
      picked === null ? undefined : hits.find((hit) => hit.id === picked);
    if (!pickedHit) return pointerHits;

    const container = pickedHit.hit.data?.droppableContainer;
    const data = container?.data.current;
    if (data?.type === 'column') {
      const columnStatus = String(data.status ?? '');
      noteColumn(columnStatus);
      if (data.flat !== false) {
        const status = columnStatus;
        const cards: ColumnCardRect[] = [];
        for (const candidate of args.droppableContainers) {
          if (
            candidate.data.current?.type !== 'task' ||
            candidate.data.current?.status !== status ||
            String(candidate.id) === String(args.active.id)
          ) {
            continue;
          }
          const rect = args.droppableRects.get(candidate.id);
          if (rect) {
            cards.push({
              id: String(candidate.id),
              top: rect.top,
              bottom: rect.bottom,
            });
          }
        }
        const targetId = resolveFlatColumnGapTarget({
          columnId: pickedHit.id,
          cards,
          pointerY: y,
          lastCardId: lastCardByColumn.get(status) ?? null,
        });
        if (targetId !== pickedHit.id) {
          const cardContainer = args.droppableContainers.find(
            (candidate) => String(candidate.id) === targetId,
          );
          if (cardContainer) {
            lastCardByColumn.set(status, targetId);
            return [
              {
                id: targetId,
                data: { droppableContainer: cardContainer, value: 0 },
              },
            ];
          }
        }
      }
      return [pickedHit.hit];
    }

    if (data?.type === 'task' && pickedHit.id !== String(args.active.id)) {
      if (typeof data.status === 'string') {
        noteColumn(data.status);
        lastCardByColumn.set(data.status, pickedHit.id);
      }
    }
    return [pickedHit.hit];
  };

  const collision = detect as BoardCollisionDetection;
  collision.reset = () => {
    lastCardByColumn.clear();
    activeColumnStatus = null;
  };
  return collision;
}
