// Reviewer test for PR #7. Paste into `mod tests` in
// crates/rivet-store/src/lib.rs (it reads the private connection).
// Covers S35: `synchronous = FULL` is what makes a committed event survive
// power loss, which the webhook acknowledgement promises. No other test
// notices if it is lowered.
    #[test]
    fn file_store_is_wal_with_full_sync() {
        let dir = std::env::temp_dir().join(format!("rivet-store-sync-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("rivet.db")).unwrap();
        let sync: i64 = store.conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 2, "synchronous must be FULL");
        let mode: String = store.conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
