// Test fixture of deadline.test.ts, loaded with --import into `node ux/deadline.ts`: after `spawn`
// returns, the process is held until the file named by DEADLINE_HELD_UNTIL exists. A cancel the test
// sends meanwhile reaches the step in the moment between starting its command and going on, as it
// can on a loaded host where the step gets no CPU right then (#191).
import { existsSync } from 'node:fs';
import { createRequire, syncBuiltinESMExports } from 'node:module';

const until = process.env.DEADLINE_HELD_UNTIL;
if (until) {
  const cp = createRequire(import.meta.url)('node:child_process') as typeof import('node:child_process');
  const spawn = cp.spawn;
  cp.spawn = ((...args: Parameters<typeof spawn>) => {
    const child = spawn(...args);
    while (!existsSync(until)) {
      /* held: no event of this process runs */
    }
    return child;
  }) as typeof spawn;
  syncBuiltinESMExports();
}
