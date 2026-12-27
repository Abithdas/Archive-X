//! `_backup_schedule_loop`: one verified application backup at the configured local time. Every 20 seconds, when backups are on
//! (`backup_enabled`) and none is active, a backup job is queued if the local minute is `backup_schedule_time` (`"02:00"`) and none
//! was queued by this loop today.

use super::{JobManager, State};
use crate::manager_policy::{py_json_dumps, py_str, truthy};
use crate::python_engine::EngineLink;
use crate::queueing;
use crate::recovery::LogLine;
use ax_db::jobs::{self, NewJob};
use ax_db::rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

/// `db.setting(key, default)` for a key that is not a secret: the stored JSON, the text where it is not JSON, else `default`.
fn setting(c: &Connection, key: &str, default: Value) -> Result<Value, String> {
    let row: Option<String> = c.query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get(0)).optional().map_err(|e| format!("OperationalError: {e}"))?;
    Ok(match row {
        Some(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        None => default,
    })
}

fn line(message: String, level: &'static str) -> LogLine {
    LogLine { message, level, event: "application", ..Default::default() }
}

impl<L: EngineLink + Send + Sync + 'static> JobManager<L> {
    /// One look of the schedule; `last_date` is the local date of the last backup this loop queued. Returns the job queued.
    pub fn backup_schedule_once(&self, last_date: &mut String) -> Result<Option<String>, String> {
        let (jid, date) = {
            let s = self.lock();
            let State { conn, .. } = &*s;
            if !truthy(&setting(conn, "backup_enabled", json!(false))?) || queueing::is_active(conn, "BACKUP_CREATE").map_err(|e| format!("RuntimeError: {e}"))? {
                return Ok(None);
            }
            let target = setting(conn, "backup_schedule_time", json!("02:00"))?;
            let target = if truthy(&target) { py_str(&target) } else { "02:00".into() };
            let (date, minute) = (self.inner.cfg.local_clock.0)();
            if minute != target || *last_date == date {
                return Ok(None);
            }
            let detail = py_json_dumps(&json!({"backup_type": "full_application", "repository": null, "automatic_background": true}));
            let jid = jobs::create_job(conn, "BACKUP_CREATE", &NewJob { detail, ..NewJob::default() }).map_err(|e| format!("RuntimeError: {e}"))?;
            (jid, date)
        };
        self.submit(&jid).map_err(|e| format!("RuntimeError: {e}"))?;
        *last_date = date;
        self.log(line("Scheduled Archive X backup queued".into(), "INFO"));
        Ok(Some(jid))
    }

    pub(super) async fn backup_schedule(self) {
        let mut last_date = String::new();
        loop {
            tokio::time::sleep(self.inner.cfg.backup_every).await;
            if let Err(e) = self.backup_schedule_once(&mut last_date) {
                self.log(line(format!("Backup scheduler error: {e}"), "ERROR"));
            }
        }
    }
}
