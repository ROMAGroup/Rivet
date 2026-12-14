-- Every verified webhook delivery, stored before it is acknowledged.
CREATE TABLE events (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    provider        TEXT    NOT NULL CHECK (provider IN ('github')),
    delivery_id     TEXT    NOT NULL,
    kind            TEXT    NOT NULL,
    received_at_ms  INTEGER NOT NULL,
    payload         BLOB,
    payload_sha256  TEXT    NOT NULL,
    state           TEXT    NOT NULL DEFAULT 'pending'
                    CHECK (state IN ('pending', 'processing', 'done', 'dead')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    available_at_ms INTEGER NOT NULL DEFAULT 0,
    lease_until_ms  INTEGER,
    last_error      TEXT,
    outcome         TEXT,
    UNIQUE (provider, delivery_id)
);
CREATE INDEX events_ready ON events (state, available_at_ms, seq);

-- Repositories each installation can see.
CREATE TABLE repositories (
    repo            TEXT    PRIMARY KEY,
    installation_id INTEGER NOT NULL,
    active          INTEGER NOT NULL CHECK (active IN (0, 1)),
    updated_seq     INTEGER NOT NULL
);

-- Latest known state of each change request. (updated_at_ms, source_seq)
-- orders updates so an older event never overwrites a newer one.
CREATE TABLE change_requests (
    repo            TEXT    NOT NULL,
    number          INTEGER NOT NULL,
    title           TEXT    NOT NULL,
    status          TEXT    NOT NULL CHECK (status IN ('open', 'closed', 'merged')),
    draft           INTEGER NOT NULL CHECK (draft IN (0, 1)),
    base_ref        TEXT    NOT NULL,
    base_sha        TEXT    NOT NULL,
    head_ref        TEXT    NOT NULL,
    head_sha        TEXT    NOT NULL,
    updated_at_ms   INTEGER NOT NULL,
    source_seq      INTEGER NOT NULL,
    installation_id INTEGER,
    PRIMARY KEY (repo, number)
);
CREATE INDEX change_requests_open ON change_requests (repo, status);

-- Analysis results keyed by Git object id: never stale.
CREATE TABLE analysis_cache (
    analyzer  TEXT    NOT NULL,
    version   INTEGER NOT NULL,
    object_id TEXT    NOT NULL,
    data      BLOB    NOT NULL,
    PRIMARY KEY (analyzer, version, object_id)
) WITHOUT ROWID;

-- Computed passports, one per change request head.
CREATE TABLE passports (
    repo           TEXT    NOT NULL,
    number         INTEGER NOT NULL,
    head_sha       TEXT    NOT NULL,
    base_sha       TEXT    NOT NULL,
    computed_at_ms INTEGER NOT NULL,
    data           TEXT    NOT NULL,
    PRIMARY KEY (repo, number, head_sha)
);
CREATE INDEX passports_latest ON passports (repo, number, computed_at_ms);
