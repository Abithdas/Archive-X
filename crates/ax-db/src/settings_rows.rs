//! The rows of the `settings` table. Rust is the table's one writer while the front door runs (`Change`): Python's `Database.set_setting`
//! and its other runtime writes of the table hand them to `ax-server tool settings`, and so will the front door's settings routes.
//!
//! A change carries the stored text, not the value: Python's `json.dumps` writes it (and decides what a secret key is: a secret lives in
//! the sealed secrets file, which Python still writes, and only the removal of its row comes here). So the stored bytes are exactly the
//! ones Python would have written, and `tests/settings_rows.rs` replays what Python's own writes did (`tools/parity/gen_settings_rows_vectors.py`).
//!
//! What still writes the table in Python, on purpose, is listed in OWNERSHIP.md: the opening of the database (before the front door runs),
//! the schema steps an engine runs when it first starts (a table made and noted as done in the same transaction) and the channel-id repair.

use rusqlite::{params_from_iter, Connection};
use serde::Deserialize;

use crate::{DbError, Writer};

/// One write to `settings`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    /// Store `text` under `key`, replacing what was there (`INSERT ... ON CONFLICT(key) DO UPDATE`).
    Put { key: String, text: String },
    /// Remove these keys (those that are not there are skipped).
    Remove { keys: Vec<String> },
}

impl Change {
    /// Apply it inside the caller's transaction. Returns the rows changed.
    pub fn apply(&self, c: &Connection) -> rusqlite::Result<usize> {
        match self {
            Change::Put { key, text } => c.execute("INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, text]),
            Change::Remove { keys } => {
                let mut n = 0;
                // In chunks: SQLite allows a few hundred parameters at least, and a reset can remove many job-state keys.
                for chunk in keys.chunks(200) {
                    let marks = vec!["?"; chunk.len()].join(",");
                    n += c.execute(&format!("DELETE FROM settings WHERE key IN ({marks})"), params_from_iter(chunk))?;
                }
                Ok(n)
            }
        }
    }

    /// Apply it on its own connection, in one `BEGIN IMMEDIATE` transaction (for `ax-server tool settings`).
    pub fn apply_to(&self, db: &std::path::Path) -> Result<usize, DbError> {
        let mut c = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(|e| DbError::Open(format!("{}: {e}", db.display())))?;
        c.busy_timeout(crate::BUSY_TIMEOUT)?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = self.apply(&tx)?;
        tx.commit()?;
        Ok(n)
    }
}

impl Writer {
    /// Apply one change through the app's write connection.
    pub async fn settings_row(&self, change: Change) -> Result<usize, DbError> {
        self.write(move |c| change.apply(c)).await
    }
}
