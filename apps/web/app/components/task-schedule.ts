import type { TaskRecord, TaskStatus } from '../types';
import { agendaDateLabel } from '../modules/home/agenda-helpers';

export interface TaskScheduleOptions {
  visible: boolean;
  label: string;
  disabledReason: string | null;
  canBacklog: boolean;
  canUnschedule: boolean;
}

function pad(value: number): string {
  return String(value).padStart(2, '0');
}

export function browserCivilToday(): string {
  const now = new Date();
  return `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
}

export function taskScheduleOptions(
  task: TaskRecord,
  today: string,
): TaskScheduleOptions {
  const agenda = task.agenda;
  const label =
    agenda === undefined
      ? ''
      : agenda === null
        ? 'Not scheduled'
        : agenda.undated
          ? task.status === 'OPEN'
            ? 'Backlog'
            : 'Undated'
          : agendaDateLabel(agenda.local_date, today);
  const visible =
    agenda !== undefined &&
    task.status !== 'COMPLETED' &&
    task.status !== 'DISCARDED';
  if (!visible) {
    return {
      visible: false,
      label,
      disabledReason: null,
      canBacklog: false,
      canUnschedule: false,
    };
  }
  if (agenda === null) {
    return {
      visible: true,
      label,
      disabledReason: 'Not on the agenda',
      canBacklog: false,
      canUnschedule: false,
    };
  }
  if (task.status === 'IN_PROGRESS') {
    return {
      visible: true,
      label,
      disabledReason: 'Pause the task to reschedule',
      canBacklog: false,
      canUnschedule: false,
    };
  }
  return {
    visible: true,
    label,
    disabledReason: null,
    canBacklog:
      task.status === 'PLANNED' || (task.status === 'OPEN' && !agenda.undated),
    canUnschedule: task.status === 'PLANNED' && !agenda.undated,
  };
}

export function createScheduleVisible(
  createStatus: TaskStatus | undefined,
): boolean {
  return (
    createStatus === undefined ||
    createStatus === 'OPEN' ||
    createStatus === 'PLANNED' ||
    createStatus === 'WAITING'
  );
}

export function createScheduleTarget(
  createStatus?: TaskStatus,
): 'PLANNED' | 'WAITING' {
  return createStatus === 'WAITING' ? 'WAITING' : 'PLANNED';
}

export function createHighlightedStatus(
  createStatus: TaskStatus,
  hasDate: boolean,
): TaskStatus {
  return hasDate ? createScheduleTarget(createStatus) : createStatus;
}

export function createSchedulePlansTask(
  createStatus: TaskStatus | undefined,
): boolean {
  return createStatus === undefined || createStatus === 'OPEN';
}

export function createScheduleLabel(
  date: string | null,
  today: string,
): string {
  return date ? agendaDateLabel(date, today) : 'Not scheduled';
}
