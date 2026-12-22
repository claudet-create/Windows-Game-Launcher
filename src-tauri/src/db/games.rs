use rusqlite::{params, Connection};

use super::now_unix;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameRow {
    pub store: String,
    pub store_game_id: String,
    pub title: String,
    pub art_url: Option<String>,
    pub install_size: Option<i64>,
    pub third_party: Option<String>,
    pub extra_json: Option<String>,
    /// Ids of the linked accounts that own the game. An empty list means "not carried":
    /// upserts keep whatever owners are already stored.
    pub owners: Vec<String>,
}

fn owners_to_json(owners: &[String]) -> Option<String> {
    if owners.is_empty() {
        None
    } else {
        serde_json::to_string(owners).ok()
    }
}

fn owners_from_json(json: Option<String>) -> Vec<String> {
    json.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default()
}

fn upsert(conn: &Connection, g: &GameRow) -> rusqlite::Result<()> {
    // extra_json and owners are kept when the new row doesn't carry them
    // (extra_json is filled in later from manifests; owners are written by the account registry).
    conn.execute(
        "INSERT INTO games(store, store_game_id, title, art_url, install_size, third_party, extra_json, updated_at, owners)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(store, store_game_id) DO UPDATE SET
            title = excluded.title, art_url = excluded.art_url, install_size = excluded.install_size,
            third_party = excluded.third_party,
            extra_json = COALESCE(excluded.extra_json, games.extra_json),
            owners = COALESCE(excluded.owners, games.owners),
            updated_at = excluded.updated_at",
        params![
            g.store, g.store_game_id, g.title, g.art_url, g.install_size, g.third_party, g.extra_json, now_unix(),
            owners_to_json(&g.owners)
        ],
    )?;
    Ok(())
}

pub fn upsert_many(conn: &Connection, games: &[GameRow]) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for g in games {
        upsert(&tx, g)?;
    }
    tx.commit()
}

/// Makes the cached library of `store` exactly `games` (removes games no longer owned).
pub fn replace_store(conn: &Connection, store: &str, games: &[GameRow]) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for g in games {
        upsert(&tx, g)?;
    }
    let keep: std::collections::HashSet<&str> = games.iter().map(|g| g.store_game_id.as_str()).collect();
    let existing: Vec<String> = {
        let mut stmt = tx.prepare("SELECT store_game_id FROM games WHERE store = ?1")?;
        stmt.query_map(params![store], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for id in existing.iter().filter(|id| !keep.contains(id.as_str())) {
        tx.execute("DELETE FROM games WHERE store = ?1 AND store_game_id = ?2", params![store, id])?;
    }
    tx.commit()
}

/// Records what one account's library fetch returned: upserts `games` (their `owners` field is
/// ignored), adds `account_id` to the owners of every returned game, removes it from the games of
/// `store` it no longer returns, and deletes games of `store` that end up with no owners and no
/// install. Installed games without owners stay (the UI shows "Not in your library").
pub fn sync_account(conn: &Connection, store: &str, account_id: &str, games: &[GameRow]) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for g in games {
        upsert(&tx, &GameRow { owners: Vec::new(), ..g.clone() })?;
    }
    let returned: std::collections::HashSet<&str> = games.iter().map(|g| g.store_game_id.as_str()).collect();
    let all: Vec<(String, Option<String>)> = {
        let mut stmt = tx.prepare("SELECT store_game_id, owners FROM games WHERE store = ?1")?;
        stmt.query_map(params![store], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (game_id, json) in all {
        let mut owners = owners_from_json(json);
        let has = owners.iter().any(|o| o == account_id);
        let should = returned.contains(game_id.as_str());
        if has == should {
            continue;
        }
        if should {
            owners.push(account_id.to_string());
        } else {
            owners.retain(|o| o != account_id);
        }
        tx.execute(
            "UPDATE games SET owners = ?3 WHERE store = ?1 AND store_game_id = ?2",
            params![store, game_id, owners_to_json(&owners)],
        )?;
    }
    tx.execute(
        "DELETE FROM games WHERE store = ?1 AND (owners IS NULL OR owners = '[]')
         AND NOT EXISTS (SELECT 1 FROM installs i WHERE i.store = games.store AND i.store_game_id = games.store_game_id)",
        params![store],
    )?;
    tx.commit()
}

pub fn list_by_store(conn: &Connection, store: &str) -> rusqlite::Result<Vec<GameRow>> {
    let mut stmt = conn.prepare(
        "SELECT store, store_game_id, title, art_url, install_size, third_party, extra_json, owners
         FROM games WHERE store = ?1",
    )?;
    let rows = stmt.query_map(params![store], |r| {
        Ok(GameRow {
            store: r.get(0)?,
            store_game_id: r.get(1)?,
            title: r.get(2)?,
            art_url: r.get(3)?,
            install_size: r.get(4)?,
            third_party: r.get(5)?,
            extra_json: r.get(6)?,
            owners: owners_from_json(r.get(7)?),
        })
    })?;
    rows.collect()
}

pub fn delete(conn: &Connection, store: &str, store_game_id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM games WHERE store = ?1 AND store_game_id = ?2", params![store, store_game_id])?;
    Ok(())
}

pub fn set_extra_json(conn: &Connection, store: &str, store_game_id: &str, extra_json: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE games SET extra_json = ?3 WHERE store = ?1 AND store_game_id = ?2",
        params![store, store_game_id, extra_json],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;

    fn g(id: &str, title: &str) -> GameRow {
        GameRow {
            store: "epic".into(),
            store_game_id: id.into(),
            title: title.into(),
            art_url: None,
            install_size: Some(10),
            third_party: None,
            extra_json: None,
            owners: Vec::new(),
        }
    }

    #[test]
    fn owners_round_trip_and_are_kept_when_a_refresh_carries_none() {
        let conn = open_in_memory().unwrap();
        let mut owned = g("a", "A");
        owned.owners = vec!["acc1".into(), "acc2".into()];
        upsert_many(&conn, &[owned]).unwrap();
        // A later refresh without owners (empty vec) must not wipe them.
        upsert_many(&conn, &[g("a", "A2")]).unwrap();
        replace_store(&conn, "epic", &[g("a", "A3")]).unwrap();
        let row = &list_by_store(&conn, "epic").unwrap()[0];
        assert_eq!(row.title, "A3");
        assert_eq!(row.owners, vec!["acc1", "acc2"]);
        // ...but a refresh that does carry owners replaces them.
        let mut changed = g("a", "A3");
        changed.owners = vec!["acc2".into()];
        upsert_many(&conn, &[changed]).unwrap();
        assert_eq!(list_by_store(&conn, "epic").unwrap()[0].owners, vec!["acc2"]);
    }

    fn owners_of(conn: &Connection, id: &str) -> Option<Vec<String>> {
        list_by_store(conn, "epic").unwrap().into_iter().find(|r| r.store_game_id == id).map(|r| r.owners)
    }

    #[test]
    fn sync_account_sets_one_accounts_ownership_and_drops_unowned_uninstalled_games() {
        let conn = open_in_memory().unwrap();
        sync_account(&conn, "epic", "a1", &[g("a", "A"), g("b", "B"), g("c", "C")]).unwrap();
        sync_account(&conn, "epic", "a2", &[g("b", "B")]).unwrap();
        assert_eq!(owners_of(&conn, "a").unwrap(), vec!["a1"]);
        assert_eq!(owners_of(&conn, "b").unwrap(), vec!["a1", "a2"]);
        crate::db::installs::put(
            &conn,
            &crate::db::installs::InstallRow { store: "epic".into(), store_game_id: "c".into(), path: "p".into(), build: "1".into(), size: 1, account_id: None },
        )
        .unwrap();
        // a1 no longer returns a, b or c.
        sync_account(&conn, "epic", "a1", &[]).unwrap();
        assert_eq!(owners_of(&conn, "a"), None, "unowned and not installed: gone");
        assert_eq!(owners_of(&conn, "b").unwrap(), vec!["a2"]);
        assert_eq!(owners_of(&conn, "c").unwrap(), Vec::<String>::new(), "installed: stays without owners");
        // Syncing the same list twice doesn't duplicate an owner.
        sync_account(&conn, "epic", "a2", &[g("b", "B")]).unwrap();
        assert_eq!(owners_of(&conn, "b").unwrap(), vec!["a2"]);
    }

    #[test]
    fn upsert_many_replaces_an_existing_title() {
        let conn = open_in_memory().unwrap();
        upsert_many(&conn, &[g("a", "Old")]).unwrap();
        upsert_many(&conn, &[g("a", "New"), g("b", "Other")]).unwrap();
        let rows = list_by_store(&conn, "epic").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().find(|r| r.store_game_id == "a").unwrap().title, "New");
    }

    #[test]
    fn list_by_store_filters_other_stores() {
        let conn = open_in_memory().unwrap();
        let mut gog = g("x", "Gog game");
        gog.store = "gog".into();
        upsert_many(&conn, &[g("a", "Epic game"), gog]).unwrap();
        assert_eq!(list_by_store(&conn, "epic").unwrap().len(), 1);
    }

    #[test]
    fn replace_store_drops_games_no_longer_owned() {
        let conn = open_in_memory().unwrap();
        upsert_many(&conn, &[g("a", "A"), g("b", "B")]).unwrap();
        replace_store(&conn, "epic", &[g("b", "B")]).unwrap();
        let ids: Vec<_> = list_by_store(&conn, "epic").unwrap().into_iter().map(|r| r.store_game_id).collect();
        assert_eq!(ids, vec!["b"]);
    }
}
