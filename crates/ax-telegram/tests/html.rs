//! Replays `html_cases.json`, recorded from Telethon's `extensions.html.parse` by `tools/parity/gen_html_vectors.py`.

use ax_telegram::html::{parse, Entity, EntityKind};
use serde_json::{json, Value};

const CASES: &str = include_str!("html_cases.json");

fn shown(e: &Entity) -> Value {
    let mut v = json!({"class": e.kind.class(), "offset": e.offset, "length": e.length});
    match &e.kind {
        EntityKind::TextUrl { url } => v["url"] = json!(url),
        EntityKind::Pre { language } => v["language"] = json!(language),
        EntityKind::Blockquote { collapsed: true } => v["collapsed"] = json!(true),
        EntityKind::CustomEmoji { document_id } => v["document_id"] = json!(document_id),
        _ => {}
    }
    v
}

#[test]
fn captions_are_read_as_telethon_reads_them() {
    let cases: Vec<Value> = serde_json::from_str(CASES).unwrap();
    let mut wrong = Vec::new();
    for c in &cases {
        let html = c["html"].as_str().unwrap();
        let got = parse(html);
        let entities: Vec<Value> = got.entities.iter().map(shown).collect();
        if got.text != c["text"].as_str().unwrap() || json!(entities) != c["entities"] {
            wrong.push(format!("{html:?}\n  python {} {}\n  rust   {:?} {}", c["text"], c["entities"], got.text, json!(entities)));
        }
    }
    assert!(wrong.is_empty(), "{} of {}:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
}
