//! Replays `areas_cases.json` (recorded from Python over a real database by `tools/parity/gen_areas_vectors.py`) on `ax_diag::areas`:
//! each read answers what Python's did, and the area is compared as the text `json.dumps` writes.

use ax_diag::areas::{self, AreaHost};
use ax_diag::py::Unsure;
use serde_json::{Map, Value};

struct Recorded {
    reads: Value,
    events: Vec<Value>,
    raises: Option<String>,
    raised: String,
    tail_asked: Vec<i64>,
}

impl Recorded {
    fn fails(&self, read: &str) -> Result<(), String> {
        if self.raises.as_deref() == Some(read) {
            Err(self.raised.clone())
        } else {
            Ok(())
        }
    }
    fn rows(v: &Value) -> Vec<Map<String, Value>> {
        v.as_array().expect("Python made this read").iter().map(|r| r.as_object().unwrap().clone()).collect()
    }
}

impl AreaHost for Recorded {
    fn jobs(&mut self, limit: i64) -> Result<Vec<Map<String, Value>>, String> {
        self.fails("jobs")?;
        Ok(Self::rows(&self.reads["jobs"][limit.to_string()]))
    }
    fn active_jobs(&mut self, job_type: &str) -> Result<Vec<Map<String, Value>>, String> {
        Ok(Self::rows(&self.reads["active"][job_type]))
    }
    fn get_job(&mut self, job_id: &str) -> Result<Option<Map<String, Value>>, String> {
        let got = self.reads["get"].get(job_id).unwrap_or_else(|| panic!("Python did not look up {job_id}"));
        Ok(got.as_object().cloned())
    }
    fn verified_transfers(&mut self) -> Result<Option<Value>, String> {
        self.fails("verified")?;
        Ok(Some(self.reads["verified"].clone()))
    }
    fn ensure_automation_schema(&mut self) -> Result<(), String> {
        self.fails("schema")
    }
    fn automation_counts(&mut self) -> Result<Vec<(Value, Value)>, String> {
        self.fails("counts")?;
        Ok(self.reads["counts"].as_array().unwrap().iter().map(|r| (r[0].clone(), r[1].clone())).collect())
    }
    fn automation_count(&mut self, which: &str) -> Result<Value, String> {
        Ok(self.reads["count"][which].clone())
    }
    fn event_tail(&mut self, limit: i64) -> Result<Vec<Value>, Unsure> {
        self.tail_asked.push(limit);
        Ok(self.events.clone())
    }
    // the Metadata & Assets area's reads (`tests/metadata_area.rs`)
    fn media_readiness(&mut self) -> Result<Value, String> {
        unreachable!("not read by these areas")
    }
    fn now(&mut self) -> f64 {
        unreachable!("not read by these areas")
    }
    fn note_ignored(&mut self, _place: &str) {
        unreachable!("not read by these areas")
    }
}

#[test]
fn each_area_matches_python() {
    let file: Value = serde_json::from_str(include_str!("areas_cases.json")).unwrap();
    let cases = file["cases"].as_array().unwrap();
    assert!(cases.len() >= 20);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let text = |k: &str| serde_json::from_str::<Value>(case[k].as_str().unwrap()).unwrap();
        let mut host = Recorded {
            reads: text("reads"),
            events: text("events").as_array().unwrap().clone(),
            raises: case["raises"].as_str().map(str::to_string),
            raised: case["raised"].as_str().unwrap_or_default().to_string(),
            tail_asked: Vec::new(),
        };
        let limit = case["limit"].as_i64().unwrap();
        let answer = match case["area"].as_str().unwrap() {
            "telegram_transfer" => areas::telegram_transfer(&mut host, limit),
            _ => areas::content_automation(&mut host, limit),
        }
        .unwrap_or_else(|_| panic!("{name}: unsure"));
        assert_eq!(ax_core::pyjson::dumps(&answer, true), case["answer"].as_str().unwrap(), "{name}");
        assert_eq!(serde_json::json!(host.tail_asked), case["tail_asked"], "{name}: event tail");
    }
}

#[test]
fn a_detail_python_reads_and_serde_does_not_is_left_to_python() {
    let reads = serde_json::json!({
        "jobs": {"8": [{"id": "t1", "job_type": "TELEGRAM_TRANSFER", "detail": "{\"x\": NaN}"}]},
        "active": {"TELEGRAM_TRANSFER": [], "UPLOAD_LOCAL": [], "MEDIA_MANAGER": []},
    });
    let mut host = Recorded { reads, events: Vec::new(), raises: None, raised: String::new(), tail_asked: Vec::new() };
    assert_eq!(areas::telegram_transfer(&mut host, 8), Err(Unsure));
}
