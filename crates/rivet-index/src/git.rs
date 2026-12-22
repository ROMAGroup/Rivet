//! Reading repositories through the `git` command line.
//!
//! Every call uses NUL-separated output (`-z`) so any file name parses,
//! forces the options it depends on (`--no-ext-diff`, fixed prefixes) so a
//! user's Git config cannot change the output, and validates revisions so
//! they can never be read as options.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// A repository on disk (working copy or bare).
#[derive(Debug, Clone)]
pub struct GitRepo {
    dir: PathBuf,
}

impl GitRepo {
    /// Uses the repository at `dir`. Nothing is checked until first use.
    pub fn new(dir: &Path) -> GitRepo {
        GitRepo { dir: dir.to_path_buf() }
    }

    /// The repository directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.dir)
            .args(["-c", "core.quotepath=off", "-c", "diff.noprefix=false", "-c", "color.ui=never"])
            .args(["-c", NO_REPO_ATTRIBUTES])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        cmd
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.command().args(args).stdin(Stdio::null()).output()?;
        if !out.status.success() {
            return Err(GitError::Failed {
                args: args.join(" "),
                stderr: String::from_utf8_lossy(&out.stderr).trim().chars().take(500).collect(),
            });
        }
        Ok(out.stdout)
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
        check_rev(commit)?;
        let out = self.run(&["ls-tree", "-r", "-z", "--long", "--full-tree", "--end-of-options", commit])?;
        let mut entries = Vec::new();
        for rec in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let rec = String::from_utf8_lossy(rec);
            let (meta, path) = rec.split_once('\t').ok_or_else(|| GitError::Parse(rec.to_string()))?;
            let mut parts = meta.split_whitespace();
            let (mode, kind, oid, size) = (parts.next(), parts.next(), parts.next(), parts.next());
            if kind != Some("blob") || mode == Some("120000") {
                continue;
            }
            let (Some(oid), Some(size)) = (oid, size.and_then(|s| s.parse().ok())) else {
                return Err(GitError::Parse(rec.to_string()));
            };
            entries.push(TreeEntry { path: path.to_string(), oid: oid.to_string(), size });
        }
        Ok(entries)
    }

    /// Reads blobs by id with one `git cat-file --batch` process.
    pub fn read_blobs(&self, oids: &[&str]) -> Result<HashMap<String, Vec<u8>>> {
        let mut out = HashMap::with_capacity(oids.len());
        if oids.is_empty() {
            return Ok(out);
        }
        if let Some(bad) = oids.iter().find(|o| !rivet_core::event::is_object_id(o)) {
            return Err(GitError::BadRevision(bad.to_string()));
        }
        let mut child = self
            .command()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or_else(|| GitError::Parse("no stdin".into()))?;
        let input: Vec<u8> = oids.iter().flat_map(|o| format!("{o}\n").into_bytes()).collect();
        // Write from another thread so a full stdout pipe cannot deadlock us.
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let mut reader = BufReader::new(child.stdout.take().ok_or_else(|| GitError::Parse("no stdout".into()))?);
        let mut header = String::new();
        for _ in oids {
            header.clear();
            reader.read_line(&mut header)?;
            let fields: Vec<&str> = header.split_whitespace().collect();
            match fields.as_slice() {
                [oid, "blob", size] => {
                    let size: usize = size.parse().map_err(|_| GitError::Parse(header.clone()))?;
                    let mut buf = vec![0; size + 1]; // content plus trailing newline
                    reader.read_exact(&mut buf)?;
                    buf.pop();
                    out.insert(oid.to_string(), buf);
                }
                [_, "missing"] => {}
                [_, _, size] => {
                    let size: u64 = size.parse().map_err(|_| GitError::Parse(header.clone()))?;
                    std::io::copy(&mut (&mut reader).take(size + 1), &mut std::io::sink())?;
                }
                _ => return Err(GitError::Parse(header.clone())),
            }
        }
        writer.join().map_err(|_| GitError::Parse("writer thread panicked".into()))??;
        child.wait()?;
        Ok(out)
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
