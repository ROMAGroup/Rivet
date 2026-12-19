-- Timed steps in each change request's life (opened, reviewed, merged...),
-- for Flow Autopsy. One row per step per delivery.
CREATE TABLE flow_marks (
    repo       TEXT    NOT NULL,
    number     INTEGER NOT NULL,
    step       TEXT    NOT NULL,
    at_ms      INTEGER NOT NULL,
    source_seq INTEGER NOT NULL,
    PRIMARY KEY (repo, source_seq, step)
);
CREATE INDEX flow_marks_by_change ON flow_marks (repo, number, at_ms);
