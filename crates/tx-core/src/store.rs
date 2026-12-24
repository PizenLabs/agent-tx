//! The transaction index: a small SQLite database tracking transaction
//! status and the receipt sequence. Plain JSON files remain authoritative for
//! manifest and receipt *content*; the database is an index over them.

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

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(TxStatus::Active),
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
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS transactions (
    id          TEXT PRIMARY KEY,
    dir         TEXT NOT NULL,
    status      TEXT NOT NULL,
    backend     TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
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
        let conn = Connection::open(db_path)
            .with_context(|| format!("opening state db {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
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
            "SELECT id, dir, status, backend, created_at FROM transactions WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        match rows.next() {
            Some(Ok((id, dir, status, backend, created_at))) => {
                let status = TxStatus::parse(&status).unwrap_or(TxStatus::Active);
                Ok(Some(TxRecord {
                    id,
                    dir,
                    status,
                    backend,
                    created_at,
                }))
            }
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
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

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
