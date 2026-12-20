import { ConcurrencyLimitStrategy } from '@hatchet-dev/typescript-sdk';
import { hatchet } from './hatchet.ts';
import { EVENT, readRequest, WORKFLOW, type Input } from './request.ts';
import { runPort } from './run.ts';

const port = hatchet.task({
  name: WORKFLOW,
  onEvents: [EVENT],
  concurrency: {
    expression: "'rust-main'",
    maxRuns: 1,
    limitStrategy: ConcurrencyLimitStrategy.GROUP_ROUND_ROBIN,
  },
  scheduleTimeout: '72h',
  executionTimeout: '3h',
  retries: 0,
  fn: async (input: Input, ctx) => {
    const request = readRequest(input);
    if ('skipped' in request) return request;
    const result = await runPort(request, ctx.abortController.signal, (line) => {
      void ctx.logger.info(line);
    });
    return { result, dry_run: request.dryRun };
  },
});

const worker = await hatchet.worker(WORKFLOW, { slots: 1, workflows: [port] });
await worker.start();
