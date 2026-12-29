//! Light integrations for book acquisition tools: Shelfmark and LazyLibrarian.
//!
//! These are read-only: Conduit does not route downloads through either tool. It reads their
//! status for the Books settings page and Platform Health, and when it notices a tool's library
//! grew (a new book finished) it can ask the configured Audiobookshelf/Kavita servers to scan.

use crate::config::{AppConfig, LazyLibrarianConfig, ShelfmarkConfig};
use crate::db::{Database, NewNotice};
use crate::engines::registry::{heartbeat_sleep, TaskHandle};
use crate::notify::NotificationManager;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;
use tracing::info;
use utoipa::ToSchema;

/// How often tools are polled for status and new-book hints.
const INTERVAL: Duration = Duration::from_secs(120);

fn client() -> reqwest::Client {
    crate::net::pooled(Duration::from_secs(20))
}

fn base_url(raw: &str) -> Result<String, String> {
    let url = raw.trim().trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("The address must start with http:// or https://".into());
    }
    Ok(url.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BookToolMetric {
    pub key: String,
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BookToolStatus {
    /// `shelfmark` or `lazylibrarian`.
    pub tool: String,
    pub enabled: bool,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub rescan_on_new_books: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<BookToolMetric>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LibrarySignal {
    primary: i64,
    secondary: i64,
}

impl LibrarySignal {
    fn is_newer_than(self, prev: Self) -> bool {
        self.primary > prev.primary || self.secondary > prev.secondary
    }
}

struct Snapshot {
    status: BookToolStatus,
    signal: Option<LibrarySignal>,
}

fn push_metric(metrics: &mut Vec<BookToolMetric>, key: &str, label: &str, value: impl ToString, tone: Option<&str>) {
    metrics.push(BookToolMetric {
        key: key.to_string(),
        label: label.to_string(),
        value: value.to_string(),
        tone: tone.map(str::to_string),
    });
}

fn number(v: &Value, ptr: &str) -> Option<i64> {
    let x = v.pointer(ptr)?;
    x.as_i64()
        .or_else(|| x.as_u64().map(|u| u as i64))
        .or_else(|| x.as_f64().map(|f| f as i64))
}

fn num_or(v: &Value, ptr: &str, default: i64) -> i64 {
    number(v, ptr).unwrap_or(default)
}

fn tone_if(value: i64, tone: &str) -> Option<&str> {
    (value > 0).then_some(tone)
}

// ── Shelfmark ────────────────────────────────────────────────────────────────

async fn get_json(url: &str, api_key: Option<&str>) -> Result<(reqwest::StatusCode, Option<Value>, String), String> {
    let mut req = client().get(url);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        // Shelfmark accepts either Authorization: Bearer or X-Api-Key; X-Api-Key avoids fighting
        // with reverse proxies that set their own Authorization header.
        req = req.header("X-Api-Key", key);
    }
    let res = req.send().await.map_err(|e| crate::net::error_text(&e))?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    let value = serde_json::from_str::<Value>(&text).ok();
    Ok((status, value, text))
}

fn shelfmark_auth_error(had_key: bool) -> String {
    if had_key {
        "Shelfmark rejected the API key".to_string()
    } else {
        "Shelfmark needs an API key. Set SHELFMARK_API_KEY in Shelfmark and enter it here.".to_string()
    }
}

fn shelfmark_version_from_config(v: &Value) -> Option<String> {
    v.get("release_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            v.get("build_version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string)
}

fn shelfmark_signal(stats: &Value) -> LibrarySignal {
    LibrarySignal {
        primary: num_or(stats, "/added/total_30d", 0),
        secondary: num_or(stats, "/requests/delivered", 0),
    }
}

/// Counters from Shelfmark's `/api/stats` (newer builds; works with the read-only key too).
fn shelfmark_stats_metrics(v: &Value) -> Vec<BookToolMetric> {
    let mut metrics = Vec::new();
    let active = num_or(v, "/queue/active", 0);
    let queued = num_or(v, "/queue/queued", 0);
    let awaiting = num_or(v, "/queue/awaiting_pickup", 0);
    let added_7d = num_or(v, "/added/total_7d", 0);
    let added_30d = num_or(v, "/added/total_30d", 0);
    let pending = num_or(v, "/requests/pending", 0);
    let delivered = num_or(v, "/requests/delivered", 0);
    let failed = num_or(v, "/requests/failed", 0) + num_or(v, "/requests/rejected", 0);
    let errors_7d = num_or(v, "/errors/failed_7d", 0);
    let interrupted_7d = num_or(v, "/errors/interrupted_7d", 0);
    let scheduler_enabled = v.pointer("/scheduler/enabled").and_then(Value::as_bool).unwrap_or(false);
    let scheduler_healthy = v.pointer("/scheduler/healthy").and_then(Value::as_bool).unwrap_or(true);

    push_metric(&mut metrics, "active", "Active downloads", active, None);
    push_metric(&mut metrics, "queued", "Queued", queued, None);
    push_metric(&mut metrics, "awaiting", "Awaiting pickup", awaiting, None);
    push_metric(&mut metrics, "added_7d", "Added (7d)", added_7d, None);
    push_metric(&mut metrics, "added_30d", "Added (30d)", added_30d, None);
    push_metric(&mut metrics, "pending", "Requests pending", pending, tone_if(pending, "warn"));
    push_metric(&mut metrics, "delivered", "Delivered", delivered, None);
    push_metric(&mut metrics, "failed", "Failed requests", failed, tone_if(failed, "bad"));
    if errors_7d > 0 {
        push_metric(&mut metrics, "errors_7d", "Errors (7d)", errors_7d, Some("warn"));
    }
    if interrupted_7d > 0 {
        push_metric(&mut metrics, "interrupted_7d", "Interrupted (7d)", interrupted_7d, Some("warn"));
    }
    if scheduler_enabled && !scheduler_healthy {
        push_metric(&mut metrics, "scheduler", "Sync scheduler", "unhealthy", Some("bad"));
    }
    metrics
}

fn bucket_count(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Object(map)) => map.len() as i64,
        Some(Value::Array(a)) => a.len() as i64,
        _ => 0,
    }
}

/// Counters from Shelfmark's `/api/status` queue buckets (older builds without `/api/stats`).
fn shelfmark_queue_metrics(v: &Value) -> Vec<BookToolMetric> {
    let mut metrics = Vec::new();
    let active = bucket_count(v, "downloading") + bucket_count(v, "resolving") + bucket_count(v, "locating");
    let queued = bucket_count(v, "queued");
    let complete = bucket_count(v, "complete");
    let errors = bucket_count(v, "error");
    let cancelled = bucket_count(v, "cancelled");
    push_metric(&mut metrics, "active", "Active downloads", active, None);
    push_metric(&mut metrics, "queued", "Queued", queued, None);
    push_metric(&mut metrics, "complete", "Completed", complete, None);
    push_metric(&mut metrics, "errors", "Errors", errors, tone_if(errors, "bad"));
    if cancelled > 0 {
        push_metric(&mut metrics, "cancelled", "Cancelled", cancelled, None);
    }
    metrics
}

async fn shelfmark_config_version(base: &str, api_key: &str) -> Option<String> {
    let (status, value, _) = get_json(&format!("{base}/api/config"), Some(api_key)).await.ok()?;
    if !status.is_success() {
        return None;
    }
    value.as_ref().and_then(shelfmark_version_from_config)
}

async fn shelfmark_snapshot(cfg: &ShelfmarkConfig) -> Result<(Option<String>, Vec<BookToolMetric>, Option<LibrarySignal>), String> {
    let base = base_url(&cfg.url)?;
    let had_key = !cfg.api_key.trim().is_empty();

    // Modern Shelfmark: /api/stats gives dashboard counters and accepts the read-only key.
    let stats_url = format!("{base}/api/stats");
    let (st, val, _) = get_json(&stats_url, Some(&cfg.api_key)).await?;
    if st.is_success() {
        let v = val.ok_or_else(|| "Shelfmark sent an unexpected answer from /api/stats".to_string())?;
        let version = shelfmark_config_version(&base, &cfg.api_key).await;
        return Ok((version, shelfmark_stats_metrics(&v), Some(shelfmark_signal(&v))));
    }
    if st == reqwest::StatusCode::UNAUTHORIZED || st == reqwest::StatusCode::FORBIDDEN {
        return Err(shelfmark_auth_error(had_key));
    }
    if st != reqwest::StatusCode::NOT_FOUND {
        return Err(format!("Shelfmark answered HTTP {st} to /api/stats"));
    }

    // Older Shelfmark (before /api/stats existed): /api/status has the queue buckets.
    let status_url = format!("{base}/api/status");
    let (qst, qval, _) = get_json(&status_url, Some(&cfg.api_key)).await?;
    if qst == reqwest::StatusCode::UNAUTHORIZED || qst == reqwest::StatusCode::FORBIDDEN {
        return Err(shelfmark_auth_error(had_key));
    }
    if !qst.is_success() {
        return Err(format!("Shelfmark answered HTTP {qst} to /api/status"));
    }
    let q = qval.ok_or_else(|| "Shelfmark sent an unexpected answer from /api/status".to_string())?;
    let version = shelfmark_config_version(&base, &cfg.api_key).await;
    Ok((version, shelfmark_queue_metrics(&q), None))
}

async fn poll_shelfmark(cfg: &ShelfmarkConfig) -> Snapshot {
    let mut status = BookToolStatus {
        tool: "shelfmark".into(),
        enabled: cfg.enabled,
        rescan_on_new_books: cfg.rescan_on_new_books,
        ..Default::default()
    };
    if !cfg.enabled || cfg.url.trim().is_empty() {
        return Snapshot { status, signal: None };
    }
    match shelfmark_snapshot(cfg).await {
        Ok((version, metrics, signal)) => {
            status.online = true;
            status.version = version;
            status.metrics = metrics;
            Snapshot { status, signal }
        }
        Err(e) => {
            status.error = Some(e);
            Snapshot { status, signal: None }
        }
    }
}

// ── LazyLibrarian ────────────────────────────────────────────────────────────

fn lazylibrarian_auth_error(had_key: bool) -> String {
    if had_key {
        "LazyLibrarian rejected the API key".to_string()
    } else {
        "Enter LazyLibrarian's API key (Config → Server and Access → Enable API)".to_string()
    }
}

async fn lazylibrarian_call(cfg: &LazyLibrarianConfig, cmd: &str, extra: &[(&str, &str)]) -> Result<Value, String> {
    let base = base_url(&cfg.url)?;
    let url = format!("{base}/api");
    let mut query: Vec<(&str, &str)> = vec![("apikey", cfg.api_key.trim()), ("cmd", cmd)];
    query.extend_from_slice(extra);
    let res = client()
        .get(&url)
        .query(&query)
        .send()
        .await
        .map_err(|e| crate::net::error_text(&e))?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(lazylibrarian_auth_error(!cfg.api_key.trim().is_empty()));
    }
    if !status.is_success() {
        return Err(format!("LazyLibrarian answered HTTP {status}"));
    }
    let v: Value = serde_json::from_str(text.trim())
        .map_err(|_| "LazyLibrarian sent an unexpected answer (check the address)".to_string())?;
    if v.get("Success").and_then(Value::as_bool) == Some(false) {
        let code = v.pointer("/Error/Code").and_then(Value::as_i64).unwrap_or(0);
        let msg = v.pointer("/Error/Message").and_then(Value::as_str).unwrap_or("unknown error");
        return Err(match code {
            401 => lazylibrarian_auth_error(!cfg.api_key.trim().is_empty()),
            501 if msg.to_ascii_lowercase().contains("not enabled") => {
                "LazyLibrarian's API is disabled. Turn it on in Config → Server and Access, then copy its API key.".to_string()
            }
            501 => format!("LazyLibrarian's API isn't ready: {msg}"),
            _ => format!("LazyLibrarian: {msg}"),
        });
    }
    Ok(v)
}

/// LazyLibrarian wraps only some commands in `{Success, Data, Error}`; most return their data
/// directly. getVersion has Success/fields without a Data key.
fn lazylibrarian_data(v: &Value) -> &Value {
    if v.get("Success").is_some() {
        v.get("Data").unwrap_or(v)
    } else {
        v
    }
}

fn lazylibrarian_metrics(v: &Value) -> (Vec<BookToolMetric>, Option<LibrarySignal>) {
    if v.get("book_stats").is_none() && v.get("audio_stats").is_none() && v.get("author_stats").is_none() {
        return (Vec::new(), None);
    }
    let book_total = num_or(v, "/book_stats/eBooks", 0);
    let book_have = num_or(v, "/book_stats/Have", 0);
    let book_wanted = num_or(v, "/book_stats/Wanted", 0);
    let audio_total = num_or(v, "/audio_stats/Audio", 0);
    let audio_have = num_or(v, "/audio_stats/Have", 0);
    let audio_wanted = num_or(v, "/audio_stats/Wanted", 0);
    let snatched = num_or(v, "/snatched", 0);
    let authors = num_or(v, "/author_stats/Authors", 0);

    let mut metrics = Vec::new();
    push_metric(&mut metrics, "ebooks", "eBooks (have / total)", format!("{book_have} / {book_total}"), None);
    push_metric(&mut metrics, "audiobooks", "Audiobooks (have / total)", format!("{audio_have} / {audio_total}"), None);
    let wanted = book_wanted + audio_wanted;
    push_metric(&mut metrics, "wanted", "Wanted", wanted, tone_if(wanted, "warn"));
    push_metric(&mut metrics, "snatched", "Snatched", snatched, tone_if(snatched, "warn"));
    if authors > 0 {
        push_metric(&mut metrics, "authors", "Authors", authors, None);
    }
    let signal = Some(LibrarySignal {
        primary: book_have + audio_have,
        secondary: 0,
    });
    (metrics, signal)
}

async fn lazylibrarian_snapshot(cfg: &LazyLibrarianConfig) -> Result<(Option<String>, Vec<BookToolMetric>, Option<LibrarySignal>), String> {
    let stats_raw = lazylibrarian_call(cfg, "showStats", &[("json", "1")]).await?;
    let stats = lazylibrarian_data(&stats_raw);
    let version = match lazylibrarian_call(cfg, "getVersion", &[]).await {
        Ok(v) => {
            let d = lazylibrarian_data(&v);
            d.get("current_version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }
        Err(_) => None,
    };
    let (metrics, signal) = lazylibrarian_metrics(stats);
    Ok((version, metrics, signal))
}

async fn poll_lazylibrarian(cfg: &LazyLibrarianConfig) -> Snapshot {
    let mut status = BookToolStatus {
        tool: "lazylibrarian".into(),
        enabled: cfg.enabled,
        rescan_on_new_books: cfg.rescan_on_new_books,
        ..Default::default()
    };
    if !cfg.enabled || cfg.url.trim().is_empty() {
        return Snapshot { status, signal: None };
    }
    if cfg.api_key.trim().is_empty() {
        status.error = Some(lazylibrarian_auth_error(false));
        return Snapshot { status, signal: None };
    }
    match lazylibrarian_snapshot(cfg).await {
        Ok((version, metrics, signal)) => {
            status.online = true;
            status.version = version;
            status.metrics = metrics;
            Snapshot { status, signal }
        }
        Err(e) => {
            status.error = Some(e);
            Snapshot { status, signal: None }
        }
    }
}

// ── Public surface ───────────────────────────────────────────────────────────

/// Status for both book tools (global config), used by the settings page and health monitor.
pub async fn statuses(config: &AppConfig) -> Vec<BookToolStatus> {
    let (shelfmark, lazylibrarian) = tokio::join!(
        poll_shelfmark(&config.shelfmark),
        poll_lazylibrarian(&config.lazylibrarian)
    );
    vec![shelfmark.status, lazylibrarian.status]
}

/// Tests a book tool before its settings are saved.
pub async fn test_connection(tool: &str, url: &str, api_key: &str) -> Result<BookToolStatus, String> {
    let key = api_key.trim();
    match tool.trim().to_ascii_lowercase().as_str() {
        "shelfmark" => {
            let cfg = ShelfmarkConfig {
                enabled: true,
                url: url.trim().to_string(),
                api_key: key.to_string(),
                rescan_on_new_books: true,
            };
            let snap = poll_shelfmark(&cfg).await;
            if snap.status.online {
                Ok(snap.status)
            } else {
                Err(snap.status.error.unwrap_or_else(|| "Shelfmark didn't answer".into()))
            }
        }
        "lazylibrarian" | "lazy-librarian" | "lazy_librarian" => {
            let cfg = LazyLibrarianConfig {
                enabled: true,
                url: url.trim().to_string(),
                api_key: key.to_string(),
                rescan_on_new_books: true,
            };
            let snap = poll_lazylibrarian(&cfg).await;
            if snap.status.online {
                Ok(snap.status)
            } else {
                Err(snap.status.error.unwrap_or_else(|| "LazyLibrarian didn't answer".into()))
            }
        }
        _ => Err("Unknown book tool".into()),
    }
}

/// Polls both tools, and when one's library grew asks the configured Audiobookshelf/Kavita servers
/// to scan (unless that tool has rescan_on_new_books turned off).
pub async fn run_book_tools_loop(
    config_mgr: crate::config::ConfigManager,
    db: Database,
    _notifiers: std::sync::Arc<NotificationManager>,
    handle: TaskHandle,
) {
    info!("Starting Book Tools integration engine");
    let mut seen: HashMap<&'static str, LibrarySignal> = HashMap::new();
    loop {
        let config = config_mgr.get().await;
        let shelfmark = poll_shelfmark(&config.shelfmark).await;
        let lazylibrarian = poll_lazylibrarian(&config.lazylibrarian).await;
        for (tool, label, snap) in [
            ("shelfmark", "Shelfmark", shelfmark),
            ("lazylibrarian", "LazyLibrarian", lazylibrarian),
        ] {
            if !snap.status.enabled || !snap.status.online {
                if !snap.status.enabled {
                    seen.remove(tool);
                }
                continue;
            }
            let Some(signal) = snap.signal else { continue };
            let notice_prefix = format!("book_tools:{tool}:");
            match seen.get(tool).copied() {
                None => {
                    seen.insert(tool, signal);
                }
                Some(prev) => {
                    if signal.is_newer_than(prev) && snap.status.rescan_on_new_books {
                        let results = crate::engines::book_servers::rescan_enabled_servers(
                            &config,
                            &[],
                            &db,
                            &format!("{label} new book(s)"),
                        )
                        .await;
                        if results.is_empty() {
                            let _ = db.log_event(
                                "book_tools",
                                "info",
                                &format!("{label} added new book(s); no Audiobookshelf/Kavita server is enabled to rescan"),
                                None,
                            );
                        } else {
                            let detail = results.iter().map(|r| r.message.clone()).collect::<Vec<_>>().join(" · ");
                            if results.iter().all(|r| r.ok) {
                                let _ = db.notices_sync(&notice_prefix, &[]);
                                let title = format!("New books from {label}");
                                db.notice_info(&title, &detail, None);
                                NotificationManager::dispatch(
                                    &config.notifications,
                                    "book_tools.new_books",
                                    None,
                                    &title,
                                    &detail,
                                    Some("#0EA5E9"),
                                )
                                .await;
                            } else {
                                let title = format!("{label} added books, but a library scan failed");
                                let notice = NewNotice {
                                    key: format!("{notice_prefix}rescan_failed"),
                                    kind: "service".into(),
                                    title: title.clone(),
                                    message: detail.clone(),
                                    ..Default::default()
                                };
                                let _ = db.notices_sync(&notice_prefix, &[notice]);
                                NotificationManager::dispatch(
                                    &config.notifications,
                                    "book_tools.rescan_failed",
                                    None,
                                    &title,
                                    &detail,
                                    Some("#EF4444"),
                                )
                                .await;
                            }
                        }
                    }
                    seen.insert(tool, signal);
                }
            }
        }
        heartbeat_sleep(&handle, INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_shelfmark_stats_and_signal() {
        let v = json!({
            "generated_at": "2026-12-27T12:00:00+00:00",
            "added": { "ebook_7d": 2, "audiobook_7d": 1, "total_7d": 3, "ebook_30d": 5, "audiobook_30d": 2, "total_30d": 7 },
            "queue": { "active": 2, "awaiting_pickup": 1, "queued": 3 },
            "requests": { "pending": 4, "delivered": 12, "failed": 1, "cancelled": 0, "rejected": 1 },
            "errors": { "failed_7d": 2, "interrupted_7d": 0 },
            "scheduler": { "enabled": true, "healthy": false, "seconds_since_last_cycle": 10 }
        });
        let metrics = shelfmark_stats_metrics(&v);
        let value = |key: &str| metrics.iter().find(|m| m.key == key).map(|m| m.value.as_str());
        assert_eq!(value("active"), Some("2"));
        assert_eq!(value("queued"), Some("3"));
        assert_eq!(value("awaiting"), Some("1"));
        assert_eq!(value("added_7d"), Some("3"));
        assert_eq!(value("added_30d"), Some("7"));
        assert_eq!(value("pending"), Some("4"));
        assert_eq!(value("delivered"), Some("12"));
        assert_eq!(value("failed"), Some("2"));
        assert_eq!(value("errors_7d"), Some("2"));
        assert_eq!(value("scheduler"), Some("unhealthy"));
        assert_eq!(shelfmark_signal(&v), LibrarySignal { primary: 7, secondary: 12 });
    }

    #[test]
    fn parses_older_shelfmark_queue_status() {
        let v = json!({
            "cancelled": {},
            "complete": { "a": {}, "b": {} },
            "downloading": { "a": { "progress": 0.2 } },
            "error": { "x": {} },
            "locating": {},
            "queued": { "b": {}, "c": {} },
            "resolving": { "c": {} }
        });
        let metrics = shelfmark_queue_metrics(&v);
        let value = |key: &str| metrics.iter().find(|m| m.key == key).map(|m| m.value.as_str());
        assert_eq!(value("active"), Some("2"));
        assert_eq!(value("queued"), Some("2"));
        assert_eq!(value("complete"), Some("2"));
        assert_eq!(value("errors"), Some("1"));
        assert_eq!(value("cancelled"), None);

        assert_eq!(
            shelfmark_version_from_config(&json!({"release_version": "v1.3.4", "build_version": "2026-07-21"})).as_deref(),
            Some("v1.3.4")
        );
        assert_eq!(
            shelfmark_version_from_config(&json!({"release_version": "", "build_version": "2026-07-21"})).as_deref(),
            Some("2026-07-21")
        );
    }

    #[test]
    fn parses_lazylibrarian_stats() {
        let v = json!({
            "cache": { "hit": 0, "miss": 0 },
            "series_stats": { "Series": 0 },
            "mag_stats": { "Magazine": 0, "Issues": 0, "Empty": 0 },
            "book_stats": { "eBooks": 10, "Have": 4, "Open": 0, "Wanted": 2, "Ignored": 0 },
            "audio_stats": { "Audio": 6, "Have": 1, "Open": 0, "Wanted": 3, "Ignored": 0 },
            "missing_stats": {},
            "author_stats": { "Authors": 5 }
        });
        let (metrics, signal) = lazylibrarian_metrics(&v);
        let value = |key: &str| metrics.iter().find(|m| m.key == key).map(|m| m.value.as_str());
        assert_eq!(value("ebooks"), Some("4 / 10"));
        assert_eq!(value("audiobooks"), Some("1 / 6"));
        assert_eq!(value("wanted"), Some("5"));
        assert_eq!(value("snatched"), Some("0"));
        assert_eq!(value("authors"), Some("5"));
        assert_eq!(signal, Some(LibrarySignal { primary: 5, secondary: 0 }));

        // Snatched is omitted by LazyLibrarian when zero, and its value is wrapped separately.
        assert_eq!(lazylibrarian_data(&json!({"snatched": 3}))["snatched"], 3);
        assert_eq!(lazylibrarian_data(&json!({"Success": true, "Data": [1, 2]}))[0], 1);
        assert_eq!(lazylibrarian_data(&json!({"Success": true, "current_version": "v1"}))["current_version"], "v1");
    }

    #[test]
    fn new_books_are_detected_but_decreases_are_not() {
        let prev = LibrarySignal { primary: 5, secondary: 10 };
        assert!(LibrarySignal { primary: 6, secondary: 10 }.is_newer_than(prev));
        assert!(LibrarySignal { primary: 5, secondary: 11 }.is_newer_than(prev));
        assert!(!LibrarySignal { primary: 4, secondary: 10 }.is_newer_than(prev));
        assert!(!LibrarySignal { primary: 5, secondary: 10 }.is_newer_than(prev));
    }

    #[tokio::test]
    async fn rejects_unknown_tools_and_bad_addresses() {
        assert!(test_connection("mystery", "http://x", "").await.is_err());
        assert_eq!(base_url("ftp://x").unwrap_err(), "The address must start with http:// or https://");
        assert_eq!(base_url("http://shelfmark:8084/").unwrap(), "http://shelfmark:8084");
    }
}
