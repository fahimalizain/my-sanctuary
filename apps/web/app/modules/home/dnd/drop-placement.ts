import { rectHeight, type Point, type RectLike } from './pointer';

export type DropPlacement = 'before' | 'after';

export function placementAtPoint(point: Point, rect: RectLike): DropPlacement {
  const midpoint = rect.top + rectHeight(rect) / 2;
  return point.y > midpoint ? 'after' : 'before';
}
