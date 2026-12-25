// Workflow script: cherry-pick a batch of upstream commits, one subagent per commit.
// Invoke with the Workflow tool: { scriptPath: "scripts/sync/sync-upstream-batch.js",
// args: { commits: ["<sha>", ...] } }. See docs/upstream-sync-state.md + docs/upstream-sync-guard.md.
export const meta = {
  name: 'sync-upstream-batch',
  description: 'Cherry-pick upstream commits one per subagent with fork regression guards',
  phases: [{ title: 'Sync' }],
};
const commits = args.commits;
const results = [];
for (const sha of commits) {
  let report = '';
  try {
    report = await agent(
      `You are syncing ONE upstream commit into the fork repo at C:/serein (current dir, branch feat/official-parity).

Upstream commit: ${sha}
Read docs/upstream-sync-guard.md first; preserve every fork invariant there.

Procedure:
1. git status --short (untracked .openidea/, official.json, serein.jsonl are user files; if staged changes or a cherry-pick is in progress, abort to clean state and report blocked).
2. git cherry-pick -x ${sha}  (empty: git cherry-pick --skip; conflict: resolve keeping fork hooks/invariants, git add files, GIT_EDITOR=true git cherry-pick --continue).
3. CARGO_TARGET_DIR=C:/st cargo check --locked -j 8 -p serein must pass.
4. CARGO_TARGET_DIR=C:/st scripts/sync/verify-fork.sh must pass (fix regressions, amend commit with git commit --amend --no-edit).
5. Run a focused test for crates the commit touched when practical.
Never push, reset, or rebase. If truly unresolvable: git cherry-pick --abort and report blocked.

Reply ONLY compact JSON: {"sha":"${sha}","status":"applied|skipped|blocked","conflicts":[],"tests":[],"notes":"..."}`,
      { label: `sync:${sha}`, phase: 'Sync' },
    );
  } catch (error) {
    report = JSON.stringify({ sha, status: 'blocked', notes: String(error) });
  }
  results.push({ sha, report });
  if (/"status"\s*:\s*"blocked"/.test(report)) break;
}
return results;
