# Run Rivet on your own hosting

Anyone may run their own Rivet under its [license](../LICENSE). You register
your own GitHub App and run Rivet on your own machine or hosting account, so
your code, your secrets and the bill stay with you. ROMA has no part in it and
runs nothing for you.

It takes about seven steps. You need:
- An account or organization on GitHub whose settings you may change.
- A Linux machine that stays on, with Docker, `git` and `openssl`, or a Fly.io
  account ([below](#on-flyio-instead)). 512 MB of memory and 3 GB of disk run
  Rivet; building it takes more ([step 4](#4-build-and-start-rivet)).
- An HTTPS address that GitHub can reach, such as `rivet.example.com`. Fly.io
  gives you one; elsewhere you need a domain name.

What it costs is what your host charges: from about $4 a month
([compared](rivetga-setup.md#hosting)). GitHub Apps are free.

Only the Change Passport, on your own clone? That needs no hosting: see the
[README](../README.md#use-it-today-without-hosting).

## 1. Get the code and make a webhook secret
Keep secrets outside the clone, so that they can't be committed:

```sh
git clone https://github.com/ROMAGroup/Rivet
mkdir -m 700 rivet-config
(umask 077; echo "RIVET_GITHUB_WEBHOOK_SECRET=$(openssl rand -hex 32)" > rivet-config/rivet.env)
```

A clone is enough. In a fork, the deploy workflow does nothing: it needs a
setting and a token that forks don't get.

## 2. Register your own GitHub App
Register it under the account that owns the repositories: a private App can be
installed nowhere else. Open the link that fits, with your address in place of
`rivet.example.com` and your organization in place of `YOUR-ORG`. It fills in
most of the form.

For an organization:

```text
https://github.com/organizations/YOUR-ORG/settings/apps/new?url=https://github.com/ROMAGroup/Rivet&public=false&webhook_active=true&webhook_url=https://rivet.example.com/webhooks/github&contents=read&pull_requests=read&checks=write&statuses=read&events[]=pull_request&events[]=pull_request_review&events[]=push&events[]=check_run&events[]=status
```

For your own account:

```text
https://github.com/settings/apps/new?url=https://github.com/ROMAGroup/Rivet&public=false&webhook_active=true&webhook_url=https://rivet.example.com/webhooks/github&contents=read&pull_requests=read&checks=write&statuses=read&events[]=pull_request&events[]=pull_request_review&events[]=push&events[]=check_run&events[]=status
```

Then, on the form:
1. Pick a name. It has to be unique on GitHub.
2. Paste the webhook secret: the part after `=` in `rivet-config/rivet.env`. If
   the form asks for a content type, pick `application/json`: Rivet reads no other.
3. Compare the [permissions](rivetga-setup.md#permissions) and
   [events](rivetga-setup.md#webhook-events) with the two lists, and set what is
   missing. Rivet needs nothing else.
4. Leave **Where can this GitHub App be installed?** on **Only on this
   account**. With **Any account**, strangers could install your App and have
   your host do their work.
5. Create the App. On its page, note the **Client ID** and generate a **private
   key**. GitHub downloads a `.pem` file once.

## 3. Add the App's ID and key
Copy the `.pem` file to the machine as `rivet-config/app.pem`, then:

```sh
echo "RIVET_GITHUB_CLIENT_ID=<your Client ID>" >> rivet-config/rivet.env
echo "RIVET_GITHUB_PRIVATE_KEY_B64=$(openssl base64 -A -in rivet-config/app.pem)" >> rivet-config/rivet.env
rm rivet-config/app.pem
```

Delete the file that GitHub downloaded, too.

Whoever has `rivet.env` can act as your App. Never commit it or paste it into a
chat or an issue. Other settings go in the same file, one `NAME=value` to a line:
[the list](rivetga-setup.md#configuration). Leave `RIVET_BEHIND_FLY` out: off
Fly.io it would let clients choose their own address.

## 4. Build and start Rivet
```sh
docker build -t rivet Rivet
docker run -d --name rivet --restart unless-stopped --stop-timeout 30 \
  --env-file rivet-config/rivet.env -v rivet-data:/data \
  -p 127.0.0.1:8080:8080 rivet
curl --retry 10 --retry-delay 2 --retry-all-errors http://127.0.0.1:8080/readyz
```

The last command answers `ready` once Rivet runs. If not, `docker logs rivet`
says why.

Building worked with 1 GB of memory and one processor core, in six minutes, and
needs a few GB of free disk. On a smaller machine, build the image elsewhere and
move it with `docker save` and `docker load`.

Run only one container on a volume: the receiver and the worker in it share one
SQLite file.

## 5. Put HTTPS in front
Rivet speaks plain HTTP and listens only on the machine itself. Anything that
ends HTTPS and forwards to port 8080 will do. With
[Caddy](https://caddyserver.com/docs/install), which gets the certificate by
itself once your domain name points at the machine and ports 80 and 443 are
open, the whole `Caddyfile` is:

```text
rivet.example.com {
	reverse_proxy 127.0.0.1:8080
}
```

`https://rivet.example.com/readyz` now answers `ready` from anywhere.

Rivet [counts everyone behind your proxy as one client](design.md#intake-under-attack).
So a flood of junk requests can turn GitHub's away too, most easily after a start
or a day without a delivery with a good signature. **Advanced** (step 7) then
shows those as failed (`429`, `502`, `503` or timed out): redeliver them once the
flood is over.

## 6. Install the App
On your App's page, **Install App**, pick **Only select repositories** and the
ones Rivet should analyse. Pull requests that were open before that are picked
up with, for each repository:

```sh
docker exec rivet rivet-cmd reconcile --db /data/rivet.db --data /data/repos --repo github:OWNER/NAME
```

## 7. Check that it works
1. In your App's settings, **Advanced** lists GitHub's deliveries. Each should
   have a green tick, which is a `202` answer. The first may be red: GitHub sent
   it before Rivet ran. A `401` means that the webhook secrets differ, a `415`
   that the webhook's content type is not `application/json`.
2. Open a pull request. A check named **Rivet: Change Passport** appears on it.
3. If not, look at `docker logs rivet` and at the queue:
   `docker exec rivet rivet-cmd status --db /data/rivet.db`. What the answers
   mean: [Running it](fly.md#running-it). Its `fly` commands are for Fly.io: here,
   use `docker restart rivet` and `docker exec rivet rivet-cmd …`, and for
   `disk full`, free space on the machine.

GitHub does not send a delivery again that failed while Rivet was down.
Redeliver it under **Advanced**. For open pull requests, `reconcile` (step 6)
does too, once Rivet has received the App's installation.

## Updating
Rivet has no releases: `main` is what ROMA runs. A new build may change the
database, and an older one then refuses it, so keep a copy to go back to:

```sh
git -C Rivet pull &&
docker build -t rivet Rivet &&
docker stop rivet &&
docker run --rm -v rivet-data:/data:ro -v "$PWD/rivet-config:/backup" rivet \
  tar czf "/backup/rivet-$(date +%Y%m%d-%H%M%S).tgz" --exclude=./repos -C /data . &&
docker rm rivet
```

Then start it with the `docker run` command of step 4. To go back, check out and
build the older commit, `docker stop` and `docker rm` Rivet, and put the copy
back before you start it. What came in since the copy is lost:

```sh
docker volume rm rivet-data
docker run --rm -v rivet-data:/data -v "$PWD/rivet-config:/backup" rivet \
  tar xzf /backup/<the copy>.tgz -C /data
```

Before you update again, run `git -C Rivet switch main`.

## What it stores, and where it goes
All of it stays in the volume at `/data`:
- `rivet.db`: every webhook delivery in full, kept for good (titles and
  descriptions of pull requests, commit messages, names and email addresses), and what
  Rivet worked out: passports, CI results and review times.
- `repos/`: Git copies of the repositories you installed it on, so your source
  code. They keep to a [share of the disk](design.md#disk-space). The database
  has no limit yet, so look at the free space now and then.

Rivet talks only to GitHub, with your App's key: it reads those repositories and
publishes check runs. It sends nothing to ROMA or anyone else, and never runs
code from a pull request.

To remove it, delete the App in its settings, then:

```sh
docker rm -f rivet
docker volume rm rivet-data
rm -r rivet-config
```

On Fly.io, `fly apps destroy <app name>` takes the place of the first two, and
ends the bill.

## On Fly.io instead
Fly.io gives you the address and HTTPS, so the commands below take the place of
steps 4 and 5. They follow Fly.io's documentation; nobody has tried them on a new
account yet.

Install [flyctl](https://fly.io/docs/flyctl/install/), sign in to your own
account with `fly auth login`, and create the app before step 2, since the App's
webhook URL is then `https://<app name>.fly.dev/webhooks/github`. App names are
shared by all of Fly.io, so pick your own:

```sh
export FLY_APP=<app name>
fly apps create "$FLY_APP"
```

Set `FLY_APP` in every terminal that you use for this. Without it, flyctl takes
the name in `fly.toml`, which is ROMA's. After step 3:

```sh
fly secrets import --app "$FLY_APP" < rivet-config/rivet.env
cd Rivet
fly deploy --ha=false --app "$FLY_APP"
```

Always pass `--ha=false`: a second Machine would get a store of its own. Your
Machine runs in Virginia (`iad`) unless you change `primary_region` in `fly.toml`
before the first deploy. In steps 6 and 7,
`fly ssh console --app "$FLY_APP" -C "rivet-cmd …"` takes the place of
`docker exec rivet rivet-cmd …`. To update, `git pull` and the same `fly deploy`;
if the pull stops at your `fly.toml`, run `git stash` before it and
`git stash pop` after, and settle any conflict before you deploy. Fly.io keeps
daily snapshots of the volume.

[fly.md](fly.md) is how ROMA runs its own. What the Machine needs, what it costs
and what to do when something is wrong hold for yours too; its automated deploys
are ROMA's.
