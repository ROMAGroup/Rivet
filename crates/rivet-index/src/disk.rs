//! Keeps the mirrors inside their share of the volume.
//!
//! What a pull request holds is up to its author, and the event queue is on
//! the same volume: a full disk stops intake for every repository. So one
//! fetch may write only so much, a mirror that grew too large starts over,
//! the mirrors used longest ago make room for others, and what is left of
//! the volume is kept free for the database. A mirror can always be fetched
//! again, so removing one costs time and nothing else.

use crate::git::{GitError, GitRepo, Result, out_of_memory};
use crate::mirror::FetchAuth;
use crate::process::Limits;
use rivet_core::repo::RepoKey;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const MIB: u64 = 1024 * 1024;

/// Below this a fetch is not started: it would most likely be cut short.
const LEAST_ROOM: u64 = 64 * MIB;

/// Endings of the lock files beside the mirrors' directory.
const IN_USE: &str = "lock";
const NEXT: &str = "next";
/// How often a lock is tried for. Those who only pass hold the one of the
/// next in line for far less.
const LOCK_POLL: Duration = Duration::from_millis(20);

/// Packs in one mirror before it starts over. Every fetch adds one, and each
/// makes finding an object slower.
const MAX_PACKS: usize = 500;

/// How the volume is shared out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskLimits {
    /// Most one fetch may write.
    pub fetch_bytes: u64,
    /// A mirror larger than this starts over at its next fetch.
    pub mirror_bytes: u64,
    /// All mirrors together, before a fetch.
    pub mirrors_bytes: u64,
    /// Kept free for the database: no fetch may use it.
    pub reserve_bytes: u64,
}

/// For the 3 GB volume of `docs/fly.md`. At worst the mirrors take
/// `mirrors_bytes + fetch_bytes`, 1.9 GiB.
impl Default for DiskLimits {
    fn default() -> Self {
        DiskLimits {
            fetch_bytes: 384 * MIB,
            mirror_bytes: 768 * MIB,
            mirrors_bytes: 1536 * MIB,
            reserve_bytes: 512 * MIB,
        }
    }
}

impl DiskLimits {
    /// Environment variables that change a limit, in MiB.
    pub const VARS: [&str; 4] =
        ["RIVET_MAX_FETCH_MB", "RIVET_MAX_MIRROR_MB", "RIVET_MAX_MIRRORS_MB", "RIVET_DISK_RESERVE_MB"];

    /// The defaults, changed by what `get` finds for [`DiskLimits::VARS`].
    /// A value that makes no sense is an error, never "no limit".
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> std::result::Result<DiskLimits, String> {
        let mut limits = DiskLimits::default();
        let fields =
            [&mut limits.fetch_bytes, &mut limits.mirror_bytes, &mut limits.mirrors_bytes, &mut limits.reserve_bytes];
        for (name, field) in Self::VARS.iter().zip(fields) {
            let Some(text) = get(name) else { continue };
            let mib: Option<u64> = text.trim().parse().ok().filter(|n| (1..=1 << 40).contains(n));
            *field = mib.ok_or_else(|| format!("{name} must be a whole number of MiB, 1 or more"))? * MIB;
        }
        if limits.fetch_bytes > limits.mirror_bytes || limits.mirror_bytes > limits.mirrors_bytes {
            return Err(format!(
                "{} may not be over {}, nor that over {}",
                Self::VARS[0],
                Self::VARS[1],
                Self::VARS[2]
            ));
        }
        Ok(limits)
    }
}

/// The mirrors under one directory. Only one process may use it at a time.
#[derive(Debug, Clone)]
pub struct Mirrors {
    root: PathBuf,
    limits: DiskLimits,
    free: fn(&Path) -> std::io::Result<u64>,
    git: Limits,
}

const NO_ROOM: &str = "to make room";

/// Holds the mirrors: see [`Mirrors::lock`].
#[derive(Debug)]
pub struct Lock(Option<std::fs::File>);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing is not enough: a process that is just being started holds
        // a copy of the file until it runs its own program.
        if let Some(Err(e)) = self.0.as_ref().map(std::fs::File::unlock) {
            tracing::warn!(error = %e, "could not unlock the mirrors");
        }
    }
}

/// A mirror's directory, size on disk and number of packs.
#[derive(Debug)]
struct Used {
    dir: PathBuf,
    bytes: u64,
    packs: usize,
    last_used: SystemTime,
}

impl Mirrors {
    /// The mirrors under `root`, which need not exist yet.
    pub fn new(root: &Path, limits: DiskLimits) -> Mirrors {
        Mirrors { root: root.to_path_buf(), limits, free: free_bytes, git: Limits::default() }
    }

    /// The same mirrors, with a deadline and a way to stop for their Git
    /// processes.
    pub fn with_git_limits(self, git: Limits) -> Mirrors {
        Mirrors { git, ..self }
    }

    /// Claims the mirrors for this process until the result is dropped.
    /// `None` while another uses them, or waits for them. An operator's
    /// `rivet reconcile` runs beside the worker, and neither may remove what
    /// the other reads.
    pub fn lock(&self) -> Option<Lock> {
        let _turn = self.try_lock(NEXT)?;
        self.try_lock(IN_USE)
    }

    /// As [`Mirrors::lock`], but waits. Whoever waits holds a second lock,
    /// that of the next in line, which all have to pass: so two processes
    /// that each use the mirrors again and again take turns, however short
    /// the time is that they are free. `None` once `give_up` says so.
    pub fn lock_in_turn(&self, mut give_up: impl FnMut() -> bool) -> Option<Lock> {
        let mut wait_for = |which| loop {
            if let Some(lock) = self.try_lock(which) {
                return Some(lock);
            }
            if give_up() {
                return None;
            }
            std::thread::sleep(LOCK_POLL);
        };
        let _turn = wait_for(NEXT)?;
        wait_for(IN_USE)
    }

    fn try_lock(&self, which: &str) -> Option<Lock> {
        let path = self.root.with_extension(which);
        let file = std::fs::create_dir_all(&self.root)
            .and_then(|()| std::fs::File::options().create(true).append(true).open(path));
        let locked = file.map(|f| (f.try_lock(), f));
        match locked {
            Ok((Ok(()), f)) => Some(Lock(Some(f))),
            Ok((Err(std::fs::TryLockError::WouldBlock), _)) => None,
            // No room for the file, or a file system without locks. Stopping
            // for that would stop Rivet, to guard against a rare command.
            Ok((Err(std::fs::TryLockError::Error(e)), _)) | Err(e) => {
                tracing::warn!(error = %e, "cannot lock the mirrors; going on without");
                Some(Lock(None))
            }
        }
    }

    fn dir(&self, repo: &RepoKey) -> PathBuf {
        self.root.join(repo.provider.as_str()).join(&repo.owner).join(&repo.name)
    }

    /// Removes a repository's mirror, if it has one: its name now stands for
    /// another. Whether it is gone.
    pub fn forget(&self, repo: &RepoKey) -> bool {
        let dir = self.dir(repo);
        !dir.exists()
            || self.remove(
                &Used { bytes: size(&dir), packs: 0, last_used: SystemTime::now(), dir },
                "its name now stands for another repository",
            )
    }

    /// Opens a repository's mirror, creating it when missing, and marks it
    /// as used now.
    pub fn open(&self, repo: &RepoKey) -> Result<GitRepo> {
        let dir = self.dir(repo);
        let mirror = GitRepo::open_or_init_bare(&dir)?.with_limits(self.git.clone());
        // The time on HEAD, which nothing else changes in a mirror. Setting
        // it takes no space. If it fails, the mirror only seems less used.
        let _ = std::fs::File::options()
            .append(true)
            .open(dir.join("HEAD"))
            .and_then(|f| f.set_modified(SystemTime::now()));
        Ok(mirror)
    }

    /// Fetches the given commits into a repository's mirror unless it has
    /// them, making room first. Returns the mirror.
    ///
    /// An error that [is final](GitError::is_final) stays; after [`GitError::NoSpace`], trying
    /// again later may work.
    pub fn fetch(&self, repo: &RepoKey, url: &str, commits: &[&str], auth: Option<&FetchAuth>) -> Result<GitRepo> {
        let mirror = match self.open(repo) {
            // Not even room for an empty one.
            Err(e) if e.is_no_space() => {
                self.make_room(&self.dir(repo))?;
                self.open(repo)?
            }
            opened => opened?,
        };
        if commits.iter().all(|c| mirror.has_commit(c)) {
            return Ok(mirror);
        }
        clean_unfinished(mirror.dir());
        let allowed = self.make_room(mirror.dir())?;
        // Opened again: it may have started over.
        let mirror = self.open(repo)?;
        let fetched = mirror.clone().with_max_file(allowed).fetch_commits(url, commits, auth);
        let Err(e) = fetched else { return Ok(mirror) };
        let cut = e.is_file_too_large() || largest_unfinished(mirror.dir()) >= allowed / 512 * 512;
        clean_unfinished(mirror.dir());
        Err(self.why_failed(e, cut, allowed))
    }

    /// What a failed fetch means. `cut`: it wrote as much as was `allowed`.
    fn why_failed(&self, e: GitError, cut: bool, allowed: u64) -> GitError {
        match (cut, allowed == self.limits.fetch_bytes) {
            // Millions of tiny objects do that, well within the size limit.
            _ if out_of_memory(&e) => GitError::TooMuchMemory,
            (true, true) => GitError::TooLarge { limit_bytes: allowed },
            (true, false) => GitError::NoSpace(format!("a fetch did not fit in the {} MiB left for it", allowed / MIB)),
            _ => e,
        }
    }

    /// Makes room for a fetch into the mirror at `own` and returns how much
    /// that fetch may write.
    fn make_room(&self, own: &Path) -> Result<u64> {
        std::fs::create_dir_all(&self.root)?;
        self.empty_trash();
        let l = &self.limits;
        let mut others = self.used();
        let at = others.iter().position(|m| m.dir == own);
        let mut mine = at.map(|i| others.remove(i));
        // First, so that a repository whose changes are huge pays for them
        // itself instead of pushing the others out.
        if mine.as_ref().is_some_and(|m| m.bytes > l.mirror_bytes || m.packs >= MAX_PACKS) {
            self.start_over(mine.take());
        }
        let own_bytes = mine.as_ref().map_or(0, |m| m.bytes);
        let mut total = others.iter().map(|m| m.bytes).sum::<u64>() + own_bytes;
        others.sort_by_key(|m| std::cmp::Reverse(m.last_used)); // oldest last
        let room = |free: u64| free.saturating_sub(l.reserve_bytes);
        while total > l.mirrors_bytes || room(self.free()?) < l.fetch_bytes {
            let Some(oldest) = others.pop() else { break };
            total -= oldest.bytes;
            self.remove(&oldest, NO_ROOM);
        }
        let least = LEAST_ROOM.min(l.fetch_bytes);
        if room(self.free()?) < least {
            self.start_over(mine.take());
        }
        let free = self.free()?;
        if room(free) < least {
            return Err(GitError::NoSpace(format!(
                "{} MiB are free, and {} MiB are kept for the database",
                free / MIB,
                l.reserve_bytes / MIB
            )));
        }
        Ok(room(free).min(l.fetch_bytes))
    }

    /// Removes mirrors, the ones used longest ago first, until the reserve
    /// is free again or none is left: for when the database has no room.
    /// Call it only while no mirror is in use. Returns how many went.
    pub fn free_reserve(&self) -> usize {
        let short = || self.free().is_ok_and(|free| free < self.limits.reserve_bytes);
        if !short() {
            return 0; // asked before every event, so this is all it costs
        }
        self.empty_trash();
        let mut mirrors = self.used();
        mirrors.sort_by_key(|m| std::cmp::Reverse(m.last_used));
        let mut removed = 0;
        while short() {
            let Some(oldest) = mirrors.pop() else { break };
            removed += usize::from(self.remove(&oldest, NO_ROOM));
        }
        removed
    }

    fn free(&self) -> Result<u64> {
        Ok((self.free)(&self.root)?)
    }

    fn start_over(&self, mirror: Option<Used>) {
        if let Some(m) = mirror {
            self.remove(&m, NO_ROOM);
        }
    }

    /// Moves a mirror out of the way, then deletes it: should Rivet stop in
    /// between, half a repository is never taken for a mirror.
    fn remove(&self, m: &Used, why: &str) -> bool {
        static N: AtomicU64 = AtomicU64::new(0);
        let name = format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let trash = self.trash().join(name);
        let gone = std::fs::create_dir_all(self.trash()).and_then(|()| std::fs::rename(&m.dir, &trash));
        // Without room for the trash directory, deleting in place is the
        // only way to get any. HEAD goes first: without it, it is no mirror.
        let gone = match gone {
            Ok(()) => std::fs::remove_dir_all(&trash),
            Err(_) => std::fs::remove_file(m.dir.join("HEAD")).and_then(|()| std::fs::remove_dir_all(&m.dir)),
        };
        let mirror = m.dir.strip_prefix(&self.root).unwrap_or(&m.dir).display();
        match gone {
            Ok(()) => tracing::info!(%mirror, mib = m.bytes / MIB, packs = m.packs, "removed a mirror: {why}"),
            Err(ref e) => tracing::warn!(%mirror, error = %e, "could not remove a mirror"),
        }
        gone.is_ok()
    }

    fn trash(&self) -> PathBuf {
        self.root.join(".trash")
    }

    fn empty_trash(&self) {
        if self.trash().exists()
            && let Err(e) = std::fs::remove_dir_all(self.trash())
        {
            tracing::warn!(error = %e, "could not empty the trash of old mirrors");
        }
    }

    /// Every mirror: `<provider>/<owner>/<name>` under the root.
    fn used(&self) -> Vec<Used> {
        let below = |dirs: Vec<PathBuf>| -> Vec<PathBuf> {
            dirs.iter().flat_map(|d| entries(d)).filter(is_dir).map(|e| e.path()).collect()
        };
        let trash = self.trash();
        let providers = below(vec![self.root.clone()]).into_iter().filter(|p| *p != trash).collect();
        below(below(providers))
            .into_iter()
            .map(|dir| {
                let head = std::fs::metadata(dir.join("HEAD")).and_then(|m| m.modified());
                let packs = entries(&dir.join("objects/pack"));
                Used {
                    bytes: size(&dir),
                    packs: packs.filter(|e| e.path().extension().is_some_and(|x| x == "pack")).count(),
                    last_used: head.unwrap_or(SystemTime::UNIX_EPOCH),
                    dir,
                }
            })
            .collect()
    }
}

fn entries(dir: &Path) -> impl Iterator<Item = std::fs::DirEntry> + use<> {
    std::fs::read_dir(dir).into_iter().flatten().flatten()
}

/// True for a directory itself, not for a link to one.
fn is_dir(e: &std::fs::DirEntry) -> bool {
    e.file_type().is_ok_and(|t| t.is_dir())
}

/// Bytes a directory takes, each file rounded up to a disk block.
fn size(dir: &Path) -> u64 {
    let (mut total, mut todo) = (0, vec![dir.to_path_buf()]);
    while let Some(d) = todo.pop() {
        for e in entries(&d) {
            total += e.metadata().map_or(0, |m| m.len()).next_multiple_of(4096);
            if is_dir(&e) {
                todo.push(e.path());
            }
        }
    }
    total
}

fn unfinished(dir: &Path) -> impl Iterator<Item = std::fs::DirEntry> + use<> {
    entries(&dir.join("objects/pack")).filter(|e| e.file_name().as_encoded_bytes().starts_with(b"tmp_"))
}

fn largest_unfinished(dir: &Path) -> u64 {
    unfinished(dir).filter_map(|e| Some(e.metadata().ok()?.len())).max().unwrap_or(0)
}

/// Deletes what a failed or stopped fetch leaves behind: packs cut short,
/// which Git never removes itself (`gc.auto` is off), and locks, which would
/// fail every later fetch of the same commit.
fn clean_unfinished(dir: &Path) {
    let locks = [dir.to_path_buf(), dir.join("refs/rivet/fetched")];
    let locks = locks.iter().flat_map(|d| entries(d)).filter(|e| e.path().extension().is_some_and(|x| x == "lock"));
    for e in unfinished(dir).chain(locks) {
        if let Err(err) = std::fs::remove_file(e.path()) {
            tracing::warn!(error = %err, "could not delete part of an unfinished fetch");
        }
    }
}

/// Bytes an ordinary user can still write on the volume holding `path`.
#[cfg(unix)]
pub fn free_bytes(path: &Path) -> std::io::Result<u64> {
    let v = rustix::fs::statvfs(path)?;
    Ok(v.f_bavail.saturating_mul(v.f_frsize))
}

/// Rivet is hosted on Linux; elsewhere it only runs on developers' disks.
#[cfg(not(unix))]
pub fn free_bytes(_: &Path) -> std::io::Result<u64> {
    Ok(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testrepo::TestRepo;
    use std::cell::Cell;

    /// Mirrors in a directory of their own, deleted on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("rivet-disk-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
        fn mirrors(&self, limits: DiskLimits) -> Mirrors {
            Mirrors { free: |_| Ok(u64::MAX), ..Mirrors::new(&self.0, limits) }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const ROOMY: DiskLimits =
        DiskLimits { fetch_bytes: MIB, mirror_bytes: 64 * MIB, mirrors_bytes: 64 * MIB, reserve_bytes: MIB };

    fn repo(name: &str) -> RepoKey {
        RepoKey::parse(&format!("github:roma/{name}")).unwrap()
    }

    /// Bytes that do not compress, different for every `seed`.
    fn noise(seed: u64, bytes: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        std::iter::repeat_with(|| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .take(bytes)
        .collect()
    }

    /// Commits `files` files of `bytes` bytes each that do not compress.
    fn big_commit(src: &TestRepo, seed: u64, files: u64, bytes: usize) -> String {
        for i in 0..files {
            std::fs::write(src.dir.join(format!("big{i}.bin")), noise(seed * 1000 + i, bytes)).unwrap();
        }
        src.commit(&[], "big")
    }

    fn url(src: &TestRepo) -> String {
        format!("file://{}", src.path().display())
    }

    fn kib(m: &GitRepo) -> u64 {
        size(m.dir()) / 1024
    }

    /// One big file, and many that each fit but not together: Git unpacks a
    /// small fetch into one file per object unless told not to.
    #[test]
    #[cfg(target_os = "linux")] // where Git's files are limited
    fn a_fetch_past_its_limit_is_final_and_leaves_nothing_behind() {
        let (src, dir) = (TestRepo::new("disk-large"), Dir::new("large"));
        let small = src.commit(&[("a.txt", "a")], "small");
        let one = big_commit(&src, 1, 1, 3_000_000);
        src.git(&["checkout", "-q", "-b", "many", &small]);
        let many = big_commit(&src, 2, 10, 300_000);
        let mirrors = dir.mirrors(ROOMY);
        for head in [&one, &many] {
            let e = mirrors.fetch(&repo("a"), &url(&src), &[&small, head], None).unwrap_err();
            assert!(matches!(e, GitError::TooLarge { limit_bytes: MIB }), "{e:?}");
            assert!(!e.is_no_space());
            assert!(kib(&mirrors.open(&repo("a")).unwrap()) < 200, "part of the fetch was kept");
        }
        let m = mirrors.fetch(&repo("a"), &url(&src), &[&small], None).unwrap();
        assert!(m.has_commit(&small), "a fetch that fits still works");
    }

    #[test]
    fn what_a_stopped_fetch_left_is_cleaned_before_the_next() {
        let (src, dir) = (TestRepo::new("disk-clean"), Dir::new("clean"));
        let head = src.commit(&[("a.txt", "a")], "a");
        let mirrors = dir.mirrors(ROOMY);
        let m = mirrors.open(&repo("a")).unwrap();
        let refs = m.dir().join("refs/rivet/fetched");
        std::fs::create_dir_all(&refs).unwrap();
        let left = [m.dir().join("objects/pack/tmp_pack_x"), refs.join(format!("{head}.lock"))];
        left.iter().for_each(|p| std::fs::write(p, "part").unwrap());
        mirrors.fetch(&repo("a"), &url(&src), &[&head], None).unwrap();
        assert!(left.iter().all(|p| !p.exists()));
    }

    #[test]
    fn a_fetch_that_needs_too_much_memory_is_final() {
        let said = "remote: Counting objects\nfatal: Out of memory, malloc failed (tried to allocate 9 bytes)";
        let e = GitError::Failed { args: "fetch".into(), stderr: said.into() };
        let e = Dir::new("memory").mirrors(ROOMY).why_failed(e, false, MIB);
        assert!(e.is_final(), "{e:?}");
        assert_eq!(e.to_string(), "more than the 256 MiB of memory that Git may use");
    }

    fn set_used(m: &Mirrors, name: &str, secs: u64) {
        let head = std::fs::File::options().append(true).open(m.dir(&repo(name)).join("HEAD")).unwrap();
        head.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
    }

    fn present(m: &Mirrors, names: &[&str]) -> Vec<String> {
        names.iter().filter(|n| m.dir(&repo(n)).join("HEAD").exists()).map(|n| n.to_string()).collect()
    }

    #[test]
    fn mirrors_used_longest_ago_make_room_and_the_one_in_use_stays() {
        let (src, dir) = (TestRepo::new("disk-lru"), Dir::new("lru"));
        let heads: Vec<String> = (1..=2).map(|i| big_commit(&src, i, 1, 700_000)).collect();
        let mirrors = dir.mirrors(DiskLimits { mirror_bytes: 2 * MIB, mirrors_bytes: 2 * MIB, ..ROOMY });
        for name in ["a", "b", "c"] {
            mirrors.fetch(&repo(name), &url(&src), &[&heads[0]], None).unwrap();
        }
        // The one about to be fetched into is the oldest, and must stay.
        for (name, secs) in [("a", 1), ("b", 3), ("c", 2)] {
            set_used(&mirrors, name, secs);
        }
        let m = mirrors.fetch(&repo("a"), &url(&src), &[&heads[1]], None).unwrap();
        assert!(m.has_commit(&heads[0]), "the mirror in use was started over");
        assert_eq!(present(&mirrors, &["a", "b", "c"]), ["a", "b"], "c was used longest ago");
        assert!(!dir.0.join(".trash").join("x").exists() && entries(&dir.0.join(".trash")).count() == 0);
        // Fetched again when it is needed.
        assert!(mirrors.fetch(&repo("c"), &url(&src), &[&heads[0]], None).unwrap().has_commit(&heads[0]));
    }

    #[test]
    fn a_mirror_that_grew_too_large_starts_over_before_others_go() {
        let (src, dir) = (TestRepo::new("disk-own"), Dir::new("own"));
        let base = src.commit(&[("a.txt", "a")], "base");
        let heads: Vec<String> = (1..=5).map(|i| big_commit(&src, i, 1, 700_000)).collect();
        let mirrors =
            dir.mirrors(DiskLimits { fetch_bytes: 4 * MIB, mirror_bytes: MIB, mirrors_bytes: 3 * MIB, ..ROOMY });
        mirrors.fetch(&repo("quiet"), &url(&src), &[&heads[0]], None).unwrap();
        set_used(&mirrors, "quiet", 1);
        for h in &heads {
            mirrors.fetch(&repo("noisy"), &url(&src), &[&base, h], None).unwrap();
            assert!(kib(&mirrors.open(&repo("noisy")).unwrap()) < 5 * 1024);
        }
        assert_eq!(present(&mirrors, &["quiet"]), ["quiet"], "one repository's changes pushed another out");
    }

    #[test]
    fn too_many_packs_start_over_too() {
        let (src, dir) = (TestRepo::new("disk-packs"), Dir::new("packs"));
        let head = src.commit(&[("a.txt", "a")], "a");
        let mirrors = dir.mirrors(ROOMY);
        let packs = mirrors.open(&repo("a")).unwrap().dir().join("objects/pack");
        (0..MAX_PACKS).for_each(|i| std::fs::write(packs.join(format!("pack-{i:040}.pack")), "").unwrap());
        mirrors.fetch(&repo("a"), &url(&src), &[&head], None).unwrap();
        assert_eq!(entries(&packs).filter(|e| e.path().extension().is_some_and(|x| x == "pack")).count(), 1);
    }

    thread_local! {
        /// What the stand-in for the volume says is free: this much, plus
        /// what the mirrors under the second value no longer take.
        static FREE: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    }

    fn stand_in(root: &Path) -> std::io::Result<u64> {
        let (free, full) = FREE.get();
        Ok(free + full.saturating_sub(size(root)))
    }

    #[test]
    fn the_reserve_for_the_database_is_never_fetched_into() {
        let (src, dir) = (TestRepo::new("disk-reserve"), Dir::new("reserve"));
        let head = big_commit(&src, 1, 1, 700_000);
        let limits = DiskLimits { reserve_bytes: 10 * MIB, ..ROOMY };
        let mirrors = Mirrors { free: stand_in, ..Mirrors::new(&dir.0, limits) };
        FREE.set((100 * MIB, 0));
        for name in ["a", "b"] {
            mirrors.fetch(&repo(name), &url(&src), &[&head], None).unwrap();
        }
        // Nothing to spare, and nothing to win back: wait.
        FREE.set((10 * MIB, 0));
        let e = mirrors.fetch(&repo("c"), &url(&src), &[&head], None).unwrap_err();
        assert!(matches!(e, GitError::NoSpace(_)) && e.is_no_space(), "{e:?}");
        // The others' space is enough once they are gone.
        FREE.set((100 * MIB, 0));
        for name in ["a", "b"] {
            mirrors.fetch(&repo(name), &url(&src), &[&head], None).unwrap();
        }
        FREE.set((10 * MIB, size(&dir.0)));
        mirrors.fetch(&repo("c"), &url(&src), &[&head], None).unwrap();
        assert_eq!(present(&mirrors, &["a", "b", "c"]), ["c"]);
        // And the database can have all of it.
        FREE.set((9 * MIB, size(&dir.0)));
        assert_eq!(mirrors.free_reserve(), 1);
        assert!(present(&mirrors, &["a", "b", "c"]).is_empty());
    }

    /// A fetch cut short by the free space, not by the limit, is not the
    /// change's fault.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_fetch_cut_by_the_free_space_is_not_final() {
        let (src, dir) = (TestRepo::new("disk-cut"), Dir::new("cut"));
        let head = big_commit(&src, 1, 1, 70_000_000);
        let limits = DiskLimits { fetch_bytes: 100 * MIB, mirror_bytes: 200 * MIB, mirrors_bytes: 200 * MIB, ..ROOMY };
        let mirrors = Mirrors { free: stand_in, ..Mirrors::new(&dir.0, limits) };
        FREE.set((MIB + LEAST_ROOM, 0));
        let e = mirrors.fetch(&repo("a"), &url(&src), &[&head], None).unwrap_err();
        assert!(matches!(e, GitError::NoSpace(_)), "{e:?}");
        FREE.set((200 * MIB, 0));
        mirrors.fetch(&repo("a"), &url(&src), &[&head], None).unwrap();
    }

    #[test]
    fn only_one_process_uses_the_mirrors() {
        let dir = Dir::new("lock");
        let (a, b) = (dir.mirrors(ROOMY), dir.mirrors(ROOMY));
        let held = a.lock().unwrap();
        assert!(b.lock().is_none());
        drop(held);
        assert!(b.lock().is_some());
    }

    /// One that is hardly ever done with the mirrors, and another that wants
    /// them once in a while: neither may be left waiting.
    #[test]
    fn two_that_want_the_mirrors_take_turns() {
        let dir = Dir::new("turns");
        let busy = dir.mirrors(ROOMY);
        let other = busy.clone();
        let held = busy.lock_in_turn(|| true).unwrap();
        let waits = std::thread::spawn(move || {
            let turns = (0..5).filter(|_| {
                let got = other.lock_in_turn(|| false);
                std::thread::sleep(Duration::from_millis(5));
                got.is_some()
            });
            turns.count()
        });
        let in_line = (0..5000).any(|_| {
            std::thread::sleep(Duration::from_millis(1));
            busy.try_lock(NEXT).is_none()
        });
        assert!(in_line);
        assert!(busy.lock_in_turn(|| true).is_none(), "gives up when told to");
        drop(held);
        // It is not free for a moment from here on, but for the change.
        let mut turns = 0;
        while !waits.is_finished() {
            let held = busy.lock_in_turn(|| false).unwrap();
            turns += 1;
            assert!(turns <= 100, "the other gets no turn");
            std::thread::sleep(Duration::from_millis(10));
            drop(held);
        }
        assert_eq!(waits.join().unwrap(), 5);
    }

    /// Once someone waits, nobody else gets in first, not even by trying at
    /// the very moment the mirrors are free.
    #[test]
    fn whoever_waits_is_next() {
        let dir = Dir::new("next");
        let m = dir.mirrors(ROOMY);
        let waiting = m.try_lock(NEXT).unwrap();
        assert!(m.lock().is_none());
        drop(waiting);
        assert!(m.lock().is_some());
    }

    #[test]
    fn limits_come_from_the_environment_and_must_make_sense() {
        let with = |set: &[(&str, &str)]| {
            DiskLimits::from_lookup(|k| set.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
        };
        assert_eq!(with(&[]), Ok(DiskLimits::default()));
        let got = with(&[("RIVET_MAX_FETCH_MB", "100"), ("RIVET_DISK_RESERVE_MB", " 7 ")]).unwrap();
        assert_eq!((got.fetch_bytes, got.reserve_bytes), (100 * MIB, 7 * MIB));
        for bad in ["", "0", "-1", "1.5", "none", "9999999999999", "18446744073709551615"] {
            for name in DiskLimits::VARS {
                assert!(with(&[(name, bad)]).is_err_and(|e| e.contains(name)), "{name}={bad:?}");
            }
        }
        assert!(with(&[("RIVET_MAX_FETCH_MB", "800")]).is_err(), "a fetch larger than a mirror may be");
        assert!(with(&[("RIVET_MAX_MIRRORS_MB", "700")]).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn free_space_is_read_from_the_volume() {
        assert!(free_bytes(&std::env::temp_dir()).unwrap() > 0);
        assert!(free_bytes(Path::new("/no/such/directory")).is_err());
    }
}
