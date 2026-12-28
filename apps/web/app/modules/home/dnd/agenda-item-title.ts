import type { AgendaItemRecord } from '../../../types';

export function agendaItemTitle(item: AgendaItemRecord): string {
  if (item.kind === 'occurrence' && item.occurrence) {
    return item.occurrence.resolved_title;
  }
  return item.task?.display_title ?? '';
}
