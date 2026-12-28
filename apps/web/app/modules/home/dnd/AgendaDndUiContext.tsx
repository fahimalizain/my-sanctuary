import {
  createContext,
  useContext,
  useSyncExternalStore,
  type ReactNode,
} from 'react';
import type { DropHint, DropHintStore } from './drop-hint';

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
const nullSnapshot = () => null;

export function useDropHintStore(): DropHintStore | null {
  return useContext(AgendaDndUiContext);
}

export function useDropHint(): DropHint | null {
  const store = useDropHintStore();
  return useSyncExternalStore(
    store ? store.subscribe : noopSubscribe,
    store ? store.getSnapshot : nullSnapshot,
    store ? store.getSnapshot : nullSnapshot,
  );
}

export function useRowDropHint(itemId: string): 'before' | 'after' | null {
  const hint = useDropHint();
  if (!hint || hint.targetId !== itemId) return null;
  return hint.placement === 'end' ? null : hint.placement;
}

export function useDayDropHintEnd(dayElementId: string): boolean {
  const hint = useDropHint();
  return hint?.targetId === dayElementId && hint.placement === 'end';
}
