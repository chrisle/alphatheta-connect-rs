import { runPort } from './run.ts';

await runPort({ sha: 'main', push: false, dryRun: true }, new AbortController().signal, console.log);
