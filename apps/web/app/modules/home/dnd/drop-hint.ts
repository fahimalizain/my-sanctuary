export type DropHintPlacement = 'before' | 'after' | 'end';

export interface DropHint {
  targetId: string;
  placement: DropHintPlacement;
}

type Listener = () => void;

export interface DropHintStore {
  getSnapshot: () => DropHint | null;
  subscribe: (listener: Listener) => () => void;
  set: (hint: DropHint | null) => void;
  clear: () => void;
}

function sameHint(a: DropHint | null, b: DropHint | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.targetId === b.targetId && a.placement === b.placement;
}

export function createDropHintStore(): DropHintStore {
  let current: DropHint | null = null;
  const listeners = new Set<Listener>();
  return {
    getSnapshot: () => current,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    set: (next) => {
      if (sameHint(current, next)) return;
      current = next;
      for (const listener of listeners) listener();
    },
    clear: () => {
      if (current !== null) {
        current = null;
        for (const listener of listeners) listener();
      }
    },
  };
}
