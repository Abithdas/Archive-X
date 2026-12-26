//! The account's tier and the upload size limits (`telegram/capabilities.py`, `core/upload_limits.py`).
//!
//! Telegram takes files up to 2 GB from a Free account and 4 GB from a Premium one. Archive X stops 100 MB short of that, so a file
//! near the limit is refused before any of it is sent. The tier comes from the account profile when one is known, otherwise from
//! asking Telegram ([`UploadPolicyCache`], kept 5 minutes); when that fails the Free limit is used, never a larger one.

use std::path::Path;

use serde_json::{json, Value};

use crate::TelegramApi;

pub const FREE_MAX_UPLOAD_BYTES: i64 = 2_000_000_000;
pub const PREMIUM_MAX_UPLOAD_BYTES: i64 = 4_000_000_000;
pub const SAFETY_MARGIN_BYTES: i64 = 100_000_000;
/// How long the policy found for an account is used before Telegram is asked again.
pub const POLICY_CACHE_SECONDS: f64 = 300.0;
pub const OVERSIZED_FILE_POLICIES: [&str; 3] = ["skip", "optimize", "split"];

pub fn account_label(premium: bool) -> &'static str {
    if premium {
        "Premium"
    } else {
        "Free"
    }
}

/// What the connected account may do (`TelegramAccountProfile`). The playback numbers are Archive X's own tuning, not Telegram's limits.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountProfile {
    pub premium: bool,
    pub checked_at: String,
    pub source: String,
}

impl AccountProfile {
    pub fn new(premium: bool, checked_at: impl Into<String>) -> Self {
        Self { premium, checked_at: checked_at.into(), source: "telegram.get_me".into() }
    }

    pub fn max_upload_bytes(&self) -> i64 {
        if self.premium {
            PREMIUM_MAX_UPLOAD_BYTES
        } else {
            FREE_MAX_UPLOAD_BYTES
        }
    }

    /// (min, initial, max) parallel reads of one playback.
    pub fn playback_fetch(&self) -> (i64, i64, i64) {
        if self.premium {
            (4, 8, 16)
        } else {
            (2, 4, 8)
        }
    }

    /// (min, initial, max) transfer sessions of playback.
    pub fn playback_transfer_sessions(&self) -> (i64, i64, i64) {
        if self.premium {
            (4, 8, 16)
        } else {
            (4, 4, 6)
        }
    }

    pub fn to_json(&self) -> Value {
        let (fmin, finit, fmax) = self.playback_fetch();
        let (smin, sinit, smax) = self.playback_transfer_sessions();
        json!({
            "premium": self.premium, "checked_at": self.checked_at, "source": self.source, "account": account_label(self.premium),
            "max_upload_bytes": self.max_upload_bytes(), "playback_min_fetch": fmin, "playback_initial_fetch": finit,
            "playback_max_fetch": fmax, "playback_min_transfer_sessions": smin, "playback_initial_transfer_sessions": sinit,
            "playback_max_transfer_sessions": smax, "profile": if self.premium { "premium" } else { "free" },
        })
    }
}

/// `normalize_oversized_file_policy`: what to do with a file above the safe limit (skip, optimize or split). With none given, an
/// older configuration's `split_upload` decides, else `default`.
pub fn normalize_oversized_file_policy(value: &str, legacy_split_upload: bool, default: &str) -> Result<String, &'static str> {
    let mut raw = ax_core::text::casefold(value.trim());
    if raw.is_empty() {
        let fallback = if default.is_empty() { "optimize" } else { default };
        raw = if legacy_split_upload { "split".into() } else { ax_core::text::casefold(fallback.trim()) };
    }
    if !OVERSIZED_FILE_POLICIES.contains(&raw.as_str()) {
        return Err("Oversized file handling must be one of: skip, optimize, split");
    }
    Ok(raw)
}

/// The upload limits of the connected account.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UploadPolicy {
    pub premium: bool,
    pub telegram_limit_bytes: i64,
    pub safe_limit_bytes: i64,
}

impl UploadPolicy {
    pub fn for_limit(premium: bool, telegram_limit_bytes: i64) -> Self {
        Self { premium, telegram_limit_bytes, safe_limit_bytes: (telegram_limit_bytes - SAFETY_MARGIN_BYTES).max(0) }
    }

    pub fn account_label(&self) -> &'static str {
        account_label(self.premium)
    }

    pub fn safe_limit_gb(&self) -> f64 {
        self.safe_limit_bytes as f64 / 1e9
    }

    pub fn telegram_limit_gb(&self) -> f64 {
        self.telegram_limit_bytes as f64 / 1e9
    }

    pub fn describe(&self) -> String {
        format!(
            "{} account · Telegram limit {:.2} GB · app safe limit {:.2} GB (100 MB safety margin)",
            self.account_label(),
            self.telegram_limit_gb(),
            self.safe_limit_gb()
        )
    }

    /// `upload_policy_dict`.
    pub fn to_json(&self) -> Value {
        json!({
            "premium": self.premium, "account": self.account_label(), "telegram_limit_bytes": self.telegram_limit_bytes,
            "safe_limit_bytes": self.safe_limit_bytes, "safety_margin_bytes": SAFETY_MARGIN_BYTES,
            "telegram_limit_gb": self.telegram_limit_gb(), "safe_limit_gb": self.safe_limit_gb(), "label": self.describe(),
        })
    }
}

/// `human_size`: 1000-based, one decimal (bytes whole).
pub fn human_size(size_bytes: i64) -> String {
    let mut n = size_bytes.max(0) as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if n < 1000.0 || unit == "TB" {
            return if unit == "B" { format!("{} B", n as i64) } else { format!("{n:.1} {unit}") };
        }
        n /= 1000.0;
    }
    unreachable!("TB always answers")
}

/// Why a file may not be uploaded.
#[derive(Debug)]
pub enum UploadRefused {
    /// Above the account's safe limit (`UploadLimitExceeded`).
    TooLarge {
        name: String,
        size_bytes: i64,
        policy: UploadPolicy,
    },
    /// `Upload source does not exist: <path>`.
    Missing(String),
    Io(std::io::Error),
}

impl std::fmt::Display for UploadRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { name, size_bytes, policy } => write!(
                f,
                "Upload skipped: {name} is {}, above the {} application upload cap for a {} account ({} Telegram limit minus 100 MB).",
                human_size(*size_bytes),
                human_size(policy.safe_limit_bytes),
                policy.account_label(),
                human_size(policy.telegram_limit_bytes)
            ),
            Self::Missing(path) => write!(f, "Upload source does not exist: {path}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for UploadRefused {}

/// `get_upload_policy` with its per-client cache: the policy is found once and used for [`POLICY_CACHE_SECONDS`]. `now` is a
/// monotonic clock in seconds.
#[derive(Debug, Default)]
pub struct UploadPolicyCache {
    cached: Option<(UploadPolicy, f64)>,
}

impl UploadPolicyCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// A cache that already holds `policy`, asked at `at`.
    pub fn seeded(policy: UploadPolicy, at: f64) -> Self {
        Self { cached: Some((policy, at)) }
    }

    /// The account's policy: from `profile` when one is known, else from asking Telegram (Free when that fails).
    pub async fn get<T: TelegramApi>(&mut self, api: &T, profile: Option<&AccountProfile>, now: f64) -> UploadPolicy {
        if let Some((policy, at)) = self.cached {
            if now - at < POLICY_CACHE_SECONDS {
                return policy;
            }
        }
        let policy = match profile {
            Some(p) => UploadPolicy::for_limit(p.premium, p.max_upload_bytes()),
            None => {
                let premium = api.me().await.map(|me| me.premium).unwrap_or(false);
                UploadPolicy::for_limit(premium, if premium { PREMIUM_MAX_UPLOAD_BYTES } else { FREE_MAX_UPLOAD_BYTES })
            }
        };
        self.cached = Some((policy, now));
        policy
    }

    /// `ensure_upload_allowed`: the policy, or why the file at `path` may not be uploaded.
    pub async fn ensure_upload_allowed<T: TelegramApi>(&mut self, api: &T, profile: Option<&AccountProfile>, path: &Path, now: f64) -> Result<UploadPolicy, UploadRefused> {
        let policy = self.get(api, profile, now).await;
        let size = match std::fs::metadata(path) {
            Ok(m) => m.len() as i64,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(UploadRefused::Missing(path.display().to_string())),
            Err(e) => return Err(UploadRefused::Io(e)),
        };
        if size > policy.safe_limit_bytes {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            return Err(UploadRefused::TooLarge { name, size_bytes: size, policy });
        }
        Ok(policy)
    }
}
