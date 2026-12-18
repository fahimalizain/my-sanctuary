import { useCallback, useEffect, useRef, useState } from 'react';
import type { AgendaItemRecord } from '../../types';

/** Open state shared by a day's collapsed sections (Waiting, Completed,
 *  Skipped): collapsed by default, opened by Show's highlight in the same
 *  render, auto-opened when a row arrives in the section, and reset once the
 *  section empties. */
export function useCollapsedSection(
  rows: AgendaItemRecord[],
  highlightedItemId: string | null,
): { expanded: boolean; toggle: () => void } {
  const [open, setOpen] = useState(false);
  const highlighted =
    highlightedItemId !== null &&
    rows.some((entry) => entry.id === highlightedItemId);
  useEffect(() => {
    if (highlighted) setOpen(true);
  }, [highlighted]);
  const previousCount = useRef(rows.length);
  useEffect(() => {
    if (rows.length > previousCount.current) setOpen(true);
    previousCount.current = rows.length;
  }, [rows.length]);
  useEffect(() => {
    if (rows.length === 0) setOpen(false);
  }, [rows.length]);
  const toggle = useCallback(() => setOpen((value) => !value), []);
  return { expanded: open || highlighted, toggle };
}
