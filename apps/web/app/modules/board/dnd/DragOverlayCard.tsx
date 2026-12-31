import type { TaskRecord } from '@/app/types';
import { TaskCard } from '../TaskCard';

export function DragOverlayCard({ task }: { task: TaskRecord }) {
  return (
    <div className="pointer-events-none cursor-grabbing rounded-lg shadow-2xl ring-1 ring-border/60 transition-shadow duration-[180ms]">
      <TaskCard task={task} />
    </div>
  );
}
