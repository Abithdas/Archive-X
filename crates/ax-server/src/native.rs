//! Routes answered by the front door itself instead of the Python backend.
//!
//! Each route is switched on by name (`--native-routes photos_channels`, or `all`); with the list empty, which is the
//! default, nothing here is reachable and every request goes to Python. Every answer carries `X-Served-By`, so it is always
//! visible which side produced it, and `tools/parity/compare.py` can prove an enabled route gives Python's answer.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::Connection;
use ax_db::sessions::{cookie_value, SESSION_COOKIE};
use ax_db::{Db, Writer};
use hyper::{HeaderMap, Method, Response, StatusCode};
use serde_json::{Map, Value};

use crate::auth::{json_error, Auth};
use crate::optimize::json_response;
use crate::proxy::{Body, Proxy};

/// Every route that can be answered here, by name.
pub const ROUTES: &[&str] = &[
    "photos_channels",
    "performers_list",
    "studios_list",
    "tag_taxonomy",
    "performer_videos",
    "photo_thumbnail",
    "photo_preview",
    "photo_image",
    "source_channels",
    "library_channels",
    "search",
    "studio_family",
    "performer_edit",
    "studio_edit",
    "performer_metadata",
    "face_groups_fast",
    "channel_videos",
    "studio_videos",
    "tag_videos",
    "library_list",
    "tags_list",
    "studio_metadata",
    "photos_list",
    "play_progress",
    "play_history",
    "entity_favorite_toggle",
    "entity_favorite_status",
    "markers_list",
    "marker_create",
    "marker_delete",
    "library_favorite_toggle",
    "library_bulk_favorite",
    "local_stream",
    "cached_stream",
    "ai_history",
    "ai_investigations",
    "settings_scan_schedule",
    "settings_metadata",
    "settings_folder_preference",
    "settings_weblogin",
    "video_lookup",
    "mapping_locks",
    "mapping_history",
    "library_summary",
    "performer_gender_missing",
    "library_health",
    "face_performer_search",
    "faces_of_photo",
    "photo_scan_status",
    "face_crop",
    "performer_career_counts",
    "studio_career_counts",
    "metadata_provenance",
    "settings_experience",
    "settings_experience_save",
    "media_recommendations",
    "performer_similar",
    "performer_suggested",
    "studio_suggested",
    "duplicates_all",
    "performer_duplicate_audit",
    "entity_lookup",
    "auto_match_review",
    "scene_match_review",
    "channel_marks",
    "channel_edit",
    "local_folder_settings",
    "operations_workflows",
    "caption_sync_state",
    "automation_config",
    "media_suggestions",
    "snapshot_suggestions",
    "screen_of_media",
    "screen_calendar",
    "screen_review",
    "thumbnail_index_status",
    "performer_image",
    "studio_image",
    "desktop_session",
    "auth_login",
    "auth_logout",
    "auth_open",
];

/// A request that belongs to an enabled native route.
pub struct Match {
    pub name: &'static str,
    pub id: Option<i64>,
    /// The channel and message of a path with two numbers (`/api/play/history/{channel}/{message}`).
    pub pair: Option<(i64, i64)>,
    /// `performer` or `studio` for the favourite routes.
    pub kind: Option<&'static str>,
    /// A POST: the front door reads the body before asking `handle`.
    pub needs_body: bool,
    /// A request that changes data: the cross-site guard applies.
    pub mutating: bool,
    /// A text value from the path (the job id of `/api/photos/scan-status/{job_id}`), percent-decoded.
    pub text: Option<String>,
}

/// What a request carries besides its path and query.
pub struct Ctx<'a> {
    pub body: &'a [u8],
    pub host: &'a str,
    /// The desktop app's launch secret, when there is one.
    pub secret: Option<&'a str>,
    /// The request came in over https.
    pub tls: bool,
}

pub struct Native {
    enabled: HashSet<&'static str>,
    auth: Auth,
    pub(crate) db: Db,
    pub(crate) writer: Writer,
    pub(crate) proxy: Arc<Proxy>,
    touched: Mutex<HashMap<String, Instant>>,
    touch_interval: Duration,
    /// Where Python keeps finished playback copies (native_stream.rs), asked once.
    pub(crate) asset_dir: Mutex<Option<std::path::PathBuf>>,
    /// The user-data and cache folders (config.USER_DATA_DIR, config.CACHE_DIR), asked of the backend once.
    pub(crate) photo_roots: Mutex<Option<(std::path::PathBuf, std::path::PathBuf)>>,
    /// Where the sealed settings live (native_settings.rs), asked of the backend once.
    pub(crate) settings_stores: Mutex<Option<Arc<ax_db::settings::Stores>>>,
    /// The desktop app's landing page (native_desktop.rs), asked of the backend once.
    pub(crate) desktop_landing: Mutex<Option<String>>,
    /// Content Automation's default download and engine folders, asked of the backend once.
    pub(crate) automation_dirs: Mutex<Option<(String, String)>>,
    /// Failed sign-ins per client address (native_login.rs).
    pub(crate) limiter: crate::native_login::Limiter,
}

impl Native {
    /// `None` when no route is switched on (the database is then not even opened).
    pub fn new(routes: &[String], db_path: Option<&std::path::Path>, proxy: Arc<Proxy>, touch_interval: Duration) -> Result<Option<Native>, String> {
        let mut enabled = HashSet::new();
        for name in routes {
            if name == "none" {
                continue;
            } else if name == "all" {
                enabled.extend(ROUTES.iter().copied());
            } else if let Some(r) = ROUTES.iter().find(|r| **r == name) {
                enabled.insert(*r);
            } else {
                return Err(format!("unknown native route {name:?}; available: {}", ROUTES.join(", ")));
            }
        }
        if enabled.is_empty() {
            return Ok(None);
        }
        let path = db_path.ok_or("native routes need --db")?;
        let db = Db::open_read_only(path).map_err(|e| e.to_string())?;
        Ok(Some(Native {
            enabled,
            auth: Auth::new(db.clone()),
            writer: Writer::new(db.path()),
            db,
            proxy,
            touched: Mutex::new(HashMap::new()),
            touch_interval,
            asset_dir: Mutex::new(None),
            photo_roots: Mutex::new(None),
            settings_stores: Mutex::new(None),
            desktop_landing: Mutex::new(None),
            automation_dirs: Mutex::new(None),
            limiter: Default::default(),
        }))
    }

    /// Does this path name an item that exists but belongs to the other SFW / NSFW mode (ax_db::content_guard)? `false` when only
    /// Python can tell, or the database cannot be read: the request then goes on, and Python's own guard decides.
    pub async fn hides(&self, raw_path: &str) -> bool {
        let Ok(path) = percent_encoding::percent_decode_str(raw_path).decode_utf8() else { return false };
        if !matches!(ax_db::content_guard::target(&path), Ok(Some(_))) {
            return false;
        }
        let path = path.into_owned();
        match self.db.read(move |c| ax_db::content_guard::hidden(c, &path)).await {
            Ok(found) => found == Some(true),
            Err(e) => {
                tracing::warn!("content guard: {e}");
                false
            }
        }
    }

    /// The session check, for the other routes answered by the front door.
    pub fn auth(&self) -> Auth {
        self.auth.clone()
    }

    pub fn names(&self) -> Vec<&'static str> {
        let mut v: Vec<_> = self.enabled.iter().copied().collect();
        v.sort();
        v
    }

    /// The enabled route this request is for, with the number in its path if it has one.
    pub fn route_for(&self, method: &Method, path: &str) -> Option<Match> {
        if matches!(*method, Method::GET | Method::HEAD) {
            if let Some((kind, channel, message)) = crate::native_stream::match_path(path) {
                let name = if kind == crate::native_stream::FileKind::Local { "local_stream" } else { "cached_stream" };
                // `kind` carries "head" for a HEAD request (headers only, no body).
                let head = (*method == Method::HEAD).then_some("head");
                return self
                    .enabled
                    .get(name)
                    .map(|n| Match { name: n, id: None, pair: Some((channel, message)), kind: head, needs_body: false, mutating: false, text: None });
            }
        }
        // `/api/media/{id}/...` (one segment, such as /api/media/snapshot-suggestions, is a fixed path below)
        if let Some(rest) = path.strip_prefix("/api/media/").filter(|r| r.contains('/')) {
            let mut it = rest.split('/');
            let (id, tail, marker) = (it.next()?, it.next()?, it.next());
            let digits = |v: &str| {
                let d = v.strip_prefix('-').unwrap_or(v);
                !d.is_empty() && d.len() <= 18 && d.bytes().all(|b| b.is_ascii_digit())
            };
            if tail == "recommendations" && marker.is_none() && *method == Method::GET && digits(id) {
                let id = id.parse::<i64>().ok()?;
                return self
                    .enabled
                    .get("media_recommendations")
                    .map(|n| Match { name: n, id: Some(id), pair: None, kind: None, needs_body: false, mutating: false, text: None });
            }
            if tail != "markers" || it.next().is_some() || !digits(id) {
                return None;
            }
            let id = id.parse::<i64>().ok()?;
            let (name, pair, body) = match (method.clone(), marker) {
                (Method::GET, None) => ("markers_list", None, false),
                (Method::POST, None) => ("marker_create", None, true),
                (Method::DELETE, Some(mk)) if digits(mk) => ("marker_delete", Some((id, mk.parse::<i64>().ok()?)), false),
                _ => return None, // /markers/sync and the rest stay in Python
            };
            return self
                .enabled
                .get(name)
                .map(|n| Match { name: n, id: Some(id), pair, kind: None, needs_body: body, mutating: *method != Method::GET, text: None });
        }
        if let Some(rest) = path.strip_prefix("/api/entities/") {
            let name = match *method {
                Method::POST => "entity_favorite_toggle",
                Method::GET => "entity_favorite_status",
                _ => return None,
            };
            let mut it = rest.split('/');
            let (kind, id, tail) = (it.next()?, it.next()?, it.next()?);
            let kind = match kind {
                "performer" => "performer",
                "studio" => "studio",
                _ => return None, // Python folds case and answers 400 for others
            };
            let digits = id.strip_prefix('-').unwrap_or(id);
            if tail != "favorite" || it.next().is_some() || digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let id = id.parse::<i64>().ok()?;
            return self.enabled.get(name).map(|n| Match {
                name: n,
                id: Some(id),
                pair: None,
                kind: Some(kind),
                needs_body: *method == Method::POST,
                mutating: *method == Method::POST,
                text: None,
            });
        }
        if *method == Method::POST {
            let sign_in = match path {
                "/login" => Some(("auth_login", true)),
                "/logout" => Some(("auth_logout", false)),
                "/api/auth/open" => Some(("auth_open", false)),
                _ => None,
            };
            if let Some((name, body)) = sign_in {
                return self.enabled.get(name).map(|n| Match { name: n, id: None, pair: None, kind: None, needs_body: body, mutating: true, text: None });
            }
            if path == "/api/library/bulk-favorite" {
                return self
                    .enabled
                    .get("library_bulk_favorite")
                    .map(|n| Match { name: n, id: None, pair: None, kind: None, needs_body: true, mutating: true, text: None });
            }
            if let Some(id) = path.strip_prefix("/api/library/").and_then(|r| r.strip_suffix("/favorite")) {
                let digits = id.strip_prefix('-').unwrap_or(id);
                if !digits.is_empty() && digits.len() <= 18 && digits.bytes().all(|b| b.is_ascii_digit()) {
                    let id = id.parse::<i64>().ok()?;
                    return self.enabled.get("library_favorite_toggle").map(|n| Match {
                        name: n,
                        id: Some(id),
                        pair: None,
                        kind: None,
                        needs_body: false,
                        mutating: true,
                        text: None,
                    });
                }
                return None;
            }
        }
        if method == Method::POST && path == "/api/settings/experience" {
            return self
                .enabled
                .get("settings_experience_save")
                .map(|n| Match { name: n, id: None, pair: None, kind: None, needs_body: true, mutating: true, text: None });
        }
        if method == Method::POST && path == "/api/play/progress" {
            return self.enabled.get("play_progress").map(|n| Match { name: n, id: None, pair: None, kind: None, needs_body: true, mutating: true, text: None });
        }
        if method != Method::GET {
            return None;
        }
        if let Some(rest) = path.strip_prefix("/api/play/history/") {
            let (c, m) = rest.split_once('/')?;
            let int = |v: &str| {
                let digits = v.strip_prefix('-').unwrap_or(v);
                (!digits.is_empty() && digits.len() <= 18 && digits.bytes().all(|b| b.is_ascii_digit())).then(|| v.parse::<i64>().ok()).flatten()
            };
            let pair = (int(c)?, int(m)?);
            return self
                .enabled
                .get("play_history")
                .map(|n| Match { name: n, id: None, pair: Some(pair), kind: None, needs_body: false, mutating: false, text: None });
        }
        if let Some(rest) = path.strip_prefix("/api/photos/") {
            let mut it = rest.split('/');
            if let (Some(c), Some(m), Some(k), None) = (it.next(), it.next(), it.next(), it.next()) {
                if let Some(file) = crate::native_photos::PhotoFile::from_name(k) {
                    // plain integers spelled the one way Python's string compare would find them
                    let (channel, message) = (c.parse::<i64>().ok().filter(|n| n.to_string() == c)?, m.parse::<i64>().ok().filter(|n| n.to_string() == m)?);
                    let (name, kind) = match file {
                        crate::native_photos::PhotoFile::Thumbnail => ("photo_thumbnail", "thumbnail"),
                        crate::native_photos::PhotoFile::Preview => ("photo_preview", "preview"),
                        crate::native_photos::PhotoFile::Image => ("photo_image", "image"),
                    };
                    return self.enabled.get(name).map(|n| Match {
                        name: n,
                        id: None,
                        pair: Some((channel, message)),
                        kind: Some(kind),
                        needs_body: false,
                        mutating: false,
                        text: None,
                    });
                }
            }
        }
        if *method == Method::GET {
            // FastAPI's `str` path value is the percent-decoded segment (a decoded "/" is another route)
            if let Some(raw) = path.strip_prefix("/api/photos/scan-status/") {
                let id = percent_encoding::percent_decode_str(raw).decode_utf8().ok()?;
                if raw.is_empty() || raw.contains('/') || id.contains('/') {
                    return None;
                }
                return self.enabled.get("photo_scan_status").map(|n| Match {
                    name: n,
                    id: None,
                    pair: None,
                    kind: None,
                    needs_body: false,
                    mutating: false,
                    text: Some(id.into_owned()),
                });
            }
            if let Some(raw) = path.strip_prefix("/api/metadata/provenance/") {
                let id = crate::native_mapping::plain_int(raw)?;
                return self
                    .enabled
                    .get("metadata_provenance")
                    .map(|n| Match { name: n, id: Some(id), pair: None, kind: None, needs_body: false, mutating: false, text: None });
            }
            if let Some(raw) = path.strip_prefix("/api/photos/faces/crops/") {
                // FastAPI's `int` takes more spellings; only a plain integer is answered here
                let id = crate::native_mapping::plain_int(raw)?;
                return self
                    .enabled
                    .get("face_crop")
                    .map(|n| Match { name: n, id: Some(id), pair: None, kind: None, needs_body: false, mutating: false, text: None });
            }
        }
        if let Some(id) = path.strip_prefix("/api/mapping/history/") {
            // FastAPI's `int` takes more spellings; only a plain integer is answered here
            let digits = id.strip_prefix('-').unwrap_or(id);
            if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let id = id.parse::<i64>().ok()?;
            return self
                .enabled
                .get("mapping_history")
                .map(|n| Match { name: n, id: Some(id), pair: None, kind: None, needs_body: false, mutating: false, text: None });
        }
        let (name, id) = match path {
            "/api/photos/channels" => ("photos_channels", None),
            "/api/performers" => ("performers_list", None),
            "/api/studios" => ("studios_list", None),
            "/api/tag-taxonomy" => ("tag_taxonomy", None),
            "/api/source-channels" => ("source_channels", None),
            "/api/channels" => ("library_channels", None),
            "/api/search" => ("search", None),
            "/api/photos/faces/groups" => ("face_groups_fast", None),
            "/api/library" => ("library_list", None),
            "/api/tags" => ("tags_list", None),
            "/api/photos" => ("photos_list", None),
            "/api/ai/history" => ("ai_history", None),
            "/api/ai/investigations" => ("ai_investigations", None),
            "/api/settings/scan-schedule" => ("settings_scan_schedule", None),
            "/api/settings/metadata" => ("settings_metadata", None),
            "/api/settings/folder-preference" => ("settings_folder_preference", None),
            "/api/settings/weblogin" => ("settings_weblogin", None),
            "/api/settings/experience" => ("settings_experience", None),
            "/api/videos/lookup" => ("video_lookup", None),
            "/api/mapping/locks" => ("mapping_locks", None),
            "/api/operations/library-summary" => ("library_summary", None),
            "/api/performer-gender/missing" => ("performer_gender_missing", None),
            "/api/operations/library-health" => ("library_health", None),
            "/api/channel-maintenance/duplicates/all" => ("duplicates_all", None),
            "/api/performers/duplicate-audit" => ("performer_duplicate_audit", None),
            "/api/entity-lookup" => ("entity_lookup", None),
            "/api/metadata/auto-match-review" => ("auto_match_review", None),
            "/api/metadata/scene-match-review" => ("scene_match_review", None),
            "/api/telegram/channel-marks" => ("channel_marks", None),
            "/api/local-folders/settings" => ("local_folder_settings", None),
            "/api/operations/workflows" => ("operations_workflows", None),
            "/api/media/caption-sync" => ("caption_sync_state", None),
            "/api/operations/automation/config" => ("automation_config", None),
            "/api/media/suggestions" => ("media_suggestions", None),
            "/api/media/snapshot-suggestions" => ("snapshot_suggestions", None),
            "/api/screen/of-media" => ("screen_of_media", None),
            "/api/screen/calendar.ics" => ("screen_calendar", None),
            "/api/screen/review" => ("screen_review", None),
            "/api/operations/thumbnails/status" => ("thumbnail_index_status", None),
            "/api/photos/faces/performers" => ("face_performer_search", None),
            "/api/photos/faces/of-photo" => ("faces_of_photo", None),
            "/desktop/session" => ("desktop_session", None),
            _ => {
                let rest = path.strip_prefix("/api/")?;
                let (kind, tail) = rest.split_once('/')?;
                let (id, tail) = tail.split_once('/')?;
                let name = match (kind, tail) {
                    ("channels", "videos") => "channel_videos",
                    ("channels", "edit") => "channel_edit",
                    ("performers", "videos") => "performer_videos",
                    ("performers", "edit") => "performer_edit",
                    ("studios", "family") => "studio_family",
                    ("studios", "edit") => "studio_edit",
                    ("performers", "metadata") => "performer_metadata",
                    ("studios", "videos") => "studio_videos",
                    ("tags", "videos") => "tag_videos",
                    ("studios", "metadata") => "studio_metadata",
                    ("performers", "career-counts") => "performer_career_counts",
                    ("performers", "similar") => "performer_similar",
                    ("performers", "suggested") => "performer_suggested",
                    ("studios", "suggested") => "studio_suggested",
                    ("studios", "career-counts") => "studio_career_counts",
                    ("performers", "image") => "performer_image",
                    ("studios", "image") => "studio_image",
                    _ => return None,
                };
                // FastAPI's `int` accepts more forms (signs, spaces, other digits); only plain integers are handled here, the rest goes to Python.
                let digits = id.strip_prefix('-').unwrap_or(id);
                if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let number = id.parse::<i64>().ok()?;
                // content_guard looks a channel up by the address's own text, so `-001001` is not channel -1001 there: leave odd spellings to Python.
                if matches!(name, "channel_videos" | "channel_edit") && number.to_string() != id {
                    return None;
                }
                (name, Some(number))
            }
        };
        self.enabled.get(name).map(|n| Match { name: n, id, pair: None, kind: None, needs_body: false, mutating: false, text: None })
    }

    /// `None` means "not for me, ask Python": the route is on, but this particular request is one the Rust version does not
    /// handle (a search, an unusual parameter, a case where Python writes to the database), so it is forwarded as if the route were off.
    pub async fn handle(&self, m: &Match, query: Option<&str>, headers: &HeaderMap, peer: SocketAddr, ctx: &Ctx<'_>) -> Option<Response<Body>> {
        let route = m.name;
        if route == "desktop_session" {
            // No session yet, and no guard cookie: the launch secret in the address is the check.
            return self.desktop_session(query, ctx.secret, ctx.tls).await;
        }
        if m.mutating && !crate::guard::allowed("POST", "/api/", headers.get(hyper::header::ORIGIN).and_then(|v| v.to_str().ok()), ctx.host) {
            return Some(json_error(StatusCode::FORBIDDEN, "Cross-origin mutation rejected"));
        }
        // Signing in and out needs no session.
        match route {
            "auth_login" => return self.login(ctx.body, headers, peer, ctx.tls).await,
            "auth_open" => return self.open_without_login(headers, peer, ctx.tls).await,
            "auth_logout" => return self.logout(headers, ctx.tls).await,
            _ => {}
        }
        let session = match self.auth.require(headers).await {
            Ok(s) => s,
            Err(resp) => return Some(resp),
        };
        match route {
            "photos_channels" => {
                self.keep_session_alive(headers, peer, &session.username);
                Some(self.photos_channels(headers).await)
            }
            "tag_taxonomy" => {
                let resp = self.tag_taxonomy(headers).await;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "studios_list" => {
                let resp = self.studios_list(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performers_list" => {
                let resp = self.performers_list(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "face_groups_fast" => {
                let resp = self.face_groups_fast(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_suggested" | "studio_suggested" => {
                let resp = self.suggested_videos(route == "studio_suggested", m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_similar" => {
                let resp = self.performer_similar(m.id?, query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "media_recommendations" => {
                let resp = self.media_recommendations(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "markers_list" => {
                let resp = self.markers_list(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "marker_create" => {
                let resp = self.marker_create(m.id?, ctx.body, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "marker_delete" => {
                let resp = self.marker_delete(m.pair?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "library_favorite_toggle" => {
                let resp = self.library_favorite_toggle(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "library_bulk_favorite" => {
                let resp = self.library_bulk_favorite(ctx.body, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "entity_favorite_toggle" => {
                let resp = self.entity_favorite_toggle(m.kind?, m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "entity_favorite_status" => {
                let resp = self.entity_favorite_status(m.kind?, m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "play_progress" => {
                let resp = self.play_progress(ctx.body, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "settings_experience_save" => {
                let resp = self.settings_experience_save(ctx.body, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "play_history" => {
                let resp = self.play_history(m.pair?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "metadata_provenance" => {
                let resp = self.metadata_provenance(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_career_counts" | "studio_career_counts" => {
                let resp = self.career_counts(route == "performer_career_counts", m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "studio_metadata" => {
                let resp = self.studio_metadata(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "photos_list" => {
                let resp = self.photos_list(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "ai_history" => {
                let resp = self.ai_history(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "ai_investigations" => {
                let resp = self.ai_investigations(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "video_lookup" => {
                let resp = self.video_lookup(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "mapping_locks" => {
                let resp = self.mapping_locks(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "auto_match_review" => {
                let resp = self.auto_match_review(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "scene_match_review" => {
                let resp = self.scene_match_review(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "channel_marks" => {
                let resp = self.channel_marks(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "channel_edit" => {
                let resp = self.channel_edit(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "operations_workflows" => {
                let resp = self.operations_workflows(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "media_suggestions" => {
                let resp = self.media_suggestions(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "automation_config" => {
                let resp = self.automation_config(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "caption_sync_state" => {
                let resp = self.caption_sync_state(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "local_folder_settings" => {
                let resp = self.local_folder_settings(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "snapshot_suggestions" => {
                let resp = self.snapshot_suggestions(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "screen_of_media" => {
                let resp = self.screen_of_media(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_image" | "studio_image" => {
                let resp = self.entity_image(route == "studio_image", m.id?, query).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "thumbnail_index_status" => {
                let resp = self.thumbnail_index_status(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "screen_review" => {
                let resp = self.screen_review(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "screen_calendar" => {
                let resp = self.screen_calendar(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "entity_lookup" => {
                let resp = self.entity_lookup(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_duplicate_audit" => {
                let resp = self.performer_duplicate_audit(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "duplicates_all" => {
                let resp = self.duplicates_all(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "library_summary" => {
                let resp = self.library_summary(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_gender_missing" => {
                let resp = self.performer_gender_missing(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "library_health" => {
                let resp = self.library_health(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "face_performer_search" => {
                let resp = self.face_performer_search(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "faces_of_photo" => {
                let resp = self.faces_of_photo(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "photo_scan_status" => {
                let resp = self.photo_scan_status(m.text.clone()?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "face_crop" => {
                let resp = self.face_crop(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "mapping_history" => {
                let resp = self.mapping_history(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "settings_scan_schedule" | "settings_metadata" | "settings_folder_preference" | "settings_weblogin" | "settings_experience" => {
                let page = crate::native_settings::Page::from_route(route)?;
                let resp = self.settings_page(page, query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "tags_list" => {
                let resp = self.tags_list(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "library_list" => {
                let resp = self.library_list(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "local_stream" | "cached_stream" => {
                let (channel, message) = m.pair?;
                let kind = if route == "local_stream" { crate::native_stream::FileKind::Local } else { crate::native_stream::FileKind::Cached };
                let method = if m.kind == Some("head") { Method::HEAD } else { Method::GET };
                let resp = self.stream_file(kind, channel, message, &method, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "photo_thumbnail" | "photo_preview" | "photo_image" => {
                let kind = crate::native_photos::PhotoFile::from_name(m.kind?)?;
                let (channel, message) = m.pair?;
                let resp = self.photo_file(kind, channel, message, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "search" => {
                let resp = self.global_search(query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "library_channels" => {
                let resp = self.library_channels(headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "source_channels" => {
                let resp = self.source_channels(headers).await;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "studio_family" => {
                let resp = self.studio_family(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_edit" | "studio_edit" => {
                let resp = self.entity_edit(route == "performer_edit", m.id?, headers).await;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_metadata" => {
                let resp = self.performer_metadata(m.id?, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "performer_videos" => {
                let resp = self.performer_videos(m.id?, query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            "channel_videos" | "studio_videos" | "tag_videos" => {
                let resp = self.video_list(route, m.id?, query, headers).await?;
                self.keep_session_alive(headers, peer, &session.username);
                Some(resp)
            }
            _ => Some(json_error(StatusCode::NOT_FOUND, "Not Found")),
        }
    }

    /// A session in use stays signed in: its expiry slides to 30 days from now. Python slides the sessions it sees; requests answered
    /// here do not reach it, so the front door writes the new expiry itself (at most once per `touch_interval` for each session).
    pub(crate) fn keep_session_alive(&self, headers: &HeaderMap, _peer: SocketAddr, _user: &str) {
        let cookie = headers.get_all(hyper::header::COOKIE).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join("; ");
        let Some(token) = cookie_value(&cookie, SESSION_COOKIE).map(str::to_string) else { return };
        {
            let mut seen = self.touched.lock().unwrap();
            let now = Instant::now();
            if seen.get(&token).is_some_and(|t| now.duration_since(*t) < self.touch_interval) {
                return;
            }
            if seen.len() > 2048 {
                seen.retain(|_, t| now.duration_since(*t) < self.touch_interval);
            }
            seen.insert(token.clone(), now);
        }
        let writer = self.writer.clone();
        let expires =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) + crate::native_desktop::SESSION_TTL_SECONDS as f64;
        tokio::spawn(async move {
            if let Err(e) = writer.slide_session(&token, expires).await {
                tracing::warn!("could not keep a session signed in: {e}");
            }
        });
    }

    /// GET /api/photos/channels: the channel cards of the Photos library (routes_library.photo_library_channels).
    async fn photos_channels(&self, request: &HeaderMap) -> Response<Body> {
        match self.db.read(photos_channels_rows).await {
            Ok(rows) => json_response(request, serde_json::to_vec(&rows).unwrap_or_default()),
            Err(e) => {
                tracing::error!("photos/channels: {e}");
                json_error(StatusCode::SERVICE_UNAVAILABLE, "The photo library could not be read")
            }
        }
    }
}

/// A SQLite value as the Python `sqlite3` module would hand it to `json.dumps`.
pub(crate) fn json_value(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(_) => Value::Null,
    }
}

fn rows_as_maps(conn: &Connection, sql: &str) -> ax_db::rusqlite::Result<Vec<Map<String, Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let rows = stmt.query_map([], |row| {
        let mut m = Map::new();
        for (i, name) in names.iter().enumerate() {
            m.insert(name.clone(), json_value(row.get_ref(i)?));
        }
        Ok(m)
    })?;
    rows.collect()
}

/// How many movies and how many series each person is in (`performer_catalogue.title_counts`): `pairs_sql` yields (eid, video_id) pairs and
/// videos of one title count once. An unreadable table gives no counts, as in Python.
fn title_counts(conn: &Connection, pairs_sql: &str) -> std::collections::HashMap<i64, (i64, i64)> {
    let sql = format!(
        "SELECT x.eid AS eid, t.kind AS kind, COUNT(DISTINCT t.id) AS n FROM ({pairs_sql}) x \
         JOIN media_screen s ON s.media_id=x.video_id AND s.state='MATCHED' JOIN screen_titles t ON t.id=s.title_id \
         WHERE x.video_id IN (SELECT id FROM archive_x_library_media) GROUP BY x.eid, t.kind"
    );
    let mut out = std::collections::HashMap::new();
    let Ok(rows) = rows_as_maps(conn, &sql) else { return out };
    for r in rows {
        let (Some(eid), Some(n)) = (r.get("eid").and_then(Value::as_i64), r.get("n").and_then(Value::as_i64)) else { continue };
        let entry: &mut (i64, i64) = out.entry(eid).or_insert((0, 0));
        if r.get("kind").and_then(Value::as_str) == Some("tv") {
            entry.1 = n;
        } else {
            entry.0 = n;
        }
    }
    out
}

/// The same two queries as the Python route, and the same rule for photos whose channel is not saved.
fn photos_channels_rows(conn: &Connection) -> ax_db::rusqlite::Result<Vec<Map<String, Value>>> {
    let mut out = rows_as_maps(
        conn,
        "SELECT c.telegram_id,c.title,c.username,c.image,c.updated_at,
                COUNT(p.id) AS photo_count,
                COALESCE(s.status,'NEVER') AS photo_scan_status,
                s.last_scan_at AS photo_last_scan_at,
                COALESCE(s.messages_scanned,0) AS photo_messages_scanned,
                COALESCE(s.photos_found,0) AS photo_photos_found,
                COALESCE(s.last_error,'') AS photo_scan_error
         FROM channels c
         LEFT JOIN photo_library_items p ON p.channel_id=c.telegram_id
         LEFT JOIN photo_library_scan_state s ON s.channel_id=c.telegram_id
         GROUP BY c.telegram_id,c.title,c.username,c.image,c.updated_at,s.status,s.last_scan_at,
                  s.messages_scanned,s.photos_found,s.last_error
         ORDER BY c.title COLLATE NOCASE",
    )?;
    let orphans = rows_as_maps(
        conn,
        "SELECT p.channel_id AS telegram_id,COUNT(*) AS photo_count
         FROM photo_library_items p
         WHERE NOT EXISTS(SELECT 1 FROM channels c WHERE c.telegram_id=p.channel_id)
         GROUP BY p.channel_id",
    )?;
    for mut item in orphans {
        let count = item.get("photo_count").cloned().unwrap_or(Value::from(0));
        for (k, v) in [
            ("title", Value::from("Unknown channel")),
            ("username", Value::from("")),
            ("image", Value::from("")),
            ("updated_at", Value::from("")),
            ("photo_scan_status", Value::from("UNKNOWN")),
            ("photo_last_scan_at", Value::Null),
            ("photo_messages_scanned", Value::from(0)),
            ("photo_photos_found", count),
            ("photo_scan_error", Value::from("")),
        ] {
            item.insert(k.to_string(), v);
        }
        out.push(item);
    }
    Ok(out)
}

/// The query string as Starlette's `query_params` sees it, or `None` when a name is repeated (the Rust side then declines the request).
pub(crate) fn query_params(query: Option<&str>) -> Option<HashMap<String, String>> {
    let mut out = HashMap::new();
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let dec = |s: &str| percent_encoding::percent_decode_str(&s.replace('+', " ")).decode_utf8().map(|c| c.into_owned()).ok();
        if out.insert(dec(k)?, dec(v)?).is_some() {
            return None;
        }
    }
    Some(out)
}

const PERFORMER_COLUMNS: &str = "SELECT p.*, COUNT(DISTINCT combined.video_id) video_count, \
    EXISTS(SELECT 1 FROM performer_image_cache pic WHERE pic.performer_id=p.id \
    AND pic.data IS NOT NULL AND length(pic.data)>0) AS has_cached_image FROM performers p \
    LEFT JOIN (SELECT performer_id, video_id FROM video_performers \
    WHERE video_id IN (SELECT id FROM archive_x_library_media) \
    UNION SELECT performer_id, video_id FROM local_video_performers \
    WHERE video_id IN (SELECT id FROM archive_x_library_media)) combined \
    ON combined.performer_id=p.id ";

impl Native {
    /// GET /api/performers (performer_catalogue.list_performers_sync): the catalogue, or the performers matching a search text (plain text
    /// only), with a limit that is a plain number. Anything else, an empty catalogue (Python then fills it in), or an empty answer without a
    /// search is left to Python.
    async fn performers_list(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        use crate::native_performer_audit::{canonical_key, norm_search, plain};
        let params = query_params(query)?;
        let q = ax_config::pyfmt::py_strip(params.get("q").map(String::as_str).unwrap_or("")).to_string();
        if !plain(&q) {
            return None; // `_norm_search` and `canonical_key` fold other text by Unicode tables this side does not share
        }
        let limit = match params.get("limit") {
            None => 5000,
            Some(l) if !l.is_empty() && l.len() <= 6 && l.bytes().all(|b| b.is_ascii_digit()) => l.parse::<i64>().ok()?.clamp(1, 5000),
            Some(l) if l.bytes().all(|b| b.is_ascii_alphabetic()) && !l.is_empty() => 5000, // Python: int() fails, so the default
            Some(_) => return None,                                                         // signs, spaces, underscores, other digits: let Python's int() decide
        };
        let brief = params.get("brief").map(|b| b == "1").unwrap_or(false);
        let rows = self
            .db
            .read(move |c| {
                use ax_db::rusqlite::params;
                let total: i64 = c.query_row("SELECT COUNT(*) FROM performers", [], |r| r.get(0))?;
                if total == 0 {
                    return Ok(None);
                }
                let counts = || title_counts(c, "SELECT performer_id AS eid, video_id FROM video_performers UNION SELECT performer_id, video_id FROM local_video_performers");
                if !q.is_empty() {
                    // the words as full-text prefixes first; no row (or a failing index) falls back to LIKE on the names, aliases and keys
                    let matcher = fts_prefix(&q);
                    let mut rows = Vec::new();
                    if !matcher.is_empty() && fts_ready(c)? {
                        let sql = format!(
                            "{PERFORMER_COLUMNS}WHERE p.id IN (SELECT rowid FROM performer_fts WHERE performer_fts MATCH ?) GROUP BY p.id HAVING video_count > 0 OR p.name='Unknown Performer' \
                             ORDER BY (p.name='Unknown Performer') DESC, (lower(p.name) LIKE lower(?)) DESC, video_count DESC, p.name LIMIT ?"
                        );
                        rows = rows_with(c, &sql, params![matcher, format!("{q}%"), limit]).unwrap_or_default();
                    }
                    if rows.is_empty() {
                        let like = format!("%{q}%");
                        let sql = format!(
                            "{PERFORMER_COLUMNS}WHERE p.name LIKE ? OR COALESCE(p.aliases,'') LIKE ? OR COALESCE(p.normalized_name,'') LIKE ? OR COALESCE(p.canonical_key,'') LIKE ? \
                             GROUP BY p.id HAVING video_count > 0 OR p.name='Unknown Performer' ORDER BY (p.name='Unknown Performer') DESC, (lower(p.name) LIKE lower(?)) DESC, video_count DESC, p.name LIMIT ?"
                        );
                        let normal = format!("%{}%", norm_search(&q));
                        let canon = format!("%{}%", canonical_key(&q));
                        rows = rows_with(c, &sql, params![like, like, normal, canon, format!("{q}%"), limit])?;
                    }
                    return Ok(Some((rows, counts()))); // with a search an empty answer is just that
                }
                let sql = format!("{PERFORMER_COLUMNS}GROUP BY p.id HAVING video_count > 0 OR p.name='Unknown Performer' ORDER BY (p.name='Unknown Performer') DESC, video_count DESC,p.name LIMIT {limit}");
                let rows = rows_as_maps(c, &sql)?;
                Ok(if rows.is_empty() { None } else { Some((rows, counts())) })
            })
            .await;
        let (rows, counts) = match rows {
            Ok(Some(found)) => found,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!("performers: {e}");
                return Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The performer catalogue could not be read"));
            }
        };
        let out: Vec<Map<String, Value>> = rows
            .into_iter()
            .map(|mut p| {
                let (movies, series) = p.get("id").and_then(Value::as_i64).and_then(|id| counts.get(&id).copied()).unwrap_or((0, 0));
                p.insert("movies".to_string(), Value::from(movies));
                p.insert("series".to_string(), Value::from(series));
                let gender = p.get("gender").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
                let normal = if gender.contains("trans") {
                    "trans".to_string()
                } else if gender == "male" || gender == "female" {
                    gender
                } else {
                    String::new()
                };
                p.insert("gender".to_string(), Value::String(normal));
                if brief {
                    let mut b = Map::new();
                    for key in ["id", "name", "video_count", "movies", "series", "image", "gender", "favorite", "has_cached_image"] {
                        b.insert(key.to_string(), p.get(key).cloned().unwrap_or(Value::Null));
                    }
                    b
                } else {
                    p
                }
            })
            .collect();
        Some(json_response(request, serde_json::to_vec(&out).unwrap_or_default()))
    }
}

const STUDIO_COLUMNS: &str = "SELECT s.*, COUNT(DISTINCT CASE WHEN vs.video_id IN (SELECT id FROM archive_x_library_media) THEN vs.video_id END) video_count, \
    (SELECT MAX(sic.updated_at) FROM studio_image_cache sic WHERE sic.studio_id=s.id) AS image_cache_updated_at, \
    EXISTS(SELECT 1 FROM studio_image_cache sic WHERE sic.studio_id=s.id AND sic.data IS NOT NULL AND length(sic.data)>0 \
    AND (COALESCE(s.image,'')='' OR COALESCE(sic.url,'')=COALESCE(s.image,''))) AS has_cached_image FROM studios s \
    LEFT JOIN video_studios vs ON vs.studio_id=s.id ";

/// `routes_entity_pages._backfill_studios_from_media` runs before every studio list and writes missing studio links. Its cheap probe is
/// run here (on the real tables, `main.`, not the mode's views); when it finds work the request goes to Python, which does the repair.
const STUDIO_LINKS_MISSING: &str = "SELECT 1 FROM main.media m WHERE ((m.site_name IS NOT NULL AND TRIM(m.site_name)<>'') \
    OR (m.provider_payload IS NOT NULL AND TRIM(m.provider_payload)<>'')) \
    AND NOT EXISTS (SELECT 1 FROM main.video_studios vs WHERE vs.video_id=m.id) LIMIT 1";

impl Native {
    /// GET /api/studios (routes_entity_pages.list_studios): the list, or the studios matching a search text (plain text only), with a plain
    /// limit and nothing for the backfill to repair. Anything else, or an empty answer without a search, is left to Python.
    async fn studios_list(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        let q = ax_config::pyfmt::py_strip(params.get("q").map(String::as_str).unwrap_or("")).to_string();
        if !crate::native_performer_audit::plain(&q) {
            return None; // `_norm_search` folds other text by Unicode tables this side does not share
        }
        let limit = match params.get("limit") {
            None => 5000,
            Some(l) if !l.is_empty() && l.len() <= 6 && l.bytes().all(|b| b.is_ascii_digit()) => l.parse::<i64>().ok()?.clamp(1, 5000),
            Some(l) if l.bytes().all(|b| b.is_ascii_alphabetic()) && !l.is_empty() => 5000,
            Some(_) => return None,
        };
        let brief = params.get("brief").map(|b| b == "1").unwrap_or(false);
        let read = self
            .db
            .read(move |c| {
                if c.query_row(STUDIO_LINKS_MISSING, [], |_| Ok(())).is_ok() {
                    return Ok(None);
                }
                let counts = || title_counts(c, "SELECT studio_id AS eid, video_id FROM video_studios");
                if !q.is_empty() {
                    let sql = format!(
                        "{STUDIO_COLUMNS}WHERE s.name LIKE ? OR COALESCE(s.normalized_name,'') LIKE ? \
                         GROUP BY s.id HAVING video_count > 0 OR s.name='Unknown Studio' ORDER BY (s.name='Unknown Studio') DESC, video_count DESC, s.name LIMIT ?"
                    );
                    let normal = format!("%{}%", crate::native_performer_audit::norm_search(&q));
                    let rows = rows_with(c, &sql, ax_db::rusqlite::params![format!("%{q}%"), normal, limit])?;
                    return Ok(Some((rows, counts()))); // with a search an empty answer is just that
                }
                let sql = format!("{STUDIO_COLUMNS}GROUP BY s.id HAVING video_count > 0 OR s.name='Unknown Studio' ORDER BY (s.name='Unknown Studio') DESC, video_count DESC, s.name LIMIT {limit}");
                let rows = rows_as_maps(c, &sql)?;
                Ok(if rows.is_empty() { None } else { Some((rows, counts())) })
            })
            .await;
        let (rows, counts) = match read {
            Ok(Some(found)) => found,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!("studios: {e}");
                return Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The studio catalogue could not be read"));
            }
        };
        let out: Vec<Map<String, Value>> = rows
            .into_iter()
            .map(|mut s| {
                let (movies, series) = s.get("id").and_then(Value::as_i64).and_then(|id| counts.get(&id).copied()).unwrap_or((0, 0));
                s.insert("movies".to_string(), Value::from(movies));
                s.insert("series".to_string(), Value::from(series));
                if brief {
                    let mut b = Map::new();
                    for key in ["id", "name", "video_count", "movies", "series", "image", "image_cache_updated_at", "has_cached_image"] {
                        b.insert(key.to_string(), s.get(key).cloned().unwrap_or(Value::Null));
                    }
                    b
                } else {
                    s
                }
            })
            .collect();
        Some(json_response(request, serde_json::to_vec(&out).unwrap_or_default()))
    }
}

/// `normalize_tag_key` of a tag's name, for finding names that differ only in case or punctuation.
fn tag_key(name: &str) -> String {
    ax_core::tag_taxonomy::normalize_tag_key(name)
}

impl Native {
    /// GET /api/tag-taxonomy (routes_entity_pages.tag_taxonomy): smart tag visibility, ranking and derived categories. Python keeps the
    /// answer for 30 seconds and shares it between SFW and NSFW; this answers from the current mode's data every time.
    async fn tag_taxonomy(&self, request: &HeaderMap) -> Response<Body> {
        use ax_core::sql_batches::{batches, marks};
        use ax_core::tag_taxonomy::{build_tag_taxonomy, TagRow};
        let read = self
            .db
            .read(|c| {
                let total: i64 = c.query_row("SELECT COUNT(DISTINCT id) AS n FROM archive_x_library_media", [], |r| r.get(0))?;
                let mut rows: Vec<(i64, TagRow)> = Vec::new(); // (tag id, row)
                let mut st = c.prepare(
                    "SELECT t.id AS tag_id, t.name AS name, COUNT(DISTINCT vt.video_id) AS video_count FROM tags t JOIN video_tags vt ON vt.tag_id=t.id \
                     JOIN archive_x_library_media m ON m.id=vt.video_id GROUP BY t.id, t.name ORDER BY t.name",
                )?;
                let mut it = st.query([])?;
                while let Some(r) = it.next()? {
                    let name: Option<String> = r.get(1)?;
                    rows.push((r.get(0)?, TagRow { name: name.unwrap_or_default(), video_id: None, video_count: r.get::<_, Option<i64>>(2)?.unwrap_or(0) }));
                }
                // names that share a key are counted by their videos, so a video with both spellings counts once
                let mut by_key: std::collections::HashMap<String, Vec<i64>> = std::collections::HashMap::new();
                for (id, row) in &rows {
                    by_key.entry(tag_key(&row.name)).or_default().push(*id);
                }
                let collisions: Vec<i64> = by_key.values().filter(|ids| ids.len() > 1).flatten().copied().collect();
                let mut all: Vec<TagRow> = rows.into_iter().map(|(_, r)| r).collect();
                for batch in batches(&collisions, 500) {
                    let sql = format!(
                        "SELECT t.name AS name, vt.video_id AS video_id FROM tags t JOIN video_tags vt ON vt.tag_id=t.id JOIN archive_x_library_media m ON m.id=vt.video_id \
                         WHERE t.id IN ({}) ORDER BY t.name, vt.video_id",
                        marks(batch.len())
                    );
                    let mut st = c.prepare(&sql)?;
                    let mut it = st.query(ax_db::rusqlite::params_from_iter(batch.iter()))?;
                    while let Some(r) = it.next()? {
                        let name: Option<String> = r.get(0)?;
                        all.push(TagRow { name: name.unwrap_or_default(), video_id: r.get(1)?, video_count: 0 });
                    }
                }
                Ok(build_tag_taxonomy(total, &all))
            })
            .await;
        match read {
            Ok(v) => json_response(request, serde_json::to_vec(&v).unwrap_or_default()),
            Err(e) => {
                tracing::error!("tag taxonomy: {e}");
                json_error(StatusCode::SERVICE_UNAVAILABLE, "The tag taxonomy could not be read")
            }
        }
    }
}

/// Would `resource_registry.ensure_unknown_performer_local_profile` change anything? It runs before every performer video list and rewrites
/// the "Unknown Performer" row to a local-only profile (no provider ids, no provider text, no provider picture). When that row is already in
/// that state it writes the same values again, so the list can be answered here; when it is not, the request goes to Python, which tidies
/// the row first. `main.` reads the real tables, not the mode's views.
fn unknown_performer_is_tidy(c: &Connection) -> ax_db::rusqlite::Result<bool> {
    use ax_db::rusqlite::params;
    let Some(row) = one_row(c, "SELECT * FROM main.performers WHERE lower(trim(name))='unknown performer' LIMIT 1", [])? else { return Ok(true) };
    let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let flag = |k: &str| row.get(k).and_then(Value::as_i64).unwrap_or(0) != 0;
    let image_locked = flag("image_locked");
    let image_source = text("image_source").to_lowercase();
    let current_image = text("image");
    let provider_ids_raw = text("provider_ids");
    let has_provider_ids = !matches!(provider_ids_raw.as_str(), "" | "{}" | "null" | "[]");
    let profile_locked = flag("profile_locked");
    let local_image_source = image_source == "manual" || image_source.starts_with("provider-selected:");
    let provider_image_source = matches!(image_source.as_str(), "provider" | "stashdb" | "stash_db" | "theporndb" | "tpdb") || image_source.starts_with("provider:");
    let remove_provider_image = !image_locked && !current_image.is_empty() && (provider_image_source || has_provider_ids);
    let preserve_image = image_locked || local_image_source || !remove_provider_image;
    // the values the UPDATE would write
    if row.get("provider_ids").and_then(Value::as_str) != Some("{}") {
        return Ok(false);
    }
    if row.contains_key("name_locked") && row.get("name_locked").and_then(Value::as_i64) != Some(1) {
        return Ok(false);
    }
    if row.contains_key("gender") && !row["gender"].is_null() {
        return Ok(false);
    }
    if !profile_locked && ["profile", "bio"].iter().any(|k| row.contains_key(*k) && !row[*k].is_null()) {
        return Ok(false);
    }
    if !preserve_image {
        return Ok(false);
    }
    let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
    for table in ["entity_metadata", "entity_refresh_state"] {
        let exists: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name=?)", params![table], |r| r.get(0))?;
        if exists {
            let has_row: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM main.{table} WHERE entity_type='performer' AND entity_id=?)"), params![id], |r| r.get(0))?;
            if has_row {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `routes_metadata_assets._provider_page_url`: the provider's page for a video, from its `provider_payload`.
fn provider_page_url(row: &Map<String, Value>) -> String {
    let raw = row.get("provider_url");
    if truthy(raw) {
        return py_str(raw).trim().to_string();
    }
    let Some(Value::String(payload)) = row.get("provider_payload").filter(|v| truthy(Some(v))) else { return String::new() };
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(payload) else { return String::new() };
    for key in ["url", "profile", "scene_url", "sceneUrl"] {
        if let Some(Value::String(v)) = data.get(key) {
            let v = v.trim();
            if v.starts_with("https://") || v.starts_with("http://") {
                return v.to_string();
            }
        }
    }
    String::new()
}

impl Native {
    /// GET /api/performers/{id}/videos (routes_entity_pages.performer_videos): the performer's page. Left to Python: a `studio_id` that is not a
    /// plain number, and the moments when the Unknown Performer row still has to be tidied.
    async fn performer_videos(&self, id: i64, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        let studio_id = match params.get("studio_id") {
            None => 0,
            Some(v) if !v.is_empty() && v.len() <= 18 && v.bytes().all(|b| b.is_ascii_digit()) => v.parse::<i64>().ok()?,
            Some(_) => return None,
        };
        let read = self
            .db
            .read(move |c| {
                use ax_db::rusqlite::params;
                if !unknown_performer_is_tidy(c)? {
                    return Ok(None);
                }
                let Some(mut performer) = one_row(c, "SELECT * FROM performers WHERE id=?", params![id])? else { return Ok(Some(Err(()))) };
                let favorite: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM entity_favorites WHERE entity_type='performer' AND entity_id=?)", params![id], |r| r.get(0))?;
                performer.insert("favorite".into(), Value::Bool(favorite));
                let sql = format!(
                    "WITH me AS (SELECT lower(trim(name)) n, COALESCE(normalized_name,'') nn FROM performers WHERE id=?), \
                     same AS (SELECT id FROM performers WHERE id=? OR lower(trim(name))=(SELECT n FROM me) \
                     OR (COALESCE(normalized_name,'')<>'' AND normalized_name=(SELECT nn FROM me))) \
                     SELECT m.*, c.title channel_title, {} FROM archive_x_library_media m \
                     LEFT JOIN channels c ON c.telegram_id=m.source_channel \
                     WHERE (EXISTS (SELECT 1 FROM video_performers vp WHERE vp.video_id=m.id AND vp.performer_id IN (SELECT id FROM same)) \
                        OR EXISTS (SELECT 1 FROM local_video_performers lvp WHERE lvp.video_id=m.id AND lvp.performer_id IN (SELECT id FROM same))) \
                     {}{ENTITY_GLOB}GROUP BY m.id ORDER BY m.upload_date DESC",
                    name_lists("performers", "studios", "tags"),
                    if studio_id != 0 { "AND EXISTS (SELECT 1 FROM video_studios rvs WHERE rvs.video_id=m.id AND rvs.studio_id=?) " } else { "" },
                );
                let rows = if studio_id != 0 { rows_with(c, &sql, params![id, id, studio_id])? } else { rows_with(c, &sql, params![id, id])? };
                let videos: Vec<Value> = rows
                    .into_iter()
                    .map(|mut d| {
                        if !truthy(d.get("provider_url")) {
                            let url = provider_page_url(&d);
                            d.insert("provider_url".into(), Value::String(url));
                        }
                        let performers = merged_performers(&d);
                        d.insert("performers".into(), strings(performers));
                        let local = csv_list(d.get("local_performers"));
                        d.insert("local_performers".into(), strings(local));
                        let studios = csv_list(d.get("studios"));
                        d.insert("studios".into(), strings(studios.clone()));
                        d.insert("studio".into(), Value::String(studios.first().cloned().unwrap_or_default()));
                        let tags = csv_list(d.get("tags"));
                        d.insert("tags".into(), strings(tags));
                        let row_id = d.get("id").cloned().unwrap_or(Value::Null);
                        d.insert("media_id".into(), row_id);
                        let sc = d.get("source_channel").cloned().unwrap_or(Value::Null);
                        d.insert("_cid".into(), sc);
                        let sm = d.get("source_message_id").cloned().unwrap_or(Value::Null);
                        d.insert("id".into(), sm);
                        display_name_and_thumbnail_by(&mut d, false);
                        Value::Object(d)
                    })
                    .collect();
                let mut out = Map::new();
                out.insert("performer".into(), Value::Object(performer));
                out.insert("videos".into(), Value::Array(videos));
                Ok(Some(Ok(Value::Object(out))))
            })
            .await;
        match read {
            Ok(None) => None, // the Unknown Performer row needs tidying: Python does that, then answers
            Ok(Some(Err(()))) => Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Ok(Some(Ok(payload))) => Some(json_response(request, serde_json::to_vec(&payload).unwrap_or_default())),
            Err(e) => {
                tracing::error!("performer videos: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The video list could not be read"))
            }
        }
    }
}

/// `core/content_guard.hidden` for a performer or studio: the row exists in the real table but not in the current mode's view. The guard
/// answers that with "Not found" before the route can say "Performer not found" or "Studio not found".
pub(crate) fn entity_hidden(c: &Connection, table: &str, id: i64) -> bool {
    let sql = match table {
        "performers" => "SELECT 1 FROM main.performers WHERE id=? LIMIT 1",
        _ => "SELECT 1 FROM main.studios WHERE id=? LIMIT 1",
    };
    c.query_row(sql, ax_db::rusqlite::params![id], |_| Ok(())).is_ok()
}

impl Native {
    /// GET /api/performers/{id}/edit and /api/studios/{id}/edit (routes_entities): the fields of the edit form.
    async fn entity_edit(&self, performer: bool, id: i64, request: &HeaderMap) -> Response<Body> {
        let read = self
            .db
            .read(move |c| {
                let (sql, table) = if performer {
                    (
                        "SELECT id,name,image,profile,bio,gender,provider_ids,image_source,image_locked,name_locked,profile_locked FROM performers WHERE id=?",
                        "performers",
                    )
                } else {
                    ("SELECT id,name,image,provider_ids,image_source,image_locked,name_locked FROM studios WHERE id=?", "studios")
                };
                let row = one_row(c, sql, ax_db::rusqlite::params![id])?;
                let hidden = row.is_none() && entity_hidden(c, table, id);
                Ok((row, hidden))
            })
            .await;
        match read {
            Ok((Some(row), _)) => json_response(request, serde_json::to_vec(&row).unwrap_or_default()),
            Ok((None, true)) => json_error(StatusCode::NOT_FOUND, "Not found"),
            Ok((None, false)) => json_error(StatusCode::NOT_FOUND, if performer { "Performer not found" } else { "Studio/site not found" }),
            Err(e) => {
                tracing::error!("entity edit: {e}");
                json_error(StatusCode::SERVICE_UNAVAILABLE, "The profile could not be read")
            }
        }
    }

    /// GET /api/performers/{id}/metadata (routes_entity_pages.performer_metadata): the performer row and what each provider told us. Python
    /// first tidies the Unknown Performer row; when that would change anything the request goes to Python.
    async fn performer_metadata(&self, id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(move |c| {
                use ax_db::rusqlite::params;
                if !unknown_performer_is_tidy(c)? {
                    return Ok(None);
                }
                let Some(entity) = one_row(c, "SELECT * FROM performers WHERE id=?", params![id])? else {
                    return Ok(Some(Err(entity_hidden(c, "performers", id))));
                };
                let is_unknown = entity.get("name").and_then(Value::as_str).unwrap_or("").trim().to_lowercase() == "unknown performer";
                let providers = if is_unknown {
                    Vec::new()
                } else {
                    rows_with(
                        c,
                        "SELECT provider,provider_id,normalized,fetched_at,updated_at FROM entity_metadata WHERE entity_type='performer' AND entity_id=? ORDER BY provider",
                        params![id],
                    )?
                };
                Ok(Some(Ok(serde_json::json!({ "entity": entity, "providers": providers }))))
            })
            .await;
        match read {
            Ok(None) => None,
            Ok(Some(Ok(v))) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Ok(Some(Err(true))) => Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Ok(Some(Err(false))) => Some(json_error(StatusCode::NOT_FOUND, "Performer not found")),
            Err(e) => {
                tracing::error!("performer metadata: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The performer could not be read"))
            }
        }
    }
}

/// `str(value)` for a JSON scalar, as Python prints it. `None` for what is not worth reproducing here (lists, objects, fractions): the
/// caller then leaves the request to Python.
fn py_scalar_str(v: &Value) -> Option<String> {
    match v {
        Value::Null => Some("None".to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "True" } else { "False" }.to_string()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    }
}

/// `str(a or b or "").strip()` over JSON values: the first truthy one, else the empty string. `None` when that value is not a scalar.
fn first_text(values: &[Option<&Value>]) -> Option<String> {
    for v in values {
        if truthy(*v) {
            return Some(py_scalar_str(v.expect("truthy implies present"))?.trim().to_string());
        }
    }
    Some(String::new())
}

impl Native {
    /// GET /api/source-channels (routes_telegram.source_channels): the saved Telegram channels for the management screens. These see every
    /// channel (`main.`), except that in SFW every channel marked NSFW is left out (in the library or not), because a name says what a channel holds.
    async fn source_channels(&self, request: &HeaderMap) -> Response<Body> {
        let read = self
            .db
            .read(|c| {
                let sfw = !ax_db::content_guard::nsfw(c)?;
                rows_with(c, "SELECT * FROM main.channels WHERE NOT (?1 AND COALESCE(content_rating,'nsfw')='nsfw') ORDER BY title", ax_db::rusqlite::params![sfw])
            })
            .await;
        match read {
            Ok(rows) => json_response(request, serde_json::to_vec(&rows).unwrap_or_default()),
            Err(e) => {
                tracing::error!("source channels: {e}");
                json_error(StatusCode::SERVICE_UNAVAILABLE, "The channels could not be read")
            }
        }
    }

    /// GET /api/studios/{id}/family (routes_entity_pages.studio_family): parent, child and sister labels from what the providers told us.
    async fn studio_family(&self, id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        use ax_core::text::casefold;
        struct Record {
            local_id: i64,
            name: String,
            provider: String,
            root_id: String,
            parent_id: String,
            parent_name: String,
        }
        let read = self
            .db
            .read(move |c| {
                use ax_db::rusqlite::params;
                if one_row(c, "SELECT id,name,aliases,provider_ids FROM studios WHERE id=?", params![id])?.is_none() {
                    return Ok(Err(entity_hidden(c, "studios", id)));
                }
                let cached = rows_with(
                    c,
                    "SELECT s.id AS local_id,s.name AS local_name,em.provider,em.provider_id,em.normalized FROM entity_metadata em JOIN studios s ON s.id=em.entity_id \
                     WHERE em.entity_type='studio' ORDER BY s.name,em.provider",
                    [],
                )?;
                Ok(Ok(cached))
            })
            .await;
        let cached = match read {
            Ok(Ok(rows)) => rows,
            Ok(Err(true)) => return Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Ok(Err(false)) => return Some(json_error(StatusCode::NOT_FOUND, "Studio not found")),
            Err(e) => {
                tracing::error!("studio family: {e}");
                return Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The studio could not be read"));
            }
        };
        let mut records: Vec<Record> = Vec::new();
        for item in &cached {
            let normalized: Map<String, Value> = match item.get("normalized").filter(|v| truthy(Some(v))).and_then(Value::as_str).map(serde_json::from_str::<Value>) {
                Some(Ok(Value::Object(m))) => m,
                None => Map::new(),
                _ => Map::new(), // not JSON, or not an object
            };
            let details = normalized.get("details").and_then(Value::as_object);
            // details.get("parent", normalized.get("parent")): a "parent" key in details wins even when it is null
            let parent_value = match details {
                Some(d) if d.contains_key("parent") => d.get("parent"),
                _ => normalized.get("parent"),
            };
            let parent: Map<String, Value> = match parent_value {
                Some(Value::String(s)) => {
                    let mut m = Map::new();
                    m.insert("name".into(), Value::String(s.clone()));
                    m
                }
                Some(Value::Object(m)) => m.clone(),
                _ => Map::new(),
            };
            let provider = match item.get("provider") {
                Some(v) if truthy(Some(v)) => py_scalar_str(v)?.trim().to_lowercase(),
                _ => String::new(),
            };
            let root_id = first_text(&[normalized.get("id"), item.get("provider_id")])?;
            let parent_id = first_text(&[parent.get("id"), parent.get("provider_id")])?;
            let parent_name = first_text(&[parent.get("name")])?;
            records.push(Record {
                local_id: item.get("local_id").and_then(Value::as_i64)?,
                name: match item.get("local_name") {
                    Some(v) if truthy(Some(v)) => py_scalar_str(v)?,
                    _ => String::new(),
                },
                provider,
                root_id,
                parent_id,
                parent_name,
            });
        }
        let empty = |related: Vec<Value>| {
            let mut out = Map::new();
            out.insert("studio_id".into(), Value::from(id));
            out.insert("related".into(), Value::Array(related));
            json_response(request, serde_json::to_vec(&Value::Object(out)).unwrap_or_default())
        };
        let current: Vec<&Record> = records.iter().filter(|r| r.local_id == id).collect();
        if current.is_empty() {
            return Some(empty(Vec::new()));
        }
        let mut current_ids: std::collections::HashMap<&str, std::collections::HashSet<&str>> = std::collections::HashMap::new();
        let mut parent_refs: std::collections::HashMap<&str, (&str, String)> = std::collections::HashMap::new();
        for r in &current {
            if !r.root_id.is_empty() {
                current_ids.entry(&r.provider).or_default().insert(&r.root_id);
            }
            if !r.parent_id.is_empty() || !r.parent_name.is_empty() {
                parent_refs.insert(&r.provider, (&r.parent_id, casefold(&r.parent_name)));
            }
        }
        let rank = |relation: &str| match relation {
            "Parent company" => 0,
            "Child label" => 1,
            _ => 2,
        };
        // local id -> (relation, name, provider), in the order first matched (Python's dict order)
        let mut matched: Vec<(i64, &'static str, &str, &str)> = Vec::new();
        for cand in &records {
            if cand.local_id == id {
                continue;
            }
            let mut relation = "";
            if !cand.root_id.is_empty() && current_ids.get(cand.provider.as_str()).is_some_and(|ids| ids.contains(cand.root_id.as_str())) {
                relation = "Child label";
            } else if let Some((parent_id, parent_name)) = parent_refs.get(cand.provider.as_str()) {
                if !cand.parent_id.is_empty() && !parent_id.is_empty() {
                    if cand.parent_id == *parent_id {
                        relation = "Sister label";
                    }
                } else if !cand.parent_name.is_empty() && !parent_name.is_empty() && casefold(&cand.parent_name) == *parent_name {
                    relation = "Sister label";
                }
            }
            if relation.is_empty() && !cand.root_id.is_empty() && current.iter().any(|r| r.provider == cand.provider && !r.parent_id.is_empty() && r.parent_id == cand.root_id) {
                relation = "Parent company";
            }
            if relation.is_empty() {
                continue;
            }
            let relation: &'static str = match relation {
                "Parent company" => "Parent company",
                "Child label" => "Child label",
                _ => "Sister label",
            };
            match matched.iter_mut().find(|m| m.0 == cand.local_id) {
                Some(existing) => {
                    if rank(relation) < rank(existing.1) {
                        *existing = (cand.local_id, relation, &cand.name, &cand.provider);
                    }
                }
                None => matched.push((cand.local_id, relation, &cand.name, &cand.provider)),
            }
        }
        matched.sort_by(|a, b| rank(a.1).cmp(&rank(b.1)).then_with(|| casefold(a.2).cmp(&casefold(b.2))));
        let related: Vec<Value> = matched
            .into_iter()
            .take(40)
            .map(|(lid, relation, name, provider)| serde_json::json!({ "id": lid, "name": name, "relation": relation, "provider": provider }))
            .collect();
        Some(empty(related))
    }
}

/// `os.path.basename(path.rstrip("/\\"))` as the platform's `os.path` does it.
fn folder_name(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let name = if cfg!(windows) { trimmed.rsplit(['/', '\\']).next().unwrap_or("") } else { trimmed.rsplit('/').next().unwrap_or("") };
    // ntpath keeps "D:" as a drive, not a name
    let name = if cfg!(windows) && name.len() == 2 && name.ends_with(':') { "" } else { name };
    if name.is_empty() {
        "Local folder".to_string()
    } else {
        name.to_string()
    }
}

impl Native {
    /// GET /api/channels (routes_telegram.channels): the channels that have videos ready for Library cards, with the registry's counts. Anything
    /// the database does not answer as expected (a missing table, a value that is not plain text or a number) is left to Python.
    async fn library_channels(&self, request: &HeaderMap) -> Option<Response<Body>> {
        const LOCAL_BASE: i64 = -9_000_000_000_000;
        let read = self
            .db
            .read(|c| {
                let nsfw = ax_db::content_guard::nsfw(c)?;
                let known: std::collections::HashSet<String> = rows_with(c, "SELECT telegram_id FROM main.channels", [])?.into_iter().map(|r| py_str_or_empty(r.get("telegram_id"))).collect();
                let folders: std::collections::HashMap<i64, String> =
                    rows_with(c, "SELECT id,path FROM main.local_sources", [])?.into_iter().filter_map(|r| Some((r.get("id")?.as_i64()?, py_str_or_empty(r.get("path"))))).collect();
                let rows = rows_with(
                    c,
                    "SELECT c.*, COUNT(DISTINCT cm.id) video_count FROM channels c JOIN archive_x_library_media cm ON cm.source_channel=c.telegram_id GROUP BY c.id ORDER BY c.title",
                    [],
                )?;
                let orphan = rows_with(
                    c,
                    "SELECT cm.source_channel telegram_id, COUNT(*) video_count FROM archive_x_library_media cm WHERE NOT EXISTS (SELECT 1 FROM channels c WHERE c.telegram_id=cm.source_channel) \
                     AND cm.source_channel GLOB '-[0-9]*' GROUP BY cm.source_channel",
                    [],
                )?;
                let registry = rows_with(
                    c,
                    "SELECT l.channel_id, SUM(CASE WHEN l.location_state='PRESENT' THEN 1 ELSE 0 END) known_count, \
                     SUM(CASE WHEN l.location_state='PRESENT' AND r.prepared_state='PREPARED' THEN 1 ELSE 0 END) prepared_count, \
                     SUM(CASE WHEN l.location_state='PRESENT' AND r.prepared_state<>'PREPARED' THEN 1 ELSE 0 END) pending_count, \
                     SUM(CASE WHEN l.location_state<>'PRESENT' THEN 1 ELSE 0 END) removed_count, s.last_scan_at,s.last_scan_status,s.high_water_mark \
                     FROM telegram_document_locations l JOIN telegram_document_registry r ON r.registry_key=l.registry_key \
                     LEFT JOIN telegram_channel_registry_state s ON s.channel_id=l.channel_id GROUP BY l.channel_id",
                    [],
                )?;
                Ok((nsfw, known, folders, rows, orphan, registry))
            })
            .await;
        let (nsfw, known, folders, rows, orphan, registry) = match read {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("library channels: {e}"); // Python answers (and reports what is wrong)
                return None;
            }
        };
        // a channel with videos but no row of its own
        let orphan_entry = |source: &str, count: i64| -> Option<Map<String, Value>> {
            if known.contains(source) {
                return None;
            }
            let mut m = Map::new();
            m.insert("id".into(), Value::Null);
            m.insert("telegram_id".into(), Value::String(source.to_string()));
            if source.parse::<i64>().map(|n| n < LOCAL_BASE).unwrap_or(false) {
                let path = folders.get(&(LOCAL_BASE - source.parse::<i64>().ok()?)).filter(|p| !p.is_empty())?;
                m.insert("title".into(), Value::String(folder_name(path)));
                m.insert("username".into(), Value::Null);
                m.insert("video_count".into(), Value::from(count));
                m.insert("source_only".into(), Value::Bool(true));
                return Some(m);
            }
            if !nsfw {
                return None;
            }
            m.insert("title".into(), Value::String("Unknown channel".into()));
            m.insert("username".into(), Value::Null);
            m.insert("video_count".into(), Value::from(count));
            m.insert("source_only".into(), Value::Bool(true));
            m.insert("unnamed".into(), Value::Bool(true));
            Some(m)
        };
        let mut out: Vec<Map<String, Value>> = rows;
        for r in &orphan {
            if let Some(entry) = orphan_entry(&py_str_or_empty(r.get("telegram_id")), r.get("video_count").and_then(Value::as_i64).unwrap_or(0)) {
                out.push(entry);
            }
        }
        let mut by_id: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (i, ch) in out.iter().enumerate() {
            by_id.insert(py_str_or_empty(ch.get("telegram_id")), i);
        }
        const STAT_KEYS: [&str; 7] = ["known_count", "prepared_count", "pending_count", "removed_count", "last_scan_at", "last_scan_status", "high_water_mark"];
        for row in &registry {
            let source = py_str_or_empty(row.get("channel_id"));
            let digits = source.trim_start_matches('-');
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                continue; // local staging is not a channel
            }
            let known_count = row.get("known_count").and_then(Value::as_i64).unwrap_or(0);
            let index = match by_id.get(&source) {
                Some(i) => *i,
                None => {
                    if known_count <= 0 {
                        continue; // history of a moved channel, not a selectable one
                    }
                    let Some(entry) = orphan_entry(&source, 0) else { continue };
                    out.push(entry);
                    by_id.insert(source.clone(), out.len() - 1);
                    out.len() - 1
                }
            };
            for key in STAT_KEYS {
                out[index].insert(key.to_string(), row.get(key).cloned().unwrap_or(Value::Null));
            }
        }
        for ch in out.iter_mut() {
            let count = ch.get("video_count").filter(|v| truthy(Some(v))).and_then(Value::as_i64).unwrap_or(0);
            for (key, value) in [
                ("known_count", Value::from(count)),
                ("prepared_count", Value::from(count)),
                ("pending_count", Value::from(0)),
                ("removed_count", Value::from(0)),
                ("last_scan_at", Value::Null),
            ] {
                ch.entry(key.to_string()).or_insert(value);
            }
            ch.entry("last_scan_status".to_string()).or_insert(Value::String("NEVER".into()));
        }
        let mut keyed: Vec<(String, Map<String, Value>)> = Vec::with_capacity(out.len());
        for ch in out {
            let title = match ch.get("title") {
                Some(v) if truthy(Some(v)) => py_scalar_str(v)?,
                _ => String::new(),
            };
            keyed.push((ax_core::text::casefold(&title), ch));
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        let out: Vec<Map<String, Value>> = keyed.into_iter().map(|(_, ch)| ch).collect();
        Some(json_response(request, serde_json::to_vec(&out).unwrap_or_default()))
    }
}

/// `str(value or "")` for a database value.
fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(v) if truthy(Some(v)) => py_scalar_str(v).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Python's `db.fts_available`: the four full-text tables were made.
pub(crate) fn fts_ready(c: &Connection) -> ax_db::rusqlite::Result<bool> {
    let n: i64 = c.query_row("SELECT COUNT(*) FROM main.sqlite_master WHERE name IN ('media_fts','performer_fts','tag_fts','studio_fts')", [], |r| r.get(0))?;
    Ok(n == 4)
}

/// Text whose words Python's `\w` (Unicode 15.1 here) and `is_word_char` (a newer table) split alike: the scripts below U+0800, kana, the
/// common CJK ideographs and Hangul syllables, none of which later Unicode versions changed. Other text is left to Python.
pub(crate) fn settled_words(text: &str) -> bool {
    text.chars().all(|c| (c as u32) < 0x800 || matches!(c, '\u{3040}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}' | '\u{ac00}'..='\u{d7a3}'))
}

/// `fts_prefix_query`: each of the first eight words as a quoted prefix ("" when there is no word, which means LIKE instead).
pub(crate) fn fts_prefix(text: &str) -> String {
    ax_core::text::word_tokens(text, 8).iter().map(|t| format!("\"{t}\"*")).collect::<Vec<_>>().join(" ")
}

impl Native {
    /// GET /api/search (routes_media.global_search): videos, performers, tags and studios matching a text. Words are matched as prefixes in the
    /// full-text index when the database has one, and as plain `LIKE` text otherwise or when the index finds no video. A `limit` that Python's
    /// `int()` would read differently, and any failure of the studio search, go to Python.
    async fn global_search(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        let q = params.get("q").map(|q| q.trim().to_string()).unwrap_or_default();
        let limit = match params.get("limit") {
            None => 48,
            Some(l) if !l.is_empty() && l.len() <= 6 && l.bytes().all(|b| b.is_ascii_digit()) => l.parse::<i64>().ok()?.clamp(10, 100),
            Some(l) if !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphabetic()) => 48, // int() fails: the default
            Some(_) => return None,
        };
        if q.is_empty() {
            let empty = serde_json::json!({ "videos": [], "performers": [], "tags": [], "studios": [] });
            return Some(json_response(request, serde_json::to_vec(&empty).unwrap_or_default()));
        }
        let matcher = fts_prefix(&q);
        let like = format!("%{q}%");
        let read = self
            .db
            .read(move |c| {
                use ax_db::rusqlite::params;
                let has_fts = !matcher.is_empty() && fts_ready(c)?;
                let performers = rows_with(
                    c,
                    "SELECT p.*, COUNT(DISTINCT combined.video_id) video_count FROM performers p LEFT JOIN (SELECT performer_id, video_id FROM video_performers WHERE video_id IN (SELECT id FROM archive_x_library_media) UNION SELECT performer_id, video_id FROM local_video_performers WHERE video_id IN (SELECT id FROM archive_x_library_media)) combined \
                     ON combined.performer_id=p.id WHERE p.name LIKE ? OR COALESCE(p.aliases,'') LIKE ? GROUP BY p.id HAVING video_count > 0 ORDER BY (lower(p.name)=lower(?)) DESC, video_count DESC, p.name LIMIT ?",
                    params![like, like, q, limit],
                )?;
                let tags = rows_with(
                    c,
                    "SELECT t.*, COUNT(DISTINCT vt.video_id) video_count FROM tags t LEFT JOIN video_tags vt ON vt.tag_id=t.id AND vt.video_id IN (SELECT id FROM archive_x_library_media) WHERE t.name LIKE ? \
                     GROUP BY t.id HAVING video_count > 0 ORDER BY (lower(t.name)=lower(?)) DESC, video_count DESC, t.name LIMIT ?",
                    params![like, q, limit],
                )?;
                let studios = if has_fts {
                    rows_with(
                        c,
                        "SELECT s.*, COUNT(DISTINCT CASE WHEN vs.video_id IN (SELECT id FROM archive_x_library_media) THEN vs.video_id END) video_count FROM studios s \
                         LEFT JOIN video_studios vs ON vs.studio_id=s.id AND vs.video_id IN (SELECT id FROM archive_x_library_media) WHERE s.id IN (SELECT rowid FROM studio_fts WHERE studio_fts MATCH ?) \
                         GROUP BY s.id HAVING video_count > 0 ORDER BY (lower(s.name)=lower(?)) DESC, video_count DESC, s.name LIMIT ?",
                        params![matcher, q, limit],
                    )?
                } else {
                    rows_with(
                        c,
                        "SELECT s.*, COUNT(DISTINCT CASE WHEN vs.video_id IN (SELECT id FROM archive_x_library_media) THEN vs.video_id END) video_count FROM studios s \
                         LEFT JOIN video_studios vs ON vs.studio_id=s.id AND vs.video_id IN (SELECT id FROM archive_x_library_media) WHERE s.name LIKE ? \
                         GROUP BY s.id HAVING video_count > 0 ORDER BY (lower(s.name)=lower(?)) DESC, video_count DESC, s.name LIMIT ?",
                        params![like, q, limit],
                    )?
                };
                let mut media_ids: Vec<i64> = Vec::new();
                if has_fts {
                    // a failing full-text query is not an error here: the plain search below answers (as in Python)
                    let fts: ax_db::rusqlite::Result<Vec<i64>> = (|| {
                        let mut st = c.prepare(
                            "SELECT m.id FROM archive_x_library_media m WHERE m.id IN (SELECT rowid FROM media_fts WHERE media_fts MATCH ?1) \
                             OR m.id IN (SELECT vp.video_id FROM video_performers vp WHERE vp.performer_id IN (SELECT rowid FROM performer_fts WHERE performer_fts MATCH ?1)) \
                             OR m.id IN (SELECT lvp.video_id FROM local_video_performers lvp WHERE lvp.performer_id IN (SELECT rowid FROM performer_fts WHERE performer_fts MATCH ?1)) \
                             OR m.id IN (SELECT vs.video_id FROM video_studios vs WHERE vs.studio_id IN (SELECT rowid FROM studio_fts WHERE studio_fts MATCH ?1)) \
                             OR m.id IN (SELECT vt.video_id FROM video_tags vt WHERE vt.tag_id IN (SELECT rowid FROM tag_fts WHERE tag_fts MATCH ?1)) ORDER BY m.upload_date DESC LIMIT ?2",
                        )?;
                        let rows = st.query_map(params![matcher, limit], |r| r.get::<_, i64>(0))?;
                        rows.collect()
                    })();
                    media_ids = fts.unwrap_or_default();
                }
                if media_ids.is_empty() {
                    let mut st = c.prepare(
                        "SELECT m.id FROM archive_x_library_media m WHERE m.title LIKE ?1 OR m.filename LIKE ?1 OR m.caption LIKE ?1 \
                         OR EXISTS (SELECT 1 FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE vp.video_id=m.id AND p.name LIKE ?1) \
                         OR EXISTS (SELECT 1 FROM local_video_performers lvp JOIN performers p ON p.id=lvp.performer_id WHERE lvp.video_id=m.id AND p.name LIKE ?1) \
                         OR EXISTS (SELECT 1 FROM video_studios vs JOIN studios s ON s.id=vs.studio_id WHERE vs.video_id=m.id AND s.name LIKE ?1) \
                         OR EXISTS (SELECT 1 FROM video_tags vt JOIN tags t ON t.id=vt.tag_id WHERE vt.video_id=m.id AND t.name LIKE ?1) ORDER BY m.upload_date DESC LIMIT ?2",
                    )?;
                    let rows = st.query_map(params![like, limit], |r| r.get::<_, i64>(0))?;
                    media_ids = rows.collect::<ax_db::rusqlite::Result<Vec<i64>>>()?;
                }
                let mut videos: Vec<Map<String, Value>> = Vec::new();
                if !media_ids.is_empty() {
                    let sql = format!(
                        "SELECT m.*, GROUP_CONCAT(DISTINCT p.name) performers, GROUP_CONCAT(DISTINCT lp.name) local_performers, GROUP_CONCAT(DISTINCT s.name) studios, GROUP_CONCAT(DISTINCT t.name) tags \
                         FROM archive_x_library_media m LEFT JOIN video_performers vp ON vp.video_id=m.id LEFT JOIN performers p ON p.id=vp.performer_id LEFT JOIN local_video_performers lvp ON lvp.video_id=m.id \
                         LEFT JOIN performers lp ON lp.id=lvp.performer_id LEFT JOIN video_studios vs ON vs.video_id=m.id LEFT JOIN studios s ON s.id=vs.studio_id LEFT JOIN video_tags vt ON vt.video_id=m.id \
                         LEFT JOIN tags t ON t.id=vt.tag_id WHERE m.id IN ({}) GROUP BY m.id ORDER BY m.upload_date DESC",
                        ax_core::sql_batches::marks(media_ids.len())
                    );
                    videos = rows_with(c, &sql, ax_db::rusqlite::params_from_iter(media_ids.iter()))?;
                }
                Ok((videos, performers, tags, studios))
            })
            .await;
        let (videos, performers, tags, studios) = match read {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("search: {e}"); // Python answers (and reports what is wrong)
                return None;
            }
        };
        let videos: Vec<Value> = videos
            .into_iter()
            .map(|mut d| {
                let performers = merged_performers(&d);
                d.insert("performers".into(), strings(performers));
                let local = csv_list(d.get("local_performers"));
                d.insert("local_performers".into(), strings(local));
                let studios = csv_list(d.get("studios"));
                d.insert("studios".into(), strings(studios.clone()));
                d.insert("studio".into(), Value::String(studios.first().cloned().unwrap_or_default()));
                let tags = csv_list(d.get("tags"));
                d.insert("tags".into(), strings(tags));
                // the media row's own id is overwritten by the message id, as in Python
                let sm = d.get("source_message_id").cloned().unwrap_or(Value::Null);
                d.insert("id".into(), sm);
                let sc = d.get("source_channel").cloned().unwrap_or(Value::Null);
                d.insert("_cid".into(), sc);
                display_name_and_thumbnail(&mut d);
                let filename = if truthy(d.get("filename")) { d["filename"].clone() } else { Value::String(String::new()) };
                d.insert("telegram_filename".into(), filename);
                Value::Object(d)
            })
            .collect();
        let out = serde_json::json!({ "videos": videos, "performers": performers, "tags": tags, "studios": studios });
        Some(json_response(request, serde_json::to_vec(&out).unwrap_or_default()))
    }
}

const FACE_SCOPES: &[(&str, &str)] = &[
    ("named", "EXISTS (SELECT 1 FROM photo_face_detections fd JOIN photo_face_groups fg ON fg.id=fd.group_id WHERE fd.photo_id=p.id AND fg.performer_id IS NOT NULL)"),
    ("unnamed", "(EXISTS (SELECT 1 FROM photo_face_detections fd WHERE fd.photo_id=p.id) AND NOT EXISTS (SELECT 1 FROM photo_face_detections fd JOIN photo_face_groups fg ON fg.id=fd.group_id WHERE fd.photo_id=p.id AND fg.performer_id IS NOT NULL))"),
    ("no_face", "(EXISTS (SELECT 1 FROM photo_face_analysis a WHERE a.photo_id=p.id AND a.status='COMPLETE') AND NOT EXISTS (SELECT 1 FROM photo_face_detections fd WHERE fd.photo_id=p.id))"),
    ("pending", "(NOT EXISTS (SELECT 1 FROM photo_face_analysis a WHERE a.photo_id=p.id AND a.status='COMPLETE'))"),
];

/// Python's `str.casefold()` for the letters that differ from lower-casing in everyday names (the full table is much longer).
fn casefold(s: &str) -> String {
    s.chars().flat_map(|c| c.to_lowercase()).collect::<String>().replace('\u{df}', "ss").replace('\u{3c2}', "\u{3c3}").replace('\u{17f}', "s")
}

fn ints(csv: &Value) -> Vec<Value> {
    csv.as_str()
        .unwrap_or("")
        .split(',')
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|v| v.parse::<i64>().ok())
        .map(Value::from)
        .collect()
}

impl Native {
    /// GET /api/photos/faces/groups?suggestions=0 (routes_library._face_groups_payload without the suggestion work): the people of the
    /// Photos page. The full form (guessing who an unnamed group might be) stays in Python.
    async fn face_groups_fast(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        if params.get("suggestions").map(String::as_str) != Some("0") {
            return None;
        }
        let top = match params.get("top").map(String::as_str) {
            None | Some("") => 0,
            Some(t) if t.len() <= 6 && t.bytes().all(|b| b.is_ascii_digit()) => t.parse::<i64>().ok()?.min(500),
            Some(t) if t.bytes().all(|b| b.is_ascii_alphabetic()) => 0, // Python's int() fails: no cut
            Some(_) => return None,
        } as usize;
        let mut channels: Vec<String> = Vec::new();
        for c in params.get("channels").map(String::as_str).unwrap_or("").split(',').map(str::trim).filter(|c| !c.is_empty()) {
            if !channels.iter().any(|x| x == c) {
                channels.push(c.to_string());
            }
        }
        channels.truncate(250);
        let result = self
            .db
            .read(move |c| {
                let marks = vec!["?"; channels.len()].join(",");
                let clause = if channels.is_empty() { String::new() } else { format!(" WHERE pi.channel_id IN ({marks})") };
                let groups_sql = format!(
                    "SELECT CASE WHEN g.performer_id IS NOT NULL THEN -g.performer_id ELSE g.id END AS id,
                            CASE WHEN g.performer_id IS NOT NULL THEN COALESCE(pr.name,MIN(g.label)) ELSE MIN(g.label) END AS label,
                            g.performer_id,COALESCE(pr.name,'') AS performer_name,
                            GROUP_CONCAT(DISTINCT g.id) AS cluster_ids,
                            MIN(d.id) AS representative_detection_id,
                            COUNT(DISTINCT d.photo_id) AS photo_count,COUNT(d.id) AS face_count,
                            GROUP_CONCAT(DISTINCT pi.channel_id) AS channel_ids,
                            COALESCE(MAX(g.updated_at),'') AS updated_at,
                            GROUP_CONCAT(DISTINCT d.id) AS detection_ids
                     FROM photo_face_groups g
                     JOIN photo_face_detections d ON d.group_id=g.id
                     JOIN photo_library_items pi ON pi.id=d.photo_id
                     LEFT JOIN performers pr ON pr.id=g.performer_id
                     {clause}
                     GROUP BY CASE WHEN g.performer_id IS NOT NULL THEN -g.performer_id ELSE g.id END,g.performer_id,pr.name
                     ORDER BY CASE WHEN COALESCE(pr.name,'')<>'' THEN pr.name ELSE MIN(g.label) END COLLATE NOCASE,MIN(g.id)"
                );
                let mut stmt = c.prepare(&groups_sql)?;
                let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
                let rows = stmt
                    .query_map(ax_db::rusqlite::params_from_iter(channels.iter()), |row| {
                        let mut m = Map::new();
                        for (i, name) in names.iter().enumerate() {
                            m.insert(name.clone(), json_value(row.get_ref(i)?));
                        }
                        Ok(m)
                    })?
                    .collect::<ax_db::rusqlite::Result<Vec<_>>>()?;
                let analysis_sql = format!(
                    "SELECT COUNT(*) AS total,
                            SUM(CASE WHEN a.status='COMPLETE' THEN 1 ELSE 0 END) AS analyzed,
                            SUM(CASE WHEN a.status='FAILED' THEN 1 ELSE 0 END) AS failed
                     FROM photo_library_items p LEFT JOIN photo_face_analysis a ON a.photo_id=p.id{}",
                    if channels.is_empty() { String::new() } else { format!(" WHERE p.channel_id IN ({marks})") }
                );
                let (total, analyzed, failed): (i64, Option<i64>, Option<i64>) =
                    c.query_row(&analysis_sql, ax_db::rusqlite::params_from_iter(channels.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                let mut scopes = Map::new();
                for (name, cond) in FACE_SCOPES {
                    let n: i64 = c.query_row(&format!("SELECT COUNT(*) AS n FROM photo_library_items p WHERE {cond}"), [], |r| r.get(0))?;
                    scopes.insert(name.to_string(), Value::from(n));
                }
                Ok((rows, scopes, total, analyzed.unwrap_or(0), failed.unwrap_or(0)))
            })
            .await;
        let (rows, scopes, total, analyzed, failed) = match result {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("face groups: {e}");
                return Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The face groups could not be read"));
            }
        };
        let mut groups: Vec<Map<String, Value>> = rows
            .into_iter()
            .map(|mut item| {
                let get_i = |item: &Map<String, Value>, k: &str| item.get(k).and_then(Value::as_i64).unwrap_or(0);
                item.insert("photo_count".into(), Value::from(get_i(&item, "photo_count")));
                item.insert("face_count".into(), Value::from(get_i(&item, "face_count")));
                let cluster_ids = ints(item.get("cluster_ids").unwrap_or(&Value::Null));
                item.insert("cluster_ids".into(), Value::Array(cluster_ids));
                let rep = get_i(&item, "representative_detection_id");
                item.insert("representative_url".into(), Value::from(format!("/api/photos/faces/crops/{rep}")));
                let channel_ids: Vec<Value> = item.get("channel_ids").and_then(Value::as_str).unwrap_or("").split(',').filter(|v| !v.is_empty()).map(Value::from).collect();
                item.insert("channel_ids".into(), Value::Array(channel_ids));
                let detections = ints(item.get("detection_ids").unwrap_or(&Value::Null));
                item.insert("detection_ids".into(), Value::Array(detections));
                let performer = item.get("performer_id").and_then(Value::as_i64).unwrap_or(0);
                item.insert("performer_image_url".into(), Value::from(if performer != 0 { format!("/api/performers/{performer}/image") } else { String::new() }));
                for k in ["metadata_suggestions", "confirmed_assignment_suggestions", "profile_image_suggestions"] {
                    item.insert(k.into(), Value::Array(vec![]));
                }
                item
            })
            .collect();
        if top > 0 && groups.len() > top {
            // the busiest people only, named ones first (the Photos page shows a row of them, not all)
            groups.sort_by(|a, b| {
                let key = |g: &Map<String, Value>| {
                    (
                        g.get("performer_id").and_then(Value::as_i64).unwrap_or(0) == 0,
                        -g.get("photo_count").and_then(Value::as_i64).unwrap_or(0),
                        casefold(g.get("label").and_then(Value::as_str).unwrap_or("")),
                    )
                };
                key(a).cmp(&key(b))
            });
            groups.truncate(top);
        }
        let mut analysis = Map::new();
        analysis.insert("total_photos".into(), Value::from(total));
        analysis.insert("analyzed_photos".into(), Value::from(analyzed));
        analysis.insert("failed_photos".into(), Value::from(failed));
        let mut out = Map::new();
        out.insert("ok".into(), Value::Bool(true));
        out.insert("groups".into(), Value::Array(groups.into_iter().map(Value::Object).collect()));
        out.insert("photo_scopes".into(), Value::Object(scopes));
        out.insert("analysis".into(), Value::Object(analysis));
        out.insert("cosine_threshold".into(), Value::from(0.42));
        out.insert("grouping_mode".into(), Value::from("image_embedding_cluster"));
        Some(json_response(request, serde_json::to_vec(&Value::Object(out)).unwrap_or_default()))
    }
}

// ---- the video lists of a channel, a studio and a tag --------------------------------------------------------------------------------

/// What Python's `x or y` thinks is true.
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `[x for x in (value or "").split(",") if x]`
pub(crate) fn csv_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_str).unwrap_or("").split(',').filter(|x| !x.is_empty()).map(str::to_string).collect()
}

pub(crate) fn strings(v: Vec<String>) -> Value {
    Value::Array(v.into_iter().map(Value::String).collect())
}

/// `str(value)` for a number or text, as it appears inside an f-string.
pub(crate) fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// performers = unique(performers + local performers), keeping order.
pub(crate) fn merged_performers(d: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in csv_list(d.get("performers")).into_iter().chain(csv_list(d.get("local_performers"))) {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `d.get(a) or d.get(b) or f"video {id}"` (title first, then the file name) and `thumbnail_message_id or source_message_id`.
fn display_name_and_thumbnail(d: &mut Map<String, Value>) {
    display_name_and_thumbnail_by(d, true);
}

/// The same with the order of the two names chosen: the performer page puts the file name first.
fn display_name_and_thumbnail_by(d: &mut Map<String, Value>, title_first: bool) {
    let id = d.get("id").cloned();
    let (first, second) = if title_first { ("title", "filename") } else { ("filename", "title") };
    let name = if truthy(d.get(first)) {
        d[first].clone()
    } else if truthy(d.get(second)) {
        d[second].clone()
    } else {
        Value::String(format!("video {}", py_str(id.as_ref())))
    };
    d.insert("name".into(), name);
    let thumb = if truthy(d.get("thumbnail_message_id")) { d["thumbnail_message_id"].clone() } else { d.get("source_message_id").cloned().unwrap_or(Value::Null) };
    d.insert("thumbnail_id".into(), thumb);
}

impl Native {
    /// GET /api/channels/{id}/videos, /api/studios/{id}/videos and /api/tags/{id}/videos: the three video lists of the detail pages.
    /// The studio list with a `performer_id` filter and the performer list (which writes the Unknown Performer profile) stay in Python.
    async fn video_list(&self, route: &'static str, id: i64, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        if route == "studio_videos" && params.contains_key("performer_id") {
            return None;
        }
        let read = self
            .db
            .read(move |c| {
                let found = video_list_rows(c, route, id)?;
                // core/content_guard.py: an item that exists but belongs to the other mode is answered "Not found" by the guard, before the
                // route can say which kind of thing it was. `main.` reaches the table under the mode's TEMP view. Tags are not guarded.
                let hidden = found.is_none()
                    && match route {
                        "channel_videos" => c.query_row("SELECT 1 FROM main.channels WHERE telegram_id=? LIMIT 1", ax_db::rusqlite::params![id.to_string()], |_| Ok(())).is_ok(),
                        "studio_videos" => c.query_row("SELECT 1 FROM main.studios WHERE id=? LIMIT 1", ax_db::rusqlite::params![id], |_| Ok(())).is_ok(),
                        _ => false,
                    };
                Ok((found, hidden))
            })
            .await;
        let (found, hidden) = match read {
            Ok(found) => found,
            Err(e) => {
                tracing::error!("{route}: {e}");
                return Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The video list could not be read"));
            }
        };
        match found {
            Some(payload) => Some(json_response(request, serde_json::to_vec(&payload).unwrap_or_default())),
            None if hidden => Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            None => Some(json_error(
                StatusCode::NOT_FOUND,
                match route {
                    "channel_videos" => "Channel not found",
                    "studio_videos" => "Site not found",
                    _ => "Tag not found",
                },
            )),
        }
    }
}

/// The four name lists of a video, each from its own sub-query. The original queries join performers, local performers, studios and tags
/// to every video in one go, which multiplies the rows (a video with 113 performers, 26 studios and 3 tags produced 8,000 rows before the
/// grouping: 125 ms for 18 videos against 2.4 ms for these). The lists come out the same, in the same order, on every database tried
/// (SQLite does not promise an order for GROUP_CONCAT(DISTINCT ...); the parity harness checks it on the big library).
pub(crate) fn name_lists(performers: &str, studios: &str, tags: &str) -> String {
    format!(
        "(SELECT GROUP_CONCAT(DISTINCT p.name) FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE vp.video_id=m.id) AS {performers}, \
         (SELECT GROUP_CONCAT(DISTINCT lp.name) FROM local_video_performers lvp JOIN performers lp ON lp.id=lvp.performer_id WHERE lvp.video_id=m.id) AS local_performers, \
         (SELECT GROUP_CONCAT(DISTINCT s2.name) FROM video_studios vs2 JOIN studios s2 ON s2.id=vs2.studio_id WHERE vs2.video_id=m.id) AS {studios}, \
         (SELECT GROUP_CONCAT(DISTINCT t2.name) FROM video_tags vt2 JOIN tags t2 ON t2.id=vt2.tag_id WHERE vt2.video_id=m.id) AS {tags}"
    )
}

const ENTITY_GLOB: &str = "AND COALESCE(m.status,'')<>'SOURCE_DELETED' AND (CAST(m.source_channel AS TEXT) GLOB '-[0-9]*' OR (CAST(m.source_channel AS TEXT)<>'' AND CAST(m.source_channel AS TEXT) NOT GLOB '*[^0-9]*')) ";

/// `None` when the channel, studio or tag does not exist.
fn video_list_rows(c: &Connection, route: &str, id: i64) -> ax_db::rusqlite::Result<Option<Value>> {
    use ax_db::rusqlite::params;
    match route {
        "tag_videos" => {
            let Some(tag) = one_row(c, "SELECT * FROM tags WHERE id=?", params![id])? else { return Ok(None) };
            let sql = format!(
                "SELECT m.*, {} FROM archive_x_library_media m WHERE EXISTS(SELECT 1 FROM video_tags vt WHERE vt.video_id=m.id AND vt.tag_id=?) GROUP BY m.id ORDER BY m.upload_date DESC",
                name_lists("performers", "studios", "tags")
            );
            let rows = rows_with(c, &sql, params![id])?;
            let videos: Vec<Value> = rows
                .into_iter()
                .map(|mut d| {
                    let performers = merged_performers(&d);
                    d.insert("performers".into(), strings(performers));
                    let studios = csv_list(d.get("studios"));
                    d.insert("studios".into(), strings(studios.clone()));
                    let tags = csv_list(d.get("tags"));
                    d.insert("tags".into(), strings(tags));
                    d.insert("studio".into(), Value::String(studios.first().cloned().unwrap_or_default()));
                    let sm = d.get("source_message_id").cloned().unwrap_or(Value::Null);
                    d.insert("id".into(), sm);
                    let sc = d.get("source_channel").cloned().unwrap_or(Value::Null);
                    d.insert("_cid".into(), sc);
                    display_name_and_thumbnail(&mut d);
                    Value::Object(d)
                })
                .collect();
            let mut out = Map::new();
            out.insert("tag".into(), Value::Object(tag));
            out.insert("videos".into(), Value::Array(videos));
            Ok(Some(Value::Object(out)))
        }
        "studio_videos" => {
            let Some(mut studio) = one_row(
                c,
                "SELECT s.*, (SELECT MAX(sic.updated_at) FROM studio_image_cache sic WHERE sic.studio_id=s.id) AS image_cache_updated_at FROM studios s WHERE s.id=?",
                params![id],
            )?
            else {
                return Ok(None);
            };
            let favorite: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM entity_favorites WHERE entity_type='studio' AND entity_id=?)", params![id], |r| r.get(0))?;
            studio.insert("favorite".into(), Value::Bool(favorite));
            let sql = format!(
                "SELECT m.*, c.title AS channel_title, {} \
                 FROM archive_x_library_media m LEFT JOIN channels c ON c.telegram_id=m.source_channel \
                 WHERE EXISTS (SELECT 1 FROM video_studios vs WHERE vs.video_id=m.id AND vs.studio_id=?) {ENTITY_GLOB}GROUP BY m.id ORDER BY m.upload_date DESC",
                name_lists("performers", "studios", "tags")
            );
            let rows = rows_with(c, &sql, params![id])?;
            let site_url: Option<String> = {
                let mut st = c.prepare("SELECT site_url FROM media WHERE site_url IS NOT NULL AND TRIM(site_url)<>'' AND id IN (SELECT video_id FROM video_studios WHERE studio_id=?) ORDER BY updated_at DESC LIMIT 1")?;
                let mut it = st.query(params![id])?;
                match it.next()? {
                    Some(r) => Some(r.get::<_, Option<String>>(0)?.unwrap_or_default()),
                    None => None,
                }
            };
            let videos: Vec<Value> = rows
                .into_iter()
                .map(|mut d| {
                    let performers = merged_performers(&d);
                    d.insert("performers".into(), strings(performers));
                    let local = csv_list(d.get("local_performers"));
                    d.insert("local_performers".into(), strings(local));
                    let studios = csv_list(d.get("studios"));
                    d.insert("studios".into(), strings(studios.clone()));
                    d.insert("studio".into(), Value::String(studios.first().cloned().unwrap_or_default()));
                    let tags = csv_list(d.get("tags"));
                    d.insert("tags".into(), strings(tags));
                    let row_id = d.get("id").cloned().unwrap_or(Value::Null);
                    d.insert("media_id".into(), row_id);
                    let sc = d.get("source_channel").cloned().unwrap_or(Value::Null);
                    d.insert("_cid".into(), sc);
                    let sm = d.get("source_message_id").cloned().unwrap_or(Value::Null);
                    d.insert("id".into(), sm);
                    display_name_and_thumbnail(&mut d);
                    Value::Object(d)
                })
                .collect();
            let mut out = Map::new();
            out.insert("site".into(), Value::Object(studio));
            out.insert("videos".into(), Value::Array(videos));
            out.insert("site_url".into(), Value::String(site_url.unwrap_or_default().trim().to_string()));
            Ok(Some(Value::Object(out)))
        }
        _ => {
            // channel_videos
            let key = id.to_string();
            let channel = one_row(c, "SELECT * FROM channels WHERE telegram_id=?", params![key])?;
            let title = match channel {
                Some(ch) => ch.get("title").cloned().unwrap_or(Value::Null),
                None => {
                    let known: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM archive_x_published_media WHERE source_channel=? LIMIT 1)", params![key], |r| r.get(0))?;
                    if !known {
                        return Ok(None);
                    }
                    Value::from("Unknown channel")
                }
            };
            let sql = format!(
                "SELECT m.*, 1 AS library_ready, 'Ready' AS library_state, 'COMPLETE' AS library_catalogue_state, 'COMPLETE' AS library_metadata_state, 'COMPLETE' AS library_entity_state, 'READY' AS library_snapshot_state, {} FROM media m WHERE m.source_channel=? GROUP BY m.id ORDER BY m.upload_date DESC",
                name_lists("performers", "studios", "tags")
            );
            let rows = rows_with(c, &sql, params![key])?;
            let videos: Vec<Value> = rows
                .into_iter()
                .map(|mut d| {
                    let performers = merged_performers(&d);
                    d.insert("performers".into(), strings(performers));
                    let local = csv_list(d.get("local_performers"));
                    d.insert("local_performers".into(), strings(local));
                    let studios = csv_list(d.get("studios"));
                    d.insert("studios".into(), strings(studios.clone()));
                    d.insert("studio".into(), Value::String(studios.first().cloned().unwrap_or_default()));
                    let tags = csv_list(d.get("tags"));
                    d.insert("tags".into(), strings(tags));
                    d.insert("channel_id".into(), Value::String(key.clone()));
                    d.insert("_cid".into(), Value::String(key.clone()));
                    let sm = d.get("source_message_id").cloned().unwrap_or(Value::Null);
                    d.insert("id".into(), sm);
                    // channel list: the name prefers the title, and the telegram filename is the file name or empty
                    let name = if truthy(d.get("title")) {
                        d["title"].clone()
                    } else if truthy(d.get("filename")) {
                        d["filename"].clone()
                    } else {
                        Value::String(format!("video {}", py_str(d.get("id"))))
                    };
                    d.insert("name".into(), name);
                    let fname = if truthy(d.get("filename")) { d["filename"].clone() } else { Value::String(String::new()) };
                    d.insert("telegram_filename".into(), fname);
                    let thumb = if truthy(d.get("thumbnail_message_id")) { d["thumbnail_message_id"].clone() } else { d.get("source_message_id").cloned().unwrap_or(Value::Null) };
                    d.insert("thumbnail_id".into(), thumb);
                    Value::Object(d)
                })
                .collect();
            let ready = videos.iter().filter(|v| truthy(v.get("library_ready"))).count();
            let mut out = Map::new();
            out.insert("channel_id".into(), Value::from(id));
            out.insert("title".into(), title);
            out.insert("count".into(), Value::from(videos.len()));
            out.insert("ready_count".into(), Value::from(ready));
            out.insert("videos".into(), Value::Array(videos));
            out.insert("catalogued_only".into(), Value::Bool(false));
            out.insert("published_only".into(), Value::Bool(true));
            Ok(Some(Value::Object(out)))
        }
    }
}

pub(crate) fn rows_with(conn: &Connection, sql: &str, params: impl ax_db::rusqlite::Params) -> ax_db::rusqlite::Result<Vec<Map<String, Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let rows = stmt.query_map(params, |row| {
        let mut m = Map::new();
        for (i, name) in names.iter().enumerate() {
            m.insert(name.clone(), json_value(row.get_ref(i)?));
        }
        Ok(m)
    })?;
    rows.collect()
}

fn one_row(conn: &Connection, sql: &str, params: impl ax_db::rusqlite::Params) -> ax_db::rusqlite::Result<Option<Map<String, Value>>> {
    Ok(rows_with(conn, sql, params)?.into_iter().next())
}
