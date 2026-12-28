import type { AutoScrollOptions } from '@dnd-kit/core';

export const MOUSE_DND_DISTANCE_PX = 8;
export const TOUCH_DND_DELAY_MS = 250;
export const TOUCH_DND_TOLERANCE_PX = 8;

export const AUTO_SCROLL_EDGE_RATIO = 0.075;
export const AUTO_SCROLL_ACCELERATION = 4;
export const AUTO_SCROLL_INTERVAL_MS = 10;

export const AGENDA_AUTO_SCROLL: AutoScrollOptions = {
  threshold: { x: 0, y: AUTO_SCROLL_EDGE_RATIO },
  acceleration: AUTO_SCROLL_ACCELERATION,
  interval: AUTO_SCROLL_INTERVAL_MS,
};
