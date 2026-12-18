//! Independent review of PR #11 at head bff8983 (reviewer
//! session_01DUMY7pAyNpnjmLdsmkiY91). This test passes on the head and
//! fails if dependents of a renamed-away file are no longer followed.

use rivet_core::cache::MemoryCache;
use rivet_core::passport::ChangePassport;
use rivet_core::repo::RepoKey;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::{IndexOptions, index_commit};
use rivet_passport::{PassportInput, PassportOptions, compute};

fn passport(t: &TestRepo, base: &str, head: &str) -> ChangePassport {
    let repo = GitRepo::new(t.path());
    let cache = MemoryCache::default();
    let (bg, _) = index_commit(&repo, base, &cache, &IndexOptions::default()).unwrap();
    let (hg, _) = index_commit(&repo, head, &cache, &IndexOptions::default()).unwrap();
    let diff = repo.diff(base, head).unwrap();
    let key = RepoKey::parse("github:roma/fixture").unwrap();
    let input = PassportInput {
        repo: &key,
        number: Some(5),
        base: &bg,
        head: &hg,
        diff: &diff,
        open_changes: &[],
        stats: Default::default(),
    };
    compute(&input, &PassportOptions::default())
}

/// A file renamed away breaks the files that imported its old path, so they
/// are downstream consumers, found in the base graph.
#[test]
fn dependents_of_a_renamed_away_file_are_downstream() {
    let t = TestRepo::new("rv11-rename-deps");
    let base = t.commit(
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"alpha\"]\n"),
            ("alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n"),
            ("alpha/src/lib.rs", "pub mod store;\nmod util;\n"),
            ("alpha/src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n}\n"),
            ("alpha/src/util/mod.rs", "pub fn helper() {\n}\n"),
        ],
        "base",
    );
    t.git(&["mv", "alpha/src/util/mod.rs", "alpha/src/helpers.rs"]);
    let head = t.commit(&[], "rename util away");
    let p = passport(&t, &base, &head);
    assert_eq!(p.changed_files.len(), 1, "{:?}", p.changed_files);
    assert_eq!(p.changed_files[0].old_path.as_deref(), Some("alpha/src/util/mod.rs"));
    let down: Vec<&str> = p.downstream_consumers.iter().map(|d| d.name.as_str()).collect();
    assert!(down.contains(&"alpha/src/store.rs"), "importer of the old path missing: {down:?}");
}
