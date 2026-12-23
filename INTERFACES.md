# Interfaces

What this repo produces that other ROMA repos read. Rules:
https://github.com/ROMAGroup/About/blob/main/working-across-repos.md

## Change Passport
- Version: 1.7.0 (schema id `rivet.change-passport/1`)
- What: JSON describing one change request's impact, with evidence and
  confidence on every item. Fields are in [docs/design.md](docs/design.md).
- Where: `rivet passport --repo-dir DIR --base REV` prints it; the worker
  stores it per head and publishes its Markdown form as the
  `Rivet: Change Passport` check run.
- Readers: Rivet's own MCP tools (below); the handbook's
  `tools/merge_pr.py`, which reads the check run's text. Planned: AgentEvals.
- In its `output.summary`, `### Possible collisions with open changes` holds one line
  per open change, `- #<number> <title>: <why>`, and `### What Rivet could not
  determine` one line per gap; the one about changed files without a test
  starts with `No test file imports`. A list over 15 lines ends in `- ...and <n>
  more`. Titles and reasons are Markdown-escaped. Text that changes this
  breaks the merge tool, so it is a major version.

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
- 1.4.1: review gates (the `review-gate` status and its job) no longer
  appear in `completed_validation`, `ci_risk` or `ci_failures`, nor hold
  back CI results with `ci-pending`, in passports computed from then on.
  Same fields.
- 1.4.2: when two workflows each have a job of one name, `completed_validation`
  and `ci_failures` hold both; before, the newer one hid the other. A run
  replaces an older one on the same commit when it has all its jobs, so a
  workflow whose jobs are all in a newer, different one still doesn't show.
  The check run's text form is promised (above). Same fields.
- 1.5.0: new unknown code `graph-incomplete`: part of the repository was too
  large to read, so every list and count is a minimum. It comes first in
  `unknowns`. When either side of a changed file wasn't read, none of its
  symbols are listed. `affected_modules` and an unknown's evidence are cut at
  200 items too. Additive.
- 1.6.0: new unknown code `not-fetched`: the change is too large to fetch,
  so every list is empty and nothing is known about it. The check run's title
  is then `not analysed: too large to fetch`, and its summary starts with
  `**Not analysed:` in place of the counts. Additive.
- 1.7.0: new unknown code `took-too-long`: the same for a change that twice
  took longer to fetch and read than Rivet spends on one. The title is then
  `not analysed: takes too long`. Additive.

## Flow Autopsy report
- Version: 1.0.0 (schema id `rivet.flow-autopsy/1`)
- What: JSON (or Markdown with `--markdown`) of where a repository's
  merged change requests spent their time: review wait, CI time and wait
  to merge per change, with medians and unknowns. Fields are in
  `crates/rivet-cli/src/flow.rs`.
- Where: `rivet flow --db FILE --repo github:OWNER/NAME`.
- Readers: none yet. Planned: Dashboard, AgentEvals.

### Changes
- 1.0.0: first version.

## MCP tools
- Version: 1.0.2 (protocol `2025-06-18`)
- What: `rivet mcp --db FILE`, an MCP server on stdio with the tools
  `get_change_context`, `get_validation_plan`, `explain_finding` and
  `report_work_result`. Inputs: `repo` as `github:OWNER/NAME`, `number`.
- Readers: agents working on ROMA pull requests.

### Changes
- 1.0.0: first version.
- 1.0.1: `get_validation_plan` leaves review gates out of `ci_on_head`.
- 1.0.2: after a force push, the tools answer about the current head, or say
  that it is not analysed yet; before, they could answer about the old one.
