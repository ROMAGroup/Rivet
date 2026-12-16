# Review hand-over, Rivet #7 to #13 (2026-12-16)

Reviewer session: session_01DUMY7oJiw6yt8Y5hmzDUgS. Verdict on all seven:
changes-requested. Each PR's comment lists the findings.

`prN/` holds that PR's reviewer tests and a minimal fix patch or sketch.
They are not built from here: copy a test file into the crate's `tests/`
folder named at the top of the file (or in the PR comment), then run it.
Tests named for a defect fail on the PR's head; coverage tests pass on the
head and fail under the sabotage runs listed in the PR comment.
Fix patches are for checking the tests only; the design is the author's.

Per the handbook (review-before-merge.md), this branch is separate so the
reviewer never commits to a PR branch. Delete it once the tests are taken.
