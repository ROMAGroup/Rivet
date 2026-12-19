//! Reviewer test for PR #31. The worker now reads up to 300 stored
//! passports on every analysis; ones stored before 1.2.0 have no
//! `ci_risk`, and if they stop parsing every analysis in the repo fails.
use rivet_core::passport::{ChangePassport, PASSPORT_SCHEMA, PassportStats};
use rivet_core::repo::{Provider, RepoKey};

#[test]
fn review_r31_passports_stored_before_ci_risk_still_read() {
    let p = ChangePassport {
        schema: PASSPORT_SCHEMA.into(),
        repo: RepoKey::new(Provider::Github, "o", "r").unwrap(),
        number: Some(1),
        base_sha: "b".into(),
        head_sha: "h".into(),
        changed_files: vec![],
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
    let mut v = serde_json::to_value(&p).unwrap();
    // None of these lists existed before 1.2.0.
    for k in ["ci_risk", "ci_failures", "collisions"] {
        v.as_object_mut().unwrap().remove(k);
    }
    let back: ChangePassport = serde_json::from_value(v).expect("a 1.1.0 passport still reads");
    assert_eq!(back, p);
}
