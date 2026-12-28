import { cn } from '../../../../lib/utils';

export function DropIndicator({ className }: { className?: string }) {
  return (
    <div
      data-drop-indicator
      aria-hidden
      className={cn(
        'pointer-events-none absolute inset-x-2 z-20 h-0.5 rounded-full bg-primary shadow-[0_0_0_1px] shadow-primary/30',
        className,
      )}
    />
  );
}
