import { useEffect, useState } from 'react';

export interface VisualViewportBox {
  top: number;
  height: number;
}

// iOS Safari overlays the keyboard without resizing the layout viewport, so
// `position: fixed; bottom: 0` ends up under it. Track the visual viewport
// (in layout-viewport coordinates, which is what `fixed` uses) instead.
export function useVisualViewport(enabled = true): VisualViewportBox | null {
  const [box, setBox] = useState<VisualViewportBox | null>(null);

  useEffect(() => {
    const vv =
      typeof window === 'undefined' ? undefined : window.visualViewport;
    if (!enabled || !vv) {
      setBox(null);
      return;
    }
    let raf = 0;
    const update = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(() => {
        const next = { top: Math.max(0, vv.offsetTop), height: vv.height };
        setBox((prev) =>
          prev && prev.top === next.top && prev.height === next.height
            ? prev
            : next,
        );
      });
    };
    update();
    vv.addEventListener('resize', update);
    vv.addEventListener('scroll', update);
    return () => {
      cancelAnimationFrame(raf);
      vv.removeEventListener('resize', update);
      vv.removeEventListener('scroll', update);
    };
  }, [enabled]);

  return box;
}
