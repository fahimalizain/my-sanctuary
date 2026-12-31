// Pure, React-free model for the Board's date-grouped PLANNED and WAITING
// columns (ADR 0014, ADR 0017). The server owns "today" and the 10-year
// horizon; nothing here reads the browser clock.

import type {
  AgendaItemRecord,
  MoveTaskInput,
  PlannedBoardRow,
  TaskRecord,
  TaskStatus,
} from '@/app/types';
import { COLUMN_ID_PREFIX, applyOptimisticMove } from './board-model';

export type DatedStatus = 'PLANNED' | 'WAITING';

// Droppable ids are global and both columns can hold the same date.
const GROUP_PREFIXES: Record<DatedStatus, string> = {
  PLANNED: 'planned-group:',
  WAITING: 'waiting-group:',
};

/** PLANNED only; never a civil date. */
export const UNDATED_GROUP_KEY = 'undated';

export function dateGroupId(status: DatedStatus, key: string): string {
  return `${GROUP_PREFIXES[status]}${key}`;
}

/** The group key (`YYYY-MM-DD` or `undated`), or null when the id is not a
 *  date group id. */
export function dateGroupKeyFromId(id: string): string | null {
  const prefix = Object.values(GROUP_PREFIXES).find((p) => id.startsWith(p));
  if (!prefix) return null;
  return id.slice(prefix.length) || null;
}

export interface DateGroup {
  id: string;
  status: DatedStatus;
  /** `YYYY-MM-DD` or `undated`. */
  key: string;
  /** The civil date, or null for the Undated group. */
  date: string | null;
  undated: boolean;
  /** Displayed/filtered order — the visible cards, never the raw pile. */
  taskIds: string[];
}

/** The rows indexed by `task_id` — the map every lookup and drop resolver
 *  takes. A duplicate task id keeps the first row (the server promises one). */
export function plannedRowsByTaskId(
  rows: PlannedBoardRow[],
): Map<string, PlannedBoardRow> {
  const byTask = new Map<string, PlannedBoardRow>();
  for (const row of rows) {
    if (!byTask.has(row.task_id)) byTask.set(row.task_id, row);
  }
  return byTask;
}

/** The task's row in the Planned Board read, if it has one. */
export function findPlannedRow(
  rows: PlannedBoardRow[],
  taskId: string,
): PlannedBoardRow | undefined {
  return rows.find((row) => row.task_id === taskId);
}

interface DatedEntry {
  task: TaskRecord;
  rank: number | null;
}

/** The row's day rank, or null when the row is not dated on `date` (an undated
 *  row's rank belongs to the sentinel day). */
function rankOnDate(
  row: PlannedBoardRow | undefined,
  date: string | null,
): number | null {
  if (!row || row.undated || row.local_date !== date) return null;
  return row.agenda_sort_order;
}

/** Rank asc, unknown ranks last, ties by task id. */
function byAgendaRank(a: DatedEntry, b: DatedEntry): number {
  if (a.rank !== b.rank) {
    if (a.rank === null) return 1;
    if (b.rank === null) return -1;
    return a.rank - b.rank;
  }
  return a.task.id.localeCompare(b.task.id);
}

/** The group date for a task, or null for PLANNED's Undated group. */
function groupDate(
  status: DatedStatus,
  task: TaskRecord,
  row: PlannedBoardRow | undefined,
  today: string,
): string | null {
  if (row && !row.undated && row.local_date !== null) return row.local_date;
  if (status === 'PLANNED') return null;
  if (!row && task.agenda && !task.agenda.undated) {
    return task.agenda.local_date;
  }
  return today;
}

/** The column's groups in display order: dated groups ascending, then (PLANNED
 *  only) the Undated group, ordered by `tasks.sort_order`. Empty groups are
 *  omitted except PLANNED's Undated and WAITING's Today, which stay as drop
 *  targets. WAITING returns no groups while `today` is unknown (''), so the
 *  column must stay flat. */
export function buildDateGroups(
  status: DatedStatus,
  tasks: TaskRecord[],
  rows: PlannedBoardRow[],
  isVisible: (task: TaskRecord) => boolean,
  today: string,
): DateGroup[] {
  if (status === 'WAITING' && today === '') return [];

  const rowsByTask = plannedRowsByTaskId(rows);
  const dated = new Map<string, DatedEntry[]>();
  if (status === 'WAITING') dated.set(today, []);
  const undated: TaskRecord[] = [];

  for (const task of tasks) {
    if (task.status !== status || !isVisible(task)) continue;
    const row = rowsByTask.get(task.id);
    const date = groupDate(status, task, row, today);
    if (date === null) {
      undated.push(task);
      continue;
    }
    const entry = { task, rank: rankOnDate(row, date) };
    const bucket = dated.get(date);
    if (bucket) bucket.push(entry);
    else dated.set(date, [entry]);
  }

  const groups: DateGroup[] = [...dated.entries()]
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([date, entries]) => ({
      id: dateGroupId(status, date),
      status,
      key: date,
      date,
      undated: false,
      taskIds: entries.sort(byAgendaRank).map((entry) => entry.task.id),
    }));

  if (status === 'PLANNED') {
    undated.sort(
      (a, b) =>
        a.sort_order - b.sort_order ||
        a.created_at.localeCompare(b.created_at) ||
        a.id.localeCompare(b.id),
    );
    groups.push({
      id: dateGroupId(status, UNDATED_GROUP_KEY),
      status,
      key: UNDATED_GROUP_KEY,
      date: null,
      undated: true,
      taskIds: undated.map((task) => task.id),
    });
  }

  return groups;
}

/** The group that currently holds a task, or null when it is not displayed
 *  (wrong status, filtered out, or unknown). */
export function dateGroupOfTask(
  groups: DateGroup[],
  taskId: string,
): DateGroup | null {
  for (const group of groups) {
    if (group.taskIds.includes(taskId)) return group;
  }
  return null;
}

/** The group's cards while a drag hides its own card. The committed grouping
 *  keeps the active card, so the group (and its droppable body) survives even
 *  when that card was its only member; the renderer hides just the card.
 *  Returns the same array reference when the id is absent. */
export function visibleGroupTaskIds(
  group: DateGroup,
  hiddenTaskId: string | null,
): string[] {
  if (hiddenTaskId === null) return group.taskIds;
  const next = group.taskIds.filter((id) => id !== hiddenTaskId);
  return next.length === group.taskIds.length ? group.taskIds : next;
}

/** Maps a placeholder index computed against the COMMITTED group onto the
 *  visible list, clamped to `[0, visible length]`; `null` stays `null`.
 *
 *  The committed hover index ALREADY names the visible insertion slot: the
 *  rank math lands a downward same-group move AFTER the hovered card, and
 *  removing the hidden mover from before that card shifts the card up into
 *  exactly the same index. Upward / foreign drops hover the card whose slot
 *  they insert before, so no shift is needed there either. */
export function visibleGroupPreviewIndex(
  group: DateGroup,
  hiddenTaskId: string | null,
  previewIndex: number | null,
): number | null {
  if (previewIndex === null) return null;
  const visibleLength = visibleGroupTaskIds(group, hiddenTaskId).length;
  return Math.min(Math.max(previewIndex, 0), visibleLength);
}

export type DateGroupSlot =
  | { kind: 'task'; taskId: string }
  | { kind: 'ghost'; taskId: string }
  | { kind: 'placeholder' };

/** Slot plan for one date group while a drag is live. A lifted card keeps
 *  a same-height ghost in its source slot while another group/column is
 *  previewed (only placeholder insertion moves layout); hovering its own
 *  group replaces that ghost with a same-height dashed placeholder at the
 *  target slot. */
export function planDateGroupSlots({
  group,
  draggingTaskId,
  previewIndex,
}: {
  group: DateGroup;
  draggingTaskId: string | null;
  previewIndex: number | null;
}): DateGroupSlot[] {
  const inGroup =
    draggingTaskId !== null && group.taskIds.includes(draggingTaskId);
  const slots: DateGroupSlot[] = [];

  if (!inGroup) {
    for (const taskId of group.taskIds) slots.push({ kind: 'task', taskId });
    if (previewIndex !== null) insertPlaceholder(slots, previewIndex);
    return slots;
  }

  if (previewIndex === null) {
    for (const taskId of group.taskIds) {
      slots.push(
        taskId === draggingTaskId
          ? { kind: 'ghost', taskId }
          : { kind: 'task', taskId },
      );
    }
    return slots;
  }

  for (const taskId of group.taskIds) {
    if (taskId !== draggingTaskId) slots.push({ kind: 'task', taskId });
  }
  insertPlaceholder(slots, previewIndex);
  return slots;
}

function insertPlaceholder(slots: DateGroupSlot[], index: number): void {
  const at = Math.min(Math.max(index, 0), slots.length);
  slots.splice(at, 0, { kind: 'placeholder' });
}

function tasksOfGroup(
  group: DateGroup | null,
  tasks: ReadonlyMap<string, TaskRecord>,
): TaskRecord[] {
  if (!group) return [];
  const found: TaskRecord[] = [];
  for (const id of group.taskIds) {
    const task = tasks.get(id);
    if (task) found.push(task);
  }
  return found;
}

/** The absolute agenda rank a drop inside a **dated** group should send
 *  (`POST /api/agenda/items/:id/move { sort_order }`), mirroring Home's
 *  `agendaMoveTargetAt`:
 *  - dropped below the target (`moving` index < target index): the target's
 *    `agenda_sort_order + 1`;
 *  - dropped above it, or arriving from another group: the target's own rank.
 *
 *  `undefined` means "no rank": the group body (`targetTaskId` null), the
 *  mover dropped on itself, an unknown rank, or an Undated group (which uses
 *  the Board rank instead). */
export function agendaRankForDrop(
  group: DateGroup,
  rows: ReadonlyMap<string, PlannedBoardRow>,
  targetTaskId: string | null,
  movingTaskId: string | null,
): number | undefined {
  if (group.undated || targetTaskId === null) return undefined;
  if (movingTaskId === targetTaskId) return undefined;
  const targetRank = rankOnDate(rows.get(targetTaskId), group.date);
  if (targetRank === null) return undefined;
  if (movingTaskId === null) return targetRank;
  const fromIndex = group.taskIds.indexOf(movingTaskId);
  const toIndex = group.taskIds.indexOf(targetTaskId);
  if (fromIndex !== -1 && toIndex !== -1) {
    if (fromIndex === toIndex) return undefined;
    return fromIndex < toIndex ? targetRank + 1 : targetRank;
  }
  // Cross-group/unknown mover: insert before the hovered card.
  return targetRank;
}

/** The absolute Board rank a drop inside the **Undated** group should send
 *  (`POST /api/tasks/:id/move { status: 'PLANNED', sort_order }`), mirroring
 *  the Board's `resolveSortOrder`: the hovered card's own rank in both
 *  directions, or the last visible peer's rank + 1 (0 on an empty pile) for a
 *  group-body drop. The mover is excluded from the append target, like the
 *  Board's `remaining`. */
export function boardRankForDrop(
  tasksInGroup: TaskRecord[],
  targetTaskId: string | null,
  movingTaskId: string | null,
): number {
  if (targetTaskId !== null) {
    const target = tasksInGroup.find((task) => task.id === targetTaskId);
    if (target) return target.sort_order;
  }
  const peers =
    movingTaskId === null
      ? tasksInGroup
      : tasksInGroup.filter((task) => task.id !== movingTaskId);
  if (peers.length === 0) return 0;
  return peers[peers.length - 1].sort_order + 1;
}

export type DateDropTarget =
  | { kind: 'card'; taskId: string }
  | { kind: 'group'; groupId: string }
  /** The column's own body, outside every group. */
  | { kind: 'column' };

/** What one drop on a dated column should do; the caller performs the writes
 *  (ADR 0014 and ADR 0017 § DnD matrix). */
export type DateDropDecision =
  | { kind: 'none' }
  | {
      kind: 'reorderDated';
      group: DateGroup;
      itemId: string;
      targetRank: number;
    }
  | {
      kind: 'moveToDate';
      group: DateGroup;
      itemId: string;
      targetRank?: number;
    }
  | { kind: 'unschedule'; itemId: string }
  | { kind: 'reorderUndated'; taskId: string; targetRank: number }
  | { kind: 'joinDated'; group: DateGroup; targetRank?: number }
  | { kind: 'joinUndated'; targetRank: number }
  /** WAITING only: a status-only move, with no date and no rank. */
  | { kind: 'joinDefault' }
  /** The column's card dropped on another status's card: status-only move. The
   *  caller knows the destination status from the over target. */
  | { kind: 'leaveColumn' };

/** The `/move` body for a cross-column drop into a dated group; an omitted
 *  `sort_order` makes the server append. */
export function datedJoinMoveInput(
  status: DatedStatus,
  date: string,
  sortOrder?: number,
): MoveTaskInput {
  return sortOrder === undefined
    ? { status, date }
    : { status, date, sort_order: sortOrder };
}

/** The day rank a dated drag drop sends and paints, or undefined to omit
 *  `sort_order`: a hovered card's `targetRank` wins; a header/body drop takes
 *  max + 1 over `peers` (the column's task ids) on that day. */
export function dayRankForDrop(
  rows: readonly PlannedBoardRow[],
  date: string,
  targetRank: number | undefined,
  peers: ReadonlySet<string>,
): number | undefined {
  if (targetRank !== undefined) return targetRank;
  let max: number | null = null;
  for (const row of rows) {
    const rank = peers.has(row.task_id) ? rankOnDate(row, date) : null;
    if (rank !== null) max = max === null ? rank : Math.max(max, rank);
  }
  return max === null ? undefined : max + 1;
}

export interface ResolveDateDropInput {
  /** The column being dropped on. */
  status: DatedStatus;
  activeTaskId: string;
  activeStatus: TaskStatus;
  /** The active task's group in this column, or null when not displayed. */
  activeGroup: DateGroup | null;
  over: DateDropTarget;
  groups: DateGroup[];
  rows: ReadonlyMap<string, PlannedBoardRow>;
  tasks: ReadonlyMap<string, TaskRecord>;
  /** `YYYY-MM-DD`, the read's civil today; '' before the read resolves. */
  today: string;
}

/** `YYYY-MM-DD` compares chronologically as a string. */
function isPastDate(date: string | null, today: string): boolean {
  return date !== null && today !== '' && date < today;
}

/** Resolves one drop on a dated column. A past group refuses date-changing
 *  drops (the API rejects the past) but allows a same-group reorder. Date
 *  writes need the row's `item_id`; without one PLANNED refuses them and
 *  WAITING sends a dated `/move`, which creates the row. */
export function resolveDateDrop({
  status,
  activeTaskId,
  activeStatus,
  activeGroup,
  over,
  groups,
  rows,
  tasks,
  today,
}: ResolveDateDropInput): DateDropDecision {
  const inColumn = activeStatus === status;
  const activeRow = rows.get(activeTaskId);
  const itemId = activeRow?.item_id ?? null;
  const undatedGroup = groups.find((group) => group.undated) ?? null;
  const missingRow = status === 'WAITING' && inColumn && itemId === null;
  // A WAITING card can be shown on a day its row is not on (the fallback), so
  // a drop inside that group is still a date write.
  const isOwnDay = (group: DateGroup): boolean =>
    activeGroup?.id === group.id &&
    (status === 'PLANNED' ||
      (!!activeRow &&
        !activeRow.undated &&
        activeRow.local_date === group.date));
  // Hand-off must not be refused just because past groups sit on top.
  const pastJoin: DateDropDecision =
    status === 'WAITING' ? { kind: 'joinDefault' } : { kind: 'none' };

  if (over.kind === 'card') {
    const target = tasks.get(over.taskId);
    if (!target || target.id === activeTaskId) return { kind: 'none' };
    if (inColumn && target.status !== status) return { kind: 'leaveColumn' };
    const targetGroup = dateGroupOfTask(groups, target.id);
    if (!targetGroup) return { kind: 'none' };

    if (targetGroup.undated) {
      if (inColumn && !activeGroup?.undated) {
        return itemId ? { kind: 'unschedule', itemId } : { kind: 'none' };
      }
      const targetRank = boardRankForDrop(
        tasksOfGroup(targetGroup, tasks),
        target.id,
        activeTaskId,
      );
      return inColumn
        ? { kind: 'reorderUndated', taskId: activeTaskId, targetRank }
        : { kind: 'joinUndated', targetRank };
    }

    const targetRank = agendaRankForDrop(
      targetGroup,
      rows,
      target.id,
      activeTaskId,
    );
    const ranked = targetRank === undefined ? {} : { targetRank };

    if (!inColumn || missingRow) {
      if (isPastDate(targetGroup.date, today)) {
        return missingRow ? { kind: 'none' } : pastJoin;
      }
      return { kind: 'joinDated', group: targetGroup, ...ranked };
    }

    if (isOwnDay(targetGroup)) {
      return itemId && targetRank !== undefined
        ? { kind: 'reorderDated', group: targetGroup, itemId, targetRank }
        : { kind: 'none' };
    }

    if (isPastDate(targetGroup.date, today) || !itemId) return { kind: 'none' };
    return { kind: 'moveToDate', group: targetGroup, itemId, ...ranked };
  }

  if (over.kind === 'group') {
    const group = groups.find((entry) => entry.id === over.groupId);
    if (!group) return { kind: 'none' };
    if (isPastDate(group.date, today)) {
      return inColumn ? { kind: 'none' } : pastJoin;
    }

    if (group.undated) {
      if (inColumn) {
        if (activeGroup?.undated) return { kind: 'none' };
        return itemId ? { kind: 'unschedule', itemId } : { kind: 'none' };
      }
      return {
        kind: 'joinUndated',
        targetRank: boardRankForDrop(
          tasksOfGroup(group, tasks),
          null,
          activeTaskId,
        ),
      };
    }

    if (!inColumn || missingRow) return { kind: 'joinDated', group };
    if (isOwnDay(group)) return { kind: 'none' };
    return itemId ? { kind: 'moveToDate', group, itemId } : { kind: 'none' };
  }

  // Column body: for the column's own card this is just scroll padding, so it
  // must never change a date.
  if (inColumn) return { kind: 'none' };
  if (status === 'WAITING') return { kind: 'joinDefault' };
  return {
    kind: 'joinUndated',
    targetRank: boardRankForDrop(
      tasksOfGroup(undatedGroup, tasks),
      null,
      activeTaskId,
    ),
  };
}

/** Resolves an over id to a target on the `status` column, or null outside it.
 *  Callers gate this on the read being ready. */
export function dateTargetForOver(
  status: DatedStatus,
  overId: string,
  groups: DateGroup[],
): DateDropTarget | null {
  if (overId.startsWith(COLUMN_ID_PREFIX)) {
    return overId === `${COLUMN_ID_PREFIX}${status}`
      ? { kind: 'column' }
      : null;
  }
  if (groups.some((group) => group.id === overId)) {
    return { kind: 'group', groupId: overId };
  }
  if (dateGroupOfTask(groups, overId)) {
    return { kind: 'card', taskId: overId };
  }
  return null;
}

export function dateTargetGroup(
  target: DateDropTarget,
  groups: DateGroup[],
): DateGroup | null {
  if (target.kind === 'column') {
    return groups.find((group) => group.undated) ?? null;
  }
  if (target.kind === 'group') {
    return groups.find((group) => group.id === target.groupId) ?? null;
  }
  return dateGroupOfTask(groups, target.taskId);
}

export interface DatedDrop {
  status: DatedStatus;
  groups: DateGroup[];
  over: DateDropTarget;
  activeGroup: DateGroup | null;
  decision: DateDropDecision;
}

/** The dated column `overId` targets (at most one can) and what dropping there
 *  does, or null outside both. Shared by the drag preview and the drop. */
export function resolveDatedDrop({
  overId,
  groupsByStatus,
  ...input
}: Pick<
  ResolveDateDropInput,
  'activeTaskId' | 'activeStatus' | 'rows' | 'tasks' | 'today'
> & {
  overId: string;
  groupsByStatus: Record<DatedStatus, DateGroup[]>;
}): DatedDrop | null {
  for (const status of ['PLANNED', 'WAITING'] as const) {
    const groups = groupsByStatus[status];
    const over = dateTargetForOver(status, overId, groups);
    if (!over) continue;
    const activeGroup = dateGroupOfTask(groups, input.activeTaskId);
    const decision = resolveDateDrop({
      ...input,
      status,
      activeGroup,
      over,
      groups,
    });
    return { status, groups, over, activeGroup, decision };
  }
  return null;
}

export interface DateHoverPreview {
  groupId: string;
  index: number;
}

/** Maps a drop decision + hovered target to the dashed placeholder slot, or
 *  null when the preview should paint nothing. */
export function dateHoverForDecision(
  decision: DateDropDecision,
  over: DateDropTarget,
  groups: DateGroup[],
  rows: ReadonlyMap<string, PlannedBoardRow>,
  activeTaskId: string,
): DateHoverPreview | null {
  const group = dateTargetGroup(over, groups);
  const cardIndex =
    group && over.kind === 'card' ? group.taskIds.indexOf(over.taskId) : -1;
  const hoverIndex = group
    ? cardIndex >= 0
      ? cardIndex
      : group.taskIds.length
    : 0;
  // Indexes the list without the dragged card. An unranked WAITING drop lands
  // after the ranked cards, ahead of the unranked fallbacks.
  const appendIndex = (dest: DateGroup): number =>
    dest.status === 'WAITING'
      ? dest.taskIds.filter(
          (id) =>
            id !== activeTaskId && rankOnDate(rows.get(id), dest.date) !== null,
        ).length
      : dest.taskIds.length;

  switch (decision.kind) {
    case 'reorderDated':
    case 'reorderUndated':
      return group ? { groupId: group.id, index: hoverIndex } : null;
    case 'moveToDate':
    case 'joinDated':
      return decision.targetRank !== undefined && group
        ? { groupId: group.id, index: hoverIndex }
        : {
            groupId: decision.group.id,
            index: appendIndex(decision.group),
          };
    case 'joinUndated': {
      const undated = groups.find((entry) => entry.undated);
      return undated ? { groupId: undated.id, index: hoverIndex } : null;
    }
    case 'unschedule':
    case 'joinDefault':
    case 'none':
    case 'leaveColumn':
      return null;
  }
}

// ──────────────────────────────────────────
// Optimistic cache helpers — immutable edits over the read's `rows`.
// Every helper returns the SAME array when the write changes nothing, so
// React Query can skip the re-render.
// ──────────────────────────────────────────

/** Mirrors the agenda `/move` within one dated group: every peer on `date`
 *  ranked at/after `targetRank` shifts up one, then the mover lands on
 *  `targetRank`. Rows on other dates, undated rows and rows without an agenda
 *  rank are untouched. A missing mover returns the input unchanged. */
export function applyPlannedAgendaMove(
  rows: PlannedBoardRow[],
  date: string,
  itemId: string,
  targetRank: number,
): PlannedBoardRow[] {
  const moverIndex = rows.findIndex(
    (row) =>
      row.item_id === itemId &&
      !row.undated &&
      row.local_date === date &&
      row.agenda_sort_order !== null,
  );
  if (moverIndex === -1) return rows;

  let changed = false;
  const next = rows.map((row, index) => {
    if (index === moverIndex) {
      if (row.agenda_sort_order === targetRank) return row;
      changed = true;
      return { ...row, agenda_sort_order: targetRank };
    }
    if (
      !row.undated &&
      row.local_date === date &&
      row.item_id !== itemId &&
      row.agenda_sort_order !== null &&
      row.agenda_sort_order >= targetRank
    ) {
      changed = true;
      return { ...row, agenda_sort_order: row.agenda_sort_order + 1 };
    }
    return row;
  });
  return changed ? next : rows;
}

/** Mirrors the Board's same-status reorder (`reorder_in_place`,
 *  packages/api-core/src/tasks.rs) over the WHOLE Planned column rank space:
 *  `tasks.sort_order` is shared by dated and undated rows. The Board rank is
 *  per status, so only rows in `peers` shift.
 *
 *  - `new < old`: peers with `new <= rank < old` shift +1;
 *  - `new > old`: peers with `old < rank <= new` shift −1;
 *  - the mover lands on `new`.
 *
 *  Only the Undated group displays this rank, but the server still stores it
 *  on dated rows. Equal ranks / a missing mover return the input unchanged. */
export function applyPlannedBoardReorder(
  rows: PlannedBoardRow[],
  taskId: string,
  targetRank: number,
  peers: ReadonlySet<string>,
): PlannedBoardRow[] {
  const moverIndex = rows.findIndex((row) => row.task_id === taskId);
  if (moverIndex === -1) return rows;
  const old = rows[moverIndex].board_sort_order;
  if (old === targetRank) return rows;

  return rows.map((row, index) => {
    if (index === moverIndex) {
      return { ...row, board_sort_order: targetRank };
    }
    if (!peers.has(row.task_id)) return row;
    if (targetRank < old) {
      return row.board_sort_order >= targetRank && row.board_sort_order < old
        ? { ...row, board_sort_order: row.board_sort_order + 1 }
        : row;
    }
    return row.board_sort_order > old && row.board_sort_order <= targetRank
      ? { ...row, board_sort_order: row.board_sort_order - 1 }
      : row;
  });
}

/** Mirrors `reschedule { date, sort_order? }` for one row: it leaves its old
 *  date grouping (`local_date` becomes `date`, `undated` false) while keeping
 *  its Board rank and ids. With a `targetRank`, target-date peers at/after it
 *  shift up one; without one, the row appends at `max target-date agenda rank
 *  + 1` (0 on an empty day). A missing item id returns the input unchanged. */
export function movePlannedRowToDate(
  rows: PlannedBoardRow[],
  itemId: string,
  date: string,
  targetRank?: number,
): PlannedBoardRow[] {
  const moverIndex = rows.findIndex((row) => row.item_id === itemId);
  if (moverIndex === -1) return rows;

  let rank: number;
  if (targetRank === undefined) {
    let max: number | null = null;
    for (const row of rows) {
      if (
        row.undated ||
        row.local_date !== date ||
        row.agenda_sort_order === null
      ) {
        continue;
      }
      max =
        max === null
          ? row.agenda_sort_order
          : Math.max(max, row.agenda_sort_order);
    }
    rank = max === null ? 0 : max + 1;
  } else {
    rank = targetRank;
  }

  let changed = false;
  const next = rows.map((row, index) => {
    if (index === moverIndex) {
      if (
        row.local_date === date &&
        !row.undated &&
        row.agenda_sort_order === rank
      ) {
        return row;
      }
      changed = true;
      return {
        ...row,
        local_date: date,
        undated: false,
        agenda_sort_order: rank,
      };
    }
    if (
      targetRank !== undefined &&
      !row.undated &&
      row.local_date === date &&
      row.agenda_sort_order !== null &&
      row.agenda_sort_order >= targetRank
    ) {
      changed = true;
      return { ...row, agenda_sort_order: row.agenda_sort_order + 1 };
    }
    return row;
  });
  return changed ? next : rows;
}

/** Optimistic mirror of `/move { status, date, sort_order? }` for a
 *  task arriving from another column: the task's row lands on `date` at
 *  `targetRank` (target-date peers ranked at/after it shift up one), or with
 *  no rank appends at `max + 1` (0 on an empty day). A row already on `date`
 *  keeps its rank when no rank is named, and a named rank equal to its own is
 *  a no-op — matching the server's `place_task_row_on_date`. A task without a
 *  row gains one. */
export function joinPlannedRowOnDate(
  rows: PlannedBoardRow[],
  taskId: string,
  itemId: string | null,
  date: string,
  boardSortOrder: number,
  targetRank?: number,
): PlannedBoardRow[] {
  const moverIndex = rows.findIndex((row) => row.task_id === taskId);
  const mover = moverIndex === -1 ? null : rows[moverIndex];
  const onDate =
    mover !== null &&
    !mover.undated &&
    mover.local_date === date &&
    mover.agenda_sort_order !== null;
  if (
    onDate &&
    (targetRank === undefined || mover.agenda_sort_order === targetRank)
  ) {
    const item = itemId ?? mover.item_id;
    if (mover.item_id === item && mover.board_sort_order === boardSortOrder) {
      return rows;
    }
    const next = rows.slice();
    next[moverIndex] = {
      ...mover,
      item_id: item,
      board_sort_order: boardSortOrder,
    };
    return next;
  }

  let rank: number;
  if (targetRank !== undefined) {
    rank = targetRank;
  } else {
    let max: number | null = null;
    for (const row of rows) {
      if (
        row.task_id === taskId ||
        row.undated ||
        row.local_date !== date ||
        row.agenda_sort_order === null
      ) {
        continue;
      }
      max =
        max === null
          ? row.agenda_sort_order
          : Math.max(max, row.agenda_sort_order);
    }
    rank = max === null ? 0 : max + 1;
  }

  const placed: PlannedBoardRow = {
    task_id: taskId,
    item_id: itemId ?? mover?.item_id ?? null,
    local_date: date,
    agenda_sort_order: rank,
    board_sort_order: boardSortOrder,
    undated: false,
  };
  let changed = false;
  const next = rows.map((row, index) => {
    if (index === moverIndex) {
      if (samePlannedRow(row, placed)) return row;
      changed = true;
      return placed;
    }
    if (
      !row.undated &&
      row.local_date === date &&
      row.agenda_sort_order !== null &&
      row.agenda_sort_order >= rank
    ) {
      changed = true;
      return { ...row, agenda_sort_order: row.agenda_sort_order + 1 };
    }
    return row;
  });
  if (moverIndex === -1) return [...next, placed];
  return changed ? next : rows;
}

/** Optimistic task paint for a card arriving from another column onto a date
 *  group: the cross-column `/move` placement at `boardSortOrder`, with
 *  its `agenda` repointed to `date` when the task has an agenda item. A task
 *  with no item id (`agenda` missing or `null`) keeps its `agenda` as is. */
export function applyDatedJoinTask(
  status: DatedStatus,
  tasks: TaskRecord[],
  taskId: string,
  date: string,
  boardSortOrder: number,
): TaskRecord[] {
  const mover = tasks.find((task) => task.id === taskId);
  if (!mover) return tasks;
  const moved = applyOptimisticMove(tasks, taskId, status, boardSortOrder);
  const itemId = mover.agenda?.item_id;
  if (!itemId) return moved;
  return moved.map((task) =>
    task.id === taskId
      ? {
          ...task,
          agenda: { item_id: itemId, local_date: date, undated: false },
        }
      : task,
  );
}

/** Success merge for a cross-column dated join: a row already on `date`
 *  updates only its item id and Board rank (a day rank replayed here could
 *  push down a card dropped into the slot meanwhile); otherwise the row is
 *  added/placed on `date` with no named rank. */
export function settlePlannedJoinRow(
  rows: PlannedBoardRow[],
  taskId: string,
  itemId: string | null,
  date: string,
  boardSortOrder: number,
): PlannedBoardRow[] {
  const index = rows.findIndex((row) => row.task_id === taskId);
  const row = index === -1 ? null : rows[index];
  if (
    row !== null &&
    !row.undated &&
    row.local_date === date &&
    row.agenda_sort_order !== null
  ) {
    const item = itemId ?? row.item_id;
    if (row.item_id === item && row.board_sort_order === boardSortOrder) {
      return rows;
    }
    const next = rows.slice();
    next[index] = {
      ...row,
      item_id: item,
      local_date: date,
      board_sort_order: boardSortOrder,
    };
    return next;
  }
  return joinPlannedRowOnDate(rows, taskId, itemId, date, boardSortOrder);
}

/** Mirrors `reschedule { unschedule: true }` optimistically: the row parks in
 *  Undated without an agenda rank. `local_date` is kept because the server's
 *  sentinel date is unknown to the client, and `board_sort_order` still decides
 *  its place in the Undated group. */
export function markPlannedRowUndated(
  rows: PlannedBoardRow[],
  itemId: string,
): PlannedBoardRow[] {
  const moverIndex = rows.findIndex((row) => row.item_id === itemId);
  if (moverIndex === -1) return rows;
  const mover = rows[moverIndex];
  if (mover.undated && mover.agenda_sort_order === null) return rows;
  const next = rows.slice();
  next[moverIndex] = {
    ...mover,
    undated: true,
    agenda_sort_order: null,
  };
  return next;
}

/** A card arriving in Undated: its row, if any, parks there at the new Board
 *  rank. */
export function parkPlannedRow(
  rows: PlannedBoardRow[],
  taskId: string,
  boardSortOrder: number,
): PlannedBoardRow[] {
  const row = findPlannedRow(rows, taskId);
  if (!row) return rows;
  return upsertPlannedRow(rows, {
    ...row,
    undated: true,
    agenda_sort_order: null,
    board_sort_order: boardSortOrder,
  });
}

/** Drops a task's row. Missing ids return
 *  the input unchanged. */
export function removePlannedTask(
  rows: PlannedBoardRow[],
  taskId: string,
): PlannedBoardRow[] {
  const next = rows.filter((row) => row.task_id !== taskId);
  return next.length === rows.length ? rows : next;
}

function samePlannedRow(a: PlannedBoardRow, b: PlannedBoardRow): boolean {
  return (
    a.task_id === b.task_id &&
    a.item_id === b.item_id &&
    a.local_date === b.local_date &&
    a.agenda_sort_order === b.agenda_sort_order &&
    a.board_sort_order === b.board_sort_order &&
    a.undated === b.undated
  );
}

/** Replaces the row with the same `task_id`, or appends it when missing. An
 *  identical row keeps the input array reference. */
export function upsertPlannedRow(
  rows: PlannedBoardRow[],
  row: PlannedBoardRow,
): PlannedBoardRow[] {
  const index = rows.findIndex((entry) => entry.task_id === row.task_id);
  if (index === -1) return [...rows, row];
  if (rows[index] === row || samePlannedRow(rows[index], row)) return rows;
  const next = rows.slice();
  next[index] = row;
  return next;
}

/** Builds a dated row from the server's reschedule/refresh result. The caller
 *  only uses it for dated outcomes — an unschedule must call
 *  `markPlannedRowUndated` (or keep the server's own `undated` flag). The
 *  Board rank is the task's own `sort_order` when present, else the caller's
 *  fallback, else 0. */
export function plannedRowFromItem(
  item: AgendaItemRecord,
  boardSortOrder?: number,
): PlannedBoardRow {
  return {
    task_id: item.ref_id,
    item_id: item.id,
    local_date: item.local_date,
    agenda_sort_order: item.sort_order,
    board_sort_order: item.task?.sort_order ?? boardSortOrder ?? 0,
    undated: false,
  };
}
