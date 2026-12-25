//! Which repository a name stands for.
//!
//! Everything here is stored by a repository's name, and a name can change
//! hands: an account is renamed or deleted, and someone else takes its name
//! and makes a repository of the same name. They must not see what is known
//! of the old one. So the provider's own id of each repository is kept with
//! the name it is stored under. When an event names a repository by another
//! id than before, what is stored under the name is set aside, under a name
//! no repository can have. What is known of the id moves to the name it has
//! now, wherever it was: a renamed repository keeps its history, and so does
//! one that gets its old name back. Nothing is deleted.

use crate::{AT_ONCE, Result, Store, int};
use rivet_core::RepoKey;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// Every table that keeps something by the name of a repository. A test
/// compares it with the schema.
const TABLES: [&str; 8] =
    ["repositories", "change_requests", "passports", "pushes", "ci_runs", "ci_checks", "flow_marks", "work_results"];

/// A repository as an event names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenRepository {
    /// Its name now.
    pub repo: RepoKey,
    /// The provider's id, which stays when the name changes.
    pub provider_id: u64,
    /// The installation that sent the event.
    pub installation_id: Option<u64>,
}

/// What an event's name for a repository changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameChange {
    /// Nothing: the name stands for this repository already.
    Nothing,
    /// The name was new, or what it has is this repository's.
    New,
    /// The name stands for this repository from now on.
    Moves {
        /// Another one has it now.
        taken: bool,
        /// The name this repository had until now.
        from: Option<RepoKey>,
    },
}

fn rename(conn: &Connection, from: &str, to: &str) -> Result<()> {
    for table in TABLES {
        conn.execute(&format!("UPDATE {table} SET repo = ?2 WHERE repo = ?1"), [from, to])?;
    }
    Ok(())
}

/// The id that has this name, and where this id is kept.
fn kept(conn: &Connection, name: &str, id: i64) -> Result<(Option<i64>, Option<String>)> {
    let holder = conn.query_row("SELECT provider_id FROM repository_ids WHERE repo = ?1", [name], |r| r.get(0));
    let place = conn.query_row("SELECT repo FROM repository_ids WHERE provider_id = ?1", [id], |r| r.get(0));
    Ok((holder.optional()?, place.optional()?))
}

fn name_change(conn: &Connection, seen: &SeenRepository) -> Result<NameChange> {
    let (name, id) = (seen.repo.to_string(), int(seen.provider_id)?);
    let (holder, place) = kept(conn, &name, id)?;
    if holder == Some(id) {
        return Ok(NameChange::Nothing);
    }
    if holder.is_none() && place.is_none() {
        // Stored before ids were. The same installation is the same
        // owner. Another may be the same owner's too, who then starts
        // afresh once: better than to show a stranger what isn't theirs.
        let sql = "SELECT installation_id FROM repositories WHERE repo = ?1";
        let known: Option<i64> = conn.query_row(sql, [&name], |r| r.get(0)).optional()?;
        let now = seen.installation_id.map(int).transpose()?;
        if known.is_none() || now.is_none() || known == now {
            return Ok(NameChange::New);
        }
    }
    // One that was set aside had no name.
    let from = place.and_then(|p| RepoKey::parse(&p).ok());
    Ok(NameChange::Moves { taken: holder.is_some(), from })
}

impl Store {
    /// The provider's id of the repository that this name stands for here.
    pub fn provider_id(&self, repo: &RepoKey) -> Result<Option<u64>> {
        let sql = "SELECT provider_id FROM repository_ids WHERE repo = ?1";
        let id: Option<i64> = self.conn.query_row(sql, [repo.to_string()], |r| r.get(0)).optional()?;
        Ok(id.and_then(|id| u64::try_from(id).ok()))
    }

    /// What [`Store::recognize`] will change for this repository.
    pub fn name_change(&self, seen: &SeenRepository) -> Result<NameChange> {
        name_change(&self.conn, seen)
    }

    /// As [`Store::recognize`] for each of these, up to the first whose name
    /// moves, but many at once. Returns how many it did.
    pub fn recognize_new(&mut self, all: &[SeenRepository]) -> Result<usize> {
        let mut done = 0;
        loop {
            match all.get(done).map(|seen| self.name_change(seen)).transpose()? {
                Some(NameChange::Nothing) => done += 1, // nearly always, and nothing to write
                Some(NameChange::New) => break,
                Some(NameChange::Moves { .. }) | None => return Ok(done),
            }
        }
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for seen in all.iter().skip(done).take(AT_ONCE) {
            match name_change(&tx, seen)? {
                NameChange::Nothing => {}
                NameChange::New => {
                    let new = params![int(seen.provider_id)?, seen.repo.to_string()];
                    tx.execute("INSERT INTO repository_ids (provider_id, repo) VALUES (?1, ?2)", new)?;
                }
                NameChange::Moves { .. } => break,
            }
            done += 1;
        }
        tx.commit()?;
        Ok(done)
    }

    /// Makes the name stand for this repository from now on: sets aside what
    /// is stored of another, and moves here what is known of this one.
    pub fn recognize(&mut self, seen: &SeenRepository, seq: i64) -> Result<()> {
        let change = self.name_change(seen)?;
        if change == NameChange::Nothing {
            return Ok(()); // nearly always, and nothing to write
        }
        let (name, id) = (seen.repo.to_string(), int(seen.provider_id)?);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (holder, place) = kept(&tx, &name, id)?;
        if change != NameChange::New {
            // `#` is in no repository's name.
            let aside = holder.map_or_else(|| format!("{name}#before-{seq}"), |other| format!("{name}#{other}"));
            rename(&tx, &name, &aside)?;
            tx.execute("UPDATE repository_ids SET repo = ?2 WHERE repo = ?1", [&name, &aside])?;
        }
        if let Some(place) = place {
            rename(&tx, &place, &name)?;
        }
        tx.execute(
            "INSERT INTO repository_ids (provider_id, repo) VALUES (?1, ?2)
             ON CONFLICT (provider_id) DO UPDATE SET repo = excluded.repo",
            params![id, name],
        )?;
        Ok(tx.commit()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_with_a_repository_is_known() {
        let s = Store::open_in_memory().unwrap();
        let sql = "SELECT m.name FROM sqlite_master m, pragma_table_info(m.name) c
                   WHERE m.type = 'table' AND c.name = 'repo' AND m.name <> 'repository_ids' ORDER BY 1";
        let mut q = s.conn.prepare(sql).unwrap();
        let found: Vec<String> = q.query_map([], |r| r.get(0)).unwrap().map(|n| n.unwrap()).collect();
        let mut listed = TABLES.to_vec();
        listed.sort_unstable();
        assert_eq!(found, listed);
    }

    /// Whatever is renamed, moved or taken over, and in whatever order it is
    /// heard: under a name is all that is known of the one that has it, and
    /// nothing else.
    #[test]
    fn a_name_has_all_of_its_repository_and_nothing_of_another() {
        use rivet_core::{ChangeRequestState, ChangeRequestStatus};
        let mut s = Store::open_in_memory().unwrap();
        let mut random = 7_u64;
        let mut below = |n: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % n
        };
        let mut sent: [Vec<String>; 4] = Default::default();
        for seq in 1..=800 {
            let (id, name) = (below(4), below(3));
            let repo = RepoKey::parse(&format!("github:o{name}/r")).unwrap();
            let seen = SeenRepository { repo: repo.clone(), provider_id: id + 100, installation_id: Some(below(2)) };
            s.recognize(&seen, seq).unwrap();
            assert_eq!(s.name_change(&seen).unwrap(), NameChange::Nothing);
            let mine = &mut sent[usize::try_from(id).unwrap()];
            let state = ChangeRequestState {
                repo: repo.clone(),
                number: mine.len() as u64 + 1,
                title: format!("{id}: {seq}"),
                status: ChangeRequestStatus::Open,
                draft: false,
                base_ref: "main".into(),
                base_sha: "b".repeat(40),
                head_ref: "f".into(),
                head_sha: "a".repeat(40),
                updated_at_ms: seq,
            };
            s.apply_change_request(&state, seen.installation_id, seq).unwrap();
            mine.push(state.title);
            let there = s.open_change_requests(&repo).unwrap();
            assert_eq!(there.into_iter().map(|c| c.title).collect::<Vec<_>>(), *mine, "{seq}");
        }
        let all: i64 = s.conn.query_row("SELECT COUNT(*) FROM change_requests", [], |r| r.get(0)).unwrap();
        assert_eq!(all, 800, "nothing is lost");
    }

    /// Whatever stops a renaming, at whichever table: a part of what is known
    /// under one name and a part under the other would be mixed up for good.
    #[test]
    fn a_renaming_that_fails_changes_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        let named = |name: &str, provider_id| SeenRepository {
            repo: RepoKey::parse(&format!("github:roma/{name}")).unwrap(),
            provider_id,
            installation_id: Some(1),
        };
        let columns = |s: &Store, table: &str| -> Vec<String> {
            let mut q = s.conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let n = q.column_count();
            let text = |r: &rusqlite::Row<'_>, i| r.get::<_, rusqlite::types::Value>(i).map(|v| format!("{v:?}"));
            let rows = q.query_map([], |r| (0..n).map(|i| text(r, i)).collect::<rusqlite::Result<Vec<_>>>()).unwrap();
            rows.map(|r| r.unwrap().join(" ")).collect()
        };
        let all = |s: &Store| TABLES.iter().chain(&["repository_ids"]).map(|t| columns(s, t)).collect::<Vec<_>>();
        for (name, id) in [("a", 1), ("b", 2)] {
            let seen = named(name, id);
            s.recognize(&seen, 1).unwrap();
            // A row in every table, whatever else it holds.
            s.conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON").unwrap();
            for table in TABLES {
                let mut q = s.conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')")).unwrap();
                let names: Vec<String> = q.query_map([], |r| r.get(0)).unwrap().map(|n| n.unwrap()).collect();
                let value = |n: &String| if n == "repo" { format!("'{}'", seen.repo) } else { id.to_string() };
                let values: Vec<String> = names.iter().map(value).collect();
                let sql = format!("INSERT INTO {table} ({}) VALUES ({})", names.join(","), values.join(","));
                s.conn.execute(&sql, []).unwrap();
            }
        }
        let before = all(&s);
        assert!(before.iter().all(|rows| rows.len() == 2), "{before:?}");
        // The first repository takes the name of the second.
        for table in TABLES.iter().chain(&["repository_ids"]) {
            for (name, what) in [("aside", "NEW.repo LIKE '%#%'"), ("here", "NEW.repo = 'github:roma/b'")] {
                let stop = format!(
                    "CREATE TEMP TRIGGER stop BEFORE UPDATE ON main.{table} WHEN {what}
                     BEGIN SELECT RAISE(ABORT, 'stopped'); END"
                );
                s.conn.execute_batch(&stop).unwrap();
                assert!(s.recognize(&named("b", 1), 9).is_err(), "{table} {name}");
                s.conn.execute_batch("DROP TRIGGER stop").unwrap();
                assert_eq!(all(&s), before, "{table} {name}");
            }
        }
        s.recognize(&named("b", 1), 9).unwrap();
        assert!(all(&s).iter().zip(&before).all(|(now, old)| now != old));
    }

    /// Many at once end as one by one, whatever a list says, and however
    /// often a name is in it.
    #[test]
    fn many_at_once_end_as_one_by_one() {
        let mut random = 11_u64;
        let mut below = |n: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % n
        };
        let mut both = [Store::open_in_memory().unwrap(), Store::open_in_memory().unwrap()];
        for seq in 1..=300 {
            let list: Vec<SeenRepository> = (0..=below(6))
                .map(|_| SeenRepository {
                    repo: RepoKey::parse(&format!("github:o{}/r", below(30))).unwrap(),
                    provider_id: below(30) + 100,
                    installation_id: Some(below(2)),
                })
                .collect();
            // Some are known from before the ids were kept.
            let (old, by) = (RepoKey::parse(&format!("github:o{}/r", below(30))).unwrap(), below(2));
            both.iter().for_each(|s| s.note_repository(&old, by, seq).unwrap());
            for seen in &list {
                both[0].recognize(seen, seq).unwrap();
            }
            let mut next = 0;
            while next < list.len() {
                match both[1].recognize_new(&list[next..]).unwrap() {
                    0 => {
                        both[1].recognize(&list[next], seq).unwrap();
                        next += 1;
                    }
                    n => next += n,
                }
            }
            let [one, many] = both.each_ref().map(|s| {
                let sql = "SELECT provider_id || ' ' || repo FROM repository_ids
                           UNION ALL SELECT repo || installation_id FROM repositories ORDER BY 1";
                let mut q = s.conn.prepare(sql).unwrap();
                q.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<Vec<String>>>().unwrap()
            });
            assert_eq!(one, many, "{seq}: {list:?}");
        }
    }

    #[test]
    fn a_name_set_aside_is_no_repositorys() {
        assert!(RepoKey::parse("github:roma/a#5").is_err());
        assert!(RepoKey::parse("github:roma/a#before-5").is_err());
    }
}
