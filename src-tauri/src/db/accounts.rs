use rusqlite::{params, Connection};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountRow {
    pub store: String,
    pub account_id: String,
    pub display_name: String,
    pub added_at: i64,
}

/// Inserts the account, or updates its display name (the original `added_at` is kept).
pub fn upsert(conn: &Connection, a: &AccountRow) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO accounts(store, account_id, display_name, added_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(store, account_id) DO UPDATE SET display_name = excluded.display_name",
        params![a.store, a.account_id, a.display_name, a.added_at],
    )?;
    Ok(())
}

pub fn list(conn: &Connection) -> rusqlite::Result<Vec<AccountRow>> {
    let mut stmt =
        conn.prepare("SELECT store, account_id, display_name, added_at FROM accounts ORDER BY added_at, rowid")?;
    let rows = stmt.query_map([], |r| {
        Ok(AccountRow { store: r.get(0)?, account_id: r.get(1)?, display_name: r.get(2)?, added_at: r.get(3)? })
    })?;
    rows.collect()
}

pub fn remove(conn: &Connection, store: &str, account_id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM accounts WHERE store = ?1 AND account_id = ?2", params![store, account_id])?;
    Ok(())
}

/// Renames an account id everywhere it is stored (accounts, games.owners, installs, queue) atomically.
pub fn rename(conn: &Connection, store: &str, from: &str, to: &str) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE accounts SET account_id = ?3 WHERE store = ?1 AND account_id = ?2",
        params![store, from, to],
    )?;
    tx.execute(
        "UPDATE installs SET account_id = ?3 WHERE store = ?1 AND account_id = ?2",
        params![store, from, to],
    )?;
    tx.execute("UPDATE queue SET account_id = ?3 WHERE store = ?1 AND account_id = ?2", params![store, from, to])?;
    let owned: Vec<(String, String)> = {
        let mut stmt = tx.prepare("SELECT store_game_id, owners FROM games WHERE store = ?1 AND owners IS NOT NULL")?;
        stmt.query_map(params![store], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (game_id, json) in owned {
        let Ok(mut owners) = serde_json::from_str::<Vec<String>>(&json) else { continue };
        if !owners.iter().any(|o| o == from) {
            continue;
        }
        for o in owners.iter_mut().filter(|o| o.as_str() == from) {
            *o = to.to_string();
        }
        let new_json = serde_json::to_string(&owners).unwrap_or(json);
        tx.execute(
            "UPDATE games SET owners = ?3 WHERE store = ?1 AND store_game_id = ?2",
            params![store, game_id, new_json],
        )?;
    }
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{games, installs, open_in_memory, queue};

    fn acc(store: &str, id: &str, name: &str, at: i64) -> AccountRow {
        AccountRow { store: store.into(), account_id: id.into(), display_name: name.into(), added_at: at }
    }

    #[test]
    fn upsert_list_remove_in_added_order() {
        let conn = open_in_memory().unwrap();
        upsert(&conn, &acc("epic", "b", "Second", 20)).unwrap();
        upsert(&conn, &acc("epic", "a", "First", 10)).unwrap();
        upsert(&conn, &acc("gog", "g", "Gog", 20)).unwrap();
        let ids: Vec<_> = list(&conn).unwrap().into_iter().map(|a| a.account_id).collect();
        assert_eq!(ids, vec!["a", "b", "g"]);
        // upserting again updates the name and keeps added_at
        upsert(&conn, &acc("epic", "a", "Renamed", 99)).unwrap();
        let a = list(&conn).unwrap().into_iter().find(|a| a.account_id == "a").unwrap();
        assert_eq!((a.display_name.as_str(), a.added_at), ("Renamed", 10));
        remove(&conn, "epic", "a").unwrap();
        assert_eq!(list(&conn).unwrap().len(), 2);
    }

    #[test]
    fn rename_rewrites_accounts_owners_installs_and_queue() {
        let conn = open_in_memory().unwrap();
        upsert(&conn, &acc("epic", "old", "Me", 1)).unwrap();
        upsert(&conn, &acc("epic", "other", "Other", 2)).unwrap();
        let game = |id: &str, owners: &[&str]| games::GameRow {
            store: "epic".into(),
            store_game_id: id.into(),
            title: id.into(),
            art_url: None,
            install_size: None,
            third_party: None,
            extra_json: None,
            owners: owners.iter().map(|s| s.to_string()).collect(),
        };
        games::upsert_many(&conn, &[game("a", &["old", "other"]), game("b", &["other"]), game("c", &[])]).unwrap();
        installs::put(
            &conn,
            &installs::InstallRow {
                store: "epic".into(),
                store_game_id: "a".into(),
                path: "p".into(),
                build: "1".into(),
                size: 1,
                account_id: Some("old".into()),
            },
        )
        .unwrap();
        queue::insert(
            &conn,
            &queue::NewQueueRow {
                store: "epic".into(),
                store_game_id: "a".into(),
                dir: "d".into(),
                position: 0,
                kind: "install".into(),
                bytes_total: 1,
                account_id: Some("old".into()),
            },
        )
        .unwrap();
        // Same id in another store must be untouched.
        upsert(&conn, &acc("gog", "old", "Gog me", 3)).unwrap();

        rename(&conn, "epic", "old", "new").unwrap();

        let ids: Vec<_> = list(&conn).unwrap().into_iter().map(|a| (a.store, a.account_id)).collect();
        assert!(ids.contains(&("epic".into(), "new".into())));
        assert!(!ids.contains(&("epic".into(), "old".into())));
        assert!(ids.contains(&("gog".into(), "old".into())));
        let rows = games::list_by_store(&conn, "epic").unwrap();
        let owners = |id: &str| rows.iter().find(|g| g.store_game_id == id).unwrap().owners.clone();
        assert_eq!(owners("a"), vec!["new", "other"]);
        assert_eq!(owners("b"), vec!["other"]);
        assert!(owners("c").is_empty());
        assert_eq!(installs::get(&conn, "epic", "a").unwrap().unwrap().account_id.as_deref(), Some("new"));
        assert_eq!(queue::list_ordered(&conn).unwrap()[0].account_id.as_deref(), Some("new"));
    }
}
