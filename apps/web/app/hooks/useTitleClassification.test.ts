import { after, afterEach, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { installDom } from '../modules/calendar/components/install-dom';

installDom();
(globalThis as { __API_BASE_URL__?: string }).__API_BASE_URL__ = '';

let useTitleClassification: typeof import('./useTitleClassification').useTitleClassification;
let act: typeof import('@testing-library/react').act;
let cleanup: typeof import('@testing-library/react').cleanup;
let renderHook: typeof import('@testing-library/react').renderHook;
let waitFor: typeof import('@testing-library/react').waitFor;

let fetchCalls = 0;
const originalFetch = globalThis.fetch;

function classifyBody(title: string) {
  if (title === 'Foo') {
    return {
      Matched: {
        category: {
          id: 'cat-work',
          title: 'Work',
          slug: 'work',
          list_id: 'list-1',
          inherited_list_id: 'list-1',
          is_untracked: false,
          color: '#2a5c8a',
        },
        prefix: '',
        suffix: '',
        persist_title: 'Foo',
        display_title: 'Foo',
      },
    };
  }
  return {
    Untracked: {
      conflict: false,
      categories: [],
      prefix: '',
      suffix: '',
      persist_title: title,
      display_title: title,
    },
  };
}

before(async () => {
  globalThis.fetch = (async (input) => {
    fetchCalls += 1;
    const url = new URL(String(input), 'http://localhost');
    const title = url.searchParams.get('title') ?? '';
    return {
      ok: true,
      status: 200,
      text: async () => JSON.stringify(classifyBody(title)),
    } as Response;
  }) as typeof fetch;
  const rtl = await import('@testing-library/react');
  act = rtl.act;
  cleanup = rtl.cleanup;
  renderHook = rtl.renderHook;
  waitFor = rtl.waitFor;
  useTitleClassification = (await import('./useTitleClassification'))
    .useTitleClassification;
});

afterEach(() => {
  cleanup();
  fetchCalls = 0;
});

after(() => {
  globalThis.fetch = originalFetch;
});

function setup() {
  return renderHook(
    ({
      title,
      classifyTitle,
      blurNonce,
    }: {
      title: string;
      classifyTitle: string;
      blurNonce: number;
    }) =>
      useTitleClassification({
        title,
        classifyTitle,
        categoryId: null,
        active: true,
        resetKey: 'open:new',
        blurNonce,
      }),
    {
      initialProps: { title: 'Foo', classifyTitle: 'Foo', blurNonce: 0 },
    },
  );
}

test('useTitleClassification: blur nonce replays a cached match without refetching', async () => {
  const { result, rerender } = setup();
  await waitFor(() => assert.equal(result.current.state, 'matched'));
  assert.equal(fetchCalls, 1);
  const first = result.current;

  act(() => rerender({ title: 'Foo', classifyTitle: 'Foo', blurNonce: 1 }));
  await waitFor(() => assert.notEqual(result.current, first));
  assert.equal(result.current.state, 'matched');
  assert.equal(fetchCalls, 1);

  act(() => rerender({ title: 'Bar', classifyTitle: 'Bar', blurNonce: 2 }));
  await waitFor(() => assert.equal(result.current.state, 'nomatch'));
  assert.equal(fetchCalls, 2);

  act(() => rerender({ title: 'Foo', classifyTitle: 'Foo', blurNonce: 3 }));
  await waitFor(() => assert.equal(result.current.state, 'matched'));
  assert.equal(fetchCalls, 2);
});
