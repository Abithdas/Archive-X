//! The front door reads the same item from an address as Python's `content_guard.target`, recorded by
//! tools/parity/gen_content_guard_vectors.py. Where its stricter reading gives up (non-ASCII digits, numbers past an i64), Python decides.

use ax_db::content_guard::{target, Item, PythonDecides};

#[test]
fn every_recorded_address_names_the_item_python_names() {
    let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("content_guard_cases.json")).unwrap();
    assert!(cases.len() > 30);
    let mut left_to_python = 0;
    for case in cases {
        let path = case["path"].as_str().unwrap();
        let expected = if case["item"].is_null() {
            None
        } else {
            let args: Vec<&str> = case["item"]["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
            Some((case["item"]["table"].as_str().unwrap().to_string(), args.iter().map(|s| s.to_string()).collect::<Vec<_>>()))
        };
        let got = match target(path) {
            Err(PythonDecides) => {
                left_to_python += 1;
                assert!(!path.is_ascii() || expected.is_some(), "{path:?}: Python reads no item here, so Rust can say so");
                continue;
            }
            Ok(item) => item.map(|i| match i {
                Item::Video(c, m) => ("media".to_string(), vec![c, m.to_string()]),
                Item::Photo(c, m) => ("photo_library_items".to_string(), vec![c, m.to_string()]),
                Item::Channel(c) => ("channels".to_string(), vec![c]),
                Item::Performer(id) => ("performers".to_string(), vec![id.to_string()]),
                Item::Studio(id) => ("studios".to_string(), vec![id.to_string()]),
                Item::Media(_) => panic!("{path:?}: no address names a video by its catalogue id"),
            }),
        };
        assert_eq!(got, expected, "{path:?}");
    }
    assert!(left_to_python >= 2, "the non-ASCII and the too-big cases are recorded");
}
