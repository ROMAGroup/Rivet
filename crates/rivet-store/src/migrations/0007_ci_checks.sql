-- Latest state of each CI check on each commit, like ci_results, which this
-- replaces, but with the check suite in the key: two workflows can each have
-- a job of one name, and a pass in one must not hide a failure in the other.
CREATE TABLE ci_checks (
    repo          TEXT    NOT NULL,
    head_sha      TEXT    NOT NULL,
    source        TEXT    NOT NULL CHECK (source IN ('check_run', 'commit_status')),
    name          TEXT    NOT NULL,
    -- 0: a commit status, or a check run stored before suites were kept.
    check_suite   INTEGER NOT NULL,
    app           TEXT,
    conclusion    TEXT,
    updated_at_ms INTEGER NOT NULL,
    source_seq    INTEGER NOT NULL,
    PRIMARY KEY (repo, head_sha, source, name, check_suite)
) WITHOUT ROWID;
INSERT INTO ci_checks (repo, head_sha, source, name, check_suite, app, conclusion, updated_at_ms, source_seq)
    SELECT repo, head_sha, source, name, 0, app, conclusion, updated_at_ms, source_seq FROM ci_results;
DROP TABLE ci_results;
