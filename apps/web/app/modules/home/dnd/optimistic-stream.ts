import type { AgendaPages } from '../../../queries/agenda';
import type { AgendaItemRecord } from '../../../types';
import { placeUndatedTaskOnToday, updateStreamItem } from '../agenda-helpers';

type ListKind = 'items' | 'backlog';

export interface LocatedAgendaItem {
  item: AgendaItemRecord;
  pageIndex: number;
  list: ListKind;
  index: number;
}

export interface OptimisticItemChange {
  id: string;
  before: LocatedAgendaItem | null;
  after: LocatedAgendaItem | null;
}

export interface OptimisticStreamChange {
  before: AgendaPages;
  after: AgendaPages;
  changes: OptimisticItemChange[];
}

function listOf(
  page: AgendaPages['pages'][number],
  list: ListKind,
): AgendaItemRecord[] {
  return list === 'items' ? page.items : (page.backlog ?? []);
}

function indexPages(data: AgendaPages): Map<string, LocatedAgendaItem> {
  const located = new Map<string, LocatedAgendaItem>();
  data.pages.forEach((page, pageIndex) => {
    page.items.forEach((item, index) => {
      if (!located.has(item.id)) {
        located.set(item.id, { item, pageIndex, list: 'items', index });
      }
    });
    (page.backlog ?? []).forEach((item, index) => {
      if (!located.has(item.id)) {
        located.set(item.id, { item, pageIndex, list: 'backlog', index });
      }
    });
  });
  return located;
}

export function diffAgendaPages(
  before: AgendaPages,
  after: AgendaPages,
): OptimisticStreamChange {
  const beforeIndex = indexPages(before);
  const afterIndex = indexPages(after);
  const ids = new Set([...beforeIndex.keys(), ...afterIndex.keys()]);
  const changes: OptimisticItemChange[] = [];
  for (const id of ids) {
    const oldLocation = beforeIndex.get(id) ?? null;
    const newLocation = afterIndex.get(id) ?? null;
    if (!oldLocation && !newLocation) continue;
    if (
      oldLocation &&
      newLocation &&
      oldLocation.item === newLocation.item &&
      oldLocation.pageIndex === newLocation.pageIndex &&
      oldLocation.list === newLocation.list &&
      oldLocation.index === newLocation.index
    ) {
      continue;
    }
    changes.push({ id, before: oldLocation, after: newLocation });
  }
  return { before, after, changes };
}

function samePage(
  data: AgendaPages,
  pageIndex: number,
  otherPage: AgendaPages['pages'][number] | undefined,
): boolean {
  const page = data.pages[pageIndex];
  if (!page || !otherPage) return false;
  return page.from === otherPage.from && page.to === otherPage.to;
}

/**
 * Reverts only the items this optimistic write changed, and only those still
 * carrying the exact record/location it painted. Later successful moves of
 * other rows (even peers shifted by this write) are left alone.
 */
export function rollbackAgendaPages(
  current: AgendaPages | undefined,
  change: OptimisticStreamChange,
  forceIds?: ReadonlySet<string>,
): AgendaPages | undefined {
  if (!current) return current;
  const currentIndex = indexPages(current);
  const reverts: OptimisticItemChange[] = [];
  for (const entry of change.changes) {
    const now = currentIndex.get(entry.id) ?? null;
    if (!entry.after) {
      if (!now) reverts.push(entry);
      continue;
    }
    if (!now) continue;
    if (forceIds?.has(entry.id)) {
      if (now.item.local_date !== entry.after.item.local_date) continue;
    } else if (now.item !== entry.after.item) {
      continue;
    }
    const expectedPage = change.after.pages[entry.after.pageIndex];
    if (
      now.list !== entry.after.list ||
      !samePage(current, now.pageIndex, expectedPage)
    ) {
      continue;
    }
    reverts.push(entry);
  }
  if (reverts.length === 0) return current;

  const workingPages = current.pages.map((page) => ({
    ...page,
    items: page.items.slice(),
    backlog: (page.backlog ?? []).slice(),
  }));

  for (const entry of reverts) {
    for (const page of workingPages) {
      const itemIndex = page.items.findIndex((item) => item.id === entry.id);
      if (itemIndex >= 0) page.items.splice(itemIndex, 1);
      const backlogIndex = page.backlog.findIndex(
        (item) => item.id === entry.id,
      );
      if (backlogIndex >= 0) page.backlog.splice(backlogIndex, 1);
    }
  }

  const groups = new Map<
    string,
    {
      targetPageIndex: number;
      beforePageIndex: number;
      list: ListKind;
      entries: LocatedAgendaItem[];
    }
  >();
  for (const entry of reverts) {
    const old = entry.before;
    if (!old) continue;
    const beforePage = change.before.pages[old.pageIndex];
    if (!beforePage) continue;
    const targetPageIndex = workingPages.findIndex(
      (page) => page.from === beforePage.from && page.to === beforePage.to,
    );
    if (targetPageIndex < 0) continue;
    const key = `${targetPageIndex}:${old.list}`;
    const group = groups.get(key);
    if (group) {
      group.entries.push(old);
    } else {
      groups.set(key, {
        targetPageIndex,
        beforePageIndex: old.pageIndex,
        list: old.list,
        entries: [old],
      });
    }
  }

  for (const group of groups.values()) {
    const beforePage = change.before.pages[group.beforePageIndex];
    const beforeItems = listOf(beforePage, group.list);
    const beforeOrder = new Map(
      beforeItems.map((item, index) => [item.id, index]),
    );
    const targetArray =
      group.list === 'items'
        ? workingPages[group.targetPageIndex].items
        : workingPages[group.targetPageIndex].backlog;
    const sorted = [...group.entries].sort((a, b) => a.index - b.index);
    for (const restored of sorted) {
      let insertAt = targetArray.length;
      for (let i = 0; i < targetArray.length; i += 1) {
        const existingOrder =
          beforeOrder.get(targetArray[i].id) ?? Number.POSITIVE_INFINITY;
        if (existingOrder > restored.index) {
          insertAt = i;
          break;
        }
      }
      targetArray.splice(insertAt, 0, restored.item);
    }
  }

  return { ...current, pages: workingPages };
}

export function restorePartialAgendaPages(
  current: AgendaPages | undefined,
  change: OptimisticStreamChange,
  itemId: string,
  task: NonNullable<AgendaItemRecord['task']>,
  mode: 'on-today' | 'as-is',
  today: string,
): AgendaPages | undefined {
  if (!current) return current;
  const rolled = rollbackAgendaPages(current, change, new Set([itemId]));
  if (!rolled) return rolled;
  const withTask = (entry: AgendaItemRecord): AgendaItemRecord =>
    entry.task ? { ...entry, task } : entry;
  return mode === 'on-today'
    ? placeUndatedTaskOnToday(rolled, itemId, today, withTask)
    : updateStreamItem(rolled, itemId, withTask);
}
