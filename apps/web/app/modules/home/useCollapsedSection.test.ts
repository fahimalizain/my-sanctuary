// Open/close rules for a day's collapsed sections (Waiting, Completed,
// Skipped): collapsed by default, toggleable, expanded in the same render as
// Show's highlight, auto-opened when a row arrives, and reset when emptied.
// DOM must exist before the hook module is imported — installDom() then a
// dynamic import, matching the other hook tests.

import { after, afterEach, before, test } from 'node:test';
import assert from 'node:assert/strict';
import type { AgendaItemRecord } from '../../types';
import { installDom } from '../calendar/components/install-dom';

installDom();

let useCollapsedSection: typeof import('./useCollapsedSection').useCollapsedSection;
let act: typeof import('@testing-library/react').act;
let cleanup: () => void;
let renderHook: typeof import('@testing-library/react').renderHook;

before(async () => {
  const rtl = await import('@testing-library/react');
  act = rtl.act;
  cleanup = rtl.cleanup;
  renderHook = rtl.renderHook;
  useCollapsedSection = (await import('./useCollapsedSection'))
    .useCollapsedSection;
});

afterEach(() => {
  cleanup();
});

after(() => {
  cleanup();
});

const row = (id: string) => ({ id }) as unknown as AgendaItemRecord;

function setup(
  rows: AgendaItemRecord[],
  highlightedItemId: string | null = null,
) {
  return renderHook(
    ({
      rows: nextRows,
      highlighted,
    }: {
      rows: AgendaItemRecord[];
      highlighted: string | null;
    }) => useCollapsedSection(nextRows, highlighted),
    { initialProps: { rows, highlighted: highlightedItemId } },
  );
}

test('useCollapsedSection: collapsed by default and toggles open/closed', () => {
  const { result } = setup([row('a')]);
  assert.equal(result.current.expanded, false);
  act(() => result.current.toggle());
  assert.equal(result.current.expanded, true);
  act(() => result.current.toggle());
  assert.equal(result.current.expanded, false);
});

test('useCollapsedSection: a highlight opens it in the same render and sticks', () => {
  const { result, rerender } = setup([row('a')], 'a');
  assert.equal(result.current.expanded, true);
  rerender({ rows: [row('a')], highlighted: null });
  assert.equal(result.current.expanded, true);
});

test('useCollapsedSection: a highlight outside the section does not open it', () => {
  const { result } = setup([row('a')], 'other');
  assert.equal(result.current.expanded, false);
});

test('useCollapsedSection: opening on row arrival and closing when emptied', () => {
  const { result, rerender } = setup([row('a')]);
  assert.equal(result.current.expanded, false);
  rerender({ rows: [row('a'), row('b')], highlighted: null });
  assert.equal(result.current.expanded, true);
  rerender({ rows: [], highlighted: null });
  assert.equal(result.current.expanded, false);
});
