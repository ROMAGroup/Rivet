//! Builds a [`ChangeGraph`] for a commit, reusing cached per-file analysis.
//!
//! Every analysable blob is looked up in the cache by its object id; only
//! misses are read from Git and analysed, in parallel. Indexing a commit
//! close to one already indexed therefore costs roughly the size of the
//! difference, not the size of the repository.

use crate::extract::{self, EXTRACTOR_VERSION, Extraction};
use crate::git::{GitError, GitRepo};
use crate::graph::{ChangeGraph, FileNode};
use crate::lang::{Language, is_test_path};
use crate::manifest::{self, MANIFEST_VERSION, Manifest, ManifestKind};
use rivet_core::cache::BlobCache;
use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

/// Limits for one indexing run.
#[derive(Debug, Clone)]
pub struct IndexOptions {
    /// Larger files are listed but not analysed (generated or vendored code).
    pub max_file_bytes: u64,
    /// Worker threads for analysis. 0 means one per available CPU.
    pub threads: usize,
}

impl Default for IndexOptions {
    fn default() -> Self {
        IndexOptions { max_file_bytes: 1024 * 1024, threads: 0 }
    }
}

/// What an indexing run did.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct IndexStats {
    /// Blobs in the tree.
    pub files: usize,
    /// Files analysed or taken from the cache.
    pub analysed: usize,
    /// Analyses served from the cache.
    pub cache_hits: usize,
    /// Analyses computed in this run.
    pub cache_misses: usize,
    /// Analysable files skipped for size or encoding.
    pub skipped: usize,
    /// Bytes read from Git.
    pub bytes_read: u64,
    /// Wall-clock time.
    pub duration_ms: u64,
}

/// Indexing failed.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    /// Reading Git failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The cache could not be read or written.
    #[error("analysis cache: {0}")]
    Cache(Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Analyzer {
    Extract(Language),
    Manifest(ManifestKind),
}

impl Analyzer {
    fn key(self) -> (String, u32) {
        match self {
            Analyzer::Extract(l) => (format!("extract:{}", l.as_str()), EXTRACTOR_VERSION),
            Analyzer::Manifest(k) => (format!("manifest:{k:?}").to_lowercase(), MANIFEST_VERSION),
        }
    }
}

enum Output {
    Extract(Extraction),
    Manifest(Manifest),
}

/// Indexes `commit` (already resolved to a full id) in `repo`.
pub fn index_commit<C: BlobCache>(
    repo: &GitRepo,
    commit: &str,
    cache: &C,
    opts: &IndexOptions,
) -> Result<(ChangeGraph, IndexStats), IndexError> {
    let started = Instant::now();
    let tree = repo.tree(commit)?;
    let mut stats = IndexStats { files: tree.len(), ..Default::default() };

    // Which analyses each blob needs.
    let mut wanted: HashMap<Analyzer, Vec<usize>> = HashMap::new();
    let mut skipped: HashMap<usize, String> = HashMap::new();
    for (i, e) in tree.iter().enumerate() {
        let jobs = [
            Language::from_path(&e.path).map(Analyzer::Extract),
            manifest::manifest_kind(&e.path).map(Analyzer::Manifest),
        ];
        for job in jobs.into_iter().flatten() {
            if e.size > opts.max_file_bytes {
                skipped.insert(i, format!("larger than {} bytes", opts.max_file_bytes));
                continue;
            }
            wanted.entry(job).or_default().push(i);
        }
    }

    // Cache lookups, then one batched read of every miss.
    let mut results: HashMap<(Analyzer, usize), Output> = HashMap::new();
    let mut misses: Vec<(Analyzer, usize)> = Vec::new();
    for (&an, idxs) in &wanted {
        let (name, version) = an.key();
        let ids: Vec<&str> = idxs.iter().map(|&i| tree[i].oid.as_str()).collect();
        let hits = cache.get_many(&name, version, &ids).map_err(|e| IndexError::Cache(Box::new(e)))?;
        for &i in idxs {
            match hits.get(&tree[i].oid).and_then(|b| decode(an, b)) {
                Some(out) => {
                    results.insert((an, i), out);
                    stats.cache_hits += 1;
                }
                None => misses.push((an, i)),
            }
        }
    }
    let mut need: Vec<&str> = misses.iter().map(|&(_, i)| tree[i].oid.as_str()).collect();
    need.sort_unstable();
    need.dedup();
    let blobs = repo.read_blobs(&need)?;
    stats.bytes_read = blobs.values().map(|b| b.len() as u64).sum();

    let computed = analyse_parallel(&misses, &tree, &blobs, opts.threads);
    let mut to_store: HashMap<Analyzer, Vec<(String, Vec<u8>)>> = HashMap::new();
    for ((an, i), out) in misses.iter().copied().zip(computed) {
        match out {
            Some(out) => {
                stats.cache_misses += 1;
                to_store.entry(an).or_default().push((tree[i].oid.clone(), encode(&out)));
                results.insert((an, i), out);
            }
            None => {
                skipped.insert(i, "not valid UTF-8".into());
            }
        }
    }
    for (an, entries) in &to_store {
        let (name, version) = an.key();
        let refs: Vec<(&str, &[u8])> = entries.iter().map(|(id, b)| (id.as_str(), b.as_slice())).collect();
        cache.put_many(&name, version, &refs).map_err(|e| IndexError::Cache(Box::new(e)))?;
    }

    let mut manifests: BTreeMap<String, Manifest> = BTreeMap::new();
    let mut files = Vec::with_capacity(tree.len());
    for (i, e) in tree.into_iter().enumerate() {
        let language = Language::from_path(&e.path);
        if let Some(k) = manifest::manifest_kind(&e.path)
            && let Some(Output::Manifest(m)) = results.remove(&(Analyzer::Manifest(k), i))
        {
            manifests.insert(e.path.clone(), m);
        }
        let analysis = language.and_then(|l| match results.remove(&(Analyzer::Extract(l), i)) {
            Some(Output::Extract(x)) => Some(x),
            _ => None,
        });
        if analysis.is_some() {
            stats.analysed += 1;
        }
        let skip = if language.is_some() { skipped.remove(&i) } else { None };
        if skip.is_some() {
            stats.skipped += 1;
        }
        let is_test = is_test_path(&e.path);
        files.push(FileNode { path: e.path, oid: e.oid, language, module: 0, is_test, analysis, skipped: skip });
    }
    let graph = ChangeGraph::build(commit, files, &manifests);
    stats.duration_ms = started.elapsed().as_millis() as u64;
    tracing::debug!(
        commit,
        files = stats.files,
        hits = stats.cache_hits,
        misses = stats.cache_misses,
        ms = stats.duration_ms,
        "indexed"
    );
    Ok((graph, stats))
}

fn analyse_one(an: Analyzer, bytes: &[u8]) -> Option<Output> {
    let src = std::str::from_utf8(bytes).ok()?;
    Some(match an {
        Analyzer::Extract(l) => Output::Extract(extract::extract(l, src)),
        Analyzer::Manifest(k) => Output::Manifest(manifest::parse(k, src)),
    })
}

fn analyse_parallel(
    jobs: &[(Analyzer, usize)],
    tree: &[crate::git::TreeEntry],
    blobs: &HashMap<String, Vec<u8>>,
    threads: usize,
) -> Vec<Option<Output>> {
    let run = |&(an, i): &(Analyzer, usize)| blobs.get(&tree[i].oid).and_then(|b| analyse_one(an, b));
    let threads =
        if threads == 0 { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) } else { threads };
    if threads <= 1 || jobs.len() < 64 {
        return jobs.iter().map(run).collect();
    }
    let chunk = jobs.len().div_ceil(threads);
    std::thread::scope(|s| {
        let handles: Vec<_> =
            jobs.chunks(chunk).map(|c| s.spawn(move || c.iter().map(run).collect::<Vec<_>>())).collect();
        // A panicking extractor is a bug; surface it rather than hide it.
        handles.into_iter().flat_map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
    })
}

fn encode(out: &Output) -> Vec<u8> {
    let r = match out {
        Output::Extract(x) => serde_json::to_vec(x),
        Output::Manifest(m) => serde_json::to_vec(m),
    };
    // Serializing these plain structs cannot fail.
    r.unwrap_or_default()
}

fn decode(an: Analyzer, bytes: &[u8]) -> Option<Output> {
    match an {
        Analyzer::Extract(_) => serde_json::from_slice(bytes).ok().map(Output::Extract),
        Analyzer::Manifest(_) => serde_json::from_slice(bytes).ok().map(Output::Manifest),
    }
}
