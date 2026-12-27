//! `ax_telegram::limits` gives the tiers, sizes and upload refusals of Python's `telegram/capabilities.py` and `core/upload_limits.py`:
//! every case of `limits_cases.json`, recorded by `tools/parity/gen_upload_limits_vectors.py`, the account lookups on the fake
//! Telegram with the same clock readings.

mod winpath;
use ax_telegram::fake::FakeTelegram;
use ax_telegram::limits::{human_size, normalize_oversized_file_policy, AccountProfile, UploadPolicy, UploadPolicyCache, UploadRefused};
use serde_json::{json, Value};
use winpath::*;

fn cases() -> Value {
    serde_json::from_str(include_str!("limits_cases.json")).unwrap()
}

#[test]
fn sizes_policies_tiers_and_refusals_are_pythons() {
    let all = cases();
    for pair in all["sizes"].as_array().unwrap() {
        assert_eq!(human_size(pair[0].as_i64().unwrap()), pair[1].as_str().unwrap(), "{pair}");
    }
    for c in all["policies"].as_array().unwrap() {
        let value = c["value"].as_str().unwrap_or("");
        let got = normalize_oversized_file_policy(value, c["legacy"].as_bool().unwrap_or(false), c["default"].as_str().unwrap_or("optimize"));
        let got = match got {
            Ok(a) => json!(a),
            Err(e) => json!({"error": e}),
        };
        let want = c.get("answer").cloned().unwrap_or_else(|| json!({"error": c["error"]}));
        assert_eq!(got, want, "{c}");
    }
    for (tier, premium) in [("free", false), ("premium", true)] {
        assert_eq!(AccountProfile::new(premium, "2026-01-01T00:00:00+00:00").to_json(), all["profiles"][tier]);
        let p = AccountProfile::new(premium, "");
        assert_eq!(UploadPolicy::for_limit(premium, p.max_upload_bytes()).to_json(), all["tiers"][tier]);
    }
    for r in all["refused"].as_array().unwrap() {
        let premium = r["premium"].as_bool().unwrap();
        let policy = UploadPolicy::for_limit(premium, AccountProfile::new(premium, "").max_upload_bytes());
        let e = UploadRefused::TooLarge { name: r["name"].as_str().unwrap().into(), size_bytes: r["size"].as_i64().unwrap(), policy };
        assert_eq!(e.to_string(), r["text"].as_str().unwrap());
    }
}

#[tokio::test]
async fn the_account_is_asked_once_in_five_minutes_and_free_when_it_cannot_be() {
    let all = cases();
    for a in all["accounts"].as_array().unwrap() {
        let tg = FakeTelegram::new(&json!({"channels": [], "me": a["me"]}));
        let profile = a["profile"].as_bool().map(|p| AccountProfile::new(p, "x"));
        let mut cache = UploadPolicyCache::new();
        for s in a["steps"].as_array().unwrap() {
            let before = tg.calls().get("get_me").copied().unwrap_or(0);
            let policy = cache.get(&tg, profile.as_ref(), s["at"].as_f64().unwrap()).await;
            let asked = tg.calls().get("get_me").copied().unwrap_or(0) - before;
            assert_eq!(json!({"at": s["at"], "policy": policy.to_json(), "asked": asked}), *s, "{}", a["name"]);
        }
    }
}

#[tokio::test]
async fn a_file_is_refused_above_the_safe_limit_and_when_missing() {
    let all = cases();
    let dir = tempfile::tempdir().unwrap();
    for f in all["files"].as_array().unwrap() {
        let premium = f["premium"].as_bool().unwrap();
        let tg = FakeTelegram::new(&json!({"channels": [], "me": {"id": 9, "premium": premium}}));
        let size = f["size"].as_i64();
        let label = size.map(|s| s.to_string()).unwrap_or_else(|| "None".into());
        let path = dir.path().join(format!("clip {label}.mp4"));
        if let Some(s) = size {
            std::fs::File::create(&path).unwrap().set_len(s as u64).unwrap();
        }
        let mut got = match UploadPolicyCache::new().ensure_upload_allowed(&tg, None, &path, 0.0).await {
            Ok(p) => json!({"allowed": p.to_json()}),
            Err(UploadRefused::TooLarge { name, size_bytes, policy }) => {
                let text = UploadRefused::TooLarge { name, size_bytes, policy }.to_string();
                json!({"refused": text, "size": size_bytes})
            }
            Err(e) => json!({"missing": posix(&e.to_string(), &[(&dir.path().display().to_string(), "<dir>")])}),
        };
        got["premium"] = json!(premium);
        got["size"] = f["size"].clone();
        assert_eq!(got, *f);
        if size.is_some() {
            std::fs::remove_file(&path).unwrap();
        }
    }
}
