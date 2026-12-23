//! Reading repositories through the `git` command line.
//!
//! Every call uses NUL-separated output (`-z`) so any file name parses,
//! forces the options it depends on (`--no-ext-diff`, fixed prefixes) so a
//! user's Git config cannot change the output, and validates revisions so
//! they can never be read as options.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use thiserror::Error;

/// A Git failure.
#[derive(Debug, Error)]
pub enum GitError {
    /// `git` could not be started.
    #[error("could not run git: {0}; is Git installed and on PATH?")]
    Spawn(#[from] std::io::Error),
    /// `git` exited with an error.
    #[error("git {args} failed: {stderr}")]
    Failed {
        /// Arguments, for the operator.
        args: String,
        /// Git's message.
        stderr: String,
    },
    /// The revision text is not allowed.
    #[error("revision {0:?} is not valid")]
    BadRevision(String),
    /// Git printed something this code does not understand.
    #[error("unexpected git output: {0}")]
    Parse(String),
    /// What a fetch would write is over the limit for one fetch. Trying
    /// again would end the same.
    #[error("more than the {} MiB that one fetch may write", limit_bytes / (1024 * 1024))]
    TooLarge {
        /// The limit, in bytes.
        limit_bytes: u64,
    },
    /// Git needed more memory than it may use. Trying again would end the
    /// same.
    #[error("more than the {} MiB of memory that Git may use", GIT_MEMORY_KIB / 1024)]
    TooMuchMemory,
    /// The volume has too little room. Trying again later may work.
    #[error("not enough disk space: {0}")]
    NoSpace(String),
}

impl GitError {
    /// True when the disk had no room: nothing is wrong with what was asked.
    pub fn is_no_space(&self) -> bool {
        match self {
            GitError::NoSpace(_) => true,
            GitError::Spawn(e) => e.kind() == std::io::ErrorKind::StorageFull,
            GitError::Failed { .. } => self.said("no space left on device"),
            _ => false,
        }
    }

    /// True when the same request can never work: it is over a limit.
    pub fn is_final(&self) -> bool {
        matches!(self, GitError::TooLarge { .. } | GitError::TooMuchMemory)
    }

    /// True when Git's own message (not one passed on from the server)
    /// contains `what`, in any case.
    fn said(&self, what: &str) -> bool {
        let GitError::Failed { stderr, .. } = self else { return false };
        stderr.lines().any(|l| !l.starts_with("remote:") && l.to_ascii_lowercase().contains(what))
    }

    /// True when a write went over the size Git's files may have.
    pub(crate) fn is_file_too_large(&self) -> bool {
        self.said("file too large")
    }
}

/// Result alias.
pub type Result<T> = std::result::Result<T, GitError>;

/// One file in a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Repository-relative path, `/`-separated.
    pub path: String,
    /// Blob id.
    pub oid: String,
    /// Size in bytes.
    pub size: u64,
}

/// Reads `.gitattributes` from Git's empty tree instead of the working copy:
/// the author of a change must not decide how it is compared (`-diff` shows
/// a file as having no changed lines).
const NO_REPO_ATTRIBUTES: &str = "attr.tree=4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Most memory one Git process may allocate, in KiB. What Git needs depends
/// on the repository, and the Machine also has to answer webhooks: past this
/// Git fails and says so, instead of the system stopping Rivet.
const GIT_MEMORY_KIB: u32 = 256 * 1024;

/// Git output read from one command before the rest is left unread. Smaller
/// in this crate's own unit tests, which have to go past it.
pub(crate) const MAX_OUTPUT: u64 = if cfg!(test) { 2 * 1024 * 1024 } else { 64 * 1024 * 1024 };

/// Files kept from one tree, besides the ones asked for by name.
pub const MAX_TREE_FILES: usize = 40_000;
/// Bytes of paths kept from one tree, besides the ones asked for by name.
pub const MAX_TREE_PATH_BYTES: usize = 4 * 1024 * 1024;
/// Longest path kept.
pub const MAX_PATH_BYTES: usize = 1000;
/// Said of a list of files that ends early, so that any file can be missing.
pub const LIST_CUT: &str = "the list of files was too long to read to its end";

/// A repository on disk (working copy or bare).
#[derive(Debug, Clone)]
pub struct GitRepo {
    dir: PathBuf,
    max_file_bytes: Option<u64>,
}

impl GitRepo {
    /// Uses the repository at `dir`. Nothing is checked until first use.
    pub fn new(dir: &Path) -> GitRepo {
        GitRepo { dir: dir.to_path_buf(), max_file_bytes: None }
    }

    /// The same repository, where no file Git writes may grow past `bytes`
    /// (Linux). A fetch writes one pack, so this bounds what it can add.
    pub fn with_max_file(self, bytes: u64) -> GitRepo {
        GitRepo { max_file_bytes: Some(bytes), ..self }
    }

    /// The repository directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn command(&self) -> Command {
        let mut cmd = if cfg!(target_os = "linux") {
            // POSIX counts file sizes in blocks of 512 bytes. With the signal
            // ignored, a write over the limit fails and Git says so. Should
            // the limit not take, nothing runs.
            let files = self
                .max_file_bytes
                .map_or(String::new(), |max| format!("trap '' XFSZ; ulimit -f {} || exit 126; ", max / 512));
            let mut sh = Command::new("sh");
            sh.args(["-c", &format!("ulimit -d {GIT_MEMORY_KIB} 2>/dev/null; {files}exec git \"$@\""), "git"]);
            sh
        } else {
            Command::new("git")
        };
        cmd.arg("-C")
            .arg(&self.dir)
            .args(["-c", "core.quotepath=off", "-c", "diff.noprefix=false", "-c", "color.ui=never"])
            .args(["-c", NO_REPO_ATTRIBUTES])
            // Larger files are streamed, and compared as binary: Rivet reads
            // none of them. The default cache for deltas is 96 MB.
            .args(["-c", "core.bigFileThreshold=1m", "-c", "core.deltaBaseCacheLimit=16m"])
            // What went wrong is read from Git's messages.
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        cmd
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.stream(args, |out| {
            let mut buf = Vec::new();
            out.take(64 * 1024).read_to_end(&mut buf)?;
            Ok(buf)
        })
    }

    /// Runs Git and gives `read` its output as it arrives. When `read`
    /// leaves some of it, Git is stopped, and that is not a failure.
    pub(crate) fn stream<T>(&self, args: &[&str], read: impl FnOnce(&mut dyn BufRead) -> Result<T>) -> Result<T> {
        let mut cmd = self.command();
        cmd.args(args);
        stream(cmd, &args.join(" "), read)
    }

    /// Resolves a revision to a full commit id.
    pub fn resolve_commit(&self, rev: &str) -> Result<String> {
        check_rev(rev)?;
        let spec = format!("{rev}^{{commit}}");
        let out = self.run(&["rev-parse", "--verify", "--quiet", "--end-of-options", &spec])?;
        let oid = String::from_utf8_lossy(&out).trim().to_string();
        if rivet_core::event::is_object_id(&oid) { Ok(oid) } else { Err(GitError::Parse(oid)) }
    }

    /// True when the commit is present locally.
    pub fn has_commit(&self, oid: &str) -> bool {
        rivet_core::event::is_object_id(oid) && self.resolve_commit(oid).is_ok()
    }

    /// Every blob in a commit's tree, recursively. Submodules and symlinks
    /// are left out: they have no content to analyse.
    pub fn tree(&self, commit: &str) -> Result<Vec<TreeEntry>> {
        Ok(self.tree_with(commit, &HashSet::new())?.0)
    }

    /// As [`GitRepo::tree`], with what was left out when the tree is larger
    /// than Rivet keeps. The paths in `first` are kept whatever the size.
    pub(crate) fn tree_with(&self, commit: &str, first: &HashSet<&str>) -> Result<(Vec<TreeEntry>, Option<String>)> {
        check_rev(commit)?;
        let args = ["ls-tree", "-r", "-z", "--long", "--full-tree", "--end-of-options", commit];
        self.stream(&args, |out| {
            let mut out = out.take(MAX_OUTPUT);
            let mut entries: Vec<TreeEntry> = Vec::new();
            let (mut others, mut path_bytes, mut left_out) = (0, 0, 0usize);
            let mut rec = Vec::new();
            // Mode, type, id and size take under 100 bytes.
            while let Some(whole) = read_record(&mut out, 0, MAX_PATH_BYTES + 100, &mut rec)? {
                if out.limit() == 0 {
                    break; // cut in the middle of a record
                }
                let rec = String::from_utf8_lossy(&rec);
                let (meta, path) = rec.split_once('\t').ok_or_else(|| GitError::Parse(rec.to_string()))?;
                let mut parts = meta.split_whitespace();
                let (mode, kind, oid, size) = (parts.next(), parts.next(), parts.next(), parts.next());
                if kind != Some("blob") || mode == Some("120000") {
                    continue;
                }
                let (Some(oid), Some(size)) = (oid, size.and_then(|s| s.parse().ok())) else {
                    return Err(GitError::Parse(rec.to_string()));
                };
                if !first.contains(path) {
                    let fits = others < MAX_TREE_FILES && path_bytes + path.len() <= MAX_TREE_PATH_BYTES;
                    if !whole || path.len() > MAX_PATH_BYTES || !fits {
                        left_out += 1;
                        continue;
                    }
                    others += 1;
                    path_bytes += path.len();
                }
                entries.push(TreeEntry { path: path.to_string(), oid: oid.to_string(), size });
            }
            let cut = if out.limit() == 0 {
                Some(LIST_CUT.to_string())
            } else {
                (left_out > 0)
                    .then(|| format!("{left_out} file(s) were left out: more files, or longer paths, than Rivet keeps"))
            };
            Ok((entries, cut))
        })
    }

    /// Reads blobs by id with one `git cat-file --batch` process.
    pub fn read_blobs(&self, oids: &[&str]) -> Result<HashMap<String, Vec<u8>>> {
        let mut out = HashMap::with_capacity(oids.len());
        if !oids.is_empty() {
            let mut reader = self.blob_reader()?;
            for some in oids.chunks(BlobReader::AT_ONCE) {
                out.extend(reader.read(some)?);
            }
        }
        Ok(out)
    }

    /// Starts a `git cat-file --batch` that blobs can be asked from.
    pub(crate) fn blob_reader(&self) -> Result<BlobReader> {
        let mut cmd = self.command();
        cmd.args(["cat-file", "--batch"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| GitError::Parse("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| GitError::Parse("no stdout".into()))?;
        Ok(BlobReader { child, stdin, stdout: BufReader::new(stdout) })
    }
}

/// A running `git cat-file --batch`.
pub(crate) struct BlobReader {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl BlobReader {
    /// Blobs asked for in one go. Their ids fit in a pipe, so writing them
    /// can't block while Git waits for its output to be read.
    pub(crate) const AT_ONCE: usize = 64;

    /// Reads up to [`BlobReader::AT_ONCE`] blobs. Missing ones, and objects
    /// that aren't blobs, are left out.
    pub(crate) fn read(&mut self, oids: &[&str]) -> Result<HashMap<String, Vec<u8>>> {
        if let Some(bad) = oids.iter().find(|o| !rivet_core::event::is_object_id(o)) {
            return Err(GitError::BadRevision(bad.to_string()));
        }
        let input: Vec<u8> = oids.iter().flat_map(|o| format!("{o}\n").into_bytes()).collect();
        self.stdin.write_all(&input)?;
        let mut out = HashMap::with_capacity(oids.len());
        let mut header = String::new();
        for _ in oids {
            header.clear();
            self.stdout.read_line(&mut header)?;
            let fields: Vec<&str> = header.split_whitespace().collect();
            match fields.as_slice() {
                [oid, "blob", size] => {
                    let size: usize = size.parse().map_err(|_| GitError::Parse(header.clone()))?;
                    let mut buf = vec![0; size + 1]; // content plus trailing newline
                    self.stdout.read_exact(&mut buf)?;
                    buf.pop();
                    out.insert(oid.to_string(), buf);
                }
                [_, "missing"] => {}
                [_, _, size] => {
                    let size: u64 = size.parse().map_err(|_| GitError::Parse(header.clone()))?;
                    std::io::copy(&mut (&mut self.stdout).take(size + 1), &mut std::io::sink())?;
                }
                _ => return Err(GitError::Parse(header.clone())),
            }
        }
        Ok(out)
    }
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs `cmd` as [`GitRepo::stream`] does; `args` names it in an error.
pub(crate) fn stream<T>(mut cmd: Command, args: &str, read: impl FnOnce(&mut dyn BufRead) -> Result<T>) -> Result<T> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (Some(stdout), Some(mut stderr)) = (stdout, stderr) else { return Err(GitError::Parse("no output".into())) };
    // Read on another thread, so a full pipe can't block Git; only the
    // start is kept.
    let messages = std::thread::spawn(move || {
        let mut kept = Vec::new();
        let _ = (&mut stderr).take(4096).read_to_end(&mut kept);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        kept
    });
    let mut out = BufReader::new(stdout);
    let got = read(&mut out);
    let stopped = got.is_err() || !out.fill_buf().map_or(true, <[u8]>::is_empty);
    drop(out);
    if stopped {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let stderr = messages.join().unwrap_or_default();
    if !stopped && !status.success() {
        return Err(GitError::Failed {
            args: args.to_string(),
            stderr: String::from_utf8_lossy(&stderr).trim().chars().take(500).collect(),
        });
    }
    got
}

/// True when Git failed for want of memory. Trying again would end the same.
pub(crate) fn out_of_memory(e: &GitError) -> bool {
    e.said("out of memory") || e.said("cannot allocate memory")
}

/// Reads up to `end` (not included) into `rec`, keeping at most `max` bytes
/// of it. Returns whether that was all of it, or `None` when there is no
/// more input.
pub(crate) fn read_record(from: &mut dyn BufRead, end: u8, max: usize, rec: &mut Vec<u8>) -> Result<Option<bool>> {
    rec.clear();
    let (mut any, mut whole) = (false, true);
    loop {
        let buf = from.fill_buf()?;
        if buf.is_empty() {
            return Ok(any.then_some(whole));
        }
        any = true;
        let at = buf.iter().position(|b| *b == end);
        let part = &buf[..at.unwrap_or(buf.len())];
        let keep = part.len().min(max - rec.len());
        rec.extend_from_slice(&part[..keep]);
        whole &= keep == part.len();
        let used = part.len() + usize::from(at.is_some());
        from.consume(used);
        if at.is_some() {
            return Ok(Some(whole));
        }
    }
}

/// Rejects revision text that could be read as an option or a range.
pub fn check_rev(rev: &str) -> Result<()> {
    let ok = !rev.is_empty()
        && rev.len() <= 255
        && !rev.starts_with('-')
        && !rev.contains("..")
        && !rev.bytes().any(|b| b.is_ascii_control() || b == b' ' || b == b':');
    if ok { Ok(()) } else { Err(GitError::BadRevision(rev.to_string())) }
}

#[cfg(any(test, feature = "testing"))]
pub mod testrepo {
    //! Builds throwaway repositories for tests. Other Rivet crates use it
    //! through the `testing` feature.
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// A temporary repository, deleted on drop.
    pub struct TestRepo {
        /// Its directory.
        pub dir: PathBuf,
    }

    impl TestRepo {
        /// An empty repository with a fixed identity and dates.
        pub fn new(tag: &str) -> TestRepo {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("rivet-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let repo = TestRepo { dir };
            repo.git(&["init", "-q", "-b", "main"]);
            repo
        }

        /// Runs git in the repository and returns stdout.
        pub fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.dir)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }

        /// Writes files (path, content) and commits them; returns the commit id.
        pub fn commit(&self, files: &[(&str, &str)], message: &str) -> String {
            for (path, content) in files {
                let p = self.dir.join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, content).unwrap();
            }
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--allow-empty", "-m", message]);
            self.git(&["rev-parse", "HEAD"])
        }

        /// Removes a file and commits.
        pub fn remove(&self, path: &str, message: &str) -> String {
            self.git(&["rm", "-q", path]);
            self.git(&["commit", "-q", "-m", message]);
            self.git(&["rev-parse", "HEAD"])
        }

        /// Path of the repository.
        pub fn path(&self) -> &Path {
            &self.dir
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testrepo::TestRepo;
    use super::*;

    #[test]
    fn reads_trees_and_blobs_with_odd_names() {
        let t = TestRepo::new("git");
        let head = t.commit(&[("src/a b.rs", "fn a() {}\n"), ("tab\tname.py", "x = 1\n"), ("empty.txt", "")], "init");
        let git = GitRepo::new(t.path());
        assert_eq!(git.resolve_commit("HEAD").unwrap(), head);
        let tree = git.tree(&head).unwrap();
        let paths: Vec<&str> = tree.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["empty.txt", "src/a b.rs", "tab\tname.py"]);
        let oids: Vec<&str> = tree.iter().map(|e| e.oid.as_str()).collect();
        let blobs = git.read_blobs(&oids).unwrap();
        assert_eq!(blobs[&tree[1].oid], b"fn a() {}\n");
        assert_eq!(blobs[&tree[0].oid], b"");
    }

    #[test]
    fn revisions_cannot_become_options() {
        let t = TestRepo::new("git-rev");
        t.commit(&[("a", "1")], "init");
        let git = GitRepo::new(t.path());
        for bad in ["--output=/tmp/x", "HEAD..HEAD", "", "a b", "HEAD:a"] {
            assert!(matches!(git.resolve_commit(bad), Err(GitError::BadRevision(_))), "{bad:?}");
        }
        assert!(git.read_blobs(&["--batch-all-objects"]).is_err());
        assert!(!git.has_commit(&"0".repeat(40)));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn git_runs_with_limited_memory() {
        let t = TestRepo::new("git-limit");
        let out = GitRepo::new(t.path()).run(&["-c", "alias.limit=!ulimit -d", "limit"]).unwrap();
        assert_eq!(String::from_utf8(out).unwrap().trim(), GIT_MEMORY_KIB.to_string());
    }

    #[test]
    fn what_the_server_says_is_not_taken_for_gits_own_trouble() {
        let failed = |stderr: &str| GitError::Failed { args: "fetch".into(), stderr: stderr.into() };
        assert!(out_of_memory(&failed("x\nfatal: Out of memory, malloc failed (tried to allocate 9 bytes)")));
        assert!(!out_of_memory(&failed("remote: fatal: Out of memory, malloc failed\nfatal: early EOF")));
        assert!(failed("fatal: write error: No space left on device").is_no_space());
        assert!(!failed("remote: No space left on device").is_no_space());
    }

    #[test]
    fn records_are_kept_only_up_to_their_limit() {
        let mut from = BufReader::with_capacity(4, &b"abcdefgh\0ij\0\0last"[..]);
        let mut rec = Vec::new();
        let mut got = Vec::new();
        while let Some(whole) = read_record(&mut from, 0, 5, &mut rec).unwrap() {
            got.push((String::from_utf8(rec.clone()).unwrap(), whole));
        }
        let want = [("abcde", false), ("ij", true), ("", true), ("last", true)];
        assert_eq!(got, want.map(|(s, w)| (s.to_string(), w)));
    }

    /// Few objects, but a hundred million paths: neither the listing nor the
    /// comparison may follow them to the end.
    #[test]
    #[cfg(target_os = "linux")] // where Git's memory is limited
    fn a_tree_that_repeats_itself_is_not_read_to_its_end() {
        let t = TestRepo::new("git-deep");
        let base = t.commit(&[("d0/a.rs", "fn a() {}\n"), ("z.rs", "")], "base");
        for _ in 0..8 {
            let tree = t.git(&["rev-parse", "HEAD^{tree}"]);
            let list: String = (0..10).map(|i| format!("040000 tree {tree}\td{i}\n")).collect();
            let next = mktree(&t, &list);
            let commit = t.git(&["commit-tree", &next, "-p", "HEAD", "-m", "level"]);
            t.git(&["update-ref", "HEAD", &commit]);
        }
        let head = t.git(&["rev-parse", "HEAD"]);
        let git = GitRepo::new(t.path());
        let (files, cut) = git.tree_with(&head, &HashSet::new()).unwrap();
        assert!(files.len() <= MAX_TREE_FILES);
        assert!(cut.is_some_and(|c| c.contains("too long to read")));
        let (changed, cut) = git.diff_with_cut(&base, &head).unwrap();
        assert!(changed.is_empty());
        assert!(cut.is_some_and(|c| c.contains("too large for Git")));
    }

    fn mktree(t: &TestRepo, list: &str) -> String {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(t.path())
            .arg("mktree")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(list.as_bytes()).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
    }

    #[test]
    fn tree_leaves_out_symlinks_and_submodules() {
        let repo = TestRepo::new("tree-kinds");
        let first = repo.commit(&[("a.txt", "a")], "one");
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", repo.dir.join("link")).unwrap();
        repo.git(&["add", "-A"]);
        repo.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{first},sub")]);
        repo.git(&["commit", "-q", "-m", "two"]);
        let head = repo.git(&["rev-parse", "HEAD"]);
        let paths: Vec<String> = GitRepo::new(repo.path()).tree(&head).unwrap().into_iter().map(|e| e.path).collect();
        assert_eq!(paths, vec!["a.txt"]);
    }
}
