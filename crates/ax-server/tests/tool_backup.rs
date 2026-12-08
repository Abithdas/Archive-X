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
