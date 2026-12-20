import { parseArgs } from 'node:util';
import { hatchet } from './hatchet.ts';
import { readRequest, WORKFLOW } from './request.ts';

const { values } = parseArgs({
  options: { sha: { type: 'string' }, 'dry-run': { type: 'boolean' } },
});
const input = { ...('sha' in values ? { sha: values.sha } : {}), dry_run: !!values['dry-run'] };
readRequest(input);
const run = await hatchet.runNoWait(WORKFLOW, input);
console.log(`Queued ${WORKFLOW} run ${await run.getWorkflowRunId()}`);
process.exit(0);
