-- Where what is known of a repository is kept: under its name, or, once the
-- name stands for another, under one that no repository can have. The
-- provider's own id says which repository it is, whatever it is called.
CREATE TABLE repository_ids (
    provider_id INTEGER PRIMARY KEY,
    repo        TEXT    NOT NULL UNIQUE
);
