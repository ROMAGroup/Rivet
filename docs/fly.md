# Hosting Rivet on Fly.io

This is how ROMA hosts its own Rivet. To host yours, start with
[self-hosting.md](self-hosting.md#on-flyio-instead).

The studio lead chose Fly.io on 2026-12-14. The repository has everything
Fly needs: [`Dockerfile`](../Dockerfile), [`fly.toml`](../fly.toml) and the
start script [`deploy/fly/start.sh`](../deploy/fly/start.sh). The steps
below create an account, spend money and handle the App's private key, so
the studio lead does them; agents don't. Later changes to RivetGA's
settings (steps 8 and 9, except the secret) follow
[rivetga-setup.md](rivetga-setup.md).

## What runs
One Fly Machine (shared-cpu-1x, 512 MB) in `iad` with one 3 GB volume at
`/data`. The start script runs `rivet serve` and `rivet worker` as the
unprivileged `rivet` user against `/data/rivet.db`, keeps Git mirrors in
`/data/repos`, and restarts the Machine if either process stops. Fly ends
HTTPS and forwards to port 8080. `GET /healthz` is the health check.

Rivet must stay on exactly one Machine: both processes share one SQLite
file on one volume, and a second Machine would get its own empty store.
Always pass `--ha=false` and never run `fly scale count` above 1.

Memory: a passport on tokio or vite peaked at 25 MB, and a fresh clone of
vite (an 80 MB repository) at 133 MB, so 256 MB is too tight for large
repositories. Measured 2026-12-14. Since 2026-12-22 analysis has
[limits](design.md#limits) that hold whatever a commit contains.

Intake: `fly.toml` sets `RIVET_BEHIND_FLY`, so that Rivet's
[limits](design.md#intake-under-attack) count clients and not Fly's proxy, and
lets the proxy pass on more connections than Rivet keeps. `turned a request
away` or `closed a connection to make room` in the log means that a delivery
may have been refused: look at RivetGA's
Advanced tab and redeliver, or run `reconcile`.

Disk: Git mirrors keep to a [share of the volume](design.md#disk-space),
with 512 MiB left for the database, and are removed by themselves when space
is short. `no disk space` in the log means that even so there was none: look
at `fly ssh console -C "df -h /data"` and grow the volume
(`fly volumes extend`), which costs $0.15 a month for each GB. The limits are
environment variables; after a change of volume size, set them in `fly.toml`.

## Cost
From Fly's pricing page, read 2026-12-14, for `iad`:

| Item | Monthly |
|------|---------|
| shared-cpu-1x, 512 MB, always on | $3.69 |
| 3 GB volume ($0.15/GB) | $0.45 |
| Shared IPv4, IPv6, one `*.fly.dev` certificate, inbound traffic | $0 |
| Outbound traffic | $0.02/GB (check runs are small) |
| **Total** | **about $4.14** |

New organisations need a card on file after a short trial. A dedicated
IPv4 ($2/month) is not needed.

## Secrets
Set with `fly secrets set`; Fly stores them encrypted and gives them to the
Machine as environment variables. Nothing secret goes in `fly.toml`.

| Secret | Value |
|--------|-------|
| `RIVET_GITHUB_WEBHOOK_SECRET` | The webhook secret also entered in RivetGA (32+ random characters) |
| `RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS` | Only while the webhook secret is [changed](rivetga-setup.md#changing-the-webhook-secret-studio-lead) |
| `RIVET_GITHUB_CLIENT_ID` | RivetGA's Client ID |
| `RIVET_GITHUB_PRIVATE_KEY_B64` | RivetGA's `.pem` file, base64-encoded |

The start script decodes the key into `/run/rivet/github-app.pem` (mode
600, outside the volume, gone when the Machine stops) and removes the
variable before starting Rivet. The worker, which reads what strangers wrote,
gets no webhook secret, and the Git it starts none of Rivet's settings.

## Steps (studio lead)
Commands are for PowerShell on Windows.

1. Install flyctl: `iwr https://fly.io/install.ps1 -useb | iex`, then
   reopen PowerShell and check `fly version`.
2. Sign up: `fly auth signup` (or `fly auth login`), and add a card.
3. Clone Rivet and enter it: `git clone https://github.com/ROMAGroup/Rivet`,
   then `cd Rivet`.
4. Create the app without deploying. App names are global, so pick another
   if `roma-rivet` is taken (Fly updates `fly.toml`):
   `fly launch --copy-config --no-deploy --ha=false --name roma-rivet`
5. Make a webhook secret and keep this PowerShell window open until
   step 8:
   ```powershell
   $b = New-Object byte[] 32; [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($b); $secret = -join ($b | % { $_.ToString('x2') })
   ```
6. In RivetGA's settings, generate a private key (GitHub downloads a
   `.pem` once) and copy the Client ID. Then:
   ```powershell
   $key = [Convert]::ToBase64String([IO.File]::ReadAllBytes("C:\path\to\rivetga.pem"))
   fly secrets set RIVET_GITHUB_WEBHOOK_SECRET=$secret RIVET_GITHUB_CLIENT_ID=<Client ID> RIVET_GITHUB_PRIVATE_KEY_B64=$key
   ```
   Delete the `.pem` from Downloads afterwards, or move it somewhere only
   you can read.
7. Deploy, labelling the image with the commit so the automated
   pipeline knows what runs: `fly deploy --ha=false --image-label (git rev-parse HEAD)`.
   The first deploy also creates the
   3 GB volume from `fly.toml`; `fly volumes list` should show exactly one.
   Then open `https://<app name>.fly.dev/healthz`; it should say `ok`.
8. In RivetGA's settings: Webhook active, URL
   `https://<app name>.fly.dev/webhooks/github`, content type
   `application/json`, and the secret from step 5 (`$secret | Set-Clipboard`
   copies it). Set the permissions and events in
   [rivetga-setup.md](rivetga-setup.md) and save.
9. Install RivetGA on the repositories Rivet should analyse ("Only select
   repositories").
10. Optional, for pull requests opened before step 9:
    `fly ssh console -C "rivet-cmd reconcile --db /data/rivet.db --data /data/repos --repo github:ROMAGroup/<repo>"`
    It can run at any time: it takes turns with the worker, one pull request
    after the other.

## Automated deploys
After the first deploy, `.github/workflows/deploy.yml` deploys every
commit that lands on `main` once CI passes on it. The logic is
[`deploy/fly/pipeline.sh`](../deploy/fly/pipeline.sh), tested in CI by
`pipeline_test.sh` with a pretend Fly. Agents never run it or `fly deploy`
by hand.

What a run does, in order:
- Stops at once unless the kill switch is on (below), without reading the token.
- Checks that CI passed on the commit after it landed on `main`.
- Deploys only the newest commit on `main`, never one older than what runs.
- Refuses unless exactly one Machine runs (the first deploy is by hand).
- Refuses when the running commit is unknown: an image not labelled with a
  commit id, such as a first deploy without `--image-label`.
- Refuses a commit that drops or edits a migration the running one has
  (see "Schema changes").
- Takes a snapshot of the volume and checks for up to 10 minutes or so
  until Fly reports it `created`. Without one it refuses a schema change;
  any other commit deploys with a warning on the run, since the old image
  can still be put back.
- Refuses if the Machine's image changed during that wait.
- Runs `fly deploy --ha=false`, labelling the image with the commit id.
- Waits up to a minute for `/healthz` to answer `ok`, then after 30
  seconds needs `ok` three times in a row with no retries, and the Machine
  started on the new image.
- Asks `/readyz` for up to a minute, on top of that. Rivet has to be `ready`,
  or not ready for the same reason as before the deploy: that is a warning on
  the run, since rolling back would not help.
- If any check fails, marks the run failed. When the schema did not change,
  it first deploys the previous image with the previous commit's `fly.toml`
  and checks it the same way.

### Setup (studio lead)
These create a credential and change repository settings, so the studio
lead does them. Until all three exist, the workflow does nothing.
1. Create a token that can deploy only this app, valid for a year:
   `fly tokens create deploy --app roma-rivet --expiry 8760h --name github-actions`
2. In Rivet's GitHub settings, Environments, create `production`. Under
   deployment branches allow only `main`. Add the secret `FLY_API_TOKEN`
   with the token from step 1. Optional: add yourself as a required
   reviewer to approve each deploy. Without it, anyone with write access,
   the agents' account included, could start a deploy by hand; by rule,
   agents only restart one that hit a passing error, with `migrations` left
   at `no` ([AGENTS.md](../AGENTS.md)).
3. Under Settings, Secrets and variables, Actions, Variables, add the
   repository variable `RIVET_DEPLOY` with the value `on`.

To renew the token, repeat step 1 and replace the secret. `fly tokens list`
and `fly tokens revoke` show and revoke tokens.

### Kill switch
Set `RIVET_DEPLOY` to `off` (or delete it) and no new deploy starts. A
deploy already running finishes or rolls back; cancel it in the Actions
tab to stop it sooner. Turn it back to `on` to resume; the next commit on
`main` deploys, or start the workflow by hand.

### Schema changes
A schema change is any change to the store's `MIGRATIONS` list or
`crates/rivet-store/src/migrations/`. It deploys on merge like any other
commit, but only after its snapshot is finished: a build refuses a database
newer than it knows, so putting the old image back does not undo it. If the
new build is unhealthy, the run fails, names the snapshot and leaves the
restore to a person, because restoring drops every event stored since.

Only new migrations after the existing ones deploy by themselves. The
pipeline refuses a commit where a migration the running build has is gone or
edited: after a revert, the older build would refuse the database and crash,
and an edited migration never runs again. Undo a schema change by adding
another migration.

The snapshot runs before every deploy, so a broken backup step shows up as
a warning before a schema change needs it. Fly keeps each one 5 days and
stores only what changed since the last.

If a run is refused for want of a snapshot, its log says what Fly answered.
If Fly says the token may not take one, the studio lead replaces the token.
To deploy anyway, the studio lead takes one (`fly volumes snapshots create <volume id>`),
waits until `fly volumes snapshots list <volume id>` says `created`, then opens
Actions, **deploy**, **Run workflow** on `main` and types `yes` for
migrations. The same `yes` deploys over an unknown running commit or
a dropped or edited migration.

### Rolling back by hand
1. Turn the kill switch off.
2. `fly releases --image` lists past images. Without a schema change,
   `fly deploy --ha=false --image <image>` puts one back, and you are done.
3. After a schema change an older image refuses the newer database, so it needs
   the snapshot that the failed run names, as below. Or fix forward: that loses
   nothing.
4. Turn the kill switch on when `main` is good again.

**Back to the snapshot.** Fly deletes it after 5 days, so don't wait. Fly
documents no way to give a Machine another volume, so the restored one needs a
new Machine. The old image must be the first to start on it: the newer one would
change the schema again within seconds, and a clone starts whatever image its
Machine has.
```sh
fly machine list                                   # the Machine's id, and its volume
fly machine stop <machine>
fly machine update <machine> --image <old image> --skip-start --yes
fly volumes create rivet_data --snapshot-id <snapshot> --region iad --size 3
fly machine status <machine>                       # stopped, and with the old image?
fly machine clone <machine> --attach-volume <new volume>:/data
fly ssh console --machine <new machine> -C "rivet-cmd verify-db --db /data/rivet.db"
```
- Clone only when `status` shows the old image. If the newer one did start on
  the restored volume, make another from the snapshot and begin again.
- `--size` is at least that of the old volume (`fly volumes list`); without it
  Fly makes 1 GB, which is too small.
- `verify-db` changes nothing, compares every stored delivery with its checksum
  and ends with an error if something is wrong. Go on only if it doesn't. The
  build of #47 and older ones don't have it and say `unknown command`: use
  `rivet-cmd status --db /data/rivet.db`, and go on when that shows the numbers.
- `fly machine destroy <machine>` then removes the old one: the pipeline
  deploys only to a single Machine. Its volume stays, with what arrived after
  the snapshot. Keep it until nothing is missed; deleting it is for good.
- What arrived after the snapshot isn't in the restored database. Redeliver it
  from RivetGA's Advanced tab (possible for 3 days), or run `reconcile` for each
  repository.

The database side was tried with real builds: a copy taken under load had every
delivery answered until then, the older build refused the newer schema, ran on
the copy, took redeliveries, and the newer build could change the schema later.
The Fly commands follow Fly's documentation and were not run.

## Running it
- Logs: `fly logs`. State: `fly status`.
- Does it work? `https://<app name>.fly.dev/readyz` answers `ready`, or `not
  ready:` and why. Nobody is told by itself yet: an uptime monitor can watch it.

  | Answer | What to do |
  |--------|------------|
  | `worker stalled` | No sign of life for 10 minutes: `fly machine restart`, then read the log |
  | `disk full` | Under 64 MiB are free, or a write failed for it: see "Disk" above |
  | `database failing` | A write failed otherwise: read the log |
  | `queue old` | An event has been due for over 2 hours, also when GitHub is away that long: look at the numbers below and at the log |

- The numbers: `fly ssh console -C "rivet-cmd status --db /data/rivet.db"`.
  Events by state, `oldest_pending_s` and `oldest_due_s` (some wait for a time
  of their own, so only the second means that the worker is behind),
  `worker_beat_s` and `free_disk_mb`.
- Retry events that ran out of attempts:
  `fly ssh console -C "rivet-cmd requeue-dead --db /data/rivet.db"`.
- Changing a secret or deploying restarts the Machine. Requests and events
  that Rivet is working on are finished or put back first, within Fly's
  `kill_timeout` of 30 seconds. GitHub doesn't retry
  deliveries that fail during a restart: Rivet looks for new and changed pull
  requests itself a minute after each start. Redeliver a missed CI result from
  RivetGA's Advanced tab.
- `GitHub is away` in the log needs nothing: events wait until it answers. If
  it goes on, look at GitHub's status page, then at RivetGA. When only one
  repository is meant, its events wait for a day.
- Fly snapshots volumes daily; the first 10 GB of snapshots a month are free.
