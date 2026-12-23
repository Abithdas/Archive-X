//! Replays `metadata_area_cases.json` (recorded from Python by `tools/parity/gen_metadata_area_vectors.py`): `progress_snapshot` on
//! saved checkpoints of every shape, and `metadata_assets_diagnostics` over a real database, each compared as the text `json.dumps`
//! writes, with the errors Python noted as ignored.

use ax_core::pyjson::dumps;
use ax_diag::areas::{self, AreaHost};
use ax_diag::metadata_progress::{lenient_int, progress_snapshot};
use ax_diag::py::Unsure;
use serde_json::{json, Map, Value};

fn cases() -> Vec<Value> {
    let all: Value = serde_json::from_str(include_str!("metadata_area_cases.json")).unwrap();
    all["cases"].as_array().unwrap().clone()
}

fn parse(v: &Value) -> Value {
    serde_json::from_str(v.as_str().unwrap()).unwrap()
}

#[test]
fn the_progress_is_made_as_python_makes_it() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "progress") {
        let name = c["name"].as_str().unwrap();
        let got = progress_snapshot(&parse(&c["detail"]), c["now"].as_f64().unwrap()).unwrap_or_else(|_| panic!("{name}: unsure"));
        assert_eq!(dumps(&got.value, true), c["answer"].as_str().unwrap(), "{name}");
        let noted = if got.fell_back { json!(["metadata_channel_pipeline.progress_snapshot"]) } else { json!([]) };
        assert_eq!(noted, c["noted"], "{name}");
        checked += 1;
    }
    assert_eq!(checked, 59);
}

struct Recorded {
    reads: Value,
    events: Vec<Value>,
    raises: Option<String>,
    raised: String,
    readiness: Value,
    now: f64,
    tail_asked: Vec<i64>,
    noted: Vec<String>,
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
        self.fails("active")?;
        Ok(Self::rows(&self.reads["active"][job_type]))
    }
    fn get_job(&mut self, _job_id: &str) -> Result<Option<Map<String, Value>>, String> {
        unreachable!("the Metadata & Assets area looks up no job")
    }
    fn verified_transfers(&mut self) -> Result<Option<Value>, String> {
        unreachable!()
    }
    fn ensure_automation_schema(&mut self) -> Result<(), String> {
        unreachable!()
    }
    fn automation_counts(&mut self) -> Result<Vec<(Value, Value)>, String> {
        unreachable!()
    }
    fn automation_count(&mut self, _which: &str) -> Result<Value, String> {
        unreachable!()
    }
    fn event_tail(&mut self, limit: i64) -> Result<Vec<Value>, Unsure> {
        self.tail_asked.push(limit);
        Ok(self.events.clone())
    }
    fn media_readiness(&mut self) -> Result<Value, String> {
        self.fails("readiness")?;
        Ok(self.readiness.clone())
    }
    fn now(&mut self) -> f64 {
        self.now
    }
    fn note_ignored(&mut self, place: &str) {
        self.noted.push(place.into());
    }
}

#[test]
fn the_area_matches_python() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "area") {
        let name = c["name"].as_str().unwrap();
        let mut host = Recorded {
            reads: parse(&c["reads"]),
            events: parse(&c["events"]).as_array().unwrap().clone(),
            raises: c["raises"].as_str().map(str::to_string),
            raised: c["raised"].as_str().unwrap_or_default().to_string(),
            readiness: parse(&c["readiness"]),
            now: c["now"].as_f64().unwrap(),
            tail_asked: Vec::new(),
            noted: Vec::new(),
        };
        let answer = areas::metadata_assets(&mut host, c["limit"].as_i64().unwrap()).unwrap_or_else(|_| panic!("{name}: unsure"));
        assert_eq!(dumps(&answer, true), c["answer"].as_str().unwrap(), "{name}");
        assert_eq!(json!(host.tail_asked), c["tail_asked"], "{name}: event tail");
        assert_eq!(json!(host.noted), c["noted"], "{name}: noted");
        checked += 1;
    }
    assert_eq!(checked, 17);
}

#[test]
fn numbers_python_reads_and_this_port_does_not_are_left_to_python() {
    for v in [json!("١٢"), json!(" ¹ "), json!(9_007_199_254_740_993_i64), json!(u64::MAX), json!("99999999999999999999")] {
        assert_eq!(lenient_int(&v), Err(Unsure), "{v}");
    }
    // a state outside ASCII, whose upper case Python decides
    let detail = json!({"stages": ["metadata"], "channel_queue": [{"channel_id": "x", "state": "straße"}]});
    assert_eq!(progress_snapshot(&detail, 0.0), Err(Unsure));
    // a checkpoint Python's json reads and serde does not
    assert_eq!(progress_snapshot(&json!("{\"x\": NaN}"), 0.0), Err(Unsure));
}
