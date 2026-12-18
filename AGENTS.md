# Rivet

Rivet is ROMA's engineering intelligence GitHub App (RivetGA). It turns pull
requests, code, builds and tests into evidence-backed answers: what a change
touches, what to validate, why something failed.

Org context: read https://github.com/ROMAGroup/About/blob/main/AGENTS.md first.
How to work: follow https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/AGENTS.md
in this repo. Rules below only add to or override it.
Cross-repo rules: https://github.com/ROMAGroup/About/blob/main/working-across-repos.md

This file is the single source of truth for agent instructions in this repo.
`CLAUDE.md` and `GEMINI.md` only import it. Edit this file, never those two.

## Status
Milestone 1 works: event intake, index, Change Graph, Change Passport as a
check run, RivetGA client. The passport also runs locally on any clone
(README, "Use it today"); ROMA agents use it that way until Rivet is
hosted. Modules 3 to 7 are not built. Plan: [docs/design.md](docs/design.md).
Not hosted yet. Fly.io is the chosen host ([docs/fly.md](docs/fly.md)).
The first deploy and the deploy token, environment and kill switch are the
studio lead's; after that, `.github/workflows/deploy.yml` deploys each
green commit on `main`.

## Build and test
```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```
Tests need `git` and `openssl` on PATH. Speed: [docs/performance.md](docs/performance.md).

## Layout
| Path | What goes there |
|------|-----------------|
| `crates/rivet-core` | Provider-independent models: events, findings, passport |
| `crates/rivet-store` | SQLite: event log, work queue, change requests, cache, passports |
| `crates/rivet-github` | Webhook verification, event normalization, App auth, Checks |
| `crates/rivet-index` | Git reading, per-file extraction, Change Graph |
| `crates/rivet-passport` | Change Passport from two graphs and a diff |
| `crates/rivet-cli` | The `rivet` binary: `serve`, `worker`, local `index`/`passport` |
| `docs/` | Design, setup, performance |

## Repo-specific rules
- Never read, print, log or commit a RivetGA private key or webhook secret.
  Code reads them from files or env vars named in
  [docs/rivetga-setup.md](docs/rivetga-setup.md). Reason: they control the App.
- Every finding carries evidence and a confidence. Say "unknown" rather than
  guess. Reason: the product's value is that findings can be trusted.
- Acknowledge a webhook only after it is durably stored. Reason: GitHub does
  not resend a delivery it saw answered.
- Agents never deploy by hand, start the deploy workflow, or touch the
  deploy token, the `production` environment or the `RIVET_DEPLOY` kill
  switch. A change reaches production only by merging to `main`. Reason:
  the studio lead approved automated deploys, not agents deploying.
- A change to `deploy/fly/pipeline.sh` keeps `pipeline_test.sh` passing
  and adds a case for anything new it decides. Reason: a pipeline bug
  ships to production with nobody watching.
- Never run code from an analysed repository (no build scripts, no tests).
  Reason: pull requests are untrusted input.
