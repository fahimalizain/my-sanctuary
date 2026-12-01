// Mount tests for QuotesSection (Daily Inspiration strip + full-quote dialog).
// DOM must exist before the component module is imported — installDom() then
// dynamic import.

import { afterEach, before, beforeEach, mock, test } from 'node:test';
import assert from 'node:assert/strict';
import { createElement, type ComponentType } from 'react';
import { installDom } from '../modules/calendar/components/install-dom';

installDom();

type Quote = { text: string; author: string };

type QuotesSectionProps = {
  quotes: Quote[];
  className?: string;
};

/** Noon UTC keeps the civil day unambiguous in every time zone. */
const FIXED_NOW = Date.UTC(2026, 0, 1, 12);

// Inline fixtures (never the real catalog).
const QUOTES: Quote[] = [
  {
    text: 'We are what we repeatedly do. Excellence, then, is not an act but a habit; it is the steady accumulation of small choices made well, day after day, long after the first enthusiasm has faded and only the practice is left to carry us.',
    author: 'Will Durant',
  },
  {
    text: 'Discipline is choosing between what you want now and what you want most.',
    author: 'Abraham Lincoln',
  },
  {
    text: 'The obstacle is the way.',
    author: 'Marcus Aurelius',
  },
];

let QuotesSection: ComponentType<QuotesSectionProps>;
let QUOTE_ADVANCE_MS: number;
let civilToday: () => string;
let dailyQuoteIndex: (day: string, length: number) => number;
let act: typeof import('@testing-library/react').act;
let cleanup: () => void;
let fireEvent: typeof import('@testing-library/react').fireEvent;
let render: typeof import('@testing-library/react').render;
let screen: typeof import('@testing-library/react').screen;

before(async () => {
  const rtl = await import('@testing-library/react');
  act = rtl.act;
  cleanup = rtl.cleanup;
  fireEvent = rtl.fireEvent;
  render = rtl.render;
  screen = rtl.screen;
  const mod = await import('./QuotesSection');
  QuotesSection = mod.QuotesSection;
  QUOTE_ADVANCE_MS = mod.QUOTE_ADVANCE_MS;
  dailyQuoteIndex = mod.dailyQuoteIndex;
  const civil = await import('@/app/modules/routines/rrule-preview');
  civilToday = civil.civilToday;
});

// The strip seeds itself from the civil date, so the clock is pinned. Radix
// only needs real animations, which is why `setTimeout` is left alone.
beforeEach(() => {
  mock.timers.enable({ apis: ['setInterval', 'Date'], now: FIXED_NOW });
});

afterEach(() => {
  cleanup();
  mock.timers.reset();
});

/** The quote `offset` steps after the day's seeded start. */
function at(offset: number): Quote {
  const start = dailyQuoteIndex(civilToday(), QUOTES.length);
  return QUOTES[(start + offset) % QUOTES.length];
}

function mount(quotes: Quote[] = QUOTES) {
  render(createElement(QuotesSection, { quotes }));
}

/**
 * The strip lives in an `aria-hidden` subtree while the modal dialog is open
 * (Radix hides its siblings), so role queries cannot reach it. Query the
 * attribute instead.
 */
function stripButton(): HTMLElement {
  const button = document.querySelector<HTMLElement>(
    '[aria-label="Read full quote"]',
  );
  assert.ok(button, 'the strip quote button must be rendered');
  return button;
}

function stripText(): string {
  return stripButton().textContent ?? '';
}

function dialogText(): string {
  return screen.getByRole('dialog').textContent ?? '';
}

/**
 * Presence is checked as a boolean on purpose: a failing `assert.equal(el,
 * null)` builds its message by inspecting the jsdom element, which burns tens
 * of seconds of CPU and hides the assertion message.
 */
function isDialogOpen(): boolean {
  return screen.queryByRole('dialog') !== null;
}

/** The interval callback sets React state outside a React event. */
function tickTimers(ms: number): Promise<void> {
  return act(async () => {
    mock.timers.tick(ms);
  });
}

test('renders the seeded quote in the strip', () => {
  mount();

  const button = screen.getByRole('button', { name: 'Read full quote' });
  assert.equal(button.getAttribute('aria-haspopup'), 'dialog');
  assert.equal(button.getAttribute('aria-expanded'), 'false');

  assert.ok(stripText().includes(at(0).text));
  assert.ok(stripText().includes(at(0).author));
});

test('advances only after QUOTE_ADVANCE_MS', async () => {
  mount();

  await tickTimers(10_000);
  assert.ok(
    stripText().includes(at(0).text),
    'still on the seeded quote after 10s',
  );

  await tickTimers(QUOTE_ADVANCE_MS);
  assert.ok(stripText().includes(at(1).text), 'next quote after 60s');
  assert.equal(stripText().includes(at(0).text), false);
});

test('clicking the quote opens the full quote in a dialog', () => {
  mount();

  fireEvent.click(stripButton());

  const dialog = screen.getByRole('dialog');
  assert.ok(dialog.textContent?.includes(at(0).text));
  assert.ok(dialog.textContent?.includes(`— ${at(0).author}`));
  assert.ok(dialog.textContent?.includes('Daily Inspiration'));
  assert.equal(stripButton().getAttribute('aria-expanded'), 'true');

  // The full quote is never clamped, and stays selectable for copying.
  const quoteParagraph = Array.from(dialog.querySelectorAll('p')).find(
    (paragraph) => paragraph.textContent === `“${at(0).text}”`,
  );
  assert.ok(quoteParagraph, 'the dialog body holds the whole quote');
  assert.ok(quoteParagraph.className.includes('selectable'));
  assert.equal(quoteParagraph.className.includes('line-clamp'), false);

  // The strip keeps showing the same quote behind the dialog.
  assert.ok(stripText().includes(at(0).text));
});

test('Next advances the strip without opening the dialog', () => {
  mount();

  // Mobile and desktop chevrons are both in the DOM; CSS only hides one.
  const nextButtons = screen.getAllByRole('button', { name: 'Next quote' });
  assert.equal(nextButtons.length, 2);

  fireEvent.click(nextButtons[0]);

  assert.equal(
    isDialogOpen(),
    false,
    'stepping the carousel must not open the dialog',
  );
  assert.ok(stripText().includes(at(1).text));
});

test('auto-advance pauses while reading and restarts once closed', async () => {
  mount();

  fireEvent.click(stripButton());

  await tickTimers(QUOTE_ADVANCE_MS);
  assert.ok(
    dialogText().includes(at(0).text),
    'the open dialog keeps its quote',
  );
  assert.ok(
    stripText().includes(at(0).text),
    'the strip does not swap underneath the reader',
  );

  fireEvent.click(screen.getByRole('button', { name: 'Close' }));

  await tickTimers(QUOTE_ADVANCE_MS);
  assert.ok(
    stripText().includes(at(1).text),
    'closing starts a fresh interval',
  );
});

test('an in-progress text selection does not open the dialog', () => {
  const original = window.getSelection;
  window.getSelection = (() => ({
    toString: () => at(0).text,
  })) as unknown as typeof window.getSelection;
  try {
    mount();

    fireEvent.click(stripButton());
    assert.equal(
      isDialogOpen(),
      false,
      'copying the visible quote must not open the dialog',
    );
  } finally {
    window.getSelection = original;
  }

  // The same click without a selection still opens it.
  fireEvent.click(stripButton());
  assert.equal(isDialogOpen(), true);
});

test('another day opens on another quote', () => {
  mount();
  const today = stripText();
  cleanup();

  // Two days: the seed differs for every civil date `FIXED_NOW` can land on.
  mock.timers.setTime(FIXED_NOW + 2 * 86_400_000);
  mount();

  assert.notEqual(stripText(), today);
});

test('dailyQuoteIndex does not walk one quote per day', () => {
  // Consecutive days must land far apart, or a daily visitor keeps re-reading
  // the same window.
  const length = 2801;
  const gap = (a: number, b: number) => {
    const direct = Math.abs(a - b);
    return Math.min(direct, length - direct);
  };

  let previous = dailyQuoteIndex('2026-01-01', length);
  for (let day = 2; day <= 31; day++) {
    const index = dailyQuoteIndex(
      `2026-01-${String(day).padStart(2, '0')}`,
      length,
    );
    assert.ok(
      gap(previous, index) > 1,
      `day ${day} starts adjacent to day ${day - 1}`,
    );
    previous = index;
  }
});

test('dailyQuoteIndex spreads across the catalog over a year', () => {
  const length = 2801;
  const starts = new Set<number>();
  for (let offset = 0; offset < 365; offset++) {
    const date = new Date(Date.UTC(2026, 0, 1) + offset * 86_400_000)
      .toISOString()
      .slice(0, 10);
    const index = dailyQuoteIndex(date, length);
    assert.ok(
      Number.isInteger(index) && index >= 0 && index < length,
      `${date} produced ${index}`,
    );
    starts.add(index);
  }
  assert.ok(starts.size > 300, `only ${starts.size} distinct starts in 2026`);
});

test('dailyQuoteIndex survives a malformed day', () => {
  assert.equal(dailyQuoteIndex('', 2801), 0);
});
