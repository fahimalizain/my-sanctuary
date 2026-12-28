import { useOptimisticAgendaWrite } from './moves/useOptimisticAgendaWrite';
import { useDatedMoves } from './moves/useDatedMoves';
import { useWaitingMoves } from './moves/useWaitingMoves';
import { useWarehouseMoves } from './moves/useWarehouseMoves';
import type { UseAgendaMovesArgs } from './moves/useOptimisticAgendaWrite';

export type { UseAgendaMovesArgs } from './moves/useOptimisticAgendaWrite';

export function useAgendaMoves(args: UseAgendaMovesArgs) {
  const write = useOptimisticAgendaWrite(args);
  const dated = useDatedMoves(args, write);
  const waiting = useWaitingMoves(args, write);
  const warehouse = useWarehouseMoves(args, write);
  return {
    ...dated,
    ...waiting,
    ...warehouse,
  };
}
