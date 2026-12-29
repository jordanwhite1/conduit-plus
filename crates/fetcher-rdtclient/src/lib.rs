//! RDTClient driver.
//!
//! RDTClient exposes a qBittorrent-compatible Web API under `/api/v2` for adding, listing and
//! controlling torrents, plus a native API under `/Api` for fields the qBittorrent facade does
//! not carry (and for deleting with explicit flags). This driver talks to both: the qBittorrent
//! facade for the regular fetcher surface, and the native API for deletion by torrent id.

use async_trait::async_trait;
use fetcher_core::{
    FetcherDriverFactory, FetcherNodeConfig, RetrieverClientType, Torrent, TorrentClientTrait,
    TorrentFile, TrackerStat,
};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(15);
const API_TIMEOUT: Duration = Duration::from_secs(15);
const ADD_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct RdtClient {
    config: FetcherNodeConfig,
    http: reqwest::Client,
    /// All cookies set at login (ASP.NET Identity plus RDTClient's `SID`), joined into one
    /// `Cookie` header value. `Some("")` means signed in without cookies (open auth).
    cookies: Arc<RwLock<Option<String>>>,
    base_url: String,
}

/// RDTClient's qBittorrent facade can send JSON `null` for fields qBittorrent always numbers or
/// strings (for example `completion_on` for a torrent that hasn't finished). Treat those as
/// absent instead of rejecting the whole torrent list.
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Default, Deserialize)]
pub struct RdtTorrentItem {
    #[serde(default, deserialize_with = "null_to_default")]
    pub hash: String,
    #[serde(default, deserialize_with = "null_to_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_to_default")]
    pub state: String,
    #[serde(default, deserialize_with = "null_to_default")]
    pub progress: f64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub size: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub total_size: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub amount_left: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub dlspeed: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub upspeed: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub downloaded: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub uploaded: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub ratio: f64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub eta: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub num_seeds: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub num_leechs: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub added_on: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub completion_on: i64,
    #[serde(default, deserialize_with = "null_to_default")]
    pub save_path: String,
    #[serde(default, deserialize_with = "null_to_default")]
    pub tracker: String,
    #[serde(default, deserialize_with = "null_to_default")]
    pub priority: i64,
    #[serde(default)]
    pub seq_dl: Option<bool>,
    #[serde(default, deserialize_with = "null_to_default")]
    pub category: String,
    #[serde(default)]
    pub tags: Value,
    #[serde(default, deserialize_with = "null_to_default")]
    pub content_path: String,
}

/// One entry from RDTClient's native torrent list (`GET /Api/Torrents`).
#[derive(Debug, Default, Deserialize)]
struct RdtNativeTorrent {
    #[serde(rename = "TorrentId", alias = "torrentId", default)]
    torrent_id: String,
    #[serde(rename = "Hash", alias = "hash", default)]
    hash: String,
}

fn is_session_cookie(pair: &str) -> bool {
    let name = pair.trim().split('=').next().unwrap_or("");
    !name.is_empty()
}

/// Builds the `Cookie` header value from the `Set-Cookie` headers of a login response.
fn cookie_header_from_set_cookies<'a>(headers: impl IntoIterator<Item = &'a str>) -> String {
    let mut jar: Vec<(String, String)> = Vec::new();
    for header in headers {
        let Some(pair) = header.split(';').next().map(str::trim).filter(|p| !p.is_empty()) else {
            continue;
        };
        if !is_session_cookie(pair) {
            continue;
        }
        let name = pair.split('=').next().unwrap_or("").trim().to_string();
        if let Some(existing) = jar.iter_mut().find(|(n, _)| n == &name) {
            existing.1 = pair.to_string();
        } else {
            jar.push((name, pair.to_string()));
        }
    }
    jar.into_iter().map(|(_, pair)| pair).collect::<Vec<_>>().join("; ")
}

/// Reads one value from RDTClient's native `/Api/Settings` array (`[{key, value, ...}, ...]`).
fn setting_value(settings: &Value, key: &str) -> Option<String> {
    let entries = settings.as_array()?;
    let item = entries.iter().find(|e| e.get("key").and_then(Value::as_str) == Some(key))?;
    let raw = item.get("value")?;
    let text = match raw {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn is_html_response(content_type: Option<&str>) -> bool {
    content_type
        .map(|v| v.to_ascii_lowercase().contains("text/html"))
        .unwrap_or(false)
}

/// Whether a category is safe to hand to RDTClient (it becomes a folder name there).
fn validate_category(category: &str) -> anyhow::Result<()> {
    if category.is_empty() {
        return Ok(());
    }
    if category.contains('/')
        || category.contains('\\')
        || category.contains("..")
        || category.contains(':')
        || category.chars().any(|c| c.is_control())
    {
        anyhow::bail!("Invalid category '{category}': it must be a single folder name");
    }
    Ok(())
}

fn is_completed_state(state: &str) -> bool {
    matches!(state, "pausedUP" | "uploading" | "stalledUP" | "forcedUP" | "queuedUP")
}

fn map_rdt_to_torrent(q: RdtTorrentItem) -> Torrent {
    let numeric_id = fetcher_core::id_from_hash(&q.hash);
    let completed = is_completed_state(&q.state);
    let (status_code, error_str) = match q.state.as_str() {
        "downloading" | "stalledDL" | "queuedDL" | "forcedDL" | "metaDL" | "checkingDL" => (4, None),
        "pausedUP" | "uploading" | "stalledUP" | "forcedUP" | "queuedUP" => (6, None),
        "error" => (0, Some("RDTClient reports an error".to_string())),
        // Other paused/stopped/unknown states: not downloading.
        _ => (0, None),
    };

    let mut tracker_stats = Vec::new();
    if !q.tracker.is_empty() {
        tracker_stats.push(TrackerStat {
            announce: q.tracker.clone(),
            host: fetcher_core::tracker_host(&q.tracker),
            seeder_count: q.num_seeds,
            leecher_count: q.num_leechs,
            download_count: 0,
            // The torrent list doesn't say how the last announce went.
            last_announce_succeeded: false,
            last_announce_result: String::new(),
            is_backup: false,
            last_announce_time: None,
            next_announce_time: None,
        });
    }

    let total_sz = if q.total_size > 0 { q.total_size } else { q.size };
    // RDTClient reports progress 1.0 and state pausedUP for finished torrents, but clamp the
    // completion boundary here as well so Conduit always sees a completed torrent as 100%.
    let percent_done = if completed { 1.0 } else { q.progress.min(1.0) };

    let tags: Vec<String> = match &q.tags {
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Value::String(s) => s.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect(),
        _ => Vec::new(),
    };

    Torrent {
        id: numeric_id,
        name: q.name,
        hash_string: q.hash,
        status: status_code,
        rate_upload: q.upspeed,
        rate_download: q.dlspeed,
        uploaded_ever: q.uploaded,
        downloaded_ever: q.downloaded,
        upload_ratio: q.ratio,
        total_size: total_sz,
        size_when_done: total_sz,
        left_until_done: q.amount_left,
        percent_done,
        eta: q.eta,
        eta_idle: None,
        error: if error_str.is_some() { 3 } else { 0 },
        error_string: error_str.unwrap_or_default(),
        peers_connected: q.num_seeds + q.num_leechs,
        peers_sending_to_us: q.num_seeds,
        peers_getting_from_us: q.num_leechs,
        added_date: q.added_on,
        done_date: q.completion_on,
        download_dir: q.save_path,
        tracker_stats,
        queue_position: q.priority,
        files: None,
        peers: None,
        comment: None,
        creator: None,
        date_created: None,
        piece_count: None,
        piece_size: None,
        is_private: None,
        magnet_link: None,
        corrupt_ever: None,
        seconds_downloading: None,
        seconds_seeding: None,
        activity_date: None,
        sequential_download: q.seq_dl.unwrap_or(false),
        pieces: None,
        availability: None,
        category: (!q.category.is_empty()).then_some(q.category),
        tags,
        seed_ratio_limit: None,
        seed_time_limit_secs: None,
        super_seeding: false,
        first_last_piece_priority: false,
    }
}

impl RdtClient {
    pub fn new(config: FetcherNodeConfig) -> Self {
        let mut scheme = if config.use_ssl { "https" } else { "http" };
        let mut host = config.host.trim().to_string();
        let mut port = config.port;
        // Be forgiving when the host field was filled in as a full URL (for example
        // `http://192.168.1.5` or `https://rdt.example.com:6500`).
        if host.starts_with("http://") || host.starts_with("https://") {
            if let Ok(u) = reqwest::Url::parse(&host) {
                scheme = match u.scheme() {
                    "https" => "https",
                    _ => "http",
                };
                if let Some(h) = u.host_str() {
                    host = h.trim_matches(['[', ']']).to_string();
                }
                if let Some(p) = u.port() {
                    port = p;
                }
            }
        }
        // Honour a path prefix in rpc_path (for a reverse proxy in front of RDTClient), but the
        // API endpoint paths themselves are fixed.
        let rpc = config.rpc_path.trim_end_matches('/');
        let prefix = rpc.strip_suffix("/api/v2").unwrap_or("").trim_end_matches('/');
        let base_url = format!("{}://{}:{}{}", scheme, fetcher_core::url_host(&host), port, prefix);

        let mut builder = reqwest::Client::builder().timeout(API_TIMEOUT);
        if !config.verify_tls {
            builder = builder.danger_accept_invalid_certs(true);
        }
        let http = builder.build().unwrap_or_default();

        Self {
            config,
            http,
            cookies: Arc::new(RwLock::new(None)),
            base_url,
        }
    }

    fn cookie_header(&self) -> Option<String> {
        self.cookies.read().clone().filter(|c| !c.is_empty())
    }

    async fn ensure_authenticated(&self) -> anyhow::Result<()> {
        if self.cookies.read().is_some() {
            return Ok(());
        }

        let login_url = format!("{}/api/v2/auth/login", self.base_url);
        let mut params = HashMap::new();
        if let Some(ref u) = self.config.username {
            params.insert("UserName", u.as_str());
        }
        if let Some(ref p) = self.config.password {
            params.insert("Password", p.as_str());
        }

        let resp = self
            .http
            .post(&login_url)
            .timeout(LOGIN_TIMEOUT)
            .form(&params)
            .send()
            .await?;

        if resp.status() == reqwest::StatusCode::UNAUTHORIZED || resp.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(anyhow::anyhow!("RDTClient rejected the username/password (HTTP {})", resp.status()));
        }
        if resp.status().is_redirection() {
            return Err(anyhow::anyhow!("RDTClient login redirected (HTTP {})", resp.status()));
        }
        if !resp.status().is_success() {
            return Err(anyhow::anyhow!("RDTClient login failed (HTTP {})", resp.status()));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if is_html_response(content_type.as_deref()) {
            return Err(anyhow::anyhow!("RDTClient login returned a web page instead of an API answer"));
        }

        let cookies: Vec<String> = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|c| c.to_str().ok().map(|s| s.to_string()))
            .collect();

        let text = resp.text().await.unwrap_or_default();
        let trimmed = text.trim();
        if trimmed.eq_ignore_ascii_case("Fails.") || trimmed.to_ascii_lowercase().starts_with("fails") {
            return Err(anyhow::anyhow!("RDTClient invalid username/password"));
        }

        let header = cookie_header_from_set_cookies(cookies.iter().map(String::as_str));
        *self.cookies.write() = Some(header);
        debug!("Authenticated with RDTClient node {}", self.config.name);
        Ok(())
    }

    fn clear_auth(&self) {
        *self.cookies.write() = None;
    }

    /// Sends an authenticated request, signing in again once if the session expired.
    async fn send_authed<F>(&self, endpoint: &str, make: F) -> anyhow::Result<reqwest::Response>
    where
        F: Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    {
        for attempt in 0..2 {
            self.ensure_authenticated().await?;
            let mut req = make(&self.http);
            if let Some(cookie) = self.cookie_header() {
                req = req.header(reqwest::header::COOKIE, cookie);
            }
            let resp = req.send().await?;
            let status = resp.status();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let auth_failed = status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
                || status.is_redirection()
                || is_html_response(content_type.as_deref());
            if auth_failed && attempt == 0 {
                self.clear_auth();
                continue;
            }
            if auth_failed {
                return Err(anyhow::anyhow!(
                    "RDTClient API ({endpoint}) kept asking to sign in (HTTP {status}); check the username/password"
                ));
            }
            if !status.is_success() {
                return Err(anyhow::anyhow!("RDTClient API error ({endpoint}) HTTP {status}"));
            }
            return Ok(resp);
        }
        Err(anyhow::anyhow!("Failed request to RDTClient after re-authentication"))
    }

    async fn send_api_get(&self, endpoint: &str, query: &[(&str, &str)]) -> anyhow::Result<reqwest::Response> {
        let endpoint_owned = endpoint.to_string();
        let query: Vec<(String, String)> = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        self.send_authed(endpoint, move |client| {
            let url = format!("{}{}", self.base_url, endpoint_owned);
            let mut req = client.get(&url).timeout(API_TIMEOUT);
            if !query.is_empty() {
                req = req.query(&query);
            }
            req
        })
        .await
    }

    async fn send_api_post(&self, endpoint: &str, params: &[(&str, &str)]) -> anyhow::Result<reqwest::Response> {
        self.send_api_post_within(endpoint, params, API_TIMEOUT).await
    }

    async fn send_api_post_within(&self, endpoint: &str, params: &[(&str, &str)], timeout: Duration) -> anyhow::Result<reqwest::Response> {
        let endpoint_owned = endpoint.to_string();
        let params: Vec<(String, String)> = params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        self.send_authed(endpoint, move |client| {
            let url = format!("{}{}", self.base_url, endpoint_owned);
            client.post(&url).timeout(timeout).form(&params)
        })
        .await
    }

    async fn send_api_multipart(
        &self,
        endpoint: &str,
        make_form: impl Fn() -> anyhow::Result<reqwest::multipart::Form>,
    ) -> anyhow::Result<reqwest::Response> {
        let url = format!("{}{}", self.base_url, endpoint);
        for attempt in 0..2 {
            self.ensure_authenticated().await?;
            let form = make_form()?;
            let mut req = self.http.post(&url).timeout(ADD_TIMEOUT).multipart(form);
            if let Some(cookie) = self.cookie_header() {
                req = req.header(reqwest::header::COOKIE, cookie);
            }
            let resp = req.send().await?;
            let status = resp.status();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let auth_failed = status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
                || status.is_redirection()
                || is_html_response(content_type.as_deref());
            if auth_failed && attempt == 0 {
                self.clear_auth();
                continue;
            }
            if auth_failed {
                return Err(anyhow::anyhow!(
                    "RDTClient API ({endpoint}) kept asking to sign in (HTTP {status}); check the username/password"
                ));
            }
            if !status.is_success() {
                return Err(anyhow::anyhow!("RDTClient API error ({endpoint}) HTTP {status}"));
            }
            return Ok(resp);
        }
        Err(anyhow::anyhow!("Failed multipart request to RDTClient after re-authentication"))
    }

    async fn preferences(&self) -> anyhow::Result<Value> {
        let resp = self.send_api_get("/api/v2/app/preferences", &[]).await?;
        resp.json().await.map_err(|e| anyhow::anyhow!("Failed to parse RDTClient preferences: {}", e))
    }

    async fn native_torrents(&self) -> anyhow::Result<Vec<RdtNativeTorrent>> {
        let resp = self.send_api_get("/Api/Torrents", &[]).await?;
        resp.json().await.map_err(|e| anyhow::anyhow!("Unreadable RDTClient torrent list from node {}: {}", self.config.name, e))
    }

    async fn native_settings(&self) -> anyhow::Result<Value> {
        let resp = self.send_api_get("/Api/Settings", &[]).await?;
        resp.json()
            .await
            .map_err(|e| anyhow::anyhow!("Unreadable RDTClient settings from node {}: {}", self.config.name, e))
    }

    async fn delete_native(&self, torrent_id: &str, delete_local_data: bool) -> anyhow::Result<()> {
        let endpoint = format!("/Api/Torrents/Delete/{torrent_id}");
        let body = json!({
            "deleteData": true,
            "deleteRdTorrent": delete_local_data,
            "deleteLocalFiles": delete_local_data,
        });
        let endpoint_owned = endpoint.clone();
        let resp = self
            .send_authed(&endpoint, move |client| {
                let url = format!("{}{}", self.base_url, endpoint_owned);
                client.post(&url).timeout(API_TIMEOUT).json(&body)
            })
            .await?;
        let _ = resp.bytes().await;
        Ok(())
    }

    async fn hashes_for_ids(&self, ids: &[i64]) -> anyhow::Result<Vec<String>> {
        let torrents = self.get_torrents(None).await?;
        Ok(torrents.into_iter().filter(|t| ids.contains(&t.id)).map(|t| t.hash_string).collect())
    }
}

#[async_trait]
impl TorrentClientTrait for RdtClient {
    fn node_name(&self) -> &str {
        &self.config.name
    }

    fn config(&self) -> &FetcherNodeConfig {
        &self.config
    }

    fn client_type(&self) -> RetrieverClientType {
        RetrieverClientType::RdtClient
    }

    async fn get_torrents(&self, ids: Option<Vec<i64>>) -> anyhow::Result<Vec<Torrent>> {
        let resp = self.send_api_get("/api/v2/torrents/info", &[]).await?;
        let items: Vec<RdtTorrentItem> = resp
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("Unreadable torrent list from RDTClient node {}: {}", self.config.name, e))?;
        let torrents: Vec<Torrent> = items.into_iter().map(map_rdt_to_torrent).collect();
        Ok(match ids {
            Some(ids) => torrents.into_iter().filter(|t| ids.contains(&t.id)).collect(),
            None => torrents,
        })
    }

    async fn get_torrent_details(&self, id: i64) -> anyhow::Result<Torrent> {
        let torrents = self.get_torrents(None).await?;
        let t = torrents
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow::anyhow!("Torrent id {} not found on node {}", id, self.config.name))?;
        self.get_torrent_details_by_hash(&t.hash_string).await
    }

    async fn get_torrent_details_by_hash(&self, hash: &str) -> anyhow::Result<Torrent> {
        let resp = self.send_api_get("/api/v2/torrents/info", &[("hashes", hash)]).await?;
        let mut items: Vec<RdtTorrentItem> = resp.json().await.unwrap_or_default();
        if !items.iter().any(|i| i.hash.eq_ignore_ascii_case(hash)) {
            // Some qBittorrent endpoints filter hashes case-sensitively; fall back to the full list.
            let all = self.send_api_get("/api/v2/torrents/info", &[]).await?;
            items = all.json().await.unwrap_or_default();
        }
        let idx = items
            .iter()
            .position(|i| i.hash.eq_ignore_ascii_case(hash))
            .ok_or_else(|| anyhow::anyhow!("Torrent {} not found", hash))?;
        let actual_hash = items[idx].hash.clone();
        let item = items.swap_remove(idx);
        let mut torrent = map_rdt_to_torrent(item);

        if let Ok(files_resp) = self.send_api_get("/api/v2/torrents/files", &[("hash", &actual_hash)]).await {
            if let Ok(files_json) = files_resp.json::<Vec<Value>>().await {
                let mut files = Vec::with_capacity(files_json.len());
                for f in files_json {
                    let size = f.get("size").and_then(|s| s.as_i64()).unwrap_or(0);
                    let progress = f.get("progress").and_then(|p| p.as_f64()).unwrap_or(0.0);
                    files.push(TorrentFile {
                        name: f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                        bytes_completed: (progress * size as f64) as i64,
                        length: size,
                    });
                }
                torrent.files = Some(files);
            }
        }
        Ok(torrent)
    }

    async fn add_torrent(
        &self,
        magnet_or_url: Option<&str>,
        metainfo_b64: Option<&str>,
        download_dir: Option<&str>,
        paused: bool,
    ) -> anyhow::Result<Value> {
        self.add_torrent_with_category(magnet_or_url, metainfo_b64, download_dir, paused, None).await
    }

    async fn add_torrent_with_category(
        &self,
        magnet_or_url: Option<&str>,
        metainfo_b64: Option<&str>,
        download_dir: Option<&str>,
        _paused: bool,
        category: Option<&str>,
    ) -> anyhow::Result<Value> {
        let category = category.map(str::trim).filter(|c| !c.is_empty());
        if let Some(c) = category {
            validate_category(c)?;
        }
        // RDTClient ignores savepath/paused/stopped; category is the field it uses.
        let _ = download_dir;

        if let Some(meta_b64) = metainfo_b64 {
            use base64::Engine;
            let torrent_bytes = base64::engine::general_purpose::STANDARD
                .decode(meta_b64)
                .map_err(|e| anyhow::anyhow!("Failed to decode base64 metainfo: {}", e))?;
            let category_owned = category.map(str::to_string);

            let make_form = || -> anyhow::Result<reqwest::multipart::Form> {
                let part = reqwest::multipart::Part::bytes(torrent_bytes.clone())
                    .file_name("release.torrent")
                    .mime_str("application/x-bittorrent")?;
                let mut form = reqwest::multipart::Form::new().part("torrents", part);
                if let Some(ref c) = category_owned {
                    form = form.text("category", c.clone());
                }
                Ok(form)
            };

            let resp = self.send_api_multipart("/api/v2/torrents/add", make_form).await?;
            let text = resp.text().await.unwrap_or_default();
            if text.trim().eq_ignore_ascii_case("Fails.") {
                return Err(anyhow::anyhow!("RDTClient failed to add the torrent"));
            }
            return Ok(json!({ "result": "success", "message": text }));
        }

        let mut params = Vec::new();
        if let Some(url) = magnet_or_url {
            params.push(("urls", url));
        }
        if let Some(c) = category {
            params.push(("category", c));
        }

        let resp = self.send_api_post_within("/api/v2/torrents/add", &params, ADD_TIMEOUT).await?;
        let text = resp.text().await.unwrap_or_default();
        if text.trim().eq_ignore_ascii_case("Fails.") {
            return Err(anyhow::anyhow!("RDTClient failed to add the torrent"));
        }
        Ok(json!({ "result": "success", "message": text }))
    }

    async fn start_torrents(&self, ids: &[i64], _now: bool) -> anyhow::Result<()> {
        let hashes = self.hashes_for_ids(ids).await?;
        if hashes.is_empty() {
            return Ok(());
        }
        let joined = hashes.join("|");
        self.send_api_post("/api/v2/torrents/resume", &[("hashes", &joined)]).await?;
        Ok(())
    }

    async fn stop_torrents(&self, ids: &[i64]) -> anyhow::Result<()> {
        let hashes = self.hashes_for_ids(ids).await?;
        if hashes.is_empty() {
            return Ok(());
        }
        let joined = hashes.join("|");
        self.send_api_post("/api/v2/torrents/pause", &[("hashes", &joined)]).await?;
        Ok(())
    }

    async fn verify_torrents(&self, _ids: &[i64]) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported("RDTClient has no recheck API"))
    }

    async fn reannounce_torrents(&self, _ids: &[i64]) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported("RDTClient has no reannounce API"))
    }

    async fn remove_torrents(&self, ids: &[i64], delete_local_data: bool) -> anyhow::Result<()> {
        let hashes: std::collections::HashSet<String> = self
            .hashes_for_ids(ids)
            .await?
            .into_iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        if hashes.is_empty() {
            return Ok(());
        }
        let native = self.native_torrents().await?;
        for t in native {
            if !hashes.contains(&t.hash.to_ascii_lowercase()) {
                continue;
            }
            if t.torrent_id.trim().is_empty() {
                continue;
            }
            self.delete_native(t.torrent_id.trim(), delete_local_data).await?;
        }
        Ok(())
    }

    async fn set_location(&self, _ids: &[i64], _location: &str, _move_data: bool) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported("RDTClient has no set-location API"))
    }

    async fn queue_move(&self, _ids: &[i64], _direction: &str) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported("RDTClient has no queue-move API"))
    }

    async fn set_sequential_download(&self, _ids: &[i64], _enabled: bool) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported("RDTClient has no sequential-download setting"))
    }

    async fn rename_path(&self, _id: i64, _path: &str, _new_name: &str) -> anyhow::Result<Value> {
        Err(fetcher_core::unsupported("RDTClient has no rename API"))
    }

    async fn set_turtle_mode(&self, _enabled: bool) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported("RDTClient has no turtle-mode setting"))
    }

    async fn update_blocklist(&self) -> anyhow::Result<i64> {
        Err(fetcher_core::unsupported("RDTClient has no built-in blocklist to update"))
    }

    async fn done_script(&self, _script: &str) -> anyhow::Result<Option<String>> {
        let settings = self.native_settings().await?;
        Ok(setting_value(&settings, "General:RunOnTorrentCompleteFileName"))
    }

    async fn done_script_args(&self) -> anyhow::Result<Option<String>> {
        let settings = self.native_settings().await?;
        Ok(setting_value(&settings, "General:RunOnTorrentCompleteArguments"))
    }

    async fn set_done_script(&self, _script: &str, _enabled: bool) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported(
            "RDTClient's finish hook is set in RDTClient's own settings (RunOnTorrentCompleteFileName / RunOnTorrentCompleteArguments); Conduit can't change it",
        ))
    }

    async fn get_free_space(&self, _path: &str) -> anyhow::Result<i64> {
        let resp = self.send_api_get("/api/v2/sync/maindata", &[]).await?;
        let json_val: Value = resp.json().await.unwrap_or_default();
        Ok(json_val
            .get("server_state")
            .and_then(|s| s.get("free_space_on_disk"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0))
    }

    async fn get_session(&self) -> anyhow::Result<Value> {
        self.preferences().await
    }

    async fn set_session(&self, _settings: Value) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported(
            "RDTClient's qBittorrent API accepts setPreferences without changing anything; configure RDTClient in its own settings",
        ))
    }

    async fn get_session_stats(&self) -> anyhow::Result<Value> {
        let resp = self.send_api_get("/api/v2/transfer/info", &[]).await?;
        resp.json()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to parse RDTClient transfer info: {}", e))
    }

    async fn test_port(&self) -> anyhow::Result<bool> {
        Err(fetcher_core::unsupported("RDTClient has no port-check API"))
    }

    async fn replace_trackers(&self, _id: i64, _tracker_list: &str, _old_url: &str, _new_url: &str) -> anyhow::Result<()> {
        Err(fetcher_core::unsupported("RDTClient has no tracker-editing API"))
    }
}

pub struct RdtClientDriverFactory;

impl FetcherDriverFactory for RdtClientDriverFactory {
    fn client_type(&self) -> RetrieverClientType {
        RetrieverClientType::RdtClient
    }

    fn create_client(&self, config: FetcherNodeConfig) -> Arc<dyn TorrentClientTrait> {
        Arc::new(RdtClient::new(config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(state: &str, progress: f64) -> RdtTorrentItem {
        RdtTorrentItem {
            hash: "ABCDEF0123456789ABCDEF0123456789ABCDEF01".into(),
            name: "Some.Release".into(),
            state: state.into(),
            progress,
            size: 1000,
            total_size: 1000,
            amount_left: 0,
            dlspeed: 0,
            upspeed: 0,
            downloaded: 1000,
            uploaded: 0,
            ratio: 0.0,
            eta: 0,
            num_seeds: 0,
            num_leechs: 0,
            added_on: 100,
            completion_on: 200,
            save_path: "/downloads/books".into(),
            tracker: "udp://tracker.example:1337".into(),
            priority: 1,
            seq_dl: None,
            category: "chaptarr".into(),
            tags: Value::Null,
            content_path: "/downloads/books/Some.Release".into(),
        }
    }

    #[test]
    fn completed_torrents_satisfy_conduit_completion() {
        let t = map_rdt_to_torrent(sample("pausedUP", 1.0));
        assert_eq!(t.status, 6);
        assert!(t.percent_done >= 1.0);
        assert_eq!(t.id, fetcher_core::id_from_hash("ABCDEF0123456789ABCDEF0123456789ABCDEF01"));
        assert_eq!(t.done_date, 200);
        assert_eq!(t.category.as_deref(), Some("chaptarr"));
        assert_eq!(t.tracker_stats.len(), 1);
        assert_eq!(t.tracker_stats[0].host, "tracker.example:1337");

        // Even if the backend reports a sliver under 1.0 for a finished state.
        let t = map_rdt_to_torrent(sample("pausedUP", 0.999));
        assert!(t.percent_done >= 1.0);
        assert_eq!(t.status, 6);
    }

    #[test]
    fn downloading_and_error_states_map_as_expected() {
        let t = map_rdt_to_torrent(sample("downloading", 0.4));
        assert_eq!(t.status, 4);
        assert!((t.percent_done - 0.4).abs() < 1e-9);
        assert_eq!(t.error, 0);

        let t = map_rdt_to_torrent(sample("stalledDL", 0.4));
        assert_eq!(t.status, 4);

        let t = map_rdt_to_torrent(sample("error", 0.4));
        assert_eq!(t.status, 0);
        assert_eq!(t.error, 3);
        assert!(!t.error_string.is_empty());
    }

    #[test]
    fn cookies_from_login_keep_identity_and_sid() {
        let headers = vec![
            ".AspNetCore.Identity.Application=abc.def; path=/; secure; HttpOnly; SameSite=Lax".to_string(),
            "SID=deadbeef; path=/; HttpOnly".to_string(),
        ];
        let header = cookie_header_from_set_cookies(headers.iter().map(String::as_str));
        assert!(header.contains(".AspNetCore.Identity.Application=abc.def"));
        assert!(header.contains("SID=deadbeef"));
        assert_eq!(header.matches(';').count(), 1);

        // A repeated cookie name is kept once, with the latest value.
        let repeated = ["SID=old; path=/", "SID=new; path=/"];
        assert_eq!(cookie_header_from_set_cookies(repeated), "SID=new");
    }

    #[test]
    fn category_validation_rejects_traversal() {
        assert!(validate_category("tv-sonarr").is_ok());
        assert!(validate_category("books").is_ok());
        assert!(validate_category("").is_ok());
        assert!(validate_category("../escape").is_err());
        assert!(validate_category("a/b").is_err());
        assert!(validate_category("a\\b").is_err());
        assert!(validate_category("C:evil").is_err());
        assert!(validate_category("bad\nname").is_err());
    }

    #[test]
    fn full_url_hosts_are_normalized() {
        let cfg = |host: &str, port: u16, ssl: bool| {
            let c = fetcher_core::FetcherNodeConfig {
                name: "rdt".into(),
                host: host.into(),
                client_type: RetrieverClientType::RdtClient,
                port,
                rpc_path: "/api/v2".into(),
                username: None,
                password: None,
                use_ssl: ssl,
                verify_tls: true,
                enabled: true,
                fetcher_only: false,
                tv_pre: None,
                movie_pre: None,
                music_pre: None,
                auto_purge_min_space_gb: None,
                auto_purge_ratio: None,
                auto_purge_age_days: None,
                auto_purge_enabled: false,
                media_dir_overrides: Default::default(),
            };
            c
        };
        assert_eq!(RdtClient::new(cfg("http://192.168.1.5", 6500, false)).base_url, "http://192.168.1.5:6500");
        assert_eq!(RdtClient::new(cfg("https://rdt.example.com:7443/", 6500, false)).base_url, "https://rdt.example.com:7443");
        assert_eq!(RdtClient::new(cfg("rdt.local", 6500, true)).base_url, "https://rdt.local:6500");
    }

    #[test]
    fn reads_hook_values_from_native_settings() {
        let settings = json!([
            { "key": "General", "value": null, "type": "Object" },
            { "key": "General:RunOnTorrentCompleteFileName", "value": "/config/conduit-fetch-hook.sh", "type": "String" },
            { "key": "General:RunOnTorrentCompleteArguments", "value": "--name %N --hash %I", "type": "String" },
            { "key": "General:Other", "value": "", "type": "String" }
        ]);
        assert_eq!(
            setting_value(&settings, "General:RunOnTorrentCompleteFileName").as_deref(),
            Some("/config/conduit-fetch-hook.sh")
        );
        assert_eq!(
            setting_value(&settings, "General:RunOnTorrentCompleteArguments").as_deref(),
            Some("--name %N --hash %I")
        );
        assert_eq!(setting_value(&settings, "General:Other"), None);
        assert_eq!(setting_value(&settings, "General:Missing"), None);
        assert_eq!(setting_value(&json!({"not": "an array"}), "General:Other"), None);
    }

    #[test]
    fn nullable_qbit_fields_do_not_break_the_list() {
        // Shape seen from a live RDTClient 2.0.142 torrent that has not finished yet.
        let item: RdtTorrentItem = serde_json::from_value(json!({
            "hash": "abcdef0123456789abcdef0123456789abcdef01",
            "name": "Conduit.Smoke.Test",
            "state": "downloading",
            "progress": 0,
            "size": 0,
            "total_size": 0,
            "amount_left": 0,
            "dlspeed": 0,
            "upspeed": 0,
            "downloaded": 0,
            "uploaded": 0,
            "ratio": 1,
            "eta": 0,
            "num_seeds": 1,
            "num_leechs": 1,
            "added_on": 1798419821,
            "completion_on": null,
            "save_path": "C:\\Downloads/chaptarr",
            "tracker": "udp://tracker.opentrackr.org:1337",
            "priority": 1,
            "seq_dl": false,
            "category": "chaptarr",
            "tags": "",
            "content_path": "C:\\Downloads/chaptarr/Conduit.Smoke.Test/"
        }))
        .unwrap();
        let t = map_rdt_to_torrent(item);
        assert_eq!((t.name.as_str(), t.status, t.done_date), ("Conduit.Smoke.Test", 4, 0));
        assert_eq!(t.category.as_deref(), Some("chaptarr"));
        assert_eq!(t.tracker_stats[0].host, "tracker.opentrackr.org:1337");
        assert!(t.tags.is_empty());
    }
}
