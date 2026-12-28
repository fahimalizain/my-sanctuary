import {
  closestCenter,
  type Collision,
  type CollisionDetection,
  type UniqueIdentifier,
} from '@dnd-kit/core';
import { DAY_ID_PREFIX } from '../agenda-helpers';
import { rectContainsPoint, type Point, type RectLike } from './pointer';

type CollisionArgs = Parameters<CollisionDetection>[0];
type DroppableContainer = CollisionArgs['droppableContainers'][number];

interface AgendaDroppableData {
  kind?: string;
  waiting?: boolean;
  empty?: boolean;
  day?: string;
  label?: string;
  title?: string;
}

export interface AgendaCollisionOptions {
  streamScroller: HTMLElement | null;
  canDropOn?: (overId: string) => boolean;
}

function dataOf(
  container: DroppableContainer,
): AgendaDroppableData | undefined {
  return container.data.current as AgendaDroppableData | undefined;
}

function idString(id: UniqueIdentifier): string {
  return String(id);
}

function isWaitingTarget(container: DroppableContainer): boolean {
  const data = dataOf(container);
  return data?.kind === 'waiting' || data?.waiting === true;
}

function isRowTarget(container: DroppableContainer): boolean {
  return dataOf(container)?.kind === 'row';
}

function isWarehouseTarget(container: DroppableContainer): boolean {
  return dataOf(container)?.kind === 'warehouse';
}

function isDayHeaderTarget(container: DroppableContainer): boolean {
  return dataOf(container)?.kind === 'day-header';
}

function isDayTarget(container: DroppableContainer): boolean {
  const data = dataOf(container);
  if (data?.kind === 'day-header') return false;
  return (
    data?.kind === 'day' || idString(container.id).startsWith(DAY_ID_PREFIX)
  );
}

function dayOfContainer(container: DroppableContainer): string | null {
  const data = dataOf(container);
  if (data?.day) return data.day;
  const id = idString(container.id);
  return id.startsWith(DAY_ID_PREFIX) ? id.slice(DAY_ID_PREFIX.length) : null;
}

function liveContainerRect(
  container: DroppableContainer,
  args: CollisionArgs,
): DOMRect | RectLike | null {
  const node = container.node?.current as HTMLElement | null | undefined;
  if (node && typeof node.getBoundingClientRect === 'function') {
    const live = node.getBoundingClientRect();
    if (live && typeof live.left === 'number' && typeof live.top === 'number') {
      return live;
    }
  }
  return args.droppableRects.get(container.id) ?? null;
}

function measuredRect(
  container: DroppableContainer,
  args: CollisionArgs,
): RectLike | null {
  return (
    args.droppableRects.get(container.id) ?? liveContainerRect(container, args)
  );
}

function area(rect: RectLike): number {
  const width =
    rect.right !== undefined ? rect.right - rect.left : (rect.width ?? 0);
  const height =
    rect.bottom !== undefined ? rect.bottom - rect.top : (rect.height ?? 0);
  return width * height;
}

function smallestRowAt(
  rows: DroppableContainer[],
  args: CollisionArgs,
  point: Point,
): DroppableContainer | null {
  let best: DroppableContainer | null = null;
  let bestArea = Number.POSITIVE_INFINITY;
  for (const row of rows) {
    const rect = measuredRect(row, args);
    if (!rect || !rectContainsPoint(point, rect)) continue;
    const size = area(rect);
    if (size < bestArea) {
      best = row;
      bestArea = size;
    }
  }
  return best;
}

function verticalDistance(point: Point, rect: RectLike): number {
  const top = rect.top;
  const bottom =
    rect.bottom !== undefined ? rect.bottom : rect.top + (rect.height ?? 0);
  if (point.y < top) return top - point.y;
  if (point.y > bottom) return point.y - bottom;
  return 0;
}

function rectOverlapVertically(a: RectLike, b: RectLike): boolean {
  const aBottom = a.bottom ?? a.top + (a.height ?? 0);
  const bBottom = b.bottom ?? b.top + (b.height ?? 0);
  return aBottom >= b.top && a.top <= bBottom;
}

function rectsOverlap(a: RectLike, b: RectLike): boolean {
  const aRight = a.right ?? a.left + (a.width ?? 0);
  const aBottom = a.bottom ?? a.top + (a.height ?? 0);
  const bRight = b.right ?? b.left + (b.width ?? 0);
  const bBottom = b.bottom ?? b.top + (b.height ?? 0);
  return (
    a.left <= bRight && aRight >= b.left && a.top <= bBottom && aBottom >= b.top
  );
}

function nearestRowForDay(
  day: string,
  dayRect: RectLike,
  rows: DroppableContainer[],
  args: CollisionArgs,
  point: Point,
): DroppableContainer | null {
  let best: DroppableContainer | null = null;
  let bestDistance = Number.POSITIVE_INFINITY;
  for (const row of rows) {
    if (dataOf(row)?.day !== day) continue;
    const rect = measuredRect(row, args);
    if (!rect || !rectOverlapVertically(rect, dayRect)) continue;
    const distance = verticalDistance(point, rect);
    if (distance < bestDistance) {
      best = row;
      bestDistance = distance;
    }
  }
  return best;
}

/**
 * The single droppable under the pointer, after Home's layering rules:
 * Waiting targets are pointer-only, warehouse sections win their header/body
 * (but a row under the pointer wins over its section), and a day pile resolves
 * to the nearest row (so gaps/appends pick a real before/after slot).
 */
export function agendaPointerTarget(
  args: CollisionArgs,
  streamScroller: HTMLElement | null,
): UniqueIdentifier | null {
  const point = args.pointerCoordinates;
  if (!point) {
    const rest = args.droppableContainers.filter(
      (container) => !isWaitingTarget(container),
    );
    if (rest.length === 0) return null;
    return closestCenter({ ...args, droppableContainers: rest })[0]?.id ?? null;
  }
  const scrollerRect = streamScroller
    ? streamScroller.getBoundingClientRect()
    : null;
  if (scrollerRect && !rectContainsPoint(point, scrollerRect)) return null;

  const containers = args.droppableContainers;
  const rows = containers.filter(isRowTarget);
  const waiting = containers.filter(isWaitingTarget);
  const warehouses = containers.filter(isWarehouseTarget);
  const days = containers.filter(isDayTarget);
  const dayHeaders = containers.filter(isDayHeaderTarget);

  const waitingHit = waiting.find((container) => {
    const rect = liveContainerRect(container, args);
    return !!rect && rectContainsPoint(point, rect);
  });
  if (waitingHit) {
    return (smallestRowAt(rows, args, point) ?? waitingHit).id;
  }

  const dayHeaderHit = dayHeaders.find((container) => {
    const rect = liveContainerRect(container, args);
    if (!rect || !rectContainsPoint(point, rect)) return false;
    return !scrollerRect || rectsOverlap(rect, scrollerRect);
  });
  if (dayHeaderHit) {
    const dayKey = dayOfContainer(dayHeaderHit);
    const dayContainer = dayKey
      ? days.find((day) => dayOfContainer(day) === dayKey)
      : null;
    if (dayContainer) return dayContainer.id;
  }

  const warehouseHit = warehouses.find((container) => {
    const rect = measuredRect(container, args);
    return !!rect && rectContainsPoint(point, rect);
  });
  if (warehouseHit) {
    return (smallestRowAt(rows, args, point) ?? warehouseHit).id;
  }

  const rowHit = smallestRowAt(rows, args, point);
  if (rowHit) return rowHit.id;

  for (const day of days) {
    const rect = measuredRect(day, args);
    if (rect && rectContainsPoint(point, rect)) {
      const dayKey = dayOfContainer(day);
      if (dayKey) {
        const nearest = nearestRowForDay(dayKey, rect, rows, args, point);
        if (nearest) return nearest.id;
      }
      return day.id;
    }
  }
  return null;
}

export function agendaCollisionDetection(
  args: CollisionArgs,
  options: AgendaCollisionOptions,
): Collision[] {
  const target = agendaPointerTarget(args, options.streamScroller);
  if (target === null) return [];
  if (options.canDropOn && !options.canDropOn(idString(target))) return [];
  return [{ id: target }];
}
