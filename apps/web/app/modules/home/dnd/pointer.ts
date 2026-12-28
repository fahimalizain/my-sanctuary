export interface Point {
  x: number;
  y: number;
}

export interface RectLike {
  left: number;
  top: number;
  right?: number;
  bottom?: number;
  width?: number;
  height?: number;
}

function finite(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

export function eventClientPoint(
  event: Event | null | undefined,
): Point | null {
  if (!event) return null;
  const candidate = event as Event & {
    clientX?: unknown;
    clientY?: unknown;
    touches?: ArrayLike<{ clientX?: unknown; clientY?: unknown }>;
    changedTouches?: ArrayLike<{ clientX?: unknown; clientY?: unknown }>;
  };
  if (finite(candidate.clientX) && finite(candidate.clientY)) {
    return { x: candidate.clientX, y: candidate.clientY };
  }
  const touch = candidate.touches?.[0] ?? candidate.changedTouches?.[0];
  if (touch && finite(touch.clientX) && finite(touch.clientY)) {
    return { x: touch.clientX, y: touch.clientY };
  }
  return null;
}

export function dragPointerPoint(
  activatorEvent: Event | null | undefined,
  delta: { x: number; y: number },
): Point | null {
  const start = eventClientPoint(activatorEvent);
  return start ? { x: start.x + delta.x, y: start.y + delta.y } : null;
}

export function grabOffsetInRect(point: Point, rect: RectLike): Point {
  return { x: point.x - rect.left, y: point.y - rect.top };
}

export function rectContainsPoint(point: Point, rect: RectLike): boolean {
  const right = rect.right ?? rect.left + (rect.width ?? 0);
  const bottom = rect.bottom ?? rect.top + (rect.height ?? 0);
  return (
    point.x >= rect.left &&
    point.x <= right &&
    point.y >= rect.top &&
    point.y <= bottom
  );
}

export function rectHeight(rect: RectLike): number {
  return rect.height ?? (rect.bottom ?? rect.top) - rect.top;
}
