# Upstream port worker

GitHub sends pushes from `chrisle/alphatheta-connect` to a signed Hatchet
webhook. The receiver emits `alphatheta-connect:push` for `refs/heads/main`.
The `alphatheta-connect-port` task runs one port at a time. There is no timer.
A queued push that a newer commit superseded is skipped. The latest push
covers the full diff from `UPSTREAM_COMMIT`.

## Start

Use Node 24, pnpm 10, Git, GitHub CLI, Claude Code, Rust with rustfmt and
Clippy, a C toolchain, Perl and libpcap. Check that `gh` can push to the Rust
repository and create and merge PRs. Sign in to Claude on the worker host.
Install the private agent and skill from a checkout that has `.claude/` via
`scripts/install-agent.sh <worker-host>`. The files stay outside Git.

Run these commands in `scripts/hatchet`. The wrapper reads the `development`
Hatchet profile when `HATCHET_CLIENT_TOKEN` is absent.

```sh
pnpm install --frozen-lockfile
pnpm typecheck
pnpm test
pnpm plan                         # compare both main branches locally
./start.sh                        # register the task and listen
```

For the M2 service, install the contents of this directory under
`~/.local/share/alphatheta-connect-port/` and install dependencies there.
The launch agent is `com.chrisle.alphatheta-connect-port`. Keep the service
and foreground worker from running together during upgrades.

In another terminal, check registration and connect the GitHub webhook once
with an account that can manage hooks on the TypeScript repository.

```sh
./start.sh manual --dry-run
./start.sh setup-webhook --check
./start.sh setup-webhook
```

## Backfill and recovery

Check the Hatchet run output for the planned range and branch. Both dry runs
stop before the agent, cargo, branch creation and PR operations. The live
commands below can push a branch and squash-merge into Rust `main`.

```sh
./start.sh manual                 # catch up to current TypeScript main
./start.sh manual --sha "$SHA"    # full upstream SHA, reachable from main
```

The same workflow accepts `{}` for a live backfill or `{"dry_run":true}`
for a plan. Supply `sha` to select a commit. The target must descend from
the recorded checkpoint. Failed runs have no automatic retries.

Each run uses fresh clones. The worker gates the candidate with cargo fmt,
build and test with all features, Clippy with warnings denied, and
`cargo check -p rbl-link` on RBXport `dev` with the dependency temporarily
pointed at the candidate. The public RBXport pin remains unchanged.

If a check fails, inspect the `[needs attention]` PR and the worker log.
A replay skips an open PR for the same SHA. A branch without an open PR
stops the run. Inspect the existing branch before opening its PR or retiring
it to allow a fresh run. The worker never overwrites an existing branch.
If Rust `main` moved, review any open PR before retrying from the new base.
