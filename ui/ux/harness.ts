// Drives the built page through a scenario with no daemon: fixed responses, a fake EventSource, a fixed clock.
import type { Page } from '@playwright/test';
import type { Scenario } from './scenarios.ts';
import { EMPTY_USAGE, T0 } from './scenarios.ts';

/** DejaVu Sans: installed with Playwright's browser dependencies, and wider than Noto Sans. */
export const FONT_CSS = "body, button, input, select { font-family: 'DejaVu Sans', sans-serif !important; }";

interface Outputs {
  [id: string]: { chunks: Array<{ t: string; b: string }>; end: string };
}

/**
 * Installed before any page script: `EventSource` is replaced; `window.__ux.push` delivers to open
 * streams; `window.__ux.settle` resolves when the page shows the state after a step.
 */
function fakeEventSource(outputs: Outputs): void {
  type Listener = (ev: MessageEvent<string>) => void;
  const sources: FakeES[] = [];
  class FakeES extends EventTarget {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSED = 2;
    url: string;
    readyState = 0;
    onopen: ((ev: Event) => void) | null = null;
    onmessage: Listener | null = null;
    onerror: ((ev: Event) => void) | null = null;
    constructor(url: string | URL) {
      super();
      this.url = String(url);
      sources.push(this);
      setTimeout(() => {
        this.readyState = 1;
        this.onopen?.(new Event('open'));
        // A node's own job is asked with its node named; its output is kept under `<node>/<id>`.
        const m = /jobs\/(\d+)\/output(?:\?node=([^&]+))?$/.exec(this.url);
        const out = m ? outputs[m[2] ? `${decodeURIComponent(m[2])}/${m[1]}` : m[1]] : undefined;
        if (out) {
          for (const c of out.chunks) this.emit('message', JSON.stringify(c));
          if (out.end !== '') this.emit('end', JSON.stringify({ msg: out.end }));
        }
      }, 0);
    }
    emit(type: string, data: string): void {
      if (this.readyState !== 1) return;
      const ev = new MessageEvent<string>(type, { data });
      if (type === 'message') this.onmessage?.(ev);
      this.dispatchEvent(ev);
    }
    close(): void {
      this.readyState = 2;
    }
  }
  // Requests in flight. One ends a task after its body was read, so the page has used the answer by then.
  let inFlight = 0;
  const idle: Array<() => void> = [];
  const fetchPage = window.fetch.bind(window);
  window.fetch = (...args: Parameters<typeof fetch>) => {
    inFlight++;
    const ended = (): void => {
      setTimeout(() => {
        inFlight--;
        if (inFlight === 0) for (const f of idle.splice(0)) f();
      }, 0);
    };
    const res = fetchPage(...args);
    res.then((r) => r.clone().arrayBuffer()).then(ended, ended);
    return res;
  };
  const noRequest = (): Promise<void> => (inFlight === 0 ? Promise.resolve() : new Promise((ok) => idle.push(ok)));
  let changes = 0;
  new MutationObserver((list) => {
    changes += list.length;
  }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
  const frame = (): Promise<void> => new Promise((ok) => requestAnimationFrame(() => ok()));
  const w = window as unknown as { EventSource: unknown; __ux: unknown };
  w.EventSource = FakeES;
  w.__ux = {
    push(suffix: string, data: string): void {
      for (const src of sources) if (src.url.endsWith(suffix)) src.emit('message', data);
    },
    reconnect(): void {
      for (const src of sources) if (src.url.endsWith('api/events')) src.onopen?.(new Event('open'));
    },
    async settle(frames: number): Promise<number> {
      await noRequest();
      // One frame draws the change, canvases included; then the page is settled at the first frame
      // that changed nothing in the document and left no request in flight.
      await frame();
      for (let n = 1; n < frames; n++) {
        const before = changes;
        await frame();
        if (changes === before && inFlight === 0) return n + 1;
      }
      return frames;
    },
  };
}

/**
 * Moves every finite animation of the page to its end at once (a row's fade, a sheet's slide), so
 * a test reads the state after it without waiting on the machine's clock (#191). Endless
 * animations (lanes, pulses) run on.
 */
export const finishAnimations = (page: Page): Promise<void> =>
  page.evaluate(() => {
    for (const a of document.getAnimations()) {
      if (a.playState !== 'running' || a.effect?.getTiming().iterations === Infinity) continue;
      try {
        a.finish();
      } catch {
        /* no end to move to */
      }
    }
  });

/** Time of the page's timers that passes in a step: the page's clock timer runs every 1 s. */
export const STEP_MS = 1100;
/** The most frames a step waits for a frame that changes nothing: 1 s of frames. */
export const SETTLE_FRAMES = 60;

export interface Opened {
  /** Bodies of every `PUT api/limits`. */
  limitPuts: unknown[];
  /** Simulated seconds since the scenario started. */
  elapsed: () => number;
  /** Applies the next step: its events, then the clock. Returns false after the last. */
  step: () => Promise<boolean>;
  /** Index of the step applied last; -1 before the first. */
  index: () => number;
  /** Frames each step waited for the page to settle; `SETTLE_FRAMES` when it did not. */
  settled: number[];
  /** After an action: every finite animation ends, then no request is in flight and a frame changes nothing. */
  settle: () => Promise<void>;
}

/** Opens the built page on `base` with every API answered from `sc`. */
export async function open(page: Page, base: string, sc: Scenario): Promise<Opened> {
  const outputs: Outputs = {};
  for (const [id, o] of Object.entries(sc.output)) outputs[id] = o;
  await page.addInitScript(fakeEventSource, outputs);
  await page.clock.setFixedTime(T0);
  await page.emulateMedia({ reducedMotion: 'reduce' });
  const limitPuts: unknown[] = [];
  await page.route('**/api/state', (r) => r.fulfill({ json: sc.state }));
  await page.route('**/api/history', (r) => r.fulfill({ json: sc.history }));
  await page.route('**/api/chart-history', (r) => sc.chartHistory
    ? r.fulfill({ json: sc.chartHistory }) : r.fulfill({ status: 404, body: '' }));
  await page.route('**/api/cache-history', (r) => sc.cacheHistory
    ? r.fulfill({ json: sc.cacheHistory }) : r.fulfill({ status: 404, body: 'slot: no such API path\n' }));
  await page.route('**/api/cache-day', (r) => sc.cacheDay
    ? r.fulfill({ json: sc.cacheDay }) : r.fulfill({ status: 404, body: 'slot: no such API path\n' }));
  await page.route('**/api/usage**', (r) => r.fulfill({
    json: (new URL(r.request().url()).searchParams.get('by') === 'session' ? sc.usageSessions : undefined) ?? sc.usage ?? EMPTY_USAGE,
  }));
  await page.route('**/api/nodes', (r) => sc.nodes
    ? r.fulfill({ json: sc.nodes }) : r.fulfill({ status: 404, body: 'slot: no such API path\n' }));
  await page.route('**/api/limits', async (r) => {
    const body = r.request().postDataJSON() as { headroom_percent: number };
    limitPuts.push(body);
    if (sc.task?.kind === 'set-headroom' && sc.task.fails) {
      return r.fulfill({ status: 200, contentType: 'text/html', body: '<!doctype html><title>slot</title>' });
    }
    const h = body.headroom_percent;
    const tokens = sc.state.tokens;
    return r.fulfill({
      json: {
        headroom_percent: h, effective_tokens: Math.max(1, Math.round((tokens * (100 - h)) / 100)),
        tokens, cpu_quota_percent: h ? (100 - h) * sc.state.cores : null, systemd: true,
      },
    });
  });
  // One wide font on every host: the workstation's sans-serif is narrower than CI's, and a layout
  // that fits only the narrower one passed here and failed there (UXF-016).
  await page.addInitScript((css) => {
    document.addEventListener('DOMContentLoaded', () => {
      const st = document.createElement('style');
      st.textContent = css;
      document.head.appendChild(st);
    });
  }, FONT_CSS);
  // The job tables, charts and output are at `#jobs`; the cluster start page is the page without a fragment.
  await page.goto(sc.view === 'cluster' ? base : `${base}#jobs`);
  await page.waitForFunction(() => document.querySelector('header h1')?.textContent?.includes('workstation'));
  await page.locator('main').waitFor();
  let i = -1;
  let elapsed = 0;
  const settled: number[] = [];
  const quiet = (): Promise<number> =>
    page.evaluate((n) => (window as unknown as { __ux: { settle(n: number): Promise<number> } }).__ux.settle(n), SETTLE_FRAMES);
  return {
    limitPuts,
    elapsed: () => elapsed,
    index: () => i,
    settled,
    settle: async () => {
      await finishAnimations(page);
      await quiet();
      // A leaving row is removed when its transition ends, one frame after it was finished.
      await finishAnimations(page);
      await quiet();
    },
    step: async () => {
      if (i + 1 >= sc.steps.length) return false;
      i++;
      const st = sc.steps[i];
      for (const ev of st.events) {
        await page.evaluate((d) => (window as unknown as { __ux: { push(s: string, d: string): void } }).__ux.push('api/events', d), JSON.stringify(ev));
      }
      elapsed += st.dt_s;
      await page.clock.setFixedTime(T0 + elapsed * 1000);
      // The 1.1 s a step took, without the wait: every timer of the page due in that time runs now,
      // once (the store reads the clock in a 1 s timer), then the page's requests end and a frame
      // passes that changes nothing.
      await page.clock.fastForward(STEP_MS);
      settled.push(await quiet());
      return true;
    },
  };
}
