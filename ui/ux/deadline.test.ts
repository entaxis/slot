// The step deadline: a command over its budget is stopped with everything it started, one in time keeps its exit code.
// No test here depends on how fast the machine is (issue #191): the deadline and the grace time of
// `run` are driven by a mocked clock, and a test waits for a process by an event (a FIFO written,
// a pipe closed), never for a fixed time. The timeouts below only stop a test that hangs.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import type { TestContext } from 'node:test';
import { fileURLToPath } from 'node:url';
import { OVER_BUDGET, run, verdict } from './deadline.ts';
import type { Outcome } from './deadline.ts';

const script = fileURLToPath(new URL('./deadline.ts', import.meta.url));
const deadline = (...args: string[]) =>
  spawnSync(process.execPath, ['--disable-warning=ExperimentalWarning', script, ...args], { encoding: 'utf8', timeout: 30_000 });

/** Stops a test that hangs; no test waits for it. */
const HANG = { timeout: 40_000 };

/** True while `pid` runs: not gone, and not ended and waiting for its parent to collect it. */
function alive(pid: number): boolean {
  try {
    const st = readFileSync(`/proc/${pid}/stat`, 'utf8');
    const state = st.slice(st.lastIndexOf(')') + 2, st.lastIndexOf(')') + 3);
    return state !== 'Z' && state !== 'X';
  } catch {
    return false;
  }
}

/** A FIFO in `dir`: reading it waits until the command wrote to it, so a test learns a pid by an event. */
function fifo(dir: string): string {
  const path = join(dir, 'ready');
  assert.equal(spawnSync('mkfifo', [path]).status, 0, 'mkfifo');
  return path;
}

/**
 * Moves the mocked clock on, 50 ms at a time, until `p` settles. Between two moves the real events
 * run (a child's exit), so `run`'s timers fire in their order however slow the machine is.
 */
async function until<T>(t: TestContext, p: Promise<T>): Promise<T> {
  let settled = false;
  p.then(
    () => (settled = true),
    () => (settled = true),
  );
  while (!settled) {
    t.mock.timers.tick(50);
    await new Promise((ok) => setImmediate(ok));
  }
  return p;
}

/**
 * Runs a shell script under a deadline of 0.3 s on the mocked clock, with a grace time of 0.2 s.
 * The script writes the pid of a child it starts to $READY; the deadline comes only after that.
 */
async function stopped(t: TestContext, sh: string): Promise<{ outcome: Outcome; childGone: boolean }> {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const dir = mkdtempSync(join(tmpdir(), 'deadline-'));
  try {
    const ready = fifo(dir);
    const outcome = run(0.3, 'sh', ['-c', `READY=${ready}; ${sh}`], 200);
    const child = Number(await readFile(ready, 'utf8'));
    assert.ok(child > 0);
    assert.equal(alive(child), true, 'the child runs before the deadline');
    t.mock.timers.tick(300);
    const o = await until(t, outcome);
    return { outcome: o, childGone: !alive(child) };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('a command that outlives its deadline is stopped, the step fails and says how long it ran', HANG, () => {
  const r = deadline('0.4', 'sleep', '60');
  assert.equal(r.status, OVER_BUDGET);
  assert.match(r.stdout, /^deadline: the step was stopped after \d+\.\d s, over its budget of 0\.4 s$/m);
});

test('the children of a stopped command are stopped with it', HANG, async (t) => {
  // The shell starts a child that would outlive it by a minute, and waits.
  const r = await stopped(t, 'sleep 60 & echo $! > $READY; wait');
  assert.deepEqual({ code: r.outcome.code, over: r.outcome.over }, { code: OVER_BUDGET, over: true });
  assert.equal(r.childGone, true, 'the child of the stopped command is gone');
});

// Playwright starts its web server this way; a signal to the group does not reach it.
test('a child that left the process group of the command is stopped too', HANG, async (t) => {
  const r = await stopped(t, 'setsid sleep 60 & echo $! > $READY; wait');
  assert.equal(r.outcome.code, OVER_BUDGET);
  assert.equal(r.childGone, true, 'the child in a session of its own is gone');
});

test('a command that ignores the first signal is killed after the grace time', HANG, async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const dir = mkdtempSync(join(tmpdir(), 'deadline-'));
  try {
    const ready = fifo(dir);
    const outcome = run(0.3, 'sh', ['-c', `trap '' INT; echo $$ > ${ready}; exec sleep 60`], 200);
    const pid = Number(await readFile(ready, 'utf8'));
    t.mock.timers.tick(300);
    // An ignored signal is dropped when it is sent: the command has had it and runs on.
    assert.equal(alive(pid), true, 'the command runs on after the SIGINT');
    t.mock.timers.tick(199);
    assert.equal(alive(pid), true, 'the command runs until the grace time is over');
    t.mock.timers.tick(1);
    const o = await until(t, outcome);
    assert.deepEqual({ code: o.code, over: o.over }, { code: OVER_BUDGET, over: true });
    assert.equal(alive(pid), false, 'the command is killed at the end of the grace time');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// The cancel is a real SIGTERM to the step's process. The test reads the child's pid from the
// step's output and waits for the step to end, not for a fixed time (a wait of 2 s for the child
// failed on a busy node: #191).
test('a cancel of the step stops the command and its children', HANG, async () => {
  const step = spawn(process.execPath, ['--disable-warning=ExperimentalWarning', script, '60', 'sh', '-c', 'sleep 60 & echo $!; wait'], {
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  let out = '';
  const pid = new Promise<number>((ok) =>
    step.stdout.on('data', (b: Buffer) => {
      out += b;
      if (out.includes('\n')) ok(Number(out.slice(0, out.indexOf('\n'))));
    }),
  );
  const exited = new Promise<number | null>((ok) => step.on('exit', (code) => ok(code)));
  const closed = new Promise<void>((ok) => step.on('close', () => ok()));
  const child = await pid;
  assert.ok(child > 0);
  step.kill('SIGTERM');
  // The step ends only after it saw its command and the command's children end.
  assert.notEqual(await exited, 0);
  const left = alive(child);
  if (left) process.kill(child, 'SIGKILL');
  assert.equal(left, false, 'the child of the cancelled command is gone');
  // Nothing it started holds its output any more.
  await closed;
});

// The step is held right after it started its command, until the cancel was sent: the cancel
// comes before the step went on to anything else. A step that took its signals only after the
// start died of the SIGTERM and left its command running (on a busy node, #191).
test('a cancel in the moment the command starts stops the command and its children', HANG, async () => {
  const dir = mkdtempSync(join(tmpdir(), 'deadline-'));
  try {
    const go = join(dir, 'go');
    const held = fileURLToPath(new URL('./deadline-held-start.ts', import.meta.url));
    const step = spawn(
      process.execPath,
      ['--disable-warning=ExperimentalWarning', '--import', held, script, '60', 'sh', '-c', 'sleep 60 & echo $!; wait'],
      { stdio: ['ignore', 'pipe', 'inherit'], env: { ...process.env, DEADLINE_HELD_UNTIL: go } },
    );
    let out = '';
    const pid = new Promise<number>((ok) =>
      step.stdout.on('data', (b: Buffer) => {
        out += b;
        if (out.includes('\n')) ok(Number(out.slice(0, out.indexOf('\n'))));
      }),
    );
    const exited = new Promise<number | null>((ok) => step.on('exit', (code) => ok(code)));
    const closed = new Promise<void>((ok) => step.on('close', () => ok()));
    const child = await pid;
    assert.ok(child > 0);
    step.kill('SIGTERM');
    writeFileSync(go, '');
    // The step ends only after it saw its command and the command's children end.
    assert.notEqual(await exited, 0);
    const left = alive(child);
    if (left) process.kill(child, 'SIGKILL');
    assert.equal(left, false, 'the child of the cancelled command is gone');
    // Nothing it started holds its output any more.
    await closed;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a command that ends in time passes its exit code through, with the time it took', HANG, () => {
  const ok = deadline('60', 'sh', '-c', 'echo done');
  assert.equal(ok.status, 0);
  assert.match(ok.stdout, /^done\ndeadline: the step took \d+\.\d s of its 60 s \(exit 0\)$/m);
  const failed = deadline('60', 'sh', '-c', 'exit 7');
  assert.equal(failed.status, 7);
  assert.match(failed.stdout, /took \d+\.\d s of its 60 s \(exit 7\)/);
});

test('without a budget or a command it prints its usage', HANG, () => {
  assert.equal(deadline().status, 2);
  assert.equal(deadline('0', 'true').status, 2);
});

test('the last line names the time and the budget', () => {
  assert.equal(verdict({ code: 0, seconds: 61.26, over: false }, 120), 'deadline: the step took 61.3 s of its 120 s (exit 0)');
  assert.equal(verdict({ code: OVER_BUDGET, seconds: 120.04, over: true }, 120), 'deadline: the step was stopped after 120.0 s, over its budget of 120 s');
});
