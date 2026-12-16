//! Second independent review of #6 (reviewer session_01DUMY7oRcvCaJXFbNdWwfYU).
//! Each test closes a sabotage run that no existing test caught: the code
//! on the PR head (cf7edb0) passes both; each fails with the named check or
//! mapping broken.

use rivet_core::DomainEvent;
use rivet_github::normalize;
use serde_json::{Value, json};

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// Sabotage: `installation_id` of an installation change not taken from the
/// payload (for example set to 0). It names the installation to add to or
/// drop, so a wrong value acts on someone else's installation.
#[test]
fn rv2_installation_change_carries_its_installation_id() {
    for (event, file) in [
        ("installation", "installation_deleted.json"),
        ("installation_repositories", "installation_repositories_added.json"),
    ] {
        let mut v = fixture(file);
        for id in [987654u64, 31337] {
            v["installation"]["id"] = json!(id);
            let out = normalize(event, v.to_string().as_bytes()).unwrap();
            let DomainEvent::InstallationChanged(c) = &out[0] else { panic!("{out:?}") };
            assert_eq!(c.installation_id, id, "{event}");
        }
    }
}

/// Sabotage: the 255-byte cap on ref names removed.
#[test]
fn rv2_overlong_ref_is_rejected() {
    let mut v = fixture("push.json");
    v["ref"] = json!(format!("refs/heads/{}", "a".repeat(250)));
    assert!(normalize("push", v.to_string().as_bytes()).is_err());
    v["ref"] = json!(format!("refs/heads/{}", "a".repeat(200)));
    assert!(normalize("push", v.to_string().as_bytes()).is_ok());
}
