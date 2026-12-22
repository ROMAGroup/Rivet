//! Local analysis of a repository on disk: index a commit, or compute a
//! passport between two revisions. No GitHub access needed.

use anyhow::Result;
use rivet_core::cache::{BlobCache, MemoryCache};
use rivet_core::passport::{ChangePassport, PassportStats};
use rivet_core::repo::RepoKey;
use rivet_index::git::GitRepo;
use rivet_index::{Comparison, IndexOptions, IndexStats, index_commit};
use rivet_passport::{PassportInput, PassportOptions, compute};
use std::path::Path;

/// Summary of an indexed commit.
#[derive(Debug, serde::Serialize)]
pub struct IndexSummary {
    /// Commit id.
    pub commit: String,
    /// Run statistics.
    pub stats: IndexStats,
    /// Modules found.
    pub modules: usize,
    /// Resolved file-to-file dependencies.
    pub edges: usize,
    /// Imports of packages outside the repository.
    pub external_imports: usize,
    /// Imports that did not resolve.
    pub unresolved_imports: usize,
    /// Test files.
    pub test_files: usize,
    /// Up to 20 unresolved imports, as `path:line spec`.
    pub unresolved_samples: Vec<String>,
}

fn with_cache<T>(db: Option<&Path>, f: impl FnOnce(&dyn CacheRef) -> Result<T>) -> Result<T> {
    match db {
        Some(path) => f(&rivet_store::Store::open(path)?),
        None => f(&MemoryCache::default()),
    }
}

/// Object-safe view of a cache for the two concrete types used here.
pub trait CacheRef {
    /// Indexes with this cache.
    fn index(
        &self,
        repo: &GitRepo,
        commit: &str,
        opts: &IndexOptions,
    ) -> Result<(rivet_index::ChangeGraph, IndexStats)>;
    /// Compares two commits with this cache.
    fn compare(&self, repo: &GitRepo, base: &str, head: &str, opts: &IndexOptions) -> Result<Comparison>;
}

impl<C: BlobCache> CacheRef for C {
    fn index(
        &self,
        repo: &GitRepo,
        commit: &str,
        opts: &IndexOptions,
    ) -> Result<(rivet_index::ChangeGraph, IndexStats)> {
        Ok(index_commit(repo, commit, self, opts)?)
    }
    fn compare(&self, repo: &GitRepo, base: &str, head: &str, opts: &IndexOptions) -> Result<Comparison> {
        Ok(rivet_index::compare(repo, base, head, self, opts)?)
    }
}

/// Indexes one revision.
pub fn index(repo_dir: &Path, rev: &str, db: Option<&Path>) -> Result<IndexSummary> {
    let repo = GitRepo::new(repo_dir);
    let commit = repo.resolve_commit(rev)?;
    with_cache(db, |c| {
        let (g, stats) = c.index(&repo, &commit, &IndexOptions::default())?;
        Ok(IndexSummary {
            commit,
            stats,
            modules: g.modules.len(),
            edges: g.edges.len(),
            external_imports: g.external.len(),
            unresolved_imports: g.unresolved.len(),
            test_files: g.files.iter().filter(|f| f.is_test).count(),
            unresolved_samples: g
                .unresolved
                .iter()
                .take(std::env::var("RIVET_SAMPLES").ok().and_then(|v| v.parse().ok()).unwrap_or(20))
                .map(|u| format!("{}:{} {}", g.files[u.file].path, u.line, u.spec))
                .collect(),
        })
    })
}

/// Computes a passport from `base` (compared at its merge base with
/// `head`) to `head`.
pub fn passport(repo_dir: &Path, base: &str, head: &str, db: Option<&Path>) -> Result<ChangePassport> {
    let repo = GitRepo::new(repo_dir);
    let base = repo.resolve_commit(base)?;
    let head = repo.resolve_commit(head)?;
    let base = repo.merge_base(&base, &head)?.unwrap_or(base);
    let key = RepoKey::parse("github:local/repository")?;
    with_cache(db, |c| {
        let started = std::time::Instant::now();
        let Comparison { base: bg, head: hg, diff, stats } =
            c.compare(&repo, &base, &head, &IndexOptions::default())?;
        let input = PassportInput {
            repo: &key,
            number: None,
            base: &bg,
            head: &hg,
            diff: &diff,
            open_changes: &[],
            stats: PassportStats {
                files_indexed: u32::try_from(stats.files).unwrap_or(u32::MAX),
                cache_hits: u32::try_from(stats.cache_hits).unwrap_or(u32::MAX),
                cache_misses: u32::try_from(stats.cache_misses).unwrap_or(u32::MAX),
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                totals: Default::default(), // counted by compute
            },
        };
        Ok(compute(&input, &PassportOptions::default()))
    })
}
