//! Reviewer test for PR #7 (rivet-store), review of 2026-12-17 at 398ca1e.
//! Covers a key line no existing test catches: an uninstall deactivates
//! only that installation's repositories. Dropping `installation_id = ?1`
//! from the uninstall UPDATE in `apply_installation` passes every other
//! test, yet would stop Rivet for every other organisation that installed
//! it. Place under `crates/rivet-store/tests/`.

use rivet_core::Provider;
use rivet_core::RepoKey;
use rivet_core::event::InstallationChange;
use rivet_store::Store;

fn repo(owner: &str, name: &str) -> RepoKey {
    RepoKey::new(Provider::Github, owner, name).unwrap()
}

#[test]
fn uninstall_only_deactivates_its_own_installation() {
    let store = Store::open_in_memory().unwrap();
    let (a, b) = (repo("org-a", "app"), repo("org-b", "app"));
    let add_a = InstallationChange { installation_id: 4, added: vec![a.clone()], removed: vec![], uninstalled: false };
    let add_b = InstallationChange { installation_id: 5, added: vec![b.clone()], removed: vec![], uninstalled: false };
    store.apply_installation(&add_a, 1).unwrap();
    store.apply_installation(&add_b, 2).unwrap();
    let gone_a = InstallationChange { installation_id: 4, added: vec![], removed: vec![], uninstalled: true };
    store.apply_installation(&gone_a, 3).unwrap();
    assert_eq!(store.installation_for(&a).unwrap(), None, "the uninstalled installation's repo is inactive");
    assert_eq!(store.installation_for(&b).unwrap(), Some(5), "another installation's repo must stay active");
}
