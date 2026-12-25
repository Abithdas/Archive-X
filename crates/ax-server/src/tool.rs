//! `ax-server tool <name>`: one-shot work the Python backend hands to Rust while both exist (Phase 1 of docs/rust-migration-plan.md).
//!
//! The request is one JSON object on stdin, so passwords never appear on a command line; the answer is one JSON line on stdout:
//! `{"ok": true, "result": ...}` or `{"ok": false, "error": "...", "kind": "value" | "vault" | "internal"}`.
//! * `value`: the same refusal Python raises as `ValueError` (wrong password, corrupted archive, ...): the caller reports it as it is.
//! * `vault`: the protected-storage key could not be used. The Windows key code in Rust has not been run against keys Python wrote, so the
//!   caller falls back to its own implementation instead of failing.
//! * `internal`: anything else; the caller falls back too.

use std::cell::Cell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Run a tool if the arguments ask for one; `None` when they do not (the front door starts as usual).
pub fn run_from_args(args: &[String]) -> Option<i32> {
    if args.first().map(String::as_str) != Some("tool") {
        return None;
    }
    let name = args.get(1).map(String::as_str).unwrap_or("");
    if name == "serve" {
        return Some(serve(std::io::stdin().lock(), &mut std::io::stdout().lock()));
    }
    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        return Some(answer(failure(&format!("cannot read the request: {e}"), "internal")));
    }
    let request: Value = match serde_json::from_str(&input) {
        Ok(v) => v,
        Err(e) => return Some(answer(failure(&format!("the request is not JSON: {e}"), "internal"))),
    };
    let out = match std::panic::catch_unwind(|| run(name, &request)) {
        Ok(v) => v,
        Err(_) => failure("the Rust tool stopped unexpectedly", "internal"),
    };
    Some(answer(out))
}

/// `ax-server tool serve`: many requests over one process, for the writes Python hands over often (a setting, a play position), so each
/// costs a line on a pipe instead of a process start. Each line in is `{"tool": <name>, "request": {...}}`; each line out is that tool's
/// answer, in order. It ends when stdin closes (Python stopped or let it go). A line that cannot be read gets an `internal` answer, so
/// the caller writes it itself, and the next line is served as usual.
pub fn serve(input: impl std::io::BufRead, out: &mut impl Write) -> i32 {
    for line in input.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let v = match serde_json::from_str::<Value>(&line) {
            Ok(v) => {
                let name = v.get("tool").and_then(Value::as_str).unwrap_or("").to_string();
                let request = v.get("request").cloned().unwrap_or(Value::Null);
                if name == "serve" {
                    failure("serve cannot be nested", "internal")
                } else {
                    std::panic::catch_unwind(|| run(&name, &request)).unwrap_or_else(|_| failure("the Rust tool stopped unexpectedly", "internal"))
                }
            }
            Err(e) => failure(&format!("the request is not JSON: {e}"), "internal"),
        };
        if writeln!(out, "{v}").and_then(|_| out.flush()).is_err() {
            break;
        }
    }
    0
}

fn answer(v: Value) -> i32 {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
    0
}

fn failure(msg: &str, kind: &str) -> Value {
    json!({"ok": false, "error": msg, "kind": kind})
}

/// The tool's answer for a request; public for tests.
pub fn run(name: &str, request: &Value) -> Value {
    match name {
        "backup" => backup(request),
        "layout" => layout(request),
        "sessions" => sessions(request),
        "play" => play(request),
        "settings" => settings_rows(request),
        "db-upgrade" => db_open(request, "db-upgrade", ax_db::upgrade::upgrade),
        "db-legacy-repairs" => db_open(request, "db-legacy-repairs", ax_db::upgrade::legacy_repairs),
        "db-deliveries" => db_deliveries(request),
        other => failure(&format!("unknown tool: {other}"), "internal"),
    }
}

fn text<'a>(r: &'a Value, key: &str) -> &'a str {
    r.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_text<'a>(r: &'a Value, key: &str) -> Option<&'a str> {
    r.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn path(r: &Value, key: &str) -> PathBuf {
    PathBuf::from(text(r, key))
}

fn now_utc() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    ax_db::jobs::iso_from_unix(secs)
}

fn backup(r: &Value) -> Value {
    let vault = ax_core::vault::Vault {
        secret: ax_core::vault::secret_from_env(),
        key_dir: path(r, "key_dir"),
        encrypted_user_files: r
            .get("encrypted_user_files")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(PathBuf::from).collect())
            .unwrap_or_default(),
    };
    let vault_failed = Cell::new(false);
    let unseal = |payload: &[u8], purpose: &str| -> Result<(), String> {
        vault.unseal(payload, purpose).map(|_| ()).map_err(|e| {
            vault_failed.set(true);
            e.0
        })
    };
    let stamp = text(r, "stamp").to_string();
    let file_stamp = move || stamp.clone();
    let env = ax_backup::Env {
        app_version: text(r, "app_version"),
        data_manifest_version: r.get("data_manifest_version").and_then(Value::as_i64).unwrap_or(1),
        now_utc: &now_utc,
        file_stamp: &file_stamp,
        unseal: &unseal,
    };
    let password = opt_text(r, "password");
    let outcome = match text(r, "op") {
        "create" => {
            if text(r, "stamp").is_empty() {
                return failure("create needs the local time stamp for the file name", "internal");
            }
            ax_backup::create_backup(&path(r, "user_data_dir"), &path(r, "repository"), text(r, "backup_type"), password, &env)
        }
        "inspect" => ax_backup::inspect_backup(&path(r, "path"), password, &env),
        "stage" => ax_backup::stage_restore(&path(r, "user_data_dir"), &path(r, "path"), password, &env),
        "list" => {
            let repo = path(r, "repository");
            Ok(if repo.as_os_str().is_empty() || !Path::new(&repo).exists() { json!([]) } else { Value::Array(ax_backup::list_backups(&repo, &env)) })
        }
        other => return failure(&format!("unknown backup operation: {other}"), "internal"),
    };
    match outcome {
        // a list entry whose check failed on the key would show a false error: let Python answer
        Ok(_) if vault_failed.get() => failure("the protected-storage key could not be used", "vault"),
        Ok(v) => json!({"ok": true, "result": v}),
        Err(e) => failure(&e.0, if vault_failed.get() { "vault" } else { "value" }),
    }
}

/// `db-upgrade`: open an existing database the way Python's `Database()` does (`ax_db::upgrade::upgrade`).
/// `db-legacy-repairs`: then run `Database.run_legacy_repairs` on it (`ax_db::upgrade::legacy_repairs`).
///
/// The request is `{"db": <path>, "key_dir", "encrypted_user_files", "secrets_path", "metadata_keys_path", "player_cache_dir",
/// "thumbnail_dir"}` (the paths of `config`). Kinds: `vault` when the secrets file could not be used, `internal` otherwise; the database,
/// the player cache and the thumbnails are then as they were, and the caller lets Python do it.
fn db_open(r: &Value, name: &str, work: fn(&ax_db::rusqlite::Connection, &ax_db::upgrade::Context) -> Result<(), ax_db::upgrade::UpgradeError>) -> Value {
    let (conn, ctx) = match db_context(r, name) {
        Ok(v) => v,
        Err(answer) => return answer,
    };
    match work(&conn, &ctx) {
        Ok(()) => json!({"ok": true, "result": null}),
        Err(e) => upgrade_failure(e),
    }
}

fn upgrade_failure(e: ax_db::upgrade::UpgradeError) -> Value {
    match e {
        ax_db::upgrade::UpgradeError::Settings(ax_db::settings::SettingsError::Vault(e)) => failure(&e.0, "vault"),
        e => failure(&e.to_string(), "internal"),
    }
}

/// `db-deliveries`: the delivery ledger's writes on a database already opened (`db-upgrade`), in order. The request is `db-upgrade`'s
/// with `"calls"`: `{"op": "record", <record_verified_delivery's arguments>}` or `{"op": "hide", <mark_verified_transfer_source_hidden's
/// arguments>}`. The result is each call's answer, or `{"error": "<type>: <message>"}` for the exception Python raises. An error of
/// the database stops the calls; what it was writing is rolled back.
fn db_deliveries(r: &Value) -> Value {
    let (conn, ctx) = match db_context(r, "db-deliveries") {
        Ok(v) => v,
        Err(answer) => return answer,
    };
    let num = |c: &Value, k: &str| c.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0);
    let real = |c: &Value, k: &str| c.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let mut answers = Vec::new();
    for c in r.get("calls").and_then(Value::as_array).into_iter().flatten() {
        let done = match text(c, "op") {
            "record" => {
                let d = ax_db::upgrade::delivery::Delivery {
                    destination_channel: text(c, "destination_channel").into(),
                    destination_video_message_id: num(c, "destination_video_message_id"),
                    destination_thumbnail_message_id: num(c, "destination_thumbnail_message_id"),
                    source_channel: text(c, "source_channel").into(),
                    source_message_id: num(c, "source_message_id"),
                    source_media_id: Some(num(c, "source_media_id")).filter(|v| *v != 0),
                    identity_key: text(c, "identity_key").into(),
                    filename: text(c, "filename").into(),
                    file_path: opt_text(c, "file_path").map(PathBuf::from),
                    file_size: num(c, "file_size"),
                    duration: real(c, "duration"),
                    width: num(c, "width"),
                    height: num(c, "height"),
                    fps: real(c, "fps"),
                    bitrate: num(c, "bitrate"),
                    codec: text(c, "codec").into(),
                    audio_codec: text(c, "audio_codec").into(),
                    caption: text(c, "caption").into(),
                    action: text(c, "action").into(),
                };
                ax_db::upgrade::record_verified_delivery(&conn, &ctx, &d).map(|got| match got {
                    Ok(recorded) => recorded.to_json(),
                    Err(raised) => json!({"error": raised}),
                })
            }
            "hide" => ax_db::upgrade::mark_verified_transfer_source_hidden(
                &conn,
                &ctx,
                text(c, "source_channel"),
                num(c, "source_message_id"),
                text(c, "destination_channel"),
                num(c, "destination_message_id"),
                c.get("source_deleted").and_then(Value::as_bool).unwrap_or(false),
            )
            .map(|h| h.to_json()),
            other => return failure(&format!("unknown delivery call: {other}"), "internal"),
        };
        match done {
            Ok(v) => answers.push(v),
            Err(e) => return upgrade_failure(e),
        }
    }
    json!({"ok": true, "result": answers})
}

/// The database and the paths of `config` a `db-*` request names.
fn db_context(r: &Value, name: &str) -> Result<(ax_db::rusqlite::Connection, ax_db::upgrade::Context), Value> {
    let db = path(r, "db");
    if db.as_os_str().is_empty() {
        return Err(failure(&format!("{name} needs the database path"), "internal"));
    }
    let vault = ax_core::vault::Vault {
        secret: ax_core::vault::secret_from_env(),
        key_dir: path(r, "key_dir"),
        encrypted_user_files: r
            .get("encrypted_user_files")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(PathBuf::from).collect())
            .unwrap_or_default(),
    };
    let ctx = ax_db::upgrade::Context {
        stores: ax_db::settings::Stores { secrets: ax_config::secrets::SecretsStore::new(vault, path(r, "secrets_path")), provider_keys: path(r, "metadata_keys_path") },
        player_cache_dir: path(r, "player_cache_dir"),
        thumbnail_dir: path(r, "thumbnail_dir"),
    };
    let conn = ax_db::rusqlite::Connection::open(&db).map_err(|e| failure(&format!("cannot open the database: {e}"), "internal"))?;
    conn.busy_timeout(ax_db::BUSY_TIMEOUT).map_err(|e| failure(&e.to_string(), "internal"))?;
    Ok((conn, ctx))
}

/// `sessions`: one write to the login sessions table, for Python's `SessionStore` while the front door runs (the table then has one
/// writer: Rust). The request is `{"db": <path>, "op": "insert" | "slide" | "delete" | "delete_all" | "prune", ...}` with the fields of
/// `ax_db::sessions::Change`; only token hashes travel, never a token. The result is the number of rows changed.
fn sessions(r: &Value) -> Value {
    let change: ax_db::sessions::Change = match serde_json::from_value(r.clone()) {
        Ok(c) => c,
        Err(e) => return failure(&format!("not a sessions change: {e}"), "internal"),
    };
    let db = path(r, "db");
    if db.as_os_str().is_empty() {
        return failure("sessions needs the database path", "internal");
    }
    match change.apply_to(&db) {
        Ok(n) => json!({"ok": true, "result": n}),
        Err(e) => failure(&e.to_string(), "internal"),
    }
}

/// `play`: one write to the watch-progress or favourites table, for Python's routes while the front door runs (Rust is the tables' one
/// writer). The request is `{"db": <path>, "op": "progress" | "favorite", ...}` with the fields of `ax_db::play::Change`; the result is
/// `ax_db::play::Outcome::to_json`.
fn play(r: &Value) -> Value {
    let change: ax_db::play::Change = match serde_json::from_value(r.clone()) {
        Ok(c) => c,
        Err(e) => return failure(&format!("not a play change: {e}"), "internal"),
    };
    let db = path(r, "db");
    if db.as_os_str().is_empty() {
        return failure("play needs the database path", "internal");
    }
    match change.apply_to(&db) {
        Ok(out) => json!({"ok": true, "result": out.to_json()}),
        Err(e) => failure(&e.to_string(), "internal"),
    }
}

/// `settings`: one write to the `settings` table, for Python's `Database.set_setting` and its other runtime writes of the table while the
/// front door runs (Rust is the table's one writer). The request is `{"db": <path>, "op": "put" | "remove", ...}` with the fields of
/// `ax_db::settings_rows::Change`; the result is the number of rows changed.
fn settings_rows(r: &Value) -> Value {
    let change: ax_db::settings_rows::Change = match serde_json::from_value(r.clone()) {
        Ok(c) => c,
        Err(e) => return failure(&format!("not a settings change: {e}"), "internal"),
    };
    let db = path(r, "db");
    if db.as_os_str().is_empty() {
        return failure("settings needs the database path", "internal");
    }
    match change.apply_to(&db) {
        Ok(n) => json!({"ok": true, "result": n}),
        Err(e) => failure(&e.to_string(), "internal"),
    }
}

/// `layout`: the data folder and every path `config.py` derives from it, as the Rust start-up would choose them. Read-only: no folder is
/// made and no queued move or staged restore is applied. Python compares the answer with its own `config` values once it has started.
fn layout(r: &Value) -> Value {
    let env = match ax_config::Env::from_process(path(r, "app_dir")) {
        Ok(e) => e,
        Err(e) => return failure(&format!("cannot read the working folder: {e}"), "internal"),
    };
    match ax_config::location::choose(&env) {
        Ok(chosen) => {
            let folder = ax_config::DataFolder::new(chosen.user_data_dir.clone());
            json!({"ok": true, "result": {
                "user_data_dir": chosen.user_data_dir.display().to_string(),
                "from_environment": chosen.from_environment,
                "pending": chosen.pending,
                "paths": folder.named_paths(&env),
            }})
        }
        Err(e) => failure(&e.to_string(), "value"),
    }
}
