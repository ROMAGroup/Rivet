# Interfaces

What this repo produces that other ROMA repos read. Rules:
https://github.com/ROMAGroup/About/blob/main/working-across-repos.md

## Change Passport
- Version: 1.4.0 (schema id `rivet.change-passport/1`)
- What: JSON describing one change request's impact, with evidence and
  confidence on every item. Fields are in [docs/design.md](docs/design.md).
- Where: `rivet passport --repo-dir DIR --base REV` prints it; the worker
  stores it per head and publishes its Markdown form as the
  `Rivet: Change Passport` check run.
- Readers: none yet. Planned: agent integration (MCP), AgentEvals.

Example (trimmed):

```json
{
  "schema": "rivet.change-passport/1",
  "repo": { "provider": "github", "owner": "octo-org", "name": "widgets" },
  "base_sha": "4b7a8b56…",
  "head_sha": "c0187b1b…",
  "changed_files": [
    { "path": "src/task/queue.rs", "kind": "modified", "language": "rust",
      "module": "widgets", "is_test": true, "lines_added": 3, "lines_removed": 2 }
  ],
  "downstream_consumers": [
    { "name": "src/task/mod.rs", "distance": 1, "confidence": "high",
      "evidence": [{ "kind": "import_edge", "path": "src/task/mod.rs", "line": 17,
                     "detail": "src/task/mod.rs declares module src/task/queue.rs" }] }
  ],
  "unknowns": [
    { "code": "ci-not-ingested",
      "summary": "CI results are not read yet, so no validation is marked as completed.",
      "evidence": [] }
  ]
}
```

### Changes
- 1.0.0: first version.
- 1.1.0: `completed_validation` lists finished CI checks; new evidence kind
  `ci_result`; new unknown codes `ci-none`, `ci-pending` and
  `ci-list-truncated`. `ci-not-ingested` now appears only in local runs.
  Additive: readers of 1.0.0 keep working.
- 1.2.0: new list `ci_risk`: CI checks that failed on earlier changes to
  the same modules, with counts and examples as evidence. Additive.
- 1.3.0: new list `ci_failures`: each failed CI check with its likely
  cause (flaky, already failing on the base, likely this change, or
  unknown). Additive.
- 1.4.0: new list `collisions`: open changes that may clash in meaning
  without sharing a file (number, title, summary, confidence, evidence).
  Additive.
