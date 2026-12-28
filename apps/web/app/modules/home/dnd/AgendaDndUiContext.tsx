import {
  createContext,
  useCallback,
  useContext,
  useSyncExternalStore,
  type ReactNode,
} from 'react';
import type { DropHintStore } from './drop-hint';

const AgendaDndUiContext = createContext<DropHintStore | null>(null);

export function AgendaDndUiProvider({
  dropHintStore,
  children,
}: {
  dropHintStore: DropHintStore;
  children: ReactNode;
}) {
  return (
    <AgendaDndUiContext.Provider value={dropHintStore}>
      {children}
    </AgendaDndUiContext.Provider>
  );
}

const noopSubscribe = () => () => {};

function useDropHintStore(): DropHintStore | null {
  return useContext(AgendaDndUiContext);
}

export function useRowDropHint(itemId: string): 'before' | 'after' | null {
  const store = useDropHintStore();
  const getSnapshot = useCallback((): 'before' | 'after' | null => {
    const hint = store?.getSnapshot() ?? null;
    if (!hint || hint.targetId !== itemId) return null;
    return hint.placement === 'end' ? null : hint.placement;
  }, [store, itemId]);
  return useSyncExternalStore(
    store ? store.subscribe : noopSubscribe,
    getSnapshot,
    getSnapshot,
  );
}

export function useDayDropHintEnd(dayElementId: string): boolean {
  const store = useDropHintStore();
  const getSnapshot = useCallback((): boolean => {
    const hint = store?.getSnapshot() ?? null;
    return hint?.targetId === dayElementId && hint.placement === 'end';
  }, [store, dayElementId]);
  return useSyncExternalStore(
    store ? store.subscribe : noopSubscribe,
    getSnapshot,
    getSnapshot,
  );
}
