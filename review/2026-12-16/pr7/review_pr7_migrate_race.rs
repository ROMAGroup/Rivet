//! Reviewer test for PR #7: two processes (serve and worker) opening a fresh
//! database at the same moment must both succeed. Migration reads the
//! current version outside its transaction, so both can try to create the
//! tables and one fails with "table events already exists".
use rivet_store::Store;
use std::sync::{Arc, Barrier};

#[test]
fn concurrent_first_open_both_succeed() {
    let base = std::env::temp_dir().join(format!("rivet-review7-race-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let mut failures = vec![];
    for round in 0..40 {
        let path = base.join(format!("r{round}.db"));
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (p, b) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    b.wait();
                    Store::open(&p).map(|_| ()).map_err(|e| e.to_string())
                })
            })
            .collect();
        for h in handles {
            if let Err(e) = h.join().unwrap() {
                failures.push(format!("round {round}: {e}"));
            }
        }
    }
    std::fs::remove_dir_all(&base).ok();
    assert!(failures.is_empty(), "{} concurrent opens failed: {:?}", failures.len(), failures);
}
