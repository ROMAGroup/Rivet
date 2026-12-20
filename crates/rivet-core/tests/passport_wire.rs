//! Reviewer test for PR #7 (rivet-core). `rivet.change-passport/1` is a
//! versioned interface, but nothing pinned its wire form: renaming a
//! ChangeKind or the schema id passed every test. Place under
//! `crates/rivet-core/tests/`.
use rivet_core::passport::{ChangeKind, ChangePassport, ChangedFile, PASSPORT_SCHEMA, PassportStats};
use rivet_core::repo::{Provider, RepoKey};

#[test]
fn passport_wire_form_is_pinned() {
    assert_eq!(PASSPORT_SCHEMA, "rivet.change-passport/1");
    let kinds = [
        (ChangeKind::Added, "added"),
        (ChangeKind::Modified, "modified"),
        (ChangeKind::Deleted, "deleted"),
        (ChangeKind::Renamed, "renamed"),
        (ChangeKind::Copied, "copied"),
        (ChangeKind::TypeChanged, "typechanged"),
    ];
    for (k, s) in kinds {
        assert_eq!(serde_json::to_value(k).unwrap(), serde_json::json!(s));
    }
    let p = ChangePassport {
        schema: PASSPORT_SCHEMA.into(),
        repo: RepoKey::new(Provider::Github, "o", "r").unwrap(),
        number: None,
        base_sha: "b".into(),
        head_sha: "h".into(),
        changed_files: vec![ChangedFile {
            path: "src/a.rs".into(),
            old_path: None,
            kind: ChangeKind::Modified,
            language: None,
            module: "m".into(),
            is_test: false,
            lines_added: 1,
            lines_removed: 2,
        }],
        changed_symbols: vec![],
        affected_modules: vec![],
        downstream_consumers: vec![],
        related_changes: vec![],
        constraints: vec![],
        required_validation: vec![],
        completed_validation: vec![],
        ci_risk: vec![],
        ci_failures: vec![],
        collisions: vec![],
        unknowns: vec![],
        stats: PassportStats::default(),
    };
    let v = serde_json::to_value(&p).unwrap();
    assert_eq!(v["schema"], "rivet.change-passport/1");
    assert!(v.get("number").is_none(), "absent number is omitted");
    let f = &v["changed_files"][0];
    assert!(f.get("old_path").is_none() && f.get("language").is_none());
    assert_eq!(f["kind"], "modified");
    let back: ChangePassport = serde_json::from_value(v).unwrap();
    assert_eq!(back, p);
}
