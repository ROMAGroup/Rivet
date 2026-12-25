# Performance

Measured numbers only. Re-measure after any change to indexing, extraction,
resolution or the store, and update this file in the same PR.

## Setup
- Cloud Linux VM, 4 vCPUs (Intel Xeon 2.1 GHz), 15 GB RAM.
- `cargo build --release`, Rust 1.97.
- Public repositories, shallow-free clones, measured on 2026-12-14:
  tokio (`c0187b1b`), vite (`b021d811b`), requests (`76dfda3d`).
- Wall time from the shell, 3 trials each; ranges are min to max.

## Indexing one commit (`rivet index`)
Cold is an empty database; warm reuses the per-file cache.

| Repo | Files (code) | Cold | Warm | Edges | Unresolved imports |
|------|--------------|------|------|-------|--------------------|
| tokio | 892 (816) | 155-167 ms | 42-46 ms | 2,872 | 11 |
| vite | 3,036 (1,686) | 210-241 ms | 86-92 ms | 2,238 | 246 |
| requests | 130 (37) | 32-41 ms | 11-14 ms | 107 | 0 |

Most of vite's unresolved imports are its own `vite` package, whose
`package.json` entry points at build output that isn't in Git.

Reading JSX came later. Extraction alone, before and after it, on 2026-12-25
(a loop around `extract_file`, one thread, release build; best of 20, 5 and 5):

| Input | Before | After |
|-------|--------|-------|
| 123 versions of Dashboard's `.tsx` files, 1.5 MB | 35 ms | 30 ms |
| 7,408 JavaScript and TypeScript files | 1,746 ms | 1,741 ms |
| 1 MB made to be slow: 600 elements never closed | 3 ms | 12 ms |
| 1 MB made to be slow, all code: `f(`, then 499 times `<a>{`, then `'x' ` | 30 ms | 108 ms |

## Change Passport (`rivet passport --base <range>`)
Cold indexes both commits into an empty database; re-run has both cached.

| Repo | Range | Changed files | Downstream | Tests listed | Cold | Re-run |
|------|-------|---------------|------------|--------------|------|--------|
| tokio | HEAD~1 | 2 | 9 | 8 | 188-205 ms | 80-91 ms |
| tokio | HEAD~10 | 64 | 200 (cap) | 200 (cap) | 255-268 ms | 112-121 ms |
| tokio | HEAD~50 | 150 | 200 (cap) | 200 (cap) | 274-392 ms | 139-153 ms |
| vite | HEAD~1 | 3 | 170 | 67 | 331-347 ms | 180-194 ms |
| vite | HEAD~10 | 29 | 175 | 82 | 351-374 ms | 190-207 ms |
| vite | HEAD~50 | 132 | 170 | 97 | 366-419 ms | 225-233 ms |
| requests | HEAD~1 | 5 | 0 | 1 | 42-46 ms | 24-26 ms |
| requests | HEAD~50 | 34 | 14 | 11 | 63-67 ms | 33-35 ms |

In the worker, the base commit is usually already cached from earlier
pull requests, so a new push costs close to the re-run column plus the
Git fetch.

## Memory
Peak resident memory of `rivet passport`, cold, on one CPU as on the Machine;
Git's processes are counted apart. Measured 2026-12-22, one run each, before
and after the [limits](design.md#limits).

| Change | Before | After |
|--------|--------|-------|
| SourceControl, last 10 commits | 17 MB | 16 MB |
| Dashboard, last 10 commits | 12 MB | 12 MB |
| AgentEvals, last 10 commits | 9 MB | 9 MB |
| Past several limits on both sides | 1,204 MB | 115 MB |

Git stayed under 75 MB in all of these, and is held to 256 MB.

The limits are far from real repositories. The most any ROMA repository uses:

| | Most used | Limit |
|--|-----------|-------|
| Source | 2.6 MiB (SourceControl) | 32 MiB |
| Symbols and imports | 0.9 MiB (SourceControl) | 24 MiB |
| Files | 696 (AgentEvals) | 40,000 |
| One file | 0.3 MB (SourceControl) | 1 MiB |

`rivet index` prints `source_bytes` and `facts_bytes` for any repository.

## Webhook intake
`cargo run --release --example ingest_bench -p rivet-cli`: 2,000 verified,
stored 8 KB deliveries through the request handler, SQLite WAL with
`synchronous=FULL`, one thread. Four runs: 2,099 to 4,794 deliveries/s,
p50 150-336 µs, p99 1.2-2.7 ms. GitHub's 10-second response limit is never
close.

## How to reproduce
```sh
cargo build --release
target/release/rivet index --repo-dir <clone> --db /tmp/r.db
target/release/rivet passport --repo-dir <clone> --base HEAD~10 --db /tmp/r.db
cargo run --release --example ingest_bench -p rivet-cli
```
