import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { Job } from '../generated/types.ts';
import { jobId } from './job.ts';
import { failedStats, levelText, percentile, phaseWord, queueHeading, queuePlace, queueSummary, servedQueue, waitReasonText, waitStats } from './queue.ts';

test('a queued job has a place in the served order, and its reason reads as a line', () => {
  const q = servedQueue([job({ id: 5, enqueued_ms: 3000 }), job({ id: 6, enqueued_ms: 1000 }), job({ id: 7, state: 'running', started_ms: 9 })]);
  assert.deepEqual(queuePlace(q, '5'), { pos: 2, of: 2 });
  assert.deepEqual(queuePlace(q, '6'), { pos: 1, of: 2 });
  assert.equal(queuePlace(q, '7'), null);
  assert.equal(waitReasonText(job({})), '');
  assert.equal(
    waitReasonText(job({ wait_reason: 'free space on the build filesystem is below 25 GB' })),
    'waits for disk space: free space on the build filesystem is below 25 GB',
  );
  assert.equal(
    waitReasonText(job({ wait_reason: 'available memory is below what the job needs' })),
    'waits for memory: available memory is below what the job needs',
  );
  assert.equal(
    waitReasonText(job({ wait_reason: 'host busy: pool 12.4 + compile cache 6.0 of 20 CPUs, mark 17.0' })),
    'waits for the CPU limit: host busy: pool 12.4 + compile cache 6.0 of 20 CPUs, mark 17.0',
  );
  assert.equal(
    waitReasonText(job({ wait_reason: 'target directory in use by job 12' })),
    'waits for its target directory: in use by job 12',
  );
  assert.equal(
    waitReasonText(job({ wait_reason: 'target directory goes to job 12 first' })),
    'waits for its target directory: goes to job 12 first',
  );
  const gpu = job({ wait_reason: 'device gpu: in use by job 7' });
  assert.equal(waitReasonText(gpu), 'waits for device gpu: in use by job 7');
  assert.equal(queueHeading([gpu]), 'Queue: waiting for a device, by level, oldest first');
});

test('a remote job in its sync reads as what its client does', () => {
  const syncing = job({ direct: true, node: 'build-1', phase: 'syncing', read_bytes: 1_500_000 });
  assert.equal(waitReasonText(syncing), 'syncing to build-1, 1.5 MB read');
  assert.equal(phaseWord(syncing), 'syncing');
  assert.equal(waitReasonText(job({ phase: 'queued on build-1', node: 'build-1' })), 'queued on build-1');
  assert.equal(phaseWord(job({ phase: 'waiting: node draining' })), 'waiting');
  assert.equal(phaseWord(job({})), '');
});

test('a node job whose client here ended reads as gone', () => {
  const phase = 'client gone: its client on this host ended; build-1 still lists it';
  const gone = job({ from_node: true, node: 'build-1', phase });
  assert.equal(phaseWord(gone), 'gone');
  assert.equal(waitReasonText(gone), phase);
});

test('a remote job whose node drains reads as waiting for it', () => {
  const draining = job({ direct: true, node: 'build-1', phase: 'queued on build-1', wait_reason: 'node draining' });
  assert.equal(waitReasonText(draining), 'queued on build-1, waiting: node draining');
  assert.equal(queueHeading([draining]), 'Queue: waiting for a draining node, by level, oldest first');
});

test('a remote job queued for a root on its node reads as waiting for it', () => {
  const why = 'root /w/cir on build-1 holds the files of /w/wt/cir for the job of pid 7 on this machine';
  const held = job({ direct: true, node: 'build-1', phase: 'queued for a root on build-1', wait_reason: why });
  assert.equal(waitReasonText(held), `queued for a root on build-1, waiting: ${why}`);
  assert.equal(phaseWord(held), 'queued');
  assert.equal(queueHeading([held, job({})]), 'Queue: waiting for a root on its node and slots, by level, oldest first');
});

function job(over: Partial<Job>): Job {
  return {
    id: 1, argv: ['cargo', 'build'], cwd: '/w', repo: 'r', session: '', client: '', toolchain: 'rust', remote: false,
    tokens: 1, state: 'queued', enqueued_ms: 1000, started_ms: 0, ended_ms: 0, exit: 0, cpu_s: 0,
    compile_server_cpu_s: 0, peak_rss: 0, wait_reason: '', local_reason: '', target_dir: '', priority: 'normal', promoted: false, node: 'local', ...over,
  };
}

const H = 3_600_000;

test('queue holds only queued jobs, oldest request first', () => {
  const q = servedQueue([
    job({ id: 1, enqueued_ms: 500, state: 'running', started_ms: 600 }),
    job({ id: 2, enqueued_ms: 3000 }),
    job({ id: 3, enqueued_ms: 1000 }),
    job({ id: 4, enqueued_ms: 100, state: 'ok', started_ms: 200, ended_ms: 300 }),
  ]);
  assert.deepEqual(q.map(jobId), [3, 2]);
});

test('equal request times are served by id', () => {
  const q = servedQueue([job({ id: 9, enqueued_ms: 1000 }), job({ id: 7, enqueued_ms: 1000 })]);
  assert.deepEqual(q.map(jobId), [7, 9]);
});

test('urgent, high, normal, then low, oldest first inside a level', () => {
  const q = servedQueue([
    job({ id: 1, enqueued_ms: 100, priority: 'low' }),
    job({ id: 2, enqueued_ms: 200 }),
    job({ id: 3, enqueued_ms: 300, priority: 'high' }),
    job({ id: 4, enqueued_ms: 50, priority: 'high', promoted: true }),
    job({ id: 5, enqueued_ms: 150 }),
    job({ id: 6, enqueued_ms: 400, priority: 'urgent' }),
  ]);
  assert.deepEqual(q.map(jobId), [6, 4, 3, 5, 2, 1]);
});

test('a job from a daemon without levels is normal', () => {
  const old = job({ id: 1 }) as Partial<Job>;
  delete old.priority;
  delete old.promoted;
  assert.equal(levelText(old as Job), 'normal');
  assert.equal(levelText(job({ priority: 'high', promoted: true })), 'high · waited');
  assert.equal(levelText(job({ priority: 'low' })), 'low');
});

test('percentile of nothing is null', () => {
  assert.equal(percentile([], 50), null);
});

test('nearest-rank percentiles', () => {
  const v = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
  assert.equal(percentile(v, 50), 5);
  assert.equal(percentile(v, 90), 9);
  assert.equal(percentile(v, 100), 10);
  assert.equal(percentile([7], 90), 7);
  assert.equal(percentile([1, 2], 1), 1);
});

test('queue summary: length and age of the oldest waiter', () => {
  assert.deepEqual(queueSummary([], 9000), { length: 0, longestS: 0 });
  const q = [job({ id: 2, enqueued_ms: 4000 }), job({ id: 1, enqueued_ms: 1000 })];
  assert.deepEqual(queueSummary(q, 9000), { length: 2, longestS: 8 });
});

test('wait stats use started minus enqueued of finished jobs', () => {
  const now = 10 * H;
  const s = waitStats([
    job({ id: 1, state: 'ok', enqueued_ms: now - 60_000, started_ms: now - 58_000, ended_ms: now - 1000 }),
    job({ id: 2, state: 'failed', enqueued_ms: now - 60_000, started_ms: now - 50_000, ended_ms: now - 1000, exit: 1 }),
    job({ id: 3, state: 'running', enqueued_ms: now - 60_000, started_ms: now - 1000 }),
  ], now);
  assert.deepEqual(s, { n: 2, p50: 2, p90: 10, gaveUp: 0 });
});

test('jobs cancelled while queued count as gave up, not in percentiles', () => {
  const now = 10 * H;
  const s = waitStats([
    job({ id: 1, state: 'cancelled', enqueued_ms: now - 90_000, ended_ms: now - 1000, exit: -1 }),
    job({ id: 2, state: 'cancelled', enqueued_ms: now - 90_000, started_ms: now - 80_000, ended_ms: now - 1000, exit: -1 }),
  ], now);
  assert.deepEqual(s, { n: 1, p50: 10, p90: 10, gaveUp: 1 });
});

test('jobs that ended before the window are left out', () => {
  const now = 10 * H;
  const s = waitStats([
    job({ id: 1, state: 'ok', enqueued_ms: now - 2 * H, started_ms: now - 2 * H + 5000, ended_ms: now - H - 1 }),
    job({ id: 2, state: 'cancelled', enqueued_ms: now - 2 * H, ended_ms: now - H - 1, exit: -1 }),
  ], now);
  assert.deepEqual(s, { n: 0, p50: null, p90: null, gaveUp: 0 });
});

test('a failed job that never started is neither a wait nor a give-up', () => {
  const now = 10 * H;
  const s = waitStats([job({ id: 1, state: 'failed', enqueued_ms: now - 5000, ended_ms: now - 4000, exit: 127 })], now);
  assert.deepEqual(s, { n: 0, p50: null, p90: null, gaveUp: 0 });
});

test('failed jobs of the window are counted, and the one that ended last is the newest', () => {
  const now = 10 * H;
  const s = failedStats([
    job({ id: 1, state: 'failed', started_ms: now - 9000, ended_ms: now - 5000, exit: 1 }),
    job({ id: 2, state: 'failed', started_ms: now - 9000, ended_ms: now - 1000, exit: 101 }),
    job({ id: 3, state: 'failed', started_ms: now - 9000, ended_ms: now - 1000, exit: 2 }),
    job({ id: 4, state: 'failed', started_ms: now - 2 * H, ended_ms: now - H - 1, exit: 1 }),
    job({ id: 5, state: 'ok', started_ms: now - 9000, ended_ms: now - 500 }),
    job({ id: 6, state: 'cancelled', ended_ms: now - 400, exit: -1 }),
    job({ id: 7, state: 'running', started_ms: now - 300 }),
  ], now);
  assert.equal(s.n, 3);
  assert.equal(s.newest && jobId(s.newest), 3);
});

test('no failed job in the window: nothing to count and nothing to open', () => {
  const now = 10 * H;
  assert.deepEqual(failedStats([job({ id: 1, state: 'ok', started_ms: now - 9000, ended_ms: now - 500 })], now), { n: 0, newest: undefined });
});

test('the queue heading names what the listed jobs wait for, slots last', () => {
  const disk = job({ id: 1, wait_reason: 'free space on the build filesystem is below 25 GB' });
  const memory = job({ id: 2, wait_reason: 'available memory is below what the job needs' });
  const cpu = job({ id: 4, wait_reason: 'host busy: pool 12.4 + compile cache 6.0 of 20 CPUs, mark 17.0' });
  assert.equal(queueHeading([cpu, memory]), 'Queue: waiting for memory and the CPU limit, by level, oldest first');
  assert.equal(queueHeading([]), 'Queue: waiting for slots, by level, oldest first');
  assert.equal(queueHeading([job({ id: 3 })]), 'Queue: waiting for slots, by level, oldest first');
  assert.equal(queueHeading([memory, disk]), 'Queue: waiting for disk space and memory, by level, oldest first');
  assert.equal(queueHeading([job({ id: 3 }), disk]), 'Queue: waiting for disk space and slots, by level, oldest first');
  assert.equal(queueHeading([job({ id: 3 }), memory, disk]), 'Queue: waiting for disk space, memory and slots, by level, oldest first');
  const target = job({ id: 4, wait_reason: 'target directory in use by job 12' });
  assert.equal(queueHeading([target]), 'Queue: waiting for a target directory, by level, oldest first');
  assert.equal(queueHeading([job({ id: 3 }), target, memory]), 'Queue: waiting for memory, a target directory and slots, by level, oldest first');
});

// adversary u5

test('adversary u5: a job moved ahead has the place the pool serves it at', () => {
  const long = job({ id: 4, enqueued_ms: 1000 });
  const short = job({ id: 9, enqueued_ms: 3000, ahead: true, predicted_ms: 800 });
  const q = servedQueue([long, short]);
  assert.deepEqual(queuePlace(q, '9'), { pos: 1, of: 2 }, 'the pool serves the short job first');
});

test('inside a level the queue is listed by the class the daemon sends: waited the bound, short, the others', () => {
  const fixed = job({ id: 3, enqueued_ms: 1000, queue_class: 0 });
  const plain = job({ id: 5, enqueued_ms: 2000, queue_class: 2 });
  const short = job({ id: 8, enqueued_ms: 3000, queue_class: 1, ahead: true });
  const high = job({ id: 9, enqueued_ms: 4000, priority: 'high', queue_class: 2 });
  assert.deepEqual(servedQueue([plain, short, fixed, high]).map(jobId), [9, 3, 8, 5]);
  const older = [job({ id: 6, enqueued_ms: 3000 }), job({ id: 7, enqueued_ms: 1000 })];
  assert.deepEqual(servedQueue(older).map(jobId), [7, 6], 'a daemon without classes: by arrival');
});
