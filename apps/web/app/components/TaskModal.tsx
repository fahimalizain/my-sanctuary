import { useEffect, useState } from 'react';
import {
  CalendarDays,
  ChevronDown,
  Clock,
  Flag,
  Gauge,
  Loader2,
  Pin,
} from 'lucide-react';
import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from '@/components/ui/dialog';
import { AgendaDatePicker } from './AgendaDatePicker';
import { CategoryPicker } from './CategoryPicker';
import {
  browserCivilToday,
  createHighlightedStatus,
  createScheduleLabel,
  createSchedulePlansTask,
  createScheduleVisible,
  taskScheduleOptions,
} from './task-schedule';
import { isTitleValidated, persistTitleForSave } from './task-title-gate';
import {
  useTitleClassification,
  type ClassifyStatus,
} from '@/app/hooks/useTitleClassification';
import { classifyTask } from '@/lib/api';
import { cn } from '@/lib/utils';
import { useListsQuery } from '@/app/queries/lists';
import { useCategoriesQuery } from '@/app/queries/categories';
import {
  TASK_PRIORITIES,
  TASK_PRIORITY_LABELS,
  type ClassifyResponse,
  type RescheduleAgendaItemInput,
  type TaskCategorySummary,
  type TaskDifficulty,
  type TaskPriority,
  type TaskRecord,
  type TaskStatus,
} from '@/app/types';

interface TaskFormValues {
  title: string;
  description: string;
  durationMinutes: number;
  priority: TaskPriority;
  difficulty: TaskDifficulty;
  date?: string;
}

interface TaskModalProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Reserved — create is page-level now (no category anchor), so callers
   *  never pass this and the component does not use it. Kept on the type so
   *  code that still passes it compiles. The server files new tasks by
   *  title match. */
  category?: TaskCategorySummary;
  /** The task being edited (undefined = create). */
  task?: TaskRecord;
  /** Create-mode destination column. When set (and `task` is undefined),
   *  Status pills render locked to this value. Omitted = today's create
   *  (Lists page: no pills). */
  createStatus?: TaskStatus;
  /** Persists the form. Return an error message to show on the form (e.g.
   *  the server's "title does not match a category"), or null to close. */
  onSubmit: (values: TaskFormValues) => Promise<string | null>;
  /** Deletes the task (edit mode only). Return an error or null to close. */
  onDelete?: (taskId: string) => Promise<string | null>;
  /** Immediate status change (edit only). Return an error string to show on
   *  the form, or null on success. A pill to IN_PROGRESS is a plain `/move`
   *  that starts the card even while other tasks run (a column, not a
   *  singleton lock). sort_order is omitted — no drop: the server applies
   *  the column default. When omitted, Status renders read-only. */
  onMove?: (taskId: string, status: TaskStatus) => Promise<string | null>;
  /** Immediate focus toggle (edit only, IN_PROGRESS only). Same contract as
   *  onMove: the board owns the optimistic paint, revert and banner, and
   *  returns an error string (null on success). Only shown when the edited
   *  task is IN_PROGRESS — ListsPage omits it, so that modal never renders
   *  the control. */
  onToggleFocus?: (task: TaskRecord) => Promise<string | null>;
  /** Immediate agenda date change (edit only). Return an error string to show
   *  on the form, or null on success. When omitted, Scheduled renders
   *  read-only. */
  onReschedule?: (
    task: TaskRecord,
    input: RescheduleAgendaItemInput,
  ) => Promise<string | null>;
  /** The server's civil today for the date picker floor; falls back to the
   *  browser's local date. */
  serverToday?: string;
}

const difficultyConfig: Record<TaskDifficulty, { label: string }> = {
  easy: { label: 'Easy' },
  medium: { label: 'Medium' },
  hard: { label: 'Hard' },
};

const SCHEDULED_TRIGGER_CLASS =
  'flex w-full items-center justify-between gap-2 rounded-xl border border-input bg-background px-4 py-3 text-left text-sm font-medium text-foreground transition-all hover:border-primary/30 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/20 disabled:cursor-not-allowed disabled:opacity-50';

// The board columns (ADR 0002 § Status model, ADR 0011 adds Waiting) —
// friendly labels, never the raw OPEN/COMPLETED values, in the user-facing
// pills.
const statusConfig: Record<TaskStatus, { label: string }> = {
  OPEN: { label: 'Backlog' },
  PLANNED: { label: 'Planned' },
  IN_PROGRESS: { label: 'In Progress' },
  WAITING: { label: 'Waiting' },
  COMPLETED: { label: 'Done' },
  DISCARDED: { label: 'Discarded' },
};

/** One-shot classify for Save: `GET /api/tasks/classify?title=&category_id=`.
 *  Returns null on any HTTP/network failure (callers surface their own
 *  message). */
async function classifyOnce(
  text: string,
  lock: string | null,
): Promise<ClassifyResponse | null> {
  try {
    return await classifyTask(text, lock);
  } catch {
    return null;
  }
}

export function TaskModal({
  open,
  onOpenChange,
  task,
  createStatus,
  onSubmit,
  onDelete,
  onMove,
  onToggleFocus,
  onReschedule,
  serverToday,
}: TaskModalProps) {
  const isEditing = !!task;
  // (Re)initialize the form when the dialog opens or the target task id
  // changes — never on a new `task` object with the same id, or a /move
  // merge (parent sets a fresh record with the new status) would clobber
  // unsaved edits. The status pills read `task.status` from props directly,
  // so they still follow the merged record.
  useEffect(() => {
    if (!open) {
      // Parent closed the modal — reset the ad-hoc classify state.
      setClassifyTitle(null);
      setLockId(null);
      setValidatedTitle(null);
      setSettledClassify(null);
      return;
    }
    // The visible hole: create starts empty; edit opens with the computed
    // `display_title` (the split-off hole), never the stored full title.
    setTitle(task?.display_title || '');
    setDescription(task?.description || '');
    setPriority(task?.priority || 'medium');
    setDifficulty(task?.difficulty || 'easy');
    setDuration(String(task?.duration_minutes || 15));
    setCreateDate(null);
    setFormError(null);
    if (task) {
      const tracked = !task.category.is_untracked;
      setValidatedTitle(tracked ? task.display_title : null);
      // A tracked edit locks to its computed category; untracked has no lock.
      const lock = tracked ? task.category.id : null;
      setLockId(lock);
      // Edit-open identity (critical): the FIRST classify sends the stored
      // FULL `task.title`, not the hole — classifying the hole would fill it
      // and can canonicalize the affixes (e.g. "… | SpicyHome" → "Spicy Home").
      setClassifyTitle(task.title);
    } else {
      setValidatedTitle(null);
      setLockId(null);
      setClassifyTitle(null);
    }
  }, [open, task?.id]);

  // The modal shares the picker data with the query cache: lists fetch on
  // first open, and categories are seed-gated on lists success (the same
  // rule as CategoriesPage — GET /api/lists seeds the taxonomy, so a
  // parallel fetch could return [] on first paint). The cache means a
  // re-open within staleTime does not refetch — intended. On failure the
  // picker just sees [] (same degrade as the old Promise.all).
  const listsQuery = useListsQuery({ enabled: open });
  const categoriesQuery = useCategoriesQuery({
    enabled: open && listsQuery.isSuccess,
  });
  const lists = listsQuery.data?.lists ?? [];
  const categories = categoriesQuery.data?.categories ?? [];

  const [title, setTitle] = useState('');
  const [description, setDescription] = useState('');
  const [priority, setPriority] = useState<TaskPriority>('medium');
  const [difficulty, setDifficulty] = useState<TaskDifficulty>('easy');
  const [duration, setDuration] = useState('15');
  const [createDate, setCreateDate] = useState<string | null>(null);
  const [formError, setFormError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  // A /move is in flight — pills and Save/Delete are disabled.
  const [movingStatus, setMovingStatus] = useState(false);
  // A focus toggle is in flight — the Focus/Unfocus pill is disabled.
  const [focusPending, setFocusPending] = useState(false);
  const [rescheduling, setRescheduling] = useState(false);

  // The category lock: an explicit user pick. Passed as `category_id` to
  // classify, so a locked title persists its affixes (e.g. "Work | SpicyHome")
  // and a locked empty title is a legal classify. `null` = unlocked: classify
  // runs title-only.
  const [lockId, setLockId] = useState<string | null>(null);
  // The title snapshot the classify-hook fires on: set on blur (the hole),
  // on edit-open (the stored full title), and on lock change (the hole).
  const [classifyTitle, setClassifyTitle] = useState<string | null>(null);
  const [validatedTitle, setValidatedTitle] = useState<string | null>(null);
  const [settledClassify, setSettledClassify] = useState<ClassifyStatus | null>(
    null,
  );
  const [blurNonce, setBlurNonce] = useState(0);

  // Blur-preview of where the title will be filed (GET /api/tasks/classify).
  // Advisory only — the server stays the authority on Save. resetKey changes
  // on open/close and task.id, so the hook self-resets there. Only the
  // explicit lock is sent — autofill (a classify match without a lock) must
  // NOT send `category_id`, or it would lock the task and freeze the chrome.
  const classifyStatus: ClassifyStatus = useTitleClassification({
    title,
    classifyTitle,
    categoryId: lockId,
    initialTitle: isEditing ? task!.title : undefined,
    active: open,
    resetKey: `${open}:${task?.id ?? 'new'}`,
    blurNonce,
  });

  useEffect(() => {
    if (!open) return;
    if (classifyStatus.state === 'matched') {
      setValidatedTitle(classifyStatus.displayTitle);
    } else if (
      classifyStatus.state === 'nomatch' ||
      classifyStatus.state === 'conflict'
    ) {
      setValidatedTitle(null);
    }
  }, [open, classifyStatus]);

  useEffect(() => {
    if (classifyStatus.state !== 'loading') {
      setSettledClassify(classifyStatus);
    }
  }, [classifyStatus]);

  const displayClassify: ClassifyStatus =
    classifyStatus.state === 'loading' && settledClassify
      ? settledClassify
      : classifyStatus;
  const titleValidated = isTitleValidated(validatedTitle, title);

  // Snap-to-hole: after an unlocked classify match carries chrome, collapse
  // the input's full typed string down to the server's `display_title` (e.g.
  // "S | SpicyHome" → "S") — otherwise the chrome paints "| SpicyHome" while
  // the input still holds the full string, and the user sees the suffix twice.
  // Locking the match keeps the result on screen: an unlocked re-classify of
  // just the hole would miss and wipe the chrome. `classifyTitle` stays the
  // full blurred string — the lock change re-fires classify with it, which
  // resolves as identity, so the persisted spelling is preserved as typed.
  // Only snap while the visible title is still the persist string — never
  // after the user typed past the result, and never when there is no chrome.
  useEffect(() => {
    if (
      classifyStatus.state !== 'matched' ||
      lockId !== null ||
      (classifyStatus.prefix === '' && classifyStatus.suffix === '') ||
      title.trim() !== classifyStatus.persistTitle.trim() ||
      title.trim() === classifyStatus.displayTitle.trim()
    ) {
      return;
    }
    const snapped = classifyStatus.displayTitle;
    const lock = classifyStatus.category.id;
    setTitle(snapped);
    setLockId(lock);
    setValidatedTitle(snapped);
  }, [classifyStatus, lockId, title]);

  // What the picker shows vs. what the API gets: the explicit lock always
  // wins; when unlocked (picker "No category"), a unique classify match still
  // shows in the combobox as a type-first autofill. It is never sent as
  // `category_id` (only `lockId` is).
  const pickerSelectedId =
    lockId ??
    (displayClassify.state === 'matched' ? displayClassify.category.id : null);

  /** The chrome (prefix/suffix) around the hole from the latest classify.
   *  Loading/idle carry none; matched/nomatch/conflict all carry the affixes
   *  the server reported (a locked category previews them even on nomatch). */
  const chrome: { prefix: string; suffix: string } =
    displayClassify.state === 'matched'
      ? displayClassify
      : displayClassify.state === 'nomatch'
        ? displayClassify
        : displayClassify.state === 'conflict'
          ? displayClassify
          : { prefix: '', suffix: '' };

  // The "Files to ● X" hint target: a lock always names its category; an
  // unlocked match names the classify result.
  const lockedCategory = lockId
    ? (categories.find((entry) => entry.id === lockId) ?? null)
    : null;
  const hintCategory =
    lockedCategory ??
    (displayClassify.state === 'matched' ? displayClassify.category : null);
  // A changed lock in edit mode reads as a refile (the target differs from
  // the stored one); otherwise it files into the target.
  const willRefile =
    isEditing && hintCategory !== null && hintCategory.id !== task!.category.id;

  /** Persists the form via `onSubmit`. */
  const submitForm = async () => {
    setSaving(true);
    setFormError(null);

    // Resolve the title to persist: use the latest classify's persist_title
    // when it corresponds to the current input+lock AND — with a lock set —
    // the matched result is for that same lock; otherwise await one classify
    // and POST its persist_title. Never send the raw hole. The lock check is
    // the real fix: selecting a category only fires a classify inside an
    // effect (after paint), so until it settles the cached result is stale
    // for the new lock — reusing it would persist the PREVIOUS lock's title
    // (e.g. "Work" instead of "Work | SpicyHome").
    const decision = persistTitleForSave({
      isEditing,
      task,
      title,
      lockId,
      classifyStatus: displayClassify,
    });
    let persistTitle: string;
    if (decision.kind !== 'classify') {
      persistTitle = decision.title;
    } else {
      // The user typed (or changed the lock) since the last classify, or the
      // state is idle (create without a blur, or a degraded preview) — verify
      // right before persisting.
      const fresh = await classifyOnce(title, lockId);
      if (fresh && 'Matched' in fresh) {
        persistTitle = fresh.Matched.persist_title;
      } else if (fresh && 'Untracked' in fresh && fresh.Untracked.conflict) {
        setSaving(false);
        setFormError(
          `Title matches ${fresh.Untracked.categories
            .map((entry) => entry.title)
            .join(', ')
            .replace(/, ([^,]*)$/, ' and $1')} — be more specific`,
        );
        return;
      } else {
        setSaving(false);
        setFormError(
          'Title does not match a category — pick a category or retitle',
        );
        return;
      }
    }

    const error = await onSubmit({
      title: persistTitle,
      description,
      durationMinutes: parseInt(duration, 10) || 15,
      priority,
      difficulty,
      date: isEditing ? undefined : (createDate ?? undefined),
    });
    setSaving(false);
    if (error) {
      setFormError(error);
      return;
    }
    onOpenChange(false);
  };

  const handleSave = async () => {
    await submitForm();
  };

  /** Picker change: the picked category becomes the lock and fires a classify
   *  of the CURRENT hole (empty input + lock is allowed). `null` unlocks. */
  const handleSelectCategory = (id: string | null) => {
    if (id === lockId) return;
    setClassifyTitle(title);
    setLockId(id);
    setValidatedTitle(null);
  };

  const handleTitleBlur = () => {
    setClassifyTitle(title);
    setBlurNonce((n) => n + 1);
  };

  const handleDelete = async () => {
    if (!task) return;
    setSaving(true);
    setFormError(null);
    const error = (await onDelete?.(task.id)) ?? null;
    setSaving(false);
    if (error) {
      setFormError(error);
      return;
    }
    onOpenChange(false);
  };

  /** Runs an immediate status change (edit only, like a drop — Save never
   *  carries status). The parent merges the response into `task` so the
   *  selected pill follows the server; on error the message lands in
   *  `formError` and the modal stays open. */
  const runMove = async (dest: TaskStatus) => {
    if (!task || !onMove || movingStatus || rescheduling) return;
    setMovingStatus(true);
    setFormError(null);
    const error = await onMove(task.id, dest);
    setMovingStatus(false);
    if (error) setFormError(error);
  };

  /** Runs a focus toggle (edit + IN_PROGRESS only, like the status pills).
   *  The parent merges the server rows into `task` so the pill follows; on
   *  error the message lands in `formError` and the modal stays open. */
  const runToggleFocus = async () => {
    if (!task || !onToggleFocus || focusPending || movingStatus || rescheduling)
      return;
    setFocusPending(true);
    setFormError(null);
    const error = await onToggleFocus(task);
    setFocusPending(false);
    if (error) setFormError(error);
  };

  const runReschedule = async (input: RescheduleAgendaItemInput) => {
    if (
      !task ||
      !onReschedule ||
      rescheduling ||
      movingStatus ||
      saving ||
      focusPending
    ) {
      return;
    }
    setRescheduling(true);
    setFormError(null);
    const error = await onReschedule(task, input);
    setRescheduling(false);
    if (error) setFormError(error);
  };

  const handleStatusClick = (dest: TaskStatus) => {
    if (!task || !onMove || movingStatus || rescheduling) return;
    if (task.status === dest) return; // tapping the current status is a no-op
    // A pill to In Progress is a plain `/move` — it starts the card even
    // while other tasks already run (IN_PROGRESS is a column, not a
    // singleton lock).
    void runMove(dest);
  };

  const scheduleToday = serverToday || browserCivilToday();
  const schedule = task ? taskScheduleOptions(task, scheduleToday) : null;
  const showCreateSchedule = !isEditing && createScheduleVisible(createStatus);
  const createDisplayStatus = createStatus
    ? createHighlightedStatus(createStatus, createDate !== null)
    : undefined;

  return (
    <>
      <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent className="flex max-h-[90dvh] flex-col gap-0 overflow-hidden p-0 sm:max-w-[480px] bg-card border-border">
          {/* Header accent bar — edit mode uses the task's computed category
            color; create has no category anchor (no color is fine) */}
          <div
            className="h-2 shrink-0"
            style={{
              backgroundColor: isEditing ? task!.category.color : undefined,
            }}
          />

          <DialogHeader className="shrink-0 px-6 pt-6 pb-4">
            <DialogTitle className="text-foreground">
              {isEditing ? 'Edit Task' : 'New Task'}
            </DialogTitle>
            <DialogDescription>
              {isEditing
                ? 'Update the details of your task below.'
                : 'Pick a category or type a title that matches one.'}
            </DialogDescription>
          </DialogHeader>
          <hr className="shrink-0 border-border" />

          <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-6 pb-4">
            {/* Task Title — one field that reads [chrome prefix][hole][chrome
                suffix]. The category lock picker lives BELOW it (after the
                classify hints), so the title reads first. */}
            <div className="space-y-2 mb-5">
              <label className="text-sm font-medium text-foreground">
                Task Name
              </label>
              <div className="flex items-center w-full rounded-xl border border-input bg-background text-foreground transition-all focus-within:ring-2 focus-within:ring-primary/20 focus-within:border-primary">
                {chrome.prefix !== '' && (
                  <span className="select-none pl-4 py-3 text-muted-foreground whitespace-nowrap">
                    {chrome.prefix}
                  </span>
                )}
                <input
                  type="text"
                  value={title}
                  onChange={(e) => setTitle(e.target.value)}
                  onBlur={handleTitleBlur}
                  placeholder={
                    isEditing ? 'What needs to be done?' : `e.g. Review Q3`
                  }
                  className={cn(
                    'flex-1 min-w-0 bg-transparent py-3 focus:outline-none',
                    chrome.prefix !== '' ? 'pl-1' : 'pl-4',
                    chrome.suffix !== '' ? 'pr-1' : 'pr-4',
                  )}
                />
                {chrome.suffix !== '' && (
                  <span className="select-none pr-4 py-3 text-muted-foreground whitespace-nowrap">
                    {chrome.suffix}
                  </span>
                )}
              </div>

              {/* Classification preview — fires on blur / lock change in the
                background. The fixed-height row reserves its space so results
                never shift the form below. */}
              <div className="min-h-5 flex items-center text-xs">
                {displayClassify.state === 'matched' && hintCategory && (
                  <p
                    className={cn(
                      'flex items-center gap-1.5',
                      willRefile ? 'text-foreground' : 'text-muted-foreground',
                    )}
                  >
                    <span
                      className="inline-block h-2.5 w-2.5 rounded-full align-middle"
                      style={{ backgroundColor: hintCategory.color }}
                    />
                    {willRefile
                      ? `Will refile to ${hintCategory.title}`
                      : `Files to ${hintCategory.title}`}
                  </p>
                )}
                {/* A lock always has a target — show it while the preview is
                    idle (before the first classify settles). */}
                {lockId !== null &&
                  lockedCategory !== null &&
                  displayClassify.state === 'idle' && (
                    <p className="text-muted-foreground flex items-center gap-1.5">
                      <span
                        className="inline-block h-2.5 w-2.5 rounded-full align-middle"
                        style={{ backgroundColor: lockedCategory.color }}
                      />
                      {isEditing && lockedCategory.id !== task!.category.id
                        ? `Will refile to ${lockedCategory.title}`
                        : `Files to ${lockedCategory.title}`}
                    </p>
                  )}
                {displayClassify.state === 'nomatch' && (
                  <p className="text-destructive">
                    No category matches — Save will fail
                  </p>
                )}
                {displayClassify.state === 'conflict' && (
                  <p className="text-destructive">
                    Matches{' '}
                    {displayClassify.categories
                      .map((entry) => entry.title)
                      .join(', ')
                      .replace(/, ([^,]*)$/, ' and $1')}{' '}
                    — be more specific
                  </p>
                )}
                {displayClassify.state === 'idle' && !isEditing && (
                  <p className="text-muted-foreground">
                    Pick a category or type a title that matches one.
                  </p>
                )}
                {displayClassify.state === 'idle' &&
                  isEditing &&
                  task!.category.is_untracked && (
                    <p className="text-muted-foreground">
                      Retitle to match a living category to save. Move and
                      delete still work.
                    </p>
                  )}
              </div>
            </div>

            {/* Category — the lock picker sits after the title + its classify
                hints, before Description. `selectedId` is the picker view
                (lock, or an unlocked classify match shown as autofill); only
                an explicit lock (`hasLock`) gets the clear X. */}
            <div className="space-y-2 mb-5">
              <label className="text-sm font-medium text-foreground">
                Category
              </label>
              <CategoryPicker
                lists={lists}
                categories={categories}
                selectedId={pickerSelectedId}
                hasLock={lockId !== null}
                onSelect={handleSelectCategory}
              />
            </div>

            {/* Description */}
            <div className="space-y-2 mb-5">
              <label className="text-sm font-medium text-foreground">
                Description{' '}
                <span className="text-muted-foreground/60 font-normal">
                  (optional)
                </span>
              </label>
              <textarea
                value={description}
                onChange={(e) => setDescription(e.target.value)}
                placeholder="Add more details about this task..."
                rows={3}
                className="w-full px-4 py-3 rounded-xl border border-input bg-background text-foreground placeholder:text-muted-foreground/60 focus:outline-none focus:ring-2 focus:ring-primary/20 focus:border-primary transition-all resize-none"
              />
            </div>

            {/* Priority Selection */}
            <div className="space-y-2 mb-5">
              <label className="text-sm font-medium text-foreground flex items-center gap-2">
                <Flag className="h-4 w-4 text-muted-foreground" />
                Priority
              </label>
              <div className="flex gap-2">
                {TASK_PRIORITIES.map((p) => (
                  <button
                    key={p}
                    type="button"
                    onClick={() => setPriority(p)}
                    className={cn(
                      'flex items-center gap-2 px-4 py-2 rounded-xl border-2 text-sm font-medium transition-all',
                      priority === p
                        ? 'bg-primary/10 border-primary text-primary'
                        : 'bg-background border-input text-muted-foreground hover:border-primary/30',
                    )}
                  >
                    {TASK_PRIORITY_LABELS[p]}
                  </button>
                ))}
              </div>
            </div>

            {/* Difficulty Selection */}
            <div className="space-y-2 mb-5">
              <label className="text-sm font-medium text-foreground flex items-center gap-2">
                <Gauge className="h-4 w-4 text-muted-foreground" />
                Difficulty
              </label>
              <div className="flex gap-2">
                {(Object.keys(difficultyConfig) as TaskDifficulty[]).map(
                  (d) => (
                    <button
                      key={d}
                      type="button"
                      onClick={() => setDifficulty(d)}
                      className={cn(
                        'flex items-center gap-2 px-4 py-2 rounded-xl border-2 text-sm font-medium transition-all',
                        difficulty === d
                          ? 'bg-primary/10 border-primary text-primary'
                          : 'bg-background border-input text-muted-foreground hover:border-primary/30',
                      )}
                    >
                      {difficultyConfig[d].label}
                    </button>
                  ),
                )}
              </div>
            </div>

            {/* Duration — own row; the status pills (six since ADR 0011)
              will not fit beside it on a phone */}
            <div className="space-y-2 mb-5">
              <label className="text-sm font-medium text-foreground flex items-center gap-2">
                <Clock className="h-4 w-4 text-muted-foreground" />
                Duration
              </label>
              <div className="relative">
                <input
                  type="number"
                  value={duration}
                  onChange={(e) => setDuration(e.target.value)}
                  min="1"
                  step="5"
                  className="w-full px-4 py-3 pr-12 rounded-xl border border-input bg-background text-foreground focus:outline-none focus:ring-2 focus:ring-primary/20 focus:border-primary transition-all"
                />
                <span className="absolute right-4 top-1/2 -translate-y-1/2 text-sm text-muted-foreground">
                  min
                </span>
              </div>
            </div>

            {/* Scheduled — above Status. Edit mode: immediate agenda change
              (or the read-only box when no onReschedule). Create mode: local
              form state until Create; reset on open; shown only when the
              destination can carry a date. */}
            {(isEditing ? schedule?.visible === true : showCreateSchedule) && (
              <div className="space-y-2 mb-6">
                <label className="text-sm font-medium text-foreground flex items-center gap-2">
                  <CalendarDays className="h-4 w-4 text-muted-foreground" />
                  Scheduled
                  {rescheduling && (
                    <Loader2 className="h-4 w-4 animate-spin text-muted-foreground" />
                  )}
                </label>
                {isEditing ? (
                  onReschedule ? (
                    <AgendaDatePicker
                      label={task!.display_title}
                      currentDate={task!.agenda?.local_date ?? scheduleToday}
                      currentLabel={schedule!.label}
                      today={scheduleToday}
                      triggerAriaLabel={`Change scheduled date for ${task!.display_title}`}
                      triggerClassName={SCHEDULED_TRIGGER_CLASS}
                      triggerContent={(busy) => (
                        <>
                          <span className="min-w-0 flex-1 truncate">
                            {schedule!.label}
                          </span>
                          {busy ? (
                            <Loader2 className="h-4 w-4 shrink-0 animate-spin text-muted-foreground" />
                          ) : (
                            <ChevronDown className="h-4 w-4 shrink-0 text-muted-foreground" />
                          )}
                        </>
                      )}
                      busy={rescheduling}
                      disabled={
                        Boolean(schedule!.disabledReason) ||
                        movingStatus ||
                        saving ||
                        focusPending
                      }
                      showOpenTaskHint={task!.status === 'OPEN'}
                      canBacklog={schedule!.canBacklog}
                      canUnschedule={schedule!.canUnschedule}
                      backlogLabel="Move to backlog"
                      onSelectDate={(date) => void runReschedule({ date })}
                      onMoveToBacklog={() =>
                        void runReschedule({ backlog: true })
                      }
                      onUnschedule={() =>
                        void runReschedule({ unschedule: true })
                      }
                    />
                  ) : (
                    <div className="w-full px-4 py-3 rounded-xl border border-input bg-muted/40 text-sm font-medium text-muted-foreground">
                      {schedule!.label}
                    </div>
                  )
                ) : (
                  <AgendaDatePicker
                    mode="schedule"
                    currentDate={createDate ?? ''}
                    currentLabel={createScheduleLabel(
                      createDate,
                      scheduleToday,
                    )}
                    today={scheduleToday}
                    triggerAriaLabel="Set scheduled date"
                    triggerClassName={SCHEDULED_TRIGGER_CLASS}
                    triggerContent={() => (
                      <>
                        <span className="min-w-0 flex-1 truncate">
                          {createScheduleLabel(createDate, scheduleToday)}
                        </span>
                        <ChevronDown className="h-4 w-4 shrink-0 text-muted-foreground" />
                      </>
                    )}
                    disabled={saving}
                    showScheduleHint={createSchedulePlansTask(createStatus)}
                    canClear={createDate !== null}
                    onClear={() => setCreateDate(null)}
                    onSelectDate={(date) => setCreateDate(date)}
                  />
                )}
                {isEditing && schedule?.disabledReason && (
                  <p className="text-xs text-muted-foreground">
                    {schedule.disabledReason}
                  </p>
                )}
              </div>
            )}

            {/* Status — edit mode: with onMove, immediate column pills (a drop
              with no drop position: `sort_order` is omitted and the server
              applies the column default); without it, keep the old read-only
              box so hypothetical callers stay intact. Create mode: when
              `createStatus` is set (board column +), the same pills render
              locked to that destination — changing column means Cancel and
              tapping another +. They wrap onto a second line rather than
              shrinking. Omitted (Lists page) means no Status section at
              all. */}
            {isEditing ? (
              onMove ? (
                <div className="space-y-2 mb-6">
                  <label className="text-sm font-medium text-foreground flex items-center gap-2">
                    Status
                    {movingStatus && (
                      <Loader2 className="h-4 w-4 animate-spin text-muted-foreground" />
                    )}
                  </label>
                  <div className="flex flex-wrap gap-2">
                    {(Object.keys(statusConfig) as TaskStatus[]).map(
                      (status) => (
                        <button
                          key={status}
                          type="button"
                          onClick={() => handleStatusClick(status)}
                          disabled={movingStatus || rescheduling}
                          className={cn(
                            'flex items-center gap-2 px-4 py-2 rounded-xl border-2 text-sm font-medium transition-all disabled:cursor-not-allowed disabled:opacity-50',
                            task!.status === status
                              ? 'bg-primary/10 border-primary text-primary'
                              : 'bg-background border-input text-muted-foreground hover:border-primary/30',
                          )}
                        >
                          {statusConfig[status].label}
                        </button>
                      ),
                    )}
                    {/* Focus control — IN_PROGRESS only (focus is
                        IP-only; the API 400s any other status), and only
                        when the board wired it up (ListsPage omits
                        onToggleFocus). Renders as a Focus/Unfocus pill right
                        next to the status pills. */}
                    {task!.status === 'IN_PROGRESS' && onToggleFocus && (
                      <button
                        type="button"
                        onClick={() => void runToggleFocus()}
                        disabled={
                          focusPending || movingStatus || saving || rescheduling
                        }
                        aria-pressed={task!.focused}
                        aria-label={task!.focused ? 'Unfocus' : 'Focus'}
                        className={cn(
                          'flex items-center gap-2 px-4 py-2 rounded-xl border-2 text-sm font-medium transition-all disabled:cursor-not-allowed disabled:opacity-50',
                          task!.focused
                            ? 'bg-primary/10 border-primary text-primary'
                            : 'bg-background border-input text-muted-foreground hover:border-primary/30',
                        )}
                      >
                        <Pin
                          className={cn(
                            'h-4 w-4',
                            task!.focused && 'fill-current',
                          )}
                        />
                        {focusPending ? (
                          <Loader2 className="h-4 w-4 animate-spin" />
                        ) : task!.focused ? (
                          'Unfocus'
                        ) : (
                          'Focus'
                        )}
                      </button>
                    )}
                  </div>
                </div>
              ) : (
                <div className="space-y-2 mb-6">
                  <label className="text-sm font-medium text-foreground">
                    Status
                  </label>
                  <div className="w-full px-4 py-3 rounded-xl border border-input bg-muted/40 text-sm font-medium text-muted-foreground">
                    {task!.status}
                  </div>
                </div>
              )
            ) : createStatus ? (
              <div className="space-y-2 mb-6">
                <label className="text-sm font-medium text-foreground flex items-center gap-2">
                  Status
                </label>
                <div className="flex flex-wrap gap-2">
                  {(Object.keys(statusConfig) as TaskStatus[]).map((status) => (
                    <button
                      key={status}
                      type="button"
                      disabled
                      aria-label={`New task lands in ${statusConfig[status].label}`}
                      className={cn(
                        'flex items-center gap-2 px-4 py-2 rounded-xl border-2 text-sm font-medium transition-all disabled:cursor-not-allowed',
                        createDisplayStatus === status
                          ? 'bg-primary/10 border-primary text-primary'
                          : 'bg-background border-input text-muted-foreground',
                      )}
                    >
                      {statusConfig[status].label}
                    </button>
                  ))}
                </div>
              </div>
            ) : null}

            {/* Category — the lock picker above owns the choice now; the old
                static edit-only tag is gone in favor of it. */}

            {formError && (
              <p className="selectable mb-4 text-sm text-destructive">
                {formError}
              </p>
            )}
          </div>

          <div className="flex shrink-0 items-center justify-between border-t border-border px-6 py-4">
            {isEditing ? (
              <Button
                variant="ghost"
                onClick={handleDelete}
                disabled={saving || movingStatus || rescheduling}
                className="text-destructive hover:text-destructive hover:bg-destructive/10"
              >
                Delete
              </Button>
            ) : (
              <div />
            )}
            <div className="flex gap-3">
              <Button
                variant="outline"
                onClick={() => onOpenChange(false)}
                disabled={saving}
                className="border-input text-foreground hover:bg-muted"
              >
                Cancel
              </Button>
              <Button
                onClick={handleSave}
                disabled={
                  saving ||
                  movingStatus ||
                  rescheduling ||
                  !title.trim() ||
                  !titleValidated
                }
                className="bg-primary text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
              >
                {isEditing ? 'Save Changes' : 'Create Task'}
              </Button>
            </div>
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
