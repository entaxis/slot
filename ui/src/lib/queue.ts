import type { Job, Priority } from '../generated/types.ts';
import { isActive, jobId, jobKey, times } from './job.ts';

const RANK: Record<Priority, number> = { urgent: 0, high: 1, normal: 2, low: 3 };

/** A job's queue level; `normal` from a daemon that predates levels. */
export function level(j: Job): Priority {
  return j.priority ?? 'normal';
}

/** The level as the queue shows it: `high · waited` for a job raised because it waited. */
export function levelText(j: Job): string {
  return j.promoted ? `${level(j)} · waited` : level(j);
}

/**
 * Where a queued job stands inside its level: the daemon's `queue_class` (0 may no longer be passed,
 * 1 predicted short, 2 the others). From a daemon that does not send it, 1 for a job moved ahead and 2
 * for any other, which keeps the order of level, then arrival.
 */
export function servedClass(j: Job): number {
  return j.queue_class ?? (j.ahead ? 1 : 2);
}

/**
 * Queued jobs in the order the pool serves them: urgent, high, normal, then low; inside a level by
 * {@link servedClass}, then oldest request first; id breaks ties.
 */
export function servedQueue(list: Iterable<Job>): Job[] {
  const q: Job[] = [];
  for (const j of list) if (j.state === 'queued') q.push(j);
  return q.sort(
    (a, b) =>
      RANK[level(a)] - RANK[level(b)] || servedClass(a) - servedClass(b) || times(a).queued - times(b).queued || jobId(a) - jobId(b),
  );
}

/** How the daemon starts the reason of a cargo build that waits for another job of its target directory. */
const TARGET = 'target directory ';

/** How the daemon starts the reason of a job held while the pool and the compile cache use more CPUs than the CPU limit. */
const HOST_BUSY = 'host busy';

/** The reason of a remote job whose client waits for its node's draining daemon. */
const NODE_DRAINING = 'node draining';

/** How the daemon starts the reason of a job that waits for a device it needs (`slot --needs gpu`). */
const DEVICE = 'device ';

/** How a remote job's client starts the reason when it waits for a root another job holds on its node (`--root-from`). */
const ROOT = 'root ';

/** What a queued job waits for: a slot, or what the daemon's admission names in `wait_reason`. */
export function waitsFor(j: Job): 'disk space' | 'memory' | 'the CPU limit' | 'a target directory' | 'a device' | 'a draining node' | 'a root on its node' | 'slots' {
  if (!j.wait_reason) return 'slots';
  if (j.wait_reason === NODE_DRAINING) return 'a draining node';
  if (j.wait_reason.startsWith(ROOT)) return 'a root on its node';
  if (j.wait_reason.startsWith(TARGET)) return 'a target directory';
  if (j.wait_reason.startsWith(DEVICE)) return 'a device';
  if (j.wait_reason.startsWith(HOST_BUSY)) return 'the CPU limit';
  return j.wait_reason.includes('filesystem') ? 'disk space' : 'memory';
}

/** The phase a remote job's client names before the job runs on its server. */
const SYNCING = 'syncing';

/**
 * What the client of a remote job does before the job runs there: "syncing to build-1, 1.5 MB read",
 * "queued on build-1"; empty for any other job.
 */
export function phaseText(j: Job): string {
  if (!j.phase) return '';
  const to = j.phase === SYNCING && j.node ? ` to ${j.node}` : '';
  const read = j.read_bytes === undefined ? '' : `, ${(j.read_bytes / 1e6).toFixed(1)} MB read`;
  return `${j.phase}${to}${read}`;
}

/** The phase the daemon gives a node's job whose client on its host ended while the node still lists it. */
const CLIENT_GONE = 'client gone';

/**
 * The first word of a remote job's phase (`syncing`, `queued`, `waiting`), for its state cell; `gone` for
 * a node's job whose client ended; empty without one.
 */
export function phaseWord(j: Job): string {
  const p = j.phase ?? '';
  return p.startsWith(CLIENT_GONE) ? 'gone' : p.split(/[ :]/)[0];
}

/**
 * The daemon's reason as a line of text: "waits for disk space: free space … is below 25 GB",
 * "waits for its target directory: in use by job 12", "waits for device gpu: in use by job 7"; empty
 * for a job that waits for a slot.
 */
export function waitReasonText(j: Job): string {
  if (j.phase) return j.wait_reason ? `${phaseText(j)}, waiting: ${j.wait_reason}` : phaseText(j);
  if (!j.wait_reason) return '';
  if (j.wait_reason.startsWith(TARGET)) return `waits for its target directory: ${j.wait_reason.slice(TARGET.length)}`;
  if (j.wait_reason.startsWith(DEVICE)) return `waits for ${j.wait_reason}`;
  return `waits for ${waitsFor(j)}: ${j.wait_reason}`;
}

/** A queued job's place in the order the pool serves, 1 first, and the queue's length; null when it is not queued. */
export function queuePlace(queue: readonly Job[], key: string): { pos: number; of: number } | null {
  const k = queue.findIndex((j) => jobKey(j) === key);
  return k < 0 ? null : { pos: k + 1, of: queue.length };
}

/**
 * The Queue's heading. It names what the listed jobs wait for, slots last, so it says
 * "waiting for slots" only when no listed job waits for disk space, memory, a target directory or a device.
 */
export function queueHeading(queue: readonly Job[]): string {
  const kinds = (['disk space', 'memory', 'the CPU limit', 'a target directory', 'a device', 'a draining node', 'a root on its node', 'slots'] as const).filter((k) => queue.some((j) => waitsFor(j) === k));
  const what = kinds.length > 1 ? `${kinds.slice(0, -1).join(', ')} and ${kinds[kinds.length - 1]}` : (kinds[0] ?? 'slots');
  return `Queue: waiting for ${what}, by level, oldest first`;
}

/** Nearest-rank percentile (0 < p <= 100) of ascending values; null when empty. */
export function percentile(sorted: readonly number[], p: number): number | null {
  if (!sorted.length) return null;
  const rank = Math.ceil((p / 100) * sorted.length);
  return sorted[Math.min(sorted.length, Math.max(1, rank)) - 1];
}

/** Queue length and the longest current wait in seconds (0 when empty). */
export function queueSummary(queue: readonly Job[], now: number): { length: number; longestS: number } {
  let oldest = Infinity;
  for (const j of queue) oldest = Math.min(oldest, times(j).queued);
  return { length: queue.length, longestS: queue.length ? Math.max(0, (now - oldest) / 1000) : 0 };
}

/** Jobs that failed within the last `windowMs`, and the one that ended last (highest id on a tie). */
export function failedStats(list: Iterable<Job>, now: number, windowMs = 3_600_000): { n: number; newest: Job | undefined } {
  let n = 0;
  let newest: Job | undefined;
  let newestEnd = -Infinity;
  for (const j of list) {
    const ended = times(j).ended;
    if (j.state !== 'failed' || ended === null || ended < now - windowMs) continue;
    n++;
    if (ended > newestEnd || (ended === newestEnd && newest && jobId(j) > jobId(newest))) {
      newest = j;
      newestEnd = ended;
    }
  }
  return { n, newest };
}

export interface WaitStats {
  /** Finished jobs that got a slot, within the window. */
  n: number;
  p50: number | null;
  p90: number | null;
  /** Jobs cancelled while still queued, within the window. */
  gaveUp: number;
}

/**
 * Slot wait (started - enqueued, seconds) over jobs that finished within the
 * last `windowMs`. Jobs cancelled before they started are counted as gave-up,
 * not in the percentiles; other jobs that never started are left out.
 */
export function waitStats(list: Iterable<Job>, now: number, windowMs = 3_600_000): WaitStats {
  const waits: number[] = [];
  let gaveUp = 0;
  for (const j of list) {
    if (isActive(j.state)) continue;
    const t = times(j);
    if (t.ended === null || t.ended < now - windowMs) continue;
    if (t.started !== null) waits.push(Math.max(0, (t.started - t.queued) / 1000));
    else if (j.state === 'cancelled') gaveUp++;
  }
  waits.sort((a, b) => a - b);
  return { n: waits.length, p50: percentile(waits, 50), p90: percentile(waits, 90), gaveUp };
}
