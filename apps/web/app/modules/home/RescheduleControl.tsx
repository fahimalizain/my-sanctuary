// Move-to-day control for one agenda row (ADR 0004 amendment — reschedule,
// ADR 0007 — bounds / backlog, ADR 0010 — unschedule). Thin adapter over the
// shared AgendaDatePicker: it computes the row's current label (including
// the dated-backlog / warehouse states) and forwards the callbacks.
//
// The presets deliberately shift from `serverToday`, never from the row's own
// date. "Tomorrow" on a row three days out must move it to TOMORROW, not one
// day after the row; and a past row must never offer two buttons that both
// land on today. See `reschedulePresets` for the dedupe rules.

import { AgendaDatePicker } from '@/app/components/AgendaDatePicker';
import type { AgendaItemRecord } from '../../types';
import {
  agendaDateLabel,
  agendaShortDateLabel,
  canMoveToBacklog,
  canUnschedule,
  isInDatedBacklog,
  rescheduleMaxDate,
} from './agenda-helpers';

export interface RescheduleControlProps {
  item: AgendaItemRecord;
  label: string;
  serverToday: string;
  /** The loaded stream's last day, from the default read's `to` — a row dated
   *  past it is in the Backlog's dated stretch (ADR 0007). */
  streamEnd: string;
  /** Shared row action styling (the 24px icon button). */
  triggerClassName: string;
  /** This row's calendar move is the request in flight: the trigger swaps to
   *  a spinner, cannot open, and the popover is forced closed. */
  busy?: boolean;
  /** Another control on the row is in flight: the trigger keeps its calendar
   *  glyph but cannot open. */
  disabled?: boolean;
  onReschedule: (item: AgendaItemRecord, date: string) => void;
  /** Available for task rows only; omitted for occurrences. */
  onMoveToBacklog?: (item: AgendaItemRecord) => void;
  /** Available for task rows only; omitted for occurrences. Offered on a
   *  DATED `PLANNED` row (ADR 0010), never on one already in the warehouse. */
  onUnschedule?: (item: AgendaItemRecord) => void;
}

export function RescheduleControl({
  item,
  label,
  serverToday,
  streamEnd,
  triggerClassName,
  busy = false,
  disabled = false,
  onReschedule,
  onMoveToBacklog,
  onUnschedule,
}: RescheduleControlProps) {
  const maxDate = serverToday ? rescheduleMaxDate(serverToday) : '';
  const currentAbsolute = agendaShortDateLabel(item.local_date, serverToday);
  const currentRelative = agendaDateLabel(item.local_date, serverToday);
  const baseCurrentLabel =
    currentRelative === currentAbsolute
      ? currentAbsolute
      : `${currentRelative} · ${currentAbsolute}`;
  // At/after today+10y is a warehouse sentinel; which warehouse depends on the
  // status (ADR 0010): PLANNED lives in Planned, OPEN in Backlog.
  const beyondDateRange =
    !!serverToday && !!maxDate && item.local_date > maxDate;
  const inDatedBacklog =
    !beyondDateRange && isInDatedBacklog(item.local_date, streamEnd);
  const currentLabel = beyondDateRange
    ? item.task?.status === 'PLANNED'
      ? 'Planned'
      : 'Backlog'
    : `${baseCurrentLabel}${inDatedBacklog ? ' · Backlog' : ''}`;
  const canBacklog = !!onMoveToBacklog && canMoveToBacklog(item, serverToday);
  const canUnscheduleItem = !!onUnschedule && canUnschedule(item, serverToday);
  const openTaskHint = item.task?.status === 'OPEN';

  return (
    <AgendaDatePicker
      label={label}
      currentDate={item.local_date}
      currentLabel={currentLabel}
      today={serverToday}
      triggerClassName={triggerClassName}
      busy={busy}
      disabled={disabled}
      showPlansTaskHint={openTaskHint}
      canBacklog={canBacklog}
      canUnschedule={canUnscheduleItem}
      onSelectDate={(date) => onReschedule(item, date)}
      onMoveToBacklog={
        onMoveToBacklog ? () => onMoveToBacklog(item) : undefined
      }
      onUnschedule={onUnschedule ? () => onUnschedule(item) : undefined}
    />
  );
}
