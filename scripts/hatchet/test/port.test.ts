import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import { readRequest, REPO } from '../src/request.ts';

test('only the upstream main push or a valid manual request is eligible', () => {
  const sha = 'a'.repeat(40);
  const push = { repository: { full_name: REPO }, ref: 'refs/heads/main', after: sha };
  assert.deepEqual(readRequest(push), { sha, push: true, dryRun: false });
  for (const other of [{ deleted: true }, { ref: 'refs/heads/dev' }, { repository: {} }]) {
    assert.ok('skipped' in readRequest({ ...push, ...other }));
  }
  assert.deepEqual(readRequest({}), { sha: 'main', push: false, dryRun: false });
  assert.deepEqual(readRequest({ sha, dry_run: true }), { sha, push: false, dryRun: true });
  assert.throws(() => readRequest({ ...push, after: undefined }));
  assert.throws(() => readRequest({ sha: '-c foo' }));
  assert.throws(() => readRequest({ sha: '0'.repeat(40) }));
  assert.throws(() => readRequest(JSON.parse('{"dry_run":"false"}')));
  assert.throws(() => readRequest(JSON.parse('{"dryRun":true}')));
});

// Exercise the actual script with three disposable Git remotes. Block all
// transports except file, even if a future edit changes a clone or push URL.
function fixture(t: TestContext) {
  const home = mkdtempSync(join(tmpdir(), 'port-fixture-'));
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const env = {
    HOME: home, TMPDIR: home, PATH: home + ':' + process.env.PATH,
    GIT_ALLOW_PROTOCOL: 'file', GIT_CONFIG_NOSYSTEM: '1',
    GIT_AUTHOR_NAME: 'Fixture', GIT_AUTHOR_EMAIL: 'a@example.org',
    GIT_COMMITTER_NAME: 'Fixture', GIT_COMMITTER_EMAIL: 'a@example.org',
  };
  function git(...args: string[]) {
    return execFileSync('git', args, { cwd: home, env, encoding: 'utf8' }).trim();
  }
  git('config', '--global', `url.file://${home}/.insteadOf`, 'https://github.com/chrisle/');
  const upstream = 'alphatheta-connect.git';
  const rust = 'alphatheta-connect-rs.git';
  const rbx = 'rbxport.git';
  for (const path of [upstream, rust, rbx]) git('init', '-q', '-b', path === rbx ? 'dev' : 'main', path);
  function commit(path: string, name: string, contents: string) {
    writeFileSync(join(home, path, name), contents);
    git('-C', path, 'add', '-A');
    git('-C', path, 'commit', '-qm', 'fixture');
    return git('-C', path, 'rev-parse', 'HEAD');
  }
  const old = commit(upstream, 'README', 'old');
  const base = commit(upstream, 'README', 'base');
  const latest = commit(upstream, 'README', 'latest');
  commit(rust, 'UPSTREAM_COMMIT', base + '\n');
  mkdirSync(join(home, rbx, 'crates/rbl-link'), { recursive: true });
  commit(rbx, 'crates/rbl-link/Cargo.toml',
    `alphatheta-connect = { git = "https://github.com/chrisle/alphatheta-connect-rs", rev = "${old}", default-features = false }`);
  for (const file of ['agents/upstream-porter.md', 'skills/port-upstream/SKILL.md']) {
    mkdirSync(join(home, '.claude', file, '..'), { recursive: true });
    writeFileSync(join(home, '.claude', file), 'fixture');
  }
  const stub = (name: string, commands: string) =>
    writeFileSync(join(home, name), '#!/bin/bash\nset -eu\necho "' + name + ' $*" >> "$HOME/log"\n' + commands,
      { mode: 0o755 });
  writeFileSync(join(home, 'log'), '');
  stub('gh', `case "$1 $2" in
    'pr list') if [[ "$FAIL" != orphan ]]; then echo https://example.org/pr; fi ;;
    'pr create') echo https://example.org/pr ;;
    'pr view') echo MERGED ;;
    'pr merge'|'auth status') exit 0 ;;
    *) exit 1 ;;
  esac`);
  stub('claude', `if [[ "$1" == auth ]]; then exit 0; fi
    echo summary > ../port/summary.md
    mkdir -p src
    echo ported > src/lib.rs
    if [[ "$FAIL" == protected ]]; then mkdir scripts; echo x > scripts/unsafe; fi`);
  stub('cargo', `if [[ "$1" == check ]]; then
    grep -F 'path = "../../../rust"' crates/rbl-link/Cargo.toml
  fi
  [[ "$FAIL" != "$1" ]]`);
  function run(target = 'main', trigger = 'manual', mode = 'apply', fail = '') {
    const result = spawnSync('/bin/bash', [join(import.meta.dirname, '../port.sh'), target, trigger, mode],
      { cwd: home, env: { ...env, FAIL: fail }, encoding: 'utf8' });
    return { ...result, log: readFileSync(join(home, 'log'), 'utf8') };
  }
  return { run, git, rust, old, latest, base };
}

test('plan, duplicate, outdated delivery and rollback never invoke agent or GitHub CLI', t => {
  const { run, old, latest, base } = fixture(t);
  assert.match(run(latest, 'push', 'plan').stdout, /Would port/);
  assert.match(run(base).stdout, /already at/);
  assert.match(run(old, 'push').stdout, /superseded/);
  const rollback = run(old);
  assert.equal(rollback.status, 1);
  assert.match(rollback.stdout, /rollback/);
  assert.equal(rollback.log, '');
});

test('only a checked branch can merge, duplicate events skip it', t => {
  const { run, latest, git, rust } = fixture(t);
  const port = run(latest, 'push');
  assert.equal(port.status, 0, port.stdout + port.stderr);
  const branch = 'sync/upstream-' + latest.slice(0, 10);
  const commit = git('-C', rust, 'rev-parse', branch);
  assert.equal(git('-C', rust, 'show', branch + ':UPSTREAM_COMMIT'), latest);
  assert.ok(port.log.includes('--match-head-commit ' + commit));
  assert.match(port.log, /cargo check -p rbl-link/);
  assert.match(run().stdout, /already exists/);
  const orphan = run('main', 'manual', 'apply', 'orphan');
  assert.equal(orphan.status, 1);
  assert.match(orphan.stdout, /without an open PR/);
  assert.equal(orphan.log.match(/gh pr create/g)?.length, 1);
});

for (const check of ['test', 'check', 'protected']) {
  test('no merge after failed ' + check, t => {
    const result = fixture(t).run('main', 'manual', 'apply', check);
    assert.equal(result.status, 1);
    assert.doesNotMatch(result.log, /gh pr merge/);
    if (check === 'protected') assert.doesNotMatch(result.log, /gh pr create/);
    else assert.match(result.log, /gh pr create .*\[needs attention\]/);
  });
}
