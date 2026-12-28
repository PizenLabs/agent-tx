//! The transaction index: a small SQLite database tracking transaction
//! status and the receipt sequence. Plain JSON files remain authoritative for
//! manifest and receipt *content*; the database is an index over them.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::Connection;

/// Transaction lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    Active,
    Committed,
    Aborted,
}

impl TxStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TxStatus::Active => "active",
            TxStatus::Committed => "committed",
            TxStatus::Aborted => "aborted",
        }
    }

    /// Public listing name: active transactions are `pending`.
    pub fn state_name(&self) -> &'static str {
        match self {
            TxStatus::Active => "pending",
            TxStatus::Committed => "committed",
            TxStatus::Aborted => "aborted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" | "pending" => Some(TxStatus::Active),
            "committed" => Some(TxStatus::Committed),
            "aborted" => Some(TxStatus::Aborted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TxRecord {
    pub id: String,
    pub dir: String,
    pub status: TxStatus,
    pub backend: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub task: Option<String>,
    pub owner: Option<String>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS transactions (
    id          TEXT PRIMARY KEY,
    dir         TEXT NOT NULL,
    status      TEXT NOT NULL,
    backend     TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    task        TEXT,
    owner       TEXT
);
CREATE TABLE IF NOT EXISTS receipts (
    tx_id      TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    json_path  TEXT NOT NULL,
    PRIMARY KEY (tx_id, seq)
);
";

/// Handle to `.agent-tx/state.db`.
pub struct TxStore {
    conn: Connection,
}

impl TxStore {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        // Parallel `tx` processes opening a fresh state.db race on the
        // one-time WAL transition and schema creation. `PRAGMA journal_mode`
        // can report SQLITE_BUSY immediately (without honouring the busy
        // handler) while another connection holds the exclusive lock, so
        // retry the whole init with bounded backoff. Once WAL is active, the
        // pragma is skipped on later opens.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut attempt: u64 = 0;
        loop {
            match Self::open_once(db_path) {
                Ok(store) => return Ok(store),
                Err(e) => {
                    let busy = matches!(
                        &e,
                        rusqlite::Error::SqliteFailure(err, _)
                            if matches!(
                                err.code,
                                rusqlite::ErrorCode::DatabaseBusy
                                    | rusqlite::ErrorCode::DatabaseLocked
                            )
                    );
                    if busy && std::time::Instant::now() < deadline {
                        attempt += 1;
                        let backoff = std::time::Duration::from_millis((5 * attempt).min(100));
                        std::thread::sleep(backoff);
                        continue;
                    }
                    return Err(e)
                        .with_context(|| format!("opening state db {}", db_path.display()));
                }
            }
        }
    }

    fn open_once(db_path: &Path) -> std::result::Result<Self, rusqlite::Error> {
        let conn = Connection::open(db_path)?;
        // Wait for another process's write/DDL lock instead of failing
        // immediately with SQLITE_BUSY.
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        ensure_columns(&conn)?;
        Ok(TxStore { conn })
    }

    pub fn insert_transaction(
        &self,
        id: &str,
        dir: &str,
        status: TxStatus,
        backend: &str,
    ) -> Result<()> {
        let now = now_unix();
        self.conn.execute(
            "INSERT INTO transactions (id, dir, status, backend, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            (id, dir, status.as_str(), backend, now),
        )?;
        Ok(())
    }

    /// Record the optional task/owner association after insertion.
    pub fn set_association(&self, id: &str, task: Option<&str>, owner: Option<&str>) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE transactions SET task = ?1, owner = ?2, updated_at = ?3 WHERE id = ?4",
            (task, owner, now_unix(), id),
        )?;
        if n == 0 {
            anyhow::bail!("no such transaction {id}");
        }
        Ok(())
    }

    pub fn set_status(&self, id: &str, status: TxStatus) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE transactions SET status = ?1, updated_at = ?2 WHERE id = ?3",
            (status.as_str(), now_unix(), id),
        )?;
        if n == 0 {
            anyhow::bail!("no such transaction {id}");
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<TxRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, dir, status, backend, created_at, updated_at, task, owner
             FROM transactions WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map([id], row_to_record)?;
        match rows.next() {
            Some(Ok(record)) => Ok(Some(record)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// All transactions ordered deterministically by `(created_at, id)`.
    pub fn list(&self) -> Result<Vec<TxRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, dir, status, backend, created_at, updated_at, task, owner
             FROM transactions ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], row_to_record)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn record_receipt(&self, tx_id: &str, seq: u32, json_path: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO receipts (tx_id, seq, json_path) VALUES (?1, ?2, ?3)",
            (tx_id, seq, json_path),
        )?;
        Ok(())
    }

    /// Next sequence number for `tx_id` (1 when no receipts recorded yet).
    pub fn next_seq(&self, tx_id: &str) -> Result<u32> {
        let max: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(seq) FROM receipts WHERE tx_id = ?1",
                [tx_id],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        Ok(max.map(|m| (m + 1) as u32).unwrap_or(1))
    }

    /// Number of recorded receipts (commands executed) for `tx_id`.
    pub fn receipt_count(&self, tx_id: &str) -> Result<u32> {
        let n: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM receipts WHERE tx_id = ?1",
                [tx_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        Ok(n as u32)
    }
}

fn ensure_columns(conn: &Connection) -> std::result::Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare("PRAGMA table_info(transactions)")?;
    let cols: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    for (col, ddl) in [
        ("task", "ALTER TABLE transactions ADD COLUMN task TEXT"),
        ("owner", "ALTER TABLE transactions ADD COLUMN owner TEXT"),
    ] {
        if !cols.contains(col) {
            match conn.execute(ddl, []) {
                Ok(_) => {}
                Err(e) if e.to_string().contains("duplicate column") => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<TxRecord> {
    let id: String = row.get(0)?;
    let dir: String = row.get(1)?;
    let status_raw: String = row.get(2)?;
    let status = TxStatus::parse(&status_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("corrupt transaction record {id}: unknown status {status_raw:?}"),
            )),
        )
    })?;
    Ok(TxRecord {
        id,
        dir,
        status,
        backend: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        task: row.get(6)?,
        owner: row.get(7)?,
    })
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
