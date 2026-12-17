//! What changed between two commits: paths from `--name-status -z`, line
//! ranges from a zero-context unified diff with the same options. The two
//! outputs list files in the same order, so sections are matched by
//! position and the unified diff's quoted path headers are never parsed.

use crate::git::{GitError, GitRepo, Result, check_rev};
use rivet_core::passport::ChangeKind;

/// A range of changed lines. Lengths can be 0 (pure insertion/deletion).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk {
    /// First line on the base side (1-based).
    pub old_start: u32,
    /// Lines removed.
    pub old_len: u32,
    /// First line on the head side.
    pub new_start: u32,
    /// Lines added.
    pub new_len: u32,
}

/// One changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Path at head, or at base for a deletion.
    pub path: String,
    /// Previous path for renames and copies.
    pub old_path: Option<String>,
    /// How it changed.
    pub kind: ChangeKind,
    /// Changed line ranges. Empty for binary files and pure renames.
    pub hunks: Vec<Hunk>,
    /// Git saw binary content.
    pub binary: bool,
}

impl FileDiff {
    /// Lines added.
    pub fn added(&self) -> u32 {
        self.hunks.iter().map(|h| h.new_len).sum()
    }
    /// Lines removed.
    pub fn removed(&self) -> u32 {
        self.hunks.iter().map(|h| h.old_len).sum()
    }
}

const DIFF_OPTS: &[&str] = &["--no-ext-diff", "--no-textconv", "-M", "--ignore-submodules=all"];

impl GitRepo {
    /// Files changed from `base` to `head`, with line ranges.
    pub fn diff(&self, base: &str, head: &str) -> Result<Vec<FileDiff>> {
        check_rev(base)?;
        check_rev(head)?;
        let mut args = vec!["diff"];
        args.extend_from_slice(DIFF_OPTS);
        args.extend_from_slice(&["-z", "--name-status", "--end-of-options", base, head]);
        let names = self.run(&args)?;
        let mut files = parse_name_status(&names)?;
        let mut args = vec!["diff"];
        args.extend_from_slice(DIFF_OPTS);
        args.extend_from_slice(&["-U0", "--src-prefix=a/", "--dst-prefix=b/", "--end-of-options", base, head]);
        let patch = self.run(&args)?;
        attach_sections(&mut files, parse_sections(&patch))?;
        Ok(files)
    }
}

/// Gives each name-status entry its patch sections, in order. A type change
/// (file to symlink or back) is one entry but two sections in a row: the
/// old blob deleted, the new one added. Every other entry is one section.
/// A count that doesn't add up is an error, never a silent mismatch.
fn attach_sections(files: &mut [FileDiff], sections: Vec<(Vec<Hunk>, bool)>) -> Result<()> {
    let parts = |f: &FileDiff| if f.kind == ChangeKind::TypeChanged { 2 } else { 1 };
    let expected: usize = files.iter().map(parts).sum();
    if sections.len() != expected {
        return Err(GitError::Parse(format!(
            "name-status listed {} files ({expected} sections expected) but the patch has {} sections",
            files.len(),
            sections.len()
        )));
    }
    let mut sections = sections.into_iter();
    for file in files.iter_mut() {
        for (hunks, binary) in sections.by_ref().take(parts(file)) {
            file.hunks.extend(hunks);
            file.binary |= binary;
        }
    }
    Ok(())
}

fn parse_name_status(out: &[u8]) -> Result<Vec<FileDiff>> {
    let fields: Vec<String> =
        out.split(|b| *b == 0).filter(|f| !f.is_empty()).map(|f| String::from_utf8_lossy(f).into_owned()).collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let status = &fields[i];
        let take =
            |n: usize| fields.get(i + n).cloned().ok_or_else(|| GitError::Parse(format!("truncated after {status}")));
        let (kind, path, old_path, used) = match status.chars().next() {
            Some('A') => (ChangeKind::Added, take(1)?, None, 2),
            Some('M') => (ChangeKind::Modified, take(1)?, None, 2),
            Some('D') => (ChangeKind::Deleted, take(1)?, None, 2),
            Some('T') => (ChangeKind::TypeChanged, take(1)?, None, 2),
            Some('R') => (ChangeKind::Renamed, take(2)?, Some(take(1)?), 3),
            Some('C') => (ChangeKind::Copied, take(2)?, Some(take(1)?), 3),
            _ => return Err(GitError::Parse(format!("unknown diff status {status:?}"))),
        };
        files.push(FileDiff { path, old_path, kind, hunks: vec![], binary: false });
        i += used;
    }
    Ok(files)
}

fn parse_sections(patch: &[u8]) -> Vec<(Vec<Hunk>, bool)> {
    let mut out: Vec<(Vec<Hunk>, bool)> = Vec::new();
    for line in patch.split(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            out.push((vec![], false));
            continue;
        }
        let Some((hunks, binary)) = out.last_mut() else { continue };
        if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
            *binary = true;
        } else if line.starts_with(b"@@ ")
            && let Some(h) = parse_hunk_header(&String::from_utf8_lossy(line))
        {
            hunks.push(h);
        }
    }
    out
}

/// `@@ -12,3 +12,0 @@ fn x` -> Hunk. A missing length means 1.
fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let mut parts = line.split(' ');
    parts.next()?; // @@
    let range = |s: &str, sign: char| -> Option<(u32, u32)> {
        let s = s.strip_prefix(sign)?;
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let (old_start, old_len) = range(parts.next()?, '-')?;
    let (new_start, new_len) = range(parts.next()?, '+')?;
    Some(Hunk { old_start, old_len, new_start, new_len })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testrepo::TestRepo;

    #[test]
    fn hunk_headers() {
        assert_eq!(
            parse_hunk_header("@@ -3 +3,2 @@ fn x"),
            Some(Hunk { old_start: 3, old_len: 1, new_start: 3, new_len: 2 })
        );
        assert_eq!(
            parse_hunk_header("@@ -0,0 +1,5 @@"),
            Some(Hunk { old_start: 0, old_len: 0, new_start: 1, new_len: 5 })
        );
        assert_eq!(parse_hunk_header("@@ junk"), None);
    }

    #[test]
    fn every_change_kind() {
        let t = TestRepo::new("diff");
        let body: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let base = t.commit(
            &[("keep.rs", "a\nb\nc\nd\n"), ("gone.rs", "x\n"), ("move me.rs", &body), ("img.bin", "\0\x01\x02")],
            "base",
        );
        t.remove("gone.rs", "rm");
        t.git(&["mv", "move me.rs", "moved\tnow.rs"]);
        let head = t.commit(&[("keep.rs", "a\nB\nc\nd\nnew\n"), ("new.py", "x = 1\n"), ("img.bin", "\0\x03")], "head");
        let diff = GitRepo::new(t.path()).diff(&base, &head).unwrap();
        let summary: Vec<(&str, ChangeKind, u32, u32, bool)> =
            diff.iter().map(|f| (f.path.as_str(), f.kind, f.added(), f.removed(), f.binary)).collect();
        assert_eq!(
            summary,
            [
                ("gone.rs", ChangeKind::Deleted, 0, 1, false),
                ("img.bin", ChangeKind::Modified, 0, 0, true),
                ("keep.rs", ChangeKind::Modified, 2, 1, false),
                ("moved\tnow.rs", ChangeKind::Renamed, 0, 0, false),
                ("new.py", ChangeKind::Added, 1, 0, false),
            ]
        );
        assert_eq!(diff[3].old_path.as_deref(), Some("move me.rs"));
        let keep = &diff[2].hunks;
        assert_eq!(keep[0], Hunk { old_start: 2, old_len: 1, new_start: 2, new_len: 1 });
        assert_eq!(keep[1], Hunk { old_start: 4, old_len: 0, new_start: 5, new_len: 1 });
    }

    fn file(kind: ChangeKind) -> FileDiff {
        FileDiff { path: "a".into(), old_path: None, kind, hunks: vec![], binary: false }
    }

    #[test]
    fn section_count_mismatch_is_an_error() {
        let one = || (vec![Hunk { old_start: 1, old_len: 1, new_start: 1, new_len: 1 }], false);
        let mut files = vec![file(ChangeKind::Modified), file(ChangeKind::Modified)];
        assert!(attach_sections(&mut files, vec![one()]).is_err());
        assert!(attach_sections(&mut files, vec![one(), one(), one()]).is_err());
        let mut files = vec![file(ChangeKind::TypeChanged)];
        assert!(attach_sections(&mut files, vec![one()]).is_err());
        assert!(attach_sections(&mut files, vec![one(), (vec![], true)]).is_ok());
        assert_eq!(files[0].hunks.len(), 1);
        assert!(files[0].binary);
    }

    /// Repository config is under the PR author's control, so a diff
    /// driver or textconv in it must never shape what Rivet reads, and a
    /// submodule pointer has no content to analyse. Pinned here because a
    /// git wrapper that already overrides these settings would hide their
    /// loss from the behaviour test below.
    #[test]
    fn diff_options_disable_drivers_and_submodules() {
        for opt in ["--no-ext-diff", "--no-textconv", "--ignore-submodules=all"] {
            assert!(DIFF_OPTS.contains(&opt), "{opt} missing");
        }
    }

    #[test]
    fn diff_ignores_external_diff_and_textconv() {
        let repo = TestRepo::new("diff-drivers");
        repo.git(&["config", "diff.external", "false"]);
        repo.git(&["config", "diff.same.textconv", "sh -c 'echo same' textconv"]);
        let base = repo.commit(&[(".gitattributes", "*.txt diff=same\n"), ("a.txt", "one\n")], "one");
        let head = repo.commit(&[("a.txt", "two\n")], "two");
        let files = GitRepo::new(repo.path()).diff(&base, &head).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].added(), files[0].removed()), (1, 1), "textconv or an external diff was used");
    }

    #[test]
    fn diff_leaves_out_submodule_pointer_changes() {
        let repo = TestRepo::new("diff-submodule");
        let base = repo.commit(&[("a.txt", "one\n")], "one");
        let gitlink = |oid: &str| repo.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{oid},sub")]);
        gitlink(&base);
        repo.git(&["commit", "-q", "-m", "add submodule"]);
        let with_sub = repo.git(&["rev-parse", "HEAD"]);
        gitlink(&"1".repeat(40));
        repo.git(&["commit", "-q", "-m", "move submodule"]);
        let moved = repo.git(&["rev-parse", "HEAD"]);
        let files = GitRepo::new(repo.path()).diff(&with_sub, &moved).unwrap();
        assert!(files.is_empty(), "{files:?}");
    }
}
