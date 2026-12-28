import type { AgendaItemRecord } from '../../../types';
import { agendaItemTitle } from './agenda-item-title';
import type { Point } from './pointer';

export function DragOverlayChip({
  item,
  grabOffset,
}: {
  item: AgendaItemRecord;
  grabOffset: Point;
}) {
  return (
    <div
      className="pointer-events-none absolute w-max max-w-[16rem] cursor-grabbing rounded-lg border border-border bg-background px-2.5 py-1.5 text-sm font-medium text-foreground shadow-xl ring-1 ring-border/60"
      style={{
        left: grabOffset.x,
        top: grabOffset.y,
        transform: 'translate(-50%, -50%)',
        pointerEvents: 'none',
      }}
    >
      <span className="block max-w-[15rem] truncate">
        {agendaItemTitle(item)}
      </span>
    </div>
  );
}
