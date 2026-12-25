# Upstream sync state — 2026-12-25

- Branch: `feat/official-parity`
- Upstream ref: `upstream/main` @ `cf390ce9` (fetched 2026-12-24; base `4e3780d7`)
- Progress: **91 / 140** upstream commits applied one-per-subagent (batches 1–3 complete, 0 blocked)
- Last applied: `13dc8f30` (roles/members settings pages)
- Guard: `scripts/sync/verify-fork.sh` + `docs/upstream-sync-guard.md`; every applied commit passed `cargo check -p serein` + guard + focused crate tests.

## Remaining 49 (oldest → newest)

```
4e1ec480 d1077d83 f7ac80b3 c8222327 2246eaa3 aa559bfb c3a8ea4e 26309035 773d71c6 8b030c0a
1ea9a9c3 4ff824e7 32e8186d c2c4ae52 7361b978 5f6e3ab8 69001db8 7c06c2cf b5e50059 d3462242
dfc21de2 b98e3da4 38c29e6f 76c41120 16839645 fe08452f c34f945d 9e067469 4dfcdc51 228b0a8d
40be06c9 4a52b371 0e46e83d 1924eaeb c033f7a4 f8adfc98 490b0e94 4bec6d6d eaa33f39 46992684
18eadeb1 1177aac7 35153b2f c7cccf06 9d325058 0eb5eafc 44bcc4d9 f43368e6 cf390ce9
```

## Resume

Run the workflow script `sync-upstream-batch-wf_292b8505-f60.js` with `args.commits` set to the next batch
(15–30 hashes, one agent per commit). The authoritative full order is
`git rev-list --reverse --no-merges 4e3780d7..upstream/main`; skip hashes already applied.
Known pre-existing stale test: `cargo test -p discord-api --lib explicit_dm_ring_and_decline_use_only_scoped_routes`
(fork sends `analytics_location:"call_button"`).
