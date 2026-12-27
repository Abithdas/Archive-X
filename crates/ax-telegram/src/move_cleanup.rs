//! Deleting the sources of verified moves (`telegram_registry.retry_pending_move_deletions`).
//!
//! A move copies a message to its new channel, checks the copy, and leaves a row in `telegram_move_cleanup` for the source. Here
//! each row that is due (oldest first) is worked through:
//! - with no identity saved, or a photo identity that is not a number above 0, it is left to a person (NEEDS_REVIEW);
//! - a source Telegram no longer has is done;
//! - a source whose document (or photo) is not the one saved is left to a person: a corrupted id must not delete another message;
//! - otherwise the source is deleted and looked at again: gone, it is done; still there, or any error on the way, and it is tried
//!   again 2, 4, 8 … minutes on (at most 256).
//!
//! The rows are `ax_db::telegram_registry`'s. The connection is locked only between Telegram's answers, never across them.

use std::sync::Mutex;

use ax_db::rusqlite::Connection;
use ax_db::telegram_registry::{self as reg, MoveCleanup, RegistryError};

use crate::{Message, TelegramApi, TelegramError};

/// How many of each outcome a pass had.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanupPass {
    pub checked: u32,
    pub deleted: u32,
    pub deferred: u32,
    pub needs_review: u32,
}

/// Why one source was not deleted this time.
#[derive(Debug)]
enum Failed {
    Telegram(TelegramError),
    StillThere,
    NotAChannel(String),
}

impl Failed {
    /// The row's `last_error`, as Python wrote it (`<exception class>: <text>`).
    fn text(&self) -> String {
        match self {
            Self::Telegram(e) => format!("{}: {e:?}", e.kind()),
            Self::StillThere => "RuntimeError: Telegram still returns the source after deletion".into(),
            Self::NotAChannel(c) => format!("ValueError: not a Telegram channel id: {c}"),
        }
    }
}

fn lock(conn: &Mutex<Connection>) -> std::sync::MutexGuard<'_, Connection> {
    conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn one<T: TelegramApi>(api: &T, peer: i64, id: i64) -> Result<Option<Message>, TelegramError> {
    Ok(api.messages(peer, &[id]).await?.into_iter().next().flatten())
}

/// One pass over at most `limit` due rows (held to 1..=100).
pub async fn retry_pending_move_deletions<T: TelegramApi>(conn: &Mutex<Connection>, api: &T, limit: i64, now: &str) -> Result<CleanupPass, RegistryError> {
    let rows = reg::due_move_cleanups(&lock(conn), limit)?;
    let mut pass = CleanupPass::default();
    for row in rows {
        pass.checked += 1;
        let expected = row.document_id.as_str();
        // `photo:<id>`: digits only, above 0, compared as saved
        let photo = expected
            .strip_prefix("photo:")
            .map(|id| (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && !id.trim_start_matches('0').is_empty()).then(|| id.to_string()));
        if expected.is_empty() || photo == Some(None) {
            reg::cleanup_needs_review(&lock(conn), now, &row, "No valid document/photo identity was stored; automatic deletion was refused")?;
            pass.needs_review += 1;
            continue;
        }
        match check_and_delete(api, &row, photo.flatten()).await {
            Ok(Outcome::Gone) => {
                reg::cleanup_done(&lock(conn), now, &row)?;
                pass.deleted += 1;
            }
            Ok(Outcome::Changed(text)) => {
                reg::cleanup_needs_review(&lock(conn), now, &row, &text)?;
                pass.needs_review += 1;
            }
            Err(failed) => {
                reg::cleanup_deferred(&lock(conn), now, &row, &failed.text())?;
                pass.deferred += 1;
            }
        }
    }
    Ok(pass)
}

enum Outcome {
    Gone,
    Changed(String),
}

async fn check_and_delete<T: TelegramApi>(api: &T, row: &MoveCleanup, photo: Option<String>) -> Result<Outcome, Failed> {
    let peer = row.source_channel.trim().parse::<i64>().map_err(|_| Failed::NotAChannel(row.source_channel.clone()))?;
    let id = row.source_message_id;
    let Some(message) = one(api, peer, id).await.map_err(Failed::Telegram)? else { return Ok(Outcome::Gone) };
    let (kind, wanted, actual) = match photo {
        Some(photo) => ("photo", photo, message.photo.filter(|p| *p != 0).map(|p| p.to_string()).unwrap_or_default()),
        None => ("document", row.document_id.clone(), message.document.as_ref().filter(|d| d.id != 0).map(|d| d.id.to_string()).unwrap_or_default()),
    };
    if actual != wanted {
        let seen = if actual.is_empty() { "none" } else { actual.as_str() };
        return Ok(Outcome::Changed(format!("Source identity changed (expected {kind} {wanted}, saw {seen})")));
    }
    api.delete(peer, &[id]).await.map_err(Failed::Telegram)?;
    match one(api, peer, id).await.map_err(Failed::Telegram)? {
        None => Ok(Outcome::Gone),
        Some(_) => Err(Failed::StillThere),
    }
}
