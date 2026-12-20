-- Every finished CI report, kept even when a later one replaces it in
-- ci_results. A check that both passed and failed on one commit is flaky;
-- Failure Forensics reads that here.
CREATE TABLE ci_runs (
    repo          TEXT    NOT NULL,
    head_sha      TEXT    NOT NULL,
    source        TEXT    NOT NULL CHECK (source IN ('check_run', 'commit_status')),
    name          TEXT    NOT NULL,
    conclusion    TEXT    NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    source_seq    INTEGER NOT NULL,
    -- Check suite of a check run; NULL for a commit status. A re-run stays
    -- in its suite, another workflow with a job of the same name does not.
    check_suite   INTEGER,
    PRIMARY KEY (repo, source_seq)
);
CREATE INDEX ci_runs_by_check ON ci_runs (repo, source, name, head_sha);
