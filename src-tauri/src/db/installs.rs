use rusqlite::{params, Connection, OptionalExtension, Row};

use super::now_unix;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallRow {
    pub store: String,
    pub store_game_id: String,
    pub path: String,
    pub build: String,
    pub size: i64,
    /// The linked account that installed the game (None for rows from before accounts existed).
    pub account_id: Option<String>,
}

fn from_row(r: &Row) -> rusqlite::Result<InstallRow> {
    Ok(InstallRow {
        store: r.get(0)?,
        store_game_id: r.get(1)?,
        path: r.get(2)?,
        build: r.get(3)?,
        size: r.get(4)?,
        account_id: r.get(5)?,
    })
}

pub fn get(conn: &Connection, store: &str, store_game_id: &str) -> rusqlite::Result<Option<InstallRow>> {
    conn.query_row(
        "SELECT store, store_game_id, path, build, size, account_id FROM installs WHERE store = ?1 AND store_game_id = ?2",
        params![store, store_game_id],
        from_row,
    )
    .optional()
}

pub fn put(conn: &Connection, i: &InstallRow) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO installs(store, store_game_id, path, build, size, installed_at, account_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(store, store_game_id) DO UPDATE SET path = excluded.path, build = excluded.build,
            size = excluded.size, installed_at = excluded.installed_at, account_id = excluded.account_id",
        params![i.store, i.store_game_id, i.path, i.build, i.size, now_unix(), i.account_id],
    )?;
    Ok(())
}

pub fn delete(conn: &Connection, store: &str, store_game_id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM installs WHERE store = ?1 AND store_game_id = ?2", params![store, store_game_id])?;
    Ok(())
}

pub fn list(conn: &Connection) -> rusqlite::Result<Vec<InstallRow>> {
    let mut stmt = conn.prepare("SELECT store, store_game_id, path, build, size, account_id FROM installs")?;
    let rows = stmt.query_map([], from_row)?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;

    #[test]
    fn put_get_list_delete() {
        let conn = open_in_memory().unwrap();
        let i = InstallRow {
            store: "epic".into(),
            store_game_id: "a".into(),
            path: r"C:\Games\WGL\Epic\A".into(),
            build: "1.0".into(),
            size: 123,
            account_id: Some("acc1".into()),
        };
        put(&conn, &i).unwrap();
        assert_eq!(get(&conn, "epic", "a").unwrap(), Some(i.clone()));
        assert_eq!(list(&conn).unwrap(), vec![i]);
        delete(&conn, "epic", "a").unwrap();
        assert_eq!(get(&conn, "epic", "a").unwrap(), None);
    }

    #[test]
    fn put_twice_updates_build() {
        let conn = open_in_memory().unwrap();
        let mut i = InstallRow { store: "epic".into(), store_game_id: "a".into(), path: "p".into(), build: "1".into(), size: 1, account_id: None };
        put(&conn, &i).unwrap();
        i.build = "2".into();
        put(&conn, &i).unwrap();
        assert_eq!(get(&conn, "epic", "a").unwrap().unwrap().build, "2");
    }
}
