import { spawn } from 'node:child_process';
import { join } from 'node:path';
import type { Request } from './request.ts';

export function runPort(request: Request, signal: AbortSignal, log: (line: string) => void) {
  signal.throwIfAborted();
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) => !key.startsWith('HATCHET_')),
  );
  const args = [
    join(import.meta.dirname, '../port.sh'),
    request.sha,
    request.push ? 'push' : 'manual',
    request.dryRun ? 'plan' : 'apply',
  ];
  return new Promise<string>((resolve, reject) => {
    // Stop the entire process group on cancellation, including Claude or cargo.
    const child = spawn('bash', args, { detached: true, env, stdio: ['ignore', 'pipe', 'pipe'] });
    const cancel = () => {
      if (child.pid) {
        try { process.kill(-child.pid, 'SIGTERM'); } catch { /* already exited */ }
      }
    };
    signal.addEventListener('abort', cancel, { once: true });
    let output = '';
    child.stdout.setEncoding('utf8').on('data', (data: string) => {
      output = (output + data).slice(-2048);
      log(data.trim());
    });
    child.stderr.pipe(process.stderr, { end: false });
    child.once('error', reject);
    child.once('close', (code, reason) => {
      signal.removeEventListener('abort', cancel);
      const last = output.trim().split('\n').at(-1);
      if (code === 0 && last) resolve(last);
      else reject(new Error(`Port failed (${reason ?? code}): ${last || 'see worker log'}`));
    });
  });
}
