# Hooking Rivet to the RivetGA GitHub App

Rivet runs as the RivetGA GitHub App. Agents do its settings steps in the
studio lead's Chrome, under the Handbook's
[browser steps](https://github.com/ROMAGroup/DevelopmentHandbook/blob/main/standards/where-work-runs.md#browser-steps-do-them-in-chrome)
rule, which also says what still needs a yes. Anything that handles the
App's private key or webhook secret is marked **(studio lead)**: agents
never do it.

To run a Rivet of your own, follow [self-hosting.md](self-hosting.md); it uses
the tables below.

## Permissions
Least privilege for what Rivet reads and writes. Set under the App's settings, Permissions
and events.

| Permission | Access | Why |
|------------|--------|-----|
| Repository: Metadata | Read-only | Required by GitHub for every App |
| Repository: Contents | Read-only | Fetch the pull request's commits; receive `push` |
| Repository: Pull requests | Read-only | Receive `pull_request`; list open PRs to reconcile |
| Repository: Checks | Read and write | Publish the Change Passport as a check run; receive `check_run` |
| Repository: Commit statuses | Read-only | Receive `status` from CI that reports commit statuses |

Nothing else: no organization permissions, no write access to code, issues
or pull requests. Installation tokens are narrowed further to one repository
per request.

## Webhook events
Subscribe to **Pull request**, **Pull request review**, **Push**, **Check
run** and **Status**. GitHub sends `installation` and
`installation_repositories` to every App without a subscription; Rivet uses
them to know which repositories it may read. Check run and status
events carry CI results into each passport. Pull request review events
time reviews for `rivet flow`. A push to a branch that
open pull requests target is indexed at once, to keep passports fast.

## Steps
1. Have a public HTTPS host for Rivet (see Hosting below). Rivet doesn't
   terminate TLS itself; the host or a proxy in front of it must.
2. In RivetGA's settings, set:
   - Webhook: active.
   - Webhook URL: `https://<your host>/webhooks/github`.
   - Content type: `application/json`.
   - Webhook secret **(studio lead)**: a new random value of at least 32
     characters.
3. Set the permissions and events above and save. Existing installations
   must accept the new permissions (GitHub asks the org owner).
4. **(studio lead)** Generate a private key. GitHub downloads a `.pem` file once.
5. **(studio lead)** Put the key and the webhook secret on the host as files readable only by
   the Rivet process (for example mode `600`), or as the host's secrets.
   Never commit them or paste them into chat or an issue.
6. Note the App's Client ID (shown on its settings page).
7. Install RivetGA on the repositories Rivet should analyse ("Only select
   repositories").

RivetGA stays private: under Advanced, never make it public. Anyone could then
install it, and ROMA's host would do their work at ROMA's cost.

## Configuration
| Variable | Meaning |
|----------|---------|
| `RIVET_GITHUB_CLIENT_ID` | App Client ID (or set `RIVET_GITHUB_APP_ID`) |
| `RIVET_GITHUB_APP_ID` | Numeric App ID, used if no Client ID is set |
| `RIVET_GITHUB_PRIVATE_KEY_FILE` | Path to the App's `.pem` key |
| `RIVET_GITHUB_WEBHOOK_SECRET_FILE` | Path to a file holding the webhook secret |
| `RIVET_GITHUB_WEBHOOK_SECRET` | The secret itself, if the host only offers env vars |
| `RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS` | The secret before that, only while it is being changed (below) |
| `RIVET_GITHUB_API_BASE` | API URL, default `https://api.github.com` (GitHub Enterprise only) |
| `RIVET_GITHUB_GIT_BASE` | Git URL, default `https://github.com` |
| `RIVET_BEHIND_FLY` | `true` only behind Fly's proxy: clients are then told apart by `Fly-Client-IP` |
| `RIVET_MAX_FETCH_MB`, `RIVET_MAX_MIRROR_MB`, `RIVET_MAX_MIRRORS_MB`, `RIVET_DISK_RESERVE_MB` | How the volume is shared out ([design.md](design.md#disk-space)) |
| `RIVET_STOP_SECONDS` | How long the worker has to finish its event when told to stop, default 20. The host has to wait longer than this before it kills Rivet (`kill_timeout` in `fly.toml`) |
| `RIVET_LOG` | `error`, `warn`, `info` (default), `debug`, `trace` |

Each secret must be at least 16 bytes; Rivet refuses to start otherwise. Only
`rivet serve` needs them: don't give them to the worker.

### Changing the webhook secret **(studio lead)**
GitHub does not send a delivery again that was refused, so both secrets are
good for a while:
1. Set `RIVET_GITHUB_WEBHOOK_SECRET` to the new one and
   `RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS` to the old one, and restart Rivet.
2. Enter the new one in RivetGA's settings.
3. While GitHub still uses the old one, the log says `signed with the previous
   webhook secret`. Once a later delivery comes in without that line, unset
   `RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS` and restart again.

If the old secret leaked, skip the overlap: change both sides at once and
redeliver what was refused from RivetGA's Advanced tab.

A build from before `RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS` existed (up to #54)
refuses the old secret. So finish the change, or undo it on both sides, before
you go back to one.

## Running
The host needs `git`. Build with `cargo build --release`, then run two
processes against the same database:

```sh
rivet serve  --db /var/lib/rivet/rivet.db --addr 127.0.0.1:8080
rivet worker --db /var/lib/rivet/rivet.db --data /var/lib/rivet/data
```

A minute after each start the worker picks up pull requests whose deliveries
were missed. To do it at once for one repository:

```sh
rivet reconcile --db /var/lib/rivet/rivet.db --data /var/lib/rivet/data --repo github:OWNER/NAME
```

`GET /healthz` answers `200` when the database is reachable, and `GET /readyz`
when Rivet does its work: see [fly.md](fly.md#running-it). `rivet status`
prints queue counts, ages and free space; `rivet verify-db` checks a database
that was restored; `rivet requeue-dead` retries events that ran out of
attempts. Run only one worker per data directory.

To try the analysis without the App: `rivet passport --repo-dir <clone>
--base main --markdown`.

## Hosting
The studio lead chose Fly.io on 2026-12-14; follow [fly.md](fly.md). The
comparison below is kept for reference.

Rivet needs one always-on process pair, a small disk for SQLite and Git
mirrors, and a public HTTPS URL. Prices were read from each provider's
pricing page on 2026-12-13 and may change. The studio lead decides; nothing
is set up.

| Option | Monthly cost | Notes |
|--------|--------------|-------|
| Fly.io, shared-cpu-1x 512 MB + 3 GB volume | about $3.69 + $0.45 | Free plan gives $1 credit; with a card, $5 of usage a month is included. HTTPS included. US regions. |
| Fly.io, shared-cpu-1x 256 MB + 3 GB volume | about $2.19 + $0.45 | Same, less memory; large repos may need more. |
| DigitalOcean Basic droplet, 1 GB | $6 | You run the OS, updates and a TLS proxy (for example Caddy, which needs a domain). Backups +20%. |
| DigitalOcean Basic droplet, 512 MB | $4 | Tight for indexing big repos. |
| Hetzner Cloud CX23 (EU only) | €5.99 | 2 vCPU, 4 GB. EU data centres; Hetzner's page showed it unavailable on 2026-12-13. US plans start at €17.99. |
| A studio PC + Cloudflare Tunnel | $0 hosting | PC must stay on; deliveries missed while it's off are only partly made up for when it starts. Quick tunnels change URL on restart and are for testing only; a named tunnel needs a Cloudflare account and a domain (pricing not checked). |

All of these spend money or change accounts, so none is done without the
studio lead's OK.
