//! Change requests, repositories and passports.

use crate::{AT_ONCE, CATCH_UP, Result, Store, StoreError, int, uint};
use rivet_core::event::InstallationChange;
use rivet_core::passport::ChangePassport;
use rivet_core::{ChangeRequestState, ChangeRequestStatus, RepoKey};
use rusqlite::{OptionalExtension, params};

/// Whether an update was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Stored: it was newer than what was known.
    Applied,
    /// Dropped: a newer (or the same) update was already stored. This is
    /// how out-of-order and duplicate deliveries are made harmless.
    Stale,
}

fn read_state(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, ChangeRequestStateRow)> {
    Ok((
        r.get(0)?,
        ChangeRequestStateRow {
            number: uint(r.get(1)?)?,
            title: r.get(2)?,
            status: r.get(3)?,
            draft: r.get(4)?,
            base_ref: r.get(5)?,
            base_sha: r.get(6)?,
            head_ref: r.get(7)?,
            head_sha: r.get(8)?,
            updated_at_ms: r.get(9)?,
        },
    ))
}

struct ChangeRequestStateRow {
    number: u64,
    title: String,
    status: String,
    draft: bool,
    base_ref: String,
    base_sha: String,
    head_ref: String,
    head_sha: String,
    updated_at_ms: i64,
}

impl ChangeRequestStateRow {
    fn into_state(self, repo: &str) -> Result<ChangeRequestState> {
        let corrupt = |what: &str| StoreError::Corrupt(format!("change request {repo}#{}: {what}", self.number));
        Ok(ChangeRequestState {
            repo: RepoKey::parse(repo).map_err(|_| corrupt("bad repository key"))?,
            number: self.number,
            title: self.title,
            status: ChangeRequestStatus::parse(&self.status).ok_or_else(|| corrupt("bad status"))?,
            draft: self.draft,
            base_ref: self.base_ref,
            base_sha: self.base_sha,
            head_ref: self.head_ref,
            head_sha: self.head_sha,
            updated_at_ms: self.updated_at_ms,
        })
    }
}

/// Reads a stored passport. It names the repository as it was called when
/// the passport was made, which may be another name than it has now.
fn read_passport(data: &str, repo: &RepoKey) -> Result<ChangePassport> {
    let p: ChangePassport = serde_json::from_str(data).map_err(|e| StoreError::Corrupt(format!("passport: {e}")))?;
    Ok(ChangePassport { repo: repo.clone(), ..p })
}

const SELECT_CR: &str =
    "SELECT repo, number, title, status, draft, base_ref, base_sha, head_ref, head_sha, updated_at_ms
                         FROM change_requests";

impl Store {
    /// Stores a change request's state unless the stored one is newer.
    /// Order is `(updated_at_ms, seq)`: the provider's time first, then
    /// arrival order to break ties between equal timestamps. Replaying the
    /// same event (equal order) applies again, so a retried event is
    /// processed rather than mistaken for a stale one.
    pub fn apply_change_request(
        &self,
        state: &ChangeRequestState,
        installation_id: Option<u64>,
        seq: i64,
    ) -> Result<ApplyOutcome> {
        let changed = self.conn.execute(
            "INSERT INTO change_requests (repo, number, title, status, draft, base_ref, base_sha, head_ref, head_sha,
                                          updated_at_ms, source_seq, installation_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT (repo, number) DO UPDATE SET
                 title = excluded.title, status = excluded.status, draft = excluded.draft,
                 base_ref = excluded.base_ref, base_sha = excluded.base_sha,
                 head_ref = excluded.head_ref, head_sha = excluded.head_sha,
                 updated_at_ms = excluded.updated_at_ms, source_seq = excluded.source_seq,
                 installation_id = COALESCE(excluded.installation_id, change_requests.installation_id)
             WHERE (excluded.updated_at_ms, excluded.source_seq)
                 >= (change_requests.updated_at_ms, change_requests.source_seq)",
            params![
                state.repo.to_string(),
                int(state.number)?,
                state.title,
                state.status.as_str(),
                state.draft,
                state.base_ref,
                state.base_sha,
                state.head_ref,
                state.head_sha,
                state.updated_at_ms,
                seq,
                installation_id.map(int).transpose()?,
            ],
        )?;
        Ok(if changed == 1 { ApplyOutcome::Applied } else { ApplyOutcome::Stale })
    }

    /// The repository key as Rivet stored it, matched without regard to
    /// case: GitHub names are case-insensitive and agents often see them
    /// lower-cased. `None` when Rivet has seen no change request there.
    pub fn known_repo(&self, repo: &RepoKey) -> Result<Option<RepoKey>> {
        let stored: Option<String> = self
            .conn
            .query_row(
                "SELECT repo FROM change_requests WHERE repo = ?1 COLLATE NOCASE ORDER BY repo = ?1 DESC LIMIT 1",
                params![repo.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        stored
            .map(|s| RepoKey::parse(&s).map_err(|_| StoreError::Corrupt(format!("bad repository key {s}"))))
            .transpose()
    }

    /// The latest known state of one change request.
    pub fn change_request(&self, repo: &RepoKey, number: u64) -> Result<Option<ChangeRequestState>> {
        let row = self
            .conn
            .query_row(
                &format!("{SELECT_CR} WHERE repo = ?1 AND number = ?2"),
                params![repo.to_string(), int(number)?],
                read_state,
            )
            .optional()?;
        row.map(|(repo, row)| row.into_state(&repo)).transpose()
    }

    /// Every open change request in a repository, by number.
    pub fn open_change_requests(&self, repo: &RepoKey) -> Result<Vec<ChangeRequestState>> {
        let mut stmt =
            self.conn.prepare(&format!("{SELECT_CR} WHERE repo = ?1 AND status = 'open' ORDER BY number"))?;
        let rows = stmt.query_map([repo.to_string()], read_state)?;
        rows.map(|r| {
            let (repo, row) = r?;
            row.into_state(&repo)
        })
        .collect()
    }

    /// Records which repositories an installation can see. Removals and
    /// uninstalls mark repositories inactive; nothing is deleted.
    pub fn apply_installation(&self, change: &InstallationChange, seq: i64) -> Result<()> {
        let upsert = "INSERT INTO repositories (repo, installation_id, active, updated_seq) VALUES (?1, ?2, ?3, ?4)
                      ON CONFLICT (repo) DO UPDATE SET installation_id = excluded.installation_id,
                          active = excluded.active, updated_seq = excluded.updated_seq
                      WHERE excluded.updated_seq > repositories.updated_seq";
        for (repos, active) in [(&change.added, true), (&change.removed, false)] {
            for some in repos.chunks(AT_ONCE) {
                let tx = self.conn.unchecked_transaction()?;
                for repo in some {
                    tx.execute(upsert, params![repo.to_string(), int(change.installation_id)?, active, seq])?;
                }
                tx.commit()?;
            }
        }
        if change.uninstalled {
            self.conn.execute(
                "UPDATE repositories SET active = 0, updated_seq = ?2 WHERE installation_id = ?1 AND updated_seq < ?2",
                params![int(change.installation_id)?, seq],
            )?;
        }
        Ok(())
    }

    /// Notes that an installation delivered an event for `repo`, so Rivet
    /// knows which installation to fetch its code with. One other than the
    /// one known takes its place: the App was installed anew, and the event
    /// that said so may have been lost.
    pub fn note_repository(&self, repo: &RepoKey, installation_id: u64, seq: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repositories (repo, installation_id, active, updated_seq) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT (repo) DO UPDATE SET installation_id = excluded.installation_id,
                 active = 1, updated_seq = excluded.updated_seq
             WHERE excluded.installation_id <> repositories.installation_id
                 AND excluded.updated_seq > repositories.updated_seq",
            params![repo.to_string(), int(installation_id)?, seq],
        )?;
        Ok(())
    }

    /// The installation that can read `repo`, if it is active.
    pub fn installation_for(&self, repo: &RepoKey) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT installation_id FROM repositories WHERE repo = ?1 AND active = 1",
                [repo.to_string()],
                |r| uint(r.get(0)?),
            )
            .optional()?)
    }

    /// The installation that could read `repo` until it was suspended or
    /// uninstalled, or the repository was taken from it. Which of these, and
    /// whether it is still so, only the provider knows.
    pub fn paused_installation(&self, repo: &RepoKey) -> Result<Option<u64>> {
        let sql = "SELECT installation_id FROM repositories WHERE repo = ?1 AND active = 0";
        Ok(self.conn.query_row(sql, [repo.to_string()], |r| uint(r.get(0)?)).optional()?)
    }

    /// The repositories that [`Store::paused_installation`] is about, with
    /// their installations: first one of each, those paused last first, then
    /// another one of each.
    pub fn paused_repositories(&self) -> Result<Vec<(RepoKey, u64)>> {
        // `#`: set aside, and without a name.
        let sql = "SELECT repo, installation_id FROM repositories WHERE active = 0 AND repo NOT LIKE '%#%'
                   ORDER BY ROW_NUMBER() OVER (PARTITION BY installation_id ORDER BY updated_seq DESC, repo),
                       updated_seq DESC, repo";
        let mut q = self.conn.prepare(sql)?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, uint(r.get(1)?)?)))?;
        rows.map(|row| {
            let (name, id) = row?;
            Ok((RepoKey::parse(&name).map_err(|e| StoreError::Corrupt(e.to_string()))?, id))
        })
        .collect()
    }

    /// Notes that the provider said, when asked, that this installation can
    /// read `repo` again. `seq`: the event that was the reason to ask. What
    /// arrived after that one still counts, and nothing from before.
    pub fn resume_repository(&self, repo: &RepoKey, installation_id: u64, seq: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE repositories SET active = 1, updated_seq = MAX(updated_seq, ?3)
             WHERE repo = ?1 AND installation_id = ?2 AND active = 0",
            params![repo.to_string(), int(installation_id)?, seq],
        )?;
        Ok(())
    }

    /// The repositories the App can read: first one of each installation, with
    /// its latest changes, then another one of each. Of those the installations
    /// first that were looked at longest ago ([`crate::look_id`]), or never. So no
    /// owner takes the first places from the others, at one start or at each.
    pub fn repositories(&self) -> Result<Vec<RepoKey>> {
        // `#`: set aside, and without a name. One of those must not keep all
        // others from being found.
        let sql = "WITH named AS (
                       SELECT repo, installation_id AS whose,
                           (SELECT MAX(updated_at_ms) FROM change_requests c WHERE c.repo = r.repo) AS changed
                       FROM repositories r WHERE active = 1 AND repo NOT LIKE '%#%'),
                   looks AS (
                       SELECT substr(delivery_id, 10, instr(delivery_id, '@') - 10) AS repo, MAX(received_at_ms) AS at
                       FROM events
                       WHERE provider = 'github' AND delivery_id > 'catch-up:' AND delivery_id < 'catch-up;'
                           AND kind = ?1
                       GROUP BY 1),
                   looked AS (
                       SELECT named.*, MAX(looks.at) OVER (PARTITION BY whose) AS at
                       FROM named LEFT JOIN looks USING (repo))
                   SELECT repo FROM looked
                   ORDER BY ROW_NUMBER() OVER (PARTITION BY whose ORDER BY changed DESC NULLS LAST, repo),
                       at NULLS FIRST, changed DESC NULLS LAST, repo";
        let mut q = self.conn.prepare(sql)?;
        let names = q.query_map([CATCH_UP], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        names.iter().map(|n| RepoKey::parse(n).map_err(|e| StoreError::Corrupt(e.to_string()))).collect()
    }

    /// Stores a passport. Recomputing for the same head replaces it.
    pub fn save_passport(&self, passport: &ChangePassport, computed_at_ms: i64) -> Result<()> {
        let Some(number) = passport.number else {
            return Err(StoreError::Corrupt("only passports for a change request are stored".into()));
        };
        let data = serde_json::to_string(passport).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        self.conn.execute(
            "INSERT OR REPLACE INTO passports (repo, number, head_sha, base_sha, computed_at_ms, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                passport.repo.to_string(),
                int(number)?,
                passport.head_sha,
                passport.base_sha,
                computed_at_ms,
                data
            ],
        )?;
        Ok(())
    }

    /// The passport for one head commit of a change request.
    pub fn passport(&self, repo: &RepoKey, number: u64, head_sha: &str) -> Result<Option<ChangePassport>> {
        let data: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM passports WHERE repo = ?1 AND number = ?2 AND head_sha = ?3",
                params![repo.to_string(), int(number)?, head_sha],
                |r| r.get(0),
            )
            .optional()?;
        data.map(|d| read_passport(&d, repo)).transpose()
    }

    /// The latest passport of each change request in a repository, newest
    /// first, at most `limit`.
    pub fn recent_passports(&self, repo: &RepoKey, limit: usize) -> Result<Vec<ChangePassport>> {
        self.map_recent_passports(repo, limit, |p| p)
    }

    /// As [`Store::recent_passports`], keeping only what `keep` takes from
    /// each: a few hundred whole passports can be a lot of memory.
    pub fn map_recent_passports<T>(
        &self,
        repo: &RepoKey,
        limit: usize,
        mut keep: impl FnMut(ChangePassport) -> T,
    ) -> Result<Vec<T>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT data FROM passports p WHERE repo = ?1 AND rowid = (
                 SELECT rowid FROM passports q WHERE q.repo = p.repo AND q.number = p.number
                 ORDER BY computed_at_ms DESC, rowid DESC LIMIT 1)
             ORDER BY computed_at_ms DESC, rowid DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![repo.to_string(), limit], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for data in rows {
            out.push(keep(read_passport(&data?, repo)?));
        }
        Ok(out)
    }

    /// The most recently computed passport of a change request.
    pub fn latest_passport(&self, repo: &RepoKey, number: u64) -> Result<Option<ChangePassport>> {
        let data: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM passports WHERE repo = ?1 AND number = ?2
                 ORDER BY computed_at_ms DESC, rowid DESC LIMIT 1",
                params![repo.to_string(), int(number)?],
                |r| r.get(0),
            )
            .optional()?;
        data.map(|d| read_passport(&d, repo)).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::Provider;

    fn repo() -> RepoKey {
        RepoKey::new(Provider::Github, "o", "r").unwrap()
    }

    fn state(head: char, updated: i64, status: ChangeRequestStatus) -> ChangeRequestState {
        ChangeRequestState {
            repo: repo(),
            number: 1,
            title: format!("head {head}"),
            status,
            draft: false,
            base_ref: "main".into(),
            base_sha: "b".repeat(40),
            head_ref: "f".into(),
            head_sha: head.to_string().repeat(40),
            updated_at_ms: updated,
        }
    }

    #[test]
    fn repositories_with_the_latest_changes_come_first() {
        let store = Store::open_in_memory().unwrap();
        let key = |name: &str| RepoKey::parse(&format!("github:o/{name}")).unwrap();
        for name in ["none", "old", "new", "left"] {
            store.note_repository(&key(name), 4, 1).unwrap();
        }
        for (name, at) in [("old", 100), ("new", 200), ("left", 300)] {
            let change = ChangeRequestState { repo: key(name), ..state('1', at, ChangeRequestStatus::Merged) };
            store.apply_change_request(&change, Some(4), 2).unwrap();
        }
        let gone =
            InstallationChange { installation_id: 4, added: vec![], removed: vec![key("left")], uninstalled: false };
        store.apply_installation(&gone, 3).unwrap();
        assert_eq!(store.repositories().unwrap(), [key("new"), key("old"), key("none")]);
        let change = ChangeRequestState { repo: key("old"), ..state('2', 400, ChangeRequestStatus::Open) };
        store.apply_change_request(&change, Some(4), 4).unwrap();
        assert_eq!(store.repositories().unwrap(), [key("old"), key("new"), key("none")]);
        // One of each installation first.
        for (name, id) in [("quiet", 5), ("quiet2", 5), ("x", 6)] {
            store.note_repository(&key(name), id, 5).unwrap();
        }
        let change = ChangeRequestState { repo: key("x"), ..state('3', 300, ChangeRequestStatus::Open) };
        store.apply_change_request(&change, Some(6), 6).unwrap();
        let all = ["old", "x", "quiet", "new", "quiet2", "none"].map(key);
        assert_eq!(store.repositories().unwrap(), all);
    }

    /// With more installations than places the same ones would have them at
    /// every start.
    #[test]
    fn who_was_looked_at_longest_ago_comes_first() {
        let store = Store::open_in_memory().unwrap();
        let key = |name: &str| RepoKey::new(Provider::Github, "o", name).unwrap();
        for (name, id) in [("a", 1), ("a2", 1), ("b", 2), ("c", 3)] {
            store.note_repository(&key(name), id, 1).unwrap();
        }
        let looked = |name: &str, at: i64| {
            let (delivery_id, provider) = (crate::look_id(&key(name), at), Provider::Github);
            let ev = crate::NewEvent {
                provider,
                delivery_id: &delivery_id,
                kind: CATCH_UP,
                payload: b"{}",
                received_at_ms: at,
            };
            store.append_event(&ev).unwrap();
        };
        assert_eq!(store.repositories().unwrap(), ["a", "b", "c", "a2"].map(key));
        looked("a", 5);
        assert_eq!(store.repositories().unwrap(), ["b", "c", "a", "a2"].map(key));
        // By its last one, whichever of its repositories that was.
        looked("b", 6);
        looked("c", 7);
        looked("a2", 8);
        assert_eq!(store.repositories().unwrap(), ["b", "c", "a", "a2"].map(key));
        looked("b", 9);
        assert_eq!(store.repositories().unwrap(), ["c", "a", "b", "a2"].map(key));
        // One found by a look is none itself.
        let found = format!("catch-up:{}#1@2", key("c"));
        let ev = crate::NewEvent {
            provider: Provider::Github,
            delivery_id: &found,
            kind: CATCH_UP,
            payload: b"{}",
            received_at_ms: 99,
        };
        store.append_event(&ev).unwrap();
        assert_eq!(store.repositories().unwrap(), ["c", "a", "b", "a2"].map(key));
    }

    #[test]
    fn out_of_order_updates_never_win() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(
            store.apply_change_request(&state('2', 200, ChangeRequestStatus::Open), Some(9), 5).unwrap(),
            ApplyOutcome::Applied
        );
        // An older delivery arriving later is dropped.
        assert_eq!(
            store.apply_change_request(&state('1', 100, ChangeRequestStatus::Open), None, 6).unwrap(),
            ApplyOutcome::Stale
        );
        // A retry of the same event (same sequence) applies again, so the
        // worker carries on with it; the stored state is unchanged.
        assert_eq!(
            store.apply_change_request(&state('2', 200, ChangeRequestStatus::Open), None, 5).unwrap(),
            ApplyOutcome::Applied
        );
        assert_eq!(store.change_request(&repo(), 1).unwrap().unwrap().head_sha, "2".repeat(40));
        // Same provider timestamp, later arrival: the later one wins.
        assert_eq!(
            store.apply_change_request(&state('3', 200, ChangeRequestStatus::Open), None, 7).unwrap(),
            ApplyOutcome::Applied
        );
        let got = store.change_request(&repo(), 1).unwrap().unwrap();
        assert_eq!(got.head_sha, "3".repeat(40));
        assert_eq!(store.open_change_requests(&repo()).unwrap().len(), 1);
        store.apply_change_request(&state('3', 300, ChangeRequestStatus::Merged), None, 8).unwrap();
        assert!(store.open_change_requests(&repo()).unwrap().is_empty());
    }

    #[test]
    fn installations_track_access() {
        let store = Store::open_in_memory().unwrap();
        let add = InstallationChange { installation_id: 4, added: vec![repo()], removed: vec![], uninstalled: false };
        store.apply_installation(&add, 1).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), Some(4));
        let gone = InstallationChange { installation_id: 4, added: vec![], removed: vec![], uninstalled: true };
        store.apply_installation(&gone, 2).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), None);
        // A late "added" delivery older than the uninstall does not revive it.
        store.apply_installation(&add, 1).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), None);
    }

    /// Neither the event that the old installation is gone nor the one that
    /// there is a new one arrived.
    #[test]
    fn an_event_of_another_installation_says_the_app_was_installed_anew() {
        let store = Store::open_in_memory().unwrap();
        let of = |id: u64| InstallationChange {
            installation_id: id,
            added: vec![repo()],
            removed: vec![],
            uninstalled: false,
        };
        store.apply_installation(&of(4), 5).unwrap();
        store.note_repository(&repo(), 9, 5).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), Some(4), "no newer than what is known");
        store.note_repository(&repo(), 9, 6).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), Some(9));
        // What the old one still had on its way comes too late.
        let gone = InstallationChange { added: vec![], uninstalled: true, ..of(4) };
        store.apply_installation(&gone, 7).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), Some(9));
        // Only the last of the two was lost.
        let gone = InstallationChange { added: vec![], uninstalled: true, ..of(9) };
        store.apply_installation(&gone, 8).unwrap();
        store.note_repository(&repo(), 9, 9).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), None, "its own late event revives nothing");
        store.note_repository(&repo(), 12, 10).unwrap();
        assert_eq!(store.installation_for(&repo()).unwrap(), Some(12));
    }

    #[test]
    fn a_repository_resumes_only_for_the_installation_that_was_asked_about() {
        let store = Store::open_in_memory().unwrap();
        let change =
            |id, removed| InstallationChange { installation_id: id, added: vec![], removed, uninstalled: false };
        let paused = |s: &Store| (s.installation_for(&repo()).unwrap(), s.paused_installation(&repo()).unwrap());
        assert_eq!(paused(&store), (None, None));
        store.apply_installation(&change(4, vec![repo()]), 10).unwrap();
        assert_eq!(paused(&store), (None, Some(4)));
        store.resume_repository(&repo(), 9, 11).unwrap();
        assert_eq!(paused(&store), (None, Some(4)), "another one's answer");
        // Asked because of an old event: what came before the last that is
        // known stays too old.
        store.resume_repository(&repo(), 4, 5).unwrap();
        assert_eq!(paused(&store), (Some(4), None));
        store.apply_installation(&change(4, vec![repo()]), 7).unwrap();
        assert_eq!(paused(&store), (Some(4), None));
        // Because of a new one: so does what came before that.
        store.apply_installation(&change(4, vec![repo()]), 12).unwrap();
        store.resume_repository(&repo(), 4, 20).unwrap();
        store.apply_installation(&change(4, vec![repo()]), 15).unwrap();
        assert_eq!(paused(&store), (Some(4), None));
        store.apply_installation(&change(4, vec![repo()]), 21).unwrap();
        assert_eq!(paused(&store), (None, Some(4)));
    }

    #[test]
    fn paused_repositories_come_one_of_each_installation_first() {
        let store = Store::open_in_memory().unwrap();
        let key = |name: &str| RepoKey::parse(&format!("github:o/{name}")).unwrap();
        for (seq, id, names) in [(1, 4, ["a", "b"]), (2, 5, ["c", "d"])] {
            let removed = names.map(key).to_vec();
            let gone = InstallationChange { installation_id: id, added: vec![], removed, uninstalled: true };
            store.apply_installation(&gone, seq).unwrap();
        }
        store.note_repository(&key("read"), 6, 3).unwrap();
        // One whose name another repository has by now.
        store.conn.execute("INSERT INTO repositories VALUES ('github:o/a#7', 7, 0, 4)", []).unwrap();
        store.conn.execute("INSERT INTO repositories VALUES ('github:o/read#8', 8, 1, 5)", []).unwrap();
        assert_eq!(store.repositories().unwrap(), [key("read")]);
        let all = [("c", 5), ("a", 4), ("d", 5), ("b", 4)].map(|(name, id)| (key(name), id));
        assert_eq!(store.paused_repositories().unwrap(), all);
    }

    #[test]
    fn recent_passports_keeps_the_latest_of_each_change() {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoKey::new(Provider::Github, "roma", "fixture").unwrap();
        let passport = |number: u64, head: char| ChangePassport {
            schema: rivet_core::passport::PASSPORT_SCHEMA.into(),
            repo: repo.clone(),
            number: Some(number),
            base_sha: "b".repeat(40),
            head_sha: head.to_string().repeat(40),
            changed_files: vec![],
            changed_symbols: vec![],
            affected_modules: vec![],
            downstream_consumers: vec![],
            related_changes: vec![],
            constraints: vec![],
            required_validation: vec![],
            completed_validation: vec![],
            ci_risk: vec![],
            ci_failures: vec![],
            collisions: vec![],
            unknowns: vec![],
            stats: Default::default(),
        };
        store.save_passport(&passport(1, 'a'), 10).unwrap();
        store.save_passport(&passport(2, 'c'), 20).unwrap();
        store.save_passport(&passport(1, 'd'), 30).unwrap();
        let got: Vec<(Option<u64>, String)> =
            store.recent_passports(&repo, 10).unwrap().into_iter().map(|p| (p.number, p.head_sha)).collect();
        assert_eq!(got, [(Some(1), "d".repeat(40)), (Some(2), "c".repeat(40))]);
        assert_eq!(store.recent_passports(&repo, 1).unwrap().len(), 1);
    }
}
