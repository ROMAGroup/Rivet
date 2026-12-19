-- Latest state of each CI check on each commit. (updated_at_ms,
-- source_seq) orders reports so an older one never overwrites a newer one.
CREATE TABLE ci_results (
    repo          TEXT    NOT NULL,
    head_sha      TEXT    NOT NULL,
    source        TEXT    NOT NULL CHECK (source IN ('check_run', 'commit_status')),
    name          TEXT    NOT NULL,
    app           TEXT,
    conclusion    TEXT,
    updated_at_ms INTEGER NOT NULL,
    source_seq    INTEGER NOT NULL,
    PRIMARY KEY (repo, head_sha, source, name)
) WITHOUT ROWID;
