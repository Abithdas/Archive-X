//! A transfer job put together (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`; `media_process_one`,
//! `_media_process_one_unlocked` and `media_post_one`).
//!
//! The job is set up (`transfer_setup`), prepared (`transfer_preparation`) and run over its source channels (`transfer_run`). One item
//! moved on its own is posted and then finished as a group of one, under the lock that keeps any other work on the same video out:
//! the video is known by its saved OSHASH, else its identity key, else by its source message.

use ax_config::pyfmt::py_truthy;
use ax_db::rusqlite::types::Value as Cell;
use ax_db::rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::mover_scan::PyFault;
use crate::router_delivery::py_str;
use crate::smart_router::RouterMsg;
use crate::transfer_preparation::{prepare_transfer, PreparationHost};
use crate::transfer_rules::delivery_batch_size;
use crate::transfer_run::{run_transfer, TransferHost};
use crate::transfer_setup::{setup_transfer, SetupHost, SetupRequest, TransferChannel};

/// What moving one item on its own asks of the app.
pub trait ProcessOneHost {
    /// A posted video waiting to be finished (`PendingMove`).
    type Pending;
    /// `async with video_operation_lock(identity_key=, source_channel=, source_message_id=, file_path=)`: `work` runs holding it.
    fn with_video_lock<T>(&self, identity_key: &str, source_channel: &str, source_message_id: i64, file_path: &str, work: impl FnOnce() -> T) -> T;
    /// `_media_post_pair(...)`
    fn post_pair(&self, message: &RouterMsg, state: &mut Value) -> Result<Self::Pending, PyFault>;
    /// `_media_finish_moves(...)` for the given group.
    fn finish_moves(&self, group: Vec<Self::Pending>, state: &mut Value) -> Result<Vec<Option<PyFault>>, PyFault>;
}

fn cell(v: Cell) -> Value {
    match v {
        Cell::Null => Value::Null,
        Cell::Integer(i) => json!(i),
        Cell::Real(f) => json!(f),
        Cell::Text(t) => json!(t),
        Cell::Blob(b) => json!(String::from_utf8_lossy(&b)),
    }
}

/// The identity a video's lock is taken under: its saved OSHASH, else its identity key (`""` without a record, or when the record book
/// cannot be read).
pub fn saved_identity(db: Option<&Connection>, source_channel: &str, source_message_id: i64) -> String {
    let Some(conn) = db.filter(|_| !source_channel.is_empty() && source_message_id > 0) else { return String::new() };
    let row = conn
        .query_row(
            "SELECT identity_key,oshash FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1",
            params![source_channel, source_message_id],
            |r| Ok((cell(r.get::<_, Cell>(0)?), cell(r.get::<_, Cell>(1)?))),
        )
        .optional();
    match row {
        Ok(Some((identity, oshash))) => [oshash, identity].into_iter().find(py_truthy).map(|v| py_str(&v)).unwrap_or_default(),
        _ => String::new(),
    }
}

/// `media_process_one(...)`: one item posted and finished on its own, under its video's lock; its failure is raised.
pub fn media_process_one<H: ProcessOneHost>(host: &H, db: Option<&Connection>, source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<bool, PyFault> {
    let id = message.msg.id;
    let identity = saved_identity(db, &source.marked, id);
    host.with_video_lock(&identity, &source.marked, id, &message.msg.safe_video_name(), || {
        let pending = host.post_pair(message, state)?;
        let mut results = host.finish_moves(vec![pending], state)?;
        // Python's `(result,) = ...`
        match results.len() {
            0 => return Err(PyFault { class: "ValueError".into(), text: "not enough values to unpack (expected 1, got 0)".into(), seconds: 0 }),
            1 => {}
            _ => return Err(PyFault { class: "ValueError".into(), text: "too many values to unpack (expected 1)".into(), seconds: 0 }),
        }
        match results.remove(0) {
            Some(e) => Err(e),
            None => Ok(true),
        }
    })
}

/// `media_post_one(...)`: the first half of moving one item, under its video's lock; gives back the posted video, and the lock with
/// it (the finish takes the lock again, video by video).
pub fn media_post_one<H: ProcessOneHost>(host: &H, db: Option<&Connection>, source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<H::Pending, PyFault> {
    let id = message.msg.id;
    let identity = saved_identity(db, &source.marked, id);
    host.with_video_lock(&identity, &source.marked, id, &message.msg.safe_video_name(), || host.post_pair(message, state))
}

/// `telegram_transfer_job_main(...)`: the job set up, prepared and run. A job the setup ends (prerequisites missing, nothing chosen,
/// not confirmed) returns without moving anything.
pub fn telegram_transfer_job_main<H: SetupHost + PreparationHost + TransferHost>(host: &H, request: &SetupRequest<'_>) -> Result<(), PyFault> {
    let Some((setup, mut state)) = setup_transfer(host, request)? else { return Ok(()) };
    let mut index = prepare_transfer(host, &setup, &mut state)?;
    run_transfer(host, &setup, &mut state, &mut index, delivery_batch_size(request.job_detail))
}
