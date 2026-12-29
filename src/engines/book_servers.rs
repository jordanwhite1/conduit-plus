//! Book library servers: Audiobookshelf and Kavita.
//!
//! Like Plex on the movie/TV side, these are told to rescan after Chaptarr imports, renames
//! or deletes a book. Both servers also watch their folders themselves, so the rescan trigger
//! is off by default; it's a reliability improvement when the watcher is disabled or misses a
//! change. They also answer connection tests and library counts for the dashboard.

use crate::auth::AppState;
use crate::config::{AppConfig, AudiobookshelfConfig, BookLibraryMapping, KavitaConfig};
use crate::db::Database;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tracing::{debug, info, warn};
use utoipa::ToSchema;

fn client() -> reqwest::Client {
    crate::net::pooled(Duration::from_secs(20))
}

fn api(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

fn norm_path(p: &str) -> String {
    let p = p.trim().replace('\\', "/").to_lowercase();
    let p = p.trim_end_matches('/').to_string();
    if p.is_empty() { p } else { p }
}

fn path_matches(changed: &str, mapped: &str) -> bool {
    let (c, m) = (norm_path(changed), norm_path(mapped));
    if m.is_empty() || c.is_empty() {
        return false;
    }
    c == m || c.starts_with(&format!("{m}/"))
}

/// The paths an event changed, as Chaptarr sees them.
fn changed_paths(payload: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |v: Option<&Value>| {
        if let Some(s) = v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if !out.iter().any(|p: &String| p == s) {
                out.push(s.to_string());
            }
        }
    };
    for file in payload.get("bookFiles").and_then(Value::as_array).into_iter().flatten() {
        push(file.get("path"));
        push(file.get("sourcePath"));
    }
    for file in payload.get("renamedBookFiles").and_then(Value::as_array).into_iter().flatten() {
        push(file.get("path"));
        push(file.get("previousPath"));
    }
    if let Some(f) = payload.get("bookFile") {
        push(f.get("path"));
        push(f.get("sourcePath"));
    }
    if let Some(b) = payload.get("book") {
        push(b.get("path"));
    }
    if let Some(a) = payload.get("author") {
        push(a.get("path"));
    }
    out
}

/// Called for every Chaptarr event. Spawns the rescan in the background so the webhook reply
/// isn't held up by a slow book server.
pub async fn on_chaptarr_event(state: &AppState, event_type: &str, payload: &Value, _zone_id: Option<&str>) {
    let event = event_type.to_ascii_lowercase();
    if !matches!(event.as_str(), "download" | "rename" | "bookfiledelete" | "bookdelete" | "authordelete") {
        return;
    }
    let config = state.config.get().await;
    let abs = config.audiobookshelf.enabled && config.audiobookshelf.rescan_on_import && !config.audiobookshelf.url.trim().is_empty() && !config.audiobookshelf.api_token.trim().is_empty();
    let kavita = config.kavita.enabled && config.kavita.rescan_on_import && !config.kavita.url.trim().is_empty() && !config.kavita.api_key.trim().is_empty();
    if !abs && !kavita {
        return;
    }
    let paths = changed_paths(payload);
    let abs_cfg = config.audiobookshelf.clone();
    let kavita_cfg = config.kavita.clone();
    let db = state.db.clone();
    let event_owned = event_type.to_string();
    tokio::spawn(async move {
        if abs {
            if let Err(e) = rescan_abs(&abs_cfg, &paths).await {
                warn!("Audiobookshelf rescan after Chaptarr {event_owned} failed: {e}");
                let _ = db.log_event("book_servers", "warn", &format!("Audiobookshelf rescan failed: {e}"), None);
            }
        }
        if kavita {
            if let Err(e) = rescan_kavita(&kavita_cfg, &paths).await {
                warn!("Kavita rescan after Chaptarr {event_owned} failed: {e}");
                let _ = db.log_event("book_servers", "warn", &format!("Kavita rescan failed: {e}"), None);
            }
        }
    });
}

/// Outcome of asking one library server to scan.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BookRescanResult {
    /// `audiobookshelf` or `kavita`.
    pub server: String,
    pub ok: bool,
    pub message: String,
}

/// Ask every enabled, fully configured Audiobookshelf and Kavita server to scan its libraries.
/// Used by manual "rescan now" and by book-tool integrations when they detect new books. This
/// does not consult each server's Chaptarr `rescan_on_import` flag: the caller already decided a
/// scan is wanted (either a person pressed the button or the tool's own rescan option is on).
pub async fn rescan_enabled_servers(config: &AppConfig, changed: &[String], db: &Database, reason: &str) -> Vec<BookRescanResult> {
    let mut out = Vec::new();
    let abs = &config.audiobookshelf;
    if abs.enabled && !abs.url.trim().is_empty() && !abs.api_token.trim().is_empty() {
        match rescan_abs(abs, changed).await {
            Ok(()) => {
                let message = "Asked Audiobookshelf to scan its libraries".to_string();
                info!("{message} ({reason})");
                let _ = db.log_event("book_servers", "info", &format!("{message} ({reason})"), None);
                out.push(BookRescanResult { server: "audiobookshelf".into(), ok: true, message });
            }
            Err(e) => {
                let message = format!("Audiobookshelf rescan failed: {e}");
                warn!("{message} ({reason})");
                let _ = db.log_event("book_servers", "warn", &format!("{message} ({reason})"), None);
                out.push(BookRescanResult { server: "audiobookshelf".into(), ok: false, message });
            }
        }
    }
    let kav = &config.kavita;
    if kav.enabled && !kav.url.trim().is_empty() && !kav.api_key.trim().is_empty() {
        match rescan_kavita(kav, changed).await {
            Ok(()) => {
                let message = "Asked Kavita to scan its libraries".to_string();
                info!("{message} ({reason})");
                let _ = db.log_event("book_servers", "info", &format!("{message} ({reason})"), None);
                out.push(BookRescanResult { server: "kavita".into(), ok: true, message });
            }
            Err(e) => {
                let message = format!("Kavita rescan failed: {e}");
                warn!("{message} ({reason})");
                let _ = db.log_event("book_servers", "warn", &format!("{message} ({reason})"), None);
                out.push(BookRescanResult { server: "kavita".into(), ok: false, message });
            }
        }
    }
    out
}

async fn rescan_abs(cfg: &AudiobookshelfConfig, changed: &[String]) -> Result<(), String> {
    if !cfg.url.trim().is_empty() && !cfg.api_token.trim().is_empty() {
        let libraries = abs_libraries(cfg).await?;
        let ids = choose_ids(&libraries, &cfg.libraries, changed);
        if ids.is_empty() && libraries.is_empty() {
            return Ok(());
        }
        let targets: Vec<String> = if ids.is_empty() { libraries.iter().map(|l| l.id.clone()).collect() } else { ids };
        for id in targets {
            let url = api(&cfg.url, &format!("/api/libraries/{}/scan", urlencoding::encode(&id)));
            let res = client().post(&url).header("Authorization", format!("Bearer {}", cfg.api_token.trim())).send().await.map_err(|e| crate::net::error_text(&e))?;
            if !res.status().is_success() {
                return Err(format!("Audiobookshelf answered HTTP {} for library {id}", res.status()));
            }
            info!("Asked Audiobookshelf to scan library {id}");
        }
    }
    Ok(())
}

async fn rescan_kavita(cfg: &KavitaConfig, changed: &[String]) -> Result<(), String> {
    if cfg.url.trim().is_empty() || cfg.api_key.trim().is_empty() {
        return Ok(());
    }
    let libraries = kavita_libraries(cfg).await?;
    let ids = choose_ids(&libraries, &cfg.libraries, changed);
    let targets: Vec<String> = if ids.is_empty() { libraries.iter().map(|l| l.id.clone()).collect() } else { ids };
    if targets.is_empty() {
        // No libraries listed (or none accessible): ask Kavita to scan everything.
        let url = api(&cfg.url, "/api/Library/scan-all");
        let res = client().post(&url).header("x-api-key", cfg.api_key.trim()).send().await.map_err(|e| crate::net::error_text(&e))?;
        if !res.status().is_success() {
            return Err(format!("Kavita answered HTTP {} to scan-all", res.status()));
        }
        info!("Asked Kavita to scan all libraries");
        return Ok(());
    }
    for id in targets {
        let url = api(&cfg.url, &format!("/api/Library/scan?libraryId={}", urlencoding::encode(&id)));
        let res = client().post(&url).header("x-api-key", cfg.api_key.trim()).send().await.map_err(|e| crate::net::error_text(&e))?;
        if !res.status().is_success() {
            return Err(format!("Kavita answered HTTP {} for library {id}", res.status()));
        }
        info!("Asked Kavita to scan library {id}");
    }
    Ok(())
}

/// Which library IDs to scan. A mapping whose Chaptarr path contains a changed path (or the
/// mapping's server path) wins; without a match every library is scanned.
fn choose_ids(libraries: &[BookLibraryInfo], mappings: &[BookLibraryMapping], changed: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    for m in mappings {
        let matched = changed.iter().any(|p| path_matches(p, &m.chaptarr_path) || path_matches(p, &m.path));
        let wanted = if matched || (changed.is_empty() && mappings.len() == 1) { true } else { false };
        if !wanted {
            continue;
        }
        if !m.id.trim().is_empty() {
            ids.push(m.id.trim().to_string());
            continue;
        }
        let server_path = if m.path.trim().is_empty() { m.chaptarr_path.as_str() } else { m.path.as_str() };
        if let Some(lib) = libraries.iter().find(|l| path_matches(&l.path, server_path) || path_matches(server_path, &l.path) || l.name.eq_ignore_ascii_case(m.name.trim())) {
            ids.push(lib.id.clone());
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BookLibraryInfo {
    pub id: String,
    pub name: String,
    pub path: String,
}

async fn abs_libraries(cfg: &AudiobookshelfConfig) -> Result<Vec<BookLibraryInfo>, String> {
    let url = api(&cfg.url, "/api/libraries");
    let res = client().get(&url).header("Authorization", format!("Bearer {}", cfg.api_token.trim())).send().await.map_err(|e| crate::net::error_text(&e))?;
    if res.status() == reqwest::StatusCode::UNAUTHORIZED || res.status() == reqwest::StatusCode::FORBIDDEN {
        return Err("Audiobookshelf rejected the API token".into());
    }
    if !res.status().is_success() {
        return Err(format!("Audiobookshelf answered HTTP {}", res.status()));
    }
    let v: Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(parse_abs_libraries(&v))
}

fn parse_abs_libraries(v: &Value) -> Vec<BookLibraryInfo> {
    let list = v.as_array().cloned().or_else(|| v.get("libraries").and_then(|l| l.as_array()).cloned()).unwrap_or_default();
    list.into_iter().filter_map(|l| {
        let id = l.get("id").and_then(Value::as_str)?.to_string();
        let name = l.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let path = l.get("folders").and_then(Value::as_array).and_then(|f| f.first()).and_then(|f| f.get("path")).and_then(Value::as_str).unwrap_or("").to_string();
        Some(BookLibraryInfo { id, name, path })
    }).collect()
}

async fn kavita_libraries(cfg: &KavitaConfig) -> Result<Vec<BookLibraryInfo>, String> {
    let url = api(&cfg.url, "/api/Library/libraries");
    let res = client().get(&url).header("x-api-key", cfg.api_key.trim()).send().await.map_err(|e| crate::net::error_text(&e))?;
    if res.status() == reqwest::StatusCode::UNAUTHORIZED || res.status() == reqwest::StatusCode::FORBIDDEN {
        return Err("Kavita rejected the Auth Key".into());
    }
    if !res.status().is_success() {
        return Err(format!("Kavita answered HTTP {}", res.status()));
    }
    let v: Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(parse_kavita_libraries(&v))
}

fn parse_kavita_libraries(v: &Value) -> Vec<BookLibraryInfo> {
    v.as_array().into_iter().flatten().filter_map(|l| {
        let id = l.get("id").and_then(|i| i.as_i64().map(|i| i.to_string()).or_else(|| i.as_str().map(str::to_string)))?;
        let name = l.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let path = l.get("folders").and_then(Value::as_array).and_then(|f| f.first()).and_then(|f| f.get("path")).and_then(Value::as_str).unwrap_or("").to_string();
        Some(BookLibraryInfo { id, name, path })
    }).collect()
}

/// What a book server says about itself now.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BookServerStatus {
    /// `audiobookshelf` or `kavita`.
    pub server: String,
    pub enabled: bool,
    pub online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub libraries: Vec<BookLibraryInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_count: Option<i64>,
    /// Kavita Auth Keys can expire; null means it doesn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_expires_at: Option<String>,
    pub key_expiring: bool,
}

fn kavita_expiry(v: &Value) -> Option<String> {
    let expires = v.get("expiresAt").and_then(Value::as_str)?;
    let at = chrono::DateTime::parse_from_rfc3339(expires).ok()?;
    Some(at.with_timezone(&chrono::Utc).to_rfc3339())
}

fn expiry_soon(iso: &Option<String>) -> bool {
    iso.as_deref().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).is_some_and(|t| {
        let now = chrono::Utc::now();
        let at = t.with_timezone(&chrono::Utc);
        at <= now || at - now < chrono::Duration::days(14)
    })
}

async fn abs_item_count(cfg: &AudiobookshelfConfig, libraries: &[BookLibraryInfo]) -> Option<i64> {
    let mut total = 0i64;
    let mut any = false;
    for lib in libraries {
        let url = api(&cfg.url, &format!("/api/libraries/{}/items?limit=1", urlencoding::encode(&lib.id)));
        let Ok(res) = client().get(&url).header("Authorization", format!("Bearer {}", cfg.api_token.trim())).send().await else { continue };
        if !res.status().is_success() {
            continue;
        }
        let Ok(v) = res.json::<Value>().await else { continue };
        if let Some(n) = v.get("total").and_then(Value::as_i64) {
            total += n;
            any = true;
        }
    }
    any.then_some(total)
}

async fn kavita_item_count(cfg: &KavitaConfig) -> Option<i64> {
    let url = api(&cfg.url, "/api/Stats/server/stats");
    let res = client().get(&url).header("x-api-key", cfg.api_key.trim()).send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    let v: Value = res.json().await.ok()?;
    for key in ["seriesCount", "totalSeries", "bookCount", "totalBooks", "totalFiles", "fileCount"] {
        if let Some(n) = v.get(key).and_then(Value::as_i64) {
            return Some(n);
        }
    }
    None
}

/// Connection, libraries and counts for the configured book servers (global config).
pub async fn statuses(config: &AppConfig) -> Vec<BookServerStatus> {
    let abs_cfg = &config.audiobookshelf;
    let kavita_cfg = &config.kavita;
    let (abs, kavita) = tokio::join!(
        async {
            let mut st = BookServerStatus { server: "audiobookshelf".into(), enabled: abs_cfg.enabled, ..Default::default() };
            if !abs_cfg.enabled || abs_cfg.url.trim().is_empty() || abs_cfg.api_token.trim().is_empty() {
                return st;
            }
            match abs_libraries(abs_cfg).await {
                Ok(libs) => {
                    st.online = true;
                    st.item_count = abs_item_count(abs_cfg, &libs).await;
                    st.libraries = libs;
                }
                Err(e) => st.error = Some(e),
            }
            st
        },
        async {
            let mut st = BookServerStatus { server: "kavita".into(), enabled: kavita_cfg.enabled, ..Default::default() };
            if !kavita_cfg.enabled || kavita_cfg.url.trim().is_empty() || kavita_cfg.api_key.trim().is_empty() {
                return st;
            }
            match kavita_libraries(kavita_cfg).await {
                Ok(libs) => {
                    st.online = true;
                    st.libraries = libs;
                    st.item_count = kavita_item_count(kavita_cfg).await;
                    let url = api(&kavita_cfg.url, "/api/plugin/authkey-expires");
                    if let Ok(res) = client().get(&url).header("x-api-key", kavita_cfg.api_key.trim()).send().await {
                        if res.status().is_success() {
                            if let Ok(v) = res.json::<Value>().await {
                                st.key_expires_at = kavita_expiry(&v);
                                st.key_expiring = st.key_expires_at.is_some() && expiry_soon(&st.key_expires_at);
                            }
                        }
                    }
                }
                Err(e) => st.error = Some(e),
            }
            st
        }
    );
    vec![abs, kavita]
}

/// Tests a book server before its settings are saved.
pub async fn test_connection(server: &str, url: &str, token: &str) -> Result<BookServerStatus, String> {
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("The address must start with http:// or https://".into());
    }
    match server {
        "audiobookshelf" => {
            let cfg = AudiobookshelfConfig { enabled: true, url: url.into(), api_token: token.trim().into(), ..Default::default() };
            let libs = abs_libraries(&cfg).await?;
            let mut st = BookServerStatus { server: "audiobookshelf".into(), enabled: true, online: true, ..Default::default() };
            st.item_count = abs_item_count(&cfg, &libs).await;
            st.libraries = libs;
            debug!("Audiobookshelf test: {} libraries", st.libraries.len());
            Ok(st)
        }
        "kavita" => {
            let cfg = KavitaConfig { enabled: true, url: url.into(), api_key: token.trim().into(), ..Default::default() };
            let libs = kavita_libraries(&cfg).await?;
            let mut st = BookServerStatus { server: "kavita".into(), enabled: true, online: true, ..Default::default() };
            st.libraries = libs;
            st.item_count = kavita_item_count(&cfg).await;
            let exp_url = api(&cfg.url, "/api/plugin/authkey-expires");
            if let Ok(res) = client().get(&exp_url).header("x-api-key", cfg.api_key.trim()).send().await {
                if res.status().is_success() {
                    if let Ok(v) = res.json::<Value>().await {
                        st.key_expires_at = kavita_expiry(&v);
                        st.key_expiring = st.key_expires_at.is_some() && expiry_soon(&st.key_expires_at);
                    }
                }
            }
            Ok(st)
        }
        _ => Err("Unknown book server".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chooses_the_mapped_library_by_path() {
        let libs = vec![
            BookLibraryInfo { id: "1".into(), name: "Audiobooks".into(), path: "/books/audio".into() },
            BookLibraryInfo { id: "2".into(), name: "Ebooks".into(), path: "/books/ebook".into() },
        ];
        let maps = vec![
            BookLibraryMapping { id: String::new(), name: String::new(), path: "/books/audio".into(), chaptarr_path: "/data/audio".into() },
            BookLibraryMapping { id: String::new(), name: String::new(), path: "/books/ebook".into(), chaptarr_path: "/data/ebook".into() },
        ];
        assert_eq!(choose_ids(&libs, &maps, &["/data/ebook/Some Book/book.epub".into()]), vec!["2".to_string()]);
        assert!(choose_ids(&libs, &maps, &["/downloads/other/file.epub".into()]).is_empty());
    }

    #[test]
    fn parses_abs_and_kavita_libraries() {
        let abs = json!([{ "id": "lib_1", "name": "Audiobooks", "folders": [{ "path": "/books" }] }]);
        assert_eq!(parse_abs_libraries(&abs)[0].id, "lib_1");
        let kav = json!([{ "id": 4, "name": "Manga", "folders": [{ "path": "/manga" }] }]);
        assert_eq!(parse_kavita_libraries(&kav)[0].id, "4");
    }
}
