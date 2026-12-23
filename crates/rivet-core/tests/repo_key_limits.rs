//! A repository key names a mirror directory and goes into API addresses, so
//! neither half may be a directory step or longer than a file name may be.

use rivet_core::repo::RepoKey;

#[test]
fn directory_steps_and_overlong_names_are_refused() {
    for bad in ["github:roma/.", "github:./fixture", "github:roma/..", "github:roma/"] {
        assert!(RepoKey::parse(bad).is_err(), "{bad}");
    }
    let (fits, over) = ("n".repeat(100), "n".repeat(101));
    assert!(RepoKey::parse(&format!("github:{fits}/{fits}")).is_ok());
    assert!(RepoKey::parse(&format!("github:roma/{over}")).is_err());
    assert!(RepoKey::parse(&format!("github:{over}/fixture")).is_err());
}
