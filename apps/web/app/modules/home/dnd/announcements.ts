import type { Active, Announcements, Over } from '@dnd-kit/core';

function activeTitle(active: Active): string {
  const data = active.data.current as { title?: unknown } | undefined;
  return typeof data?.title === 'string' && data.title.trim()
    ? data.title.trim()
    : 'item';
}

function overLabel(over: Over | null): string | null {
  if (!over) return null;
  const data = over.data.current as { label?: unknown } | undefined;
  return typeof data?.label === 'string' && data.label.trim()
    ? data.label.trim()
    : null;
}

export function createAgendaAnnouncements(): Announcements {
  return {
    onDragStart: ({ active }) => `Picked up ${activeTitle(active)}.`,
    onDragOver: ({ active, over }) => {
      const label = overLabel(over);
      return label
        ? `Moved ${activeTitle(active)} over ${label}.`
        : `Moved ${activeTitle(active)} outside a drop target.`;
    },
    onDragEnd: ({ active, over }) => {
      const label = overLabel(over);
      return label
        ? `Dropped ${activeTitle(active)} on ${label}.`
        : `Dropped ${activeTitle(active)} outside a drop target.`;
    },
    onDragCancel: ({ active }) => `Cancelled dragging ${activeTitle(active)}.`,
  };
}

export const AGENDA_DND_ANNOUNCEMENTS = createAgendaAnnouncements();
