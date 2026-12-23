//! `ax-server tool backup`: the answers the Python caller relies on to decide between using the result, raising, and falling back.
use ax_server::tool::run;
use serde_json::json;

#[test]
fn unknown_tools_and_operations_are_internal_so_python_falls_back() {
    assert_eq!(run("nope", &json!({}))["kind"], "internal");
    assert_eq!(run("backup", &json!({"op": "nope"}))["kind"], "internal");
    assert_eq!(run("backup", &json!({"op": "create"}))["kind"], "internal"); // no time stamp for the file name
}

#[test]
fn ordinary_refusals_are_values_with_python_s_text() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("none.axbackup");
    let out = run("backup", &json!({"op": "inspect", "path": missing}));
    assert_eq!(out, json!({"ok": false, "error": "Backup file does not exist", "kind": "value"}));
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let out = run(
        "backup",
        &json!({"op": "create", "user_data_dir": data, "repository": data.join("inside"), "backup_type": "full_application", "stamp": "20260101_000000"}),
    );
    assert_eq!(out["error"], "Backup repository cannot be inside Archive X data");
    assert_eq!(out["kind"], "value");
}

#[test]
fn a_repository_that_does_not_exist_lists_nothing() {
    assert_eq!(run("backup", &json!({"op": "list", "repository": "/no/such/folder"})), json!({"ok": true, "result": []}));
}

#[test]
fn sessions_writes_one_change_and_refuses_anything_else() {
    use ax_db::rusqlite::Connection;
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("archive.db");
    let c = Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE web_sessions (token_hash TEXT PRIMARY KEY, username TEXT NOT NULL, expires REAL NOT NULL)").unwrap();
    let path = db.to_str().unwrap();
    let ok = |v: serde_json::Value| assert_eq!(v["ok"], true, "{v}");
    ok(run("sessions", &json!({"db": path, "op": "insert", "token_hash": "h1", "username": "me", "expires": 100.0})));
    ok(run("sessions", &json!({"db": path, "op": "insert", "token_hash": "h2", "username": "you", "expires": 50.0})));
    assert_eq!(run("sessions", &json!({"db": path, "op": "slide", "token_hash": "h1", "expires": 90.0}))["result"], 0, "never backward");
    assert_eq!(run("sessions", &json!({"db": path, "op": "slide", "token_hash": "h1", "expires": 200.0}))["result"], 1);
    assert_eq!(run("sessions", &json!({"db": path, "op": "slide", "token_hash": "gone", "expires": 200.0}))["result"], 0, "nothing brought back");
    assert_eq!(run("sessions", &json!({"db": path, "op": "prune", "now": 60.0}))["result"], 1);
    let rows: Vec<(String, f64)> = c
        .prepare("SELECT token_hash, expires FROM web_sessions")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows, [("h1".to_string(), 200.0)]);
    assert_eq!(run("sessions", &json!({"db": path, "op": "delete", "token_hash": "h1"}))["result"], 1);
    ok(run("sessions", &json!({"db": path, "op": "insert", "token_hash": "h3", "username": "me", "expires": 100.0})));
    assert_eq!(run("sessions", &json!({"db": path, "op": "delete_all"}))["result"], 1);
    for bad in [
        json!({"db": path, "op": "drop"}),
        json!({"db": path, "op": "insert", "token_hash": "h"}),
        json!({"op": "delete_all"}),
        json!({"db": dir.path().join("none/x.db").to_str().unwrap(), "op": "delete_all"}),
    ] {
        let v = run("sessions", &bad);
        assert_eq!((v["ok"].clone(), v["kind"].clone()), (json!(false), json!("internal")), "{bad}: Python writes it then");
    }
}

#[test]
fn play_writes_one_change_and_refuses_anything_else() {
    use ax_db::rusqlite::Connection;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("archive.db");
    let c = Connection::open(&db).unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    c.execute_batch("INSERT INTO media(id,source_channel,source_message_id) VALUES(7,'-1001',5); INSERT INTO studios(id,name) VALUES(2,'S');")
        .unwrap();
    let path = db.to_str().unwrap();
    let progress = json!({"db": path, "op": "progress", "channel": "-1001", "message": 5, "position": 1.0, "duration": 9.0, "delta": 1.0, "now": "t"});
    assert_eq!(run("play", &progress), json!({"ok": true, "result": {"stored": true, "completed": true}}));
    let fav = json!({"db": path, "op": "favorite", "entity_type": "studio", "table": "studios", "entity_id": 2, "now": "t"});
    assert_eq!(run("play", &fav), json!({"ok": true, "result": {"found": true, "favorite": true}}));
    assert_eq!(run("play", &fav), json!({"ok": true, "result": {"found": true, "favorite": false}}));
    let add = json!({"db": path, "op": "marker_add", "media_id": 7, "position": 2.0, "title": "t", "note": "", "tag": "", "now": "t"});
    assert_eq!(run("play", &add), json!({"ok": true, "result": {"found": true, "id": 1}}));
    let markers = json!([{"position": 3.0, "title": "m", "note": "", "tag": "", "provider_marker_id": "x"}]);
    let import = json!({"db": path, "op": "provider_markers", "media_id": 7, "provider": "tpdb", "markers": markers, "now": "t"});
    assert_eq!(run("play", &import), json!({"ok": true, "result": {"done": true}}));
    assert_eq!(run("play", &json!({"db": path, "op": "marker_remove", "media_id": 7, "marker_id": 2, "now": "t"}))["result"], json!({"done": true}));
    for bad in [
        json!({"db": path, "op": "drop"}),
        json!({"db": path, "op": "favorite", "entity_type": "x", "table": "media", "entity_id": 1, "now": "t"}),
        json!({"db": path, "op": "progress", "channel": "-1001"}),
        json!({"db": path, "op": "provider_markers_none", "media_id": 7, "status": "SYNCED", "now": "t"}),
        json!({"op": "progress", "channel": "-1001", "message": 5, "position": 1.0, "duration": 9.0, "delta": 1.0, "now": "t"}),
        json!({"db": dir.path().join("none/x.db").to_str().unwrap(), "op": "favorite", "entity_type": "studio", "table": "studios", "entity_id": 2, "now": "t"}),
    ] {
        let v = run("play", &bad);
        assert_eq!((v["ok"].clone(), v["kind"].clone()), (json!(false), json!("internal")), "{bad}: Python writes it then");
    }
}

#[test]
fn serve_answers_each_line_in_order_and_survives_a_bad_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("archive.db");
    let c = ax_db::rusqlite::Connection::open(&db).unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    c.execute_batch("INSERT INTO studios(id,name) VALUES(2,'S');").unwrap();
    let fav = json!({"tool": "play", "request": {"db": db, "op": "favorite", "entity_type": "studio", "table": "studios", "entity_id": 2, "now": "t"}});
    let input = format!("{fav}\nnot json\n\n{}\n{fav}\n", json!({"tool": "serve", "request": {}}));
    let mut out = Vec::new();
    assert_eq!(ax_server::tool::serve(input.as_bytes(), &mut out), 0);
    let answers: Vec<serde_json::Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(answers.len(), 4, "{answers:?}");
    assert_eq!(answers[0], json!({"ok": true, "result": {"found": true, "favorite": true}}));
    assert_eq!(answers[1]["kind"], "internal");
    assert_eq!(answers[2]["kind"], "internal");
    assert_eq!(answers[3], json!({"ok": true, "result": {"found": true, "favorite": false}}));
}

#[test]
fn settings_writes_one_row_change_and_refuses_anything_else() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("archive.db");
    let c = ax_db::rusqlite::Connection::open(&db).unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    let path = db.to_str().unwrap();
    assert_eq!(run("settings", &json!({"db": path, "op": "put", "key": "theme", "text": "\"dark\""})), json!({"ok": true, "result": 1}));
    let stored: String = c.query_row("SELECT value FROM settings WHERE key='theme'", [], |r| r.get(0)).unwrap();
    assert_eq!(stored, "\"dark\"", "the text is stored as given");
    assert_eq!(run("settings", &json!({"db": path, "op": "remove", "keys": ["theme", "gone"]})), json!({"ok": true, "result": 1}));
    for bad in [
        json!({"db": path, "op": "put", "key": "k"}),
        json!({"db": path, "op": "put", "key": "k", "text": 3}),
        json!({"db": path, "op": "clear"}),
        json!({"op": "remove", "keys": []}),
    ] {
        let v = run("settings", &bad);
        assert_eq!((v["ok"].clone(), v["kind"].clone()), (json!(false), json!("internal")), "{bad}: Python writes it then");
    }
}
