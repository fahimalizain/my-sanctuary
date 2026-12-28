import type { TaskRecord } from '../types';
import type { ClassifyStatus } from '../hooks/useTitleClassification';

export type PersistTitleDecision =
  | { kind: 'verbatim'; title: string }
  | { kind: 'matched'; title: string }
  | { kind: 'classify' };

export function isTitleValidated(
  validatedTitle: string | null,
  title: string,
): boolean {
  return validatedTitle !== null && validatedTitle.trim() === title.trim();
}

export function persistTitleForSave({
  isEditing,
  task,
  title,
  lockId,
  classifyStatus,
}: {
  isEditing: boolean;
  task?: TaskRecord;
  title: string;
  lockId: string | null;
  classifyStatus: ClassifyStatus;
}): PersistTitleDecision {
  if (isEditing && task) {
    const originalLock = task.category.is_untracked ? null : task.category.id;
    if (title.trim() === task.display_title.trim() && lockId === originalLock) {
      return { kind: 'verbatim', title: task.title };
    }
  }
  if (
    classifyStatus.state === 'matched' &&
    (lockId === null || classifyStatus.category.id === lockId)
  ) {
    const trimmed = title.trim();
    if (
      trimmed === classifyStatus.displayTitle.trim() ||
      trimmed === classifyStatus.persistTitle.trim()
    ) {
      return { kind: 'matched', title: classifyStatus.persistTitle };
    }
  }
  return { kind: 'classify' };
}
