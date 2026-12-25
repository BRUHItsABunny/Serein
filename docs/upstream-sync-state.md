# Upstream sync state — 2026-12-25

- Branch: `feat/official-parity`
- Push remote (`origin`): `https://github.com/BRUHItsABunny/Serein` — task branch is pushed at
  `origin/feat/official-parity` (no local upstream tracking configured; push with
  `git push -u origin feat/official-parity`).
- Sync source (`upstream`, fetch only, never push): `https://github.com/ViceVerse-cz/Serein`
- Upstream ref: `upstream/main` @ `cf390ce99a58b708709008cbfaae35b97836ee71` (fetched 2026-12-24;
  base `4e3780d782de6ad4c012d50b89fd7667e962de76`)
- Progress: **91 / 140** upstream commits applied one-per-subagent (batches 1–3 complete, 0 blocked)
- Last applied: `13dc8f30` (roles/members settings pages)
- Guard: `scripts/sync/verify-fork.sh` + `docs/upstream-sync-guard.md`; every applied commit passed `cargo check -p serein` + guard + focused crate tests.

The `upstream` remote is not in `.git/config` right now — only the fetched ref
`refs/remotes/upstream/main` remains. Re-add it before fetching (push URL disabled, per AGENTS.md):

```sh
git remote add upstream https://github.com/ViceVerse-cz/Serein
git remote set-url --push upstream DISABLED
git fetch upstream
```

## Remaining 49 (oldest → newest)

```
4e1ec480 d1077d83 f7ac80b3 c8222327 2246eaa3 aa559bfb c3a8ea4e 26309035 773d71c6 8b030c0a
1ea9a9c3 4ff824e7 32e8186d c2c4ae52 7361b978 5f6e3ab8 69001db8 7c06c2cf b5e50059 d3462242
dfc21de2 b98e3da4 38c29e6f 76c41120 16839645 fe08452f c34f945d 9e067469 4dfcdc51 228b0a8d
40be06c9 4a52b371 0e46e83d 1924eaeb c033f7a4 f8adfc98 490b0e94 4bec6d6d eaa33f39 46992684
18eadeb1 1177aac7 35153b2f c7cccf06 9d325058 0eb5eafc 44bcc4d9 f43368e6 cf390ce9
```

## Resume

Run the Workflow tool with `scriptPath: "scripts/sync/sync-upstream-batch.js"` (checked in here;
the old copy was the session-local `sync-upstream-batch-wf_292b8505-f60.js`) and `args.commits`
set to the next batch (15–30 hashes, one agent per commit). Each agent cherry-picks with `-x`,
runs `cargo check -p serein` + `scripts/sync/verify-fork.sh` and reports applied/skipped/blocked.
The authoritative full order is
`git rev-list --reverse --no-merges 4e3780d7..upstream/main`; skip hashes already applied.
After a batch: record the new progress here, commit and push `origin/feat/official-parity`.
Known pre-existing stale test: `cargo test -p discord-api --lib explicit_dm_ring_and_decline_use_only_scoped_routes`
(fork sends `analytics_location:"call_button"`).

Reverse-engineering context for the parity work (original prompt, sources, live trace
instructions) lives in `docs/official-client-diff.md`; parity traces are `scripts/parity/`.
