//! The Rust `parse_name` must give what `metadata/screen_ids.py` gives. Recorded by `tools/parity/gen_screen_names_vectors.py`.

use ax_core::screen_names::parse_name;
use serde_json::Value;

#[test]
fn every_recorded_name_gives_pythons_answer() {
    let cases: Value = serde_json::from_str(include_str!("screen_names_cases.json")).unwrap();
    let cases = cases.as_array().unwrap();
    assert!(cases.len() > 2000);
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let got = parse_name(name);
        if got.as_ref() != Some(&case["parsed"]) {
            failures.push(format!("{name:?}:\n   rust   {}\n   python {}", got.map(|v| v.to_string()).unwrap_or("None".into()), case["parsed"]));
        }
    }
    assert!(failures.is_empty(), "{} of {} differ:\n{}", failures.len(), cases.len(), failures.iter().take(20).cloned().collect::<Vec<_>>().join("\n"));
}

#[test]
fn a_line_break_is_left_to_python() {
    assert_eq!(parse_name("Movie 2020\n"), None);
}
