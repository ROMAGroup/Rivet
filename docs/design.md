# Rivet design

How Rivet is built, why, and what is built so far. For setup see
[rivetga-setup.md](rivetga-setup.md).

## Status

| Module | State |
|--------|-------|
| GitHub integration and durable event intake | Milestone 1 |
| Repository indexing and the Change Graph | Milestone 1 |
| Change Passport, published as a Check run | Milestone 1 |
| CI result ingestion (check runs, commit statuses) | Milestone 2 |
| Push recording and base-branch indexing | Milestone 2 |
| Adaptive Validation | Milestone 3: CI checks ranked by history |
| Failure Forensics | Milestone 4 |
| Collision Radar | Milestone 5: symbol-level collisions between open changes |
| Flow Autopsy | Milestone 6: `rivet flow` |
| Agent-Aware Integration (MCP) | Milestone 7: `rivet mcp` |

## Principles
- **Evidence or "unknown".** Every finding has a confidence (low, medium,
  high, certain) and evidence. What Rivet can't see goes in the passport's
  `unknowns` list, never into a guess.
- **Store, then acknowledge.** A webhook is answered `202` only after it is
  committed to SQLite. A storage error answers `503` so GitHub records a
  failed delivery that can be redelivered.
- **Full-state events.** A pull request event carries its whole state, so
  duplicates and out-of-order arrivals are resolved by comparing the
  provider's `updated_at`, not by arrival order.
- **Never run analysed code.** Analysis reads Git objects and tokenizes
  text. It never builds, tests or runs a repository's scripts.
- **Content-addressed cache.** Per-file results are keyed by Git blob id and
  analyzer version, so a result is never stale and unchanged files cost
  nothing on the next commit.
- **Bounded by design.** What a commit holds is up to its author, so
  everything kept of it is counted ("Limits" below), and what doesn't fit is
  an unknown, never "no impact".
- **One provider edge.** Only `rivet-github` knows GitHub shapes. Everything
  else uses `rivet-core` types, so another code host is a new adapter.

## Components

```
GitHub ──webhook──> rivet serve ──insert──> SQLite events (queue)
                                                │ claim (lease)
                                                v
                                         rivet worker
                     ┌──────────────┬──────────┼────────────┬─────────────┐
                     v              v          v            v             v
               normalize      git mirror   rivet-index  rivet-passport  Checks API
             (rivet-github)  (fetch PR    (Change Graph) (passport)    (RivetGA token)
                              commits)
```

| Crate | Responsibility |
|-------|----------------|
| `rivet-core` | Models: `RepoKey`, `DomainEvent`, `Confidence`, `Evidence`, `ChangePassport`, the `BlobCache` trait |
| `rivet-github` | Webhook header and HMAC checks, payload to `DomainEvent`, App JWT, installation tokens, check runs, open-PR listing |
| `rivet-store` | SQLite (WAL): event log and work queue, repositories, change requests, analysis cache, passports |
| `rivet-index` | Git reading via the `git` CLI, language detection, manifests, per-file extraction, diff, Change Graph |
| `rivet-passport` | Computes and renders the Change Passport |
| `rivet-cli` | The `rivet` binary: `serve`, `worker`, `reconcile`, `status`, `requeue-dead`, `verify-db`, `make-room`, `index`, `passport`, `flow`, `mcp` |

### Event flow
1. `rivet serve` checks size (25 MB, GitHub's limit), headers and the
   `X-Hub-Signature-256` HMAC. Bad signature: `401`, nothing stored
   ("Intake under attack" below).
2. The delivery is inserted under `UNIQUE(provider, delivery_id)`. A repeat
   delivery answers `200` and is not queued again.
3. `rivet worker` claims the oldest ready event with a lease of 10 minutes,
   passing over those of a repository that has to wait.
   Only the holder of a lease can finish the event. After six claims it is
   parked as dead, however each one ended, except those that were put back
   ("What does not use an attempt" below).
4. The names in the payload are checked against GitHub's ids ("Whose a name
   is" below), then it is normalized. Malformed or unsupported events complete with
   a recorded outcome; they are not retried forever.
5. A change-request state is applied only if its `(updated_at, delivery seq)`
   is not older than the stored one. Older states are ignored as stale.
6. For an open change request whose head has no passport yet, the worker
   fetches only the missing commits into a bare mirror, indexes base and
   head, computes the passport, publishes the check run, then saves it.
   Publishing before saving means a failed publish is retried.
7. Failures back off exponentially (5 s doubling to 15 min, 6 attempts),
   then the event is marked `dead`. `rivet requeue-dead` retries them.
   Failures that say nothing about the event are different: see below.
8. A `check_run` or `status` delivery stores that check's latest state
   for its commit (ordered like change requests, so a late "running"
   report never undoes a finished one). Rivet's own check run is ignored.
   Once no check on an open change request's analysed head is still
   running, its passport is refreshed with the results and published
   again: one update per round of CI, or more when a job starts only after
   the others finished. While checks run, or before any
   report arrives, the passport lists that as an unknown. Review gates
   (the `review-gate` status and the job that sets it) are not CI: they
   wait for the review, so the passport and `get_validation_plan` leave
   them out and the reviewer gets the CI results.
9. A `push` is recorded in `pushes`. When the branch is the base of an
   open change request, its new commit is fetched and indexed at once, so
   the next passport against that branch reads every file from the cache.
   A push to a change request's own branch needs nothing more: GitHub also
   sends `pull_request` `synchronize`, which re-analyses it.
10. GitHub does not send a delivery again that found nobody. So a minute after
   the worker starts, it lists the open pull requests of up to 200
   repositories: first one of each installation, with its latest changes, then
   another one of each. Installations that were looked at longest ago go first.
   When there are more, a quarter of the places goes to others at each start. It works on each that is new, changed
   or without a passport (`rivet.catch_up` events, which wait and retry like
   any other). A delivery always goes before them, so it waits for one of them
   at most, and only when it comes while that is being worked on. A list takes
   10 seconds at most: the pull requests that changed last come first, and
   what doesn't fit is left out. Lists take no more than half of the worker's
   time, and rest together, for longer each time, while GitHub fails at them;
   after an hour a list that still fails is given up. Between two pull
   requests found this way are 8 seconds, since GitHub takes 500 new results
   an hour. One that Rivet never heard of and that did not change in the hour
   before goes last (`rivet.catch_up_later`): a repository's first run can
   bring a thousand of them, and a push missed elsewhere does not wait for
   those. Before one is worked on, GitHub is asked for it again: it may have
   been closed while it waited. When GitHub doesn't know it, nothing is
   stored. All of this takes turns by time: next comes the installation it
   took the least time for since the start, and of that one the repository it
   took the least time for, the rests included. So whoever has much to find
   holds up nobody else. All paused installations (below) count as one here. A
   pull request that is stored as open and is not on the list may be closed,
   or the list was cut short: GitHub is asked about each, at one start up to
   300 of a repository, 1,000 of an installation and 5,000 in all
   (`rivet.catch_up_ask`), and what it says is stored. Each start begins with another repository, and
   elsewhere in a longer row. Without an answer it stays as it was until the
   next start. `rivet reconcile` lists all of them, and does the same at once,
   for one repository. Neither finds a missed CI result: the next event about
   it does.

### What does not use an attempt
- **GitHub is away.** A network error, a 5xx, or a 403 or 429 that is a rate
  limit puts the event back. Who waits, and how long, depends on what is wrong:

  | What | Who waits | How long |
  |------|-----------|----------|
  | GitHub fails, and also when asked about the App itself | everyone, and no event is tried | 5 s doubling to 5 min, then it is asked again |
  | A limit | everyone | as long as GitHub asks, at most 65 min |
  | The hourly limit of one installation | its repositories | the same |
  | GitHub fails for this repository | its events | 5 s doubling to 15 min |

  A repository's events wait together and one of them is tried when the time is
  over, so however many there are, the others go on as if it was not there.
  After an event has waited a day for its own repository, failures count again.
- **No disk space**: see "Disk space".
- **Rivet stops.** On SIGTERM the worker takes no new event and has 20 seconds
  (`RIVET_STOP_SECONDS`) for the one it is on; Git gets 5 of them. Then the
  event is put back. `rivet serve` refuses new connections and gives open
  requests 12 seconds.

A worker that crashed does use one, since the event may be the reason. One
worker runs per database (`<db>.worker.lock`): at its start it takes back what
the last one held, with the usual delay, instead of waiting for the lease.
`rivet reconcile` may run beside it. The two take turns with the mirrors:
whoever waits for them (`mirrors.lock`) holds the place of the next in line
(`mirrors.next`), so neither can go twice in a row.

### Suspended, and back
GitHub says once that an installation is suspended or uninstalled, or that a
repository was taken from it. Then Rivet leaves those repositories alone
(`repositories.active`). It also says only once that a suspension is over, or
that a repository was selected again, and that can be lost. So Rivet asks:
- when any event about such a repository comes from that installation, before it
  is worked on. The event is only the reason to ask, since it may be from
  before the suspension: GitHub's answer is what counts;
- at every start, a minute later, with the search for missed pull requests,
  which it takes turns with. For up to 100 repositories: first one of each
  installation, those paused last first, then another one of each.

The question is a new access token for that repository, which Rivet needs
anyway if the answer is yes; a token from before the suspension is not used for
it. A `403` or `404` is for the whole installation, a `422` for this repository,
and all stays as it was. That answer holds for everything that had arrived
before it was asked for, so thousands of waiting events, or repositories, are
one question; the next event that arrives is a reason to ask again. An outage or
a limit is waited out as usual, and any other error changes nothing. The
question has 10 seconds, like the list that may follow it, so a delivery can
wait for both.

A yes takes the place in the event order of the event that led to it: a
suspension that arrives later still counts. What is uninstalled stays gone: the
App installed anew is another installation, with a number of its own. Until its
next event or the next start, a repository that is back is not looked at, and
`rivet reconcile` refuses it.

### Time for one change
What a pull request costs is up to its author, so:
- All Git processes and the analysis for one event have 5 minutes together,
  and one Git process never has more. Git is stopped with all the processes it
  started. A server that sends under 1000 bytes a second for a minute is given
  up on sooner, and that is GitHub's trouble, not the change's.
- A head that takes too long a second time is answered for good: the check run
  and the passport say `took-too-long`, and a new push is tried again. A base
  branch is not indexed ahead when it takes too long once: that only saves time.
- After an event that took over 30 seconds, its repository rests for as long as
  it took, and so do all that were slow within the last hour. So together they
  get at most half of the worker's time while others wait. Each new slow one has
  one turn first, so an owner with many of them can still take more.

### Health and readiness
`/healthz` says that the database can be read. Fly stops sending requests when
it fails, so nothing else counts there: a delivery that can be stored is worth
taking even while the worker hangs. `/readyz` says whether Rivet does its work
(`ready`): a write that reaches the disk, 64 MiB free, a sign of life from the
worker within 10 minutes (`<db>.worker.beat`, touched between events and while
it waits), and no event that has been due for 2 hours. Anyone can ask, so the
answer is one of five fixed texts, given again for 5 seconds without looking.
The numbers are only in `rivet status`.

### Intake under attack
Whether a request comes from GitHub is known only once its whole body is
read, and GitHub does not send a refused delivery again. So a signed delivery
is never refused for the rate requests come at; unsigned ones get a small
share, and make way (`intake`):
- Before any of a body is read, its head must have GitHub's headers, a
  signature of the right form and a length.
- A head has 5 seconds, a body 5 seconds plus one for each 64 KiB received, a
  request 30 in all.
- One client may have 64 connections open, and 8 bodies read at once. A
  client is an IPv4 address or an IPv6 /64.
- One customer can have an IPv6 /48, which is 65,536 clients. So until a
  signature is good, all of it together has no more connections and memory than
  one client, and is one when somebody must make way. Then it can't fill the
  seats, just as one address can't.
- Behind a proxy nobody knows whose a connection is until its head is read. So
  connections wait for that in a hall of 256. When it is full, one that has its
  answer makes way for the next, else the oldest, first among those not known to
  be GitHub's. GitHub sends its head at once, and is through before 256 others
  have come. On Fly's smallest processor, which
  runs 5 ms in every 80 once it has used up its reserve, connections can come
  faster than they are read. So while the oldest was not read yet, no new one is
  accepted; they wait with the system. Requests without a body stay in the hall,
  so `/healthz` is answered however many deliveries there are.
- Only a delivery whose head is read gets one of 256 seats. Connections that
  say nothing can take none, and one client gets 64 at most, so no flood from
  one address fills them, whatever it mixes. Tests keep that true for random
  mixes and for a real server.
- The bodies of one client hold 32 MiB at most: its largest one goes on, and
  others wait for it once they have 7 MiB. So one address can't take the memory
  that GitHub's largest payloads (25 MiB) need. A body that needs memory closes
  one after another until it has it, since others may be quicker to take what
  the first gives back.
- When the seats are full, or bodies fill their 64 MiB, the oldest delivery of
  whoever has most is closed, one younger than a quarter of a second only when
  there is no older one. When all are that new and come from a crowd with one
  or two each, simply the oldest goes: until its first signature is checked, a
  burst from GitHub is that of a client with most. One that is being answered
  is never closed, and one that has its answer goes before all others.
- What this does not stop: a flood from so many addresses that it fills the 256
  seats again within the time one delivery takes, before GitHub's address is
  known. That takes some 130 addresses with one or two connections each. Below
  that, whoever has most makes way, and GitHub's single deliveries stay. The
  rule for crowds has its price there: from 130 to 150 addresses, a single
  delivery is lost that the rule before it (whoever has most, always) kept.
- Nor three addresses or more that fill the 64 MiB for bodies: each has a share
  of its own, so then GitHub's largest payloads (25 MiB) can find no room, and
  more often than without the shares.
- Nor so many connections at once, on a processor with hardly any time left,
  that the system's own queue of new ones is full: then nobody gets in.
- After 20 bad signatures (one is forgotten every 3 seconds) a client's bodies
  are read one at a time, and the bad ones answered `429`. It is not shut
  out: anyone can have GitHub send webhooks here with a wrong secret, from the
  addresses the real ones use.
- A client that sent a good signature has none of these limits for a day, and
  makes way last: its place in the hall, its seats and its memory go only when
  no other client has any to give.
- Ten rejections, and ten connections closed to make room, are logged one by
  one each minute, the rest as a count.

Behind Fly every connection comes from its proxy, so with
`RIVET_BEHIND_FLY=true` the client is the one in `Fly-Client-IP`. Anywhere
else clients could write that header themselves, so it is not read. Behind
another proxy all clients count as one: a good signature then lifts the limits
for everyone, and only slow connections make way.

### Whose a name is
Everything is stored by a repository's name, and a name can change hands: an
account is renamed or deleted, someone else takes its name and makes a
repository of the same name. So GitHub's id of each repository is kept with the
name it is stored under (`repository_ids`). When an event names a repository
that is kept under another name, or by a name that another one has:

- every row of the one that had the name is set aside under `<name>#<its id>`,
  which no repository can be called. Nothing is deleted;
- what is known of the repository moves to its name of now. So one that its
  owner renames or moves keeps its history, and one that gets its old name back
  finds what was set aside. A new one starts with nothing. Only the id counts:
  without it nothing moves;
- the mirrors under both names are removed, and fetched again when needed.

An event that says the App has left a repository changes nothing for another
that has its name since. A late event with an old name moves things back until
the next one comes.

Rows from before the ids were kept belong to the installation that sent them.
One that differs starts afresh, even if it is the same owner's who installed the
App anew just then: better than to show a stranger what isn't theirs. If a name
changed hands before the ids were kept, and an event of the new owner's
installation has come since, the old rows can't be told apart.

The search for missed pull requests, and `rivet reconcile`, ask by name. So they
compare the id in each answer with the one that is kept, and store nothing of
another repository. Where no id is kept yet there is nothing to compare.

### Change Graph
- Files come from `git ls-tree` of one commit; content from one batched
  `git cat-file --batch`. Files over 1 MiB are listed as skipped, not
  dropped.
- Extraction is lexical (tokenizer plus structural matching) for Rust,
  Python, JavaScript and TypeScript: symbols with line ranges, imports,
  `mod` declarations, path references, inline tests.
  In JavaScript and `.tsx`, JSX is read as tags, text and `{code}`, so a
  quote in the text hides nothing. An element whose tags don't add up is read
  as if there were no JSX.
- Imports resolve to files: Rust module rules (`crate`, `self`, `super`,
  `mod.rs`, inline modules, workspace crates), Python packages, relative
  imports and scripts beside each other, JS relative paths, ESM `.js` to
  `.ts`, index files and workspace packages. Third-party imports are
  recorded as external; anything else is reported as unresolved.
- Modules come from manifests (`Cargo.toml`, `pyproject.toml`,
  `package.json`); the deepest manifest wins.
- Dependents are found by breadth-first search over reverse edges, with the
  distance and the edge chain kept as evidence.

### Change Passport
Computed from the base graph, the head graph and the diff (from the merge
base, so unrelated base-branch changes are excluded). Schema
`rivet.change-passport/1`:

| Field | Meaning |
|-------|---------|
| `changed_files` | Path, kind (added, modified, deleted, renamed), module, lines |
| `changed_symbols` | Symbols added, removed or overlapping a changed hunk |
| `downstream_consumers` | Files that depend on the change, with distance, confidence and the import chain |
| `affected_modules` | Modules containing changed or downstream files |
| `required_validation` | Tests that reach the change, and a full suite when build files change |
| `related_changes` | Other open change requests sharing files or modules |
| `completed_validation` | Finished CI checks on the head commit, failures first, with their conclusion |
| `ci_risk` | CI checks that failed on earlier changes to the same modules, highest failure rate first |
| `ci_failures` | Each failed CI check with its likely cause: flaky, already failing on the base, or likely this change |
| `collisions` | Open change requests that may clash in meaning: one changes a symbol in a file the other's changed files import |
| `constraints` | Always empty; the matching unknown says why |
| `unknowns` | What Rivet could not determine, and why |

Confidence by distance: the changed file is certain, a direct dependent
high, distance 2 medium, further low. Depth is capped (default 3) and lists
at 200 items; hitting either adds an unknown.

### Limits
Per commit, so the worker fits the Machine beside webhook intake
([performance.md](performance.md#memory)):

| What | Limit | Where |
|------|-------|-------|
| Source read | 32 MiB, 1 MiB per file, 1 MiB in memory at a time | `IndexOptions` |
| Symbols and imports kept | 24 MiB; per file 8 MiB, or 32 bytes per byte of source | `IndexOptions`, `extract` |
| Names and tokens in a file | 1,000 bytes each; 400,000 | `extract` |
| Files in the tree | 40,000 and 4 MiB of paths, plus the changed ones | `git` |
| Changed files, separate edits | 20,000 and 4 MiB of paths; 200,000 | `diff` |
| Git's own memory (Linux), output read | 256 MiB; 64 MiB | `git` |

Changed files are read first, on both sides, then manifests, then the rest by
path. The choice depends on sizes, not on what is cached, so it is the same
every time. A file that doesn't fit stays in the graph as not analysed; a
changed one is listed as `file-not-analysed` and none of its symbols are
called new or gone. `graph-incomplete` says that others weren't read.

### Disk space
The queue and the mirrors share one volume, and a pull request can hold any
amount of data, so the mirrors get a share of it (`rivet-index`'s `disk`).
Defaults are for the 3 GB volume of [fly.md](fly.md), in MiB:

| What | Default | Set with |
|------|---------|----------|
| One fetch (Linux) | 384 | `RIVET_MAX_FETCH_MB` |
| One mirror, before it starts over | 768, or 500 fetches | `RIVET_MAX_MIRROR_MB` |
| All mirrors, before a fetch | 1536 | `RIVET_MAX_MIRRORS_MB` |
| Kept free for the database | 512 | `RIVET_DISK_RESERVE_MB` |

- A mirror can be fetched again, so it is what goes: first the repository's
  own when it grew too large, then the ones used longest ago. The one in use
  stays, unless nothing else gives a fetch 64 MiB.
- A fetch over its limit is final: the check run and the passport say
  `not-fetched`, and a new push is tried again.
- What a failed fetch leaves behind (`tmp_*`, locks) is deleted.
- Without room, for a fetch or in the database, the worker keeps running and
  the event waits (30 s to 15 min, longer the older it is) without using an
  attempt. Mirrors are removed while less than the reserve is free, and once
  by `rivet make-room` before the services start: SQLite can't open its files
  on a full volume.
- The database itself has no limit yet. If it fills the volume, deliveries
  are answered `503` until the volume grows.

### Adaptive Validation
`required_validation` comes from the graph: tests that reach the change.
`ci_risk` adds history. For the latest analysed head of up to 300 recent
change requests, Rivet looks at those that changed a module this change
changes, and counts how often each CI check finished and failed there. A
check that never failed is not listed. Ranked by failure rate, then
failures. Confidence is low below 5 comparable runs and medium from 5:
history is a lead, never proof. CI reports name checks (jobs), not
tests, so ranking single tests needs test reports, which Rivet doesn't
read.

### Failure Forensics
`ci_checks` keeps the latest state of each check in each check suite. A
newer suite with every job of an older one is the same workflow run again,
and replaces it unless the older one reported last; workflows that only share a job name both stand. Every
finished report is also logged in `ci_runs`, so a re-run that replaces a
result is not forgotten. For each failed check
on a change request's head, the first that applies:
1. It also passed on this commit in the same check suite, a re-run: flaky
   (high confidence).
2. It fails on the base commit too: not this change (high).
3. It both passed and failed, in one check suite, on 2 or more other
   commits: possibly flaky
   (medium).
4. It passed on the base commit: likely this change (medium).
5. Otherwise the cause is unknown (low).
Check runs are grouped by check suite: GitHub names a check run after its
job, so two workflows can report one name, and a pass in one with a failure
in the other is two checks, not a re-run. A commit status has no suite and
groups by its context. Only runs that really ran count: success as a pass, failure or timed out
as a failure. A skipped, neutral, cancelled or stale run is evidence of
neither, so it never makes a check look flaky or blamed on the base.
While one of a check's name still runs on the base commit, the base says
nothing about it. `ci-budget` sums up the other jobs of its run, so 2 and 4
count for it only when the base commit ran the same ones: a pass there says
nothing of a job that did not run there, nor a failure of one that did not run
here.
The base is the merge base the passport compares against; its result is
known when CI also runs on the base branch. A base result that arrives
after the passport was published is used at the next refresh.

### Collision Radar
`related_changes` lists open changes that share a file or module.
`collisions` finds clashes that share no file. Using this change's head
graph and each other open change's latest passport:
- the other change removes or changes a symbol in a file that a file
  changed here imports, or
- this change removes or changes a symbol in a file that a file changed
  there imports.
A removed symbol is high confidence, a changed one medium. Imports are
file-level, so a file that imports the module but not that symbol still
counts. Imports the other change adds are not seen, because only this
change's head graph is read; for a file this change deletes, who imported
it is read from the base graph. Limits: a stored passport keeps at most
200 changed symbols, so a larger open change's later symbols are not
compared; a renamed file reports no changed symbols, so a move that breaks
another change's import is not seen. The list is cut to `max_items`, and
the rest are counted under `list-truncated`.

### Flow Autopsy
`pull_request` actions (opened, ready for review, synchronize, closed)
and submitted `pull_request_review`s are recorded as timed steps in
`flow_marks`, by the provider's clock. `rivet flow --repo` reports, for
each merged change request Rivet saw opened (schema
`rivet.flow-autopsy/1`):
- review wait: ready for review (or opened) to the first review;
- CI time: the last push before merging to the last CI result on that
  head;
- wait to merge: the later of the last review and the last CI result, to
  the merge;
- the slowest of the three, and medians across the repository.
Only reviews between ready for review and the merge count: a review on
a draft starts nothing and one after the merge held nothing up. CI and
reviews after the merge are left out. Review gates are not CI: the
`review-gate` status and the workflow job that sets it pass when the
review does, so they never end CI time. Any submitted
review counts, including a bot's or the author's own comment review.
Medians take the upper middle value when the count is even; the Markdown
table shows the newest 20 change requests. A stage Rivet didn't see is left
untimed and counted as unknown.

### Agent-Aware Integration
`rivet mcp --db FILE` is an MCP server on stdio (JSON-RPC 2.0, one
message per line, protocol `2025-06-18`), over the database the worker
fills:
- `get_change_context`: the latest passport of a pull request, with the
  work results agents reported on it (`work_results`, oldest first).
- `get_validation_plan`: tests to run, CI checks to watch, how CI ended on
  the head and why checks failed.
- `explain_finding`: what a passport field or unknown code means and what
  to do about it.
- `report_work_result`: an agent records what it did (success, failure or
  partial, with a summary) in `work_results`, for a pull request Rivet has
  seen. Nothing goes to GitHub.
Bad input comes back as a tool error, never a crash: a line that is not
JSON or not UTF-8 gets -32700, a batch -32600, an unknown tool -32602.
`repo` is matched without regard to case, as GitHub matches it. `--db`
must name an existing database. The server only reads, apart from that
one append.

## Data model
SQLite tables (see `crates/rivet-store/src/migrations`): `events` (log and
queue), `repositories`, `change_requests`, `analysis_cache`, `passports`,
`ci_checks`, `ci_runs`, `pushes`, `flow_marks`, `work_results`.
One database and one worker per deployment; a second worker refuses to start.

## Security
- The App private key and webhook secret are read from files or env vars,
  never logged; their `Debug` output is redacted.
- Installation tokens are requested for one repository with
  `contents:read`, `pull_requests:read`, `checks:write`, `metadata:read`,
  and cached until five minutes before they expire.
- Git fetch passes the token in an HTTP header through `GIT_CONFIG_*`
  variables, never on the command line or on disk.
- Only `https://` remotes (and local paths, for tests) are fetched. Fetches
  don't follow redirects, so the token stays with the Git host.
- A repository's own `.gitattributes` is not read, so it can't hide changes.
- Payloads are untrusted: size-limited, validated, and parsed into typed
  structs; Markdown output escapes HTML.

## Implementation plan
| Milestone | Scope | State |
|-----------|-------|-------|
| 1 | GitHub App, intake, index, Change Graph, Change Passport | Built |
| 2 | CI status and check ingestion; push and base-branch re-indexing | Built |
| 3 | Adaptive Validation: test selection from graph plus history | Built (history is per CI check; per-test history needs test reports) |
| 4 | Failure Forensics: correlate failures with changes and flakiness | Built |
| 5 | Collision Radar: semantic conflicts between open changes | Built (file-level imports, symbol-level changes) |
| 6 | Flow Autopsy: review and CI wait analysis | Built |
| 7 | MCP tools: `get_change_context`, `get_validation_plan`, `explain_finding`, `report_work_result` | Built |

Known gaps, left on purpose (checked 2026-12-21):
- `package.json` entry points aren't read. An import of a workspace package
  resolves only to `src/index`, `index`, `src/main`, `main` or `lib/index`,
  so source under another name stays unresolved. No ROMA repo has workspace
  packages in JavaScript or TypeScript.
- Macro-generated modules and items aren't seen. Procedural macros run code,
  which Rivet never does; expanding `macro_rules!` is not worth it yet.
- A local `rivet passport` doesn't read CI, so it lists CI as unknown and
  needs no GitHub token. The worker reads it for the check run.

## Test strategy
- Unit tests next to the code for parsing, ordering, extraction and
  resolution rules.
- Integration tests build real Git repositories in temp directories and
  index them; nothing is mocked below Git.
- The worker test runs delivery to published passport end to end with a
  local Git remote and a recording forge, including retries after a failed
  publish and duplicate deliveries.
- The App test runs against a local HTTP server and verifies the JWT with
  a key generated at test time.
- Sabotage runs: breaking a rule on purpose must fail a test (done for
  ESM resolution, depth limits, hunk overlap and deleted-file dependents).
- Performance is measured on public open-source repositories; see
  [performance.md](performance.md).
