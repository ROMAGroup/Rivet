# Review of Rivet #7 at 398ca1e (2026-12-17)

Hand-over from reviewer session session_01DUMY7rE2VtVxmPPZ6cq8qu. Kept off
the PR branch so the reviewer does not become an author.

- `review3_pr7_store.rs`: copy unchanged into `crates/rivet-store/tests/`.
  It passes on 398ca1e and fails when `installation_id = ?1` is dropped
  from the uninstall UPDATE in `apply_installation` (sabotage run S29).
