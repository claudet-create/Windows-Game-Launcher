use rusqlite::{params, Connection, Row};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewQueueRow {
    pub store: String,
    pub store_game_id: String,
    pub dir: String,
    pub position: i64,
    pub kind: String,
    pub bytes_total: i64,
    pub account_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueRow {
    pub id: i64,
    pub store: String,
    pub store_game_id: String,
    pub dir: String,
    pub position: i64,
    /// queued | active | paused | failed | done
    pub state: String,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub error: Option<String>,
    /// install | update | repair
    pub kind: String,
    pub account_id: Option<String>,
}

fn from_row(r: &Row) -> rusqlite::Result<QueueRow> {
    Ok(QueueRow {
        id: r.get(0)?,
        store: r.get(1)?,
        store_game_id: r.get(2)?,
        dir: r.get(3)?,
        position: r.get(4)?,
        state: r.get(5)?,
        bytes_done: r.get(6)?,
        bytes_total: r.get(7)?,
        error: r.get(8)?,
        kind: r.get(9)?,
        account_id: r.get(10)?,
    })
}

pub fn insert(conn: &Connection, row: &NewQueueRow) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO queue(store, store_game_id, dir, position, kind, bytes_total, account_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![row.store, row.store_game_id, row.dir, row.position, row.kind, row.bytes_total, row.account_id],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn list_ordered(conn: &Connection) -> rusqlite::Result<Vec<QueueRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, store, store_game_id, dir, position, state, bytes_done, bytes_total, error, kind, account_id
         FROM queue ORDER BY position, id",
    )?;
    let rows = stmt.query_map([], from_row)?;
    rows.collect()
}

pub fn update_state(conn: &Connection, id: i64, state: &str, error: Option<&str>) -> rusqlite::Result<()> {
    conn.execute("UPDATE queue SET state = ?2, error = ?3 WHERE id = ?1", params![id, state, error])?;
    Ok(())
}

pub fn update_progress(conn: &Connection, id: i64, bytes_done: i64, bytes_total: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE queue SET bytes_done = ?2, bytes_total = ?3 WHERE id = ?1",
        params![id, bytes_done, bytes_total],
    )?;
    Ok(())
}

pub fn set_position(conn: &Connection, id: i64, position: i64) -> rusqlite::Result<()> {
    conn.execute("UPDATE queue SET position = ?2 WHERE id = ?1", params![id, position])?;
    Ok(())
}

pub fn delete(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM queue WHERE id = ?1", params![id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;

    fn row(id: &str, pos: i64) -> NewQueueRow {
        NewQueueRow {
            store: "epic".into(),
            store_game_id: id.into(),
            dir: format!(r"C:\Games\WGL\Epic\{id}"),
            position: pos,
            kind: "install".into(),
            bytes_total: 100,
            account_id: None,
        }
    }

    #[test]
    fn list_ordered_returns_rows_by_position() {
        let conn = open_in_memory().unwrap();
        insert(&conn, &row("c", 2)).unwrap();
        insert(&conn, &row("a", 0)).unwrap();
        insert(&conn, &row("b", 1)).unwrap();
        let ids: Vec<String> = list_ordered(&conn).unwrap().into_iter().map(|r| r.store_game_id).collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn new_rows_are_queued_with_zero_progress() {
        let conn = open_in_memory().unwrap();
        let id = insert(&conn, &row("a", 0)).unwrap();
        let r = &list_ordered(&conn).unwrap()[0];
        assert_eq!(r.id, id);
        assert_eq!(r.state, "queued");
        assert_eq!(r.bytes_done, 0);
        assert_eq!(r.error, None);
    }

    #[test]
    fn update_state_progress_position_and_delete() {
        let conn = open_in_memory().unwrap();
        let id = insert(&conn, &row("a", 0)).unwrap();
        update_state(&conn, id, "paused", Some("not enough disk space")).unwrap();
        update_progress(&conn, id, 42, 100).unwrap();
        set_position(&conn, id, 5).unwrap();
        let r = &list_ordered(&conn).unwrap()[0];
        assert_eq!((r.state.as_str(), r.error.as_deref(), r.bytes_done, r.position), ("paused", Some("not enough disk space"), 42, 5));
        delete(&conn, id).unwrap();
        assert!(list_ordered(&conn).unwrap().is_empty());
    }
}
