//! The event worker: claims stored deliveries, applies them in order, and
//! computes and publishes Change Passports for open change requests.
//!
//! Every step is idempotent. A delivery processed twice applies the same
//! state (stale updates are refused by the store), finds the passport for
//! that head already saved, and skips. Expensive work happens here, never
//! on the webhook request path.

use crate::holds::{FIRST_WAIT, Holds, MOST_WAIT, Share, Shares, Who, doubled, ms};
use anyhow::{Context, Result};
use rivet_core::event::{BranchPush, ChangeRequestState, ChangeRequestStatus, CiConclusion, CiResult, DomainEvent};
use rivet_core::passport::{ChangePassport, ChangedSymbol, PassportStats};
use rivet_core::repo::{Provider, RepoKey};
use rivet_github::NamedRepository;
use rivet_github::app::{Access, AppClient, CheckRun, GithubError, Outage, Whose};
use rivet_github::webhook::Source;
use rivet_index::disk::{DiskLimits, Mirrors};
use rivet_index::git::{GitError, GitRepo};
use rivet_index::mirror::FetchAuth;
use rivet_index::process::{LONGEST, Limits, STALLED, Stop};
use rivet_index::{Comparison, IndexError, IndexOptions, compare, index_commit};
use rivet_passport::{
    CiSample, FailureFacts, GaveUp, OpenChange, PassportInput, PassportOptions, apply_ci, apply_ci_history,
    ci_not_passed, compute, counts_are_minimum, explain_failures, gave_up, render_markdown,
};
use rivet_store::Store;
use rivet_store::{
    ApplyOutcome, CATCH_UP, CATCH_UP_ASK, CATCH_UP_LATER, Claim, ClaimedEvent, FailOutcome, Lease, NameChange,
    NewEvent, OwnWaiting, Queue, RetryPolicy, SeenRepository, StoreError, look_id,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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
    /// The change requests that are open in a repository, those that changed
    /// last first, as many as can be had in `most`. `id`: the provider's id of
    /// the one that is meant, if it is known; no answer about another that has
    /// its name now.
    fn open_changes(
        &self,
        _installation: u64,
        _repo: &RepoKey,
        _id: Option<u64>,
        _most: Duration,
    ) -> Result<Vec<ChangeRequestState>> {
        Ok(Vec::new())
    }
    /// One change request as it is now, open or not, asked for at most that
    /// long.
    fn change(
        &self,
        _installation: u64,
        repo: &RepoKey,
        _id: Option<u64>,
        number: u64,
        _most: Duration,
    ) -> Result<ChangeRequestState> {
        anyhow::bail!("nobody to ask about {repo}#{number}")
    }
    /// Whether an installation can read a repository now, asked for at most
    /// that long. Never from memory.
    fn access(&self, _installation: u64, _repo: &RepoKey, _most: Duration) -> Result<Access> {
        Ok(Access::None)
    }
    /// What is wrong with the forge as a whole, asked in a way that has to
    /// do with no repository. `None` when it answers.
    fn outage(&self) -> Option<Outage> {
        None
    }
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

    fn open_changes(
        &self,
        installation: u64,
        repo: &RepoKey,
        id: Option<u64>,
        most: Duration,
    ) -> Result<Vec<ChangeRequestState>> {
        Ok(self.client.latest_pull_requests(installation, repo, id, most)?)
    }

    fn change(
        &self,
        installation: u64,
        repo: &RepoKey,
        id: Option<u64>,
        number: u64,
        most: Duration,
    ) -> Result<ChangeRequestState> {
        Ok(self.client.pull_request(installation, repo, id, number, most)?)
    }

    fn access(&self, installation: u64, repo: &RepoKey, most: Duration) -> Result<Access> {
        Ok(self.client.access(installation, repo, most)?)
    }

    fn outage(&self) -> Option<Outage> {
        self.client.outage()
    }
}

/// Worker settings.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Directory for repository mirrors.
    pub data_dir: PathBuf,
    /// How long a claimed event is reserved before another worker may take
    /// it. Well over `work`, to leave time for GitHub's answers.
    pub lease: Duration,
    /// Longest that one event's Git processes and analysis may take
    /// together.
    pub work: Duration,
    /// Longest that one Git process may take.
    pub git: Duration,
    /// How long the Git host may send next to nothing.
    pub stalled: Duration,
    /// An event that takes longer than this makes its repository rest for
    /// as long as it took, and with it all that were slow lately.
    pub long: Duration,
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
    /// How long an event waits for GitHub to answer again, counted from its
    /// arrival, before failures count as attempts.
    pub patience: Duration,
    /// The file that shows that the worker is alive ([`crate::ready`]).
    pub beat: Option<PathBuf>,
    /// How often a pausing worker shows that it is alive, and sees to the
    /// disk space.
    pub look_around: Duration,
    /// The time, in Unix milliseconds.
    pub clock: fn() -> i64,
    /// What the worker is doing, and whether it was asked to stop.
    pub shift: Arc<Shift>,
}

/// What a running worker is doing, for whoever has to stop it.
#[derive(Debug, Default)]
pub struct Shift {
    /// Asks the worker to stop.
    pub stop: Arc<Stop>,
    /// The event being worked on.
    event: Mutex<Option<Lease>>,
    /// How often GitHub has not answered since it last did. Until it does,
    /// no event is tried.
    outages: AtomicU32,
    /// Repositories and installations left alone.
    holds: Mutex<Holds>,
    /// Whether GitHub answered for the event being worked on.
    answered: AtomicBool,
    /// Heads of change requests that took too long once.
    slow: Mutex<HashSet<String>>,
    /// How many change requests of each installation this start has asked
    /// about, of [`ASKED_OF_AN_INSTALLATION`] and [`ASKED_IN_A_START`].
    asked: Mutex<HashMap<u64, usize>>,
    /// When GitHub was asked last about what it said a repository or an
    /// installation has no access to.
    no_access: Mutex<HashMap<Who, i64>>,
    /// What the look for what was missed has cost so far.
    shares: Mutex<Shares>,
}

/// Slow heads remembered. Past this all are forgotten, and get another try.
const SLOW_REMEMBERED: usize = 1000;
/// Answers remembered that there is no access. Past this all are forgotten, and
/// GitHub is asked again.
const NO_ACCESS_REMEMBERED: usize = 1000;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shift {
    fn set_event(&self, lease: Option<Lease>) {
        *lock(&self.event) = lease;
    }

    /// Notes that a head took too long. True when it had before.
    fn is_slow_again(&self, state: &ChangeRequestState) -> bool {
        let mut slow = lock(&self.slow);
        if slow.len() >= SLOW_REMEMBERED {
            slow.clear();
        }
        !slow.insert(format!("{}#{}@{}", state.repo, state.number, state.head_sha))
    }

    /// Whether GitHub said that there is no access for one of these, when
    /// asked at `at_ms` or later.
    fn had_no_access(&self, whose: &[Who], at_ms: i64) -> bool {
        let said = lock(&self.no_access);
        whose.iter().filter_map(|w| said.get(w)).any(|asked| *asked >= at_ms)
    }

    fn has_no_access(&self, who: Who, asked_at_ms: i64) {
        let mut said = lock(&self.no_access);
        if said.len() >= NO_ACCESS_REMEMBERED {
            said.clear();
        }
        said.insert(who, asked_at_ms);
    }

    /// Gives back the event being worked on, for a process that is about to
    /// end without waiting for it. Whatever the worker still says about it is
    /// too late from then on. True when there was one.
    pub fn give_back(&self, db: &Path) -> Result<bool> {
        let lease = *lock(&self.event);
        let Some(lease) = lease else { return Ok(false) };
        match Store::open(db)?.put_back(lease, STOPPING, rivet_store::now_ms()) {
            Err(StoreError::LeaseLost(_)) => Ok(false), // finished just now
            done => Ok(done.map(|()| true)?),
        }
    }
}

/// Asks the worker to stop, and gives its event back if that takes longer
/// than `grace`: then the process has to end.
pub fn stop_within(shift: &Shift, db: &Path, grace: Duration) {
    shift.stop.ask();
    std::thread::sleep(grace);
    match shift.give_back(db) {
        Ok(event) => tracing::warn!(event_put_back = event, "stopped in the middle of something"),
        Err(e) => tracing::error!(error = %e, "could not put the event back"),
    }
}

const STOPPING: &str = "put back: Rivet was stopping";

impl WorkerConfig {
    /// Defaults with mirrors under `data_dir`.
    pub fn new(data_dir: PathBuf) -> Self {
        WorkerConfig {
            data_dir,
            lease: Duration::from_secs(600),
            work: Duration::from_secs(300),
            git: LONGEST,
            stalled: STALLED,
            long: Duration::from_secs(30),
            retry: RetryPolicy::default(),
            index: IndexOptions::default(),
            passport: PassportOptions::default(),
            disk: DiskLimits::default(),
            full_pause: Duration::from_secs(5),
            patience: Duration::from_secs(24 * 60 * 60),
            beat: None,
            look_around: Duration::from_secs(30),
            clock: rivet_store::now_ms,
            shift: Arc::default(),
        }
    }

    /// Gives a sign of life. Called between events and while waiting, never
    /// beside an event that hangs.
    fn beat(&self) {
        self.beat.iter().for_each(|file| crate::ready::beat(file));
    }

    /// The mirrors under `data_dir`.
    pub fn mirrors(&self) -> Mirrors {
        Mirrors::new(&self.data_dir.join("mirrors"), self.disk)
    }

    /// The limits for one piece of work, whose time starts now.
    fn limits(&self) -> Limits {
        Limits {
            until: Some(Instant::now() + self.work),
            longest: self.git,
            stalled: self.stalled,
            stop: Some(self.shift.stop.clone()),
        }
    }
}

/// Bounds on how long an event that could not be worked on waits before it
/// is tried again; in between, a quarter of the event's age.
const LEAST_WAIT: Duration = Duration::from_secs(30);

/// Longest pause before GitHub is asked whether it is back. The first is
/// [`FIRST_WAIT`].
const MOST_PAUSE: Duration = Duration::from_secs(5 * 60);
/// Longest wait of a repository whose event is past the worker's patience.
/// Its events use attempts then, and all have to come to an end.
const LAST_WAIT: Duration = Duration::from_secs(60);
/// Longest pause when GitHub says how long to wait. Its limits are by the
/// hour.
const LONGEST_PAUSE: Duration = Duration::from_secs(65 * 60);
/// How long one turn waits for the mirrors. The next goes on waiting.
const MIRRORS_WAIT: Duration = Duration::from_secs(1);

/// What one turn of the worker came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// No event is ready.
    Idle,
    /// One event was dealt with.
    Worked,
    /// Nothing can be done for now: try again after this long.
    Wait(Duration),
    /// The worker was asked to stop.
    Stop,
}

/// Claims and processes one event. Returns false when no event is ready, or
/// none can be processed for now.
pub fn step(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig) -> Result<bool> {
    Ok(turn(store, forge, cfg)? == Turn::Worked)
}

/// Processes events as they come. Looks for new ones every `poll`. Returns
/// once asked to stop, or on an error that waiting does not cure.
pub fn work(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig, poll: Duration) -> Result<()> {
    loop {
        match turn(store, forge, cfg)? {
            Turn::Worked => {}
            Turn::Idle => drop(cfg.shift.stop.wait(poll)),
            Turn::Wait(time) => pause(cfg, time),
            Turn::Stop => return Ok(()),
        }
    }
}

/// Does nothing for this long but keep the database its space: `rivet serve`
/// goes on storing deliveries.
fn pause(cfg: &WorkerConfig, time: Duration) {
    let end = Instant::now() + time;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || cfg.shift.stop.wait(left.min(cfg.look_around)) {
            return;
        }
        cfg.beat();
        let mirrors = cfg.mirrors();
        if let Some(_lock) = mirrors.lock() {
            mirrors.free_reserve();
        }
    }
}

/// Does the next thing there is to do, once.
pub fn turn(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig) -> Result<Turn> {
    let stop = &cfg.shift.stop;
    if stop.asked().is_some() {
        return Ok(Turn::Stop);
    }
    cfg.beat();
    let mirrors = cfg.mirrors();
    let give_up = Instant::now() + MIRRORS_WAIT;
    let Some(_lock) = mirrors.lock_in_turn(|| stop.asked().is_some() || Instant::now() >= give_up) else {
        return Ok(Turn::Wait(Duration::ZERO)); // `rivet reconcile` runs
    };
    // Not only when a write here fails: `rivet serve` stores deliveries in
    // the same space, and has no way to make any.
    mirrors.free_reserve();
    if let Some(pause) = still_away(forge, cfg) {
        return Ok(Turn::Wait(pause));
    }
    let now = (cfg.clock)();
    let (ev, whose, share) = match claim(store, cfg, now) {
        Err(e) if e.is_full() => {
            make_database_room(cfg, &e);
            return Ok(Turn::Wait(cfg.full_pause));
        }
        Err(e) => return Err(e.into()),
        Ok(None) => return Ok(Turn::Idle),
        Ok(Some(claimed)) => claimed,
    };
    cfg.shift.set_event(Some(ev.lease));
    cfg.shift.answered.store(false, Ordering::Relaxed);
    let started = Instant::now();
    let result = process(store, forge, cfg, &ev);
    let took = started.elapsed();
    let done = finish(store, forge, cfg, &ev, &whose, result);
    cfg.shift.set_event(None);
    let end = (cfg.clock)();
    if is_own(&ev.kind) {
        // Never more than half of the time, nor more results than GitHub takes.
        let found = whose.first() != Some(&Who::Missed);
        let rest = (end - now).clamp(if found { ms(BETWEEN_FOUND) } else { 0 }, ms(MOST_WAIT));
        lock(&cfg.shift.holds).rest(Who::Missed, end + rest, end);
        lock(&cfg.shift.shares).used(&share, end - now + rest);
    }
    if took >= cfg.long && matches!(whose.first(), Some(Who::Repo(_))) {
        lock(&cfg.shift.holds).took_long(&whose, took, end);
        tracing::info!(seq = ev.seq, seconds = took.as_secs(), "took long: others go first for as long");
    }
    match done {
        // Whoever has it now sees to it.
        Err(e) if e.downcast_ref().is_some_and(|e| matches!(e, StoreError::LeaseLost(_))) => {
            tracing::warn!(seq = ev.seq, "took longer than the lease; the result was not recorded");
            Ok(Turn::Worked)
        }
        done => done,
    }
}

/// An event, whose it is, and for one of Rivet's own whose time it takes.
type Claimed = (ClaimedEvent, Vec<Who>, Share);

/// Claims the next event that nothing holds up, with whose it is: first the
/// repository, when it is about one. One of Rivet's own only when no delivery
/// is ready.
fn claim(store: &mut Store, cfg: &WorkerConfig, now: i64) -> rivet_store::Result<Option<Claimed>> {
    let delivery = claim_delivery(store, cfg, now)?;
    if delivery.is_some() || lock(&cfg.shift.holds).until(&[Who::Missed], now).is_some() {
        return Ok(delivery);
    }
    match claim_own(Queue::Own, store, cfg, now)? {
        None => claim_own(Queue::Later, store, cfg, now),
        own => Ok(own),
    }
}

/// Of all that is ready, what belongs to those who took the least time so far.
fn claim_own(queue: Queue, store: &Store, cfg: &WorkerConfig, now: i64) -> rivet_store::Result<Option<Claimed>> {
    let share = |w: OwnWaiting| (Share { owner: w.installation.filter(|_| !w.paused), repo: w.repo.clone() }, w);
    let mut ready: Vec<_> = store.own_waiting(queue, now)?.into_iter().map(share).collect();
    {
        let shares = lock(&cfg.shift.shares);
        ready.sort_by_key(|(share, _)| shares.of(share)); // and the oldest first, as they were
    }
    for (share, w) in ready {
        // Whatever becomes of a list, its repository's deliveries go on.
        let first = if w.asks { Some(Who::Missed) } else { w.repo.map(Who::Repo) };
        let whose: Vec<Who> = first.into_iter().chain(w.installation.map(Who::Installation)).collect();
        if lock(&cfg.shift.holds).until(&whose, now).is_none()
            && let Some(ev) = store.claim(w.seq, now, ms(cfg.lease))?
        {
            return Ok(Some((ev, whose, share)));
        }
    }
    Ok(None)
}

fn claim_delivery(store: &mut Store, cfg: &WorkerConfig, now: i64) -> rivet_store::Result<Option<Claimed>> {
    let mut whose = Vec::new();
    loop {
        let claim = store.claim_next_unless(Queue::Deliveries, now, ms(cfg.lease), cfg.retry, |body| {
            let source = Source::of(body);
            let first = source.repo.map(Who::Repo);
            whose = first.into_iter().chain(source.installation.map(Who::Installation)).collect();
            lock(&cfg.shift.holds).until(&whose, now)
        })?;
        match claim {
            Claim::Event(ev) => return Ok(Some((*ev, whose, Share::default()))),
            Claim::None => return Ok(None),
            Claim::More if cfg.shift.stop.asked().is_some() => return Ok(None),
            Claim::More => {}
        }
    }
}

/// While GitHub is away, asks it whether it is back. Returns how long to
/// wait before asking again if it is not.
fn still_away(forge: &dyn Forge, cfg: &WorkerConfig) -> Option<Duration> {
    let outages = &cfg.shift.outages;
    if outages.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let Some(outage) = forge.outage() else {
        outages.store(0, Ordering::Relaxed);
        tracing::info!("GitHub answers again");
        return None;
    };
    let pause = pause_for(outage, outages.fetch_add(1, Ordering::Relaxed), jitter((cfg.clock)()));
    tracing::warn!(pause_s = pause.as_secs(), "GitHub is still away");
    Some(pause)
}

/// Records what became of an event, and who has to wait for it.
fn finish(
    store: &Store,
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    ev: &ClaimedEvent,
    whose: &[Who],
    result: Result<String>,
) -> Result<Turn> {
    let (seq, lease) = (ev.seq, ev.lease);
    let e = match result {
        Ok(outcome) => {
            tracing::info!(seq, kind = %ev.kind, %outcome, "processed");
            until_stored(cfg, || store.complete(lease, &outcome))?;
            if cfg.shift.answered.load(Ordering::Relaxed) {
                lock(&cfg.shift.holds).went_well(whose);
            }
            return Ok(Turn::Worked);
        }
        Err(e) => e,
    };
    let msg = format!("{e:#}");
    let now = (cfg.clock)();
    if cfg.shift.stop.asked().is_some() {
        // Most likely the reason it failed. If not, it fails again.
        until_stored(cfg, || store.put_back(lease, STOPPING, now))?;
        tracing::info!(seq, error = %msg, "put back: stopping");
        return Ok(Turn::Stop);
    }
    let age = now - ev.received_at_ms;
    if is_out_of_space(&e) {
        // The database may be what has no room: get it some first.
        cfg.mirrors().free_reserve();
        let at = now + wait_ms(age);
        until_stored(cfg, || store.put_back(lease, &msg, at))?;
        tracing::error!(seq, error = %msg, retry_at_ms = at, "no disk space; the event waits, without using an attempt");
        return Ok(Turn::Worked);
    }
    let slow = git_error(&e).is_some_and(GitError::is_timed_out);
    let mut met = outage_of(&e);
    let mut pause = None;
    if slow || met.is_some_and(|o| o.whose == Whose::Unclear) {
        // It may fail for this repository only, or not be GitHub at all.
        if let Some(outage) = forge.outage() {
            pause = Some(pause_for(outage, cfg.shift.outages.fetch_add(1, Ordering::Relaxed), jitter(now)));
            met = Some(outage);
        }
    }
    let Some(met) = met else {
        record_failure(store, cfg, lease, &msg)?;
        return Ok(Turn::Worked);
    };
    let asked = pause_for(met, 0, jitter(now));
    let away = pause.is_some();
    let after = match met.whose {
        // The next thing to do is to see whether it is back.
        _ if away => now,
        Whose::Everyone => {
            pause = Some(asked);
            now + ms(asked)
        }
        Whose::Installation => {
            // Its other repositories would only be told the same.
            for who in whose.iter().filter(|w| matches!(w, Who::Installation(_))) {
                lock(&cfg.shift.holds).rest(who.clone(), now + ms(asked), now);
            }
            now + ms(asked)
        }
        Whose::Unclear => now + met.seconds.map_or(0, |_| ms(asked)),
    };
    // Later than the pause ends, and more so each time: in case it is about
    // this repository after all, others get their turn first.
    let patient = away || age < ms(cfg.patience);
    let at = match whose.first() {
        // The other installations' lists go on.
        Some(Who::Missed) if met.whose == Whose::Installation => after,
        // The other lists go first.
        Some(who @ Who::Missed) => lock(&cfg.shift.holds).failed(who.clone(), after, MOST_WAIT) + wait_ms(age),
        Some(who) => {
            let most = if patient { MOST_WAIT } else { LAST_WAIT };
            lock(&cfg.shift.holds).failed(who.clone(), after, most)
        }
        None => after + wait_ms(age),
    };
    if whose.first() == Some(&Who::Missed) && age > ms(CATCH_UP_FOR) {
        // This is a second look: not worth asking GitHub all day.
        until_stored(cfg, || store.complete(lease, &format!("could not catch up: {msg}")))?;
        tracing::warn!(seq, error = %msg, "gave up looking for missed changes here");
    } else if patient {
        until_stored(cfg, || store.put_back(lease, &msg, at))?;
        tracing::warn!(seq, error = %msg, everyone = pause.is_some(), retry_at_ms = at, "GitHub is away or limits us; the event waits, without using an attempt");
    } else {
        record_failure(store, cfg, lease, &msg)?;
    }
    Ok(pause.map_or(Turn::Worked, Turn::Wait))
}

fn record_failure(store: &Store, cfg: &WorkerConfig, lease: Lease, msg: &str) -> Result<()> {
    match until_stored(cfg, || store.fail(lease, msg, (cfg.clock)(), cfg.retry))? {
        FailOutcome::RetryAt(at) => tracing::warn!(?lease, error = %msg, retry_at_ms = at, "failed; will retry"),
        FailOutcome::Dead => tracing::error!(?lease, error = %msg, "failed for the last time; parked as dead"),
    }
    Ok(())
}

/// Git's error behind an error, if there is one.
fn git_error(e: &anyhow::Error) -> Option<&GitError> {
    e.chain().find_map(|c| match c.downcast_ref::<IndexError>() {
        Some(IndexError::Git(e)) => Some(e),
        _ => c.downcast_ref::<GitError>(),
    })
}

/// What an error says is wrong with GitHub, if that is what it is about.
fn outage_of(e: &anyhow::Error) -> Option<Outage> {
    let api = e.chain().find_map(|c| c.downcast_ref::<GithubError>().and_then(GithubError::outage));
    let unclear = Outage { seconds: None, whose: Whose::Unclear };
    api.or_else(|| git_error(e).filter(|e| e.is_unavailable()).map(|_| unclear))
}

/// How long to leave GitHub alone. `before` counts how often it was away
/// just before this. Up to a tenth more by `jitter` (0 to 1), so that not
/// everyone it limits comes back at the same moment.
fn pause_for(outage: Outage, before: u32, jitter: f64) -> Duration {
    let pause = match outage.seconds {
        Some(seconds) => Duration::from_secs(seconds).clamp(Duration::from_secs(1), LONGEST_PAUSE),
        None => doubled(FIRST_WAIT, before, MOST_PAUSE),
    };
    pause.mul_f64(1.0 + jitter / 10.0)
}

/// Different enough from one time to the next.
fn jitter(now_ms: i64) -> f64 {
    now_ms.rem_euclid(997) as f64 / 997.0
}

/// Milliseconds an event this old waits before it is tried again.
fn wait_ms(age_ms: i64) -> i64 {
    (age_ms / 4).clamp(ms(LEAST_WAIT), ms(MOST_WAIT))
}

/// True when the disk had no room for something, whatever it was for.
fn is_out_of_space(e: &anyhow::Error) -> bool {
    let cache = |c: &(dyn std::error::Error + 'static)| match c.downcast_ref::<IndexError>() {
        Some(IndexError::Cache(e)) => e.downcast_ref::<StoreError>().is_some_and(StoreError::is_full),
        _ => c.downcast_ref::<StoreError>().is_some_and(StoreError::is_full),
    };
    git_error(e).is_some_and(GitError::is_no_space) || e.chain().any(cache)
}

/// Repeats a write that ends an event until the volume has room for it. The
/// worker can do nothing else meanwhile: every other event needs a write
/// too, and what became of this one would be lost.
fn until_stored<T>(cfg: &WorkerConfig, write: impl Fn() -> rivet_store::Result<T>) -> Result<T> {
    loop {
        match write() {
            Err(e) if e.is_full() => {
                if !make_database_room(cfg, &e) && cfg.shift.stop.wait(cfg.full_pause) {
                    return Err(e.into()); // the next worker takes the event back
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

fn process(store: &mut Store, forge: &dyn Forge, cfg: &WorkerConfig, ev: &ClaimedEvent) -> Result<String> {
    if is_own(&ev.kind) {
        see_if_back(store, forge, cfg, ev)?;
        return catch_up(store, forge, cfg, ev);
    }
    let events = match rivet_github::normalize(&ev.kind, &ev.payload) {
        Ok(e) => e,
        // A malformed payload will not improve on retry: record and move on.
        Err(e) => return Ok(format!("rejected: {e}")),
    };
    let gone = recognize(store, cfg, ev)?;
    see_if_back(store, forge, cfg, ev)?;
    let limits = cfg.limits();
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
                    ApplyOutcome::Applied => analyse_within(store, forge, cfg, &state, &limits)?,
                }
            }
            DomainEvent::BranchPushed { installation_id, push } => {
                if let Some(id) = installation_id {
                    store.note_repository(&push.repo, id, ev.seq)?;
                }
                branch_pushed(store, forge, cfg, &push, ev.seq, &limits)?
            }
            DomainEvent::CiReported { installation_id, result } => {
                ci_reported(store, forge, cfg, installation_id, &result, ev.seq)?
            }
            DomainEvent::FlowMarked(mark) => {
                store.record_flow(&mark, ev.seq)?;
                format!("#{} {}", mark.number, mark.step.as_str())
            }
            DomainEvent::InstallationChanged(mut change) => {
                change.removed.retain(|repo| !gone.contains(repo));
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

/// Sees to it that the names in an event stand for the repositories it is
/// about, before anything stored under them is read or changed. Returns
/// those that the App has left and whose name has another repository by now:
/// that one has nothing to do with it.
fn recognize(store: &mut Store, cfg: &WorkerConfig, ev: &ClaimedEvent) -> Result<Vec<RepoKey>> {
    let (installation_id, named) = rivet_github::named_repositories(&ev.payload);
    let seen = |n: NamedRepository| (SeenRepository { repo: n.repo, provider_id: n.id, installation_id }, n.left);
    let (all, left): (Vec<_>, Vec<_>) = named.into_iter().map(seen).unzip();
    let (mut next, mut gone) = (0, Vec::new());
    while next < all.len() {
        // An installation can bring thousands at once.
        let new = store.recognize_new(&all[next..])?;
        next += new;
        if new > 0 {
            continue;
        }
        let (seen, left) = (&all[next], left[next]);
        next += 1;
        match store.name_change(seen)? {
            // Unless it was only renamed.
            NameChange::Moves { taken, ref from } if left && (taken || from.is_none()) => {
                gone.push(seen.repo.clone());
                continue;
            }
            NameChange::Moves { taken, from } => {
                // The code first: stopped in between, this runs again. Under
                // the old name too, for whoever takes that next.
                for name in [Some(&seen.repo), from.as_ref()].into_iter().flatten() {
                    anyhow::ensure!(cfg.mirrors().forget(name), "could not remove the old mirror of {name}");
                }
                let from = from.map(|f| f.to_string());
                tracing::info!(repo = %seen.repo, from, taken, "the name stands for another repository now");
            }
            NameChange::Nothing | NameChange::New => {}
        }
        store.recognize(seen, ev.seq)?;
    }
    Ok(gone)
}

/// GitHub sends an event once. When the one is lost that says that an
/// installation is no longer suspended, or has a repository again, Rivet would
/// leave its repositories alone for good. So an event about one that is thought
/// to be out of reach is a reason to ask GitHub, and only its answer counts:
/// the event itself may be from before.
fn see_if_back(store: &Store, forge: &dyn Forge, cfg: &WorkerConfig, ev: &ClaimedEvent) -> Result<()> {
    let Source { repo: Some(name), installation: Some(id) } = Source::of(&ev.payload) else { return Ok(()) };
    let Ok(repo) = RepoKey::parse(&format!("github:{name}")) else { return Ok(()) };
    if store.paused_installation(&repo)? != Some(id) {
        return Ok(());
    }
    let (this, all) = (Who::Repo(name), Who::Installation(id));
    // An answer is newer than all that had arrived when it was asked for. So
    // however many events waited, one question is enough.
    if cfg.shift.had_no_access(&[this.clone(), all.clone()], ev.received_at_ms) {
        return Ok(());
    }
    let asked = (cfg.clock)();
    let access = match forge.access(id, &repo, CATCH_UP_LIST) {
        Err(e) if outage_of(&e).is_none() => {
            tracing::warn!(%repo, installation = id, error = %format!("{e:#}"), "could not ask whether the App is back");
            return Ok(()); // no answer is no yes
        }
        access => access?,
    };
    match access {
        Access::Yes => {
            store.resume_repository(&repo, id, ev.seq)?;
            tracing::info!(%repo, installation = id, "the App can read it again, and nothing had said so");
        }
        Access::NotThis => cfg.shift.has_no_access(this, asked),
        Access::None => cfg.shift.has_no_access(all, asked),
    }
    Ok(())
}

/// Records a push. When the branch is the base of an open change request,
/// its new commit is indexed right away, so the next passport against it
/// reads its files from the cache instead of analysing them then.
fn branch_pushed(
    store: &Store,
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    push: &BranchPush,
    seq: i64,
    limits: &Limits,
) -> Result<String> {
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
    let indexed = fetch(forge, cfg, &push.repo, installation, &[&push.after], limits)
        .context("fetching pushed commit")
        .and_then(|repo| Ok(index_commit(&repo, &push.after, store, &cfg.index)?.1));
    let stats = match indexed {
        Err(e) if too_large(&e).is_some() => {
            let why = too_large(&e).map_or_else(String::new, ToString::to_string);
            return Ok(format!("base branch {branch} not indexed: it takes {why}"));
        }
        // It only saves time later: not worth a second try.
        Err(e) if is_too_slow(&e, forge) => {
            return Ok(format!("base branch {branch} not indexed: it takes {}", more_than(cfg.work)));
        }
        indexed => indexed?,
    };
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
    limits: &Limits,
) -> Result<GitRepo> {
    let mirrors = cfg.mirrors().with_git_limits(limits.clone());
    let mirror = mirrors.open(repo).context("opening mirror")?;
    if commits.iter().all(|c| mirror.has_commit(c)) {
        return Ok(mirror);
    }
    let auth = forge.fetch_auth(installation, repo)?;
    let fetched = mirrors.fetch(repo, &forge.clone_url(repo), commits, auth.as_ref())?;
    cfg.shift.answered.store(true, Ordering::Relaxed);
    Ok(fetched)
}

/// Publishes, and notes that GitHub answered.
fn publish(
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    installation: Option<u64>,
    repo: &RepoKey,
    p: &ChangePassport,
) -> Result<Option<u64>> {
    let id = forge.publish(installation, repo, &check_run(p))?;
    cfg.shift.answered.store(true, Ordering::Relaxed);
    Ok(id)
}

/// The limit a fetch went over, when that is why it failed: trying again
/// would end the same.
fn too_large(e: &anyhow::Error) -> Option<&GitError> {
    git_error(e).filter(|e| e.is_final())
}

/// Whether the work took too long, and not because GitHub is away.
fn is_too_slow(e: &anyhow::Error, forge: &dyn Forge) -> bool {
    git_error(e).is_some_and(GitError::is_timed_out) && forge.outage().is_none()
}

fn more_than(work: Duration) -> String {
    match work.as_secs() {
        s if s >= 60 && s % 60 == 0 => format!("more than the {} minutes that one change may take", s / 60),
        s => format!("more than the {s} seconds that one change may take"),
    }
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
        let on_base: Vec<&CiResult> = base.iter().filter(|b| b.source == r.source && b.name == r.name).collect();
        // A pass there covers what it saw, and so does a failure here. One
        // workflow of those that share the name is enough: they have to agree
        // anyway.
        let comparable = |b: &&CiResult| {
            let (there, here) = (summed_up(&base, b), summed_up(&ci, r));
            let failed = b.conclusion.is_some_and(CiConclusion::ran_and_failed);
            if failed { there.is_subset(&here) } else { here.is_subset(&there) }
        };
        let passed_here = store.ci_rerun_passes(&p.repo, &p.head_sha, r.source, &r.name, r.check_suite)?;
        let flaky_elsewhere = store.ci_flaky_commits(&p.repo, r.source, &r.name, &p.head_sha)?;
        facts.push(FailureFacts {
            name: r.name.clone(),
            conclusion,
            base: on_base.iter().map(|b| b.conclusion).collect(),
            base_ran_others: r.sums_up_others() && !on_base.is_empty() && !on_base.iter().any(comparable),
            passed_here,
            flaky_elsewhere,
        });
    }
    explain_failures(p, &facts);
    Ok(())
}

/// The jobs that ran beside this one in its workflow run.
fn summed_up<'a>(all: &'a [CiResult], one: &CiResult) -> BTreeSet<&'a str> {
    let beside = all.iter().filter(|r| r.app == one.app && r.check_suite == one.check_suite && r.name != one.name);
    beside.filter(|r| r.conclusion != Some(CiConclusion::Skipped)).map(|r| r.name.as_str()).collect()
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
        let published = publish(forge, cfg, installation, &result.repo, &passport)?;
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
    analyse_within(store, forge, cfg, state, &cfg.limits())
}

fn analyse_within(
    store: &Store,
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    state: &ChangeRequestState,
    limits: &Limits,
) -> Result<String> {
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
    let read = prepare_mirror(forge, cfg, state, installation, limits).and_then(|(repo, base)| {
        if done.is_some_and(|p| p.base_sha == base) {
            return Ok(None);
        }
        build_passport(store, cfg, state, &repo, &base).map(Some)
    });
    let mut passport = match read {
        Ok(Some(passport)) => passport,
        Ok(None) => return Ok(format!("#{} already analysed at {}", state.number, &state.head_sha[..12])),
        Err(e) => {
            let (why, limit) = if let Some(e) = too_large(&e) {
                (GaveUp::TooLarge, e.to_string())
            } else if is_too_slow(&e, forge) && cfg.shift.is_slow_again(state) {
                // The first time, the machine may have been busy.
                (GaveUp::TooSlow, more_than(cfg.work))
            } else {
                return Err(e);
            };
            return give_up_on(store, forge, cfg, state, installation, why, &limit);
        }
    };
    refresh_ci(store, cfg, &mut passport)?;
    apply_ci_history(&mut passport, &ci_samples(store, &state.repo)?, &cfg.passport);
    // Publish first, then save: the saved passport is what marks this head
    // as done, so a failed publish is retried (recomputing is cheap, the
    // analysis cache already holds every file).
    let published = publish(forge, cfg, installation, &state.repo, &passport)?;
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

/// Answers for a change that is too large or too slow: a check run that
/// says so, and a saved passport, so that it is not fetched over and over.
fn give_up_on(
    store: &Store,
    forge: &dyn Forge,
    cfg: &WorkerConfig,
    state: &ChangeRequestState,
    installation: Option<u64>,
    why: GaveUp,
    limit: &str,
) -> Result<String> {
    let (base, head) = (&state.base_sha, &state.head_sha);
    let mut passport = rivet_passport::not_analysed(&state.repo, state.number, base, head, why, limit);
    refresh_ci(store, cfg, &mut passport)?;
    publish(forge, cfg, installation, &state.repo, &passport)?;
    store.save_passport(&passport, rivet_store::now_ms())?;
    Ok(format!("#{} not analysed: it takes {limit}", state.number))
}

fn title(p: &ChangePassport) -> String {
    let failed = ci_not_passed(p);
    let ci = if failed > 0 { format!(", {failed} CI check(s) not passed") } else { String::new() };
    if let Some(why) = gave_up(p) {
        return format!("not analysed: {}{ci}", why.says().trim_start_matches("is "));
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
    limits: &Limits,
) -> Result<(GitRepo, String)> {
    let repo = fetch(forge, cfg, &state.repo, installation, &[&state.base_sha, &state.head_sha], limits)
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
            let modules = p.changed_files.iter().map(|f| f.module.clone()).collect::<BTreeSet<_>>();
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

/// How long after a start that is done. Until the server takes deliveries
/// again more can be missed.
const CATCH_UP_AFTER: Duration = Duration::from_secs(60);
/// For how long a repository is asked about when GitHub does not answer.
const CATCH_UP_FOR: Duration = Duration::from_secs(60 * 60);
/// For how many repositories, so that a start does not keep the worker busy.
const CATCH_UP_MOST: usize = 200;
/// For how many more, that were out of reach when last heard of.
const PAUSED_MOST: usize = 100;
/// The longest that one list may take: a push can arrive just after it began.
const CATCH_UP_LIST: Duration = Duration::from_secs(10);
/// From one missed change request to the next. GitHub takes 500 new results
/// in an hour, and everyone waits when it has had enough.
const BETWEEN_FOUND: Duration = Duration::from_secs(8);

/// A change request that Rivet never heard of and that did not change for this
/// long was not missed just now: it was there before Rivet was. A repository
/// can have a thousand of them, so they go last.
const LONG_AGO: Duration = Duration::from_secs(60 * 60);

/// How many a start asks about, of one repository and of one installation: that
/// has some 5,000 requests an hour for everything. Each start begins with
/// another repository, and elsewhere in each: else the same ones are left out
/// every time.
const ASKED_OF_ONE: usize = 300;
const ASKED_OF_AN_INSTALLATION: usize = 1000;
/// And of all together: they are asked one at a time, with rests.
const ASKED_IN_A_START: usize = 5000;

/// Whether Rivet planned an event itself, to look for what it missed.
fn is_own(kind: &str) -> bool {
    [CATCH_UP, CATCH_UP_ASK, CATCH_UP_LATER].contains(&kind)
}

/// The body of a [`CATCH_UP`] event: to look for changes of a repository that
/// Rivet was never told about. With a change request in it, about that one.
#[derive(serde::Serialize, serde::Deserialize)]
struct CatchUp {
    repository: Named,
    installation: Numbered,
    /// To ask what became of this one: it was open, and is not on the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlisted: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<ChangeRequestState>,
}

/// As in GitHub's events, so that the repository waits its turn with them.
#[derive(serde::Serialize, serde::Deserialize)]
struct Named {
    full_name: String,
}

/// As there, for the same reason.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Numbered {
    id: u64,
}

/// GitHub does not send again what it could not deliver, as while Rivet
/// starts anew for a deploy. So every start has the worker look for itself,
/// a little later. Returns for how many repositories.
pub fn plan_catch_up(store: &Store, cfg: &WorkerConfig) -> Result<usize> {
    let now = (cfg.clock)();
    let mut planned = 0;
    cfg.beat(); // the queue may be long
    let waiting = store.waiting(CATCH_UP)?;
    let mut repos = Vec::new();
    for repo in some_of(store.repositories()?, CATCH_UP_MOST, now) {
        repos.extend(store.installation_for(&repo)?.map(|id| (repo, id)));
    }
    begin_elsewhere(&mut repos, now);
    // It may be over, and Rivet was not told (`see_if_back`). Mostly it isn't.
    repos.extend(some_of(store.paused_repositories()?, PAUSED_MOST, now));
    for (repo, id) in repos {
        let full_name = repo.full_name();
        let look =
            CatchUp { repository: Named { full_name }, installation: Numbered { id }, unlisted: None, change: None };
        let payload = serde_json::to_vec(&look)?;
        // A worker that starts over and over plans it once.
        if !waiting.contains(&payload) {
            let delivery_id = look_id(&repo, now);
            let ev = NewEvent {
                provider: Provider::Github,
                delivery_id: &delivery_id,
                kind: CATCH_UP,
                payload: &payload,
                received_at_ms: now,
            };
            store.append_event_for(&ev, now + ms(CATCH_UP_AFTER))?;
            planned += 1;
        }
    }
    Ok(planned)
}

/// Another one first with every second that a start is later.
fn begin_elsewhere<T>(all: &mut [T], started_at_ms: i64) {
    let second = usize::try_from(started_at_ms / 1000).unwrap_or(0);
    all.rotate_left(second % all.len().max(1));
}

/// `most` of them: the first three quarters, and of the rest others at each
/// start. Else the same ones are left out every time.
fn some_of<T>(mut all: Vec<T>, most: usize, started_at_ms: i64) -> Vec<T> {
    if all.len() > most {
        let mut rest = all.split_off(most - most / 4);
        begin_elsewhere(&mut rest, started_at_ms);
        all.extend(rest);
        all.truncate(most);
    }
    all
}

/// Every change request found gets an event of its own: with that, each has
/// its own time, attempts and place in the queue.
fn catch_up(store: &Store, forge: &dyn Forge, cfg: &WorkerConfig, ev: &ClaimedEvent) -> Result<String> {
    let CatchUp { repository, unlisted, change, .. } = serde_json::from_slice(&ev.payload)?;
    if let Some(found) = change {
        // It may have waited for hours, and been closed with nobody told.
        let now = match store.installation_for(&found.repo)? {
            Some(at) => {
                let id = store.provider_id(&found.repo)?;
                forge.change(at, &found.repo, id, found.number, CATCH_UP_LIST)
            }
            None => return Ok("nothing to catch up with: the App has left".into()),
        };
        let state = match now {
            // Not what the list said: the name may have another repository by now,
            // and nobody there may read about this one.
            Err(e) if outage_of(&e).is_none() => return Ok(format!("could not catch up: {e:#}")),
            now => now?,
        };
        cfg.shift.answered.store(true, Ordering::Relaxed);
        store.apply_change_request(&state, None, weight(&state))?;
        let current = store.change_request(&state.repo, state.number)?.unwrap_or(state);
        if current.status != ChangeRequestStatus::Open {
            return Ok(format!("#{} is {}", current.number, current.status.as_str()));
        }
        return Ok(format!("caught up: {}", analyse_within(store, forge, cfg, &current, &cfg.limits())?));
    }
    let repo = RepoKey::parse(&format!("github:{}", repository.full_name))?;
    let Some(installation) = store.installation_for(&repo)? else {
        return Ok("nothing to catch up with: the App has left".into());
    };
    let id = store.provider_id(&repo)?;
    let now = match unlisted {
        None => forge.open_changes(installation, &repo, id, CATCH_UP_LIST),
        Some(number) => forge.change(installation, &repo, id, number, CATCH_UP_LIST).map(|state| vec![state]),
    };
    let now = match now {
        // The App may have left without a word, too.
        Err(e) if outage_of(&e).is_none() => return Ok(format!("could not catch up: {e:#}")),
        now => now?,
    };
    cfg.shift.answered.store(true, Ordering::Relaxed);
    // What an earlier start found may still wait.
    let mut waiting = store.waiting(CATCH_UP)?;
    waiting.extend(store.waiting(CATCH_UP_ASK)?);
    waiting.extend(store.waiting(CATCH_UP_LATER)?);
    let plan = |kind: &str, what: &str, unlisted, change| {
        let repository = Named { full_name: repository.full_name.clone() };
        let next = CatchUp { repository, installation: Numbered { id: installation }, unlisted, change };
        let payload = serde_json::to_vec(&next)?;
        if !waiting.contains(&payload) {
            store.append_event(&NewEvent {
                provider: Provider::Github,
                delivery_id: &format!("catch-up:{repo}#{what}@{}", ev.seq),
                kind,
                payload: &payload,
                received_at_ms: ev.received_at_ms,
            })?;
        }
        anyhow::Ok(())
    };
    let mut missed = 0;
    for state in &now {
        if state.status != ChangeRequestStatus::Open {
            let done = store.apply_change_request(state, None, CLOSED)?;
            let newer = if done == ApplyOutcome::Applied { "" } else { ", but something newer is stored" };
            return Ok(format!("#{} is {}{newer}", state.number, state.status.as_str()));
        }
        let known = store.change_request(&repo, state.number)?;
        let old = known.is_none() && state.updated_at_ms + ms(LONG_AGO) < ev.received_at_ms;
        let same = known.is_some_and(|k| {
            let open = k.status == ChangeRequestStatus::Open; // or it was opened again since
            k.updated_at_ms > state.updated_at_ms
                || (open && k.head_sha == state.head_sha && k.base_ref == state.base_ref)
        });
        if same && store.passport(&repo, state.number, &state.head_sha)?.is_some() {
            continue;
        }
        let kind = if old { CATCH_UP_LATER } else { CATCH_UP };
        plan(kind, &state.number.to_string(), None, Some(state.clone()))?;
        missed += 1;
    }
    if unlisted.is_some() {
        return Ok(format!("still open, {missed} missed"));
    }
    let mut gone = not_listed(store, &repo, &now)?;
    let mut all_asked = lock(&cfg.shift.asked);
    let room = room_to_ask(&all_asked, installation);
    if gone.len() > room {
        begin_elsewhere(&mut gone, ev.received_at_ms);
        gone.truncate(room);
    }
    *all_asked.entry(installation).or_default() += gone.len();
    drop(all_asked);
    for number in &gone {
        plan(CATCH_UP_ASK, &format!("{number}?"), Some(*number), None)?;
    }
    let asks = if gone.is_empty() { String::new() } else { format!(", {} to ask about", gone.len()) };
    Ok(format!("{} open, {missed} missed{asks}", now.len()))
}

/// How many of its next repository may still be asked about for `installation`.
fn room_to_ask(asked: &HashMap<u64, usize>, installation: u64) -> usize {
    let of_all = ASKED_IN_A_START.saturating_sub(asked.values().sum());
    let own = asked.get(&installation).copied().unwrap_or(0);
    ASKED_OF_AN_INSTALLATION.saturating_sub(own).min(ASKED_OF_ONE).min(of_all)
}

/// In place of a delivery's number, for what GitHub says of one that is not
/// open any more: the last there is about it, also within the same second.
/// (One that is opened again within that second stays closed until its next
/// change.)
const CLOSED: i64 = i64::MAX;

/// What GitHub said of one, in place of a delivery's number.
fn weight(state: &ChangeRequestState) -> i64 {
    // 0: a webhook with the same timestamp wins the tie.
    if state.status == ChangeRequestStatus::Open { 0 } else { CLOSED }
}

/// The change requests stored as open that a list of the open ones lacks.
/// They may be closed, or the list was cut short: only GitHub knows.
fn not_listed(store: &Store, repo: &RepoKey, listed: &[ChangeRequestState]) -> Result<Vec<u64>> {
    let listed: HashSet<u64> = listed.iter().map(|c| c.number).collect();
    let open = store.open_change_requests(repo)?;
    Ok(open.into_iter().map(|c| c.number).filter(|n| !listed.contains(n)).collect())
}

/// Re-reads every open pull request from GitHub and applies any that are
/// newer than what is stored, then analyses heads without a passport. Asks
/// about each that is stored as open and that GitHub does not list.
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
    let id = store.provider_id(repo)?;
    let open = client.open_pull_requests(&token, repo, id)?;
    let (mut applied, mut analysed) = (0, 0);
    let mut catch_up = |state: &ChangeRequestState| -> Result<()> {
        if store.apply_change_request(state, Some(installation), weight(state))? == ApplyOutcome::Applied {
            applied += 1;
        }
        let current = store.change_request(repo, state.number)?.unwrap_or_else(|| state.clone());
        if current.status == ChangeRequestStatus::Open
            && store.passport(repo, current.number, &current.head_sha)?.is_none()
        {
            // Beside a running worker, one after the other.
            let mirrors = cfg.mirrors();
            let give_up = Instant::now() + cfg.lease;
            let _lock = mirrors
                .lock_in_turn(|| Instant::now() >= give_up)
                .context("the worker kept the mirrors busy for too long; try again")?;
            analyse(store, forge, cfg, &current)?;
            analysed += 1;
        }
        Ok(())
    };
    open.iter().try_for_each(&mut catch_up)?;
    let mut unanswered = String::new();
    for number in not_listed(store, repo, &open)? {
        match client.pull_request(installation, repo, id, number, cfg.work) {
            Ok(state) => catch_up(&state)?,
            // The others may be answered.
            Err(e) if e.outage().is_none() => unanswered += &format!(", #{number} left as it was: {e}"),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(format!("{} open, {applied} updated, {analysed} analysed{unanswered}", open.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_that_there_is_no_access_do_not_pile_up() {
        let shift = Shift::default();
        let last = 3 * NO_ACCESS_REMEMBERED as u64;
        (0..=last).for_each(|id| shift.has_no_access(Who::Installation(id), 5));
        assert!(lock(&shift.no_access).len() <= NO_ACCESS_REMEMBERED);
        assert!(shift.had_no_access(&[Who::Installation(last)], 5));
    }

    #[test]
    fn a_start_asks_about_so_many_of_each_and_of_all() {
        let mut asked = HashMap::new();
        assert_eq!(room_to_ask(&asked, 1), 300);
        asked.insert(1, 900);
        assert_eq!((room_to_ask(&asked, 1), room_to_ask(&asked, 2)), (100, 300));
        asked.extend((2..=4).map(|id| (id, 1000)));
        assert_eq!((room_to_ask(&asked, 4), room_to_ask(&asked, 5)), (0, 300));
        asked.insert(5, 900);
        assert_eq!((room_to_ask(&asked, 1), room_to_ask(&asked, 6)), (100, 200));
        asked.insert(6, 200);
        assert_eq!((room_to_ask(&asked, 1), room_to_ask(&asked, 7)), (0, 0));
    }

    /// The first ones at every start, and each of the others at one of them.
    #[test]
    fn a_start_takes_some_of_what_is_too_much() {
        let of = |n: usize, second: i64| some_of((0..n).collect(), 20, second * 1000);
        assert_eq!(of(20, 7), (0..20).collect::<Vec<_>>());
        let mut seen = HashSet::new();
        for second in 0..80 {
            let some = of(95, second);
            assert_eq!((some.len(), &some[..15]), (20, &(0..15).collect::<Vec<_>>()[..]));
            seen.extend(some);
        }
        assert_eq!(seen.len(), 95);
        assert_eq!(of(21, 3).iter().collect::<HashSet<_>>().len(), 20, "none twice");
    }

    #[test]
    fn a_pause_is_what_github_asks_or_grows() {
        let secs = |seconds, before, jitter| {
            pause_for(Outage { seconds, whose: Whose::Everyone }, before, jitter).as_secs_f64()
        };
        assert_eq!(secs(Some(900), 0, 0.0), 900.0);
        assert_eq!(secs(Some(900), 9, 1.0), 990.0, "never sooner than asked");
        assert_eq!(secs(Some(0), 0, 0.0), 1.0);
        assert_eq!(secs(Some(u64::MAX), 0, 0.0), 3900.0, "a wrong answer can't stop the worker for days");
        let grows: Vec<f64> = (0..10).map(|n| secs(None, n, 0.0)).collect();
        assert_eq!(grows, [5.0, 10.0, 20.0, 40.0, 80.0, 160.0, 300.0, 300.0, 300.0, 300.0]);
        assert_eq!(secs(None, u32::MAX, 0.0), 300.0);
        assert!((0..10_000).map(jitter).all(|j| (0.0..1.0).contains(&j)));
    }
}
