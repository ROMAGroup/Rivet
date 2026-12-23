//! What changed between two commits: paths from `--name-status -z`, line
//! ranges from a zero-context unified diff with the same options. The two
//! outputs list files in the same order, so sections are matched by
//! position and the unified diff's quoted path headers are never parsed.

use crate::git::{
    GitError, GitRepo, MAX_OUTPUT, MAX_PATH_BYTES, MAX_TREE_PATH_BYTES, Result, check_rev, out_of_memory, read_record,
};
use rivet_core::passport::ChangeKind;
use std::io::{BufRead, Read};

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
    /// Git saw binary content, or the file is over 1 MiB.
    pub binary: bool,
    /// Why this entry isn't the whole story: its changed lines, or its full
    /// path, were not read. Then `hunks` is empty.
    pub unread: Option<&'static str>,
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

/// Changed files kept.
pub const MAX_CHANGED_FILES: usize = 20_000;
/// Changed line ranges kept, over all files.
pub const MAX_HUNKS: usize = 200_000;

pub(crate) const LONG_PATH: &str = "its path is longer than Rivet keeps";
const MANY_HUNKS: &str = "it has more separate edits than Rivet keeps, so its changed lines are unknown";
const LONG_PATCH: &str = "the comparison was too large to read this far, so its changed lines are unknown";

impl GitRepo {
    /// Files changed from `base` to `head`, with line ranges.
    pub fn diff(&self, base: &str, head: &str) -> Result<Vec<FileDiff>> {
        Ok(self.diff_with_cut(base, head)?.0)
    }

    /// As [`GitRepo::diff`], with what was left out of the list of files
    /// when the change is larger than Rivet keeps.
    pub(crate) fn diff_with_cut(&self, base: &str, head: &str) -> Result<(Vec<FileDiff>, Option<String>)> {
        check_rev(base)?;
        check_rev(head)?;
        let args = |own: &[&'static str]| -> Vec<&str> {
            [&["diff"], DIFF_OPTS, own, &["--end-of-options", base, head]].concat()
        };
        let names = self.stream(&args(&["-z", "--name-status"]), |out| parse_name_status(&mut out.take(MAX_OUTPUT)));
        let (mut files, left_out) = match names {
            Err(e) if out_of_memory(&e) => {
                return Ok((vec![], Some("the change is too large for Git to list its files".into())));
            }
            names => names?,
        };
        let sections = self.stream(&args(&["-U0", "--src-prefix=a/", "--dst-prefix=b/"]), |out| {
            parse_sections(&mut out.take(MAX_OUTPUT), expected_sections(&files), left_out > 0)
        });
        attach_read(&mut files, sections)?;
        let cut = (left_out > 0).then(|| {
            format!("{left_out} changed file(s) were left out: more files, or longer paths, than Rivet keeps")
        });
        Ok((files, cut))
    }
}

/// What the patch says about one file.
#[derive(Debug, Default)]
struct Section {
    hunks: Vec<Hunk>,
    binary: bool,
    unread: Option<&'static str>,
}

/// A type change (file to symlink or back) is one entry but two sections in
/// a row: the old blob deleted, the new one added. Every other entry is one.
fn parts(f: &FileDiff) -> usize {
    if f.kind == ChangeKind::TypeChanged { 2 } else { 1 }
}

fn expected_sections(files: &[FileDiff]) -> usize {
    files.iter().map(parts).sum()
}

/// As [`attach_sections`]; a patch that Git had no memory for leaves every
/// file's changed lines unknown.
fn attach_read(files: &mut [FileDiff], sections: Result<Vec<Section>>) -> Result<()> {
    match sections {
        Err(e) if out_of_memory(&e) => files.iter_mut().for_each(|f| f.unread = Some(LONG_PATCH)),
        sections => attach_sections(files, sections?)?,
    }
    Ok(())
}

/// Gives each name-status entry its patch sections, in order. A count that
/// doesn't add up is an error, never a silent mismatch.
fn attach_sections(files: &mut [FileDiff], sections: Vec<Section>) -> Result<()> {
    let expected = expected_sections(files);
    if sections.len() != expected {
        return Err(GitError::Parse(format!(
            "name-status listed {} files ({expected} sections expected) but the patch has {} sections",
            files.len(),
            sections.len()
        )));
    }
    let mut sections = sections.into_iter();
    for file in files.iter_mut() {
        for s in sections.by_ref().take(parts(file)) {
            file.hunks.extend(s.hunks);
            file.binary |= s.binary;
            file.unread = file.unread.or(s.unread);
        }
        if file.unread.is_some() {
            file.hunks = vec![];
        }
    }
    Ok(())
}

/// The first [`MAX_CHANGED_FILES`] entries, and how many more were seen.
fn parse_name_status(out: &mut std::io::Take<&mut dyn BufRead>) -> Result<(Vec<FileDiff>, usize)> {
    let mut files = Vec::new();
    let (mut left_out, mut path_bytes) = (0, 0);
    let mut status = Vec::new();
    while read_record(out, 0, 16, &mut status)?.is_some() {
        let mut long = false;
        let mut take = || {
            let mut rec = Vec::new();
            let whole = read_record(out, 0, MAX_PATH_BYTES, &mut rec)?
                .ok_or_else(|| GitError::Parse(format!("truncated after {:?}", String::from_utf8_lossy(&status))))?;
            long |= !whole;
            Ok::<_, GitError>(String::from_utf8_lossy(&rec).into_owned() + if whole { "" } else { "\u{2026}" })
        };
        let first = take();
        let (kind, path, old_path) = match status.first() {
            Some(b'A') => (ChangeKind::Added, first, None),
            Some(b'M') => (ChangeKind::Modified, first, None),
            Some(b'D') => (ChangeKind::Deleted, first, None),
            Some(b'T') => (ChangeKind::TypeChanged, first, None),
            Some(b'R') => (ChangeKind::Renamed, take(), Some(first)),
            Some(b'C') => (ChangeKind::Copied, take(), Some(first)),
            _ => return Err(GitError::Parse(format!("unknown diff status {:?}", String::from_utf8_lossy(&status)))),
        };
        if out.limit() == 0 {
            left_out += 1; // cut in the middle of an entry
            break;
        }
        let (path, old_path) = (path?, old_path.transpose()?);
        path_bytes += path.len() + old_path.as_ref().map_or(0, String::len);
        // Once one is left out all later ones are, so that the patch's
        // sections still match the files by position.
        if left_out > 0 || files.len() == MAX_CHANGED_FILES || path_bytes > MAX_TREE_PATH_BYTES {
            left_out += 1;
            continue;
        }
        files.push(FileDiff { path, old_path, kind, hunks: vec![], binary: false, unread: long.then_some(LONG_PATH) });
    }
    Ok((files, left_out))
}

/// Sections of a patch, `expected` of them. With `more`, the patch goes on
/// with files that weren't kept, and they are not read. When the patch is
/// too long to read to its end, the sections missing are filled in as unread.
fn parse_sections(patch: &mut std::io::Take<&mut dyn BufRead>, expected: usize, more: bool) -> Result<Vec<Section>> {
    let mut out: Vec<Section> = Vec::new();
    let mut kept = 0;
    let mut line = Vec::new();
    // Everything needed from a line is at its start.
    while read_record(patch, b'\n', 200, &mut line)?.is_some() {
        if line.starts_with(b"diff --git ") {
            if more && out.len() == expected {
                break;
            }
            out.push(Section::default());
            continue;
        }
        let Some(section) = out.last_mut() else { continue };
        if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
            section.binary = true;
        } else if section.unread.is_none()
            && line.starts_with(b"@@ ")
            && let Some(h) = parse_hunk_header(&String::from_utf8_lossy(&line))
        {
            if kept == MAX_HUNKS {
                // Only the file that didn't fit loses its ranges.
                kept -= section.hunks.len();
                *section = Section { unread: Some(MANY_HUNKS), binary: section.binary, hunks: vec![] };
                continue;
            }
            kept += 1;
            section.hunks.push(h);
        }
    }
    if patch.limit() == 0 {
        let unread = || Section { unread: Some(LONG_PATCH), ..Section::default() };
        out.pop();
        out.resize_with(expected.max(out.len()), unread);
    }
    Ok(out)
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
        FileDiff { path: "a".into(), old_path: None, kind, hunks: vec![], binary: false, unread: None }
    }

    #[test]
    fn section_count_mismatch_is_an_error() {
        let one = || Section {
            hunks: vec![Hunk { old_start: 1, old_len: 1, new_start: 1, new_len: 1 }],
            ..Section::default()
        };
        let mut files = vec![file(ChangeKind::Modified), file(ChangeKind::Modified)];
        assert!(attach_sections(&mut files, vec![one()]).is_err());
        assert!(attach_sections(&mut files, vec![one(), one(), one()]).is_err());
        let mut files = vec![file(ChangeKind::TypeChanged)];
        assert!(attach_sections(&mut files, vec![one()]).is_err());
        assert!(attach_sections(&mut files, vec![one(), Section { binary: true, ..Section::default() }]).is_ok());
        assert_eq!(files[0].hunks.len(), 1);
        assert!(files[0].binary);
    }

    #[test]
    fn a_patch_cut_short_leaves_the_rest_unread_not_unchanged() {
        let file = |n: u32| format!("diff --git a/f b/f\n@@ -{n} +{n} @@\n-a\n+b\n");
        let patch: String = (1..=4).map(file).collect();
        let read = |limit: u64| {
            let mut from: &[u8] = patch.as_bytes();
            let from: &mut dyn BufRead = &mut from;
            parse_sections(&mut from.take(limit), 4, false).unwrap()
        };
        let one = file(1).len() as u64;
        let got: Vec<(usize, bool)> = read(2 * one + 5).iter().map(|s| (s.hunks.len(), s.unread.is_some())).collect();
        assert_eq!(got[2..], [(0, true), (0, true)]);
        assert_eq!(got[0], (1, false));
        assert!(read(1000).iter().all(|s| s.unread.is_none() && s.hunks.len() == 1));
    }

    #[test]
    fn a_patch_git_has_no_memory_for_leaves_every_file_unread() {
        let failed = |stderr: &str| Err(GitError::Failed { args: "diff".into(), stderr: stderr.into() });
        let mut files = vec![file(ChangeKind::Modified), file(ChangeKind::Added)];
        attach_read(&mut files, failed("fatal: Out of memory, malloc failed (tried to allocate 9 bytes)")).unwrap();
        assert!(files.iter().all(|f| f.unread == Some(LONG_PATCH)));
        assert!(attach_read(&mut files, failed("fatal: bad object")).is_err());
    }

    /// The patch is read up to a limit, 2 MiB in these tests.
    #[test]
    fn files_past_the_end_of_a_long_patch_are_unread() {
        let t = TestRepo::new("diff-long");
        let base = t.commit(&[("z.rs", "fn z() {}\n")], "base");
        // Half a megabyte each: Git compares a much larger file as binary.
        let long = ("x".repeat(99) + "\n").repeat(5000);
        let repo = GitRepo::new(t.path());
        let read = |files: usize| -> Vec<(bool, usize)> {
            let names: Vec<String> = (0..files).map(|i| format!("a{i}.txt")).collect();
            let mut all: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), long.as_str())).collect();
            all.push(("z.rs", "fn y() {}\n"));
            let head = t.commit(&all, "head");
            repo.diff(&base, &head).unwrap().iter().map(|f| (f.unread.is_some(), f.hunks.len())).collect()
        };
        assert_eq!(read(2), [(false, 1); 3]);
        let long = read(6);
        assert_eq!(long.len(), 7);
        assert_eq!((long[0], long[5], long[6]), ((false, 1), (true, 0), (true, 0)));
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
