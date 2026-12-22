# Rivet

Rivet is ROMA's engineering intelligence GitHub App (RivetGA). It turns pull
requests, code, builds and tests into evidence-backed answers: what a change
touches, what to validate, why something failed.

Org context: read https://github.com/ROMAGroup/About/blob/main/AGENTS.md first.
How to work: follow https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/AGENTS.md
in this repo. Rules below only add to or override it.
Cross-repo rules: https://github.com/ROMAGroup/About/blob/main/working-across-repos.md
Every PR: run Rivet's change passport first ([rivet.md](https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/standards/rivet.md)), then
review it with a fresh subagent, record the verdict and merge with the handbook's
`tools/merge_pr.py` ([review-before-merge.md](https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/standards/review-before-merge.md)).

This file is the single source of truth for agent instructions in this repo.
`CLAUDE.md` and `GEMINI.md` only import it. Edit this file, never those two.

## Status
Milestone 1 works: event intake, index, Change Graph, Change Passport as a
check run, RivetGA client. The passport also runs locally on any clone
(README, "Use it today"). Built since:
- Milestone 2: CI results (check runs, commit statuses) fill the passport;
  pushes are recorded and base branches indexed.
- Milestone 3: CI checks ranked by their history on the same modules.
- Milestone 4: each failed CI check explained: flaky, already failing on
  the base, or likely this change.
- Milestone 5: possible collisions with open changes that share no file.
- Milestone 6: `rivet flow` times review waits, CI and waits to merge.
- Milestone 7: `rivet mcp` serves agents over MCP (stdio): change context,
  a validation plan, explanations, and work results they report.

All seven milestones are built. Plan: [docs/design.md](docs/design.md).
RivetGA is live and posts passports on installed repos. Host: Fly.io
([docs/fly.md](docs/fly.md)). The deploy token, `production` environment
and `RIVET_DEPLOY` kill switch are set (studio lead, 2026-12-18), so
`.github/workflows/deploy.yml` deploys each green commit on `main`, schema
changes included: it snapshots the database volume first (studio lead,
2026-12-21). It refuses to drop or edit a shipped migration: undo one with
a new migration, never by reverting it.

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
| `crates/rivet-cli` | The `rivet` binary: `serve`, `worker`, local `index`/`passport`, `flow`, `mcp` |
| `docs/` | Design, setup, performance |

## Repo-specific rules
- Never read, print, log or commit a RivetGA private key or webhook secret.
  Code reads them from files or env vars named in
  [docs/rivetga-setup.md](docs/rivetga-setup.md). Reason: they control the App.
- Every finding carries evidence and a confidence. Say "unknown" rather than
  guess. Reason: the product's value is that findings can be trusted.
- Acknowledge a webhook only after it is durably stored. Reason: GitHub does
  not resend a delivery it saw answered.
- Agents update Rivet and deploy it without asking the studio lead first
  (studio lead, 2026-12-21): merge to `main` and the pipeline deploys. What
  the rule covers, and when an agent may restart a failed deploy: handbook's
  [deploys.md](https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/standards/deploys.md).
- Agents never run `fly deploy` or `pipeline.sh` by hand, start the deploy
  workflow with `migrations` set to `yes`, or touch the deploy token, the
  `production` environment or the `RIVET_DEPLOY` kill switch. Reason: those
  skip the pipeline's checks or control the live service.
- A change to `deploy/fly/pipeline.sh` keeps `pipeline_test.sh` passing
  and adds a case for anything new it decides. Reason: a pipeline bug
  ships to production with nobody watching.
- Never run code from an analysed repository (no build scripts, no tests).
  Reason: pull requests are untrusted input.
