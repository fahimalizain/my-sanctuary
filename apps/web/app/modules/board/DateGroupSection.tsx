import { useDndContext, useDroppable } from '@dnd-kit/core';
import {
  SortableContext,
  verticalListSortingStrategy,
} from '@dnd-kit/sortable';
import { useMemo, type ReactNode } from 'react';
import { cn } from '@/lib/utils';
import type { TaskRecord } from '@/app/types';
import { agendaDateLabel } from '../home/agenda-helpers';
import { planDateGroupSlots } from './dated-column';
import type { DateGroup } from './dated-column';
import { SortableTaskCard, TaskCard } from './TaskCard';

/** One date group inside a dated Board column (ADR 0014, ADR 0017): a sticky
 *  day header, then a droppable body holding that day's `agenda_sort_order`
 *  pile. The WHOLE section (header + body + the padding that replaces the
 *  column's inter-group gap) is the droppable (`group.id`), so a drop on a
 *  header or a gap still targets that day and can never fall through to the
 *  column body.
 *
 *  While a drag hovers the group, the page paints the dragged card as a dashed
 *  placeholder at `previewIndex` (clamped to the visible pile) instead of
 *  splicing it into the flat column preview — the grouped render owns the
 *  visible order. The lifted card itself is hidden here (its committed group
 *  stays mounted, so even a single-card day keeps its droppable body); an
 *  empty visible pile keeps a minimum height and still accepts a drop. */
export function DateGroupSection({
  group,
  tasks,
  today,
  previewIndex,
  draggingTaskId,
  draggingTask,
  movingIds,
  onEditTask,
  onToggleFocus,
  focusDisabled,
}: {
  group: DateGroup;
  /** The group's displayed tasks, resolved from `group.taskIds`. */
  tasks: TaskRecord[];
  /** Server-computed civil today, for the day label. */
  today: string;
  /** The page's placeholder index when the dragover targets THIS group. */
  previewIndex: number | null;
  draggingTaskId: string | null;
  draggingTask: TaskRecord | null;
  movingIds: Set<string>;
  onEditTask: (task: TaskRecord) => void;
  onToggleFocus?: (task: TaskRecord) => void;
  focusDisabled?: boolean;
}) {
  const { setNodeRef, isOver } = useDroppable({
    id: group.id,
    data: { type: 'date-group', groupId: group.id },
  });
  const slots = planDateGroupSlots({
    group,
    draggingTaskId,
    previewIndex,
  });
  const visibleTaskIds = slots
    .filter((slot) => slot.kind === 'task')
    .map((slot) => slot.taskId);
  // `isOver` only wins when the group BODY is the collision; hovering one of
  // its cards must still light the group, like the flat column's ring.
  const { over } = useDndContext();
  const overThisGroup =
    isOver || (over != null && visibleTaskIds.includes(String(over.id)));

  const byId = useMemo(
    () => new Map(tasks.map((task) => [task.id, task])),
    [tasks],
  );

  const cards: ReactNode[] = slots.map((slot) => {
    if (slot.kind === 'placeholder') {
      return (
        <div key="date-group-placeholder" aria-hidden className="relative">
          {draggingTask ? (
            <div className="invisible">
              <TaskCard task={draggingTask} />
            </div>
          ) : (
            <div className="h-12" />
          )}
          <div className="pointer-events-none absolute inset-0 rounded-lg border-2 border-dashed border-primary/50 bg-primary/5" />
        </div>
      );
    }
    const task =
      byId.get(slot.taskId) ??
      (draggingTask?.id === slot.taskId ? draggingTask : undefined);
    if (!task) return null;
    if (slot.kind === 'ghost') {
      return (
        <div
          key={`date-group-ghost-${slot.taskId}`}
          aria-hidden
          className="pointer-events-none opacity-30"
        >
          <TaskCard task={task} />
        </div>
      );
    }
    return (
      <SortableTaskCard
        key={task.id}
        task={task}
        columnStatus={group.status}
        onEdit={onEditTask}
        onToggleFocus={onToggleFocus}
        focusDisabled={focusDisabled}
        disabled={movingIds.has(task.id)}
      />
    );
  });

  return (
    <section
      ref={setNodeRef}
      data-date-group={group.key}
      className={cn(
        'rounded-lg pb-2 transition-colors',
        overThisGroup && 'bg-muted/40 ring-2 ring-primary/20',
      )}
    >
      <header className="sticky top-0 z-10 flex items-center justify-between gap-2 border-b border-border/60 bg-card/95 px-2 py-2 backdrop-blur">
        <h4 className="min-w-0 truncate font-heading text-xs font-semibold text-foreground">
          {group.undated ? 'Undated' : agendaDateLabel(group.date ?? '', today)}
        </h4>
        <span
          className="flex-shrink-0 rounded-full bg-muted px-2 py-0.5 text-xs font-medium text-muted-foreground"
          aria-label={`${visibleTaskIds.length} tasks`}
        >
          {visibleTaskIds.length}
        </span>
      </header>
      <div className="min-h-10 rounded-lg p-1">
        {group.undated && slots.length === 0 && (
          <p className="px-1 py-1.5 text-sm italic text-muted-foreground/70">
            Nothing undated — drop here
          </p>
        )}
        {group.status === 'WAITING' &&
          group.date === today &&
          slots.length === 0 && (
            <p className="px-1 py-1.5 text-sm italic text-muted-foreground/70">
              Nothing for today — drop here
            </p>
          )}
        <SortableContext
          items={visibleTaskIds}
          strategy={verticalListSortingStrategy}
        >
          <div className="space-y-2">{cards}</div>
        </SortableContext>
      </div>
    </section>
  );
}
