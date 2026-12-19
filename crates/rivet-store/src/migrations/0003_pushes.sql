-- Every branch push Rivet received, in arrival order. Failure Forensics
-- and Flow Autopsy read which commits landed on a branch, and when.
CREATE TABLE pushes (
    repo           TEXT    NOT NULL,
    git_ref        TEXT    NOT NULL,
    before_sha     TEXT    NOT NULL,
    after_sha      TEXT    NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    source_seq     INTEGER NOT NULL,
    PRIMARY KEY (repo, source_seq)
);
CREATE INDEX pushes_by_ref ON pushes (repo, git_ref, source_seq);
