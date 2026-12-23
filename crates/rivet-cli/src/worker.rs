//! The event worker: claims stored deliveries, applies them in order, and
//! computes and publishes Change Passports for open change requests.
//!
//! Every step is idempotent. A delivery processed twice applies the same
//! state (stale updates are refused by the store), finds the passport for
//! that head already saved, and skips. Expensive work happens here, never
//! on the webhook request path.

use anyhow::{Context, Result};
use rivet_core::event::{BranchPush, ChangeRequestState, ChangeRequestStatus, CiResult, DomainEvent};
use rivet_core::passport::{ChangePassport, ChangedSymbol, PassportStats};
use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, CheckRun};
use rivet_index::disk::{DiskLimits, Mirrors};
use rivet_index::git::{GitError, GitRepo};
use rivet_index::mirror::FetchAuth;
use rivet_index::{Comparison, IndexOptions, compare, index_commit};
use rivet_passport::{
    CiSample, FailureFacts, OpenChange, PassportInput, PassportOptions, apply_ci, apply_ci_history, ci_not_passed,
    compute, counts_are_minimum, explain_failures, is_not_fetched, not_fetched, render_markdown,
};
use rivet_store::Store;
use rivet_store::{ApplyOutcome, ClaimedEvent, FailOutcome, RetryPolicy, StoreError};
use std::path::PathBuf;
use std::time::Duration;

/// Name of the check run Rivet publishes.
pub const CHECK_NAME: &str = "Rivet: Change Passport";

/// Where code comes from and where results go. GitHub in production; a
/// local directory and a recorder in tests.
pub trait Forge {
    /// Clone URL for a repository.
    fn clone_url(&self, repo: &RepoKey) -> String;
    /// Credentials for fetching, if the remote needs them.
    fn fetch_auth(&self, installation: Option<u64>, repo: &RepoKey) -> Result<Option<FetchAuth>>;
    /// Publishes a check run; returns its id when one was created.
    fn publish(&self, installation: Option<u64>, repo: &RepoKey, run: &CheckRun) -> Result<Option<u64>>;
}

/// GitHub through the RivetGA App.
#[derive(Debug)]
pub struct GithubForge {
    /// App client.
    pub client: AppClient,
    /// Git host root, `https://github.com`.
    pub git_base: String,
    /// When false, passports are computed and stored but not published.
    pub publish: bool,
}

impl Forge for GithubForge {
    fn clone_url(&self, repo: &RepoKey) -> String {
        format!("{}/{}/{}.git", self.git_base, repo.owner, repo.name)
    }

    fn fetch_auth(&self, installation: Option<u64>, repo: &RepoKey) -> Result<Option<FetchAuth>> {
        use base64::Engine;
        let id = installation.context("no installation is known for this repository")?;
        let token = self.client.installation_token(id, repo)?;
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{}", token.expose()));
        Ok(Some(FetchAuth {
            url_prefix: format!("{}/", self.git_base),
            header: format!("AUTHORIZATION: basic {basic}"),
        }))
    }

    fn publish(&self, installation: Option<u64>, repo: &RepoKey, run: &CheckRun) -> Result<Option<u64>> {
        if !self.publish {
            return Ok(None);
        }
        let id = installation.context("no installation is known for this repository")?;
        let token = self.client.installation_token(id, repo)?;
        Ok(Some(self.client.create_check_run(&token, repo, run)?))
    }
}

/// Worker settings.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Directory for repository mirrors.
    pub data_dir: PathBuf,
    /// How long a claimed event is reserved before another worker may take it.
    pub lease: Duration,
    /// Retry schedule.
    pub retry: RetryPolicy,
    /// Indexing limits.
    pub index: IndexOptions,
    /// Passport limits.
    pub passport: PassportOptions,
    /// How the volume is shared out.
    pub disk: DiskLimits,
    /// How long to leave the database alone after a write found the volume
    /// full.
    pub full_pause: Duration,
}

impl WorkerConfig {
    /// Defaults with mirrors under `data_dir`.
    pub fn new(data_dir: PathBuf) -> Self {
        WorkerConfig {
            data_dir,
            lease: Duration::from_secs(600),
            retry: RetryPolicy::default(),
            index: IndexOptions::default(),
            passport: PassportOptions::default(),
            disk: DiskLimits::default(),
            full_pause: Duration::from_secs(5),
        }
    }

    /// The mirrors under `data_dir`.
    pub fn mirrors(&self) -> Mirrors {
        Mirrors::new(&self.data_dir.join("mirrors"), self.disk)
    }
}

/// Bounds on how long an event waits for disk space before it is tried
/// again; in between, a quarter of the event's age.
const LEAST_WAIT: Duration = Duration::from_secs(30);
const MOST_WAIT: Duration = Duration::from_secs(15 * 60);

/// What one turn of the worker came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// No event is ready.
    Idle,
    /// One event was dealt with.
    Worked,
    /// Nothing can be done for now: try again after this long.
    Wait(Duration),
}

/// Claims and processes one event. Returns false when no event is ready, or
/// none can be processed for now.
pub fn step(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig) -> Result<bool> {
    Ok(turn(store, forge, cfg)? == Turn::Worked)
}

/// Processes events as they come. Looks for new ones every `poll`. Returns
/// only on an error that waiting does not cure.
pub fn work(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig, poll: Duration) -> Result<()> {
    loop {
        match turn(store, forge, cfg)? {
            Turn::Worked => {}
            Turn::Idle => std::thread::sleep(poll),
            Turn::Wait(time) => std::thread::sleep(time),
        }
    }
}

fn turn(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig) -> Result<Turn> {
    // Not only when a write here fails: `rivet serve` stores deliveries in
    // the same space, and has no way to make any.
    cfg.mirrors().free_reserve();
    let now = rivet_store::now_ms();
    let lease = i64::try_from(cfg.lease.as_millis()).unwrap_or(i64::MAX);
    let ev = match store.claim_next(now, lease, cfg.retry) {
        Err(e) if e.is_full() => {
            make_database_room(cfg, &e);
            return Ok(Turn::Wait(cfg.full_pause));
        }
        claimed => claimed?,
    };
    let Some(ev) = ev else { return Ok(Turn::Idle) };
    let seq = ev.seq;
    match process(store, forge, cfg, &ev) {
        Ok(outcome) => {
            tracing::info!(seq, kind = %ev.kind, %outcome, "processed");
            until_stored(cfg, || store.complete(seq, &outcome))?;
        }
        Err(e) if is_out_of_space(&e) => {
            let msg = format!("{e:#}");
            // The database may be what has no room: get it some first.
            cfg.mirrors().free_reserve();
            let at = rivet_store::now_ms() + space_wait_ms(rivet_store::now_ms() - ev.received_at_ms);
            until_stored(cfg, || store.put_back(seq, &msg, at))?;
            tracing::error!(seq, error = %msg, retry_at_ms = at, "no disk space; the event waits, without using an attempt");
        }
        Err(e) => {
            let msg = format!("{e:#}");
            match until_stored(cfg, || store.fail(seq, &msg, rivet_store::now_ms(), cfg.retry))? {
                FailOutcome::RetryAt(at) => tracing::warn!(seq, error = %msg, retry_at_ms = at, "failed; will retry"),
                FailOutcome::Dead => tracing::error!(seq, error = %msg, "failed for the last time; parked as dead"),
            }
        }
    }
    Ok(Turn::Worked)
}

/// Milliseconds an event this old waits for disk space.
fn space_wait_ms(age_ms: i64) -> i64 {
    (age_ms / 4).clamp(LEAST_WAIT.as_millis() as i64, MOST_WAIT.as_millis() as i64)
}

/// True when the disk had no room for something, whatever it was for.
fn is_out_of_space(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<StoreError>().is_some_and(StoreError::is_full)
            || c.downcast_ref::<GitError>().is_some_and(GitError::is_no_space)
    })
}

/// Repeats a write that ends an event until the volume has room for it. The
/// worker can do nothing else meanwhile: every other event needs a write
/// too, and what became of this one would be lost.
fn until_stored<T>(cfg: &WorkerConfig, write: impl Fn() -> rivet_store::Result<T>) -> Result<T> {
    loop {
        match write() {
            Err(e) if e.is_full() => {
                if !make_database_room(cfg, &e) {
                    std::thread::sleep(cfg.full_pause);
                }
            }
            done => return Ok(done?),
        }
    }
}

/// Gives the database room by removing mirrors. False when there was none
/// to remove.
fn make_database_room(cfg: &WorkerConfig, e: &StoreError) -> bool {
    let removed = cfg.mirrors().free_reserve();
    tracing::error!(error = %e, mirrors_removed = removed, "no disk space for the database");
    removed > 0
}

/// Processes events until the queue is empty. Returns how many.
pub fn drain(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig) -> Result<usize> {
    let mut n = 0;
    while step(store, forge, cfg)? {
        n += 1;
    }
    Ok(n)
}

fn process(store: &Store, forge: &dyn Forge, cfg: &WorkerConfig, ev: &ClaimedEvent) -> Result<String> {
    let events = match rivet_github::normalize(&ev.kind, &ev.payload) {
        Ok(e) => e,
        // A malformed payload will not improve on retry: record and move on.
        Err(e) => return Ok(format!("rejected: {e}")),
    };
    let mut outcomes = Vec::new();
    for de in events {
        let outcome = match de {
            DomainEvent::ChangeRequestUpdated { installation_id, state } => {
                if let Some(id) = installation_id {
                    store.note_repository(&state.repo, id, ev.seq)?;
                }
                match store.apply_change_request(&state, installation_id, ev.seq)? {
                    ApplyOutcome::Stale => "stale update ignored".to_string(),
                    ApplyOutcome::Applied if state.status != ChangeRequestStatus::Open => {
                        format!("#{} is {}", state.number, state.status.as_str())
                    }
                    ApplyOutcome::Applied => analyse(store, forge, cfg, &state)?,
                }
            }
            DomainEvent::BranchPushed { installation_id, push } => {
                if let Some(id) = installation_id {
                    store.note_repository(&push.repo, id, ev.seq)?;
                }
                branch_pushed(store, forge, cfg, &push, ev.seq)?
            }
            DomainEvent::CiReported { installation_id, result } => {
                ci_reported(store, forge, cfg, installation_id, &result, ev.seq)?
            }
            DomainEvent::FlowMarked(mark) => {
                store.record_flow(&mark, ev.seq)?;
                format!("#{} {}", mark.number, mark.step.as_str())
            }
            DomainEvent::InstallationChanged(change) => {
                store.apply_installation(&change, ev.seq)?;
                format!(
                    "installation {}: +{} -{} repositories",
                    change.installation_id,
                    change.added.len(),
                    change.removed.len()
                )
            }
            DomainEvent::Ignored { reason } => format!("ignored: {reason}"),
        };
        outcomes.push(outcome);
    }
    Ok(outcomes.join("; "))
}

/// Records a push. When the branch is the base of an open change request,
/// its new commit is indexed right away, so the next passport against it
/// reads its files from the cache instead of analysing them then.
fn branch_pushed(store: &Store, forge: &dyn Forge, cfg: &WorkerConfig, push: &BranchPush, seq: i64) -> Result<String> {
    store.record_push(push, rivet_store::now_ms(), seq)?;
    if push.after.bytes().all(|b| b == b'0') {
        return Ok(format!("{} deleted", push.git_ref));
    }
    let Some(branch) = push.git_ref.strip_prefix("refs/heads/") else {
        return Ok(format!("push to {} recorded", push.git_ref));
    };
    let is_base = store.open_change_requests(&push.repo)?.iter().any(|c| c.base_ref == branch);
    if !is_base {
        return Ok(format!("push to {branch} recorded"));
    }
    let installation = store.installation_for(&push.repo)?;
    let repo = match fetch(forge, cfg, &push.repo, installation, &[&push.after]) {
        Err(e) if too_large(&e).is_some() => return Ok(format!("base branch {branch} not indexed: it takes {e}")),
        fetched => fetched.context("fetching pushed commit")?,
    };
    let (_, stats) = index_commit(&repo, &push.after, store, &cfg.index)?;
    Ok(format!(
        "base branch {branch} indexed at {}: {} files, {} analysed, {} cached",
        &push.after[..12],
        stats.files,
        stats.cache_misses,
        stats.cache_hits
    ))
}

/// The repository's mirror with these commits in it, fetched if missing.
/// Credentials are only asked for when there is something to fetch.
fn fetch(
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    repo: &RepoKey,
    installation: Option<u64>,
    commits: &[&str],
) -> Result<GitRepo> {
    let mirrors = cfg.mirrors();
    let mirror = mirrors.open(repo).context("opening mirror")?;
    if commits.iter().all(|c| mirror.has_commit(c)) {
        return Ok(mirror);
    }
    let auth = forge.fetch_auth(installation, repo)?;
    Ok(mirrors.fetch(repo, &forge.clone_url(repo), commits, auth.as_ref())?)
}

/// The limit a fetch went over, when that is why it failed: trying again
/// would end the same.
fn too_large(e: &anyhow::Error) -> Option<&GitError> {
    e.chain().filter_map(|c| c.downcast_ref()).find(|e| GitError::is_final(e))
}

/// Earlier change requests Adaptive Validation learns from.
const HISTORY_CHANGES: usize = 300;

/// The latest analysed head of recent change requests, with how CI ended
/// on it.
fn ci_samples(store: &Store, repo: &RepoKey) -> Result<Vec<CiSample>> {
    let mut out = Vec::new();
    let recent = store.map_recent_passports(repo, HISTORY_CHANGES, |p| {
        (p.number, p.head_sha, p.changed_files.into_iter().map(|f| f.module).collect())
    })?;
    for (number, head_sha, modules) in recent {
        let Some(number) = number else { continue };
        let results = ci_for(store, repo, &head_sha)?;
        if results.is_empty() {
            continue;
        }
        out.push(CiSample { number, modules, results });
    }
    Ok(out)
}

/// Fills a passport's CI fields from stored reports: finished checks, what
/// is still missing, and why each failed check failed.
fn refresh_ci(store: &Store, cfg: &WorkerConfig, p: &mut ChangePassport) -> Result<()> {
    let ci = ci_for(store, &p.repo, &p.head_sha)?;
    apply_ci(p, &ci, &cfg.passport);
    let base = ci_for(store, &p.repo, &p.base_sha)?;
    let mut facts = Vec::new();
    for r in &ci {
        let Some(conclusion) = r.conclusion.filter(|c| c.ran_and_failed()) else { continue };
        let on_base = base.iter().filter(|b| b.source == r.source && b.name == r.name).filter_map(|b| b.conclusion);
        let passed_here = store.ci_rerun_passes(&p.repo, &p.head_sha, r.source, &r.name, r.check_suite)?;
        let flaky_elsewhere = store.ci_flaky_commits(&p.repo, r.source, &r.name, &p.head_sha)?;
        facts.push(FailureFacts {
            name: r.name.clone(),
            conclusion,
            base: on_base.collect(),
            passed_here,
            flaky_elsewhere,
        });
    }
    explain_failures(p, &facts);
    Ok(())
}

/// CI results for a commit, without Rivet's own check run and review gates.
/// A gate waits for the review, so counting it would keep CI results from
/// the reviewer until the review is over.
pub(crate) fn ci_for(store: &Store, repo: &RepoKey, head_sha: &str) -> Result<Vec<CiResult>> {
    let all = store.ci_results(repo, head_sha)?;
    Ok(all.into_iter().filter(|r| r.name != CHECK_NAME && !r.is_review_gate()).collect())
}

/// Records a CI result. Once every check on an open change request's
/// analysed head has finished, its passport is refreshed with the results
/// and published again: one update per round of CI, not one per check.
fn ci_reported(
    store: &Store,
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    installation_id: Option<u64>,
    result: &CiResult,
    seq: i64,
) -> Result<String> {
    // Rivet's own check run would otherwise answer itself forever.
    if result.name == CHECK_NAME {
        return Ok("Rivet's own check run ignored".into());
    }
    if let Some(id) = installation_id {
        store.note_repository(&result.repo, id, seq)?;
    }
    store.log_ci_run(result, seq)?;
    if store.record_ci(result, seq)? == ApplyOutcome::Stale {
        return Ok(format!("stale CI result for {} ignored", result.name));
    }
    let short = &result.head_sha[..12];
    let mut out = Vec::new();
    for cr in store.open_change_requests(&result.repo)?.into_iter().filter(|c| c.head_sha == result.head_sha) {
        let Some(saved) = store.passport(&result.repo, cr.number, &cr.head_sha)? else {
            out.push(format!("#{} not analysed yet", cr.number));
            continue;
        };
        let ci = ci_for(store, &result.repo, &cr.head_sha)?;
        let running = ci.iter().filter(|r| r.conclusion.is_none()).count();
        if running > 0 {
            out.push(format!("#{} waiting for {running} CI check(s)", cr.number));
            continue;
        }
        let mut passport = saved.clone();
        refresh_ci(store, cfg, &mut passport)?;
        if passport == saved {
            out.push(format!("#{} CI unchanged", cr.number));
            continue;
        }
        let installation = store.installation_for(&result.repo)?;
        let published = forge.publish(installation, &result.repo, &check_run(&passport))?;
        store.save_passport(&passport, rivet_store::now_ms())?;
        out.push(format!(
            "#{} passport updated with {} CI result(s){}",
            cr.number,
            passport.completed_validation.len(),
            published.map(|id| format!(", check run {id}")).unwrap_or_default()
        ));
    }
    if out.is_empty() {
        out.push(format!("CI result {} recorded for {short}", result.name));
    }
    Ok(out.join("; "))
}

fn check_run(p: &ChangePassport) -> CheckRun {
    CheckRun {
        name: CHECK_NAME.into(),
        head_sha: p.head_sha.clone(),
        conclusion: "neutral".into(),
        title: title(p),
        summary: render_markdown(p),
    }
}

/// Computes, stores and publishes the passport for a change request's
/// current head, unless that was already done or a newer head exists.
pub fn analyse(store: &Store, forge: &dyn Forge, cfg: &WorkerConfig, state: &ChangeRequestState) -> Result<String> {
    let current = store.change_request(&state.repo, state.number)?;
    if current.as_ref().is_some_and(|c| c.head_sha != state.head_sha) {
        return Ok(format!("#{} head superseded", state.number));
    }
    let installation = store.installation_for(&state.repo)?;
    let done = store.passport(&state.repo, state.number, &state.head_sha)?;
    // A passport for this head is reused only while it was computed
    // against the same base: retargeting a change request to another
    // branch keeps its head but changes what it changes.
    if done.as_ref().is_some_and(|p| p.base_sha == state.base_sha) {
        return Ok(format!("#{} already analysed at {}", state.number, &state.head_sha[..12]));
    }
    let (repo, base) = match prepare_mirror(forge, cfg, state, installation) {
        Err(e) if too_large(&e).is_some() => return not_analysed(store, forge, cfg, state, installation, &e),
        prepared => prepared?,
    };
    if done.is_some_and(|p| p.base_sha == base) {
        return Ok(format!("#{} already analysed at {}", state.number, &state.head_sha[..12]));
    }
    let mut passport = build_passport(store, cfg, state, &repo, &base)?;
    refresh_ci(store, cfg, &mut passport)?;
    apply_ci_history(&mut passport, &ci_samples(store, &state.repo)?, &cfg.passport);
    let run = check_run(&passport);
    // Publish first, then save: the saved passport is what marks this head
    // as done, so a failed publish is retried (recomputing is cheap, the
    // analysis cache already holds every file).
    let published = forge.publish(installation, &state.repo, &run)?;
    store.save_passport(&passport, rivet_store::now_ms())?;
    Ok(format!(
        "#{} passport: {} files, {} consumers, {} validation targets{}",
        state.number,
        passport.changed_files.len(),
        passport.downstream_consumers.len(),
        passport.required_validation.len(),
        published.map(|id| format!(", check run {id}")).unwrap_or_default()
    ))
}

/// Answers for a change that is too large to fetch: a check run that says
/// so, and a saved passport, so that it is not fetched over and over.
fn not_analysed(
    store: &Store,
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    state: &ChangeRequestState,
    installation: Option<u64>,
    e: &anyhow::Error,
) -> Result<String> {
    let why = too_large(e).map_or_else(|| e.to_string(), ToString::to_string);
    let mut passport = not_fetched(&state.repo, state.number, &state.base_sha, &state.head_sha, &why);
    refresh_ci(store, cfg, &mut passport)?;
    forge.publish(installation, &state.repo, &check_run(&passport))?;
    store.save_passport(&passport, rivet_store::now_ms())?;
    Ok(format!("#{} not analysed: it takes {why}", state.number))
}

fn title(p: &ChangePassport) -> String {
    let failed = ci_not_passed(p);
    let ci = if failed > 0 { format!(", {failed} CI check(s) not passed") } else { String::new() };
    if is_not_fetched(p) {
        return format!("not analysed: too large to fetch{ci}");
    }
    let least = if counts_are_minimum(p) { "at least " } else { "" };
    format!(
        "{least}{} file(s) changed, {} downstream consumer(s), {} unknown(s){ci}",
        p.changed_files.len(),
        p.downstream_consumers.len(),
        p.unknowns.len()
    )
}

/// Opens the mirror, fetches the change request's commits if missing, and
/// returns it with the commit to compare against: the merge base, so
/// commits that landed on the base branch after the change request
/// branched off are not counted.
fn prepare_mirror(
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    state: &ChangeRequestState,
    installation: Option<u64>,
) -> Result<(GitRepo, String)> {
    let repo = fetch(forge, cfg, &state.repo, installation, &[&state.base_sha, &state.head_sha])
        .context("fetching commits")?;
    let base = repo.merge_base(&state.base_sha, &state.head_sha)?.unwrap_or_else(|| state.base_sha.clone());
    Ok((repo, base))
}

fn build_passport(
    store: &Store,
    cfg: &WorkerConfig,
    state: &ChangeRequestState,
    repo: &GitRepo,
    base: &str,
) -> Result<ChangePassport> {
    let base = base.to_string();
    let started = std::time::Instant::now();
    let Comparison { base: base_graph, head: head_graph, diff, stats } =
        compare(repo, &base, &state.head_sha, store, &cfg.index)?;
    let mut open_changes = Vec::new();
    for other in store.open_change_requests(&state.repo)? {
        if other.number == state.number {
            continue;
        }
        // A force push can bring back an earlier head, whose passport is not
        // the newest one. The newest stands in while a new head is analysed.
        let current = store.passport(&state.repo, other.number, &other.head_sha)?;
        if let Some(p) = current.map_or_else(|| store.latest_passport(&state.repo, other.number), |p| Ok(Some(p)))? {
            let modules = p.changed_files.iter().map(|f| f.module.clone()).collect::<std::collections::BTreeSet<_>>();
            // Only what changed is compared, not why Rivet said so.
            let symbols = p.changed_symbols.into_iter().map(|s| ChangedSymbol { evidence: vec![], ..s });
            open_changes.push(OpenChange {
                number: other.number,
                title: other.title,
                paths: p.changed_files.iter().map(|f| f.path.clone()).collect(),
                modules: modules.into_iter().collect(),
                symbols: symbols.collect(),
            });
        }
    }
    let input = PassportInput {
        repo: &state.repo,
        number: Some(state.number),
        base: &base_graph,
        head: &head_graph,
        diff: &diff,
        open_changes: &open_changes,
        stats: PassportStats {
            files_indexed: u32::try_from(stats.files).unwrap_or(u32::MAX),
            cache_hits: u32::try_from(stats.cache_hits).unwrap_or(u32::MAX),
            cache_misses: u32::try_from(stats.cache_misses).unwrap_or(u32::MAX),
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            totals: Default::default(), // counted by compute
        },
    };
    Ok(compute(&input, &cfg.passport))
}

/// Re-reads every open pull request from GitHub and applies any that are
/// newer than what is stored, then analyses heads without a passport.
/// Catches up after missed or failed webhook deliveries.
pub fn reconcile(
    store: &Store,
    client: &AppClient,
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    repo: &RepoKey,
) -> Result<String> {
    let installation = store.installation_for(repo)?.context("no installation is known for this repository yet")?;
    let token = client.installation_token(installation, repo)?;
    let open = client.open_pull_requests(&token, repo)?;
    let (mut applied, mut analysed) = (0, 0);
    for state in &open {
        // Sequence 0: a webhook with the same timestamp wins the tie.
        if store.apply_change_request(state, Some(installation), 0)? == ApplyOutcome::Applied {
            applied += 1;
        }
        let current = store.change_request(repo, state.number)?.unwrap_or_else(|| state.clone());
        if current.status == ChangeRequestStatus::Open
            && store.passport(repo, current.number, &current.head_sha)?.is_none()
        {
            analyse(store, forge, cfg, &current)?;
            analysed += 1;
        }
    }
    Ok(format!("{} open, {applied} updated, {analysed} analysed", open.len()))
}
