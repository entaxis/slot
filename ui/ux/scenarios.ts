// Hermetic scenarios for the UX gates: every response and event the page gets, state by state.
import type { CacheMinute, Chunk, Event, HostCensus, Job, LiveJob, Node, Outcomes, SharesView, State, Usage, UsageRow } from '../src/generated/types.ts';
import { POOL_BASE } from '../src/lib/headroom.ts';
import type { RecordedBucket } from '../src/lib/history.ts';
import type { MachineNumbers } from '../src/lib/headroom.ts';

export type Tick = Extract<Event, { type: 'tick' }>;

/** One state change: the events pushed on `api/events`, then the clock moves `dt_s` seconds. */
export interface Step {
  moment: string;
  dt_s: number;
  events: Event[];
}

/** What the screen-only user is asked to do, and the truth it is held to. */
export type Task =
  | { kind: 'open-output'; job: number; expect: string[] }
  | { kind: 'set-headroom'; percent: number; expect: string; fails?: boolean }
  | { kind: 'queue-position'; job: number; position: number }
  /** Read a state off the screen: `expect` is visible in the viewport. */
  | { kind: 'see'; expect: string }
  /** Show only one node's jobs: press its card; the job list then names the node and lists only its jobs. */
  | { kind: 'filter-node'; node: string; name: string };

export interface Scenario {
  name: string;
  /** Anchor scenarios run every round so rounds compare; the rest rotate. */
  anchor: boolean;
  card: string;
  state: State;
  history: Tick[];
  chartHistory?: RecordedBucket[];
  /** Answer of `api/cache-history`; the path answers 404 when absent, as a daemon older than the page does. */
  cacheHistory?: CacheMinute[];
  /** Answer of `api/cache-day`; the path answers 404 when absent, as a daemon older than the page does. */
  cacheDay?: CacheMinute;
  steps: Step[];
  /** Output by job: its id, or `<node>/<id>` for a node's own job. */
  output: Record<string, { chunks: Chunk[]; end: string }>;
  task: Task | null;
  /** Answer of `api/nodes`; the path answers 404 when absent, as a daemon older than nodes does. */
  nodes?: Node[];
  /** The view the scenario opens: the cluster start page, or (default) the job tables at `#jobs`. */
  view?: 'cluster' | 'jobs';
  /** Answer of `api/usage`; empty when absent. */
  usage?: Usage;
  /** Answer of `api/usage` grouped by session; `usage` (or empty) when absent. */
  usageSessions?: Usage;
}

export const T0 = Date.UTC(2026, 10, 12, 9, 0, 0);
const s = (sec: number): number => T0 + sec * 1000;

const SESSIONS = [
  ['0b1f9e2a-6c1d-4d2a-9f5e-1a2b3c4d5e6f', 'remote build server'],
  ['7c2e1d4f-8a9b-4c3d-b2e1-0f9e8d7c6b5a', 'checkout service: payment retries'],
  ['3d4c5b6a-7980-4a1b-8c2d-3e4f5a6b7c8d', 'docs site redesign'],
  ['9e8d7c6b-5a49-4382-a716-0504f3e2d1c0', ''],
  ['1a2b3c4d-5e6f-4071-8293-a4b5c6d7e8f9', 'language server: incremental parsing of very long files with many macros'],
] as const;

const REPOS = ['ledger', 'checkout', 'docs-site', 'parser', 'scheduler-with-a-long-repository-name'];

const CMDS: Array<[string, string[]]> = [
  ['rust', ['cargo', 'build', '--workspace', '--all-targets']],
  ['rust', ['cargo', 'test', '-p', 'ledger-core', '--', '--test-threads', '4']],
  ['go', ['go', 'test', './...', '-run', 'TestCheckout', '-count=1']],
  ['node-test', ['npx', 'playwright', 'test', '--workers=2', 'e2e/checkout.spec.ts']],
  ['rust', ['cargo', 'clippy', '--workspace', '--all-targets', '--locked', '--', '-D', 'warnings']],
  ['generic', ['task', 'check']],
];

function job(id: number, over: Partial<Job> = {}): Job {
  const [toolchain, argv] = CMDS[id % CMDS.length];
  const [session] = SESSIONS[id % SESSIONS.length];
  return {
    id, argv, cwd: `/work/${REPOS[id % REPOS.length]}`, repo: REPOS[id % REPOS.length], checkout: { kind: 'repository' }, session,
    client: 'ws:1', toolchain, remote: false, tokens: toolchain === 'rust' ? 4 : 2, state: 'running',
    enqueued_ms: s(-400 + (id % 1000)), started_ms: s(-380 + (id % 1000)), ended_ms: 0, exit: 0, cpu_s: 0,
    compile_server_cpu_s: 0, peak_rss: 0, wait_reason: '', local_reason: '', target_dir: '', priority: 'normal', promoted: false, node: 'local', ...over,
  };
}

function done(id: number, endSec: number, over: Partial<Job> = {}): Job {
  return job(id, {
    state: 'ok', enqueued_ms: s(endSec - 90), started_ms: s(endSec - 80), ended_ms: s(endSec),
    cpu_s: 300 + (id % 1000) * 7, peak_rss: (400 + (id % 1000) * 13) * 2 ** 20, ...over,
  });
}

function queued(id: number, sinceSec: number): Job {
  return job(id, { state: 'queued', enqueued_ms: s(sinceSec), started_ms: 0 });
}

function liveOf(j: Job, k: number): LiveJob {
  return {
    id: j.id, cores: Math.round((0.7 + 0.5 * (1 + Math.sin(j.id * 1.7 + k / 9))) * 10) / 10, rss: (600 + (j.id % 1000) * 11) * 2 ** 20, procs: 3 + (j.id % 4),
    units: [
      { kind: 'compile', name: `crate_${j.id}_a`, cores: 1.2, secs: 4 },
      { kind: 'link', name: `bin_${j.id}`, cores: 0.9, secs: 2 },
    ],
    units_seen: 40 + j.id,
  };
}

function census(running: Job[], k: number, sessions = SESSIONS.length): HostCensus {
  const live = running.map((j) => liveOf(j, k));
  const build = live.reduce((a, l) => a + l.cores, 0);
  return {
    host_cores: build + 2.5, build_cores: build + 1.1, unmanaged_cores: 1.1, psi_cpu: 12 + (k % 3),
    psi_memory: 0.5, psi_io: 1.2, load1: 9.5,
    classes: [
      { class: 'rust-compile', managed: true, cores: build * 0.7, rss: 3 * 2 ** 30, procs: 12 },
      { class: 'go-test', managed: true, cores: build * 0.3, rss: 2 ** 30, procs: 6 },
      { class: 'node-test', managed: false, cores: 1.1, rss: 2 ** 29, procs: 3 },
    ],
    sessions: SESSIONS.slice(0, sessions).map(([session, title], i) => ({
      session, title, cores: 4 - i * 0.6, unmanaged_cores: i === 3 ? 1.1 : 0, rss: (2 - i * 0.2) * 2 ** 30,
      procs: 8 - i,
    })),
    recommended_tokens: 18, unmanaged_smoothed: 1.0,
  };
}

function tick(
  t: number, running: Job[], tokens: number, limit: number, headroom: number, waiting: number, k: number, callApps: string[] = [],
): Tick {
  const used = running.reduce((a, j) => a + j.tokens, 0);
  const live = running.map((j) => liveOf(j, k));
  return {
    type: 'tick', t, tokens, limit, headroom_percent: headroom, call_apps: callApps, free: Math.max(0, limit - used), waiting,
    sys_cpu: 0.55 + (k % 4) * 0.05, job_cores: live.reduce((a, l) => a + l.cores, 0), jobs: live,
    census: census(running, k), upgrade: '', cpu_quota_percent: headroom ? (100 - headroom) * 20 : null, ...POOL_BASE,
  };
}

function history(running: Job[], tokens: number, limit: number, headroom: number, waiting: number, callApps: string[] = []): Tick[] {
  const out: Tick[] = [];
  for (let k = 0; k < 120; k++) out.push(tick(s(-120 + k), running, tokens, limit, headroom, waiting, k, callApps));
  return out;
}

/**
 * Answer of `api/cache-history`: the compiler calls of `minutes` minutes, the newest reading at `lastSec`.
 * About a quarter of all calls comes from the cache, about half of the cacheable ones.
 */
function cacheCalls(minutes = 120, lastSec = -20): CacheMinute[] {
  const out: CacheMinute[] = [];
  for (let k = 1; k <= minutes; k++) {
    const crate = 40 + ((k * 3) % 25);
    const incremental = 8 + (k % 6);
    out.push({
      t: s(lastSec - (minutes - k) * 60), hits: 30 + ((k * 7) % 30), misses: 35 + ((k * 5) % 20),
      not_cached: crate + incremental, reasons: { 'crate-type': crate, incremental },
    });
  }
  return out;
}

/** Answer of `api/cache-day`: the calls of the last 24 hours, 31 % of all from the cache, 55 % of the cacheable ones. */
const CACHE_DAY: CacheMinute = {
  t: s(-20), hits: 21_000, misses: 17_000, not_cached: 30_000, reasons: { 'crate-type': 24_000, incremental: 6_000 },
};
/** Answer of `api/cache-day` from a daemon that read no call in 24 hours. */
const NO_CALLS: CacheMinute = { t: s(-1), hits: 0, misses: 0, not_cached: 0, reasons: {} };

function state(active: Job[], doneJobs: Job[], tokens: number, headroom: number, callApps: string[] = []): State {
  const limit = Math.max(1, Math.round((tokens * (100 - headroom)) / 100));
  const used = active.filter((j) => j.state === 'running').reduce((a, j) => a + j.tokens, 0);
  return {
    host: 'workstation', cores: 20, tokens, limit, headroom_percent: headroom,
    cpu_quota_percent: headroom ? (100 - headroom) * 20 : null, free: Math.max(0, limit - used), active,
    done: doneJobs, now_ms: T0, toolchains: ['rust', 'go', 'node-test', 'generic'], call_apps: callApps,
    sccache: { enabled: true, servers: 1, short: 0, refills: 0, tokens: 0, last_refill_ms: 0 }, upgrade: '',
    evict: { floor: 0, raised_from: 0, dry_run: true, known: 0, free: 0, checked_ms: 0, last: [], deleted_bytes: 0,
      workspaces: 0, workspace_bytes: 0, workspace_budget: 0, workspace_idle_s: 0, workspace_last: [], workspace_deleted_bytes: 0 }, ...POOL_BASE,
    tokens_unaccounted: 0, tokens_unaccounted_since_ms: 0,
  };
}

const COMPILE_ERROR: Chunk[] = [
  { t: 'err', b: '   Compiling ledger-core v0.4.0 (/work/ledger/crates/core)\n' },
  { t: 'err', b: '\x1b[1m\x1b[31merror[E0308]\x1b[0m: mismatched types\n  --> crates/core/src/post.rs:88:21\n' },
  { t: 'err', b: '   |\n88 |     let amount: u64 = entry.amount;\n   |                 ---   ^^^^^^^^^^^^ expected `u64`, found `i64`\n' },
  { t: 'err', b: 'error: could not compile `ledger-core` (lib) due to 1 previous error\n' },
];

function busyFailed(): Scenario {
  const running = [job(40, { cwd: '/jobs/build-cache', repo: '', checkout: { kind: 'directory' } }), job(41), job(43), job(44), job(45)];
  const waiting = [
    queued(46, -40),
    { ...queued(47, -25), cwd: '/trees/invoices/packages/core', repo: 'ledger', checkout: { kind: 'worktree' as const, name: 'invoices' } },
    queued(48, -10),
  ];
  const finished = Array.from({ length: 12 }, (_, i) => done(28 + i, -300 + i * 20));
  finished[8] = done(36, -140, { repo: '', checkout: undefined });
  finished[9] = done(37, -120, { state: 'failed', exit: 101, cwd: '/jobs/impl-gate', repo: 'impl-gate', checkout: undefined });
  finished[10] = done(38, -100, { cwd: '/work/checkout', repo: 'checkout', checkout: undefined });
  const failed42 = job(42, {
    repo: 'ledger', cwd: '/trees/tax-rounding/crates/core', checkout: { kind: 'worktree', name: 'tax-rounding' },
    argv: ['cargo', 'build', '-p', 'ledger-core'], toolchain: 'rust', tokens: 4,
    state: 'failed', exit: 101, ended_ms: s(4), cpu_s: 210, peak_rss: 900 * 2 ** 20,
  });
  const st = state([...running, ...waiting], finished, 20, 0);
  const steps: Step[] = [
    { moment: 'loaded', dt_s: 1, events: [tick(s(1), running, 20, 20, 0, 3, 1)] },
    {
      moment: 'build failed', dt_s: 3,
      events: [{ type: 'job', job: { ...failed42, started_ms: s(-300) } }, tick(s(4), running, 20, 20, 0, 3, 2)],
    },
    {
      moment: 'queued job starts', dt_s: 2,
      events: [
        { type: 'job', job: { ...waiting[0], state: 'running', started_ms: s(5) } },
        tick(s(6), [...running, { ...waiting[0], state: 'running' }], 20, 20, 0, 2, 3),
      ],
    },
  ];
  return {
    name: 'busy-failed', anchor: true,
    card: 'An agent says its build failed a moment ago. Open that build\'s output and read the error.',
    state: st, history: history(running, 20, 20, 0, 3), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY, steps,
    output: { 42: { chunks: COMPILE_ERROR, end: 'exit 101' } },
    task: { kind: 'open-output', job: 42, expect: ['ledger · worktree tax-rounding', 'error[E0308]', 'exit 101'] },
  };
}

function videoCall(name: string, fails: boolean): Scenario {
  const running = [job(60), job(61), job(62), job(63), job(64), job(65)];
  const finished = Array.from({ length: 8 }, (_, i) => done(50 + i, -200 + i * 20));
  const st = state(running, finished, 20, 0);
  return {
    name, anchor: !fails,
    card: fails
      ? 'You join a video call and keep 40 % of the CPU for yourself, but the daemon is older than the page.'
      : 'You join a video call: keep 40 % of the CPU for yourself, and see what builds get now.',
    state: st, history: history(running, 20, 20, 0, 0), ...(fails ? {} : { cacheHistory: cacheCalls(), cacheDay: CACHE_DAY }),
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), running, 20, 20, 0, 0, 1)] }],
    output: {},
    task: fails
      ? { kind: 'set-headroom', percent: 40, expect: 'older than this page', fails: true }
      : { kind: 'set-headroom', percent: 40, expect: 'builds may use 12 of 20 cores, 12 of 20 slots' },
  };
}

function queuePosition(): Scenario {
  const running = [job(70), job(71), job(72), job(73), job(74), job(75)];
  const waiting = [queued(76, -90), queued(77, -70), queued(78, -50), queued(79, -30), queued(80, -12), queued(81, -3)];
  const finished = Array.from({ length: 10 }, (_, i) => done(58 + i, -400 + i * 25));
  const st = state([...running, ...waiting], finished, 20, 0);
  return {
    name: 'queue-position', anchor: false,
    card: 'An agent asks why its build (job 79) has not started. Find how many jobs are ahead of it.',
    state: st, history: history(running, 20, 20, 0, 6), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), running, 20, 20, 0, 6, 1)] }],
    output: {}, task: { kind: 'queue-position', job: 79, position: 4 },
  };
}

function queueLevels(): Scenario {
  const running = [job(160), job(161), job(162), job(163), job(164), job(165)];
  const waiting = [
    { ...queued(166, -1900), priority: 'high' as const, promoted: true },
    { ...queued(167, -80), collected: 1 },
    { ...queued(168, -60), priority: 'low' as const },
    { ...queued(169, -40), priority: 'high' as const },
    { ...queued(170, -20), ahead: true, predicted_ms: 1800 },
    { ...queued(171, -5), priority: 'high' as const },
    { ...queued(172, -2), priority: 'urgent' as const },
  ];
  const finished = Array.from({ length: 8 }, (_, i) => done(150 + i, -400 + i * 30));
  const st = state([...running, ...waiting], finished, 20, 0);
  return {
    name: 'queue-levels', anchor: false,
    card: 'An agent asks why its build (job 168) has not started although later builds have. Find its place in the queue.',
    state: st, history: history(running, 20, 20, 0, 7), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), running, 20, 20, 0, 7, 1)] }],
    output: {}, task: { kind: 'queue-position', job: 168, position: 7 },
  };
}

function crowded(): Scenario {
  const longArgv = [
    'cargo', 'test', '--workspace', '--all-targets', '--features', 'postgres,tls-rustls,metrics,tracing-subscriber',
    '--', '--test-threads', '4', '--nocapture',
  ];
  const running = Array.from({ length: 14 }, (_, i) => job(100 + i, i % 3 === 0 ? { argv: longArgv } : {}));
  const waiting = Array.from({ length: 10 }, (_, i) => queued(114 + i, -100 + i * 9));
  // A remote build whose client still scans and sends its tree: shown before it is queued anywhere.
  waiting.push({ ...queued(124, -40), remote: true, direct: true, node: 'build-1', phase: 'syncing', read_bytes: 1_250_000_000, tokens: 0 });
  // A remote build whose node drains: its client waits and sends it again when the node answers.
  waiting.push({ ...queued(125, -30), remote: true, direct: true, node: 'build-1', phase: 'queued on build-1', wait_reason: 'node draining', tokens: 0 });
  const finished = Array.from({ length: 40 }, (_, i) => done(60 + i, -900 + i * 20, i % 7 === 0 ? { state: 'failed', exit: 1 } : {}));
  const st = state([...running, ...waiting], finished, 20, 30);
  const long: Chunk[] = Array.from({ length: 80 }, (_, i) => ({
    t: i % 9 === 0 ? 'err' : 'out',
    b: `test ledger::post::tests::case_${i}_with_a_long_name_that_runs_past_the_pane ... ok ${'.'.repeat(i % 40)}\n`,
  }));
  return {
    name: 'crowded', anchor: false,
    card: 'A busy afternoon: 14 builds, 10 queued, one remote build syncing its tree and one waiting for its draining node, long commands and session titles, output pane open.',
    state: st, history: history(running, 20, 14, 30, 10), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    steps: [
      { moment: 'loaded', dt_s: 1, events: [tick(s(1), running, 20, 14, 30, 10, 1)] },
      { moment: 'next tick', dt_s: 1, events: [tick(s(2), running, 20, 14, 30, 10, 2)] },
    ],
    output: { 100: { chunks: long, end: '' } },
    task: null,
  };
}

function callMode(): Scenario {
  const apps = ['browser'];
  const running = [job(130), job(131), job(132), job(133)];
  const waiting = [
    { ...queued(134, -60), wait_reason: 'free space on the build filesystem is below 25 GB' },
    { ...queued(135, -20), wait_reason: 'available memory is below what the job needs' },
    { ...queued(136, -10), wait_reason: 'target directory in use by job 131' },
  ];
  const finished = Array.from({ length: 6 }, (_, i) => done(120 + i, -300 + i * 30));
  const st = state([...running, ...waiting], finished, 20, 40, apps);
  return {
    name: 'call-mode', anchor: false,
    card: 'A call holds the headroom at 40 %; three builds wait for disk space, memory and a target directory, not for slots. Read what the first one waits for.',
    state: st, history: history(running, 20, 12, 40, 2, apps), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), running, 20, 12, 40, 2, 1, apps)] }],
    output: {}, task: { kind: 'see', expect: 'free space on the build filesystem is below 25 GB' },
  };
}

function upgradePending(): Scenario {
  const running = [job(140), job(141), job(142)];
  const waiting = [queued(143, -40), queued(144, -30), queued(145, -12)];
  const finished = Array.from({ length: 5 }, (_, i) => done(130 + i, -300 + i * 40));
  const line = 'upgrade pending: no new job starts for 42s, re-executing once none runs';
  const st = { ...state([...running, ...waiting], finished, 20, 0), upgrade: line };
  const t = (sec: number, k: number) => ({ ...tick(s(sec), running, 20, 20, 0, 3, k), upgrade: line });
  return {
    name: 'upgrade-pending', anchor: false,
    card: 'Three builds wait although slots are free. Find out why.',
    state: st, history: history(running, 20, 20, 0, 3).map((h) => ({ ...h, upgrade: line })), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    steps: [{ moment: 'loaded', dt_s: 1, events: [t(1, 1)] }, { moment: 'still held', dt_s: 1, events: [t(2, 2)] }],
    output: {}, task: { kind: 'see', expect: 'upgrade pending' },
  };
}

function idle(): Scenario {
  const finished = Array.from({ length: 3 }, (_, i) => done(1 + i, -600 + i * 60));
  const st = state([], finished, 20, 0);
  return {
    name: 'idle', anchor: false, card: 'Nothing builds. The page must say so.',
    state: st, history: history([], 20, 20, 0, 0), cacheHistory: cacheCalls(60, -1800), cacheDay: CACHE_DAY,
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), [], 20, 20, 0, 0, 1)] }],
    output: {}, task: null,
  };
}

/** The daemon started a moment ago: no job has run, so all three job tables are empty. */
function fresh(): Scenario {
  return {
    name: 'fresh', anchor: false, card: 'The daemon has just started and no job has run yet. The page must say so in every table.',
    state: state([], [], 20, 0), history: [tick(s(-1), [], 20, 20, 0, 0, 0)], cacheHistory: [], cacheDay: NO_CALLS,
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), [], 20, 20, 0, 0, 1)] }],
    output: {}, task: null,
  };
}

function machineHeadroom(): Scenario {
  const running = [job(150), job(151), job(152), job(153)];
  const waiting = [queued(154, -30)];
  const finished = Array.from({ length: 5 }, (_, i) => done(140 + i, -300 + i * 40));
  const machine = (k: number): MachineNumbers & { cpu_quota_percent: number } => ({
    headroom_base: 'machine', busy_cores: 18.2 + (k % 3) * 0.1, target_cores: 11, outside_cores: 9.1, quota_floor: true, over_target: true,
    outside: [
      { name: 'session-3.scope', cores: 5.9 }, { name: 'docker 3f2a1b2c3d4e', cores: 3.2 },
      { name: 'system.slice', cores: 0.4 }, { name: 'app-editor.scope', cores: 0.2 },
    ],
    cpu_quota_percent: 200,
  });
  const st = { ...state([...running, ...waiting], finished, 20, 45), ...machine(0) };
  const t = (sec: number, k: number): Tick => ({ ...tick(s(sec), running, 20, 11, 45, 1, k), ...machine(k) });
  return {
    name: 'machine-headroom', anchor: false,
    card: 'The headroom is 45 % of the machine, yet the machine is nearly full. Find out whether slot is holding builds back and what uses the rest.',
    state: st, history: history(running, 20, 11, 45, 1).map((h, k) => ({ ...h, ...machine(k) })), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    steps: [{ moment: 'loaded', dt_s: 1, events: [t(1, 1)] }, { moment: 'next tick', dt_s: 1, events: [t(2, 2)] }],
    output: {}, task: { kind: 'see', expect: 'over target' },
  };
}

export const EMPTY_USAGE: Usage = {
  from_ms: T0 - 86_400_000, to_ms: T0, by: 'project',
  total: { key: '', title: '', jobs: 0, unverified_repo_jobs: 0, slot_s: 0, cpu_s: 0, wait_s: 0, wait_p50_s: 0, wait_max_s: 0, slot_share: 0, cpu_share: 0 },
  rows: [],
};

/** Admission by share: each job shows what it uses of the share it asked for, the header the free share and the budget. */
function byShare(): Scenario {
  const running = [
    job(160, { share: 4.03, share_used: 3.6 }), job(161, { share: 1, share_used: 0.02 }), job(162, { share: 2.3, share_used: 2.1 }),
  ];
  const waiting = [{ ...queued(163, -20), share: 4.03, wait_reason: 'waits for a share of 4.0 CPUs: 3.2 of a budget of 15.0 free' }];
  const finished = Array.from({ length: 5 }, (_, i) => done(150 + i, -300 + i * 40, { share: 2, share_used: 1.8 }));
  const shares = (k: number): SharesView => ({
    admission: 'shares', floor: 4, max: 48, pressure_max: 60, cpus: 20, budget: 15, cap: 20, min_budget: 10, free: 3.2, busy: 9 + (k % 2) * 0.1,
    starting: 2.8, running: 3, idle: 1, lent: 1, pressure: 14, braking: false,
  });
  const st = { ...state([...running, ...waiting], finished, 20, 0), shares: shares(0) };
  const t = (sec: number, k: number): Tick => ({ ...tick(s(sec), running, 20, 15, 0, 1, k), shares: shares(k) });
  return {
    name: 'by-share', anchor: false,
    card: 'Jobs start by the CPUs they use, not by slots. Read how much of the budget is free and what the queued job waits for.',
    state: st, history: history(running, 20, 15, 0, 1).map((h, k) => ({ ...h, shares: shares(k) })), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    steps: [{ moment: 'loaded', dt_s: 1, events: [t(1, 1)] }, { moment: 'next tick', dt_s: 1, events: [t(2, 2)] }],
    output: {}, task: { kind: 'see', expect: '3.2 of a budget of 15.0 CPUs free' },
  };
}

function poolShare(): Scenario {
  const base = busyFailed();
  const slotTotal = 400_000;
  const cpuTotal = 360_000;
  const r = (key: string, slot: number, cpu: number, jobs: number, wait: number): UsageRow => ({
    key, title: '', jobs, unverified_repo_jobs: 0, slot_s: slot, cpu_s: cpu, wait_s: wait * jobs, wait_p50_s: wait, wait_max_s: wait * 6,
    slot_share: slot / slotTotal, cpu_share: cpu / cpuTotal,
  });
  // In the daemon's order: slot time descending, then key.
  const rows = [
    r(REPOS[0], 146_000, 93_000, 1338, 46), r(REPOS[1], 94_000, 94_000, 189, 60), r(REPOS[4], 93_000, 99_000, 2597, 62),
    r(REPOS[2], 37_000, 70_000, 327, 69), r(REPOS[3], 30_000, 4_000, 338, 81),
  ];
  rows[1].unverified_repo_jobs = rows[1].jobs;
  rows[3].unverified_repo_jobs = 4;
  const usage: Usage = {
    from_ms: T0 - 86_400_000, to_ms: T0, by: 'project', rows,
    total: { key: '', title: '', jobs: 4789, unverified_repo_jobs: 0, slot_s: slotTotal, cpu_s: cpuTotal, wait_s: 0, wait_p50_s: 42, wait_max_s: 385, slot_share: 1, cpu_share: 1 },
  };
  return {
    ...base, name: 'pool-share', anchor: false,
    card: 'One project holds more than a third of the pool. Read how the slot time was shared.',
    task: null, usage,
  };
}

const iso = (sec: number): string => new Date(s(sec)).toISOString().replace('.000Z', 'Z');

/** The local machine as `api/nodes` answers it. */
function localRow(over: Partial<Node> = {}): Node {
  return {
    node_id: 'local', cluster_id: 'workstation', kind: 'Local', state: 'Ready', cpus: 20, slots: 20, slots_in_use: 0, memory_gib: 32,
    disk_gib: 1676, running_jobs: 0, queued_jobs: 0, slot_version: '0.30.0', cpu_busy_milli: 9400, memory_used_mib: 20_480, disk_free_gib: 604,
    joined_at: iso(-86_400), ...over,
  };
}

const TREES: Array<[string, string | null]> = [
  ['ledger', 'tax-rounding'], ['checkout', null], ['docs-site', 'search'], ['parser', 'incremental'], ['ledger', 'invoices'], ['scheduler', null],
];

/** Repository, directory, checkout and node of a job of checkout `k`. */
function onTree(k: number, node: string): Partial<Job> {
  const [repo, wt] = TREES[k % TREES.length];
  return { repo, cwd: wt ? `/trees/${wt}` : `/work/${repo}`, checkout: wt ? { kind: 'worktree', name: wt } : { kind: 'repository' }, node };
}

/**
 * The cluster start page: `nodes` answers `api/nodes` (absent: 404, a daemon older than nodes); every second job runs on `remote`.
 * One queued job starts, then one running job ends and one fails.
 */
function cluster(name: string, card: string, nodes: Node[] | undefined, remote: string | null, task: Task | null): Scenario {
  const on = (k: number): string => (remote && k % 2 === 1 ? remote : 'local');
  const running = [200, 201, 202, 203, 204, 205].map((id, k) => job(id, { ...onTree(k, on(k)), started_ms: s(-60 + k * 7) }));
  const waiting = [206, 207, 208].map((id, k) => job(id, { ...onTree(k + 2, on(k + 2)), state: 'queued', enqueued_ms: s(-30 + k * 9), started_ms: 0 }));
  const finished = Array.from({ length: 14 }, (_, i) =>
    done(180 + i, -600 + i * 40, { ...onTree(i, on(i)), ...(i % 6 === 5 ? { state: 'failed' as const, exit: 101 } : {}) }));
  const st = state([...running, ...waiting], finished, 20, 0);
  const started: Job = { ...waiting[0], state: 'running', started_ms: s(2) };
  const ended: Job = { ...running[1], state: 'ok', ended_ms: s(4), cpu_s: 240 };
  const failed: Job = { ...running[2], state: 'failed', exit: 1, ended_ms: s(5), cpu_s: 90 };
  const after1 = [...running, started];
  const after2 = after1.filter((j) => j.id !== ended.id && j.id !== failed.id);
  return {
    name, anchor: false, card, view: 'cluster', state: st, history: history(running, 20, 20, 0, 3), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    ...(nodes ? { nodes } : {}),
    steps: [
      { moment: 'loaded', dt_s: 1, events: [tick(s(1), running, 20, 20, 0, 3, 1)] },
      { moment: 'queued job starts', dt_s: 2, events: [{ type: 'job', job: started }, tick(s(3), after1, 20, 20, 0, 2, 2)] },
      { moment: 'jobs end', dt_s: 2, events: [{ type: 'job', job: ended }, { type: 'job', job: failed }, tick(s(5), after2, 20, 20, 0, 2, 3)] },
    ],
    output: {}, task,
  };
}

function clusterLocal(): Scenario {
  return cluster('cluster-local', 'The start page with the local machine as the one node. Show only the jobs of that node.',
    [localRow({ slots_in_use: 14, running_jobs: 6, queued_jobs: 3 })], null, { kind: 'filter-node', node: 'local', name: 'workstation' });
}

function clusterRemote(): Scenario {
  const cloud: Node = {
    node_id: 'cloud-a', cluster_id: 'workstation', kind: 'Remote', state: 'Ready', cpus: 64, slots: 64, slots_in_use: 8, memory_gib: 128,
    disk_gib: 3539, max_worktrees: 8, running_jobs: 3, queued_jobs: 1, slot_version: '0.30.0', cpu_busy_milli: 33_500, memory_used_mib: 61_440,
    disk_free_gib: 2719, location: 'eu-central', machine_type: 'compute-64', price_per_hour_cents: 272, joined_at: iso(-6_420), deadline: iso(7_985),
  };
  return cluster('cluster-remote', 'A remote node with a lease runs half of the jobs beside the local machine. Show only the remote node\'s jobs.',
    [localRow({ slots_in_use: 6, running_jobs: 3, queued_jobs: 2 }), cloud], 'cloud-a', { kind: 'filter-node', node: 'cloud-a', name: 'cloud-a' });
}

function clusterOldDaemon(): Scenario {
  return cluster('cluster-old-daemon', 'The daemon is older than the start page and has no node list. The page shows the local machine from its state alone.',
    undefined, null, { kind: 'see', expect: 'No remote node' });
}

/** A build node with a name of 16 characters; its daemon numbers its jobs up to 7 digits. */
export const NODE16 = 'build-node-eu-1d';
/** A session whose title only `api/usage` grouped by session knows: no census of this page names it. */
export const QUIET_SESSION = { id: '5f6e7d8c-9b0a-4c1d-8e2f-3a4b5c6d7e8f', title: 'release train' };

function remoteNode(over: Partial<Node> = {}): Node {
  return {
    node_id: NODE16, cluster_id: 'workstation', kind: 'Remote', state: 'Ready', cpus: 64, slots: 51, slots_in_use: 5, memory_gib: 124,
    disk_gib: 3539, max_worktrees: 8, running_jobs: 4, queued_jobs: 0, slot_version: '0.33.0', cpu_busy_milli: 21_300, memory_used_mib: 11_264,
    disk_free_gib: 2400, location: 'eu-central', machine_type: 'compute-64', price_per_hour_cents: 373, joined_at: iso(-6_420), deadline: iso(7_985), ...over,
  };
}

/** Answer of `api/usage?by=session`: the sessions of the window with the titles the daemon resolved. */
function sessionUsage(): Usage {
  const r = (key: string, title: string, slot: number, jobs: number): UsageRow => ({
    key, title, jobs, unverified_repo_jobs: 0, slot_s: slot, cpu_s: slot / 2, wait_s: 0, wait_p50_s: 0, wait_max_s: 0, slot_share: slot / 9000, cpu_share: slot / 9000,
  });
  const rows = [r(QUIET_SESSION.id, QUIET_SESSION.title, 5000, 40), r(SESSIONS[0][0], SESSIONS[0][1], 3000, 20), r(SESSIONS[3][0], '', 1000, 5)];
  return { ...EMPTY_USAGE, by: 'session', rows, total: { ...EMPTY_USAGE.total, jobs: 65, slot_s: 9000, cpu_s: 4500, slot_share: 1, cpu_share: 1 } };
}

/**
 * Most jobs run on a build node: its own jobs (`from_node`, ids of 7 digits), one this daemon handed to it, and a few on this host.
 * The node's finished jobs are newer than this host's, whose ids are higher. One node job has no session; one session's title is
 * known only from `api/usage` grouped by session.
 */
function nodeJobsOf(queue: boolean): { running: Job[]; waiting: Job[]; finished: Job[] } {
  const run = (id: number, sec: number, over: Partial<Job> = {}): Job => job(id, { enqueued_ms: s(sec - 2), started_ms: s(sec), ...over });
  const theirs = (id: number, sec: number, over: Partial<Job> = {}): Job => run(id, sec, { ...onTree(id, NODE16), from_node: true, ...over });
  const running = [
    run(1_000_301, -50), run(1_000_302, -40), run(1_000_303, -30, onTree(4, NODE16)),
    theirs(1_234_567, -90, { session: QUIET_SESSION.id }), theirs(1_234_568, -70, { session: '' }), theirs(1_234_569, -20),
  ];
  const waiting = queue ? [queued(1_000_310, -20), { ...queued(1_234_570, -6), node: NODE16, from_node: true }] : [];
  const finished = [
    ...Array.from({ length: 62 }, (_, i) => done(2_000_000 + i, -3000 + i * 30)),
    ...Array.from({ length: 6 }, (_, i) => done(1_234_500 + i, -60 + i * 8, {
      ...onTree(i, NODE16), from_node: true, ...(i === 2 ? { state: 'failed' as const, exit: 101 } : {}),
    })),
  ];
  return { running, waiting, finished };
}

function nodesBusy(): Scenario {
  const { running, waiting, finished } = nodeJobsOf(true);
  const local = running.filter((j) => j.node === 'local');
  return {
    name: 'nodes-busy', anchor: false,
    card: 'Most jobs run on a build node with a long name and ids of 7 digits. Read which jobs run where, and whose session they are.',
    state: state([...running, ...waiting], finished, 20, 0), history: history(local, 20, 20, 0, 2), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    nodes: [localRow({ slots_in_use: 10, running_jobs: 2, queued_jobs: 1 }), remoteNode()],
    usageSessions: sessionUsage(),
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), local, 20, 20, 0, 2, 1)] }],
    output: {}, task: null,
  };
}

function clusterQueueEmpty(): Scenario {
  const { running, finished } = nodeJobsOf(false);
  const local = running.filter((j) => j.node === 'local');
  return {
    name: 'cluster-queue-empty', anchor: false, view: 'cluster',
    card: 'Every job has a slot, most of them on a build node. The start page says where the jobs run and whose they are.',
    state: state(running, finished, 20, 0), history: history(local, 20, 20, 0, 0), cacheHistory: cacheCalls(), cacheDay: CACHE_DAY,
    nodes: [localRow({ slots_in_use: 8, running_jobs: 2 }), remoteNode()],
    usageSessions: sessionUsage(),
    steps: [{ moment: 'loaded', dt_s: 1, events: [tick(s(1), local, 20, 20, 0, 0, 1)] }],
    output: {}, task: null,
  };
}

export const SCENARIOS: Scenario[] = [
  busyFailed(), videoCall('video-call', false), videoCall('video-call-old-daemon', true), queuePosition(), queueLevels(), crowded(), callMode(), upgradePending(), idle(),
  machineHeadroom(), poolShare(), fresh(), byShare(), clusterLocal(), clusterRemote(), clusterOldDaemon(), nodesBusy(), clusterQueueEmpty(),
];

/** Scenarios whose output pane is open from the start. */
export const OPEN_PANE: Record<string, number> = { crowded: 100 };

const outcomes = (o: Partial<Outcomes>): Outcomes => ({ ok: 0, test: 0, timeout: 0, infra: 0, cancelled: 0, ...o });
const HOUR_S = 3600;
/** The start of the clock hour `h` hours before T0, ms. */
const hourAgo = (h: number): number => s(-h * HOUR_S) - (s(-h * HOUR_S) % (HOUR_S * 1000));

/**
 * A build node that has run for 12 hours past the stale deadline of the cluster file: its machine has a poweroff scheduled in 2 hours,
 * it counts its own finished jobs, far more than the 30 it lists; the local machine is busy with programs outside the pool.
 */
export function clusterNodeFacts(): Scenario {
  const local = localRow({
    slots_in_use: 2, running_jobs: 3, queued_jobs: 2, cpu_busy_milli: 0, host_cpu_milli: 4_100, load1: 5.3,
    ended_hour: outcomes({ ok: 40, test: 3 }), ended_hours: [{ t: hourAgo(1), n: outcomes({ ok: 300, test: 20, cancelled: 4 }) }],
  });
  const node: Node = {
    node_id: 'build-1d', cluster_id: 'workstation', kind: 'Remote', state: 'Ready', cpus: 64, slots: 51, slots_in_use: 8, memory_gib: 124,
    disk_gib: 1800, running_jobs: 3, queued_jobs: 0, slot_version: '0.33.0', cpu_busy_milli: 27_000, host_cpu_milli: 29_500, load1: 31.2,
    memory_used_mib: 40_960, disk_free_gib: 1200, price_per_hour_cents: 373,
    joined_at: iso(-5.5 * HOUR_S), deadline: iso(-4 * HOUR_S), booted_at: iso(-12 * HOUR_S), poweroff_at: iso(2 * HOUR_S),
    ended_hour: outcomes({ ok: 1_700, test: 110, timeout: 2, infra: 8 }),
    ended_hours: [
      { t: hourAgo(24), n: outcomes({ ok: 999 }) },
      { t: hourAgo(3), n: outcomes({ ok: 5_866, test: 1_243, infra: 15 }) },
      { t: hourAgo(1), n: outcomes({ ok: 1_700, test: 110, timeout: 2, infra: 8 }) },
    ],
  };
  return cluster('cluster-node-facts', 'A build node outlived the deadline of the cluster file. Read when it really powers off and what it cost.',
    [local, node], 'build-1d', null);
}

/** busy-failed with a finished job of node build-1d whose output the node keeps: its output is read from the node. */
export function nodeJobOutput(): Scenario {
  const base = busyFailed();
  const theirs: Job = done(7089, -200, {
    node: 'build-1d', from_node: true, repo: 'node-repo', cwd: '/trees/node-repo', checkout: { kind: 'repository' }, state: 'failed', exit: 101,
  });
  return {
    ...base, name: 'node-job-output', state: { ...base.state, done: [...base.state.done, theirs] },
    output: { ...base.output, 'build-1d/7089': { chunks: [{ t: 'err', b: 'test lease::renews ... FAILED on the node\n' }], end: 'exit 101' } },
  };
}

/** Freshly opened tab: persisted averages, a gap, recent exact history, and a new live tick. */
export function recordedCharts(): Scenario {
  return {
    ...idle(), name: 'recorded-charts', history: [tick(s(-5), [], 20, 20, 0, 3, 0)],
    chartHistory: [-18_000, -300, -10].map((sec) => ({ t: s(sec), host_cores: 7, waiting: 1.5, n: 10 })),
  };
}
