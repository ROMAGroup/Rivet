//! Builds a [`ChangeGraph`] for a commit, reusing cached per-file analysis.
//!
//! Every analysable blob is looked up in the cache by its object id; only
//! misses are read from Git and analysed, in parallel. Indexing a commit
//! close to one already indexed therefore costs roughly the size of the
//! difference, not the size of the repository.
//!
//! What a commit holds is up to its author, so everything kept is counted
//! against a budget. Changed files are read first; a file that no longer
//! fits stays in the graph as not analysed, with the reason.

use crate::diff::FileDiff;
use crate::extract::{self, EXTRACTOR_VERSION, Extraction};
use crate::git::{BlobReader, GitError, GitRepo, TreeEntry};
use crate::graph::{ChangeGraph, FileNode};
use crate::lang::{Language, is_test_path, may_hold_jsx};
use crate::manifest::{self, MANIFEST_VERSION, Manifest, ManifestKind};
use rivet_core::cache::BlobCache;
use rivet_core::passport::ChangeKind;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

/// Limits for one indexing run.
#[derive(Debug, Clone)]
pub struct IndexOptions {
    /// Larger files are listed but not analysed (generated or vendored code).
    pub max_file_bytes: u64,
    /// Worker threads for analysis. 0 means one per available CPU.
    pub threads: usize,
    /// Source read for one commit, in bytes, cached or not.
    pub max_source_bytes: u64,
    /// Memory for the symbols and imports kept of one commit, in bytes.
    pub max_facts_bytes: usize,
}

/// Source analysed at a time: only this much is in memory at once.
const BATCH_BYTES: u64 = 1024 * 1024;

impl Default for IndexOptions {
    fn default() -> Self {
        IndexOptions {
            max_file_bytes: 1024 * 1024,
            threads: 0,
            max_source_bytes: 32 * 1024 * 1024,
            max_facts_bytes: 24 * 1024 * 1024,
        }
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
    /// Analysable files skipped for size, encoding or the commit's budget.
    pub skipped: usize,
    /// Bytes of source analysed or taken from the cache.
    pub source_bytes: u64,
    /// About how much memory the kept symbols and imports take.
    pub facts_bytes: usize,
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
    /// With whether the file may hold JSX: the same bytes can read differently.
    Extract(Language, bool),
    Manifest(ManifestKind),
}

impl Analyzer {
    fn key(self) -> (String, u32) {
        match self {
            Analyzer::Extract(l, jsx) => {
                (format!("extract:{}{}", l.as_str(), if jsx { ":jsx" } else { "" }), EXTRACTOR_VERSION)
            }
            Analyzer::Manifest(k) => (format!("manifest:{k:?}").to_lowercase(), MANIFEST_VERSION),
        }
    }
}

enum Output {
    Extract(Extraction),
    Manifest(Manifest),
}

/// Two commits and what changed between them.
#[derive(Debug)]
pub struct Comparison {
    /// Graph of the base commit.
    pub base: ChangeGraph,
    /// Graph of the head commit.
    pub head: ChangeGraph,
    /// Files changed from base to head.
    pub diff: Vec<FileDiff>,
    /// What indexing the head did.
    pub stats: IndexStats,
}

/// Indexes `base` and `head` (full ids), reading the files that changed
/// between them first.
pub fn compare<C: BlobCache>(
    repo: &GitRepo,
    base: &str,
    head: &str,
    cache: &C,
    opts: &IndexOptions,
) -> Result<Comparison, IndexError> {
    let (diff, cut) = repo.diff_with_cut(base, head)?;
    let known = || diff.iter().filter(|d| d.unread != Some(crate::diff::LONG_PATH));
    let before =
        known().filter(|d| d.kind != ChangeKind::Added).map(|d| d.old_path.as_ref().unwrap_or(&d.path).as_str());
    let after = known().filter(|d| d.kind != ChangeKind::Deleted).map(|d| d.path.as_str());
    let (base, _) = index_first(repo, base, &before.collect(), cache, opts)?;
    let (mut head, stats) = index_first(repo, head, &after.collect(), cache, opts)?;
    head.left_out.extend(cut);
    Ok(Comparison { base, head, diff, stats })
}

/// Indexes `commit` (already resolved to a full id) in `repo`.
pub fn index_commit<C: BlobCache>(
    repo: &GitRepo,
    commit: &str,
    cache: &C,
    opts: &IndexOptions,
) -> Result<(ChangeGraph, IndexStats), IndexError> {
    index_first(repo, commit, &HashSet::new(), cache, opts)
}

fn index_first<C: BlobCache>(
    repo: &GitRepo,
    commit: &str,
    first: &HashSet<&str>,
    cache: &C,
    opts: &IndexOptions,
) -> Result<(ChangeGraph, IndexStats), IndexError> {
    let started = Instant::now();
    let (tree, tree_cut) = repo.tree_with(commit, first)?;
    let mut stats = IndexStats { files: tree.len(), ..Default::default() };

    // What to read, in order: changed files, then manifests (they decide
    // what imports mean), then the rest by path. A path is one or the other.
    let mut jobs: Vec<(Analyzer, usize)> = Vec::new();
    let mut skipped: HashMap<usize, String> = HashMap::new();
    for (i, e) in tree.iter().enumerate() {
        let extract = Language::from_path(&e.path).map(|l| Analyzer::Extract(l, may_hold_jsx(&e.path)));
        let Some(job) = extract.or(manifest::manifest_kind(&e.path).map(Analyzer::Manifest)) else { continue };
        if e.size > opts.max_file_bytes {
            skipped.insert(i, format!("larger than {} bytes", opts.max_file_bytes));
        } else {
            jobs.push((job, i));
        }
    }
    jobs.sort_by_key(|&(an, i)| (!first.contains(tree[i].path.as_str()), matches!(an, Analyzer::Extract(..)), i));
    // By size and not by what is cached, so the answer is always the same.
    jobs.retain(|&(_, i)| {
        let fits = stats.source_bytes + tree[i].size <= opts.max_source_bytes;
        if fits {
            stats.source_bytes += tree[i].size;
        } else {
            skipped.insert(i, format!("the commit has more than {} bytes of code", opts.max_source_bytes));
        }
        fits
    });

    let mut results: HashMap<usize, Output> = HashMap::new();
    let mut blobs: Option<BlobReader> = None;
    let mut rest = jobs.as_slice();
    while !rest.is_empty() {
        // Git's own deadline covers only the time it runs.
        if repo.limits().is_over() {
            return Err(GitError::TimedOut(format!("and the analysis of {commit}")).into());
        }
        let mut bytes = 0;
        let n = rest.iter().take(BlobReader::AT_ONCE).take_while(|&&(_, i)| {
            bytes += tree[i].size;
            bytes <= BATCH_BYTES
        });
        let (batch, later) = rest.split_at(n.count().max(1));
        rest = later;
        for (i, out) in analyse_batch(repo, cache, &mut blobs, batch, &tree, opts.threads, &mut stats)? {
            let why = match out {
                None => "not valid UTF-8".to_string(),
                Some(Output::Extract(x)) if x.too_large => {
                    "it holds more or longer names and imports than Rivet keeps for one file".to_string()
                }
                Some(mut out) => {
                    let mut cost = 0;
                    if let Output::Extract(x) = &mut out {
                        cost = x.cost();
                        x.symbols.shrink_to_fit();
                        x.imports.shrink_to_fit();
                    }
                    if stats.facts_bytes + cost <= opts.max_facts_bytes {
                        stats.facts_bytes += cost;
                        results.insert(i, out);
                        continue;
                    }
                    "the commit holds more names and imports than Rivet keeps".to_string()
                }
            };
            skipped.insert(i, why);
        }
    }
    drop(blobs);

    let mut manifests: BTreeMap<String, Manifest> = BTreeMap::new();
    let mut files = Vec::with_capacity(tree.len());
    for (i, e) in tree.into_iter().enumerate() {
        let language = Language::from_path(&e.path);
        let analysis = match results.remove(&i) {
            Some(Output::Manifest(m)) => {
                manifests.insert(e.path.clone(), m);
                None
            }
            Some(Output::Extract(x)) => Some(x),
            None => None,
        };
        if analysis.is_some() {
            stats.analysed += 1;
        }
        let skip = skipped.remove(&i);
        if skip.is_some() {
            stats.skipped += 1;
        }
        let is_test = is_test_path(&e.path);
        files.push(FileNode { path: e.path, oid: e.oid, language, module: 0, is_test, analysis, skipped: skip });
    }
    let mut graph = ChangeGraph::build(commit, files, &manifests);
    graph.left_out.extend(tree_cut);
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

/// Analyses one batch: from the cache, or read from Git and then cached.
fn analyse_batch<C: BlobCache>(
    repo: &GitRepo,
    cache: &C,
    blobs: &mut Option<BlobReader>,
    batch: &[(Analyzer, usize)],
    tree: &[TreeEntry],
    threads: usize,
    stats: &mut IndexStats,
) -> Result<Vec<(usize, Option<Output>)>, IndexError> {
    let mut by_analyzer: HashMap<Analyzer, Vec<usize>> = HashMap::new();
    for &(an, i) in batch {
        by_analyzer.entry(an).or_default().push(i);
    }
    let mut found: HashMap<usize, Option<Output>> = HashMap::new();
    let mut misses: Vec<(Analyzer, usize)> = Vec::new();
    for (&an, idxs) in &by_analyzer {
        let (name, version) = an.key();
        let ids: Vec<&str> = idxs.iter().map(|&i| tree[i].oid.as_str()).collect();
        let hits = cache.get_many(&name, version, &ids).map_err(|e| IndexError::Cache(Box::new(e)))?;
        for &i in idxs {
            match hits.get(&tree[i].oid).and_then(|b| decode(an, b)) {
                Some(out) => {
                    found.insert(i, Some(out));
                    stats.cache_hits += 1;
                }
                None => misses.push((an, i)),
            }
        }
    }
    if !misses.is_empty() {
        let mut need: Vec<&str> = misses.iter().map(|&(_, i)| tree[i].oid.as_str()).collect();
        need.sort_unstable();
        need.dedup();
        let reader = match blobs {
            Some(r) => r,
            None => blobs.insert(repo.blob_reader()?),
        };
        let contents = reader.read(&need)?;
        stats.bytes_read += contents.values().map(|b| b.len() as u64).sum::<u64>();
        let computed = analyse_parallel(&misses, tree, &contents, threads);
        let mut to_store: HashMap<Analyzer, Vec<(&str, Vec<u8>)>> = HashMap::new();
        for ((an, i), out) in misses.into_iter().zip(computed) {
            if let Some(out) = &out {
                stats.cache_misses += 1;
                to_store.entry(an).or_default().push((&tree[i].oid, encode(out)));
            }
            found.insert(i, out);
        }
        for (an, entries) in &to_store {
            let (name, version) = an.key();
            let refs: Vec<(&str, &[u8])> = entries.iter().map(|(id, b)| (*id, b.as_slice())).collect();
            cache.put_many(&name, version, &refs).map_err(|e| IndexError::Cache(Box::new(e)))?;
        }
    }
    // In the order asked for: it decides what the budget is spent on.
    Ok(batch.iter().filter_map(|&(_, i)| found.remove(&i).map(|out| (i, out))).collect())
}

fn analyse_one(an: Analyzer, bytes: &[u8]) -> Option<Output> {
    let src = std::str::from_utf8(bytes).ok()?;
    Some(match an {
        Analyzer::Extract(l, jsx) => Output::Extract(extract::extract_file(l, jsx, src)),
        Analyzer::Manifest(k) => Output::Manifest(manifest::parse(k, src)),
    })
}

fn analyse_parallel(
    jobs: &[(Analyzer, usize)],
    tree: &[TreeEntry],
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
        Analyzer::Extract(..) => serde_json::from_slice(bytes).ok().map(Output::Extract),
        Analyzer::Manifest(_) => serde_json::from_slice(bytes).ok().map(Output::Manifest),
    }
}
