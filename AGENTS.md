# Rivet

Rivet is ROMA's engineering intelligence GitHub App (RivetGA). It turns pull
requests, code, builds and tests into evidence-backed answers: what a change
touches, what to validate, why something failed.

How ROMA works: read
https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/AGENTS.md first. It is
enough to start, and says when to open more. This file adds to it.
Only this file holds agent instructions here; `CLAUDE.md` and `GEMINI.md`
import it.

## Status
All seven milestones of [docs/design.md](docs/design.md) are built: event
intake, index, Change Graph and passport; CI results and their history;
explained failures; collisions between open changes; `rivet flow`; `rivet mcp`.
RivetGA is live on every ROMA repo, on Fly.io ([docs/fly.md](docs/fly.md)).
`.github/workflows/deploy.yml` deploys each green commit on `main`, schema
changes included, after a snapshot of the database. It refuses to drop or edit
a shipped migration: undo one with a new migration, never by reverting it.

## Build and test
```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && scripts/test.sh
```
`scripts/test.sh` is `cargo test` with several test programs at once; plain
`cargo test` runs the same tests, slower. Tests need `git` and `openssl` on PATH. Speed: [docs/performance.md](docs/performance.md).

## Repo-specific rules
- Never read, print, log or commit a RivetGA private key or webhook secret.
  Code reads them from files or env vars named in
  [docs/rivetga-setup.md](docs/rivetga-setup.md). Reason: they control the App.
- Every finding carries evidence and a confidence. Say "unknown" rather than
  guess. Reason: the product's value is that findings can be trusted.
- Acknowledge a webhook only after it is durably stored. Reason: GitHub does
  not resend a delivery it saw answered.
- Agents update Rivet and deploy it without asking (studio lead, 2026-12-21):
  merge to `main` and the pipeline deploys. When a failed deploy may be started
  again: the handbook's
  [deploys.md](https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/standards/deploys.md).
- Agents never run `fly deploy` or `pipeline.sh` by hand, start the deploy
  workflow with `migrations` set to `yes`, or touch the deploy token, the
  `production` environment or the `RIVET_DEPLOY` kill switch. Reason: those
  skip checks or control the live service.
- A change to `deploy/fly/pipeline.sh` keeps `pipeline_test.sh` passing
  and adds a case for anything new it decides. Reason: a pipeline bug
  ships to production with nobody watching.
- Never run code from an analysed repository (no build scripts, no tests).
  Reason: pull requests are untrusted input.
