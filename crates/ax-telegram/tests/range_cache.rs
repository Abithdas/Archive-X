//! `ax_telegram::range_cache::RangeCache` behaves as Python's `core/scan_range_cache.py`: every case of `range_cache_cases.json`,
//! recorded from Python by `tools/parity/gen_range_cache_vectors.py`, runs here operation by operation with the same limits and clock,
//! and each answer and the state after it (files in least-recently-used order with their ranges, the byte count, the pins, whether a
//! scan folder is open) are compared.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ax_telegram::fake::document_bytes;
use ax_telegram::range_cache::{Claim, Key, Limits, RangeCache, Reservation, Waiter};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn key(v: &Value) -> Option<Key> {
    let a = v.as_array()?;
    Some((a[0].as_i64()?, a[1].as_i64()?, a[2].as_i64()?))
}

fn state(cache: &RangeCache) -> Value {
    let files: Vec<Value> = cache
        .files()
        .into_iter()
        .map(|(k, ranges)| json!([[k.0, k.1, k.2], ranges.iter().map(|(b, l)| json!([b, l])).collect::<Vec<_>>()]))
        .collect();
    let root = cache.scan_folder();
    let mut pins = Vec::new();
    for (k, _) in cache.files().into_iter().chain(known_keys()) {
        let rows = cache.pins(k);
        if rows.is_empty() || pins.iter().any(|p: &(Key, Value)| p.0 == k) {
            continue;
        }
        let rows: Vec<Value> = rows
            .iter()
            .map(|(b, e, p)| {
                let rel = root.as_ref().and_then(|r| p.strip_prefix(r).ok()).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
                json!([b, e, rel])
            })
            .collect();
        pins.push((k, json!([[k.0, k.1, k.2], rows])));
    }
    json!({"files": files, "total": cache.stats().bytes, "pins": pins.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "scan_open": root.is_some()})
}

/// The keys the cases use, so pins of a file no longer in memory are seen too (Python lists pins in the order first pinned; the
/// cases pin one file at a time, so the order is the same).
fn known_keys() -> Vec<(Key, Vec<(i64, usize)>)> {
    [11, 12, 13, 14].iter().map(|&m| ((if m < 13 { -1001000000001 } else { -1001000000002 }, m, 50_000), vec![])).collect()
}

#[test]
fn the_defaults_are_pythons() {
    let cases: Value = serde_json::from_str(include_str!("range_cache_cases.json")).unwrap();
    let d = &cases["defaults"];
    let limits = Limits::default();
    assert_eq!(limits.max_total_bytes, d["max_total"].as_i64().unwrap());
    assert_eq!(limits.max_file_bytes, d["max_file"].as_i64().unwrap());
    assert_eq!(limits.ttl_seconds, d["ttl"].as_f64().unwrap());
}

#[test]
fn every_case_behaves_as_python() {
    let cases: Value = serde_json::from_str(include_str!("range_cache_cases.json")).unwrap();
    let cases = cases["cases"].as_array().unwrap();
    assert!(cases.len() >= 8);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let l = &case["limits"];
        let clock = Arc::new(Mutex::new(1000.0_f64));
        let c = clock.clone();
        let limits = Limits { max_total_bytes: l["max_total"].as_i64().unwrap(), max_file_bytes: l["max_file"].as_i64().unwrap(), ttl_seconds: l["ttl"].as_f64().unwrap() };
        let cache = RangeCache::with(limits, Box::new(move || *c.lock().unwrap()));
        let mut claims: HashMap<usize, (Vec<Reservation>, Option<Waiter>)> = HashMap::new();
        let mut scans: HashMap<usize, String> = HashMap::new();
        for (i, (op, expected)) in case["ops"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let k = key(&op["key"]);
            let (offset, len) = (op["offset"].as_i64().unwrap_or(0), op["len"].as_i64().unwrap_or(0));
            let answer = match op["op"].as_str().unwrap() {
                "store" => {
                    let data = match k {
                        Some(k) => document_bytes(k.1, offset, len),
                        None => vec![b'x'; len.max(0) as usize],
                    };
                    cache.store(k, offset, &data);
                    Value::Null
                }
                "read" => match cache.read(k, offset, len) {
                    None => Value::Null,
                    Some(found) => {
                        if !found.is_empty() {
                            assert_eq!(found, document_bytes(k.unwrap().1, offset, len), "{name}: op {i} bytes");
                        }
                        json!({"len": found.len(), "sha256": format!("{:x}", Sha256::digest(&found))})
                    }
                },
                "gaps" => json!(cache.gaps(k, offset, len)),
                "claim" => match cache.claim_missing(k, offset, len) {
                    Claim::Reserved(r) => {
                        let v = json!({"reserved": r.iter().map(|r| json!([r.start, r.end])).collect::<Vec<_>>()});
                        claims.insert(i, (r, None));
                        v
                    }
                    Claim::Wait(w) => {
                        claims.insert(i, (Vec::new(), Some(w)));
                        json!({"wait": true})
                    }
                },
                "release" => {
                    cache.release_reservations(k, &claims[&(op["claim"].as_u64().unwrap() as usize)].0);
                    Value::Null
                }
                "is_set" => json!(claims[&(op["claim"].as_u64().unwrap() as usize)].1.as_ref().unwrap().is_set()),
                "tick" => {
                    *clock.lock().unwrap() += op["seconds"].as_f64().unwrap();
                    Value::Null
                }
                "begin_scan" => {
                    scans.insert(i, cache.begin_scan().unwrap());
                    Value::Null
                }
                "end_scan" => {
                    cache.end_scan(op["scan"].as_u64().and_then(|s| scans.get(&(s as usize))).map(String::as_str));
                    Value::Null
                }
                "pin" => {
                    let ranges: Vec<(i64, i64)> = op["ranges"].as_array().unwrap().iter().map(|r| (r[0].as_i64().unwrap(), r[1].as_i64().unwrap())).collect();
                    json!(cache.pin_ranges(k, &ranges))
                }
                "break_pin" => {
                    let (_, _, path) = cache.pins(k.unwrap())[op["index"].as_u64().unwrap() as usize].clone();
                    std::fs::remove_file(path).unwrap();
                    Value::Null
                }
                "stats" => {
                    let s = cache.stats();
                    json!({"files": s.files, "bytes": s.bytes, "inflight_ranges": s.inflight_ranges, "ttl_seconds": s.ttl_seconds})
                }
                other => panic!("unknown op {other}"),
            };
            assert_eq!(answer, expected["answer"], "{name}: op {i} {op} answer");
            assert_eq!(state(&cache), expected["state"], "{name}: op {i} {op} state");
        }
        cache.end_scan(None);
    }
}

#[tokio::test]
async fn a_waiting_reader_wakes_when_the_range_is_released() {
    let cache = Arc::new(RangeCache::new());
    let k = Some((-1001000000001, 5, 10_000));
    let Claim::Reserved(mine) = cache.claim_missing(k, 0, 4096) else { panic!("first claim waits") };
    let Claim::Wait(mut waiter) = cache.claim_missing(k, 1024, 10) else { panic!("an overlapping claim must wait") };
    let other = cache.clone();
    let woke = tokio::spawn(async move {
        waiter.wait().await;
        other.read(k, 1024, 10)
    });
    cache.store(k, 0, &document_bytes(5, 0, 4096));
    cache.release_reservations(k, &mine);
    assert_eq!(woke.await.unwrap(), Some(document_bytes(5, 1024, 10)));
}

#[test]
fn the_scan_folder_is_removed_when_the_last_scan_ends() {
    let cache = RangeCache::new();
    let k = Some((-1001000000001, 5, 10_000));
    cache.store(k, 0, &document_bytes(5, 0, 100));
    let first = cache.begin_scan().unwrap();
    let second = cache.begin_scan().unwrap();
    assert_eq!(cache.pin_ranges(k, &[(0, 100)]), 100);
    let folder = cache.scan_folder().unwrap();
    assert!(folder.join("-1001000000001/5_10000/0_100.bin").is_file());
    cache.end_scan(Some(&first));
    assert!(folder.is_dir());
    cache.end_scan(Some(&second));
    assert!(!folder.exists());
    assert!(cache.pins((-1001000000001, 5, 10_000)).is_empty());
}
