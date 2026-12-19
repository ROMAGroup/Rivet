-- What agents reported after working on a change request, through the MCP
-- tool `report_work_result`. Append only.
CREATE TABLE work_results (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    repo           TEXT    NOT NULL,
    number         INTEGER NOT NULL,
    agent          TEXT    NOT NULL,
    outcome        TEXT    NOT NULL CHECK (outcome IN ('success', 'failure', 'partial')),
    summary        TEXT    NOT NULL,
    reported_at_ms INTEGER NOT NULL
);
CREATE INDEX work_results_by_change ON work_results (repo, number, id);
