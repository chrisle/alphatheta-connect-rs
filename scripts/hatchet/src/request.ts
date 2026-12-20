export const REPO = 'chrisle/alphatheta-connect';
export const EVENT = 'alphatheta-connect:push';
export const WORKFLOW = 'alphatheta-connect-port';

export type Input = {
  repository?: { full_name?: string };
  ref?: string;
  after?: string;
  deleted?: boolean;
  sha?: string;
  dry_run?: boolean;
};

export type Request = { sha: string; push: boolean; dryRun: boolean };

export function readRequest(input: Input): Request | { skipped: string } {
  const push = 'ref' in input || 'repository' in input || 'after' in input;
  if (push) {
    if (input.repository?.full_name !== REPO || input.ref !== 'refs/heads/main' || input.deleted) {
      return { skipped: 'unrelated push' };
    }
  } else if (Object.keys(input).some((key) => !['sha', 'dry_run'].includes(key))) {
    throw new Error('Manual runs accept only sha and dry_run');
  }
  if ('dry_run' in input && typeof input.dry_run !== 'boolean') {
    throw new Error('dry_run must be a boolean');
  }
  const sha = push ? input.after : 'sha' in input ? input.sha : 'main';
  if ((push || 'sha' in input) &&
      (typeof sha !== 'string' || !/^[a-f0-9]{40}$/.test(sha) || /^0+$/.test(sha))) {
    throw new Error('Expected a full upstream commit SHA');
  }
  return { sha: sha!, push, dryRun: input.dry_run === true };
}
