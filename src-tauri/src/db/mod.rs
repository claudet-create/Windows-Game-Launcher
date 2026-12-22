pub mod accounts;
pub mod game_prefs;
pub mod games;
pub mod installs;
pub mod queue;
pub mod settings;

use std::path::Path;

pub use rusqlite::Connection;

const MIGRATIONS: &[&str] = &[
    // v1
    r#"
    CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE games (
        store TEXT NOT NULL,
        store_game_id TEXT NOT NULL,
        title TEXT NOT NULL,
        art_url TEXT,
        install_size INTEGER,
        third_party TEXT,
        extra_json TEXT,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (store, store_game_id)
    );
    CREATE TABLE installs (
        store TEXT NOT NULL,
        store_game_id TEXT NOT NULL,
        path TEXT NOT NULL,
        build TEXT NOT NULL,
        size INTEGER NOT NULL,
        installed_at INTEGER NOT NULL,
        PRIMARY KEY (store, store_game_id)
    );
    CREATE TABLE queue (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        store TEXT NOT NULL,
        store_game_id TEXT NOT NULL,
        dir TEXT NOT NULL,
        position INTEGER NOT NULL,
        state TEXT NOT NULL DEFAULT 'queued',
        bytes_done INTEGER NOT NULL DEFAULT 0,
        bytes_total INTEGER NOT NULL DEFAULT 0,
        error TEXT,
        kind TEXT NOT NULL
    );
    "#,
    // v2
    r#"
    CREATE TABLE accounts (
        store TEXT NOT NULL,
        account_id TEXT NOT NULL,
        display_name TEXT NOT NULL,
        added_at INTEGER NOT NULL,
        PRIMARY KEY (store, account_id)
    );
    ALTER TABLE games ADD COLUMN owners TEXT;
    ALTER TABLE installs ADD COLUMN account_id TEXT;
    ALTER TABLE queue ADD COLUMN account_id TEXT;
    "#,
];

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version: usize = conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
        conn.execute_batch(&format!("BEGIN; {sql} PRAGMA user_version = {}; COMMIT;", i + 1))?;
    }
    Ok(())
}

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    // Set first so even the journal-mode switch waits for another writer instead of failing.
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    migrate(&conn)?;
    Ok(conn)
}

pub fn open_in_memory() -> rusqlite::Result<Connection> {
    let conn = Connection::open_in_memory()?;
    migrate(&conn)?;
    Ok(conn)
}

pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})")).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(1)).unwrap().map(|c| c.unwrap()).collect()
    }

    fn assert_v2_schema(conn: &Connection) {
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 2);
        assert!(columns(conn, "games").contains(&"owners".to_string()));
        assert!(columns(conn, "installs").contains(&"account_id".to_string()));
        assert!(columns(conn, "queue").contains(&"account_id".to_string()));
        assert_eq!(columns(conn, "accounts"), vec!["store", "account_id", "display_name", "added_at"]);
    }

    #[test]
    fn a_write_waits_for_another_connections_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wgl.db");
        let a = open(&path).unwrap();
        let b = open(&path).unwrap();
        let id = queue::insert(
            &a,
            &queue::NewQueueRow { store: "epic".into(), store_game_id: "g".into(), dir: "d".into(), position: 0, kind: "install".into(), bytes_total: 1, account_id: None },
        )
        .unwrap();
        a.execute_batch("BEGIN IMMEDIATE").unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            a.execute_batch("COMMIT").unwrap();
        });
        queue::update_state(&b, id, "failed", Some("boom")).unwrap();
        t.join().unwrap();
        assert_eq!(queue::list_ordered(&b).unwrap()[0].state, "failed");
    }

    #[test]
    fn migrations_set_user_version_2_with_account_columns() {
        assert_v2_schema(&open_in_memory().unwrap());
    }

    #[test]
    fn a_v1_database_is_upgraded_to_v2_keeping_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wgl.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!("BEGIN; {} PRAGMA user_version = 1; COMMIT;", MIGRATIONS[0])).unwrap();
            conn.execute(
                "INSERT INTO games(store, store_game_id, title, updated_at) VALUES ('epic', 'g', 'G', 1)",
                [],
            )
            .unwrap();
        }
        let conn = open(&path).unwrap();
        assert_v2_schema(&conn);
        let title: String = conn.query_row("SELECT title FROM games WHERE store_game_id='g'", [], |r| r.get(0)).unwrap();
        assert_eq!(title, "G");
    }

    #[test]
    fn reopening_a_file_db_keeps_version_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wgl.db");
        {
            let conn = open(&path).unwrap();
            conn.execute("INSERT INTO settings(key, value) VALUES ('k', 'v')", []).unwrap();
        }
        let conn = open(&path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 2);
        let val: String = conn.query_row("SELECT value FROM settings WHERE key='k'", [], |r| r.get(0)).unwrap();
        assert_eq!(val, "v");
    }
}
