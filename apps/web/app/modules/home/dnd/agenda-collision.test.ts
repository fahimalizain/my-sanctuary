import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { CollisionDetection } from '@dnd-kit/core';
import {
  agendaCollisionDetection,
  agendaPointerTarget,
} from './agenda-collision';

type CollisionArgs = Parameters<CollisionDetection>[0];

interface Rect {
  left: number;
  top: number;
  right: number;
  bottom: number;
  width: number;
  height: number;
}

function rect(left: number, top: number, width: number, height: number): Rect {
  return {
    left,
    top,
    right: left + width,
    bottom: top + height,
    width,
    height,
  };
}

function scroller(left = 0, top = 0, width = 100, height = 200): HTMLElement {
  return {
    getBoundingClientRect: () => rect(left, top, width, height),
  } as unknown as HTMLElement;
}

const STREAM = scroller();

function droppable(
  id: string,
  data: Record<string, unknown>,
  liveRect?: Rect,
  nodeOverride?: unknown,
) {
  return {
    id,
    data: { current: data },
    node: {
      current:
        nodeOverride ??
        (liveRect ? { getBoundingClientRect: () => liveRect } : null),
    },
  } as unknown as CollisionArgs['droppableContainers'][number];
}

function collisionArgs(
  containers: ReturnType<typeof droppable>[],
  point: { x: number; y: number } | null,
): CollisionArgs {
  return {
    active: { id: 'dragged' } as CollisionArgs['active'],
    collisionRect: rect((point?.x ?? 0) - 5, (point?.y ?? 0) - 5, 10, 10),
    droppableRects: new Map(
      containers
        .filter((container) => container.node.current)
        .map((container) => [
          container.id,
          (
            container.node.current as { getBoundingClientRect: () => Rect }
          ).getBoundingClientRect(),
        ]),
    ) as unknown as CollisionArgs['droppableRects'],
    droppableContainers: containers,
    pointerCoordinates: point,
  };
}

test('agenda collision: the empty waiting strip wins only under the pointer', () => {
  const make = (y: number, withWaiting = true) => {
    const containers = [
      ...(withWaiting
        ? [
            droppable(
              'waiting',
              { kind: 'waiting', waiting: true, empty: true },
              rect(0, 0, 100, 40),
            ),
          ]
        : []),
      droppable(
        'day-a',
        { kind: 'day', day: '2026-08-23' },
        rect(0, 40, 100, 48),
      ),
    ];
    return collisionArgs(containers, { x: 50, y });
  };
  const target = (args: CollisionArgs) =>
    agendaPointerTarget(args, STREAM)?.toString() ?? null;
  assert.equal(target(make(20)), 'waiting');
  assert.equal(target(make(41)), 'day-a');
  assert.equal(target(make(80)), 'day-a');
  assert.equal(target(make(80, false)), 'day-a');
});

test('agenda collision: waiting targets are pointer-only even when populated', () => {
  const containers = [
    droppable(
      'waiting',
      { kind: 'waiting', waiting: true, empty: false },
      rect(0, 0, 100, 40),
    ),
    droppable(
      'waiting-row',
      { kind: 'row', day: '2026-08-23' },
      rect(0, 8, 100, 24),
    ),
    droppable(
      'day-a',
      { kind: 'day', day: '2026-08-23' },
      rect(0, 40, 100, 60),
    ),
  ];
  const target = (y: number) =>
    agendaPointerTarget(
      collisionArgs(containers, { x: 50, y }),
      STREAM,
    )?.toString() ?? null;
  assert.equal(target(20), 'waiting-row');
  assert.equal(target(50), 'day-a');
});

test('agenda collision: a Waiting target clipped out of the stream is not a target', () => {
  const containers = [
    droppable(
      'waiting',
      { kind: 'waiting', waiting: true, empty: true },
      rect(0, 0, 100, 40),
    ),
    droppable(
      'day-a',
      { kind: 'day', day: '2026-08-23' },
      rect(0, 40, 100, 48),
    ),
  ];
  const args = collisionArgs(containers, { x: 50, y: 20 });
  assert.equal(
    agendaPointerTarget(args, scroller(0, 100, 100, 100)) ?? null,
    null,
  );
});

test('agenda collision: outside the stream visible box there is no target', () => {
  const containers = [
    droppable(
      'day-a',
      { kind: 'day', day: '2026-08-23' },
      rect(0, 40, 100, 48),
    ),
  ];
  for (const point of [
    { x: 150, y: 50 },
    { x: -5, y: 50 },
    { x: 50, y: 300 },
  ]) {
    const args = collisionArgs(containers, point);
    assert.equal(agendaPointerTarget(args, STREAM), null);
    assert.deepEqual(
      agendaCollisionDetection(args, { streamScroller: STREAM }),
      [],
    );
  }
});

test('agenda collision: warehouse header targets the section, its rows target rows', () => {
  const containers = [
    droppable('planned', { kind: 'warehouse' }, rect(0, 100, 100, 80)),
    droppable('p1', { kind: 'row', day: '2076-01-01' }, rect(0, 130, 100, 20)),
    droppable('p2', { kind: 'row', day: '2076-01-01' }, rect(0, 154, 100, 20)),
    droppable('backlog', { kind: 'warehouse' }, rect(0, 180, 100, 20)),
  ];
  const target = (x: number, y: number) =>
    agendaPointerTarget(
      collisionArgs(containers, { x, y }),
      STREAM,
    )?.toString() ?? null;
  assert.equal(target(50, 110), 'planned');
  assert.equal(target(50, 140), 'p1');
  assert.equal(target(50, 190), 'backlog');
});

test('agenda collision: a day pile gap/top padding resolves to the nearest row', () => {
  const containers = [
    droppable(
      'day-a',
      { kind: 'day', day: '2026-08-23' },
      rect(0, 40, 100, 100),
    ),
    droppable('r1', { kind: 'row', day: '2026-08-23' }, rect(0, 48, 100, 20)),
    droppable('r2', { kind: 'row', day: '2026-08-23' }, rect(0, 72, 100, 20)),
  ];
  const target = (y: number) =>
    agendaPointerTarget(
      collisionArgs(containers, { x: 50, y }),
      STREAM,
    )?.toString() ?? null;
  assert.equal(target(44), 'r1');
  assert.equal(target(60), 'r1');
  assert.equal(target(71), 'r2');
  assert.equal(target(120), 'r2');
});

test('agenda collision: a day header droppable targets its day', () => {
  const containers = [
    droppable(
      'day-header-2026-08-23',
      { kind: 'day-header', day: '2026-08-23' },
      rect(0, 0, 100, 30),
    ),
    droppable(
      'day-a',
      { kind: 'day', day: '2026-08-23' },
      rect(0, 30, 100, 100),
    ),
    droppable('r1', { kind: 'row', day: '2026-08-23' }, rect(0, 40, 100, 20)),
  ];
  assert.equal(
    agendaPointerTarget(
      collisionArgs(containers, { x: 50, y: 15 }),
      STREAM,
    )?.toString(),
    'day-a',
  );
  assert.equal(
    agendaPointerTarget(
      collisionArgs(containers, { x: 50, y: 50 }),
      STREAM,
    )?.toString(),
    'r1',
  );
});

test('agenda collision: day header uses its live rect, not a stale measured rect', () => {
  const makeArgs = (liveHeaderTop: number, staleHeaderTop: number) => {
    const containers = [
      droppable(
        'day-header-2026-08-23',
        { kind: 'day-header', day: '2026-08-23' },
        rect(0, liveHeaderTop, 100, 30),
      ),
      droppable(
        'day-a',
        { kind: 'day', day: '2026-08-23' },
        rect(0, 40, 100, 100),
      ),
      droppable('r1', { kind: 'row', day: '2026-08-23' }, rect(0, 45, 100, 20)),
    ];
    const args = collisionArgs(containers, { x: 50, y: 20 });
    args.droppableRects = new Map([
      ['day-a', rect(0, 40, 100, 100)],
      ['day-header-2026-08-23', rect(0, staleHeaderTop, 100, 30)],
      ['r1', rect(0, 45, 100, 20)],
    ]) as unknown as CollisionArgs['droppableRects'];
    return args;
  };
  // Live header is stuck at the top; the measured rect was shifted down.
  assert.equal(
    agendaPointerTarget(makeArgs(10, 180), STREAM)?.toString(),
    'day-a',
  );
  // Stale measured rect says top, but the live header has scrolled away.
  assert.equal(agendaPointerTarget(makeArgs(180, 10), STREAM) ?? null, null);
});

test('agenda collision: canDropOn filters rejected targets', () => {
  const containers = [
    droppable('planned', { kind: 'warehouse' }, rect(0, 40, 100, 20)),
  ];
  const args = collisionArgs(containers, { x: 50, y: 50 });
  assert.deepEqual(
    agendaCollisionDetection(args, {
      streamScroller: STREAM,
      canDropOn: () => false,
    }),
    [],
  );
  assert.deepEqual(
    agendaCollisionDetection(args, {
      streamScroller: STREAM,
      canDropOn: () => true,
    }),
    [{ id: 'planned' }],
  );
});

test('agenda collision: null pointer falls back to closest centre without Waiting', () => {
  const containers = [
    droppable(
      'waiting',
      { kind: 'waiting', waiting: true, empty: true },
      rect(0, 0, 100, 40),
    ),
    droppable(
      'day-a',
      { kind: 'day', day: '2026-08-23' },
      rect(0, 40, 100, 48),
    ),
  ];
  assert.equal(
    agendaPointerTarget(collisionArgs(containers, null), STREAM)?.toString(),
    'day-a',
  );
});
