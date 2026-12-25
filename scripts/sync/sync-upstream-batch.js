export const meta = {
  name: 'sync-upstream-batch',
  description: 'Cherry-pick upstream commits one per subagent with fork regression guards',
  phases: [{ title: 'Sync' }],
};
// Invoke with the Workflow tool: { scriptPath: "scripts/sync/sync-upstream-batch.js",
// args: { commits: ["<sha>", ...], setup: "<optional local build environment note>" } }. See docs/upstream-sync-state.md + docs/upstream-sync-guard.md.
// Sequential on purpose: every agent commits to the same checkout. Stops at the first commit
// that is not applied or skipped, so nothing lands on top of an unresolved one.
const REPORT = {
  type: 'object',
  properties: {
    sha: { type: 'string' },
    status: { enum: ['applied', 'skipped', 'blocked'] },
    commit: { type: 'string', description: 'resulting local commit hash, empty if none' },
    conflicts: { type: 'array', items: { type: 'string' } },
    forkCode: { type: 'string', description: 'fork code touched or adapted, and how it was preserved' },
    improvements: { type: 'array', items: { type: 'string' } },
    tests: { type: 'array', items: { type: 'string' }, description: 'commands run and their real outcome' },
    notes: { type: 'string' },
  },
  required: ['sha', 'status', 'commit', 'conflicts', 'forkCode', 'improvements', 'tests', 'notes'],
};
const results = [];
for (const sha of args.commits) {
  let report;
  try {
    report = await agent(
      `Sync ONE upstream commit into this fork checkout (the current directory, branch feat/official-parity).

Upstream commit: ${sha} (already available locally; do not fetch).
Read docs/upstream-sync-guard.md first and preserve every fork invariant there.

The fork's own work on this branch must keep working: agent access, official-client parity (gateway,
QoS, voice, calls, Go Live, focus/read state) and the plugin host. See it with
\`git log --no-merges a59506f3..0673777a\` and \`git diff a59506f3 0673777a -- <file>\`. Before resolving
a conflict, check what the fork changed in that file and why. Also check files that merged without a
conflict: moved, renamed or rewritten upstream code can silently drop a fork hook. Never take a whole
file from "theirs" when the fork changed it. If upstream has a better version of something the fork
also does, combining them is welcome when all fork behaviour is kept; report it under improvements.
Do not add unrelated refactors or features.

${args.setup ? `Build environment: ${args.setup}\n` : ''}Procedure:
1. git status --short. If tracked files are modified or a cherry-pick is in progress, change nothing
   and report blocked. Leave untracked files alone.
2. git cherry-pick -x ${sha}. If empty, git cherry-pick --skip and report skipped. On conflict, resolve,
   git add the resolved files, then GIT_EDITOR=true git cherry-pick --continue.
3. CARGO_TARGET_DIR=C:/st cargo check --locked -j 12 -p serein must pass.
4. CARGO_TARGET_DIR=C:/st bash scripts/sync/verify-fork.sh must pass. Fix the code, not the guard. Change
   the guard only when code it greps for moved, keeping the check equally strict, and say so in notes.
5. Run focused tests for the crates the commit touched, including the ui i18n test if locales changed.
   Every Fluent key, including fork-only ones, must stay in all catalogs.
6. Put fixes in the same commit with git commit --amend --no-edit, keeping upstream's author and the
   "cherry picked from" line. Rerun the checks a fix invalidates. Finish with a clean tracked tree.
Run long builds with a long timeout and wait for them. Never push, reset, rebase, stash or skip hooks.
If you cannot resolve it without losing fork behaviour, git cherry-pick --abort and report blocked.
Report only what you actually ran; list failures even if they look pre-existing.`,
      { label: `sync:${sha}`, phase: 'Sync', schema: REPORT },
    );
  } catch (error) {
    report = { sha, status: 'blocked', notes: String(error) };
  }
  report = report || { sha, status: 'blocked', notes: 'agent returned no result' };
  results.push(report);
  log(`${sha}: ${report.status} (${results.length}/${args.commits.length})`);
  if (report.status === 'blocked') break;
}
return { results, notRun: args.commits.slice(results.length) };
