# Hosting Rivet on Fly.io

The studio lead chose Fly.io on 2026-12-14. The repository has everything
Fly needs: [`Dockerfile`](../Dockerfile), [`fly.toml`](../fly.toml) and the
start script [`deploy/fly/start.sh`](../deploy/fly/start.sh). The steps
below create an account, spend money and handle the App's private key, so
the studio lead does them; agents don't.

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
repositories. Measured 2026-12-14.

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
| `RIVET_GITHUB_CLIENT_ID` | RivetGA's Client ID |
| `RIVET_GITHUB_PRIVATE_KEY_B64` | RivetGA's `.pem` file, base64-encoded |

The start script decodes the key into `/run/rivet/github-app.pem` (mode
600, outside the volume, gone when the Machine stops) and removes the
variable before starting Rivet.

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
7. Deploy: `fly deploy --ha=false`. The first deploy also creates the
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

## Running it
- Logs: `fly logs`. State: `fly status`.
- Queue counts: `fly ssh console -C "rivet-cmd status --db /data/rivet.db"`.
- Retry events that ran out of attempts:
  `fly ssh console -C "rivet-cmd requeue-dead --db /data/rivet.db"`.
- Changing a secret or deploying restarts the Machine. GitHub doesn't retry
  deliveries that fail during a restart; redeliver them from RivetGA's
  Advanced tab, or run `reconcile`.
- Fly snapshots volumes daily; the first 10 GB of snapshots a month are free.
