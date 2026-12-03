// Measurements taken in the page at one state: layout contract, always-visible elements, reading load.
import axe from 'axe-core';
import type { Page } from '@playwright/test';
import { finishAnimations } from './harness.ts';

/** Elements that must be fully in the viewport and not covered at every state. */
export const ALWAYS_VISIBLE: Array<[string, string]> = [
  ['slots in use', '[data-ux-region="slots"]'],
  ['headroom control', '[data-ux-region="headroom"]'],
  ['queue length', '[data-ux-region="queue"]'],
  ['connection state', '[data-ux-region="connection"]'],
];

/** The same on the cluster start page: its connection mark and headline numbers. */
export const ALWAYS_VISIBLE_CLUSTER: Array<[string, string]> = [
  ['connection state', '[data-ux-region="connection"]'],
  ['running jobs', '[data-ux-region="running"]'],
  ['queue length', '[data-ux-region="queue"]'],
  ['CPUs in use', '[data-ux-region="cpus"]'],
];

/** Fallbacks for a page without region marks: the header and its slider. */
const LEGACY: Array<[string, string]> = [
  ['header', 'header'],
  ['headroom control', 'header input[type=range]'],
];

/** Elements allowed to scroll on their own: the output pane's text. */
const SCROLL_ALLOWED = ['pre'];

export interface Probe {
  doc_hscroll: number;
  /** Innermost elements running past the right edge when the page scrolls sideways. */
  past_viewport: string[];
  /** Children wider than their panel (main column, section, output pane bar). */
  past_box: string[];
  scrollers: string[];
  clipped_without_full_value: string[];
  hidden_always_visible: string[];
  words_in_view: number;
  axe_serious: string[];
}

/** The WCAG levels the gate holds. */
const AXE_TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'];

/**
 * The serious and critical axe-core violations of the page as it is now. The axe-core source goes
 * into a page once and every state of that page is checked by it: loading it for each state, and
 * again in a second page that only merges the result, took about two thirds of a state's time.
 */
export async function axeSerious(page: Page): Promise<string[]> {
  // A row that fades in is checked once it is in: axe measured its colour mid-transition and saw
  // too little contrast in the 0.31.0 release gate. A finite animation is moved to its end at once,
  // not waited for on the machine's clock (#191: the cluster page's enter transitions held each
  // test about 1.3 s). Endless animations (lanes, pulses) run on.
  await finishAnimations(page);
  const run = (): Promise<string[] | null> =>
    page.evaluate(async (tags) => {
      const inPage = (window as unknown as { axe?: typeof axe }).axe;
      if (!inPage) return null;
      // Only the violations are read: axe-core then builds no selector and no node list for the
      // rules that pass, 12 to 16 % of its time at a state (#191). The violations are the same.
      const result = await inPage.run(document, { runOnly: { type: 'tag', values: tags }, resultTypes: ['violations'] });
      return result.violations
        .filter((v) => v.impact === 'serious' || v.impact === 'critical')
        .map((v) => `${v.id} (${v.nodes.length}): ${v.nodes.slice(0, 2).map((n) => n.target.join(' ')).join(', ')}`);
    }, AXE_TAGS);
  const first = await run();
  if (first) return first;
  await page.evaluate(axe.source);
  const second = await run();
  if (!second) throw new Error('axe-core did not load into the page');
  return second;
}

export async function probe(page: Page): Promise<Probe> {
  const marked = (await page.locator('[data-ux-region]').count()) > 0;
  const cluster = (await page.locator('[data-ux-view="cluster"]').count()) > 0;
  const layout = await page.evaluate(
    ({ always, allowed }) => {
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      const name = (el: Element): string => {
        const id = el.id ? `#${el.id}` : '';
        const cls = el.classList.length ? `.${[...el.classList].join('.')}` : '';
        return `${el.tagName.toLowerCase()}${id}${cls}`;
      };
      const scrollers: string[] = [];
      const clipped: string[] = [];
      for (const el of document.body.querySelectorAll('*')) {
        const cs = getComputedStyle(el);
        if (cs.display === 'none' || cs.visibility === 'hidden') continue;
        const he = el as HTMLElement;
        const scrollsX = (cs.overflowX === 'auto' || cs.overflowX === 'scroll') && he.scrollWidth > he.clientWidth + 1;
        const scrollsY = (cs.overflowY === 'auto' || cs.overflowY === 'scroll') && he.scrollHeight > he.clientHeight + 1;
        if ((scrollsX || scrollsY) && !allowed.includes(el.tagName.toLowerCase())) scrollers.push(name(el));
        if (cs.textOverflow === 'ellipsis' && he.scrollWidth > he.clientWidth + 1) {
          const full = (he.textContent ?? '').trim();
          const title = he.getAttribute('title') ?? '';
          if (!title.includes(full)) clipped.push(`${name(el)}: ${full.slice(0, 40)}`);
        }
      }
      const hidden: string[] = [];
      for (const [label, sel] of always) {
        const el = document.querySelector(sel);
        if (!el) {
          hidden.push(`${label}: missing`);
          continue;
        }
        const r = el.getBoundingClientRect();
        if (r.left < 0 || r.top < 0 || r.right > vw + 0.5 || r.bottom > vh + 0.5 || r.width === 0) {
          hidden.push(`${label}: outside the viewport`);
          continue;
        }
        const at = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
        if (!at || !(el === at || el.contains(at))) hidden.push(`${label}: covered`);
      }
      let words = 0;
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      const range = document.createRange();
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        const text = n.textContent?.trim() ?? '';
        if (!text) continue;
        const p = n.parentElement;
        if (!p || p.closest('[hidden]')) continue;
        const cs = getComputedStyle(p);
        if (cs.visibility === 'hidden' || cs.display === 'none') continue;
        range.selectNodeContents(n);
        const r = range.getBoundingClientRect();
        if (r.width === 0 || r.bottom <= 0 || r.top >= vh || r.right <= 0 || r.left >= vw) continue;
        words += text.split(/\s+/).length;
      }
      // Content wider than its panel: hidden under the output pane or cut, though the page does not scroll.
      const pastBox: string[] = [];
      for (const box of document.querySelectorAll('main > div, main section, aside .bar')) {
        const b = box.getBoundingClientRect();
        for (const child of box.children) {
          const c = child.getBoundingClientRect();
          if (c.width > 0 && c.right > b.right + 1) {
            const label = child.previousElementSibling?.tagName === 'H2' ? ` (${child.previousElementSibling.textContent?.slice(0, 24)})` : '';
            pastBox.push(`${name(box)} > ${name(child)}${label} by ${Math.round(c.right - b.right)}px`);
          }
        }
      }
      const past: string[] = [];
      if (document.documentElement.scrollWidth > vw) {
        for (const el of document.body.querySelectorAll('*')) {
          if (el.getBoundingClientRect().right <= vw + 0.5) continue;
          const kids = [...el.children].some((c) => c.getBoundingClientRect().right > vw + 0.5);
          if (!kids) past.push(`${name(el.parentElement ?? el)} > ${name(el)}`);
          if (past.length >= 3) break;
        }
      }
      return {
        doc_hscroll: Math.max(0, document.documentElement.scrollWidth - vw),
        past_viewport: past,
        past_box: pastBox,
        scrollers,
        clipped_without_full_value: clipped,
        hidden_always_visible: hidden,
        words_in_view: words,
      };
    },
    { always: cluster ? ALWAYS_VISIBLE_CLUSTER : marked ? ALWAYS_VISIBLE : LEGACY, allowed: SCROLL_ALLOWED },
  );
  return { ...layout, axe_serious: await axeSerious(page) };
}

/** Installed before page scripts: sums layout shifts not caused by input. */
export function clsObserver(): void {
  const w = window as unknown as { __uxCls: number };
  w.__uxCls = 0;
  new PerformanceObserver((list) => {
    for (const e of list.getEntries() as Array<PerformanceEntry & { value: number; hadRecentInput: boolean }>) {
      if (!e.hadRecentInput) w.__uxCls += e.value;
    }
  }).observe({ type: 'layout-shift', buffered: true });
}

export const layoutShift = (page: Page): Promise<number> =>
  page.evaluate(() => (window as unknown as { __uxCls: number }).__uxCls);
