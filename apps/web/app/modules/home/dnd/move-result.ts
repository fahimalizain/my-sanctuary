import type { AgendaItemRecord } from '../../../types';

export type MoveWriteResult =
  | { item: AgendaItemRecord }
  | { error: string }
  | null;
