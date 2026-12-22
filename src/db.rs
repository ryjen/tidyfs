use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, Transaction};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ScanInfo {
    pub id: i64,
    pub root_path: PathBuf,
}

pub struct Database {
    conn: Connection,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating db directory {}", parent.display()))?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("opening sqlite database {}", path.display()))?;

        Ok(Self { conn })
    }

    pub fn migrate(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS scans (
              id INTEGER PRIMARY KEY,
              root_path TEXT NOT NULL,
              started_at INTEGER NOT NULL,
              finished_at INTEGER,
              status TEXT NOT NULL,
              one_file_system INTEGER NOT NULL DEFAULT 0,
              include_pseudo INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS entries (
              id INTEGER PRIMARY KEY,
              scan_id INTEGER NOT NULL,
              path TEXT NOT NULL,
              parent_path TEXT,
              name TEXT NOT NULL,
              entry_type TEXT NOT NULL,
              size_bytes INTEGER NOT NULL,
              allocated_size_bytes INTEGER NOT NULL,
              mtime INTEGER,
              atime INTEGER,
              ctime INTEGER,
              uid INTEGER,
              gid INTEGER,
              mode INTEGER,
              dev INTEGER,
              inode INTEGER,
              extension TEXT,
              symlink_target TEXT,
              FOREIGN KEY(scan_id) REFERENCES scans(id)
            );

            CREATE INDEX IF NOT EXISTS idx_entries_scan_path
              ON entries(scan_id, path);

            CREATE INDEX IF NOT EXISTS idx_entries_scan_parent
              ON entries(scan_id, parent_path);

            CREATE INDEX IF NOT EXISTS idx_entries_scan_size
              ON entries(scan_id, allocated_size_bytes DESC);

            CREATE TABLE IF NOT EXISTS directory_totals (
              scan_id INTEGER NOT NULL,
              path TEXT NOT NULL,
              total_size_bytes INTEGER NOT NULL,
              allocated_size_bytes INTEGER NOT NULL,
              file_count INTEGER NOT NULL,
              dir_count INTEGER NOT NULL,
              symlink_count INTEGER NOT NULL,
              max_mtime INTEGER,
              PRIMARY KEY(scan_id, path),
              FOREIGN KEY(scan_id) REFERENCES scans(id)
            );

            CREATE INDEX IF NOT EXISTS idx_directory_totals_size
              ON directory_totals(scan_id, allocated_size_bytes DESC);

            CREATE TABLE IF NOT EXISTS scan_errors (
              id INTEGER PRIMARY KEY,
              scan_id INTEGER NOT NULL,
              path TEXT,
              error TEXT NOT NULL,
              FOREIGN KEY(scan_id) REFERENCES scans(id)
            );

            CREATE TABLE IF NOT EXISTS classifications (
              id INTEGER PRIMARY KEY,
              scan_id INTEGER NOT NULL,
              path TEXT NOT NULL,
              label TEXT NOT NULL,
              confidence REAL NOT NULL,
              source TEXT NOT NULL,
              reason TEXT NOT NULL,
              FOREIGN KEY(scan_id) REFERENCES scans(id)
            );

            CREATE INDEX IF NOT EXISTS idx_classifications_scan_path
              ON classifications(scan_id, path);

            CREATE INDEX IF NOT EXISTS idx_classifications_scan_label
              ON classifications(scan_id, label);

            CREATE TABLE IF NOT EXISTS cleanup_candidates (
              id INTEGER PRIMARY KEY,
              scan_id INTEGER NOT NULL,
              path TEXT NOT NULL,
              size_bytes INTEGER NOT NULL,
              rule_id TEXT NOT NULL,
              rule_label TEXT NOT NULL,
              category TEXT NOT NULL,
              risk TEXT NOT NULL,
              action_type TEXT NOT NULL,
              reversible INTEGER NOT NULL,
              reason TEXT NOT NULL,
              blocked INTEGER NOT NULL DEFAULT 0,
              blocked_reason TEXT,
              created_at INTEGER NOT NULL,
              FOREIGN KEY(scan_id) REFERENCES scans(id)
            );

            CREATE INDEX IF NOT EXISTS idx_cleanup_candidates_scan_blocked
              ON cleanup_candidates(scan_id, blocked);

            CREATE INDEX IF NOT EXISTS idx_cleanup_candidates_scan_size
              ON cleanup_candidates(scan_id, size_bytes DESC);

            CREATE TABLE IF NOT EXISTS ai_recommendations (
              id INTEGER PRIMARY KEY,
              scan_id INTEGER NOT NULL,
              path TEXT NOT NULL,
              candidate_key TEXT NOT NULL,
              path_mode TEXT NOT NULL,
              max_allowed_risk TEXT NOT NULL,
              observation_digest TEXT NOT NULL,
              schema_version INTEGER NOT NULL,
              classification TEXT NOT NULL,
              confidence REAL NOT NULL,
              risk TEXT NOT NULL,
              recommended_action TEXT NOT NULL,
              rationale_json TEXT NOT NULL,
              caveats_json TEXT NOT NULL,
              provider TEXT NOT NULL,
              model TEXT NOT NULL,
              request_id TEXT,
              created_at INTEGER NOT NULL,
              FOREIGN KEY(scan_id) REFERENCES scans(id)
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_ai_recommendations_scan_path
              ON ai_recommendations(scan_id, path);

            CREATE INDEX IF NOT EXISTS idx_ai_recommendations_scan_created
              ON ai_recommendations(scan_id, created_at DESC);

            CREATE TABLE IF NOT EXISTS actions (
              id INTEGER PRIMARY KEY,
              timestamp INTEGER NOT NULL,
              scan_id INTEGER,
              candidate_id INTEGER,
              original_path TEXT NOT NULL,
              quarantine_path TEXT,
              action_type TEXT NOT NULL,
              size_bytes INTEGER,
              rule_id TEXT,
              risk TEXT,
              status TEXT NOT NULL,
              error TEXT,
              restored_at INTEGER,
              restore_error TEXT,
              payload_sha256 TEXT,
              identity_version TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_actions_timestamp
              ON actions(timestamp DESC);

            CREATE INDEX IF NOT EXISTS idx_actions_status
              ON actions(status);

            UPDATE actions
            SET status = 'moving'
            WHERE status = 'running';
            "#,
        )?;

        ensure_action_column(&self.conn, "payload_sha256", "TEXT")?;
        ensure_action_column(&self.conn, "identity_version", "TEXT")?;
        Ok(())
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        Ok(self.conn.transaction()?)
    }

    pub fn resolve_scan_id(&self, scan_id: Option<i64>) -> Result<i64> {
        match scan_id {
            Some(id) => Ok(id),
            None => Ok(self.latest_completed_scan()?.id),
        }
    }

    pub fn latest_completed_scan(&self) -> Result<ScanInfo> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, root_path
            FROM scans
            WHERE status = 'completed'
            ORDER BY finished_at DESC, id DESC
            LIMIT 1
            "#,
        )?;

        let mut rows = stmt.query([])?;
        let Some(row) = rows.next()? else {
            bail!("no completed scans found; run `tidyfs scan <path>` first");
        };

        Ok(ScanInfo {
            id: row.get(0)?,
            root_path: PathBuf::from(row.get::<_, String>(1)?),
        })
    }

    pub fn get_scan(&self, scan_id: i64) -> Result<ScanInfo> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, root_path
            FROM scans
            WHERE id = ?1
            "#,
        )?;

        let scan = stmt
            .query_row(params![scan_id], |row| {
                Ok(ScanInfo {
                    id: row.get(0)?,
                    root_path: PathBuf::from(row.get::<_, String>(1)?),
                })
            })
            .with_context(|| format!("scan id {scan_id} not found"))?;

        Ok(scan)
    }
}

fn ensure_action_column(connection: &Connection, column: &str, definition: &str) -> Result<()> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('actions') WHERE name = ?1)",
        params![column],
        |row| row.get(0),
    )?;
    if !exists {
        connection.execute(
            &format!("ALTER TABLE actions ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const LEGACY_ACTION_ID: i64 = 17;
    const INTERRUPTED_ACTION_ID: i64 = 18;
    const LEGACY_TIMESTAMP: i64 = 123;
    const LEGACY_PAYLOAD_SIZE: i64 = 4096;
    const LEGACY_ORIGINAL_PATH: &str = "/fixture/legacy-payload";
    const LEGACY_QUARANTINE_PATH: &str = "/fixture/legacy-quarantine";
    const LEGACY_ACTION_TYPE: &str = "quarantine";
    const QUARANTINED_STATUS: &str = "quarantined";
    const INTERRUPTED_STATUS: &str = "running";
    const RECOVERY_STATUS: &str = "moving";
    const INTEGRITY_OK: &str = "ok";

    // The pre-identity schema deliberately omits payload_sha256 and identity_version.
    const LEGACY_ACTIONS_SCHEMA: &str = r#"
        CREATE TABLE actions (
            id INTEGER PRIMARY KEY,
            timestamp INTEGER NOT NULL,
            scan_id INTEGER,
            candidate_id INTEGER,
            original_path TEXT NOT NULL,
            quarantine_path TEXT,
            action_type TEXT NOT NULL,
            size_bytes INTEGER,
            rule_id TEXT,
            risk TEXT,
            status TEXT NOT NULL,
            error TEXT,
            restored_at INTEGER,
            restore_error TEXT
        );
    "#;

    struct TemporaryLegacyStore(PathBuf);

    impl Drop for TemporaryLegacyStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn legacy_action_schema_upgrades_without_losing_history() -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!(
            "tidyfs-sqlite-legacy-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root)?;
        let temporary = TemporaryLegacyStore(root);
        let database_path = temporary.0.join("state.db");

        // Seed an existing on-disk database using the previous actions schema.
        {
            let connection = Connection::open(&database_path)?;
            connection.execute_batch(LEGACY_ACTIONS_SCHEMA)?;
            connection.execute(
                "INSERT INTO actions
                    (id, timestamp, original_path, quarantine_path,
                     action_type, size_bytes, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    LEGACY_ACTION_ID,
                    LEGACY_TIMESTAMP,
                    LEGACY_ORIGINAL_PATH,
                    LEGACY_QUARANTINE_PATH,
                    LEGACY_ACTION_TYPE,
                    LEGACY_PAYLOAD_SIZE,
                    QUARANTINED_STATUS,
                ],
            )?;
            connection.execute(
                "INSERT INTO actions
                    (id, timestamp, original_path, action_type, status)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    INTERRUPTED_ACTION_ID,
                    LEGACY_TIMESTAMP,
                    LEGACY_ORIGINAL_PATH,
                    LEGACY_ACTION_TYPE,
                    INTERRUPTED_STATUS,
                ],
            )?;
        }

        let database = Database::open(&database_path)?;
        database.migrate()?;
        // A second invocation must neither discard records nor duplicate columns.
        database.migrate()?;
        drop(database);

        // Reopen from disk to exercise persisted WAL/schema compatibility, not
        // just an in-memory statement or newly initialized database.
        let reopened = Database::open(&database_path)?;
        let (path, quarantined_path, action, size, status, digest, identity): (
            String,
            String,
            String,
            i64,
            String,
            Option<String>,
            Option<String>,
        ) = reopened.connection().query_row(
            "SELECT original_path, quarantine_path, action_type, size_bytes,
                        status, payload_sha256, identity_version
                 FROM actions WHERE id = ?1",
            params![LEGACY_ACTION_ID],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )?;
        assert_eq!(path, LEGACY_ORIGINAL_PATH);
        assert_eq!(quarantined_path, LEGACY_QUARANTINE_PATH);
        assert_eq!(action, LEGACY_ACTION_TYPE);
        assert_eq!(size, LEGACY_PAYLOAD_SIZE);
        assert_eq!(status, QUARANTINED_STATUS);
        assert_eq!(digest, None);
        assert_eq!(identity, None);

        let interrupted_status: String = reopened.connection().query_row(
            "SELECT status FROM actions WHERE id = ?1",
            params![INTERRUPTED_ACTION_ID],
            |row| row.get(0),
        )?;
        assert_eq!(interrupted_status, RECOVERY_STATUS);

        let integrity: String =
            reopened
                .connection()
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        assert_eq!(integrity, INTEGRITY_OK);
        Ok(())
    }
}
